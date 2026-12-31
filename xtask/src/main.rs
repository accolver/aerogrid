#![forbid(unsafe_code)]

//! Workspace architecture guardrails and fast inner-loop runner (`cargo xtask`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde::Deserialize;

mod bundle_macos;
mod bundle_windows;
mod diff_oracle;
mod sast;
mod sha256;

const PURE_CRATES: &[&str] = &[
    "aero-core",
    "aero-config",
    "aero-cli-args",
    "aero-classify",
    "aero-platform",
];

const REQUIRED_WORKSPACE_CRATES: &[&str] = &[
    "aero-core",
    "aero-config",
    "aero-cli-args",
    "aero-classify",
    "aero-platform",
    "aero-ipc",
    "aero-backend-linux-common",
    "aero-backend-linux-x11",
    "aero-backend-linux-wayland",
    "aero-backend-macos",
    "aero-backend-windows",
    "aero-cli",
    "aero-watchdog",
    "aero-daemon",
    "aero-settings",
    "xtask",
];

const REQUIRED_ROOT_DISALLOWED_METHODS: &[&str] =
    &["std::thread::sleep", "std::thread::park_timeout"];

const REQUIRED_PURE_DISALLOWED_METHODS: &[&str] = &[
    "std::time::Instant::now",
    "std::time::SystemTime::now",
    "std::thread::sleep",
    "std::thread::park_timeout",
];

const REQUIRED_PURE_DISALLOWED_TYPES: &[&str] = &["std::time::Instant", "std::time::SystemTime"];

const FORBIDDEN_PURE_NORMAL_EXACT: &[&str] = &[
    "tokio",
    "async-std",
    "smol",
    "mio",
    "futures-executor",
    "objc2",
    "block2",
    "dispatch2",
    "accessibility",
    "accessibility-sys",
    "screencapturekit",
    "hitoolbox",
    "core-foundation",
    "core-graphics",
    "cocoa",
    "windows",
    "windows-sys",
    "windows-core",
    "winapi",
    "x11rb",
    "xcb",
    "xkbcommon",
    "zbus",
    "wayland-client",
    "wayland-sys",
    "libc",
    "nix",
    "rustix",
    "notify",
    "reqwest",
    "tray-icon",
    "libloading",
    "dlopen2",
    "aero-ipc",
    "aero-daemon",
    "aero-cli",
];

const FORBIDDEN_PURE_NORMAL_PREFIXES: &[&str] = &[
    "objc2-",
    "aero-backend-",
    "windows-",
    "wayland-",
    "core-foundation-",
    "core-graphics-",
];

const FORBIDDEN_PURE_DEV_EXACT: &[&str] = &[
    "tokio",
    "async-std",
    "smol",
    "mio",
    "futures-executor",
    "objc2",
    "block2",
    "dispatch2",
    "accessibility",
    "accessibility-sys",
    "screencapturekit",
    "hitoolbox",
    "core-foundation",
    "core-graphics",
    "cocoa",
    "windows",
    "x11rb",
    "xcb",
    "xkbcommon",
    "zbus",
    "wayland-client",
    "wayland-sys",
    "tray-icon",
    "aero-ipc",
    "aero-daemon",
    "aero-cli",
];

const FORBIDDEN_PURE_DEV_PREFIXES: &[&str] = &[
    "objc2-",
    "aero-backend-",
    "wayland-",
    "core-foundation-",
    "core-graphics-",
];

const FORBIDDEN_CLI_EXACT: &[&str] = &[
    "tokio",
    "async-std",
    "smol",
    "mio",
    "futures-executor",
    "objc2",
    "block2",
    "dispatch2",
    "accessibility",
    "accessibility-sys",
    "screencapturekit",
    "hitoolbox",
    "core-foundation",
    "core-graphics",
    "cocoa",
    "x11rb",
    "xcb",
    "xkbcommon",
    "zbus",
    "wayland-client",
    "wayland-sys",
    "tray-icon",
    "notify",
    "aero-core",
    "aero-config",
    "aero-classify",
    "aero-platform",
    "aero-daemon",
];

const FORBIDDEN_CLI_PREFIXES: &[&str] = &[
    "objc2-",
    "aero-backend-",
    "wayland-",
    "core-foundation-",
    "core-graphics-",
];

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    workspace_root: PathBuf,
    #[serde(default)]
    target_directory: PathBuf,
    workspace_members: Vec<String>,
    packages: Vec<PackageMeta>,
    resolve: ResolveGraph,
}

#[derive(Debug, Deserialize)]
struct PackageMeta {
    id: String,
    name: String,
    #[serde(default)]
    targets: Vec<TargetMeta>,
}

#[derive(Debug, Deserialize)]
struct TargetMeta {
    #[serde(default)]
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct ResolveGraph {
    nodes: Vec<ResolveNode>,
}

#[derive(Debug, Deserialize)]
struct ResolveNode {
    id: String,
    deps: Vec<ResolveDep>,
}

#[derive(Debug, Deserialize)]
struct ResolveDep {
    pkg: String,
    #[serde(default)]
    dep_kinds: Vec<DepKindInfo>,
}

#[derive(Debug, Deserialize)]
struct DepKindInfo {
    kind: Option<String>,
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("verify-deps") if args.len() == 1 => run_verify_deps(),
        Some("security") if args.len() == 1 => run_security(false),
        Some("security") if args.len() == 2 && args[1] == "--strict-tools" => run_security(true),
        Some("bundle-macos") => bundle_macos::run_bundle_macos(&args[1..]),
        Some("bundle-windows") => bundle_windows::run_bundle_windows(&args[1..]),
        Some("diff-oracle") => diff_oracle::run_diff_oracle(&args[1..]),
        Some("check") if args.len() == 1 => run_check(),
        Some("-h" | "--help" | "help") if args.len() == 1 => {
            print_usage();
            Ok(())
        }
        _ => {
            print_usage();
            Err("unknown or invalid xtask arguments".to_owned())
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "Usage: cargo xtask <command>\n\n\
         Commands:\n  \
           verify-deps                          Verify crate DAG, pure-crate isolation, forbid attrs, clippy bans, and // SAFETY: comments\n  \
           security [--strict-tools]            Run built-in SAST (Rust, bridges, workflows, secrets), cargo-deny, and installed SAST scanners\n  \
           bundle-macos [options]               Stage AeroGrid.app, audit otool -L, inside-out codesign, optional lipo/notarize/dmg/cask\n  \
           bundle-windows [options]             Stage Windows binaries/icon/manifest and build per-user AeroGrid-<ver>-x64.msi + SHA-256\n  \
           diff-oracle [--rust-only] [options]  Verify upstream a35cf19 patch SHA-256 and run L3 differential oracle\n  \
           check                                Run fmt, clippy (default + all features), verify-deps, built-in SAST, workspace tests, and doc tests"
    );
}

fn run_security(strict_tools: bool) -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let metadata = load_cargo_metadata(&cargo)?;
    sast::run_security_suite(&metadata.workspace_root, strict_tools)
}

