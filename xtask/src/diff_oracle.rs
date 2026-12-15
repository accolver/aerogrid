//! L3 Upstream Differential Oracle driver (`cargo xtask diff-oracle`).
//!
//! Responsibilities (`TDD.md §1.3, §12.1 L3`, Review #2 `H9`):
//! 1. Verifies `tests/differential/upstream-a35cf19.patch` byte-for-byte against
//!    `tests/differential/upstream-a35cf19.patch.sha256`.
//! 2. Runs `AeroGrid`'s Rust L3 scenario test (`l3_differential_oracle`) capturing normalized JSON.
//! 3. When given `--swift-bin <path>` or `--upstream-dir <path>` (or running full mode on macOS
//!    with `swift` available), applies the verified patch, runs upstream `a35cf19` `DifferentialOracle`,
//!    and enforces **bidirectional allowlist verification**:
//!    - Unallowlisted divergence -> **FAIL**.
//!    - Stale allowlist entry where upstream and `AeroGrid` actually matched identically -> **FAIL**.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::sha256::sha256_file_hex;
use crate::{load_cargo_metadata, run_cmd, run_cmd_capture};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DiffOracleOptions {
    pub rust_only: bool,
    pub upstream_dir: Option<PathBuf>,
    pub swift_bin: Option<PathBuf>,
}

pub fn parse_diff_oracle_args(args: &[String]) -> Result<DiffOracleOptions, String> {
    let mut opts = DiffOracleOptions::default();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--rust-only" => opts.rust_only = true,
            "--upstream-dir" => {
                idx += 1;
                let dir = args
                    .get(idx)
                    .ok_or_else(|| "--upstream-dir requires a path".to_owned())?;
                opts.upstream_dir = Some(PathBuf::from(dir));
            }
            "--swift-bin" => {
                idx += 1;
                let bin = args
                    .get(idx)
                    .ok_or_else(|| "--swift-bin requires an executable path".to_owned())?;
                opts.swift_bin = Some(PathBuf::from(bin));
            }
            other => return Err(format!("unknown diff-oracle argument '{other}'")),
        }
        idx += 1;
    }
    Ok(opts)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleOutput {
    pub id: String,
    pub config_errors: usize,
    pub config_warnings: usize,
    pub exit_codes: Vec<i32>,
    pub stdouts: Vec<String>,
    pub stderrs: Vec<String>,
    pub focused_workspace: String,
    pub focused_window: Option<u64>,
    pub window_rects: BTreeMap<String, OutputRect>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AllowlistDoc {
    pub upstream_commit: String,
    pub patch_file: String,
    pub patch_sha256_file: String,
    pub entries: Vec<AllowlistEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AllowlistEntry {
    pub scenario_id: String,
    pub tdd_ref: String,
    pub classification: String,
    pub rationale: String,
    pub diverging_fields: Vec<String>,
}

/// Verifies `upstream-a35cf19.patch` matches its committed `.sha256` digest verbatim.
pub fn verify_patch_sha256(
    workspace_root: &Path,
    allowlist: &AllowlistDoc,
) -> Result<String, String> {
    let patch_path = workspace_root.join(&allowlist.patch_file);
    let sha_path = workspace_root.join(&allowlist.patch_sha256_file);
    let expected = fs::read_to_string(&sha_path)
        .map_err(|err| format!("failed to read '{}': {err}", sha_path.display()))?
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid SHA-256 hex digest in '{}': '{expected}'",
            sha_path.display()
        ));
    }
    let actual = sha256_file_hex(&patch_path)?;
    if actual != expected {
        return Err(format!(
            "upstream patch SHA-256 mismatch for '{}': expected {expected}, got {actual}",
            patch_path.display()
        ));
    }
    Ok(actual)
}

