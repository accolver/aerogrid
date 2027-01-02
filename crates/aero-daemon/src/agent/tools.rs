use aero_cli_args::{
    AeroObjKind, CmdArgs, CmdKind, ParsedCmd, available_inter_vars, parse_cmd_args,
};
use aero_ipc::client::{IpcClient, IpcClientConfig};
use aero_ipc::{ClientRequest, MAX_STDIN_LINES};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Access, Result, config};

#[derive(Clone, Copy, PartialEq)]
enum Permission {
    Inspect,
    Control,
    Read,
    Reload,
    Sensitive,
    CliOnly,
    ConfigOnly,
}

// Exhaustive so new CLI commands require an explicit policy review.
fn permission(kind: CmdKind) -> Permission {
    use CmdKind as C;
    match kind {
        C::ListWindows
        | C::ListApps
        | C::ListModes
        | C::ListMonitors
        | C::ListWorkspaces
        | C::True
        | C::False => Permission::Inspect,
        C::Config => Permission::Read,
        C::ReloadConfig => Permission::Reload,
        C::DebugWindows | C::Eval | C::ListExecEnvVars | C::RunCallback | C::TriggerBinding => {
            Permission::Sensitive
        }
        C::Subscribe | C::RecoverWindows | C::InstallBridge => Permission::CliOnly,
        C::ExecAndForget => Permission::ConfigOnly,
        C::BalanceSizes
        | C::Close
        | C::CloseAllWindowsButCurrent
        | C::Echo
        | C::Enable
        | C::FlattenWorkspaceTree
        | C::Focus
        | C::FocusBackAndForth
        | C::FocusMonitor
        | C::Fullscreen
        | C::Gaps
        | C::JoinWith
        | C::Layout
        | C::MacosNativeFullscreen
        | C::MacosNativeMinimize
        | C::Mode
        | C::Move
        | C::MoveMouse
        | C::MoveNodeToMonitor
        | C::MoveNodeToWorkspace
        | C::MoveWorkspaceToMonitor
        | C::Resize
        | C::Split
        | C::SummonWorkspace
        | C::Swap
        | C::Test
        | C::TestNot
        | C::Volume
        | C::Workspace
        | C::WorkspaceBackAndForth => Permission::Control,
    }
}

impl Permission {
    fn enabled(self, access: &Access) -> bool {
        match self {
            Self::Inspect => true,
            Self::Control => access.control,
            Self::Read => access.read(),
            Self::Reload => access.write() || access.sensitive,
            Self::Sensitive => access.sensitive,
            Self::CliOnly | Self::ConfigOnly => false,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Inspect => "default",
            Self::Control => "--allow-control",
            Self::Read => "--allow-config-read",
            Self::Reload => "--allow-config-write or --allow-sensitive",
            Self::Sensitive => "--allow-sensitive",
            Self::CliOnly => "CLI only",
            Self::ConfigOnly => "config only",
        }
    }
}

fn name(kind: CmdKind) -> String {
    format!("aerogrid_{}", kind.as_str().replace('-', "_"))
}

pub(super) fn catalog(access: &Access) -> Value {
    let commands = CmdKind::ALL
        .iter()
        .map(|&kind| {
            let p = permission(kind);
            json!({"command":kind.as_str(), "usage":kind.help_text(), "access":p.label(),
            "tool":p.enabled(access).then(||name(kind))})
        })
        .collect::<Vec<_>>();
    json!({"commands":commands, "formatVariables":{
        "windows":available_inter_vars(AeroObjKind::Window),
        "monitors":available_inter_vars(AeroObjKind::Monitor),
        "apps":available_inter_vars(AeroObjKind::App),
        "workspaces":available_inter_vars(AeroObjKind::Workspace)
    }})
}

fn tool(
    name: &str,
    description: &str,
    properties: &Value,
    required: &[&str],
    read_only: bool,
) -> Value {
    json!({"name":name, "description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
        "annotations":{"readOnlyHint":read_only,"destructiveHint":!read_only}
    })
}