fn run_check() -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    run_cmd(&cargo, &["fmt", "--all", "--", "--check"])?;
    run_cmd(
        &cargo,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run_cmd(
        &cargo,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run_verify_deps()?;
    let metadata = load_cargo_metadata(&cargo)?;
    sast::run_builtin_sast(&metadata.workspace_root)?;
    run_cmd(&cargo, &["test", "--workspace", "--all-targets"])?;
    run_cmd(
        &cargo,
        &["test", "--workspace", "--all-targets", "--all-features"],
    )?;
    run_cmd(&cargo, &["test", "--workspace", "--doc", "--all-features"])?;
    Ok(())
}

fn run_cmd(program: &str, args: &[&str]) -> Result<(), String> {
    eprintln!("==> {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|err| format!("failed to spawn `{program}`: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "command `{program} {}` exited with {status}",
            args.join(" ")
        ))
    }
}

fn run_verify_deps() -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let metadata = load_cargo_metadata(&cargo)?;
    let mut violations = verify_workspace_metadata(&metadata);

    let cli_tree_output = run_cmd_capture(
        &cargo,
        &[
            "tree",
            "-p",
            "aero-cli",
            "--target",
            "all",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
    )?;
    violations.extend(verify_cli_tree_output(&cli_tree_output));

    let watchdog_tree_output = run_cmd_capture(
        &cargo,
        &[
            "tree",
            "-p",
            "aero-watchdog",
            "--target",
            "all",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
    )?;
    violations.extend(verify_watchdog_tree_output(&watchdog_tree_output));

    violations.extend(verify_pure_crate_targets_and_zero_unsafe(&metadata));
    violations.extend(verify_clippy_ban_configs(&metadata.workspace_root));
    violations.extend(verify_unsafe_safety_comments(&metadata.workspace_root));
    violations.extend(verify_linux_desktop_entry(&metadata.workspace_root));
    violations.extend(verify_linux_systemd_unit(&metadata.workspace_root));

    if violations.is_empty() {
        println!(
            "verify-deps: OK (checked DAG, {} pure crates, aero-cli & aero-watchdog all-target isolation, clippy clock/sleep bans, and // SAFETY: comments)",
            PURE_CRATES.len()
        );
        Ok(())
    } else {
        let mut msg = String::from("architecture guardrail violations detected:\n");
        for violation in violations {
            msg.push_str("  - ");
            msg.push_str(&violation);
            msg.push('\n');
        }
        Err(msg)
    }
}

fn load_cargo_metadata(cargo: &str) -> Result<CargoMetadata, String> {
    let stdout = run_cmd_capture(
        cargo,
        &["metadata", "--format-version", "1", "--all-features"],
    )?;
    serde_json::from_str::<CargoMetadata>(&stdout)
        .map_err(|err| format!("failed to parse cargo metadata JSON: {err}"))
}

fn run_cmd_capture(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|err| format!("failed to spawn `{program}`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "command `{program} {}` failed ({}): {stderr}",
            args.join(" "),
            output.status
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|err| format!("non-UTF-8 stdout from `{program}`: {err}"))
}

fn allowed_workspace_normal_deps(crate_name: &str) -> Option<&'static [&'static str]> {
    match crate_name {
        "aero-platform" | "aero-cli-args" | "aero-classify" | "xtask" => Some(&[]),
        "aero-config" => Some(&["aero-cli-args", "aero-platform"]),
        "aero-core" => Some(&["aero-cli-args", "aero-config", "aero-platform"]),
        "aero-ipc" => Some(&["aero-cli-args"]),
        "aero-cli" => Some(&["aero-cli-args", "aero-ipc"]),
        "aero-watchdog" => Some(&["aero-ipc"]),
        "aero-settings" => Some(&["aero-daemon", "aero-config", "aero-cli-args", "aero-ipc"]),
        "aero-daemon" => Some(&[
            "aero-core",
            "aero-config",
            "aero-cli-args",
            "aero-ipc",
            "aero-platform",
            "aero-classify",
            "aero-backend-linux-x11",
            "aero-backend-linux-wayland",
            "aero-backend-macos",
        ]),
        "aero-backend-linux-common" => Some(&["aero-platform"]),
        "aero-backend-linux-x11" | "aero-backend-linux-wayland" => Some(&[
            "aero-platform",
            "aero-classify",
            "aero-backend-linux-common",
        ]),
        name if name.starts_with("aero-backend-") => Some(&["aero-platform", "aero-classify"]),
        _ => None,
    }
}

fn matches_forbidden(name: &str, exact: &[&str], prefixes: &[&str]) -> bool {
    exact.contains(&name) || prefixes.iter().any(|prefix| name.starts_with(prefix))
}

fn verify_workspace_metadata(metadata: &CargoMetadata) -> Vec<String> {
    let mut violations = Vec::new();
    let workspace_set: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let pkg_names: BTreeMap<&str, &str> = metadata
        .packages
        .iter()
        .map(|pkg| (pkg.id.as_str(), pkg.name.as_str()))
        .collect();
    let workspace_crate_names: BTreeSet<&str> = workspace_set
        .iter()
        .filter_map(|id| pkg_names.get(id).copied())
        .collect();

    for &required in REQUIRED_WORKSPACE_CRATES {
        if !workspace_crate_names.contains(required) {
            violations.push(format!(
                "required workspace member `{required}` is missing from cargo metadata"
            ));
        }
    }

    let edges: BTreeMap<&str, Vec<(&str, bool)>> = metadata
        .resolve
        .nodes
        .iter()
        .map(|node| {
            let deps = node
                .deps
                .iter()
                .map(|dep| {
                    let dev_only = !dep.dep_kinds.is_empty()
                        && dep
                            .dep_kinds
                            .iter()
                            .all(|kind| kind.kind.as_deref() == Some("dev"));
                    (dep.pkg.as_str(), dev_only)
                })
                .collect();
            (node.id.as_str(), deps)
        })
        .collect();

    for member_id in &workspace_set {
        let Some(&crate_name) = pkg_names.get(member_id) else {
            continue;
        };

        verify_direct_workspace_dag(
            crate_name,
            member_id,
            &workspace_set,
            &pkg_names,
            &edges,
            &mut violations,
        );

        verify_platform_forbidden_deps(crate_name, member_id, &pkg_names, &edges, &mut violations);

        if PURE_CRATES.contains(&crate_name) {
            for dep_name in collect_transitive(member_id, &pkg_names, &edges, false) {
                if matches_forbidden(
                    dep_name,
                    FORBIDDEN_PURE_NORMAL_EXACT,
                    FORBIDDEN_PURE_NORMAL_PREFIXES,
                ) {
                    violations.push(format!(
                        "pure crate `{crate_name}` transitively depends on forbidden crate `{dep_name}` (normal/build)"
                    ));
                }
            }
            for dep_name in collect_transitive(member_id, &pkg_names, &edges, true) {
                if matches_forbidden(
                    dep_name,
                    FORBIDDEN_PURE_DEV_EXACT,
                    FORBIDDEN_PURE_DEV_PREFIXES,
                ) {
                    violations.push(format!(
                        "pure crate `{crate_name}` depends on forbidden crate `{dep_name}` (including dev-dependencies)"
                    ));
                }
            }
        }
    }

    violations
}

