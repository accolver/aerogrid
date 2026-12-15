//! Read-only `WindowServer` probe for the hosted Aqua smoke test.
#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use aero_backend_macos::native::{
        cg_fallback_recovery_monitors, cg_window_layer_snapshot, process_start_time_us,
    };

    let mut args = std::env::args().skip(1);
    let pid = args.next().ok_or("missing fixture PID")?.parse::<u32>()?;
    let first = args.next().ok_or("missing first window")?.parse::<u32>()?;
    let second = args
        .next()
        .ok_or("missing control window")?
        .parse::<u32>()?;
    if first == second || first == 0 || second == 0 {
        return Err("invalid window IDs".into());
    }
    let start = process_start_time_us(pid).ok_or("fixture process disappeared")?;
    let displays = cg_fallback_recovery_monitors();
    if start == 0
        || !displays
            .iter()
            .any(|m| m.rect.width > 0 && m.rect.height > 0)
    {
        return Err("invalid process identity or display".into());
    }
    let layers = cg_window_layer_snapshot();
    if !layers.contains(&(second, 0)) {
        return Err("control window absent from normal layer".into());
    }
    let state = if layers.contains(&(first, 0)) {
        "visible"
    } else if layers.iter().any(|&(id, _)| id == first) {
        return Err("unexpected fixture layer".into());
    } else {
        "absent"
    };
    println!("{start} {state}");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("This probe requires a macOS WindowServer session.");
    std::process::exit(2);
}
