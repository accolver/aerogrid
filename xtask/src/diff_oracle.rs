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

fn verify_upstream_checkout_and_apply_patch(
    upstream_dir: &Path,
    patch_path: &Path,
    expected_commit_prefix: &str,
) -> Result<(), String> {
    let dir_str = upstream_dir.to_string_lossy().into_owned();
    let patch_str = patch_path.to_string_lossy().into_owned();
    let head = run_cmd_capture("git", &["-C", &dir_str, "rev-parse", "HEAD"])?;
    let head_trimmed = head.trim();
    if !head_trimmed.starts_with(expected_commit_prefix) {
        return Err(format!(
            "upstream checkout '{}' is at HEAD '{head_trimmed}', expected commit prefix '{expected_commit_prefix}'",
            upstream_dir.display()
        ));
    }

    // Apply patch idempotently ONLY if clean forward apply passes OR exact reverse apply proves
    // this exact patch is already applied (fail loudly on corrupt/mismatched checkouts, `M4`)!
    let check_forward = Command::new("git")
        .args(["-C", &dir_str, "apply", "--check", &patch_str])
        .status()
        .map_err(|err| format!("failed to run git apply --check: {err}"))?;
    if check_forward.success() {
        run_cmd("git", &["-C", &dir_str, "apply", &patch_str])?;
        return Ok(());
    }
    let check_reverse = Command::new("git")
        .args(["-C", &dir_str, "apply", "--reverse", "--check", &patch_str])
        .status()
        .map_err(|err| format!("failed to run git apply --reverse --check: {err}"))?;
    if check_reverse.success() {
        return Ok(());
    }
    Err(format!(
        "patch '{}' neither applies cleanly nor matches an already-applied checkout at '{}'",
        patch_path.display(),
        upstream_dir.display()
    ))
}

fn build_upstream_oracle(
    workspace_root: &Path,
    upstream_dir: &Path,
    allowlist: &AllowlistDoc,
) -> Result<PathBuf, String> {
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
}