fn verify_platform_forbidden_deps(
    crate_name: &str,
    member_id: &str,
    pkg_names: &BTreeMap<&str, &str>,
    edges: &BTreeMap<&str, Vec<(&str, bool)>>,
    violations: &mut Vec<String>,
) {
    if matches!(
        crate_name,
        "aero-backend-linux-common"
            | "aero-backend-linux-x11"
            | "aero-backend-linux-wayland"
            | "aero-daemon"
    ) {
        const FORBIDDEN_LINUX_C_DEPS: &[&str] = &[
            "xcb",
            "xkbcommon",
            "libloading",
            "dlopen2",
            "as-raw-xcb-connection",
            "libdbus-sys",
            "dbus",
            "libpulse-sys",
            "libpulse-binding",
            "wayland-client",
            "wayland-sys",
            "ksni",
        ];
        for dep_name in collect_transitive(member_id, pkg_names, edges, false) {
            if FORBIDDEN_LINUX_C_DEPS.contains(&dep_name) {
                violations.push(format!(
                    "Linux crate `{crate_name}` transitively depends on forbidden C-windowing/D-Bus/audio/Unlicense crate `{dep_name}`"
                ));
            }
        }
    }

    if crate_name == "aero-backend-macos" || crate_name == "aero-daemon" {
        const FORBIDDEN_MACOS_DEPS: &[&str] = &[
            "objc2-screen-capture-kit",
            "screencapturekit",
            "screen-capture-kit",
            "hitoolbox",
        ];
        for dep_name in collect_transitive(member_id, pkg_names, edges, false) {
            if FORBIDDEN_MACOS_DEPS.contains(&dep_name) {
                violations.push(format!(
                    "macOS/daemon crate `{crate_name}` transitively depends on forbidden crate `{dep_name}` (AGENTS.md §4)"
                ));
            }
        }
    }
}

fn verify_direct_workspace_dag(
    crate_name: &str,
    member_id: &str,
    workspace_set: &BTreeSet<&str>,
    pkg_names: &BTreeMap<&str, &str>,
    edges: &BTreeMap<&str, Vec<(&str, bool)>>,
    violations: &mut Vec<String>,
) {
    let Some(allowed) = allowed_workspace_normal_deps(crate_name) else {
        violations.push(format!(
            "unrecognized workspace member `{crate_name}` is not registered in TDD.md §2 DAG allowlist"
        ));
        return;
    };
    let Some(direct_deps) = edges.get(member_id) else {
        return;
    };
    for &(dep_id, dev_only) in direct_deps {
        if dev_only || !workspace_set.contains(dep_id) {
            continue;
        }
        let Some(&dep_name) = pkg_names.get(dep_id) else {
            continue;
        };
        let is_allowed = allowed.contains(&dep_name)
            || (crate_name == "aero-daemon" && dep_name.starts_with("aero-backend-"));
        if !is_allowed {
            violations.push(format!(
                "crate `{crate_name}` has forbidden direct workspace dependency `{dep_name}` (not in TDD.md §2 DAG)"
            ));
        }
    }
}

fn collect_transitive<'a>(
    root_id: &'a str,
    pkg_names: &BTreeMap<&'a str, &'a str>,
    edges: &BTreeMap<&'a str, Vec<(&'a str, bool)>>,
    include_root_dev: bool,
) -> BTreeSet<&'a str> {
    let mut visited: BTreeSet<&'a str> = BTreeSet::new();
    let mut names: BTreeSet<&'a str> = BTreeSet::new();
    let mut queue: VecDeque<(&'a str, bool)> = VecDeque::new();
    queue.push_back((root_id, true));
    visited.insert(root_id);

    while let Some((node_id, is_root)) = queue.pop_front() {
        let Some(node_deps) = edges.get(node_id) else {
            continue;
        };
        for &(dep_id, dev_only) in node_deps {
            if dev_only && !(is_root && include_root_dev) {
                continue;
            }
            if visited.insert(dep_id) {
                if let Some(&dep_name) = pkg_names.get(dep_id) {
                    names.insert(dep_name);
                }
                queue.push_back((dep_id, false));
            }
        }
    }

    names
}

fn verify_cli_tree_output(tree_stdout: &str) -> Vec<String> {
    verify_isolated_binary_tree_output("aero-cli", tree_stdout)
}

fn verify_watchdog_tree_output(tree_stdout: &str) -> Vec<String> {
    verify_isolated_binary_tree_output("aero-watchdog", tree_stdout)
}

fn verify_isolated_binary_tree_output(crate_name: &str, tree_stdout: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for line in tree_stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(pkg_name) = trimmed.split_whitespace().next() else {
            continue;
        };
        if pkg_name == crate_name {
            continue;
        }
        if matches_forbidden(pkg_name, FORBIDDEN_CLI_EXACT, FORBIDDEN_CLI_PREFIXES) {
            violations.push(format!(
                "`{crate_name}` isolated dependency tree pulls forbidden crate `{pkg_name}`"
            ));
        }
    }
    violations
}

