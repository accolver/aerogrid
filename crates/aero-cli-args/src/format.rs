//! Format-string interpolation, `FormatVar` / `PlainInterVar` catalogs, table alignment,
//! and typed `--json` serialization (`format.swift`, `formatToJson.swift`, `StringEx.swift`,
//! `ListWindowsCmdArgs.swift`, TDD.md §4.3, §5.1).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Token emitted by [`raw_interpolation_tokens`] or typed format-var parsers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterToken<T> {
    Literal(String),
    InterVar(T),
}

/// Object kinds supporting `%{...}` formatting (`AeroObjKind` in `ListWindowsCmdArgs.swift`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AeroObjKind {
    Window,
    Workspace,
    App,
    Monitor,
}

/// Window-scoped format variables (upstream + cross-OS extensions in TDD.md §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowFormatVar {
    WindowId,
    WindowIdNative,
    WindowIsFullscreen,
    WindowTitle,
    WindowLayout,
    WindowParentContainerLayout,
    // Cross-OS extensions (TDD.md §4.3):
    Os,
    DuringStartup,
    X11WmClass,
    X11WmInstance,
    X11WindowRole,
    WaylandAppId,
    Win32ExeName,
    Win32ClassName,
    Win32Aumid,
    MacosAxSubrole,
}

impl WindowFormatVar {
    pub const ALL: &'static [Self] = &[
        Self::WindowId,
        Self::WindowIdNative,
        Self::WindowIsFullscreen,
        Self::WindowTitle,
        Self::WindowLayout,
        Self::WindowParentContainerLayout,
        Self::Os,
        Self::DuringStartup,
        Self::X11WmClass,
        Self::X11WmInstance,
        Self::X11WindowRole,
        Self::WaylandAppId,
        Self::Win32ExeName,
        Self::Win32ClassName,
        Self::Win32Aumid,
        Self::MacosAxSubrole,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowId => "window-id",
            Self::WindowIdNative => "window-id-native",
            Self::WindowIsFullscreen => "window-is-fullscreen",
            Self::WindowTitle => "window-title",
            Self::WindowLayout => "window-layout",
            Self::WindowParentContainerLayout => "window-parent-container-layout",
            Self::Os => "os",
            Self::DuringStartup => "during-startup",
            Self::X11WmClass => "x11-wm-class",
            Self::X11WmInstance => "x11-wm-instance",
            Self::X11WindowRole => "x11-window-role",
            Self::WaylandAppId => "wayland-app-id",
            Self::Win32ExeName => "win32-exe-name",
            Self::Win32ClassName => "win32-class-name",
            Self::Win32Aumid => "win32-aumid",
            Self::MacosAxSubrole => "macos-ax-subrole",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "window-id" => Some(Self::WindowId),
            "window-id-native" => Some(Self::WindowIdNative),
            "window-is-fullscreen" => Some(Self::WindowIsFullscreen),
            "window-title" => Some(Self::WindowTitle),
            "window-layout" => Some(Self::WindowLayout),
            "window-parent-container-layout" => Some(Self::WindowParentContainerLayout),
            "os" => Some(Self::Os),
            "during-startup" => Some(Self::DuringStartup),
            "x11-wm-class" => Some(Self::X11WmClass),
            "x11-wm-instance" => Some(Self::X11WmInstance),
            "x11-window-role" => Some(Self::X11WindowRole),
            "wayland-app-id" => Some(Self::WaylandAppId),
            "win32-exe-name" => Some(Self::Win32ExeName),
            "win32-class-name" => Some(Self::Win32ClassName),
            "win32-aumid" => Some(Self::Win32Aumid),
            "macos-ax-subrole" => Some(Self::MacosAxSubrole),
            _ => None,
        }
    }
}

/// Workspace-scoped format variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceFormatVar {
    Workspace,
    WorkspaceIsFocused,
    WorkspaceIsVisible,
    WorkspaceRootContainerLayout,
}

impl WorkspaceFormatVar {
    pub const ALL: &'static [Self] = &[
        Self::Workspace,
        Self::WorkspaceIsFocused,
        Self::WorkspaceIsVisible,
        Self::WorkspaceRootContainerLayout,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::WorkspaceIsFocused => "workspace-is-focused",
            Self::WorkspaceIsVisible => "workspace-is-visible",
            Self::WorkspaceRootContainerLayout => "workspace-root-container-layout",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "workspace" => Some(Self::Workspace),
            "workspace-is-focused" => Some(Self::WorkspaceIsFocused),
            "workspace-is-visible" => Some(Self::WorkspaceIsVisible),
            "workspace-root-container-layout" => Some(Self::WorkspaceRootContainerLayout),
            _ => None,
        }
    }
}

