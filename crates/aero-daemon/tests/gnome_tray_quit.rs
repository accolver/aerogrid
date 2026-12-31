#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use std::process::Stdio;
use std::time::Duration;

use aero_backend_linux_wayland::protocol::DaemonToGnomeBridge;
use aero_daemon::{WAL_SCHEMA_VERSION, WalDocument, WalPayload, current_os_boot_id};
use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};
use aero_platform::{HideMethod, PlatformWindowHandle, RecoveryEntry, Rect};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::timeout;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn journal() -> Result<Vec<u8>> {
    let doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: std::process::id(),
        os_boot_id: current_os_boot_id(),
        wal_seq: 1,
        updated_at_ms: 1,
        monitors: vec![],
        entries: vec![RecoveryEntry {
            handle: PlatformWindowHandle(42),
            pid: std::process::id(),
            process_start_time: 1,
            restore_rect: Rect::new(0, 0, 640, 480),
            parked_corner_pos: None,
            hide_method: HideMethod::WaylandMinimize,
            taskbar_removed: false,
            parked_size: None,
        }],
    })?;
    Ok(serde_json::to_vec(&doc)?)
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Success,
    Failed,
    NoReply,
    Overlap,
    ReadOnly,
}

async fn connect(
    bridge: &std::path::Path,
    daemon: &mut tokio::process::Child,
) -> Result<UnixStream> {
    loop {
        match UnixStream::connect(bridge).await {
            Ok(stream) => return Ok(stream),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                assert_eq!(daemon.try_wait()?, None, "daemon exited before bind");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

async fn private_shell() -> Result<(tokio::process::Child, zbus::Connection, String)> {
    let mut bus = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut address = String::new();
    BufReader::new(bus.stdout.take().ok_or("no bus stdout")?)
        .read_line(&mut address)
        .await?;
    // The real peer credential check must match the owner of org.gnome.Shell.
    let shell = zbus::connection::Builder::address(address.trim())
        .build()
        .await?;
    shell.request_name("org.gnome.Shell").await?;
    Ok((bus, shell, address))
}

async fn restore_token(
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
) -> Result<u64> {
    timeout(Duration::from_secs(3), async {
        while let Some(line) = lines.next_line().await? {
            if let DaemonToGnomeBridge::RestoreAll { token } = serde_json::from_str(&line)? {
                return Ok::<_, Box<dyn std::error::Error>>(token);
            }
        }
        Err("bridge closed before RestoreAll".into())
    })
    .await
    .map_err(|_| "authenticated Quit did not initiate RestoreAll")?
}

async fn quit(scenario: Scenario) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let socket = home.join("state/s.sock");
    let bridge = home.join("state/aerogrid-gnome.sock");
    let wal = home.join("recovery.json");
    let config = home.join("config.toml");
    std::fs::write(&config, "config-version = 2\n")?;
    let original = journal()?;
    std::fs::write(&wal, &original)?;

    let (mut bus, _shell, address) = private_shell().await?;
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("DBUS_SESSION_BUS_ADDRESS", address.trim())
        .env("DBUS_SYSTEM_BUS_ADDRESS", address.trim())
        .args(["--backend", "gnome", "--config-path"])
        .arg(config)
        .args((scenario == Scenario::ReadOnly).then_some("--read-only"))
        .arg("--socket")
        .arg(&socket)
        .arg("--wal-path")
        .arg(&wal)
        .kill_on_drop(true)
        .spawn()?;
    let stream = connect(&bridge, &mut daemon).await?;
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    writer
        .write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
        .await?;
    let replay = lines.next_line().await?.ok_or("no authenticated replay")?;
    let first: DaemonToGnomeBridge = serde_json::from_str(&replay)?;
    assert!(
        matches!(first, DaemonToGnomeBridge::UpdateRuntimeConfig { .. }),
        "expected runtime configuration first, received {first:?}"
    );
    writer
        .write_all(b"{\"type\":\"TrayAction\",\"action\":\"Quit\"}\n")
        .await?;
    if scenario != Scenario::ReadOnly {
        let token = restore_token(&mut lines).await?;
        assert_eq!(std::fs::read(&wal)?, original);
        assert!(matches!(
            try_acquire_socket_lock(&socket)?,
            SocketLockAttempt::HeldByAnotherProcess
        ));
        if scenario == Scenario::Overlap {
            // Hold the first restore open so a second Quit and SIGTERM overlap
            // shutdown without letting SIGTERM initiate it.
            writer
                .write_all(b"{\"type\":\"TrayAction\",\"action\":\"Quit\"}\n")
                .await?;
            let pid =
                rustix::process::Pid::from_raw(daemon.id().ok_or("daemon exited")?.try_into()?)
                    .ok_or("invalid daemon pid")?;
            rustix::process::kill_process(pid, rustix::process::Signal::TERM)?;
        }
        if scenario != Scenario::NoReply {
            let failed = usize::from(scenario == Scenario::Failed);
            let summary = serde_json::json!({
                "type": "RestoreSummary", "token": token, "restored": 1 - failed, "failed": failed
            });
            writer.write_all(format!("{summary}\n").as_bytes()).await?;
        }
    }
    assert!(
        timeout(Duration::from_secs(3), daemon.wait())
            .await??
            .success()
    );
    while let Some(line) = lines.next_line().await? {
        assert!(
            !matches!(
                serde_json::from_str(&line)?,
                DaemonToGnomeBridge::RestoreAll { .. }
            ),
            "unexpected RestoreAll"
        );
    }
    assert!(!socket.exists() && !bridge.exists());
    assert!(matches!(
        try_acquire_socket_lock(&socket)?,
        SocketLockAttempt::Acquired(_)
    ));
    if matches!(scenario, Scenario::Success | Scenario::Overlap) {
        assert!(!wal.exists());
    } else {
        assert!(
            wal.exists(),
            "Quit removed recovery evidence without confirmation"
        );
        assert_eq!(std::fs::read(wal)?, original);
    }
    bus.kill().await?;
    Ok(())
}

#[tokio::test]
async fn gnome_signal_during_session_bus_startup_releases_socket() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let socket = home.join("state/s.sock");
    let bus_path = home.join("bus");
    let bus = tokio::net::UnixListener::bind(&bus_path)?;
    let config = home.join("config.toml");
    std::fs::write(&config, "config-version = 2\n")?;
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", bus_path.display()),
        )
        .args(["--backend", "gnome", "--config-path"])
        .arg(config)
        .arg("--socket")
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()?;
    // Keep the session handshake pending after bind, before any bridge ingress.
    let _pending = timeout(Duration::from_secs(3), bus.accept()).await??;
    assert!(socket.exists());
    let pid = rustix::process::Pid::from_raw(daemon.id().ok_or("daemon exited")?.try_into()?)
        .ok_or("invalid daemon pid")?;
    rustix::process::kill_process(pid, rustix::process::Signal::INT)?;
    assert!(
        timeout(Duration::from_secs(3), daemon.wait())
            .await??
            .success()
    );
    assert!(!socket.exists());
    Ok(())
}

#[tokio::test]
async fn gnome_tray_quit() -> Result<()> {
    timeout(Duration::from_secs(10), quit(Scenario::Success)).await?
}

#[tokio::test]
async fn gnome_tray_quit_failed_restore_preserves_wal() -> Result<()> {
    timeout(Duration::from_secs(10), quit(Scenario::Failed)).await?
}

#[tokio::test]
async fn gnome_tray_quit_overlapping_sigterm_restores_once() -> Result<()> {
    timeout(Duration::from_secs(10), quit(Scenario::Overlap)).await?
}

#[tokio::test]
async fn gnome_tray_quit_read_only_preserves_wal() -> Result<()> {
    timeout(Duration::from_secs(10), quit(Scenario::ReadOnly)).await?
}

#[tokio::test]
async fn gnome_tray_quit_missing_reply_preserves_wal() -> Result<()> {
    timeout(Duration::from_secs(10), quit(Scenario::NoReply)).await?
}