fn verify_pure_crate_targets_and_zero_unsafe(metadata: &CargoMetadata) -> Vec<String> {
    const ZERO_UNSAFE_EXTRA_CRATES: &[&str] = &[
        "aero-watchdog",
        "aero-backend-linux-common",
        "aero-backend-linux-x11",
        "aero-backend-linux-wayland",
        "aero-daemon",
        "aero-settings",
        "aero-cli",
        "xtask",
    ];
    let mut violations = Vec::new();
    let workspace_set: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();

    for pkg in &metadata.packages {
        let is_pure = PURE_CRATES.contains(&pkg.name.as_str());
        let is_extra_zero_unsafe = ZERO_UNSAFE_EXTRA_CRATES.contains(&pkg.name.as_str());
        if !workspace_set.contains(pkg.id.as_str()) || (!is_pure && !is_extra_zero_unsafe) {
            continue;
        }

        let mut checked_targets = 0usize;
        for target in &pkg.targets {
            checked_targets += 1;
            match fs::read_to_string(&target.src_path) {
                Ok(source) => {
                    let lints = parse_leading_forbid_lints(&source);
                    if !lints.contains("unsafe_code") {
                        violations.push(format!(
                            "{} is missing leading crate-root `#![forbid(unsafe_code)]`",
                            target.src_path.display()
                        ));
                    }
                    if is_pure && target.kind.iter().any(|k| k == "lib") {
                        for required_lint in
                            ["clippy::disallowed_methods", "clippy::disallowed_types"]
                        {
                            if !lints.contains(required_lint) {
                                violations.push(format!(
                                    "{} is missing leading crate-root `#![forbid({required_lint})]`",
                                    target.src_path.display()
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    violations.push(format!(
                        "failed to read {}: {err}",
                        target.src_path.display()
                    ));
                }
            }
        }
        if checked_targets == 0 {
            violations.push(format!(
                "zero-unsafe crate `{}` has no Rust targets",
                pkg.name
            ));
        }

        let crate_dir = metadata.workspace_root.join("crates").join(&pkg.name);
        let mut files = Vec::new();
        collect_rs_files(&crate_dir, &mut files);
        files.sort();
        for file in files {
            match fs::read_to_string(&file) {
                Ok(source) => {
                    for tok in tokenize_rust(&source) {
                        if tok.kind == TokenKind::Ident && tok.text == "unsafe" {
                            violations.push(format!(
                                "zero-unsafe crate `{}` forbids `unsafe` anywhere, found at {}:{}",
                                pkg.name,
                                file.display(),
                                tok.line
                            ));
                            break;
                        }
                    }
                }
                Err(err) => {
                    violations.push(format!("failed to read {}: {err}", file.display()));
                }
            }
        }
    }

    violations
}

fn verify_clippy_ban_configs(workspace_root: &Path) -> Vec<String> {
    let mut violations = Vec::new();

    let root_clippy = workspace_root.join("clippy.toml");
    violations.extend(check_clippy_toml_file(
        &root_clippy,
        REQUIRED_ROOT_DISALLOWED_METHODS,
        &[],
    ));

    for crate_name in PURE_CRATES {
        let crate_clippy = workspace_root
            .join("crates")
            .join(crate_name)
            .join("clippy.toml");
        violations.extend(check_clippy_toml_file(
            &crate_clippy,
            REQUIRED_PURE_DISALLOWED_METHODS,
            REQUIRED_PURE_DISALLOWED_TYPES,
        ));
    }

    violations
}

fn check_clippy_toml_file(
    path: &Path,
    required_methods: &[&str],
    required_types: &[&str],
) -> Vec<String> {
    let Ok(content) = fs::read_to_string(path) else {
        return vec![format!("missing required clippy config {}", path.display())];
    };
    let parsed = parse_clippy_disallowed_paths(&content);
    let mut violations = Vec::new();

    for &method in required_methods {
        if !parsed.disallowed_methods.contains(method) {
            violations.push(format!(
                "{} must list `{method}` in `disallowed-methods`",
                path.display()
            ));
        }
    }
    for &ty in required_types {
        if !parsed.disallowed_types.contains(ty) {
            violations.push(format!(
                "{} must list `{ty}` in `disallowed-types`",
                path.display()
            ));
        }
    }
    violations
}

#[derive(Debug, Default)]
struct ClippyDisallowed {
    disallowed_methods: BTreeSet<String>,
    disallowed_types: BTreeSet<String>,
}

fn parse_clippy_disallowed_paths(content: &str) -> ClippyDisallowed {
    #[derive(Clone, Copy)]
    enum Section {
        None,
        Methods,
        Types,
    }

    let mut out = ClippyDisallowed::default();
    let mut section = Section::None;

    for raw_line in content.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("disallowed-methods") && line.contains('=') {
            section = Section::Methods;
        } else if line.starts_with("disallowed-types") && line.contains('=') {
            section = Section::Types;
        } else if line.starts_with(']') {
            section = Section::None;
            continue;
        }

        if let Some(path_val) = extract_toml_path_value(line) {
            match section {
                Section::Methods => {
                    out.disallowed_methods.insert(path_val);
                }
                Section::Types => {
                    out.disallowed_types.insert(path_val);
                }
                Section::None => {}
            }
        }
    }

    out
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' if in_double => {
                idx += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
        idx += 1;
    }
    line
}

fn extract_toml_path_value(line: &str) -> Option<String> {
    let after_key = line.split_once("path")?.1.trim_start();
    let after_eq = after_key.strip_prefix('=')?.trim_start();
    let quote = after_eq.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &after_eq[1..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_owned())
}

/// Extracts lint names from leading crate-root `#![forbid(...)]` inner attributes ONLY.
///
/// Stops scanning as soon as any non-inner-attribute token is encountered so nested modules,
/// functions, or `macro_rules!` cannot spoof crate-level `#![forbid(unsafe_code)]`.
fn parse_leading_forbid_lints(source: &str) -> BTreeSet<String> {
    let tokens = tokenize_rust(source);
    let mut lints = BTreeSet::new();
    let mut idx = 0usize;

    while idx + 2 < tokens.len()
        && tokens[idx].text == "#"
        && tokens[idx + 1].text == "!"
        && tokens[idx + 2].text == "["
    {
        let start = idx + 3;
        let mut cursor = start;
        let mut bracket_depth = 1usize;
        while cursor < tokens.len() && bracket_depth > 0 {
            match tokens[cursor].text.as_str() {
                "[" => bracket_depth += 1,
                "]" => bracket_depth -= 1,
                _ => {}
            }
            cursor += 1;
        }
        if bracket_depth != 0 {
            break;
        }
        let inner = &tokens[start..cursor - 1];
        extract_forbid_args(inner, &mut lints);
        idx = cursor;
    }

    lints
}

fn extract_forbid_args(attr_tokens: &[Token], out: &mut BTreeSet<String>) {
    if attr_tokens.len() < 4
        || attr_tokens[0].text != "forbid"
        || attr_tokens[1].text != "("
        || attr_tokens.last().map(|t| t.text.as_str()) != Some(")")
    {
        return;
    }
    let args = &attr_tokens[2..attr_tokens.len() - 1];
    let mut current = String::new();
    for tok in args {
        if tok.text == "," {
            if !current.is_empty() {
                out.insert(std::mem::take(&mut current));
            }
        } else {
            current.push_str(&tok.text);
        }
    }
    if !current.is_empty() {
        out.insert(current);
    }
}

fn verify_linux_systemd_unit(workspace_root: &Path) -> Vec<String> {
    let unit_path = workspace_root.join("packaging/linux/aerogrid.service");
    match fs::read_to_string(&unit_path) {
        Ok(content) => validate_systemd_user_unit(&content)
            .into_iter()
            .map(|msg| format!("{}: {msg}", unit_path.display()))
            .collect(),
        Err(err) => vec![format!(
            "missing required Linux systemd user unit {}: {err}",
            unit_path.display()
        )],
    }
}

/// Validates `packaging/linux/aerogrid.service` places `StartLimitIntervalSec` and
/// `StartLimitBurst` strictly inside `[Unit]` (never `[Service]`, `v0.5.0 R2-H9`).
fn validate_systemd_user_unit(content: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let mut section = String::new();
    let mut has_unit_interval = false;
    let mut has_unit_burst = false;
    let mut has_exec_start = false;
    let mut has_wanted_by = false;

    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            line.clone_into(&mut section);
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        let line_no = idx + 1;
        match key {
            "StartLimitIntervalSec" => {
                if section != "[Unit]" {
                    errors.push(format!(
                        "line {line_no}: StartLimitIntervalSec must be in [Unit], found in {section}"
                    ));
                } else if !val.is_empty() {
                    has_unit_interval = true;
                }
            }
            "StartLimitBurst" => {
                if section != "[Unit]" {
                    errors.push(format!(
                        "line {line_no}: StartLimitBurst must be in [Unit], found in {section}"
                    ));
                } else if !val.is_empty() {
                    has_unit_burst = true;
                }
            }
            "ExecStart" if section == "[Service]" && !val.is_empty() => {
                has_exec_start = true;
            }
            "WantedBy" if section == "[Install]" && val == "graphical-session.target" => {
                has_wanted_by = true;
            }
            _ => {}
        }
    }
    if !has_unit_interval {
        errors.push("missing StartLimitIntervalSec inside [Unit]".to_owned());
    }
    if !has_unit_burst {
        errors.push("missing StartLimitBurst inside [Unit]".to_owned());
    }
    if !has_exec_start {
        errors.push("missing ExecStart inside [Service]".to_owned());
    }
    if !has_wanted_by {
        errors.push("missing WantedBy=graphical-session.target inside [Install]".to_owned());
    }
    errors
}

fn verify_linux_desktop_entry(workspace_root: &Path) -> Vec<String> {
    let desktop_path = workspace_root.join("packaging/linux/aerogrid.desktop");
    match fs::read_to_string(&desktop_path) {
        Ok(content) => validate_xdg_desktop_entry(&content)
            .into_iter()
            .map(|msg| format!("{}: {msg}", desktop_path.display()))
            .collect(),
        Err(err) => vec![format!(
            "missing required X11 xsession desktop entry {}: {err}",
            desktop_path.display()
        )],
    }
}

/// Validates XDG Desktop Entry Specification v1.5 compliance for `/usr/share/xsessions/*.desktop`
/// (`v0.4.0 M5`).
fn validate_xdg_desktop_entry(content: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let mut in_desktop_entry = false;
    let mut seen_header = false;
    let mut keys: BTreeMap<String, String> = BTreeMap::new();

    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if line == "[Desktop Entry]" {
                if seen_header {
                    errors.push(format!(
                        "line {}: duplicate [Desktop Entry] header",
                        idx + 1
                    ));
                }
                seen_header = true;
                in_desktop_entry = true;
            } else {
                if !seen_header {
                    errors.push(format!(
                        "line {}: group header '{line}' appears before required first [Desktop Entry] group",
                        idx + 1
                    ));
                }
                in_desktop_entry = false;
            }
            continue;
        }
        if !seen_header {
            errors.push(format!(
                "line {}: key/value appears before [Desktop Entry] header",
                idx + 1
            ));
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            errors.push(format!("line {}: malformed entry (missing '=')", idx + 1));
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if keys.insert(key.to_owned(), val.to_owned()).is_some() {
            errors.push(format!("line {}: duplicate key '{key}'", idx + 1));
        }
    }

    if !seen_header {
        errors.push("missing required [Desktop Entry] group header".to_owned());
        return errors;
    }

    match keys.get("Type").map(String::as_str) {
        Some("Application") => {}
        Some(other) => errors.push(format!(
            "Type must be 'Application' per XDG Desktop Entry Spec v1.5 (got '{other}')"
        )),
        None => errors.push("missing required key 'Type=Application'".to_owned()),
    }
    if keys.get("Name").is_none_or(String::is_empty) {
        errors.push("missing or empty required key 'Name'".to_owned());
    }
    match keys.get("Exec").map(String::as_str) {
        Some(exec) if exec.starts_with("aerogrid-daemon ") && exec.contains("--backend x11") => {}
        Some(other) => errors.push(format!(
            "Exec must launch 'aerogrid-daemon --backend x11' (got '{other}')"
        )),
        None => errors.push("missing required key 'Exec'".to_owned()),
    }
    match keys.get("TryExec").map(String::as_str) {
        Some("aerogrid-daemon") => {}
        Some(other) => errors.push(format!("TryExec must be 'aerogrid-daemon' (got '{other}')")),
        None => errors.push("missing required key 'TryExec=aerogrid-daemon'".to_owned()),
    }
    match keys.get("Icon").map(String::as_str) {
        Some("aerogrid") => {}
        Some(other) => errors.push(format!("Icon must be 'aerogrid' (got '{other}')")),
        None => errors.push("missing required key 'Icon=aerogrid'".to_owned()),
    }
    for list_key in ["DesktopNames", "Keywords"] {
        if let Some(val) = keys.get(list_key)
            && (!val.ends_with(';') || val.len() <= 1 || val.starts_with(';') || val.contains(";;"))
        {
            errors.push(format!(
                    "XDG list key '{list_key}' must contain non-empty ';'-terminated segments (got '{val}')"
                ));
        }
    }
    if keys.contains_key("Encoding") {
        errors.push("deprecated XDG key 'Encoding' must not be present".to_owned());
    }
    errors
}

fn verify_unsafe_safety_comments(workspace_root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for subdir in ["crates", "xtask", "tests", "fuzz", "benches"] {
        let dir = workspace_root.join(subdir);
        if dir.is_dir() {
            collect_rs_files(&dir, &mut files);
        }
    }
    files.sort();

    let mut violations = Vec::new();
    for file in files {
        match fs::read_to_string(&file) {
            Ok(source) => {
                for line_no in find_unjustified_unsafe_lines(&source) {
                    violations.push(format!(
                        "{}:{line_no} uses `unsafe` without an immediately preceding `// SAFETY:` justification",
                        file.display()
                    ));
                }
            }
            Err(err) => {
                violations.push(format!("failed to read {}: {err}", file.display()));
            }
        }
    }
    violations
}

pub(crate) fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("target") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            out.push(path);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    Ident,
    Punct,
    StringLit,
    NumberLit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: TokenKind,
    pub(crate) text: String,
    pub(crate) line: usize,
}

