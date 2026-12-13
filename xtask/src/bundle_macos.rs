//! macOS `.app` bundle staging and strictly inside-out `codesign` helper (`cargo xtask bundle-macos`).
//!
//! Produces `AeroSpaceRS.app` matching `TDD.md §10.2, §11` and `AGENTS.md §4`:
//! - `Contents/Info.plist` (`CFBundleExecutable = AeroSpaceRS`, `LSUIElement = true`)
//! - `Contents/MacOS/AeroSpaceRS` (copied from `aerospaced`)
//! - `Contents/MacOS/aerospaced-watchdog` (zero-AX/zero-AppKit Layer-2 pipe monitor)
//! - `Contents/MacOS/aerospace` (thin IPC CLI)
//! - Signed strictly **inside-out** (`aerospaced-watchdog` -> `aerospace` -> `AeroSpaceRS.app`)
//!   using `/usr/bin/codesign` (NEVER `--deep`, `AGENTS.md §4`) and verified via
//!   `/usr/bin/codesign --verify --strict --verbose=2`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{load_cargo_metadata, run_cmd};

/// Bundle staging options parsed from `cargo xtask bundle-macos [...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleMacOsOptions {
    pub release: bool,
    pub skip_build: bool,
    pub out_dir: Option<PathBuf>,
    pub identity: String,
}

impl Default for BundleMacOsOptions {
    fn default() -> Self {
        Self {
            release: false,
            skip_build: false,
            out_dir: None,
            identity: env::var("AEROSPACE_CODESIGN_IDENTITY").unwrap_or_else(|_| "-".to_owned()),
        }
    }
}

/// Parses CLI flags after `bundle-macos`.
pub fn parse_bundle_macos_args(args: &[String]) -> Result<BundleMacOsOptions, String> {
    let mut opts = BundleMacOsOptions::default();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--release" => opts.release = true,
            "--skip-build" => opts.skip_build = true,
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
                opts.identity.clone_from(id);
            }
            other => {
                return Err(format!("unknown bundle-macos argument '{other}'"));
            }
        }
        idx += 1;
    }
    Ok(opts)
}

