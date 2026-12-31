#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

use aero_daemon::config_file;
mod settings;

fn main() -> std::process::ExitCode {
    settings::dispatch().unwrap_or(std::process::ExitCode::FAILURE)
}
