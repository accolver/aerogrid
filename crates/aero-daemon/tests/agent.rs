#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_aerogrid-daemon");
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn host(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("AEROGRID_SOCKET", home.join("ipc/s.sock"))
        .env_remove("AEROGRID_REQUIRE_SESSION_TOKEN")
        .env_remove("AEROGRID_BACKEND");
    cmd
}

fn run(home: &Path, args: &[&str], input: &[u8], code: i32) -> Result<Vec<Value>> {
    let mut child = host(home)
        .arg("--agent")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    let out = child.wait_with_output()?;
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(std::str::from_utf8(&out.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?)
}

fn init() -> String {
    let req = json!({"jsonrpc":"2.0","id":"i","method":"initialize","params":{
        "clientInfo":{"name":"test","version":"1"},"capabilities":{},"protocolVersion":"2025-11-25"
    }});
    format!("{req}\n{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\n")
}

fn call(id: u32, name: &str, arguments: Value) -> String {
    let mut req = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name}});
    req["params"]["arguments"] = arguments;
    format!("{req}\n")
}

#[test]
fn stdio_lifecycle_permissions_and_recovery() -> Result {
    let temp = tempfile::tempdir()?;
    let mut input = "!\n[]\n".to_owned();
    input.push_str(&"x".repeat(aero_ipc::MAX_REQUEST_FRAME_BYTES + 2));
    input.push('\n');
    input.push_str(&call(0, "aerogrid_true", json!({})));
    input.push_str(&init());
    input.push_str("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
    for tool in [
        "aerogrid_eval",
        "aerogrid_workspace",
        "aerogrid_config_read",
        "aerogrid_config",
        "aerogrid_list_exec_env_vars",
        "aerogrid_trigger_binding",
        "aerogrid_run_callback",
        "aerogrid_subscribe",
        "internal-open-settings",
    ] {
        input.push_str(&call(2, tool, json!({})));
    }
    input.push_str(&call(
        3,
        "aerogrid_list_windows",
        json!({"args":["--unknown"]}),
    ));
    input.push_str(&call(4, "aerogrid_false", json!({})));
    input.push_str("{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}\n");
    let out = run(temp.path(), &["mcp"], input.as_bytes(), 0)?;
    assert_eq!(out.len(), 18);
    for (i, code) in [-32700, -32600, -32600, -32002].iter().enumerate() {
        assert_eq!(out[i]["error"]["code"], *code);
    }
    assert_eq!(out[4]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(out[4]["id"], "i");
    let tools = out[5]["result"]["tools"]
        .as_array()
        .ok_or("missing tools")?;
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true)
    );
    assert!(tools.iter().any(|t| t["name"] == "aerogrid_list_windows"));
    for denied in &out[6..15] {
        assert_eq!(denied["error"]["code"], -32602);
    }
    assert_eq!(out[15]["result"]["isError"], true);
    assert_eq!(out[16]["result"]["isError"], false);
    assert_eq!(out[16]["result"]["structuredContent"]["exitCode"], 1);
    assert_eq!(out[17]["result"], json!({}));
    Ok(())
}

#[test]
fn stateless_discovery_and_calls_require_metadata_per_request() -> Result {
    let temp = tempfile::tempdir()?;
    let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
    let mut req =
        json!({"id":1,"jsonrpc":"2.0","method":"server/discover","params":{"_meta":meta}});
    let mut input = format!("{req}\n");
    req["method"] = json!("tools/call");
    req["params"]["name"] = json!("aerogrid_true");
    input.push_str(&req.to_string());
    input.push('\n');
    req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("unknown");
    input.push_str(&req.to_string());
    input.push('\n');
    input.push_str(&call(4, "aerogrid_true", json!({})));
    let out = run(temp.path(), &["mcp"], input.as_bytes(), 0)?;
    assert_eq!(out[0]["result"]["supportedVersions"][0], "2026-07-28");
    assert_eq!(out[1]["result"]["resultType"], "complete");
    assert_eq!(out[1]["result"]["structuredContent"]["exitCode"], 0);
    assert_eq!(out[2]["error"]["code"], -32022);
    assert_eq!(out[3]["error"]["code"], -32002);
    Ok(())
}