pub(super) fn list(access: &Access) -> Vec<Value> {
    let mut tools = vec![
        tool(
            "aerogrid_commands",
            "Discover all CLI commands, permissions, usage and %{format} variables.",
            &json!({}),
            &[],
            true,
        ),
        tool(
            "aerogrid_config_defaults",
            "Get the built-in TOML as a starting template, including bindings and comments.",
            &json!({}),
            &[],
            true,
        ),
        tool(
            "aerogrid_config_validate",
            "Validate proposed TOML across all five profiles without saving or executing it.",
            &json!({"toml":{"type":"string"}}),
            &["toml"],
            true,
        ),
    ];
    if access.read() {
        tools.push(tool("aerogrid_config_read",
            "Read the local TOML, path and revision. Can contain secrets. Compare with the live config --config-path before editing.",
            &json!({}),&[],true));
    }
    if access.write() {
        tools.push(tool("aerogrid_config_edit",
            "Preview a validated edit using the revision from config_read. Supply full toml OR unique find + replace text. Only set apply=true after user approval: auto-reload can execute commands.",
            &json!({
            "revision":{"type":"string"}, "toml":{"type":"string"},
            "find":{"type":"string","minLength":1}, "replace":{"type":"string"},
            "apply":{"type":"boolean","default":false}
        }),&["revision"],false));
    }
    for &kind in CmdKind::ALL {
        let p = permission(kind);
        if !p.enabled(access) {
            continue;
        }
        let mut props = json!({
            "args":{"type":"array","items":{"type":"string"},"maxItems":256,
                "description":"CLI tokens after the command, one string per argument. Omit for default JSON list queries. Custom --format requires --json."}
        });
        if matches!(
            kind,
            CmdKind::Eval | CmdKind::Workspace | CmdKind::MoveNodeToWorkspace
        ) {
            props["stdin"] = json!({"type":"string","description":"Explicit --stdin payload, up to 1000 lines."});
        }
        tools.push(tool(
            &name(kind),
            kind.help_text(),
            &props,
            &[],
            matches!(p, Permission::Inspect | Permission::Read),
        ));
    }
    tools
}

pub(super) fn known(access: &Access, tool: &str) -> bool {
    match tool {
        "aerogrid_commands" | "aerogrid_config_defaults" | "aerogrid_config_validate" => true,
        "aerogrid_config_read" => access.read(),
        "aerogrid_config_edit" => access.write(),
        _ => command(access, tool).is_some(),
    }
}

fn command(access: &Access, tool: &str) -> Option<CmdKind> {
    CmdKind::ALL
        .iter()
        .copied()
        .find(|&k| permission(k).enabled(access) && name(k) == tool)
}

