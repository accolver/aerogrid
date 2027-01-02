//! Local, synchronous agent entry points. Never run on the Brain actor.

mod config;
mod mcp;
mod tools;

#[doc(hidden)]
pub use mcp::fuzz_envelope;

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use aero_ipc::MAX_REQUEST_FRAME_BYTES;
use serde_json::{Value, json};

use crate::config_file::{Result, io as checked};

const HELP: &str = "\
USAGE: aerogrid mcp [options]                        MCP over stdio
       aerogrid agent [options] commands             CLI catalog and format variables
       aerogrid agent [options] tools                Enabled tool schemas
       aerogrid agent [options] call NAME            JSON argument object on stdin
       aerogrid agent [options] defaults             Embedded default TOML as JSON
       aerogrid agent [options] validate             Check TOML from stdin on all profiles
       aerogrid agent [options] read                 Read local TOML and revision
       aerogrid agent [options] apply REVISION       Validate and save TOML from stdin

Default access: list windows, workspaces, monitors, apps and modes; offline help and validation.
  --allow-control       Change the desktop, including closing windows and firing hooks
  --allow-config-read   Read effective and on-disk config (may contain secrets)
  --allow-config-write  Also save and reload config (can execute code)
  --allow-sensitive     Control + read + eval, bindings, callbacks, debug and environment
  --config-path PATH    Pin local edits to an existing file; does not retarget daemon IPC
  --profile PROFILE     macos, linux/x11, linux/gnome, linux/kde or windows for warnings";

#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
enum ConfigAccess {
    #[default]
    None,
    Read,
    Write,
}

#[derive(Default)]
struct Access {
    control: bool,
    config: ConfigAccess,
    sensitive: bool,
    path: Option<PathBuf>,
    profile: Option<aero_config::TargetProfile>,
}

impl Access {
    fn read(&self) -> bool {
        self.config >= ConfigAccess::Read || self.sensitive
    }

    fn write(&self) -> bool {
        self.config == ConfigAccess::Write
    }

    fn parse(mut args: &[String]) -> Result<(Self, &[String])> {
        let mut access = Self::default();
        while let Some((option, rest)) = args.split_first() {
            if !option.starts_with('-') {
                break;
            }
            args = rest;
            match option.as_str() {
                "--allow-control" => access.control = true,
                "--allow-config-read" => access.config = access.config.max(ConfigAccess::Read),
                "--allow-config-write" => access.config = ConfigAccess::Write,
                "--allow-sensitive" => {
                    access.control = true;
                    access.sensitive = true;
                }
                "--config-path" | "--profile" => {
                    let (value, tail) = args
                        .split_first()
                        .ok_or_else(|| format!("Missing value for {option}"))?;
                    args = tail;
                    if option == "--profile" {
                        access.profile = Some(
                            aero_config::TargetProfile::ALL
                                .into_iter()
                                .find(|p| p.as_str() == value)
                                .ok_or("Unknown profile")?,
                        );
                    } else {
                        access.path = Some(checked(std::path::absolute(value))?);
                    }
                }
                _ => return Err(format!("Unknown option {option}")),
            }
        }
        Ok((access, args))
    }
}

/// Dispatch before touching daemon flags, GUI initialization or logging.
pub fn dispatch() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != "--agent" {
        return None;
    }
    let args = args
        .map(|a| {
            a.into_string()
                .map_err(|_| "Expected UTF-8 arguments".to_owned())
        })
        .collect::<Result<Vec<_>>>();
    Some(match args.and_then(|a| run(&a)) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("ERROR: {e}");
            ExitCode::from(2)
        }
    })
}

fn input() -> Result<String> {
    let mut s = String::new();
    checked(
        io::stdin()
            .take(MAX_REQUEST_FRAME_BYTES as u64 + 1)
            .read_to_string(&mut s),
    )?;
    if s.len() > MAX_REQUEST_FRAME_BYTES {
        return Err("Input exceeds 1 MiB".into());
    }
    Ok(s)
}

fn run(args: &[String]) -> Result<u8> {
    let (mode, options) = args.split_first().ok_or(HELP)?;
    if matches!(options, [arg] if arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return Ok(0);
    }
    let (access, rest) = Access::parse(options)?;
    if mode == "mcp" && rest.is_empty() {
        checked(mcp::serve(&access, io::stdin().lock(), io::stdout().lock()))?;
        return Ok(0);
    }
    if mode != "agent" {
        return Err(HELP.into());
    }
    let result = match rest {
        [op] if op == "tools" => Ok(json!({"tools": tools::list(&access)})),
        [op] if op == "commands" => Ok(tools::catalog(&access)),
        [op] if op == "defaults" => Ok(config::defaults()),
        [op] if op == "validate" => config::validate(&access, &input()?),
        [op] if op == "read" && access.read() => config::read(&access),
        [op, revision] if op == "apply" && access.write() => config::edit(
            &access,
            json!({"revision":revision,"toml":input()?,"apply":true}),
        ),
        [op, name] if op == "call" => {
            let text = input()?;
            let args = if text.trim().is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str(&text).map_err(|e| e.to_string())
            };
            args.and_then(|a| tools::call(&access, name, a))
        }
        _ => return Err(HELP.into()),
    };
    let value = outcome(result);
    checked(writeln!(io::stdout().lock(), "{value}"))?;
    Ok(exit_code(&value))
}

fn outcome(result: Result<Value>) -> Value {
    result.unwrap_or_else(|message| json!({"exitCode":2, "error":message}))
}

fn exit_code(value: &Value) -> u8 {
    match value["exitCode"].as_i64() {
        None | Some(0) => 0,
        Some(1) => 1,
        Some(_) => 2,
    }
}