/// App-scoped format variables (`app-id` accepted as cross-OS alias for `app-bundle-id`, TDD §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppFormatVar {
    AppBundleId,
    AppName,
    AppPid,
    AppExecPath,
    AppBundlePath,
}

impl AppFormatVar {
    pub const ALL: &'static [Self] = &[
        Self::AppBundleId,
        Self::AppName,
        Self::AppPid,
        Self::AppExecPath,
        Self::AppBundlePath,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppBundleId => "app-bundle-id",
            Self::AppName => "app-name",
            Self::AppPid => "app-pid",
            Self::AppExecPath => "app-exec-path",
            Self::AppBundlePath => "app-bundle-path",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "app-bundle-id" | "app-id" => Some(Self::AppBundleId),
            "app-name" => Some(Self::AppName),
            "app-pid" => Some(Self::AppPid),
            "app-exec-path" => Some(Self::AppExecPath),
            "app-bundle-path" => Some(Self::AppBundlePath),
            _ => None,
        }
    }
}

/// Monitor-scoped format variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MonitorFormatVar {
    MonitorId,
    MonitorAppkitNsscreenScreensId,
    MonitorName,
    MonitorIsMain,
}

impl MonitorFormatVar {
    pub const ALL: &'static [Self] = &[
        Self::MonitorId,
        Self::MonitorAppkitNsscreenScreensId,
        Self::MonitorName,
        Self::MonitorIsMain,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MonitorId => "monitor-id",
            Self::MonitorAppkitNsscreenScreensId => "monitor-appkit-nsscreen-screens-id",
            Self::MonitorName => "monitor-name",
            Self::MonitorIsMain => "monitor-is-main",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "monitor-id" => Some(Self::MonitorId),
            "monitor-appkit-nsscreen-screens-id" => Some(Self::MonitorAppkitNsscreenScreensId),
            "monitor-name" => Some(Self::MonitorName),
            "monitor-is-main" => Some(Self::MonitorIsMain),
            _ => None,
        }
    }
}

/// All typed `FormatVar`s (upstream 19 + cross-OS extensions, TDD.md §4.3, §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FormatVar {
    Window(WindowFormatVar),
    Workspace(WorkspaceFormatVar),
    App(AppFormatVar),
    Monitor(MonitorFormatVar),
}

impl FormatVar {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Window(v) => v.as_str(),
            Self::Workspace(v) => v.as_str(),
            Self::App(v) => v.as_str(),
            Self::Monitor(v) => v.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(v) = WindowFormatVar::parse(raw) {
            return Some(Self::Window(v));
        }
        if let Some(v) = WorkspaceFormatVar::parse(raw) {
            return Some(Self::Workspace(v));
        }
        if let Some(v) = AppFormatVar::parse(raw) {
            return Some(Self::App(v));
        }
        MonitorFormatVar::parse(raw).map(Self::Monitor)
    }

    /// True iff `self` is valid when formatting an object of `kind` (hierarchical inheritance).
    pub const fn is_supported_for(self, kind: AeroObjKind) -> bool {
        matches!(
            (kind, self),
            (AeroObjKind::Window, _)
                | (
                    AeroObjKind::Workspace,
                    Self::Workspace(_) | Self::Monitor(_)
                )
                | (AeroObjKind::App, Self::App(_))
                | (AeroObjKind::Monitor, Self::Monitor(_))
        )
    }
}

/// Plain formatting interpolation tokens (`%{right-padding}`, `%{newline}`, `%{tab}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlainInterVar {
    RightPadding,
    Newline,
    Tab,
}

impl PlainInterVar {
    pub const ALL: &'static [Self] = &[Self::RightPadding, Self::Newline, Self::Tab];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RightPadding => "right-padding",
            Self::Newline => "newline",
            Self::Tab => "tab",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "right-padding" => Some(Self::RightPadding),
            "newline" => Some(Self::Newline),
            "tab" => Some(Self::Tab),
            _ => None,
        }
    }
}

/// Unified interpolation variable (`FormatVar` or `PlainInterVar`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InterVar {
    Format(FormatVar),
    Plain(PlainInterVar),
}

impl InterVar {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Format(v) => v.as_str(),
            Self::Plain(v) => v.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(v) = FormatVar::parse(raw) {
            return Some(Self::Format(v));
        }
        PlainInterVar::parse(raw).map(Self::Plain)
    }
}

