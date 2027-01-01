//! Run with `cargo run -p aero-backend-macos --features popover-smoke --example popover-smoke`.
#[cfg(target_os = "macos")]
fn main() -> Result<(), String> {
    aero_backend_macos::native::tray::smoke::run()
}

#[cfg(not(target_os = "macos"))]
fn main() {}
