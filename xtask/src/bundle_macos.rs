//! macOS `.app` bundle staging, universal `lipo`, `otool -L` linkage audit, strictly inside-out
//! `codesign`, `.app`-first Apple notarization & stapling, `.dmg` packaging, and Homebrew Cask
//! generation (`cargo xtask bundle-macos`).
//!
//! Pipeline order (`TDD.md §10.2, §11`, `AGENTS.md §4`, Review #1 `C7`):
//! 1. Optional universal binary merge via `/usr/bin/lipo -create` + `-info` (STRICTLY BEFORE signing)
//! 2. Stage `AeroGrid.app` (`Contents/Info.plist`, `Contents/Resources/AppIcon.icns`, `AeroGridDaemon`, `aerogrid-watchdog`, `aerogrid`, `aerogrid-settings`)
//! 3. Audit Mach-O linkage via `/usr/bin/otool -L` (zero `ScreenCaptureKit`/`HIToolbox` on daemon;
//!    zero of 10 GUI/AX/Audio/IOKit/SM frameworks on `aerogrid-watchdog` & `aerogrid`)
//! 4. Sign strictly **inside-out** (`aerogrid-watchdog` -> `aerogrid` -> `aerogrid-settings` -> `AeroGrid.app`) via
//!    `/usr/bin/codesign` (NEVER `--deep`, zero `app-sandbox=false` entitlement, explicit helper
//!    `--identifier`, `--options runtime --timestamp` for Developer ID) + `--verify --strict`
//! 5. Optional `.app`-first notarization (`ditto` zip in RAII tempdir -> `xcrun notarytool submit
//!    --keychain-profile <profile> --wait` -> `xcrun stapler staple` + `validate` on `.app` FIRST)
//! 6. Optional `.dmg` creation from the already-stapled `.app` + `/Applications` symlink, followed
//!    by `.dmg` signing, notarization, and stapling
//! 7. Optional validated Homebrew Cask output (`packaging/homebrew/aerogrid.rb` schema)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::sha256::sha256_file_hex;
use crate::{load_cargo_metadata, run_cmd, run_cmd_capture};

/// Embedded multi-resolution macOS Retina icon (`packaging/macos/AppIcon.icns`).
const MACOS_APP_ICON_ICNS: &[u8] = include_bytes!("../../packaging/macos/AppIcon.icns");

/// macOS binary role audited by [`audit_otool_linkage`].
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsBinaryRole {
    MainDaemon,
    Settings,
    Watchdog,
    Cli,
}

/// Frameworks strictly banned from `AeroGridDaemon` main daemon linkage (`AGENTS.md §4`).
#[cfg(any(target_os = "macos", test))]
pub const BANNED_DAEMON_FRAMEWORKS: &[&str] =
    &["ScreenCaptureKit.framework", "HIToolbox.framework"];

/// 10 Apple frameworks strictly banned from `aerogrid-watchdog` and `aerogrid` CLI (`TDD.md §11`).
#[cfg(any(target_os = "macos", test))]
pub const BANNED_HELPER_FRAMEWORKS: &[&str] = &[
    "AppKit.framework",
    "ApplicationServices.framework",
    "HIToolbox.framework",
    "ScreenCaptureKit.framework",
    "Carbon.framework",
    "CoreGraphics.framework",
    "CoreAudio.framework",
    "AudioToolbox.framework",
    "ServiceManagement.framework",
    "IOKit.framework",
];

/// Execution mode for `cargo xtask bundle-macos`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleExecutionMode {
    BuildAndStage,
    SkipBuild,
    DryRun,
}

/// Bundle staging & release packaging options parsed from `cargo xtask bundle-macos [...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleMacOsOptions {
    pub release: bool,
    pub mode: BundleExecutionMode,
    pub out_dir: Option<PathBuf>,
    pub identity: String,
    pub version: Option<String>,
    pub universal: Option<(PathBuf, PathBuf)>,
    pub notarize_profile: Option<String>,
    pub dmg: bool,
    pub cask_out: Option<PathBuf>,
}

impl Default for BundleMacOsOptions {
    fn default() -> Self {
        Self {
            release: false,
            mode: BundleExecutionMode::BuildAndStage,
            out_dir: None,
            identity: env::var("AEROGRID_CODESIGN_IDENTITY").unwrap_or_else(|_| "-".to_owned()),
            version: None,
            universal: None,
            notarize_profile: None,
            dmg: false,
            cask_out: None,
        }
    }
}

/// Parses and validates CLI flags after `bundle-macos`.
pub fn parse_bundle_macos_args(args: &[String]) -> Result<BundleMacOsOptions, String> {
    let mut opts = BundleMacOsOptions::default();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--release" => opts.release = true,
            "--skip-build" => {
                if opts.mode != BundleExecutionMode::DryRun {
                    opts.mode = BundleExecutionMode::SkipBuild;
                }
            }
            "--dry-run" => opts.mode = BundleExecutionMode::DryRun,
            "--dmg" => opts.dmg = true,
            "--out-dir" => {
                idx += 1;
                let dir = args
                    .get(idx)
                    .ok_or_else(|| "--out-dir requires a directory path".to_owned())?;
                opts.out_dir = Some(PathBuf::from(dir));
            }
            "--identity" => {
                idx += 1;
                let id = args.get(idx).ok_or_else(|| {
                    "--identity requires a codesign identity (e.g. '-')".to_owned()
                })?;
                if id.is_empty() {
                    return Err("--identity must not be empty".to_owned());
                }
                opts.identity.clone_from(id);
            }
            "--version" => {
                idx += 1;
                let ver = args.get(idx).ok_or_else(|| {
                    "--version requires a semver string (e.g. '0.3.0')".to_owned()
                })?;
                validate_semver_version(ver)?;
                opts.version = Some(ver.clone());
            }
            "--universal" => {
                let arm_dir = args.get(idx + 1).ok_or_else(|| {
                    "--universal requires two directories: <arm64-dir> <x64-dir>".to_owned()
                })?;
                let x64_dir = args.get(idx + 2).ok_or_else(|| {
                    "--universal requires two directories: <arm64-dir> <x64-dir>".to_owned()
                })?;
                opts.universal = Some((PathBuf::from(arm_dir), PathBuf::from(x64_dir)));
                if opts.mode != BundleExecutionMode::DryRun {
                    opts.mode = BundleExecutionMode::SkipBuild;
                }
                idx += 2;
            }
            "--notarize" => {
                idx += 1;
                let profile = args.get(idx).ok_or_else(|| {
                    "--notarize requires a notarytool --keychain-profile name".to_owned()
                })?;
                if profile.is_empty() || profile.starts_with('-') {
                    return Err(format!("invalid --notarize keychain profile '{profile}'"));
                }
                opts.notarize_profile = Some(profile.clone());
            }
            "--cask-out" => {
                idx += 1;
                let path = args
                    .get(idx)
                    .ok_or_else(|| "--cask-out requires an output file path".to_owned())?;
                opts.cask_out = Some(PathBuf::from(path));
            }
            other => {
                return Err(format!("unknown bundle-macos argument '{other}'"));
            }
        }
        idx += 1;
    }

    if opts.notarize_profile.is_some() && opts.identity == "-" {
        return Err(
            "--notarize requires a Developer ID --identity (cannot notarize ad-hoc '-' signatures)"
                .to_owned(),
        );
    }
    if opts.release
        && opts.cask_out.is_some()
        && !opts.dmg
        && opts.mode != BundleExecutionMode::DryRun
    {
        return Err(
            "--release --cask-out requires --dmg so a real SHA-256 digest is embedded (never ':no_check' in releases)"
                .to_owned(),
        );
    }
    Ok(opts)
}