/// Returns all available `%{...}` variable names for `kind` (used in `--format` diagnostics).
pub fn available_inter_vars(kind: AeroObjKind) -> Vec<&'static str> {
    let mut out = Vec::new();
    match kind {
        AeroObjKind::App => {
            out.extend(AppFormatVar::ALL.iter().map(|v| v.as_str()));
        }
        AeroObjKind::Monitor => {
            out.extend(MonitorFormatVar::ALL.iter().map(|v| v.as_str()));
        }
        AeroObjKind::Workspace => {
            out.extend(WorkspaceFormatVar::ALL.iter().map(|v| v.as_str()));
            out.extend(MonitorFormatVar::ALL.iter().map(|v| v.as_str()));
        }
        AeroObjKind::Window => {
            out.extend(WindowFormatVar::ALL.iter().map(|v| v.as_str()));
            out.extend(WorkspaceFormatVar::ALL.iter().map(|v| v.as_str()));
            out.extend(MonitorFormatVar::ALL.iter().map(|v| v.as_str()));
            out.extend(AppFormatVar::ALL.iter().map(|v| v.as_str()));
        }
    }
    out.extend(PlainInterVar::ALL.iter().map(|v| v.as_str()));
    out
}

/// Exact upstream interpolation tokenizer (`StringEx.swift:115-150`).
///
/// Used both with `'%'` for `--format` / `test` and `'$'` for `[exec.env-vars]`.
pub fn raw_interpolation_tokens(
    input: &str,
    interpolation_char: char,
) -> Result<Vec<InterToken<String>>, String> {
    enum State {
        Literal(String),
        CharSeen(String),
        Var(String),
    }

    let mut state = State::Literal(String::new());
    let mut result = Vec::new();

    for opt_ch in input.chars().map(Some).chain(std::iter::once(None)) {
        match (state, opt_ch) {
            (State::Literal(lit), Some(c)) if c == interpolation_char => {
                state = State::CharSeen(lit);
            }
            (State::Literal(mut lit), Some(c)) => {
                lit.push(c);
                state = State::Literal(lit);
            }
            (State::Literal(lit), None) => {
                if !lit.is_empty() {
                    result.push(InterToken::Literal(lit));
                }
                state = State::Literal(String::new());
            }
            (State::CharSeen(lit), Some('{')) => {
                if !lit.is_empty() {
                    result.push(InterToken::Literal(lit));
                }
                state = State::Var(String::new());
            }
            (State::CharSeen(mut lit), Some(c)) if c == interpolation_char => {
                lit.push(interpolation_char);
                state = State::CharSeen(lit);
            }
            (State::CharSeen(mut lit), Some(c)) => {
                lit.push(interpolation_char);
                lit.push(c);
                state = State::Literal(lit);
            }
            (State::CharSeen(mut lit), None) => {
                lit.push(interpolation_char);
                result.push(InterToken::Literal(lit));
                state = State::Literal(String::new());
            }
            (State::Var(var), Some('}')) => {
                result.push(InterToken::InterVar(var));
                state = State::Literal(String::new());
            }
            (State::Var(var), Some('{')) => {
                return Err(format!(
                    "Can't parse '{var}{{' inside interpolation (Open curly brace is invalid character)"
                ));
            }
            (State::Var(var), Some(c)) if c == interpolation_char => {
                return Err(format!(
                    "Can't parse '{var}{c}' inside interpolation ('{interpolation_char}' is disallowed character)"
                ));
            }
            (State::Var(mut var), Some(c)) => {
                var.push(c);
                state = State::Var(var);
            }
            (State::Var(_), None) => return Err("Unbalanced curly braces".to_owned()),
        }
    }

    Ok(result)
}

/// Parses a `%`-interpolated format string into typed [`InterToken<InterVar>`].
pub fn parse_format_tokens(input: &str) -> Result<Vec<InterToken<InterVar>>, String> {
    let raw = raw_interpolation_tokens(input, '%')?;
    let mut out = Vec::with_capacity(raw.len());
    for tok in raw {
        match tok {
            InterToken::Literal(lit) => out.push(InterToken::Literal(lit)),
            InterToken::InterVar(name) => {
                let parsed = InterVar::parse(&name)
                    .ok_or_else(|| format!("Unknown interpolation variable '{name}'"))?;
                out.push(InterToken::InterVar(parsed));
            }
        }
    }
    Ok(out)
}

/// Parses a single `%{format-var}` argument (used by `test` / `test-not` LHS).
pub fn parse_single_format_var(input: &str) -> Result<FormatVar, String> {
    let raw = raw_interpolation_tokens(input, '%')?;
    match raw.as_slice() {
        [InterToken::InterVar(name)] => {
            FormatVar::parse(name).ok_or_else(|| format!("Unknown interpolation variable '{name}'"))
        }
        _ => Err("Left hand side must be a single interpolation variable".to_owned()),
    }
}