#[test]
fn catalog_matches_tools_and_privileges_are_independent() -> Result {
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir()?;
    let all = ["--allow-sensitive", "--allow-config-write"];
    let [catalog] = &run(temp.path(), &["agent", all[0], all[1], "commands"], b"", 0)?[..] else {
        return Err("expected one catalog".into());
    };
    let commands = catalog["commands"].as_array().ok_or("missing catalog")?;
    assert_eq!(commands.len(), aero_cli_args::CmdKind::ALL.len());
    for flags in [&all[..], &all[0..1], &all[1..2], &["--allow-control"][..]] {
        let mut args = vec!["agent"];
        args.extend_from_slice(flags);
        args.push("tools");
        let listing = &run(temp.path(), &args, b"", 0)?[0];
        let tools = listing["tools"].as_array().ok_or("missing tools")?;
        let names = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), tools.len());
        assert_eq!(
            names.contains("aerogrid_config_edit"),
            flags.contains(&all[1])
        );
        assert_eq!(names.contains("aerogrid_eval"), flags.contains(&all[0]));
        assert_eq!(
            names.contains("aerogrid_close"),
            flags.contains(&all[0]) || flags.contains(&"--allow-control")
        );
        if flags == all {
            for cmd in commands {
                let name = cmd["command"].as_str().ok_or("missing command")?;
                let available = !matches!(
                    name,
                    "install-bridge" | "recover-windows" | "exec-and-forget" | "subscribe"
                );
                assert_eq!(
                    names.contains(format!("aerogrid_{}", name.replace('-', "_")).as_str()),
                    available,
                    "{name}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn edit_previews_validates_and_guards_revision() -> Result {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let file = home.join(".aerogrid.toml");
    let original = "# preserve me\nconfig-version = 2\n[mode.main.binding]\nalt-h = 'focus left'\n";
    fs::write(&file, original)?;
    let read = || run(home, &["agent", "--allow-config-read", "read"], b"", 0);
    let doc = &read()?[0];
    assert_eq!(doc["toml"], original);
    let mut edit = json!({"revision":doc["revision"],"find":"focus left","replace":"focus right"});
    let mut input = init() + &call(1, "aerogrid_config_edit", edit.clone());
    edit["apply"] = json!(true);
    let notification = json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"aerogrid_config_edit","arguments":edit}});
    input.push_str(&notification.to_string());
    input.push('\n');
    let mut bad = edit.clone();
    bad["replace"] = json!("unknown-command");
    input.push_str(&call(2, "aerogrid_config_edit", bad));
    let out = run(home, &["mcp", "--allow-config-write"], input.as_bytes(), 0)?;
    assert_eq!(out.len(), 3);
    assert_eq!(out[1]["result"]["structuredContent"]["applied"], false);
    assert_eq!(
        out[1]["result"]["structuredContent"]["profiles"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );
    assert_eq!(out[2]["result"]["isError"], true);
    assert_eq!(fs::read_to_string(&file)?, original);
    let args = [
        "agent",
        "--allow-config-write",
        "call",
        "aerogrid_config_edit",
    ];
    let payload = edit.to_string();
    assert_eq!(run(home, &args, payload.as_bytes(), 0)?[0]["applied"], true);
    let changed = original.replace("left", "right");
    assert_eq!(fs::read_to_string(&file)?, changed);
    assert_ne!(read()?[0]["revision"], doc["revision"]);
    assert!(
        run(home, &args, payload.as_bytes(), 2)?[0]["error"]
            .as_str()
            .is_some_and(|s| s.contains("changed"))
    );
    assert_eq!(fs::read_to_string(&file)?, changed);
    Ok(())
}

#[test]
fn agent_rejects_expansion_before_ipc_or_profile_synthesis() -> Result {
    let temp = tempfile::tempdir()?;
    let mut input = init();
    for fmt in ["%{window-title}".repeat(80), "x".repeat(8192)] {
        input.push_str(&call(
            1,
            "aerogrid_list_windows",
            json!({"args":["--all","--format",fmt]}),
        ));
    }
    let mut toml = format!("[mode.{}]\n", "a".repeat(1024));
    for n in 0..300 {
        use std::fmt::Write as _;
        writeln!(toml, "bad{n}=1")?;
    }
    input.push_str(&call(2, "aerogrid_config_validate", json!({"toml":toml})));
    let out = run(temp.path(), &["mcp"], input.as_bytes(), 0)?;
    for v in &out[1..3] {
        assert!(
            v["result"]["structuredContent"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("format"))
        );
    }
    assert!(
        out[3]["result"]["structuredContent"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("budget"))
    );
    Ok(())
}

#[test]
fn native_validation_and_save_can_clear_an_inherited_binding() -> Result {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let toml = b"[mode.main.binding]\nalt-h = \"\"\n";
    let result = run(home, &["agent", "validate"], toml, 0)?;
    assert_eq!(result[0]["valid"], true);
    assert_eq!(result[0]["warnings"], json!([]));
    let legacy = run(
        home,
        &["agent", "--config-path", ".aerospace.toml", "validate"],
        toml,
        0,
    )?;
    assert_eq!(legacy[0]["valid"], true);
    assert!(
        legacy[0]["warnings"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("config-version = 1"))
    );
    let doc = run(home, &["agent", "--allow-config-read", "read"], b"", 0)?;
    let revision = doc[0]["revision"].as_str().ok_or("missing revision")?;
    let saved = run(
        home,
        &["agent", "--allow-config-write", "apply", revision],
        toml,
        0,
    )?;
    assert_eq!(saved[0]["applied"], true);
    assert_eq!(fs::read(home.join(".aerogrid.toml"))?, toml);
    Ok(())
}