fn validate_semver_version(version: &str) -> Result<(), String> {
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err(format!(
            "invalid --version '{version}': only ASCII alphanumeric, '.', '-', '+' allowed"
        ));
    }
    Ok(())
}

/// Deterministic command step emitted for execution or `--dry-run` inspection (`C7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStep {
    pub label: &'static str,
    pub program: String,
    pub args: Vec<String>,
}

struct ResolvedBinDir {
    dir: PathBuf,
    _guard: Option<tempfile::TempDir>,
}

fn resolve_bundle_bin_dir(
    opts: &BundleMacOsOptions,
    cargo: &str,
    default_bin_dir: PathBuf,
) -> Result<ResolvedBinDir, String> {
    if let Some((ref arm_dir, ref x64_dir)) = opts.universal {
        #[cfg(target_os = "macos")]
        {
            let tmp = tempfile::tempdir()
                .map_err(|err| format!("failed to create lipo staging tempdir: {err}"))?;
            let merged_dir = tmp.path().to_path_buf();
            for step in universal_lipo_steps(arm_dir, x64_dir, &merged_dir) {
                let refs: Vec<&str> = step.args.iter().map(String::as_str).collect();
                run_cmd(&step.program, &refs)?;
            }
            return Ok(ResolvedBinDir {
                dir: merged_dir,
                _guard: Some(tmp),
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (arm_dir, x64_dir);
            return Err(
                "--universal requires a macOS host with /usr/bin/lipo (use --dry-run on non-macOS hosts)"
                    .to_owned(),
            );
        }
    }

    if opts.mode == BundleExecutionMode::BuildAndStage {
        let mut build_args = vec![
            "build",
            "--locked",
            "--bin",
            "aerogrid-daemon",
            "--bin",
            "aerogrid-watchdog",
            "--bin",
            "aerogrid-settings",
            "--bin",
            "aerogrid",
        ];
        if opts.release {
            build_args.push("--release");
        }
        run_cmd(cargo, &build_args)?;
    }
    Ok(ResolvedBinDir {
        dir: default_bin_dir,
        _guard: None,
    })
}

fn write_validated_cask(
    cask_path: &Path,
    version: &str,
    sha_token: &str,
    universal: bool,
) -> Result<(), String> {
    let cask = render_homebrew_cask(version, sha_token, universal);
    validate_homebrew_cask(&cask)?;
    if let Some(parent) = cask_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create parent dir '{}': {err}", parent.display()))?;
    }
    fs::write(cask_path, cask)
        .map_err(|err| format!("failed to write cask '{}': {err}", cask_path.display()))
}

/// Entrypoint for `cargo xtask bundle-macos`.
pub fn run_bundle_macos(args: &[String]) -> Result<(), String> {
    let opts = parse_bundle_macos_args(args)?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let metadata = load_cargo_metadata(&cargo)?;
    let profile_dir = if opts.release { "release" } else { "debug" };
    let target_root = if metadata.target_directory.as_os_str().is_empty() {
        metadata.workspace_root.join("target")
    } else {
        metadata.target_directory
    };
    let default_bin_dir = target_root.join(profile_dir);
    let out_dir = opts
        .out_dir
        .clone()
        .unwrap_or_else(|| default_bin_dir.clone());
    let version = opts.version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));
    let bundle_path = out_dir.join("AeroGrid.app");
    let dmg_path = out_dir.join(dmg_filename(version, opts.universal.is_some()));

    if opts.mode == BundleExecutionMode::DryRun {
        let plan = build_release_pipeline_plan(&opts, &out_dir, &bundle_path, &dmg_path);
        println!(
            "bundle-macos (--dry-run): {} planned step(s) for AeroGrid.app v{version}",
            plan.len()
        );
        for (i, step) in plan.iter().enumerate() {
            println!(
                "  {}. [{}] {} {}",
                i + 1,
                step.label,
                step.program,
                step.args.join(" ")
            );
        }
        if let Some(ref cask_path) = opts.cask_out {
            let cask = render_homebrew_cask(version, ":no_check", opts.universal.is_some());
            validate_homebrew_cask(&cask)?;
            println!(
                "  cask preview validated ({} bytes; would write to {})",
                cask.len(),
                cask_path.display()
            );
        }
        return Ok(());
    }

    let resolved = resolve_bundle_bin_dir(&opts, &cargo, default_bin_dir)?;
    let staged_bundle = stage_macos_app_bundle(&resolved.dir, &out_dir, version, opts.release)?;

    #[cfg(target_os = "macos")]
    {
        audit_staged_bundle_otool(&staged_bundle)?;
        for sign_args in inside_out_codesign_invocations(&staged_bundle, &opts.identity) {
            let refs: Vec<&str> = sign_args.iter().map(String::as_str).collect();
            run_cmd("/usr/bin/codesign", &refs)?;
        }
        for verify_args in inside_out_codesign_verify_invocations(&staged_bundle) {
            let refs: Vec<&str> = verify_args.iter().map(String::as_str).collect();
            run_cmd("/usr/bin/codesign", &refs)?;
        }
        if let Some(ref profile) = opts.notarize_profile {
            notarize_and_staple_app_bundle(&staged_bundle, profile)?;
        }
        let mut dmg_sha: Option<String> = None;
        if opts.dmg {
            build_and_finalize_dmg(
                &staged_bundle,
                &dmg_path,
                &opts.identity,
                opts.notarize_profile.as_deref(),
            )?;
            dmg_sha = Some(sha256_file_hex(&dmg_path)?);
        }
        if let Some(ref cask_path) = opts.cask_out {
            let sha_token = dmg_sha
                .as_deref()
                .map_or_else(|| ":no_check".to_owned(), |hex| format!("\"{hex}\""));
            write_validated_cask(cask_path, version, &sha_token, opts.universal.is_some())?;
        }
        println!(
            "bundle-macos: OK (staged, otool-audited, inside-out signed, and verified {})",
            staged_bundle.display()
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            &dmg_path,
            sha256_file_hex as fn(&Path) -> Result<String, String>,
        );
        let planned_sign = inside_out_codesign_invocations(&staged_bundle, &opts.identity);
        let planned_verify = inside_out_codesign_verify_invocations(&staged_bundle);
        if let Some(ref cask_path) = opts.cask_out {
            write_validated_cask(cask_path, version, ":no_check", opts.universal.is_some())?;
        }
        println!(
            "bundle-macos: staged {} ({} inside-out sign + {} verify /usr/bin/codesign step(s) run on macOS hosts)",
            staged_bundle.display(),
            planned_sign.len(),
            planned_verify.len()
        );
    }

    Ok(())
}