/// Entrypoint for `cargo xtask bundle-macos`.
pub fn run_bundle_macos(args: &[String]) -> Result<(), String> {
    let opts = parse_bundle_macos_args(args)?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let metadata = load_cargo_metadata(&cargo)?;

    if !opts.skip_build {
        let mut build_args = vec![
            "build",
            "--locked",
            "--bin",
            "aerospaced",
            "--bin",
            "aerospaced-watchdog",
            "--bin",
            "aerospace",
        ];
        if opts.release {
            build_args.push("--release");
        }
        run_cmd(&cargo, &build_args)?;
    }

    let profile_dir = if opts.release { "release" } else { "debug" };
    let target_root = if metadata.target_directory.as_os_str().is_empty() {
        metadata.workspace_root.join("target")
    } else {
        metadata.target_directory
    };
    let bin_dir = target_root.join(profile_dir);
    let out_dir = opts.out_dir.unwrap_or_else(|| bin_dir.clone());
    let version = env!("CARGO_PKG_VERSION");

    let bundle_path = stage_macos_app_bundle(&bin_dir, &out_dir, version, opts.release)?;

    #[cfg(target_os = "macos")]
    {
        for sign_args in inside_out_codesign_invocations(&bundle_path, &opts.identity) {
            let refs: Vec<&str> = sign_args.iter().map(String::as_str).collect();
            run_cmd("/usr/bin/codesign", &refs)?;
        }
        // Verify nested helper binaries AND the outer `.app` bundle seal individually (`M7`).
        for verify_args in inside_out_codesign_verify_invocations(&bundle_path) {
            let refs: Vec<&str> = verify_args.iter().map(String::as_str).collect();
            run_cmd("/usr/bin/codesign", &refs)?;
        }
        println!(
            "bundle-macos: OK (staged, inside-out signed, and verified {})",
            bundle_path.display()
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let planned_sign = inside_out_codesign_invocations(&bundle_path, &opts.identity);
        let planned_verify = inside_out_codesign_verify_invocations(&bundle_path);
        println!(
            "bundle-macos: staged {} ({} inside-out sign + {} verify /usr/bin/codesign step(s) run on macOS hosts)",
            bundle_path.display(),
            planned_sign.len(),
            planned_verify.len()
        );
    }

    Ok(())
}

/// Renders `Contents/Info.plist` for `AeroSpaceRS.app` (`TDD.md §11`).
#[must_use]
pub fn render_info_plist(version: &str, release: bool) -> String {
    let bundle_id = if release {
        "io.aerospace-rs.daemon"
    } else {
        "io.aerospace-rs.daemon.debug"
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
    <string>AeroSpaceRS</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>AeroSpaceRS</string>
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
/// 1. `Contents/MacOS/aerospaced-watchdog` (innermost helper)
/// 2. `Contents/MacOS/aerospace` (bundled thin CLI)
/// 3. `AeroSpaceRS.app` (enclosing bundle & `CFBundleExecutable` seal)
#[must_use]
pub fn inside_out_codesign_invocations(bundle_path: &Path, identity: &str) -> Vec<Vec<String>> {
    let macos_dir = bundle_path.join("Contents").join("MacOS");
    let targets = [
        macos_dir.join("aerospaced-watchdog"),
        macos_dir.join("aerospace"),
        bundle_path.to_path_buf(),
    ];
    targets
        .into_iter()
        .map(|target| {
            let mut args = vec![
                "--force".to_owned(),
                "--sign".to_owned(),
                identity.to_owned(),
            ];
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
        macos_dir.join("aerospaced-watchdog"),
        macos_dir.join("aerospace"),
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

/// Stages `AeroSpaceRS.app` into `out_dir` from compiled binaries in `bin_dir`.
pub fn stage_macos_app_bundle(
    bin_dir: &Path,
    out_dir: &Path,
    version: &str,
    release: bool,
) -> Result<PathBuf, String> {
    let bundle_path = out_dir.join("AeroSpaceRS.app");
    let contents_dir = bundle_path.join("Contents");
    let macos_dir = contents_dir.join("MacOS");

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

    let plist_path = contents_dir.join("Info.plist");
    fs::write(&plist_path, render_info_plist(version, release))
        .map_err(|err| format!("failed to write '{}': {err}", plist_path.display()))?;

    let copies = [
        ("aerospaced", "AeroSpaceRS"),
        ("aerospaced-watchdog", "aerospaced-watchdog"),
        ("aerospace", "aerospace"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_out_codesign_never_uses_deep_and_signs_helpers_before_bundle() {
        let bundle = Path::new("/tmp/AeroSpaceRS.app");
        let invocations = inside_out_codesign_invocations(bundle, "-");
        assert_eq!(invocations.len(), 3);
        for args in &invocations {
            assert!(
                !args.iter().any(|a| a.contains("deep")),
                "codesign must NEVER use recursive deep signing: {args:?}"
            );
        }
        assert!(
            invocations[0]
                .last()
                .is_some_and(|p| p.ends_with("Contents/MacOS/aerospaced-watchdog"))
        );
        assert!(
            invocations[1]
                .last()
                .is_some_and(|p| p.ends_with("Contents/MacOS/aerospace"))
        );
        assert!(
            invocations[2]
                .last()
                .is_some_and(|p| p.ends_with("AeroSpaceRS.app"))
        );

        let dev_id = inside_out_codesign_invocations(bundle, "Developer ID Application: Test");
        assert!(dev_id[0].contains(&"--options".to_owned()));
        assert!(dev_id[0].contains(&"runtime".to_owned()));
        assert!(dev_id[0].contains(&"--timestamp".to_owned()));
        assert!(dev_id[0].contains(&"--".to_owned()));

        let verifications = inside_out_codesign_verify_invocations(bundle);
        assert_eq!(verifications.len(), 3);
        assert!(verifications[0].contains(&"--strict".to_owned()));
        assert!(verifications[0].contains(&"--".to_owned()));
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
        for bin in ["aerospaced", "aerospaced-watchdog", "aerospace"] {
            assert!(fs::write(bin_dir.join(bin), b"fake-macho").is_ok());
        }

        let staged = stage_macos_app_bundle(&bin_dir, &out_dir, "0.2.0", false);
        assert!(staged.is_ok(), "staging failed: {staged:?}");
        let Ok(bundle) = staged else {
            return;
        };
        assert!(bundle.join("Contents/MacOS/AeroSpaceRS").is_file());
        assert!(bundle.join("Contents/MacOS/aerospaced-watchdog").is_file());
        assert!(bundle.join("Contents/MacOS/aerospace").is_file());

        let plist = fs::read_to_string(bundle.join("Contents/Info.plist"));
        assert!(plist.is_ok());
        let plist = plist.unwrap_or_default();
        assert!(plist.contains("<string>AeroSpaceRS</string>"));
        assert!(plist.contains("<string>io.aerospace-rs.daemon.debug</string>"));
        assert!(plist.contains("<key>LSUIElement</key>\n    <true/>"));

        let rel_plist = render_info_plist("0.2.0", true);
        assert!(rel_plist.contains("<string>io.aerospace-rs.daemon</string>"));
    }

    #[test]
    fn parse_bundle_macos_args_accepts_release_out_dir_identity_and_rejects_unknown() {
        let parsed = parse_bundle_macos_args(&[
            "--release".to_owned(),
            "--skip-build".to_owned(),
            "--out-dir".to_owned(),
            "/opt/stage".to_owned(),
            "--identity".to_owned(),
            "-".to_owned(),
        ]);
        assert!(parsed.is_ok());
        let Ok(opts) = parsed else {
            return;
        };
        assert!(opts.release);
        assert!(opts.skip_build);
        assert_eq!(opts.out_dir, Some(PathBuf::from("/opt/stage")));
        assert_eq!(opts.identity, "-");

        assert!(parse_bundle_macos_args(&["--bogus".to_owned()]).is_err());
    }
}