fn find_unjustified_unsafe_lines(source: &str) -> Vec<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let tokens = tokenize_rust(source);
    let mut bad_lines = Vec::new();

    for (idx, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident || token.text != "unsafe" {
            continue;
        }
        let is_declaration = is_unsafe_fn_or_trait_decl(&tokens, idx);
        if !has_preceding_safety_comment(&lines, token.line, is_declaration)
            && !bad_lines.contains(&token.line)
        {
            bad_lines.push(token.line);
        }
    }

    bad_lines
}

fn is_unsafe_fn_or_trait_decl(tokens: &[Token], unsafe_idx: usize) -> bool {
    let Some(next) = tokens.get(unsafe_idx + 1) else {
        return false;
    };
    if next.kind != TokenKind::Ident {
        return false;
    }
    match next.text.as_str() {
        "fn" | "trait" => true,
        "extern" => {
            // `unsafe extern fn` or `unsafe extern "C" fn`
            match tokens.get(unsafe_idx + 2) {
                Some(tok) if tok.kind == TokenKind::Ident && tok.text == "fn" => true,
                Some(tok) if tok.kind == TokenKind::StringLit => tokens
                    .get(unsafe_idx + 3)
                    .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "fn"),
                _ => false,
            }
        }
        _ => false,
    }
}