/// Returns the `.dmg` archive filename for `version`.
#[must_use]
pub fn dmg_filename(version: &str, universal: bool) -> String {
    if universal {
        format!("AeroGrid-{version}-universal.dmg")
    } else {
        format!("AeroGrid-{version}.dmg")
    }
}

/// Builds the strictly ordered release command pipeline for dry-run inspection & unit tests (`C7`).
///
/// Order invariants enforced:
/// - `lipo` runs strictly BEFORE `codesign` (never `lipo` after signing).
/// - `otool -L` runs BEFORE `codesign`.
/// - Inside-out `codesign` signs all nested binaries before `AeroGrid.app`.
/// - `.app` notarization & stapling completes strictly BEFORE `.dmg` creation & `.dmg` notarization.
#[must_use]
pub fn build_release_pipeline_plan(
    opts: &BundleMacOsOptions,
    out_dir: &Path,
    bundle_path: &Path,
    dmg_path: &Path,
) -> Vec<PlannedStep> {
    let mut steps = Vec::new();
    if let Some((ref arm_dir, ref x64_dir)) = opts.universal {
        steps.extend(universal_lipo_steps(
            arm_dir,
            x64_dir,
            &out_dir.join(".lipo-stage"),
        ));
    }
    let macos_dir = bundle_path.join("Contents").join("MacOS");
    for bin in [
        "AeroGridDaemon",
        "aerogrid-watchdog",
        "aerogrid",
        "aerogrid-settings",
    ] {
        steps.push(PlannedStep {
            label: "otool-audit",
            program: "/usr/bin/otool".to_owned(),
            args: vec![
                "-arch".to_owned(),
                "all".to_owned(),
                "-L".to_owned(),
                macos_dir.join(bin).to_string_lossy().into_owned(),
            ],
        });
    }
    for args in inside_out_codesign_invocations(bundle_path, &opts.identity) {
        steps.push(PlannedStep {
            label: "codesign",
            program: "/usr/bin/codesign".to_owned(),
            args,
        });
    }
    for args in inside_out_codesign_verify_invocations(bundle_path) {
        steps.push(PlannedStep {
            label: "codesign-verify",
            program: "/usr/bin/codesign".to_owned(),
            args,
        });
    }
    if let Some(ref profile) = opts.notarize_profile {
        let zip_placeholder = out_dir.join(".notary-stage").join("AeroGrid.app.zip");
        steps.extend(app_notarize_and_staple_steps(
            bundle_path,
            &zip_placeholder,
            profile,
        ));
    }
    if opts.dmg {
        let dmg_stage = out_dir.join(".dmg-stage");
        steps.extend(dmg_create_sign_notarize_steps(
            &dmg_stage,
            dmg_path,
            &opts.identity,
            opts.notarize_profile.as_deref(),
        ));
    }
    steps
}

/// Builds `/usr/bin/lipo -create` + `-info` steps for all Mach-O binaries (`C7`).
#[must_use]
pub fn universal_lipo_steps(arm_dir: &Path, x64_dir: &Path, out_dir: &Path) -> Vec<PlannedStep> {
    let mut steps = Vec::with_capacity(8);
    for bin in [
        "aerogrid-daemon",
        "aerogrid-watchdog",
        "aerogrid",
        "aerogrid-settings",
    ] {
        let arm_bin = arm_dir.join(bin).to_string_lossy().into_owned();
        let x64_bin = x64_dir.join(bin).to_string_lossy().into_owned();
        let out_bin = out_dir.join(bin).to_string_lossy().into_owned();
        steps.push(PlannedStep {
            label: "lipo-create",
            program: "/usr/bin/lipo".to_owned(),
            args: vec![
                "-create".to_owned(),
                arm_bin,
                x64_bin,
                "-output".to_owned(),
                out_bin.clone(),
            ],
        });
        steps.push(PlannedStep {
            label: "lipo-info",
            program: "/usr/bin/lipo".to_owned(),
            args: vec!["-info".to_owned(), out_bin],
        });
    }
    steps
}

