#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

use aero_daemon::config_file;
mod settings;

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    if let Some(code) = aero_daemon::agent::dispatch() {
        return code;
    }
    settings::dispatch().unwrap_or(std::process::ExitCode::FAILURE)
}
