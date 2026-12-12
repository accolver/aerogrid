#![forbid(unsafe_code)]

//! Thin `< 5 ms` CLI client (`aerospace`).
//!
//! Strictly depends ONLY on `aero-cli-args` and `aero-ipc` (zero OS-windowing or D-Bus crates,
//! enforced mechanically by `cargo xtask verify-deps`).

use std::process::ExitCode as StdExitCode;

use aero_cli_args::ExitCode;
use aero_ipc::PROTOCOL_VERSION_V2;

fn dispatch(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        None => {
            eprintln!("USAGE: aerospace [-h|--help] [-v|--version] <subcommand> [<args>...]");
            ExitCode::Error
        }
        Some("-h" | "--help") => {
            println!(
                "aerospace {} (IPC protocol v{PROTOCOL_VERSION_V2})\n\
                 USAGE: aerospace [-h|--help] [-v|--version] <subcommand> [<args>...]",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::Success
        }
        Some("-v" | "--version") => {
            println!(
                "aerospace CLI client version: {}",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::Success
        }
        // Matches upstream `_main.swift`: `true` and `false` short-circuit locally without IPC.
        Some("true") if args.len() == 1 => ExitCode::Success,
        Some("false") if args.len() == 1 => ExitCode::False,
        Some(cmd) => {
            eprintln!(
                "ERROR: command '{cmd}' requires a running aerospaced server (IPC wired in Slice 4)"
            );
            ExitCode::Error
        }
    }
}

fn main() -> StdExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = u8::try_from(dispatch(&args).as_i32()).unwrap_or(2);
    StdExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_exit_codes_match_upstream_short_circuits() {
        assert_eq!(dispatch(&[]), ExitCode::Error);
        assert_eq!(dispatch(&["--help".to_owned()]), ExitCode::Success);
        assert_eq!(dispatch(&["--version".to_owned()]), ExitCode::Success);
        assert_eq!(dispatch(&["true".to_owned()]), ExitCode::Success);
        assert_eq!(dispatch(&["false".to_owned()]), ExitCode::False);
        assert_eq!(
            dispatch(&["true".to_owned(), "extra".to_owned()]),
            ExitCode::Error
        );
    }
}