/// Compares Rust `AeroGrid` outputs against upstream Swift `a35cf19` outputs with **bidirectional**
/// allowlist enforcement (`TDD.md §1.3`, Review #2 `H9`):
/// - Any field divergence NOT listed in `allowlist` fails.
/// - Any field listed in `allowlist.diverging_fields` that actually matched identically fails
///   (prevents stale allowlist drift!).
pub fn compare_oracle_outputs(
    rust_outputs: &[OracleOutput],
    upstream_outputs: &[OracleOutput],
    allowlist: &AllowlistDoc,
) -> Result<(), Vec<String>> {
    let rust_map: BTreeMap<&str, &OracleOutput> =
        rust_outputs.iter().map(|o| (o.id.as_str(), o)).collect();
    let up_map: BTreeMap<&str, &OracleOutput> = upstream_outputs
        .iter()
        .map(|o| (o.id.as_str(), o))
        .collect();
    let allow_map: BTreeMap<&str, &AllowlistEntry> = allowlist
        .entries
        .iter()
        .map(|e| (e.scenario_id.as_str(), e))
        .collect();

    let mut errors = Vec::new();
    for &id in rust_map.keys() {
        if !up_map.contains_key(id) {
            errors.push(format!(
                "scenario '{id}' missing from upstream Swift output"
            ));
        }
    }
    for &id in up_map.keys() {
        if !rust_map.contains_key(id) {
            errors.push(format!("scenario '{id}' missing from Rust output"));
        }
    }
    for entry in &allowlist.entries {
        if entry.tdd_ref.trim().is_empty()
            || entry.classification.trim().is_empty()
            || entry.rationale.trim().is_empty()
        {
            errors.push(format!(
                "allowlist entry '{}' has empty tdd_ref/classification/rationale metadata",
                entry.scenario_id
            ));
        }
        if !rust_map.contains_key(entry.scenario_id.as_str()) {
            errors.push(format!(
                "allowlist entry '{}' does not exist in scenario corpus",
                entry.scenario_id
            ));
        }
    }

    for (&id, &r) in &rust_map {
        let Some(&u) = up_map.get(id) else {
            continue;
        };
        let mut actual_diffs: BTreeSet<&'static str> = BTreeSet::new();
        if r.config_errors != u.config_errors {
            actual_diffs.insert("config_errors");
        }
        if r.exit_codes != u.exit_codes {
            actual_diffs.insert("exit_codes");
        }
        if r.stdouts != u.stdouts {
            actual_diffs.insert("stdouts");
        }
        if r.focused_workspace != u.focused_workspace {
            actual_diffs.insert("focused_workspace");
        }
        if r.focused_window != u.focused_window {
            actual_diffs.insert("focused_window");
        }
        if r.window_rects != u.window_rects {
            actual_diffs.insert("window_rects");
        }

        let allowed_diffs: BTreeSet<&str> = allow_map
            .get(id)
            .map(|e| e.diverging_fields.iter().map(String::as_str).collect())
            .unwrap_or_default();

        for &diff in &actual_diffs {
            if !allowed_diffs.contains(diff) {
                errors.push(format!(
                    "UNALLOWLISTED divergence in scenario '{id}' field '{diff}': rust={r:?} vs upstream={u:?}"
                ));
            }
        }
        for &allowed in &allowed_diffs {
            if !actual_diffs.contains(allowed) {
                errors.push(format!(
                    "STALE allowlist entry in scenario '{id}': field '{allowed}' matched upstream identically (remove from allowlist.json)"
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

pub fn run_diff_oracle(args: &[String]) -> Result<(), String> {
    let opts = parse_diff_oracle_args(args)?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let metadata = load_cargo_metadata(&cargo)?;
    let root = &metadata.workspace_root;

    let allowlist_path = root.join("tests/differential/allowlist.json");
    let allowlist_raw = fs::read_to_string(&allowlist_path)
        .map_err(|err| format!("failed to read '{}': {err}", allowlist_path.display()))?;
    let allowlist: AllowlistDoc = serde_json::from_str(&allowlist_raw)
        .map_err(|err| format!("invalid '{}': {err}", allowlist_path.display()))?;

    let patch_sha = verify_patch_sha256(root, &allowlist)?;
    println!(
        "diff-oracle: verified upstream {} patch SHA-256 ({patch_sha})",
        allowlist.upstream_commit
    );

    let tmp = tempfile::tempdir()
        .map_err(|err| format!("failed to create diff-oracle tempdir: {err}"))?;
    let rust_out_path = tmp.path().join("rust-oracle-out.json");
    let status = Command::new(&cargo)
        .args([
            "test",
            "--locked",
            "-p",
            "aero-daemon",
            "--test",
            "l3_differential_oracle",
            "--",
            "--nocapture",
        ])
        .env("AERO_ORACLE_OUT", &rust_out_path)
        .current_dir(root)
        .status()
        .map_err(|err| format!("failed to run Rust L3 oracle test: {err}"))?;
    if !status.success() {
        return Err(format!("Rust L3 oracle test failed with {status}"));
    }
    let rust_json = fs::read_to_string(&rust_out_path)
        .map_err(|err| format!("failed to read Rust oracle output: {err}"))?;
    let rust_outputs: Vec<OracleOutput> = serde_json::from_str(&rust_json)
        .map_err(|err| format!("invalid Rust oracle JSON: {err}"))?;

    if opts.rust_only {
        println!(
            "diff-oracle (--rust-only): OK ({} scenario(s) + {} allowlist entries + patch SHA-256 verified)",
            rust_outputs.len(),
            allowlist.entries.len()
        );
        return Ok(());
    }

    let swift_bin = if let Some(bin) = opts.swift_bin {
        bin
    } else if let Some(ref upstream_dir) = opts.upstream_dir {
        build_upstream_oracle(root, upstream_dir, &allowlist)?
    } else {
        return Err(
            "full L3 comparison requires `--swift-bin <path>` or `--upstream-dir <a35cf19-checkout>` (or pass `--rust-only` offline)"
                .to_owned(),
        );
    };

    let scenarios_path = root.join("tests/differential/scenarios.json");
    let scenarios_str = scenarios_path.to_string_lossy().into_owned();
    let swift_bin_str = swift_bin.to_string_lossy().into_owned();
    let upstream_json = run_cmd_capture(&swift_bin_str, &[&scenarios_str])?;
    let upstream_outputs: Vec<OracleOutput> = serde_json::from_str(&upstream_json)
        .map_err(|err| format!("invalid upstream Swift oracle JSON: {err}"))?;

    compare_oracle_outputs(&rust_outputs, &upstream_outputs, &allowlist).map_err(|errs| {
        format!(
            "L3 differential oracle mismatches:\n  - {}",
            errs.join("\n  - ")
        )
    })?;
    println!(
        "diff-oracle: OK ({} scenarios matched upstream {} with {} allowlisted divergence(s) bidirectionally verified)",
        rust_outputs.len(),
        allowlist.upstream_commit,
        allowlist.entries.len()
    );
    Ok(())
}

fn git_in_dir(dir: &str) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["-C", dir]);
    cmd
}

fn verify_upstream_checkout_and_apply_patch(
    upstream_dir: &Path,
    patch_path: &Path,
    expected_commit_prefix: &str,
) -> Result<(), String> {
    let dir_str = upstream_dir.to_string_lossy().into_owned();
    let patch_str = patch_path.to_string_lossy().into_owned();
    let head_out = git_in_dir(&dir_str)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|err| format!("failed to run git rev-parse HEAD: {err}"))?;
    if !head_out.status.success() {
        let stderr = String::from_utf8_lossy(&head_out.stderr).trim().to_owned();
        return Err(format!(
            "command `git -C {dir_str} rev-parse HEAD` failed ({}): {stderr}",
            head_out.status
        ));
    }
    let head = String::from_utf8(head_out.stdout)
        .map_err(|err| format!("non-UTF-8 stdout from `git rev-parse HEAD`: {err}"))?;
    let head_trimmed = head.trim();
    if !head_trimmed.starts_with(expected_commit_prefix) {
        return Err(format!(
            "upstream checkout '{}' is at HEAD '{head_trimmed}', expected commit prefix '{expected_commit_prefix}'",
            upstream_dir.display()
        ));
    }

    // Apply patch idempotently ONLY if clean forward apply passes OR exact reverse apply proves
    // this exact patch is already applied (fail loudly on corrupt/mismatched checkouts, `M4`)!
    let check_forward = git_in_dir(&dir_str)
        .args(["apply", "--check", &patch_str])
        .output()
        .map_err(|err| format!("failed to run git apply --check: {err}"))?;
    if check_forward.status.success() {
        eprintln!("==> git -C {dir_str} apply {patch_str}");
        let apply_status = git_in_dir(&dir_str)
            .args(["apply", &patch_str])
            .status()
            .map_err(|err| format!("failed to run git apply: {err}"))?;
        if !apply_status.success() {
            return Err(format!(
                "command `git -C {dir_str} apply {patch_str}` exited with {apply_status}"
            ));
        }
        return Ok(());
    }
    let check_reverse = git_in_dir(&dir_str)
        .args(["apply", "--reverse", "--check", &patch_str])
        .output()
        .map_err(|err| format!("failed to run git apply --reverse --check: {err}"))?;
    if check_reverse.status.success() {
        return Ok(());
    }
    let forward_stderr = String::from_utf8_lossy(&check_forward.stderr)
        .trim()
        .to_owned();
    let reverse_stderr = String::from_utf8_lossy(&check_reverse.stderr)
        .trim()
        .to_owned();
    Err(format!(
        "patch '{}' neither applies cleanly nor matches an already-applied checkout at '{}'\n  \
         forward check stderr: {forward_stderr}\n  \
         reverse check stderr: {reverse_stderr}",
        patch_path.display(),
        upstream_dir.display()
    ))
}

#[cfg(any(target_os = "macos", test))]
const MAX_PLUGIN_SCAN_DEPTH: usize = 4;

#[cfg(any(target_os = "macos", test))]
const MAX_SWIFTINTERFACE_SCAN_BYTES: u64 = 16 * 1024 * 1024;

#[cfg(any(target_os = "macos", test))]
fn dir_contains_swiftui_macros_plugin(plugins_dir: &Path, remaining_depth: usize) -> bool {
    let Ok(entries) = fs::read_dir(plugins_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry
            .file_name()
            .to_string_lossy()
            .contains("SwiftUIMacros")
            && fs::metadata(&path).is_ok()
        {
            return true;
        }
        // Only descend into real (non-symlink) directories up to `remaining_depth` to avoid
        // infinite recursion on cyclic symlinks.
        if remaining_depth > 0
            && entry.file_type().is_ok_and(|ft| ft.is_dir())
            && dir_contains_swiftui_macros_plugin(&path, remaining_depth - 1)
        {
            return true;
        }
    }
    false
}

#[cfg(any(target_os = "macos", test))]
fn file_contains_bytes_bounded(path: &Path, needle: &[u8], max_bytes: u64) -> bool {
    use std::io::Read;

    if needle.is_empty() {
        return true;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut limited = file.take(max_bytes);
    let overlap = needle.len().saturating_sub(1);
    let mut buf = vec![0u8; 16 * 1024 + overlap];
    let mut valid_len = 0usize;
    loop {
        let Ok(n) = limited.read(&mut buf[valid_len..]) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        let total = valid_len + n;
        if buf[..total].windows(needle.len()).any(|w| w == needle) {
            return true;
        }
        if total >= overlap {
            buf.copy_within((total - overlap)..total, 0);
            valid_len = overlap;
        } else {
            valid_len = total;
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn swiftmodule_dir_references_swiftui_macros(module_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(module_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_interface = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "swiftinterface");
        if !is_interface || !fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        if file_contains_bytes_bounded(&path, b"SwiftUIMacros", MAX_SWIFTINTERFACE_SCAN_BYTES) {
            return true;
        }
    }
    false
}

#[cfg(any(target_os = "macos", test))]
fn sdk_requires_swiftui_macros(sdk_root: &Path) -> bool {
    let frameworks = sdk_root.join("System").join("Library").join("Frameworks");
    for framework in ["SwiftUICore", "SwiftUI"] {
        let fw_dir = frameworks.join(format!("{framework}.framework"));
        let module_name = format!("{framework}.swiftmodule");
        let candidates = [
            fw_dir
                .join("Versions")
                .join("A")
                .join("Modules")
                .join(&module_name),
            fw_dir.join("Modules").join(&module_name),
        ];
        if candidates
            .iter()
            .any(|dir| swiftmodule_dir_references_swiftui_macros(dir))
        {
            return true;
        }
    }
    false
}

/// Pure, cross-OS validator for the active macOS Swift developer directory before running
/// `swift build --product DifferentialOracle`.
///
/// - Rejects non-existent `DEVELOPER_DIR` / `xcode-select -p` paths with an actionable message.
/// - Accepts full Xcode developer directories (`Platforms/MacOSX.platform`) immediately without
///   probing internal Xcode plugin paths (avoids version-skew fragility in CI).
/// - On CommandLineTools-only setups (`SDKs/` present, no `Platforms/MacOSX.platform`), fails fast
///   ONLY when the active macOS SDK references `SwiftUIMacros` and CLT does not ship that plugin.
#[cfg(any(target_os = "macos", test))]
pub fn validate_macos_swift_toolchain(
    dev_dir: &Path,
    active_sdk: Option<&Path>,
) -> Result<(), String> {
    if !dev_dir.is_dir() {
        return Err(format!(
            "active macOS developer directory '{}' does not exist (check DEVELOPER_DIR or run \
             `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`)",
            dev_dir.display()
        ));
    }

    // Full Xcode layout (`.../Xcode.app/Contents/Developer/Platforms/MacOSX.platform`).
    if dev_dir.join("Platforms").join("MacOSX.platform").is_dir() {
        return Ok(());
    }

    // CommandLineTools-only layout: verify whether active SDK needs `SwiftUIMacros` (which ships
    // in full Xcode.app, not CommandLineTools).
    if dev_dir.join("SDKs").is_dir() {
        let plugins_dir = dev_dir
            .join("usr")
            .join("lib")
            .join("swift")
            .join("host")
            .join("plugins");
        if dir_contains_swiftui_macros_plugin(&plugins_dir, MAX_PLUGIN_SCAN_DEPTH) {
            return Ok(());
        }
        let fallback_sdk = dev_dir.join("SDKs").join("MacOSX.sdk");
        let sdk_path = match active_sdk {
            Some(sdk) if sdk.is_dir() => sdk,
            _ => fallback_sdk.as_path(),
        };
        if sdk_requires_swiftui_macros(sdk_path) {
            return Err(format!(
                "cannot compile upstream AeroSpace AppBundle with CommandLineTools-only toolchain \
                 '{}': active SDK '{}' requires the `SwiftUIMacros` compiler plugin, which is \
                 only shipped with full Xcode.app. Install/select full Xcode \
                 (`DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` or \
                 `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`), pass a \
                 pre-built `--swift-bin <path>`, or run `cargo xtask diff-oracle --rust-only`.",
                dev_dir.display(),
                sdk_path.display()
            ));
        }
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn preflight_macos_swift_toolchain() -> Result<(), String> {
    let dev_out = Command::new("xcode-select")
        .arg("-p")
        .output()
        .map_err(|err| format!("failed to run `xcode-select -p`: {err}"))?;
    if !dev_out.status.success() {
        let stderr = String::from_utf8_lossy(&dev_out.stderr).trim().to_owned();
        return Err(format!(
            "`xcode-select -p` failed ({}): {stderr}",
            dev_out.status
        ));
    }
    let dev_dir_raw = String::from_utf8_lossy(&dev_out.stdout).trim().to_owned();
    if dev_dir_raw.is_empty() {
        return Err(
            "`xcode-select -p` returned an empty path; select Xcode via `xcode-select -s` or DEVELOPER_DIR"
                .to_owned(),
        );
    }
    let active_sdk = Command::new("xcrun")
        .arg("--show-sdk-path")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    validate_macos_swift_toolchain(Path::new(&dev_dir_raw), active_sdk.as_deref())
}

fn build_upstream_oracle(
    workspace_root: &Path,
    upstream_dir: &Path,
    allowlist: &AllowlistDoc,
) -> Result<PathBuf, String> {
    // Run macOS Xcode/CLT preflight BEFORE `git apply` mutates a clean upstream checkout.
    #[cfg(target_os = "macos")]
    preflight_macos_swift_toolchain()?;

    let patch_path = workspace_root.join(&allowlist.patch_file);
    let dir_str = upstream_dir.to_string_lossy().into_owned();
    verify_upstream_checkout_and_apply_patch(
        upstream_dir,
        &patch_path,
        &allowlist.upstream_commit,
    )?;
    run_cmd(
        "swift",
        &[
            "build",
            "--package-path",
            &dir_str,
            "--product",
            "DifferentialOracle",
        ],
    )?;
    let bin_dir = run_cmd_capture(
        "swift",
        &["build", "--package-path", &dir_str, "--show-bin-path"],
    )?;
    Ok(PathBuf::from(bin_dir.trim()).join("DifferentialOracle"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_out(id: &str, exit_code: i32) -> OracleOutput {
        OracleOutput {
            id: id.to_owned(),
            config_errors: 0,
            config_warnings: 0,
            exit_codes: vec![exit_code],
            stdouts: vec![String::new()],
            stderrs: vec![String::new()],
            focused_workspace: "1".to_owned(),
            focused_window: Some(1),
            window_rects: BTreeMap::new(),
        }
    }

    fn sample_allowlist(entries: Vec<AllowlistEntry>) -> AllowlistDoc {
        AllowlistDoc {
            upstream_commit: "a35cf19".to_owned(),
            patch_file: "tests/differential/upstream-a35cf19.patch".to_owned(),
            patch_sha256_file: "tests/differential/upstream-a35cf19.patch.sha256".to_owned(),
            entries,
        }
    }

    #[test]
    fn compare_oracle_outputs_enforces_bidirectional_allowlist() {
        // 1. Exact match with empty allowlist passes.
        let r = vec![sample_out("s1", 0)];
        let u = vec![sample_out("s1", 0)];
        assert!(compare_oracle_outputs(&r, &u, &sample_allowlist(vec![])).is_ok());

        // 2. Unallowlisted divergence FAILS.
        let r_diff = vec![sample_out("s1", 0)];
        let u_diff = vec![sample_out("s1", 2)];
        let Err(err) = compare_oracle_outputs(&r_diff, &u_diff, &sample_allowlist(vec![])) else {
            panic!("expected unallowlisted divergence error");
        };
        assert!(err[0].contains("UNALLOWLISTED"));

        // 3. Explicitly allowlisted divergence PASSES.
        let allow = sample_allowlist(vec![AllowlistEntry {
            scenario_id: "s1".to_owned(),
            tdd_ref: "TDD.md §1.3".to_owned(),
            classification: "Allowlisted Upstream Bug Fix".to_owned(),
            rationale: "exit 0 vs 2".to_owned(),
            diverging_fields: vec!["exit_codes".to_owned()],
        }]);
        assert!(compare_oracle_outputs(&r_diff, &u_diff, &allow).is_ok());

        // 4. Stale allowlist entry where Rust & upstream actually MATCHED FAILS!
        let Err(stale_err) = compare_oracle_outputs(&r, &u, &allow) else {
            panic!("expected stale allowlist error");
        };
        assert!(stale_err[0].contains("STALE allowlist entry"));
    }

    #[test]
    fn validate_macos_swift_toolchain_distinguishes_xcode_clt_and_invalid_dir() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };

        // 1. Nonexistent developer dir fails with DEVELOPER_DIR guidance.
        let missing = tmp.path().join("does-not-exist");
        let Err(err_missing) = validate_macos_swift_toolchain(&missing, None) else {
            panic!("expected error for nonexistent developer dir");
        };
        assert!(err_missing.contains("DEVELOPER_DIR"));

        // 2. Full Xcode layout passes immediately without probing internal plugin directories.
        let xcode_dev = tmp.path().join("Xcode.app/Contents/Developer");
        assert!(fs::create_dir_all(xcode_dev.join("Platforms/MacOSX.platform")).is_ok());
        assert_eq!(validate_macos_swift_toolchain(&xcode_dev, None), Ok(()));

        // 3. CLT-only layout where SDK requires SwiftUIMacros and plugin is absent fails fast.
        let clt = tmp.path().join("CommandLineTools");
        let sdk = clt.join("SDKs/MacOSX27.2.sdk");
        let swiftui_mod = sdk.join(
            "System/Library/Frameworks/SwiftUICore.framework/Versions/A/Modules/SwiftUICore.swiftmodule",
        );
        let plugins_dir = clt.join("usr/lib/swift/host/plugins");
        assert!(fs::create_dir_all(&swiftui_mod).is_ok());
        assert!(fs::create_dir_all(&plugins_dir).is_ok());
        assert!(
            fs::write(
                swiftui_mod.join("arm64e-apple-macos.swiftinterface"),
                "public macro State() = #externalMacro(module: \"SwiftUIMacros\", type: \"StateMacro\")\n"
            )
            .is_ok()
        );
        let Err(err_clt) = validate_macos_swift_toolchain(&clt, Some(&sdk)) else {
            panic!("expected error for CLT missing SwiftUIMacros");
        };
        assert!(err_clt.contains("SwiftUIMacros"));
        assert!(err_clt.contains("Xcode.app"));
        assert!(err_clt.contains("--rust-only"));

        // 4. CLT-only layout where older SDK does NOT reference SwiftUIMacros passes.
        let old_sdk = clt.join("SDKs/MacOSX15.0.sdk");
        let old_mod = old_sdk.join(
            "System/Library/Frameworks/SwiftUI.framework/Versions/A/Modules/SwiftUI.swiftmodule",
        );
        assert!(fs::create_dir_all(&old_mod).is_ok());
        assert!(
            fs::write(
                old_mod.join("arm64e-apple-macos.swiftinterface"),
                "@propertyWrapper public struct State<Value> {}\n"
            )
            .is_ok()
        );
        assert_eq!(validate_macos_swift_toolchain(&clt, Some(&old_sdk)), Ok(()));

        // 5. Fallback to `SDKs/MacOSX.sdk` when `active_sdk` is `None` or points to missing dir,
        //    including unversioned `SwiftUI.framework/Modules/SwiftUI.swiftmodule` layout.
        let fallback_mod = clt.join(
            "SDKs/MacOSX.sdk/System/Library/Frameworks/SwiftUI.framework/Modules/SwiftUI.swiftmodule",
        );
        assert!(fs::create_dir_all(&fallback_mod).is_ok());
        assert!(
            fs::write(
                fallback_mod.join("arm64e-apple-macos.swiftinterface"),
                "public macro State() = #externalMacro(module: \"SwiftUIMacros\", type: \"StateMacro\")\n"
            )
            .is_ok()
        );
        assert!(validate_macos_swift_toolchain(&clt, None).is_err());
        let missing_sdk = tmp.path().join("no-such-sdk");
        assert!(validate_macos_swift_toolchain(&clt, Some(&missing_sdk)).is_err());

        // 6. Cyclic symlinks and dangling `*SwiftUIMacros*` symlinks in `plugins` never crash or
        //    falsely satisfy preflight.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            assert!(symlink(&plugins_dir, plugins_dir.join("loop")).is_ok());
            assert!(
                symlink(
                    tmp.path().join("dangling-target"),
                    plugins_dir.join("libSwiftUIMacros.dylib")
                )
                .is_ok()
            );
            assert!(validate_macos_swift_toolchain(&clt, Some(&sdk)).is_err());
            assert!(fs::remove_file(plugins_dir.join("libSwiftUIMacros.dylib")).is_ok());
        }

        // 7. Invalid UTF-8 bytes preceding `SwiftUIMacros` in a `.swiftinterface` do not abort
        //    scanning early (raw-byte chunked scan).
        let binary_sdk = clt.join("SDKs/MacOSX27.2-binary.sdk");
        let binary_mod = binary_sdk.join(
            "System/Library/Frameworks/SwiftUICore.framework/Versions/A/Modules/SwiftUICore.swiftmodule",
        );
        assert!(fs::create_dir_all(&binary_mod).is_ok());
        let mut raw_interface = vec![0xFFu8, 0xFE, b'\n'];
        raw_interface.extend_from_slice(b"public macro State() = #externalMacro(module: \"SwiftUIMacros\", type: \"StateMacro\")\n");
        assert!(
            fs::write(
                binary_mod.join("arm64e-apple-macos.swiftinterface"),
                &raw_interface
            )
            .is_ok()
        );
        assert!(validate_macos_swift_toolchain(&clt, Some(&binary_sdk)).is_err());

        // 8. Real `SwiftUIMacros` plugin in a nested subdirectory passes even with MacOSX27.2.sdk.
        let nested_plugins = plugins_dir.join("nested");
        assert!(fs::create_dir_all(&nested_plugins).is_ok());
        assert!(fs::write(nested_plugins.join("libSwiftUIMacros.dylib"), b"").is_ok());
        assert_eq!(validate_macos_swift_toolchain(&clt, Some(&sdk)), Ok(()));
    }

    #[test]
    fn verify_upstream_checkout_and_apply_patch_handles_forward_idempotent_and_conflict() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let repo = tmp.path().join("repo");
        assert!(fs::create_dir_all(&repo).is_ok());
        let repo_str = repo.to_string_lossy().into_owned();

        let run_git = |args: &[&str]| {
            let output = git_in_dir(&repo_str)
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=",
                    "-c",
                    "init.templateDir=",
                ])
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "AeroGrid Test")
                .env("GIT_AUTHOR_EMAIL", "test@aerogrid.local")
                .env("GIT_COMMITTER_NAME", "AeroGrid Test")
                .env("GIT_COMMITTER_EMAIL", "test@aerogrid.local")
                .output()
                .unwrap_or_else(|e| panic!("failed running git {args:?}: {e}"));
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };

        let _ = run_git(&["init", "-b", "main"]);
        // Keep the fixture byte-exact even when Git for Windows enables autocrlf.
        assert!(fs::write(repo.join(".gitattributes"), "sample.txt text eol=lf\n").is_ok());
        assert!(fs::write(repo.join("sample.txt"), "hello\n").is_ok());
        let _ = run_git(&["add", ".gitattributes", "sample.txt"]);
        let _ = run_git(&["commit", "--no-verify", "-m", "initial"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        let prefix = &head[..7];

        let patch_path = tmp.path().join("change.patch");
        let patch = "\
diff --git a/sample.txt b/sample.txt
--- a/sample.txt
+++ b/sample.txt
@@ -1 +1 @@
-hello
+patched
";
        assert!(fs::write(&patch_path, patch).is_ok());

        // 0. Commit prefix mismatch fails loudly without modifying the working tree.
        let wrong_prefix = if prefix.starts_with('0') {
            "fffffff"
        } else {
            "0000000"
        };
        let Err(mismatch_err) =
            verify_upstream_checkout_and_apply_patch(&repo, &patch_path, wrong_prefix)
        else {
            panic!("expected commit prefix mismatch error");
        };
        assert!(mismatch_err.contains(wrong_prefix));

        // 1. Clean forward apply succeeds and modifies working tree.
        assert_eq!(
            verify_upstream_checkout_and_apply_patch(&repo, &patch_path, prefix),
            Ok(())
        );
        assert_eq!(
            fs::read_to_string(repo.join("sample.txt")).ok().as_deref(),
            Some("patched\n")
        );

        // 2. Re-running on already-applied checkout succeeds idempotently via reverse check.
        assert_eq!(
            verify_upstream_checkout_and_apply_patch(&repo, &patch_path, prefix),
            Ok(())
        );

        // 3. Corrupt/conflicting checkout fails with both forward and reverse stderr diagnostics.
        assert!(fs::write(repo.join("sample.txt"), "diverged\n").is_ok());
        let Err(conflict_err) =
            verify_upstream_checkout_and_apply_patch(&repo, &patch_path, prefix)
        else {
            panic!("expected conflict error on diverged checkout");
        };
        assert!(conflict_err.contains("forward check stderr:"));
        assert!(conflict_err.contains("reverse check stderr:"));
    }
}