fn has_preceding_safety_comment(
    lines: &[&str],
    one_based_line: usize,
    allow_safety_doc: bool,
) -> bool {
    if one_based_line == 0 || one_based_line > lines.len() {
        return false;
    }

    let mut cursor = one_based_line - 1;
    let mut in_multiline_attr = false;
    let mut attr_bracket_balance: i32 = 0;
    let mut saw_nonempty_doc_body_below = false;

    while cursor > 0 {
        cursor -= 1;
        let trimmed = lines[cursor].trim();

        if in_multiline_attr {
            attr_bracket_balance += count_brackets_outside_strings(trimmed);
            if trimmed.starts_with("#[") && attr_bracket_balance >= 0 {
                in_multiline_attr = false;
                attr_bracket_balance = 0;
            }
            continue;
        }

        if let Some(comment_body) = trimmed.strip_prefix("///") {
            let doc_text = comment_body.trim();
            if allow_safety_doc && doc_text.eq_ignore_ascii_case("# safety") {
                if saw_nonempty_doc_body_below {
                    return true;
                }
            } else if !doc_text.is_empty() {
                saw_nonempty_doc_body_below = true;
            }
            continue;
        }

        if let Some(comment_body) = trimmed.strip_prefix("//") {
            if let Some((_, rest)) = comment_body.split_once("SAFETY:")
                && !rest.trim().is_empty()
            {
                return true;
            }
            continue;
        }

        if trimmed.starts_with("#[") {
            continue;
        }

        if trimmed.ends_with(']') {
            let balance = count_brackets_outside_strings(trimmed);
            if balance < 0 {
                in_multiline_attr = true;
                attr_bracket_balance = balance;
                continue;
            }
        }

        break;
    }

    false
}

pub(crate) fn count_brackets_outside_strings(line: &str) -> i32 {
    let bytes = line.as_bytes();
    let mut idx = 0usize;
    let mut in_string = false;
    let mut balance = 0i32;

    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' if in_string => {
                idx += 2;
                continue;
            }
            b'"' => in_string = !in_string,
            b'/' if !in_string && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' => break,
            b'[' if !in_string => balance += 1,
            b']' if !in_string => balance -= 1,
            _ => {}
        }
        idx += 1;
    }
    balance
}

pub(crate) fn tokenize_rust(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while pos < len {
        let byte = bytes[pos];
        if byte == b'\n' {
            line += 1;
            pos += 1;
            continue;
        }
        if byte.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        // Line comment
        if byte == b'/' && pos + 1 < len && bytes[pos + 1] == b'/' {
            pos += 2;
            while pos < len && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        // Nested block comment
        if byte == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
            let (next_pos, added_lines) = skip_block_comment(bytes, pos);
            pos = next_pos;
            line += added_lines;
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br"...", cr"..."
        if let Some((next_pos, added_lines, content)) = try_read_raw_string(bytes, pos) {
            tokens.push(Token {
                kind: TokenKind::StringLit,
                text: content,
                line,
            });
            pos = next_pos;
            line += added_lines;
            continue;
        }
        // Raw identifier: r#<ident> (must follow raw-string check so r#"..."# is handled first)
        if let Some((next_pos, tok)) = try_read_raw_ident(bytes, pos, line) {
            tokens.push(tok);
            pos = next_pos;
            continue;
        }
        // Normal/byte/c string literal: "...", b"...", c"..."
        if byte == b'"'
            || ((byte == b'b' || byte == b'c') && pos + 1 < len && bytes[pos + 1] == b'"')
        {
            let (next_pos, added_lines, content) = read_quoted_string(bytes, pos);
            tokens.push(Token {
                kind: TokenKind::StringLit,
                text: content,
                line,
            });
            pos = next_pos;
            line += added_lines;
            continue;
        }
        // Char or byte char literal (avoid confusing lifetimes like `'a`)
        if let Some(next_pos) = try_skip_char_literal(bytes, pos) {
            pos = next_pos;
            continue;
        }
        // Numeric literal (decimal, 0x..., 0b..., 0o... with optional underscores/type suffix)
        if byte.is_ascii_digit() {
            let start = pos;
            pos += 1;
            while pos < len && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
                pos += 1;
            }
            if let Ok(text) = std::str::from_utf8(&bytes[start..pos]) {
                tokens.push(Token {
                    kind: TokenKind::NumberLit,
                    text: text.to_owned(),
                    line,
                });
            }
            continue;
        }
        // Identifier
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let (next_pos, tok) = read_ident_token(bytes, pos, line);
            if let Some(tok) = tok {
                tokens.push(tok);
            }
            pos = next_pos;
            continue;
        }
        // Punctuation tokens
        if let Some((next_pos, tok)) = try_read_punct_token(bytes, pos, line) {
            tokens.push(tok);
            pos = next_pos;
            continue;
        }
        pos += 1;
    }

    tokens
}

fn try_read_raw_ident(bytes: &[u8], start: usize, line: usize) -> Option<(usize, Token)> {
    if bytes.get(start) != Some(&b'r') || bytes.get(start + 1) != Some(&b'#') {
        return None;
    }
    let first = *bytes.get(start + 2)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut pos = start + 3;
    while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
        pos += 1;
    }
    let ident = std::str::from_utf8(&bytes[start..pos]).ok()?;
    Some((
        pos,
        Token {
            kind: TokenKind::Ident,
            text: ident.to_owned(),
            line,
        },
    ))
}

fn read_ident_token(bytes: &[u8], start: usize, line: usize) -> (usize, Option<Token>) {
    let mut pos = start + 1;
    while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
        pos += 1;
    }
    let tok = std::str::from_utf8(&bytes[start..pos])
        .ok()
        .map(|ident| Token {
            kind: TokenKind::Ident,
            text: ident.to_owned(),
            line,
        });
    (pos, tok)
}

