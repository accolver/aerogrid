#![forbid(unsafe_code)]

//! `aerospaced` daemon entrypoint (2-lane Brain actor & `PlanCoordinator` wired in Slice 4).

use std::process::ExitCode as StdExitCode;

use aero_classify::WindowDecision;
use aero_config::{SynthesizedConfig, TargetProfile};
use aero_core::CoreContext;
use aero_ipc::PROTOCOL_VERSION_V2;
use aero_platform::SimInstant;

fn run_args(args: &[String]) -> u8 {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") if args.len() == 1 => {
            println!(
                "aerospaced {} (IPC v{PROTOCOL_VERSION_V2})",
                env!("CARGO_PKG_VERSION")
            );
            0
        }
        Some("-v" | "--version") if args.len() == 1 => {
            println!("aerospaced {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some(other) => {
            eprintln!("ERROR: unknown or invalid daemon arguments starting at '{other}'");
            2
        }
        None => {
            let profile = default_host_profile();
            let ctx = CoreContext::new(profile, SynthesizedConfig::default(), SimInstant(0));
            let default_decision = WindowDecision::Tile;
            eprintln!(
                "ERROR: daemon runtime not yet started (v0.1.0 Slice 1 scaffold; profile={:?}, default_window={:?})",
                ctx.profile, default_decision
            );
            2
        }
    }
}

const fn default_host_profile() -> TargetProfile {
    #[cfg(target_os = "macos")]
    {
        TargetProfile::MacOs
    }
    #[cfg(target_os = "windows")]
    {
        TargetProfile::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        TargetProfile::LinuxX11
    }
}

fn main() -> StdExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    StdExitCode::from(run_args(&args))
}

#[cfg(test)]
mod tests {
    use super::run_args;

    #[test]
    fn daemon_version_and_help_exit_zero_and_invalid_flags_exit_two() {
        assert_eq!(run_args(&["-h".to_owned()]), 0);
        assert_eq!(run_args(&["--help".to_owned()]), 0);
        assert_eq!(run_args(&["-v".to_owned()]), 0);
        assert_eq!(run_args(&["--version".to_owned()]), 0);
        assert_eq!(run_args(&["--bogus".to_owned()]), 2);
        assert_eq!(run_args(&["--help".to_owned(), "--bogus".to_owned()]), 2);
    }
}