#[test]
fn legacy_symlink_and_oversized_files_are_protected() -> Result {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let legacy = home.join(".aerospace.toml");
    fs::write(&legacy, "# legacy")?;
    let read = ["agent", "--allow-config-read", "read"];
    let legacy_doc = &run(home, &read, b"", 0)?[0];
    let rev = legacy_doc["revision"].as_str().ok_or("missing revision")?;
    let args = ["agent", "--allow-config-write", "apply", rev];
    assert!(
        run(home, &args, b"", 2)?[0]["error"]
            .as_str()
            .is_some_and(|s| s.contains("Legacy"))
    );
    let native = home.join(".aerogrid.toml");
    std::os::unix::fs::symlink(&legacy, &native)?;
    run(home, &read, b"", 2)?;
    fs::remove_file(&native)?;
    fs::write(&native, "# legacy")?;
    run(home, &args, b"", 2)?;
    assert_eq!(fs::read_to_string(&native)?, "# legacy");
    fs::write(&native, vec![b' '; 128 * 1024 + 1])?;
    run(home, &read, b"", 2)?;
    assert_eq!(fs::read_to_string(legacy)?, "# legacy");
    Ok(())
}

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn required_token_errors_and_v1_downgrade_fail_closed() -> Result {
    use std::io::Read;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let dir = home.join("ipc");
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let args = ["--agent", "agent", "call", "aerogrid_list_modes"];
    for symlink in [false, true] {
        if symlink {
            std::os::unix::fs::symlink(home.join("missing"), dir.join("session.token"))?;
        }
        let out = host(home)
            .args(args)
            .env("AEROGRID_REQUIRE_SESSION_TOKEN", "1")
            .stdin(Stdio::null())
            .output()?;
        assert_eq!(out.status.code(), Some(2));
        let response: Value = serde_json::from_slice(&out.stdout)?;
        let message = response["error"].as_str().ok_or("missing error")?;
        assert!(!message.contains("connect"), "{message}");
        assert_eq!(
            message.contains("Required IPC token is missing"),
            !symlink,
            "{message}"
        );
    }
    fs::remove_file(dir.join("session.token"))?;
    let listener = UnixListener::bind(dir.join("s.sock"))?;
    listener.set_nonblocking(true)?;
    let mut guard = Guard(
        host(home)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::yield_now();
            }
            Err(e) => return Err(e.into()),
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut version = [0; 4];
    stream.read_exact(&mut version)?;
    assert_eq!(u32::from_le_bytes(version), 2);
    stream.write_all(&1u32.to_le_bytes())?;
    assert_eq!(stream.read(&mut version)?, 0);
    assert_eq!(guard.0.wait()?.code(), Some(2));
    let mut output = String::new();
    guard
        .0
        .stdout
        .take()
        .ok_or("missing stdout")?
        .read_to_string(&mut output)?;
    assert!(output.contains("downgrade"), "{output}");
    Ok(())
}

#[test]
fn authenticated_daemon_workspace_round_trip_and_read_only_denial() -> Result {
    for read_only in [false, true] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let socket = home.join("ipc/s.sock");
        fs::write(
            home.join(".aerogrid.toml"),
            "config-version = 2\n[ipc]\nrequire-session-token = true\n",
        )?;
        let mut daemon = host(home);
        daemon
            .arg("--mock-backend")
            .arg("--socket")
            .arg(&socket)
            .arg("--wal-path")
            .arg(home.join("wal/recovery.json"));
        if read_only {
            daemon.arg("--read-only");
        }
        let mut guard = Guard(daemon.stdout(Stdio::null()).spawn()?);
        let deadline = Instant::now() + Duration::from_secs(8);
        while !socket.exists() || !home.join("ipc/session.token").exists() {
            if Instant::now() >= deadline || guard.0.try_wait()?.is_some() {
                return Err(io::Error::other("daemon failed to create socket and token").into());
            }
            std::thread::yield_now();
        }
        let input = init()
            + &call(1, "aerogrid_workspace", json!({"args":["agent-test"]}))
            + &call(
                2,
                "aerogrid_list_workspaces",
                json!({"args":["--focused","--json"]}),
            )
            + &call(3, "aerogrid_eval", json!({"args":["workspace forbidden"]}));
        let out = run(home, &["mcp", "--allow-control"], input.as_bytes(), 0)?;
        assert_eq!(out[1]["result"]["isError"], read_only, "{out:?}");
        let focused = &out[2]["result"]["structuredContent"];
        assert_eq!(focused["exitCode"], 0, "{out:?}");
        assert_eq!(
            focused["data"][0]["workspace"] == "agent-test",
            !read_only,
            "{out:?}"
        );
        assert_eq!(out[3]["error"]["code"], -32602);
    }
    Ok(())
}