/// Builds `.app`-first `ditto` + `xcrun notarytool submit --keychain-profile` + `stapler` steps (`C7`).
#[must_use]
pub fn app_notarize_and_staple_steps(
    bundle_path: &Path,
    zip_path: &Path,
    keychain_profile: &str,
) -> Vec<PlannedStep> {
    let bundle_str = bundle_path.to_string_lossy().into_owned();
    let zip_str = zip_path.to_string_lossy().into_owned();
    vec![
        PlannedStep {
            label: "ditto-zip-app",
            program: "/usr/bin/ditto".to_owned(),
            args: vec![
                "-c".to_owned(),
                "-k".to_owned(),
                "--keepParent".to_owned(),
                bundle_str.clone(),
                zip_str.clone(),
            ],
        },
        PlannedStep {
            label: "notarize-app",
            program: "/usr/bin/xcrun".to_owned(),
            args: vec![
                "notarytool".to_owned(),
                "submit".to_owned(),
                zip_str,
                "--keychain-profile".to_owned(),
                keychain_profile.to_owned(),
                "--wait".to_owned(),
            ],
        },
        PlannedStep {
            label: "staple-app",
            program: "/usr/bin/xcrun".to_owned(),
            args: vec![
                "stapler".to_owned(),
                "staple".to_owned(),
                bundle_str.clone(),
            ],
        },
        PlannedStep {
            label: "staple-validate-app",
            program: "/usr/bin/xcrun".to_owned(),
            args: vec!["stapler".to_owned(), "validate".to_owned(), bundle_str],
        },
    ]
}

/// Builds `.dmg` creation (`hdiutil`), Developer ID signing, and optional notarization/stapling steps (`C7`).
#[must_use]
pub fn dmg_create_sign_notarize_steps(
    stage_dir: &Path,
    dmg_path: &Path,
    identity: &str,
    notarize_profile: Option<&str>,
) -> Vec<PlannedStep> {
    let dmg_str = dmg_path.to_string_lossy().into_owned();
    let mut steps = vec![PlannedStep {
        label: "hdiutil-create-dmg",
        program: "/usr/bin/hdiutil".to_owned(),
        args: vec![
            "create".to_owned(),
            "-volname".to_owned(),
            "AeroGrid".to_owned(),
            "-srcfolder".to_owned(),
            stage_dir.to_string_lossy().into_owned(),
            "-ov".to_owned(),
            "-format".to_owned(),
            "UDZO".to_owned(),
            dmg_str.clone(),
        ],
    }];
    if identity != "-" {
        steps.push(PlannedStep {
            label: "codesign-dmg",
            program: "/usr/bin/codesign".to_owned(),
            args: vec![
                "--force".to_owned(),
                "--sign".to_owned(),
                identity.to_owned(),
                "--timestamp".to_owned(),
                "--".to_owned(),
                dmg_str.clone(),
            ],
        });
    }
    if let Some(profile) = notarize_profile {
        steps.push(PlannedStep {
            label: "notarize-dmg",
            program: "/usr/bin/xcrun".to_owned(),
            args: vec![
                "notarytool".to_owned(),
                "submit".to_owned(),
                dmg_str.clone(),
                "--keychain-profile".to_owned(),
                profile.to_owned(),
                "--wait".to_owned(),
            ],
        });
        steps.push(PlannedStep {
            label: "staple-dmg",
            program: "/usr/bin/xcrun".to_owned(),
            args: vec!["stapler".to_owned(), "staple".to_owned(), dmg_str.clone()],
        });
        steps.push(PlannedStep {
            label: "staple-validate-dmg",
            program: "/usr/bin/xcrun".to_owned(),
            args: vec!["stapler".to_owned(), "validate".to_owned(), dmg_str],
        });
    }
    steps
}

/// Pure cross-platform parser auditing `/usr/bin/otool -arch all -L` output against `TDD.md §11`
/// linkage bans across every architecture slice of single-arch and universal fat Mach-O binaries (`#7`).
#[cfg(any(target_os = "macos", test))]
pub fn audit_otool_linkage(role: MacOsBinaryRole, otool_output: &str) -> Result<(), Vec<String>> {
    let banned = match role {
        MacOsBinaryRole::MainDaemon | MacOsBinaryRole::Settings => BANNED_DAEMON_FRAMEWORKS,
        MacOsBinaryRole::Watchdog | MacOsBinaryRole::Cli => BANNED_HELPER_FRAMEWORKS,
    };
    let mut violations = Vec::new();
    // Skip any binary/slice header line ending with `:` (e.g. `AeroGridDaemon:` or
    // `AeroGridDaemon (architecture x86_64):`) and inspect all linked dylib/framework load commands.
    for line in otool_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.ends_with(':') {
            continue;
        }
        for &fw in banned {
            if trimmed.contains(fw) {
                violations.push(format!(
                    "{role:?} links forbidden framework '{fw}': {trimmed}"
                ));
            }
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(target_os = "macos")]
fn audit_staged_bundle_otool(bundle_path: &Path) -> Result<(), String> {
    let macos_dir = bundle_path.join("Contents").join("MacOS");
    let checks = [
        (
            MacOsBinaryRole::MainDaemon,
            macos_dir.join("AeroGridDaemon"),
        ),
        (
            MacOsBinaryRole::Watchdog,
            macos_dir.join("aerogrid-watchdog"),
        ),
        (MacOsBinaryRole::Cli, macos_dir.join("aerogrid")),
        (
            MacOsBinaryRole::Settings,
            macos_dir.join("aerogrid-settings"),
        ),
    ];
    let mut all_violations = Vec::new();
    for (role, path) in checks {
        let path_str = path.to_string_lossy().into_owned();
        let out = run_cmd_capture("/usr/bin/otool", &["-arch", "all", "-L", &path_str])?;
        if let Err(v) = audit_otool_linkage(role, &out) {
            all_violations.extend(v);
        }
    }
    if all_violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "otool -L linkage audit failed:\n  - {}",
            all_violations.join("\n  - ")
        ))
    }
}