/// Validates that a custom `--format` string is legal with `--json` (upstream `List*CmdArgs.swift`
/// & `FormatTest.swift`): forbids non-space literals (only ASCII `' '` allowed) and forbids
/// `%{right-padding}`; allows `%{newline}`, `%{tab}`, and repeated vars (last wins).
pub fn validate_format_for_json(tokens: &[InterToken<InterVar>]) -> Result<(), String> {
    for tok in tokens {
        match tok {
            InterToken::Literal(lit) => {
                if !lit.chars().all(|c| c == ' ') {
                    return Err(format!(
                        "--json is incompatible with non-space literal '{lit}' in --format"
                    ));
                }
            }
            InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)) => {
                return Err("--json is incompatible with '%{right-padding}' in --format".to_owned());
            }
            InterToken::InterVar(_) => {}
        }
    }
    Ok(())
}

/// Typed JSON/display primitive emitted by `FormatVar` expansion (`format.swift:90-131`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Primitive {
    Bool(bool),
    Int(i64),
    String(String),
}

impl Primitive {
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::String(s) => s.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FormatError {
    #[error("unknown interpolation variable '{0}' for target object")]
    UnsupportedVar(String),
    #[error("'right-padding' interpolation variable cannot be expanded here")]
    RightPaddingUnsupported,
    #[error("failed to serialize JSON output: {0}")]
    JsonEncode(String),
}

struct FormatCell {
    value: String,
    right_pad: bool,
}

/// Formats rows into aligned text lines honoring `%{right-padding}` column alignment (`format.swift:50-87`).
pub fn format_rows<Row>(
    rows: &[Row],
    tokens: &[InterToken<InterVar>],
    kind: AeroObjKind,
    mut expand: impl FnMut(&Row, FormatVar) -> Result<Primitive, FormatError>,
) -> Result<Vec<String>, FormatError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let mut table: Vec<Vec<FormatCell>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells = Vec::new();
        let mut cur = String::new();
        for tok in tokens {
            match tok {
                InterToken::Literal(lit) => cur.push_str(lit),
                InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)) => {
                    cells.push(FormatCell {
                        value: std::mem::take(&mut cur),
                        right_pad: true,
                    });
                }
                InterToken::InterVar(InterVar::Plain(PlainInterVar::Newline)) => cur.push('\n'),
                InterToken::InterVar(InterVar::Plain(PlainInterVar::Tab)) => cur.push('\t'),
                InterToken::InterVar(InterVar::Format(fv)) => {
                    if !fv.is_supported_for(kind) {
                        return Err(FormatError::UnsupportedVar(fv.as_str().to_owned()));
                    }
                    cur.push_str(&expand(row, *fv)?.to_display_string());
                }
            }
        }
        cells.push(FormatCell {
            value: cur,
            right_pad: false,
        });
        table.push(cells);
    }

    let col_count = table[0].len();
    let mut col_widths = vec![0usize; col_count];
    for row in &table {
        for (c_idx, cell) in row.iter().enumerate() {
            let w = cell.value.chars().count();
            if w > col_widths[c_idx] {
                col_widths[c_idx] = w;
            }
        }
    }

    let mut lines = Vec::with_capacity(table.len());
    for row in table {
        let mut line = String::new();
        for (c_idx, cell) in row.into_iter().enumerate() {
            let char_len = cell.value.chars().count();
            line.push_str(&cell.value);
            if cell.right_pad {
                let pad = col_widths[c_idx].saturating_sub(char_len);
                for _ in 0..pad {
                    line.push(' ');
                }
            }
        }
        lines.push(line);
    }
    Ok(lines)
}

/// Formats rows into a typed JSON array matching upstream `formatToJson.swift`.
pub fn format_rows_json<Row>(
    rows: &[Row],
    tokens: &[InterToken<InterVar>],
    kind: AeroObjKind,
    ignore_right_padding: bool,
    mut expand: impl FnMut(&Row, FormatVar) -> Result<Primitive, FormatError>,
) -> Result<String, FormatError> {
    let mut list: Vec<BTreeMap<&'static str, Primitive>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut obj = BTreeMap::new();
        for tok in tokens {
            match tok {
                InterToken::Literal(_) => {}
                InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding))
                    if ignore_right_padding => {}
                InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)) => {
                    return Err(FormatError::RightPaddingUnsupported);
                }
                InterToken::InterVar(InterVar::Plain(PlainInterVar::Newline)) => {
                    obj.insert("newline", Primitive::String("\n".to_owned()));
                }
                InterToken::InterVar(InterVar::Plain(PlainInterVar::Tab)) => {
                    obj.insert("tab", Primitive::String("\t".to_owned()));
                }
                InterToken::InterVar(InterVar::Format(fv)) => {
                    if !fv.is_supported_for(kind) {
                        return Err(FormatError::UnsupportedVar(fv.as_str().to_owned()));
                    }
                    obj.insert(fv.as_str(), expand(row, *fv)?);
                }
            }
        }
        list.push(obj);
    }
    serde_json::to_string(&list).map_err(|e| FormatError::JsonEncode(e.to_string()))
}
