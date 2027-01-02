//! Complete configuration schema structs covering all 26 upstream `AeroSpace` root keys +
//! 10 cross-platform extension keys and 5-profile validation results (TDD.md §4.1–§4.4).

use std::collections::BTreeMap;

use aero_cli_args::{
    CmdArgs, LayoutDescription, LogicalWorkspaceName, MonitorDescription, Shell, WorkspaceTarget,
};
use aero_platform::{BackendCapabilities, CompiledKeymap, MonitorInfo};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Upper bound on compiled NFA size for user-provided regexes (256 KiB; prevents ReDoS/OOM).
pub const CONFIG_REGEX_SIZE_LIMIT_BYTES: usize = 256 * 1024;

/// Compiles a case-insensitive linear-time Rust regex with a strict memory cap (`TDD.md §4.2`).
pub fn compile_case_insensitive_regex(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(CONFIG_REGEX_SIZE_LIMIT_BYTES)
        .build()
}

/// Cached precompiled regex attached to [`PerMonitorValue`] so layout hot-paths perform zero
/// regex compilation while keeping structural equality & serde driven solely by `monitor`.
#[derive(Debug, Clone, Default)]
pub struct CachedRegex(Option<Regex>);

impl PartialEq for CachedRegex {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CachedRegex {}

use crate::keymap::{KeyMappingConfig, ModeConfig};

/// Supported upstream `config-version` values (`TDD.md §4.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ConfigVersion {
    #[default]
    V1,
    V2,
}

/// Target OS family for `[[on-window-detected]] os = ...` filtering (`TDD.md §4.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetOs {
    MacOs,
    Linux,
    Windows,
}

impl TargetOs {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "macos" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            "windows" => Some(Self::Windows),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }
}

/// All 5 synthesized validation profiles validated on every OS (`TDD.md §4.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TargetProfile {
    MacOs,
    LinuxX11,
    LinuxGnome,
    LinuxKde,
    Windows,
}

impl TargetProfile {
    pub const ALL: [Self; 5] = [
        Self::MacOs,
        Self::LinuxX11,
        Self::LinuxGnome,
        Self::LinuxKde,
        Self::Windows,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::LinuxX11 => "linux/x11",
            Self::LinuxGnome => "linux/gnome",
            Self::LinuxKde => "linux/kde",
            Self::Windows => "windows",
        }
    }

    pub const fn target_os(self) -> TargetOs {
        match self {
            Self::MacOs => TargetOs::MacOs,
            Self::LinuxX11 | Self::LinuxGnome | Self::LinuxKde => TargetOs::Linux,
            Self::Windows => TargetOs::Windows,
        }
    }

    pub const fn is_linux(self) -> bool {
        matches!(self, Self::LinuxX11 | Self::LinuxGnome | Self::LinuxKde)
    }

    /// Canonical capability matrix for static profile validation (`TDD.md §6.1`).
    pub const fn default_capabilities(self) -> BackendCapabilities {
        match self {
            Self::MacOs => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::VOLUME_CONTROL)
                .union(BackendCapabilities::LOGIN_ITEM)
                .union(BackendCapabilities::TRAY_ICON),
            Self::LinuxX11 => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL),
            Self::LinuxGnome => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::MODAL_SWALLOWS_UNBOUND)
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::ASYNC_CONFIGURE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL)
                .union(BackendCapabilities::LOGIN_ITEM)
                .union(BackendCapabilities::TRAY_ICON),
            Self::LinuxKde => BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
                .union(BackendCapabilities::ASYNC_CONFIGURE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL)
                .union(BackendCapabilities::LOGIN_ITEM)
                .union(BackendCapabilities::TRAY_ICON),
            Self::Windows => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
                .union(BackendCapabilities::ASYNC_CONFIGURE)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL)
                .union(BackendCapabilities::LOGIN_ITEM)
                .union(BackendCapabilities::TRAY_ICON),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("[{severity:?}] {backtrace}: {message}")]