pub(super) fn call(access: &Access, tool: &str, args: Value) -> Result<Value> {
    if !known(access, tool) {
        return Err(
            "Unknown or disabled tool. Check enabled tools and startup permissions.".into(),
        );
    }
    let obj = args.as_object().ok_or("Expected an argument object")?;
    match tool {
        "aerogrid_commands" if obj.is_empty() => Ok(catalog(access)),
        "aerogrid_config_defaults" if obj.is_empty() => Ok(config::defaults()),
        "aerogrid_config_validate" if obj.len() == 1 => config::validate(
            access,
            args["toml"].as_str().ok_or("Expected a toml string")?,
        ),
        "aerogrid_config_read" if obj.is_empty() => config::read(access),
        "aerogrid_config_edit" => config::edit(access, args),
        _ => run_command(
            command(access, tool).ok_or("Unexpected tool arguments")?,
            args,
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    stdin: String,
}

fn run_command(kind: CmdKind, value: Value) -> Result<Value> {
    let supplied_stdin = value.get("stdin").is_some();
    let Arguments { mut args, stdin } = serde_json::from_value(value).map_err(|e| e.to_string())?;
    if args.len() > 256 || stdin.lines().count() > MAX_STDIN_LINES {
        return Err("Exceeded 256 arguments or 1000 stdin lines".into());
    }
    if permission(kind) == Permission::Inspect && args.iter().map(String::len).sum::<usize>() > 4096
    {
        return Err("List filters and format must fit in 4096 bytes".into());
    }
    if args.is_empty() {
        match kind {
            CmdKind::ListWindows | CmdKind::ListWorkspaces => {
                args.extend(["--all".into(), "--json".into()]);
            }
            CmdKind::ListApps | CmdKind::ListMonitors | CmdKind::ListModes => {
                args.push("--json".into());
            }
            _ => {}
        }
    }
    args.insert(0, kind.as_str().to_owned());
    let parsed = match parse_cmd_args(&args) {
        ParsedCmd::Cmd(cmd) if cmd.kind() == kind => cmd,
        ParsedCmd::Help(help) => return Ok(json!({"exitCode":0,"stdout":help})),
        ParsedCmd::Failure { msg, .. } => return Err(msg),
        ParsedCmd::Cmd(_) => return Err("Unexpected parsed command".into()),
    };
    // JSON uses one field per variable. Literal text and column padding cannot
    // multiply a client-controlled template by the number of windows.
    if let CmdArgs::ListWindows { format, json, .. }
    | CmdArgs::ListMonitors { format, json, .. }
    | CmdArgs::ListApps { format, json, .. }
    | CmdArgs::ListWorkspaces { format, json, .. } = &parsed
        && !format.is_default
        && (!json || format.tokens.len() > 64)
    {
        return Err("Custom --format requires --json and at most 64 format tokens".into());
    }
    if supplied_stdin != parsed.expects_stdin(supplied_stdin)? {
        return Err("Pass stdin together with --stdin only".into());
    }
    if matches!(kind, CmdKind::True | CmdKind::False) {
        return Ok(json!({"exitCode":i32::from(kind == CmdKind::False),"stdout":"","stderr":""}));
    }
    let json_output = args.iter().any(|a| a == "--json")
        && matches!(permission(kind), Permission::Inspect | Permission::Read);
    let request = ClientRequest::new(args, stdin, None, None);
    let mut answer = client()?
        .send_request(&request)
        .map_err(|e| e.to_string())?;
    if json_output && answer.exit_code == 0 && answer.data.is_none() {
        answer.data = serde_json::from_str(&answer.stdout).ok();
    }
    serde_json::to_value(answer).map_err(|e| e.to_string())
}

fn client() -> Result<IpcClient> {
    #[cfg(unix)]
    let path = aero_ipc::unix_sec::resolve_default_socket_path().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let path = {
        let raw = std::env::var("AEROGRID_SOCKET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"\\.\pipe\aerogrid".to_owned());
        aero_ipc::validate_windows_pipe_path(&raw)?;
        std::path::PathBuf::from(raw)
    };
    let mut config = IpcClientConfig::new(path);
    // Both transports gate v1 fallback on this flag. Never replay a lost response.
    config.require_session_token = true;
    if std::env::var("AEROGRID_REQUIRE_SESSION_TOKEN")
        .is_ok_and(|s| s == "1" || s.eq_ignore_ascii_case("true"))
    {
        #[cfg(unix)]
        let token = aero_ipc::unix_sec::read_sibling_session_token(&config.socket_path);
        #[cfg(windows)]
        let token = match std::env::var("AEROGRID_SESSION_TOKEN") {
            Ok(t) if !t.is_empty() => Ok(Some(t)),
            _ => aero_ipc::win_sec::default_windows_session_token_path()
                .and_then(|p| aero_ipc::win_sec::read_windows_session_token(&p)),
        };
        config.session_token = Some(
            token
                .map_err(|e| e.to_string())?
                .ok_or("Required IPC token is missing")?,
        );
    }
    Ok(IpcClient::new(config))
}