fn try_read_punct_token(bytes: &[u8], pos: usize, line: usize) -> Option<(usize, Token)> {
    let byte = bytes[pos];
    if byte == b':' && bytes.get(pos + 1) == Some(&b':') {
        return Some((
            pos + 2,
            Token {
                kind: TokenKind::Punct,
                text: "::".to_owned(),
                line,
            },
        ));
    }
    if byte == b'-' && bytes.get(pos + 1) == Some(&b'>') {
        return Some((
            pos + 2,
            Token {
                kind: TokenKind::Punct,
                text: "->".to_owned(),
                line,
            },
        ));
    }
    if matches!(
        byte,
        b'#' | b'!'
            | b'['
            | b']'
            | b'('
            | b')'
            | b'{'
            | b'}'
            | b','
            | b';'
            | b'.'
            | b'<'
            | b'>'
            | b'='
    ) {
        return Some((
            pos + 1,
            Token {
                kind: TokenKind::Punct,
                text: char::from(byte).to_string(),
                line,
            },
        ));
    }
    None
}

fn skip_block_comment(bytes: &[u8], start: usize) -> (usize, usize) {
    let mut pos = start + 2;
    let mut depth = 1usize;
    let mut newlines = 0usize;
    while pos < bytes.len() && depth > 0 {
        if bytes[pos] == b'\n' {
            newlines += 1;
            pos += 1;
        } else if bytes[pos] == b'/' && pos + 1 < bytes.len() && bytes[pos + 1] == b'*' {
            depth += 1;
            pos += 2;
        } else if bytes[pos] == b'*' && pos + 1 < bytes.len() && bytes[pos + 1] == b'/' {
            depth -= 1;
            pos += 2;
        } else {
            pos += 1;
        }
    }
    (pos, newlines)
}

fn read_quoted_string(bytes: &[u8], start: usize) -> (usize, usize, String) {
    let mut pos = start;
    if bytes[pos] != b'"' {
        pos += 1;
    }
    pos += 1;
    let content_start = pos;
    let mut content_end = pos;
    let mut newlines = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                if bytes.get(pos + 1) == Some(&b'\n') {
                    newlines += 1;
                    pos += 2;
                } else if bytes.get(pos + 1) == Some(&b'\r') && bytes.get(pos + 2) == Some(&b'\n') {
                    newlines += 1;
                    pos += 3;
                } else {
                    pos = (pos + 2).min(bytes.len());
                }
            }
            b'"' => {
                content_end = pos;
                pos += 1;
                break;
            }
            b'\n' => {
                newlines += 1;
                pos += 1;
            }
            _ => pos += 1,
        }
    }
    let text = String::from_utf8_lossy(&bytes[content_start..content_end]).into_owned();
    (pos, newlines, text)
}

fn try_read_raw_string(bytes: &[u8], start: usize) -> Option<(usize, usize, String)> {
    let mut pos = start;
    if matches!(bytes.get(pos), Some(b'b' | b'c')) {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'r') {
        return None;
    }
    pos += 1;
    let mut hashes = 0usize;
    while bytes.get(pos) == Some(&b'#') {
        hashes += 1;
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    let content_start = pos;
    let mut newlines = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'\n' {
            newlines += 1;
            pos += 1;
            continue;
        }
        if bytes[pos] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(pos + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                let text = String::from_utf8_lossy(&bytes[content_start..pos]).into_owned();
                return Some((pos + 1 + hashes, newlines, text));
            }
        }
        pos += 1;
    }
    let text = String::from_utf8_lossy(&bytes[content_start..]).into_owned();
    Some((bytes.len(), newlines, text))
}