pub struct ConfigDiagnostic {
    pub severity: DiagnosticSeverity,
    pub backtrace: String,
    pub span: Option<SourceSpan>,
    pub profile: Option<TargetProfile>,
    pub message: String,
    pub prevent_reload: bool,
}

impl ConfigDiagnostic {
    pub fn format_upstream(&self) -> String {
        let tag = match self.severity {
            DiagnosticSeverity::Error => "ERROR",
            DiagnosticSeverity::Warning => "WARNING",
        };
        let loc = self
            .span
            .map_or(String::new(), |s| format!(" ({}:{})", s.line, s.column));
        let prof = self
            .profile
            .map_or(String::new(), |p| format!("[{}] ", p.as_str()));
        if self.backtrace.is_empty() {
            format!("[{tag}] {prof}{}{loc}", self.message)
        } else {
            format!("[{tag}] {prof}{}{loc}: {}", self.backtrace, self.message)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DefaultRootLayoutConfig {
    #[default]
    Tiles,
    Accordion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DefaultRootOrientationConfig {
    Horizontal,
    Vertical,
    #[default]
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DefaultAccordionOrientationConfig {
    #[default]
    Auto,
    Horizontal,
    Vertical,
    Inherit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NewWindowPlacementConfig {
    #[default]
    Focused,
    Root,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerMonitorValue<T> {
    pub monitor: MonitorDescription,
    pub value: T,
    #[serde(skip)]
    compiled_regex: CachedRegex,
}

impl<T> PerMonitorValue<T> {
    /// Creates a [`PerMonitorValue`] and precompiles any [`MonitorDescription::Pattern`] regex once.
    pub fn new(monitor: MonitorDescription, value: T) -> Self {
        let compiled_regex = match &monitor {
            MonitorDescription::Pattern(pat) => {
                CachedRegex(compile_case_insensitive_regex(pat).ok())
            }
            _ => CachedRegex(None),
        };
        Self {
            monitor,
            value,
            compiled_regex,
        }
    }
}

/// Scalar or monitor-matched dynamic value (`DynamicConfigValue.swift`, TDD.md §4.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DynamicConfigValue<T> {
    Constant(T),
    PerMonitor {
        rules: Vec<PerMonitorValue<T>>,
        default: T,
    },
}

impl<T: Default> Default for DynamicConfigValue<T> {
    fn default() -> Self {
        Self::Constant(T::default())
    }
}

impl<T: Copy> DynamicConfigValue<T> {
    /// Resolves the value for `monitor` using upstream first-matching-sorted-monitor rules.
    pub fn resolve_for_monitor(&self, monitor: &MonitorInfo, sorted_monitors: &[MonitorInfo]) -> T {
        match self {
            Self::Constant(v) => *v,
            Self::PerMonitor { rules, default } => {
                for rule in rules {
                    if let Some(matched) = resolve_monitor_description_with_regex(
                        &rule.monitor,
                        rule.compiled_regex.0.as_ref(),
                        sorted_monitors,
                    ) {
                        let same_monitor = if !matched.id.is_empty() && !monitor.id.is_empty() {
                            matched.id == monitor.id
                        } else {
                            matched.rect.x == monitor.rect.x && matched.rect.y == monitor.rect.y
                        };
                        if same_monitor {
                            return rule.value;
                        }
                    }
                }
                *default
            }
        }
    }
}

/// Resolves a [`MonitorDescription`] against `sorted_monitors` matching upstream `MonitorDescription.swift`.
pub fn resolve_monitor_description<'a>(
    desc: &MonitorDescription,
    sorted_monitors: &'a [MonitorInfo],
) -> Option<&'a MonitorInfo> {
    resolve_monitor_description_with_regex(desc, None, sorted_monitors)
}

fn resolve_monitor_description_with_regex<'a>(
    desc: &MonitorDescription,
    precompiled: Option<&Regex>,
    sorted_monitors: &'a [MonitorInfo],
) -> Option<&'a MonitorInfo> {
    match desc {
        MonitorDescription::Main => sorted_monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| sorted_monitors.first()),
        MonitorDescription::Secondary => {
            if sorted_monitors.len() == 2 {
                let main_idx = sorted_monitors
                    .iter()
                    .position(|m| m.is_primary)
                    .unwrap_or(0);
                sorted_monitors.get(1 - main_idx)
            } else {
                None
            }
        }
        MonitorDescription::SequenceNumber(one_based) => {
            let idx = usize::try_from(one_based.checked_sub(1)?).ok()?;
            sorted_monitors.get(idx)
        }
        MonitorDescription::Pattern(pat) => {
            if let Some(re) = precompiled {
                sorted_monitors.iter().find(|m| re.is_match(&m.name))
            } else {
                let re = compile_case_insensitive_regex(pat).ok()?;
                sorted_monitors.iter().find(|m| re.is_match(&m.name))
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapsConfig {
    pub inner_horizontal: DynamicConfigValue<i32>,
    pub inner_vertical: DynamicConfigValue<i32>,
    pub outer_left: DynamicConfigValue<i32>,
    pub outer_right: DynamicConfigValue<i32>,
    pub outer_top: DynamicConfigValue<i32>,
    pub outer_bottom: DynamicConfigValue<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecConfig {
    pub inherit_env_vars: bool,
    pub env_vars: BTreeMap<String, String>,
    pub shell: Vec<String>,
    pub resolved_env: BTreeMap<String, String>,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            inherit_env_vars: true,
            env_vars: BTreeMap::new(),
            shell: vec!["/bin/bash".to_owned(), "-c".to_owned()],
            resolved_env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyWindowMatcher {
    pub app_id: Option<String>,
    pub workspace: Option<String>,
    pub app_name_regex_substring: Option<String>,
    pub window_title_regex_substring: Option<String>,
    pub during_aerospace_startup: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowDetectedMatcher {
    Command(Shell<CmdArgs>),
    Legacy(LegacyWindowMatcher),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowDetectedCallback {
    pub matcher: WindowDetectedMatcher,
    pub check_further_callbacks: bool,
    pub run: Shell<CmdArgs>,
    pub os_filter: Vec<TargetOs>,
}

/// Extracts an equivalent [`AppLaunchRule`] from a `run` shell when it consists
/// exclusively of unconditional `layout floating` and/or direct
/// `move-node-to-workspace <ws>` commands (no compound `&&`/`||`/`|`, no flags).
#[must_use]
pub fn simple_app_launch_shell(shell: &Shell<CmdArgs>) -> Option<AppLaunchRule> {
    simple_launch_shell(shell, false)
}

fn simple_launch_shell(shell: &Shell<CmdArgs>, allow_tiling: bool) -> Option<AppLaunchRule> {
    fn collect(
        shell: &Shell<CmdArgs>,
        rule: &mut AppLaunchRule,
        count: &mut usize,
        allow_tiling: bool,
    ) -> bool {
        match shell {
            Shell::Empty => true,
            Shell::Seq(items) => items
                .iter()
                .all(|item| collect(item, rule, count, allow_tiling)),
            Shell::Cmd(CmdArgs::Layout {
                toggle_between,
                window_id: None,
                workspace: None,
                root: false,
                fail_if_noop: false,
                for_next_detected_window: false,
            }) if toggle_between.as_slice() == [LayoutDescription::Floating]
                || (allow_tiling && toggle_between.as_slice() == [LayoutDescription::Tiling]) =>
            {
                rule.floating = toggle_between[0] == LayoutDescription::Floating;
                *count += 1;
                true
            }
            Shell::Cmd(CmdArgs::MoveNodeToWorkspace {
                target: WorkspaceTarget::Direct(ws),
                wrap_around: false,
                fail_if_noop: false,
                window_id: None,
                focus_follows_window: false,
                explicit_stdin: None,
            }) => {
                rule.workspace = Some(ws.clone());
                *count += 1;
                true
            }
            _ => false,
        }
    }

    let mut rule = AppLaunchRule::default();
    let mut count = 0;
    (collect(shell, &mut rule, &mut count, allow_tiling) && count > 0).then_some(rule)
}

pub(crate) fn is_valid_launch_key(key: &str) -> bool {
    !key.trim().is_empty() && !key.chars().any(char::is_control)
}

// Outside character classes, punctuation such as `-` is literal with or without
// the backslash emitted by regex::escape. Never treat regex operators as text.
fn anchored_literal_matches(pattern: &str, title: &str) -> bool {
    let Some(body) = pattern.strip_prefix('^').and_then(|s| s.strip_suffix('$')) else {
        return false;
    };
    let mut pattern = body.chars();
    let mut title = title.chars();
    while let Some(ch) = pattern.next() {
        let literal = match ch {
            '\\' => match pattern.next() {
                Some(escaped) if r"\.+*?()|[]{}^$#&-~ ".contains(escaped) => escaped,
                _ => return false,
            },
            '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' => {
                return false;
            }
            _ => ch,
        };
        if title.next() != Some(literal) {
            return false;
        }
    }
    title.next().is_none()
}

impl WindowDetectedCallback {
    /// Returns `Some((app_id, rule))` when this callback is a simple,
    /// `if.app-id`-only rule whose actions are equivalent to `[app-launch]`.
    #[must_use]
    pub fn simple_app_launch_rule(&self) -> Option<(&str, AppLaunchRule)> {
        if !self.os_filter.is_empty() {
            return None;
        }
        let WindowDetectedMatcher::Legacy(m) = &self.matcher else {
            return None;
        };
        let app_id = m.app_id.as_deref()?;
        if !is_valid_launch_key(app_id)
            || m.workspace.is_some()
            || m.app_name_regex_substring.is_some()
            || m.window_title_regex_substring.is_some()
            || m.during_aerospace_startup.is_some()
        {
            return None;
        }
        let rule = simple_app_launch_shell(&self.run)?;
        Some((app_id, rule))
    }

    /// Only exact app ID and anchored literal title callbacks are replaceable by a
    /// `[window-launch]` rule. A broader regex remains a custom callback.
    #[must_use]
    pub fn simple_window_launch_matches(&self, app_id: &str, title: &str) -> bool {
        let WindowDetectedMatcher::Legacy(m) = &self.matcher else {
            return false;
        };
        self.os_filter.is_empty()
            && m.app_id.as_deref() == Some(app_id)
            && is_valid_launch_key(app_id)
            && is_valid_launch_key(title)
            && m.workspace.is_none()
            && m.app_name_regex_substring.is_none()
            && m.during_aerospace_startup.is_none()
            && m.window_title_regex_substring
                .as_deref()
                .is_some_and(|pattern| anchored_literal_matches(pattern, title))
            && simple_launch_shell(&self.run, true).is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcConfig {
    pub require_session_token: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusFollowsMouseConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdeConfig {
    #[serde(default = "default_true")]
    pub modal_overlay: bool,
}

impl Default for KdeConfig {
    fn default() -> Self {
        Self {
            modal_overlay: true,
        }
    }
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxConfig {
    pub use_physical_preset: bool,
    pub kde: KdeConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WindowsHideStrategy {
    #[default]
    Cloak,
    Minimize,
    Hide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WindowsHotkeyBackend {
    #[default]
    LowLevelHook,
    RegisterHotkey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsConfig {
    pub hide_strategy: WindowsHideStrategy,
    pub hotkey_backend: WindowsHotkeyBackend,
    pub mask_key_vk: u8,
}

impl Default for WindowsConfig {
    fn default() -> Self {
        Self {
            hide_strategy: WindowsHideStrategy::Cloak,
            hotkey_backend: WindowsHotkeyBackend::LowLevelHook,
            mask_key_vk: 0xE8,
        }
    }
}

/// Initial placement for a newly launched window with an exact app ID match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLaunchRule {
    pub floating: bool,
    pub workspace: Option<LogicalWorkspaceName>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowLaunchLayout {
    #[default]
    Default,
    Tiling,
    Floating,
}

/// Initial placement for an exact app ID and initial window title pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowLaunchRule {
    pub layout: WindowLaunchLayout,
    pub workspace: Option<String>,
}

/// Complete synthesized configuration for a specific [`TargetProfile`] (`TDD.md §4.2–§4.3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct SynthesizedConfig {
    pub version: ConfigVersion,
    pub after_startup_command: Shell<CmdArgs>,
    pub on_focus_changed: Shell<CmdArgs>,
    pub on_focused_monitor_changed: Shell<CmdArgs>,
    pub on_mode_changed: Shell<CmdArgs>,
    pub exec_on_workspace_change: Vec<String>,
    pub enable_normalization_flatten_containers: bool,
    pub enable_normalization_opposite_orientation_for_nested_containers: bool,
    pub default_root_container_layout: DefaultRootLayoutConfig,
    pub default_root_container_orientation: DefaultRootOrientationConfig,
    pub default_accordion_orientation: DefaultAccordionOrientationConfig,
    pub new_window_placement: NewWindowPlacementConfig,
    pub accordion_padding: i32,
    pub start_at_login: bool,
    pub auto_reload_config: bool,
    pub automatically_unhide_macos_hidden_apps: bool,
    pub experimental_native_tabs: bool,
    pub persistent_workspaces: Vec<LogicalWorkspaceName>,
    #[serde(default)]
    pub workspace_labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspace_default_monitor: BTreeMap<LogicalWorkspaceName, String>,
    #[serde(default)]
    pub app_launch: BTreeMap<String, AppLaunchRule>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub window_launch: BTreeMap<String, BTreeMap<String, WindowLaunchRule>>,
    pub workspace_to_monitor_force_assignment:
        BTreeMap<LogicalWorkspaceName, Vec<MonitorDescription>>,
    pub gaps: GapsConfig,
    pub focus_follows_mouse: FocusFollowsMouseConfig,
    pub exec: ExecConfig,
    pub key_mapping: KeyMappingConfig,
    pub modes: BTreeMap<String, ModeConfig>,
    pub on_window_detected: Vec<WindowDetectedCallback>,
    pub ipc: IpcConfig,
    pub linux: LinuxConfig,
    pub windows: WindowsConfig,
    pub keymaps: Vec<CompiledKeymap>,
}

impl SynthesizedConfig {
    /// Effective launch rule for `app_id`, preferring explicit `[app-launch]`
    /// entries over simple `if.app-id`-only `[[on-window-detected]]` callbacks.
    #[must_use]
    pub fn effective_app_launch_rule(&self, app_id: &str) -> Option<AppLaunchRule> {
        if let Some(rule) = self.app_launch.get(app_id) {
            return Some(rule.clone());
        }
        let mut combined: Option<AppLaunchRule> = None;
        for cb in &self.on_window_detected {
            let Some((id, rule)) = cb.simple_app_launch_rule() else {
                let could_match = match &cb.matcher {
                    WindowDetectedMatcher::Command(_) => true,
                    WindowDetectedMatcher::Legacy(m) => {
                        m.app_id.as_deref().is_none_or(|other| other == app_id)
                    }
                };
                if could_match && !cb.check_further_callbacks {
                    break;
                }
                continue;
            };
            if id != app_id {
                continue;
            }
            let entry = combined.get_or_insert_with(AppLaunchRule::default);
            if rule.floating {
                entry.floating = true;
            }
            if rule.workspace.is_some() {
                entry.workspace = rule.workspace;
            }
            if !cb.check_further_callbacks {
                break;
            }
        }
        combined
    }
}

impl Default for SynthesizedConfig {
    fn default() -> Self {
        Self {
            version: ConfigVersion::V1,
            after_startup_command: Shell::Empty,
            on_focus_changed: Shell::Empty,
            on_focused_monitor_changed: Shell::Empty,
            on_mode_changed: Shell::Empty,
            exec_on_workspace_change: Vec::new(),
            enable_normalization_flatten_containers: true,
            enable_normalization_opposite_orientation_for_nested_containers: true,
            default_root_container_layout: DefaultRootLayoutConfig::Tiles,
            default_root_container_orientation: DefaultRootOrientationConfig::Auto,
            default_accordion_orientation: DefaultAccordionOrientationConfig::Auto,
            new_window_placement: NewWindowPlacementConfig::Focused,
            accordion_padding: 30,
            start_at_login: false,
            auto_reload_config: false,
            automatically_unhide_macos_hidden_apps: false,
            experimental_native_tabs: false,
            persistent_workspaces: Vec::new(),
            workspace_to_monitor_force_assignment: BTreeMap::new(),
            workspace_labels: BTreeMap::new(),
            workspace_default_monitor: BTreeMap::new(),
            app_launch: BTreeMap::new(),
            window_launch: BTreeMap::new(),
            gaps: GapsConfig::default(),
            focus_follows_mouse: FocusFollowsMouseConfig::default(),
            exec: ExecConfig::default(),
            key_mapping: KeyMappingConfig::default(),
            modes: BTreeMap::new(),
            on_window_detected: Vec::new(),
            ipc: IpcConfig::default(),
            linux: LinuxConfig::default(),
            windows: WindowsConfig::default(),
            keymaps: Vec::new(),
        }
    }
}

/// Pure injected context for deterministic config parsing (zero syscalls / zero `std::env`).
#[derive(Debug, Clone)]
pub struct ParseOptions {
    pub active_profile: TargetProfile,
    pub inherited_env: BTreeMap<String, String>,
    pub running_experimental_native_tabs: Option<bool>,
    /// When `true` (native `.aerogrid.toml` / `aerogrid.toml`), layer the parsed document on top
    /// of embedded `DEFAULT_CONFIG_TOML` and treat exact `key = ""` in `[mode.<m>.binding]` as
    /// clearing an inherited default binding (`TDD.md §1.3, §4.1, §4.3`).
    pub merge_defaults: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        }
    }
}

/// Returns `true` when `path`'s filename is a legacy `AeroSpace` config (`.aerospace.toml` or
/// `aerospace.toml`), which remains strictly standalone for upstream parity.
#[must_use]
pub fn is_legacy_aerospace_config_path(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case(".aerospace.toml")
                || name.eq_ignore_ascii_case("aerospace.toml")
        })
}

/// Returns `true` when a discovered config file should merge on top of embedded
/// `DEFAULT_CONFIG_TOML`. Returns `false` when no file is on disk (`None`, already standalone
/// default) or when either the logical path or its canonical symlink target is a legacy
/// `.aerospace.toml` / `aerospace.toml` file.
#[must_use]
pub fn should_merge_defaults_for_paths(
    path: Option<&std::path::Path>,
    canonical_target: Option<&std::path::Path>,
) -> bool {
    let Some(path) = path else {
        return false;
    };
    !is_legacy_aerospace_config_path(path)
        && !canonical_target.is_some_and(is_legacy_aerospace_config_path)
}

/// Full 5-profile validation output (`TDD.md §4.3–§4.4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseConfigResult {
    pub active_profile: TargetProfile,
    pub profiles: BTreeMap<TargetProfile, SynthesizedConfig>,
    pub errors: Vec<ConfigDiagnostic>,
    pub warnings: Vec<ConfigDiagnostic>,
}

impl ParseConfigResult {
    /// Mirrors upstream `ParseConfigResult.allowReloadConfig`: `true` iff no fatal syntax/IO/ambiguity error.
    pub fn allow_reload_config(&self) -> bool {
        self.errors.iter().all(|e| !e.prevent_reload)
    }

    pub fn active_config(&self) -> &SynthesizedConfig {
        &self.profiles[&self.active_profile]
    }
}