#[cfg(target_os = "macos")]
fn notarize_and_staple_app_bundle(bundle_path: &Path, profile: &str) -> Result<(), String> {
    let tmp = tempfile::tempdir()
        .map_err(|err| format!("failed to create notarization tempdir: {err}"))?;
    let zip_path = tmp.path().join("AeroGrid.app.zip");
    for step in app_notarize_and_staple_steps(bundle_path, &zip_path, profile) {
        let refs: Vec<&str> = step.args.iter().map(String::as_str).collect();
        run_cmd(&step.program, &refs)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn build_and_finalize_dmg(
    stapled_bundle: &Path,
    dmg_path: &Path,
    identity: &str,
    notarize_profile: Option<&str>,
) -> Result<(), String> {
    let tmp = tempfile::tempdir()
        .map_err(|err| format!("failed to create dmg staging tempdir: {err}"))?;
    let stage_app = tmp.path().join("AeroGrid.app");
    let src_str = stapled_bundle.to_string_lossy().into_owned();
    let dst_str = stage_app.to_string_lossy().into_owned();
    // Use `/usr/bin/ditto` so code signature extended attributes & stapled ticket survive intact!
    run_cmd("/usr/bin/ditto", &[&src_str, &dst_str])?;
    std::os::unix::fs::symlink("/Applications", tmp.path().join("Applications")).map_err(
        |err| format!("failed to create /Applications symlink in dmg staging dir: {err}"),
    )?;
    for step in dmg_create_sign_notarize_steps(tmp.path(), dmg_path, identity, notarize_profile) {
        let refs: Vec<&str> = step.args.iter().map(String::as_str).collect();
        run_cmd(&step.program, &refs)?;
    }
    Ok(())
}

/// Renders a validated Homebrew Cask (`packaging/homebrew/aerogrid.rb`) matching `TDD.md §11` (`C7`, `H5`).
#[must_use]
pub fn render_homebrew_cask(version: &str, sha256_token: &str, universal: bool) -> String {
    let suffix = if universal { "-universal" } else { "" };
    format!(
        r##"cask "aerogrid" do
  version "{version}"
  sha256 {sha256_token}

  url "https://github.com/accolver/aerogrid/releases/download/v#{{version}}/AeroGrid-#{{version}}{suffix}.dmg"
  name "AeroGrid"
  desc "Cross-platform AeroSpace-compatible tiling window manager"
  homepage "https://github.com/accolver/aerogrid"

  depends_on macos: ">= :ventura"

  app "AeroGrid.app"
  binary "#{{appdir}}/AeroGrid.app/Contents/MacOS/aerogrid"

  uninstall quit: "io.aerogrid.daemon"

  # Strictly state/cache paths only; never delete ~/.aerogrid.toml or ~/.config/aerogrid/.
  zap trash: [
    "~/Library/Application Support/io.aerogrid",
    "~/Library/Caches/io.aerogrid.daemon",
    "~/.local/state/aerogrid",
  ]
end
"##
    )
}

/// Validates Homebrew Cask invariants (`TDD.md §11`, Review #1 `H5`):
/// - Requires `depends_on macos: ">= :ventura"`, `app "AeroGrid.app"`, `uninstall quit:`.
/// - Forbids quarantine bypass hacks (`xattr`, `com.apple.quarantine`).
/// - Forbids deleting user config files (`~/.aerogrid.toml`, `~/.config/aerogrid`) in `zap trash:`.
pub fn validate_homebrew_cask(cask: &str) -> Result<(), String> {
    for required in [
        "depends_on macos: \">= :ventura\"",
        "app \"AeroGrid.app\"",
        "binary \"#{appdir}/AeroGrid.app/Contents/MacOS/aerogrid\"",
        "uninstall quit: \"io.aerogrid.daemon\"",
    ] {
        if !cask.contains(required) {
            return Err(format!(
                "Homebrew Cask missing required stanza `{required}`"
            ));
        }
    }
    for forbidden in ["xattr", "com.apple.quarantine", "no_quarantine"] {
        if cask.contains(forbidden) {
            return Err(format!(
                "Homebrew Cask must never include quarantine bypass `{forbidden}`"
            ));
        }
    }
    // Check non-comment lines inside `zap trash:` never delete user config files.
    if let Some((_, after_zap)) = cask.split_once("zap trash:") {
        for line in after_zap.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if [
                ".aerogrid.toml",
                ".config/aerogrid",
                ".aerospace.toml",
                ".config/aerospace",
            ]
            .iter()
            .any(|name| trimmed.contains(name))
            {
                return Err(format!(
                    "Homebrew Cask `zap trash:` must NEVER delete user config files: {trimmed}"
                ));
            }
        }
    }
    Ok(())
}

/// Renders `Contents/Info.plist` for `AeroGrid.app` (`TDD.md §11`).
#[must_use]
pub fn render_info_plist(version: &str, release: bool) -> String {
    let bundle_id = if release {
        "io.aerogrid.daemon"
    } else {
        "io.aerogrid.daemon.debug"
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>AeroGrid</string>
    <key>CFBundleExecutable</key>
    <string>AeroGridDaemon</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>AeroGrid</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{version}</string>
    <key>CFBundleVersion</key>
    <string>{version}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
"#
    )
}

/// Returns the strictly inside-out `/usr/bin/codesign` argument sequences (`AGENTS.md §4`, `TDD.md §11`).
///
/// Order:
/// 1. `Contents/MacOS/aerogrid-watchdog` (`--identifier io.aerogrid.watchdog`)
/// 2. `Contents/MacOS/aerogrid` (`--identifier io.aerogrid.cli`)
/// 3. `Contents/MacOS/aerogrid-settings` (`--identifier io.aerogrid.settings`)
/// 4. `AeroGrid.app` (enclosing bundle & `CFBundleExecutable` seal — no `app-sandbox=false` entitlement)
#[must_use]
pub fn inside_out_codesign_invocations(bundle_path: &Path, identity: &str) -> Vec<Vec<String>> {
    let macos_dir = bundle_path.join("Contents").join("MacOS");
    let targets = [
        (
            macos_dir.join("aerogrid-watchdog"),
            Some("io.aerogrid.watchdog"),
        ),
        (macos_dir.join("aerogrid"), Some("io.aerogrid.cli")),
        (
            macos_dir.join("aerogrid-settings"),
            Some("io.aerogrid.settings"),
        ),
        (bundle_path.to_path_buf(), None),
    ];
    targets
        .into_iter()
        .map(|(target, explicit_id)| {
            let mut args = vec![
                "--force".to_owned(),
                "--sign".to_owned(),
                identity.to_owned(),
            ];
            if let Some(id) = explicit_id {
                args.push("--identifier".to_owned());
                args.push(id.to_owned());
            }
            if identity != "-" {
                args.push("--options".to_owned());
                args.push("runtime".to_owned());
                args.push("--timestamp".to_owned());
            }
            args.push("--".to_owned());
            args.push(target.to_string_lossy().into_owned());
            args
        })
        .collect()
}

/// Returns strictly inside-out `/usr/bin/codesign --verify --strict` invocations verifying both
/// nested Mach-O helpers and the outer `.app` bundle seal (`M7`, `L5`).
#[must_use]
pub fn inside_out_codesign_verify_invocations(bundle_path: &Path) -> Vec<Vec<String>> {
    let macos_dir = bundle_path.join("Contents").join("MacOS");
    let targets = [
        macos_dir.join("aerogrid-watchdog"),
        macos_dir.join("aerogrid"),
        macos_dir.join("aerogrid-settings"),
        bundle_path.to_path_buf(),
    ];
    targets
        .into_iter()
        .map(|target| {
            vec![
                "--verify".to_owned(),
                "--strict".to_owned(),
                "--verbose=2".to_owned(),
                "--".to_owned(),
                target.to_string_lossy().into_owned(),
            ]
        })
        .collect()
}

/// Stages `AeroGrid.app` into `out_dir` from compiled binaries in `bin_dir`.
pub fn stage_macos_app_bundle(
    bin_dir: &Path,
    out_dir: &Path,
    version: &str,
    release: bool,
) -> Result<PathBuf, String> {
    let bundle_path = out_dir.join("AeroGrid.app");
    let contents_dir = bundle_path.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");

    if bundle_path.exists() {
        fs::remove_dir_all(&bundle_path).map_err(|err| {
            format!(
                "failed to clean existing bundle '{}': {err}",
                bundle_path.display()
            )
        })?;
    }
    fs::create_dir_all(&macos_dir).map_err(|err| {
        format!(
            "failed to create bundle directory '{}': {err}",
            macos_dir.display()
        )
    })?;
    fs::create_dir_all(&resources_dir).map_err(|err| {
        format!(
            "failed to create bundle resources directory '{}': {err}",
            resources_dir.display()
        )
    })?;

    let plist_path = contents_dir.join("Info.plist");
    fs::write(&plist_path, render_info_plist(version, release))
        .map_err(|err| format!("failed to write '{}': {err}", plist_path.display()))?;

    let icon_path = resources_dir.join("AppIcon.icns");
    fs::write(&icon_path, MACOS_APP_ICON_ICNS)
        .map_err(|err| format!("failed to write '{}': {err}", icon_path.display()))?;

    let copies = [
        ("aerogrid-daemon", "AeroGridDaemon"),
        ("aerogrid-watchdog", "aerogrid-watchdog"),
        ("aerogrid", "aerogrid"),
        ("aerogrid-settings", "aerogrid-settings"),
    ];
    for (src_name, dst_name) in copies {
        let src = bin_dir.join(src_name);
        if !src.is_file() {
            return Err(format!(
                "required binary '{}' not found (run cargo build first)",
                src.display()
            ));
        }
        let dst = macos_dir.join(dst_name);
        fs::copy(&src, &dst).map_err(|err| {
            format!(
                "failed to copy '{}' -> '{}': {err}",
                src.display(),
                dst.display()
            )
        })?;
        set_executable_mode(&dst)?;
    }

    Ok(bundle_path)
}

#[cfg(unix)]
fn set_executable_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let mut perms = fs::metadata(path)
        .map_err(|err| format!("failed to stat '{}': {err}", path.display()))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
        .map_err(|err| format!("failed to chmod 0755 '{}': {err}", path.display()))
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn set_executable_mode(_path: &Path) -> Result<(), String> {
    Ok(())
}

// Keep `run_cmd_capture` used on non-macOS hosts as well without warnings.
#[cfg(not(target_os = "macos"))]
const _: fn(&str, &[&str]) -> Result<String, String> = run_cmd_capture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_out_codesign_never_uses_deep_sets_helper_ids_and_signs_before_bundle() {
        let bundle = Path::new("/tmp/AeroGrid.app");
        let invocations = inside_out_codesign_invocations(bundle, "-");
        assert_eq!(invocations.len(), 4);
        for args in &invocations {
            assert!(
                !args.iter().any(|a| a.contains("deep")),
                "codesign must NEVER use recursive deep signing: {args:?}"
            );
            assert!(
                !args.iter().any(|a| a.contains("entitlements")),
                "must NOT attach app-sandbox=false entitlements: {args:?}"
            );
        }
        assert!(invocations[0].contains(&"io.aerogrid.watchdog".to_owned()));
        assert_eq!(
            invocations[0].last().map(Path::new),
            Some(bundle.join("Contents/MacOS/aerogrid-watchdog").as_path())
        );
        assert!(invocations[1].contains(&"io.aerogrid.cli".to_owned()));
        assert_eq!(
            invocations[1].last().map(Path::new),
            Some(bundle.join("Contents/MacOS/aerogrid").as_path())
        );
        assert!(invocations[2].contains(&"io.aerogrid.settings".to_owned()));
        assert_eq!(
            invocations[2].last().map(Path::new),
            Some(bundle.join("Contents/MacOS/aerogrid-settings").as_path())
        );
        assert!(!invocations[3].contains(&"--identifier".to_owned()));
        assert_eq!(invocations[3].last().map(Path::new), Some(bundle));

        let dev_id = inside_out_codesign_invocations(bundle, "Developer ID Application: Test");
        assert!(dev_id[0].contains(&"--options".to_owned()));
        assert!(dev_id[0].contains(&"runtime".to_owned()));
        assert!(dev_id[0].contains(&"--timestamp".to_owned()));
        assert!(dev_id[0].contains(&"--".to_owned()));

        let verifications = inside_out_codesign_verify_invocations(bundle);
        assert_eq!(verifications.len(), 4);
        assert_eq!(verifications[2].last(), invocations[2].last());
        assert!(verifications[0].contains(&"--strict".to_owned()));
        assert!(verifications[0].contains(&"--".to_owned()));
    }

    #[test]
    fn release_pipeline_enforces_lipo_before_codesign_and_app_notarize_before_dmg() {
        let opts = parse_bundle_macos_args(&[
            "--release".to_owned(),
            "--universal".to_owned(),
            "/stage/arm64".to_owned(),
            "/stage/x64".to_owned(),
            "--identity".to_owned(),
            "Developer ID Application: AeroGrid (TEAMID)".to_owned(),
            "--notarize".to_owned(),
            "aerogrid-notary".to_owned(),
            "--dmg".to_owned(),
            "--version".to_owned(),
            "0.3.0".to_owned(),
            "--dry-run".to_owned(),
        ]);
        assert!(opts.is_ok(), "valid release flags rejected: {opts:?}");
        let Ok(opts) = opts else { return };

        let plan = build_release_pipeline_plan(
            &opts,
            Path::new("/stage/out"),
            Path::new("/stage/out/AeroGrid.app"),
            Path::new("/stage/out/AeroGrid-0.3.0-universal.dmg"),
        );
        let labels: Vec<&str> = plan.iter().map(|s| s.label).collect();
        let last_lipo = labels.iter().rposition(|l| l.starts_with("lipo-"));
        let first_otool = labels.iter().position(|l| *l == "otool-audit");
        let first_codesign = labels.iter().position(|l| *l == "codesign");
        let staple_app = labels.iter().position(|l| *l == "staple-app");
        let create_dmg = labels.iter().position(|l| *l == "hdiutil-create-dmg");
        let staple_dmg = labels.iter().position(|l| *l == "staple-dmg");

        assert!(
            last_lipo < first_otool,
            "lipo must precede otool audit: {labels:?}"
        );
        assert!(
            first_otool < first_codesign,
            "otool audit must precede codesign: {labels:?}"
        );
        assert!(
            first_codesign < staple_app,
            "codesign must precede .app notarization/stapling: {labels:?}"
        );
        assert!(
            staple_app < create_dmg,
            ".app MUST be stapled BEFORE creating .dmg (`C7`): {labels:?}"
        );
        assert!(
            create_dmg < staple_dmg,
            ".dmg creation must precede .dmg stapling: {labels:?}"
        );

        // Verify notarytool strictly uses `--keychain-profile` and never `--password` / `--apple-id`.
        for step in &plan {
            if step.args.iter().any(|a| a == "notarytool") {
                assert!(step.args.contains(&"--keychain-profile".to_owned()));
                assert!(!step.args.contains(&"--password".to_owned()));
                assert!(!step.args.contains(&"--apple-id".to_owned()));
            }
        }
    }

    #[test]
    fn otool_linkage_audit_enforces_all_10_helper_bans_and_daemon_bans() {
        let clean_daemon = "\
AeroGridDaemon:
\t/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit (compatibility version 45.0.0)
\t/System/Library/Frameworks/Carbon.framework/Versions/A/Carbon (compatibility version 2.0.0)
\t/System/Library/Frameworks/CoreAudio.framework/Versions/A/CoreAudio (compatibility version 1.0.0)
\t/System/Library/Frameworks/AudioToolbox.framework/Versions/A/AudioToolbox (compatibility version 1.0.0)
\t/System/Library/Frameworks/IOKit.framework/Versions/A/IOKit (compatibility version 1.0.0)
\t/System/Library/Frameworks/ServiceManagement.framework/Versions/A/ServiceManagement (compatibility version 1.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)
";
        assert!(audit_otool_linkage(MacOsBinaryRole::MainDaemon, clean_daemon).is_ok());
        assert!(audit_otool_linkage(MacOsBinaryRole::Settings, clean_daemon).is_ok());

        let bad_daemon = "\
AeroGridDaemon:
\t/System/Library/Frameworks/ScreenCaptureKit.framework/Versions/A/ScreenCaptureKit
\t/System/Library/Frameworks/Carbon.framework/Versions/A/Frameworks/HIToolbox.framework/Versions/A/HIToolbox
";
        let Err(err) = audit_otool_linkage(MacOsBinaryRole::MainDaemon, bad_daemon) else {
            panic!("expected otool audit failure for bad_daemon");
        };
        assert_eq!(err.len(), 2, "got {err:?}");
        assert!(audit_otool_linkage(MacOsBinaryRole::Settings, bad_daemon).is_err());

        let clean_helper = "\
aerogrid-watchdog:
\t/usr/lib/libiconv.2.dylib (compatibility version 7.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)
";
        assert!(audit_otool_linkage(MacOsBinaryRole::Watchdog, clean_helper).is_ok());
        assert!(audit_otool_linkage(MacOsBinaryRole::Cli, clean_helper).is_ok());

        // Every single one of the 10 banned frameworks must fail both Watchdog and Cli audits.
        for &fw in BANNED_HELPER_FRAMEWORKS {
            let bad = format!("helper:\n\t/System/Library/Frameworks/{fw}/Versions/A/Bin\n");
            assert!(
                audit_otool_linkage(MacOsBinaryRole::Watchdog, &bad).is_err(),
                "watchdog should reject {fw}"
            );
            assert!(
                audit_otool_linkage(MacOsBinaryRole::Cli, &bad).is_err(),
                "cli should reject {fw}"
            );
        }

        // Universal fat Mach-O (`otool -arch all -L`): clean arm64 slice + poisoned x86_64 slice MUST FAIL (`#7`)!
        let fat_poisoned = "\
AeroGridDaemon (architecture arm64):
\t/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit (compatibility version 45.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)
AeroGridDaemon (architecture x86_64):
\t/System/Library/Frameworks/ScreenCaptureKit.framework/Versions/A/ScreenCaptureKit (compatibility version 1.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)
";
        let Err(fat_err) = audit_otool_linkage(MacOsBinaryRole::MainDaemon, fat_poisoned) else {
            panic!("expected universal fat Mach-O x86_64 poison to fail audit");
        };
        assert_eq!(fat_err.len(), 1);
        assert!(fat_err[0].contains("ScreenCaptureKit.framework"));
    }

    #[test]
    fn homebrew_cask_template_and_validator_preserve_user_config_and_reject_quarantine_hacks() {
        let generated = render_homebrew_cask("0.3.0", "\"deadbeef\"", true);
        assert!(
            validate_homebrew_cask(&generated).is_ok(),
            "generated cask invalid"
        );

        let committed = include_str!("../../packaging/homebrew/aerogrid.rb");
        assert_eq!(
            committed.trim(),
            render_homebrew_cask(env!("CARGO_PKG_VERSION"), ":no_check", true).trim()
        );
        assert!(generated.contains("app \"AeroGrid.app\""));
        assert!(
            validate_homebrew_cask(committed).is_ok(),
            "committed packaging/homebrew/aerogrid.rb failed validation"
        );

        let bad_zap = format!("{generated}\n  zap trash: [\n    \"~/.aerogrid.toml\",\n  ]\n");
        assert!(validate_homebrew_cask(&bad_zap).is_err());

        let bad_quarantine =
            format!("{generated}\n  postflight do\n    system_command \"xattr\"\n  end\n");
        assert!(validate_homebrew_cask(&bad_quarantine).is_err());
    }

    #[test]
    fn stage_macos_app_bundle_creates_expected_layout_and_info_plist() {
        let tmp = tempfile::tempdir();
        assert!(tmp.is_ok());
        let Ok(tmp) = tmp else {
            return;
        };
        let bin_dir = tmp.path().join("bins");
        let out_dir = tmp.path().join("out");
        assert!(fs::create_dir_all(&bin_dir).is_ok());
        for bin in [
            "aerogrid-daemon",
            "aerogrid-watchdog",
            "aerogrid",
            "aerogrid-settings",
        ] {
            assert!(fs::write(bin_dir.join(bin), b"fake-macho").is_ok());
        }

        let staged = stage_macos_app_bundle(&bin_dir, &out_dir, "0.3.0", false);
        assert!(staged.is_ok(), "staging failed: {staged:?}");
        let Ok(bundle) = staged else {
            return;
        };
        assert!(bundle.join("Contents/MacOS/AeroGridDaemon").is_file());
        assert!(bundle.join("Contents/MacOS/aerogrid-watchdog").is_file());
        assert!(bundle.join("Contents/MacOS/aerogrid").is_file());
        assert!(bundle.join("Contents/MacOS/aerogrid-settings").is_file());
        let icon_path = bundle.join("Contents/Resources/AppIcon.icns");
        assert!(icon_path.is_file());
        let icns = fs::read(&icon_path).unwrap_or_default();
        assert!(icns.len() > 16);
        assert_eq!(&icns[0..4], b"icns");
        let declared_len = u32::from_be_bytes([icns[4], icns[5], icns[6], icns[7]]) as usize;
        assert_eq!(declared_len, icns.len());
        let mut pos = 8usize;
        let mut seen_tags: Vec<([u8; 4], u32, u32)> = Vec::new();
        while pos + 8 <= icns.len() {
            let tag = [icns[pos], icns[pos + 1], icns[pos + 2], icns[pos + 3]];
            let chunk_len =
                u32::from_be_bytes([icns[pos + 4], icns[pos + 5], icns[pos + 6], icns[pos + 7]])
                    as usize;
            assert!(chunk_len >= 32 && pos + chunk_len <= icns.len());
            let png = &icns[pos + 8..pos + chunk_len];
            assert_eq!(
                &png[0..8],
                b"\x89PNG\r\n\x1a\n",
                "chunk {tag:?} must contain PNG payload"
            );
            let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
            let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
            seen_tags.push((tag, width, height));
            pos += chunk_len;
        }
        assert_eq!(pos, icns.len());
        let expected_chunks: [([u8; 4], u32); 11] = [
            (*b"icp4", 16),
            (*b"icp5", 32),
            (*b"ic11", 32),
            (*b"icp6", 64),
            (*b"ic12", 64),
            (*b"ic07", 128),
            (*b"ic13", 256),
            (*b"ic08", 256),
            (*b"ic14", 512),
            (*b"ic09", 512),
            (*b"ic10", 1024),
        ];
        for (req_tag, req_dim) in expected_chunks {
            assert!(
                seen_tags
                    .iter()
                    .any(|&(tag, w, h)| tag == req_tag && w == req_dim && h == req_dim),
                "missing or mismatched ICNS chunk {:?} ({req_dim}x{req_dim}): {seen_tags:?}",
                std::str::from_utf8(&req_tag).unwrap_or("?")
            );
        }

        let plist = fs::read_to_string(bundle.join("Contents/Info.plist"));
        assert!(plist.is_ok());
        let plist = plist.unwrap_or_default();
        assert!(plist.contains("<string>AeroGridDaemon</string>"));
        assert!(plist.contains("<key>CFBundleIconFile</key>\n    <string>AppIcon</string>"));
        assert!(plist.contains("<string>io.aerogrid.daemon.debug</string>"));
        assert!(plist.contains("<key>LSUIElement</key>\n    <true/>"));

        let rel_plist = render_info_plist("0.3.0", true);
        assert!(rel_plist.contains("<string>io.aerogrid.daemon</string>"));
        assert!(rel_plist.contains("<key>CFBundleIconFile</key>\n    <string>AppIcon</string>"));
    }

    #[test]
    fn parse_bundle_macos_args_rejects_notarize_with_adhoc_identity_and_bad_versions() {
        assert!(
            parse_bundle_macos_args(&[
                "--notarize".to_owned(),
                "my-profile".to_owned(),
                "--identity".to_owned(),
                "-".to_owned(),
            ])
            .is_err()
        );
        // `--release --cask-out` without `--dmg` must fail so releases never emit `sha256 :no_check` (`#13`).
        assert!(
            parse_bundle_macos_args(&[
                "--release".to_owned(),
                "--cask-out".to_owned(),
                "/tmp/aerogrid.rb".to_owned(),
            ])
            .is_err()
        );
        // Same combination with `--dry-run` is allowed for pipeline preview.
        assert!(
            parse_bundle_macos_args(&[
                "--release".to_owned(),
                "--cask-out".to_owned(),
                "/tmp/aerogrid.rb".to_owned(),
                "--dry-run".to_owned(),
            ])
            .is_ok()
        );
        assert!(parse_bundle_macos_args(&["--version".to_owned(), "../evil".to_owned()]).is_err());
        assert!(parse_bundle_macos_args(&["--bogus".to_owned()]).is_err());
    }
}