fn try_skip_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    if bytes.get(pos) == Some(&b'b') {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'\'') {
        return None;
    }
    pos += 1;
    if bytes.get(pos) == Some(&b'\\') {
        pos += 2;
        while pos < bytes.len() && bytes[pos] != b'\'' && bytes[pos] != b'\n' {
            pos += 1;
        }
        return (bytes.get(pos) == Some(&b'\'')).then_some(pos + 1);
    }
    if pos + 1 < bytes.len() && bytes[pos] != b'\n' && bytes[pos + 1] == b'\'' {
        return Some(pos + 2);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_workspace_metadata() -> CargoMetadata {
        let members: Vec<String> = REQUIRED_WORKSPACE_CRATES
            .iter()
            .map(|&name| name.to_owned())
            .collect();
        let packages: Vec<PackageMeta> = REQUIRED_WORKSPACE_CRATES
            .iter()
            .map(|&name| PackageMeta {
                id: name.to_owned(),
                name: name.to_owned(),
                targets: Vec::new(),
            })
            .collect();
        let nodes: Vec<ResolveNode> = REQUIRED_WORKSPACE_CRATES
            .iter()
            .map(|&name| ResolveNode {
                id: name.to_owned(),
                deps: Vec::new(),
            })
            .collect();
        CargoMetadata {
            workspace_root: PathBuf::from("/workspace"),
            target_directory: PathBuf::from("/workspace/target"),
            workspace_members: members,
            packages,
            resolve: ResolveGraph { nodes },
        }
    }

    #[test]
    fn pure_crate_rejects_transitive_forbidden_dep() {
        let mut meta = base_workspace_metadata();
        meta.packages.push(PackageMeta {
            id: "helper".to_owned(),
            name: "helper".to_owned(),
            targets: Vec::new(),
        });
        meta.packages.push(PackageMeta {
            id: "tokio".to_owned(),
            name: "tokio".to_owned(),
            targets: Vec::new(),
        });
        for node in &mut meta.resolve.nodes {
            if node.id == "aero-core" {
                node.deps.push(ResolveDep {
                    pkg: "helper".to_owned(),
                    dep_kinds: vec![DepKindInfo { kind: None }],
                });
            }
        }
        meta.resolve.nodes.push(ResolveNode {
            id: "helper".to_owned(),
            deps: vec![ResolveDep {
                pkg: "tokio".to_owned(),
                dep_kinds: vec![DepKindInfo { kind: None }],
            }],
        });
        meta.resolve.nodes.push(ResolveNode {
            id: "tokio".to_owned(),
            deps: Vec::new(),
        });

        let violations = verify_workspace_metadata(&meta);
        assert!(
            violations
                .iter()
                .any(|v| v.contains("aero-core") && v.contains("tokio")),
            "expected tokio violation, got: {violations:?}"
        );
    }

    #[test]
    fn dag_rejects_disallowed_edge_missing_member_and_unknown_member() {
        let mut meta = base_workspace_metadata();
        for node in &mut meta.resolve.nodes {
            if node.id == "aero-cli" {
                node.deps.push(ResolveDep {
                    pkg: "aero-core".to_owned(),
                    dep_kinds: vec![DepKindInfo { kind: None }],
                });
            }
        }
        meta.workspace_members.push("aero-rogue".to_owned());
        meta.packages.push(PackageMeta {
            id: "aero-rogue".to_owned(),
            name: "aero-rogue".to_owned(),
            targets: Vec::new(),
        });
        meta.resolve.nodes.push(ResolveNode {
            id: "aero-rogue".to_owned(),
            deps: Vec::new(),
        });

        let violations = verify_workspace_metadata(&meta);
        assert!(
            violations
                .iter()
                .any(|v| v.contains("aero-cli") && v.contains("aero-core")),
            "expected DAG violation, got: {violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("aero-rogue")),
            "expected unrecognized workspace member violation, got: {violations:?}"
        );

        meta.workspace_members.retain(|id| id != "aero-core");
        let missing_violations = verify_workspace_metadata(&meta);
        assert!(
            missing_violations
                .iter()
                .any(|v| v.contains("missing from cargo metadata") && v.contains("aero-core")),
            "expected missing pure crate violation, got: {missing_violations:?}"
        );
    }

    #[test]
    fn cli_tree_rejects_tokio_platform_and_gui_crates() {
        let sample = "aero-cli v0.1.0\naero-ipc v0.1.0\naero-platform v0.1.0\ntokio v1.42.0\nobjc2-app-kit v0.3.0\ncore-foundation-sys v0.8.7\n";
        let violations = verify_cli_tree_output(sample);
        assert_eq!(violations.len(), 4, "got: {violations:?}");
    }

    #[test]
    fn leading_forbid_lints_rejects_spoofs_and_accepts_multi_lint() {
        let commented =
            "// #![forbid(unsafe_code)]\nconst S: &str = \"#![forbid(unsafe_code)]\";\n";
        assert!(!parse_leading_forbid_lints(commented).contains("unsafe_code"));

        let nested_spoof =
            "pub fn evil() {}\n#[cfg(any())] mod bypass { #![forbid(unsafe_code)] }\n";
        assert!(!parse_leading_forbid_lints(nested_spoof).contains("unsafe_code"));

        let macro_spoof = "macro_rules! m { () => { #![forbid(unsafe_code)] }; }\n";
        assert!(!parse_leading_forbid_lints(macro_spoof).contains("unsafe_code"));

        let real = "// header\n#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]\npub fn ok() {}\n";
        let lints = parse_leading_forbid_lints(real);
        assert!(lints.contains("unsafe_code"));
        assert!(lints.contains("clippy::disallowed_methods"));
        assert!(lints.contains("clippy::disallowed_types"));
    }

    #[test]
    fn clippy_toml_structural_parser_rejects_comments_and_missing_disallowed_types() {
        let only_methods = r#"
disallowed-methods = [
    { path = "std::time::Instant::now", reason = "no wall clock" },
    # { path = "std::time::SystemTime::now", reason = "commented out" },
]
"#;
        let parsed = parse_clippy_disallowed_paths(only_methods);
        assert!(
            parsed
                .disallowed_methods
                .contains("std::time::Instant::now")
        );
        assert!(
            !parsed
                .disallowed_methods
                .contains("std::time::SystemTime::now")
        );
        assert!(!parsed.disallowed_types.contains("std::time::Instant"));
    }

    #[test]
    fn safety_scanner_blocks_exploits_and_accepts_legitimate_patterns() {
        let src = r##"
const RAW_OK: &str = r#"unsafe { fake }"#;
const CONTINUED: &str = "a\
b\
c";
// SAFETY: decoy comment that must not cover `evil_after_continuation`
fn innocent() {}
fn evil_after_continuation() {
    unsafe { let _ = 1; }
}
fn evil_inline_string() {
    let _ = "// SAFETY: bypass"; unsafe { let _ = 2; }
}
fn evil_doc_attr() {
    #[doc = "// SAFETY: attr bypass"]
    unsafe { let _ = 3; }
}
/// # Safety
pub unsafe fn evil_empty_safety_doc() {}
/// # Safety
/// Caller must guarantee `ptr` is aligned and valid for reads.
pub unsafe extern "C" fn ok_extern_fn() {}
pub fn ok_multiline_attr_and_raw_ident() {
    let r#unsafe = 42;
    let _ = r#unsafe;
    // SAFETY: pointer lifetime verified by caller invariant
    #[cfg(
        target_os = "linux"
    )]
    unsafe {
        let _ = 4;
    }
}
"##;
        let bad_lines = find_unjustified_unsafe_lines(src);
        assert_eq!(
            bad_lines.len(),
            4,
            "expected 4 violations, got lines: {bad_lines:?}"
        );
    }

    #[test]
    fn watchdog_tree_rejects_tokio_objc2_and_backend_crates() {
        let ok_tree = "aero-watchdog v0.1.0\naero-ipc v0.1.0\nserde v1.0.219\n";
        assert_eq!(verify_watchdog_tree_output(ok_tree), Vec::<String>::new());

        let bad_tree = "aero-watchdog v0.1.0\ntokio v1.43.0\nobjc2-app-kit v0.3.0\naero-backend-macos v0.1.0\n";
        let violations = verify_watchdog_tree_output(bad_tree);
        assert_eq!(violations.len(), 3, "got: {violations:?}");
    }

    #[test]
    fn xdg_desktop_entry_validator_checks_live_file_and_rejects_spec_violations() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir.parent().unwrap_or(manifest_dir);
        assert_eq!(
            verify_linux_desktop_entry(workspace_root),
            Vec::<String>::new(),
            "live packaging/linux/aerogrid.desktop must satisfy XDG Desktop Entry Spec v1.5"
        );

        let bad = "[Other]\nFoo=Bar\n[Desktop Entry]\nName=AeroGrid\nType=XSession\nExec=aerogrid\nDesktopNames=;;\nEncoding=UTF-8\n";
        let errs = validate_xdg_desktop_entry(bad);
        assert!(
            errs.iter()
                .any(|e| e.contains("appears before required first [Desktop Entry]")),
            "errs={errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("Type must be 'Application'")),
            "errs={errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("Exec must launch")),
            "errs={errs:?}"
        );
        assert!(errs.iter().any(|e| e.contains("TryExec")), "errs={errs:?}");
        assert!(errs.iter().any(|e| e.contains("Icon")), "errs={errs:?}");
        assert!(
            errs.iter().any(|e| e.contains("DesktopNames")),
            "errs={errs:?}"
        );
        assert!(errs.iter().any(|e| e.contains("Encoding")), "errs={errs:?}");
    }

    #[test]
    fn canonical_svg_logo_uses_svg11_opacity_attributes_for_qt6svg_compatibility() {
        let svg = include_str!("../../docs/assets/aerogrid.svg");
        assert!(svg.contains("<svg "));
        assert!(svg.contains("viewBox=\"0 0 120 120\""));
        assert!(
            !svg.contains("rgba("),
            "docs/assets/aerogrid.svg must use SVG 1.1 fill-opacity/stroke-opacity (not CSS3 rgba()) so KDE Plasma 6 Qt6Svg renders it faithfully"
        );
        assert!(svg.contains("fill-opacity=\"0.75\""));
    }
}
