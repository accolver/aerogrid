#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use std::process::Stdio;
use std::time::Duration;

use aero_backend_linux_wayland::protocol::DaemonToGnomeBridge;
use aero_daemon::{DiskWalWriter, WAL_SCHEMA_VERSION, WalDocument, WalPayload, WalWriter};
use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};
use aero_platform::{HideMethod, PlatformWindowHandle, RecoveryEntry, Rect};
use rustix::process::{Pid, Signal, kill_process};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;

fn seed_journal(path: &std::path::Path) -> Vec<u8> {
    let doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: 999_999,
        os_boot_id: aero_daemon::current_os_boot_id(),
        wal_seq: 12,
        updated_at_ms: 1_000,
        monitors: vec![],
        entries: vec![RecoveryEntry {
            handle: PlatformWindowHandle(42),
            pid: 123,
            process_start_time: 1,
            restore_rect: Rect::new(0, 0, 800, 600),
            parked_corner_pos: None,
            hide_method: HideMethod::WaylandMinimize,
            taskbar_removed: false,
            parked_size: None,
        }],
    })
    .unwrap();
    DiskWalWriter::new(path.to_owned()).write_wal(&doc).unwrap();
    assert_eq!(aero_daemon::read_and_verify_wal(path).unwrap(), Some(doc));
    std::fs::read(path).unwrap()
}

#[derive(Clone, Copy, PartialEq)]
enum Shutdown {
    Confirmed,
    Partial,
    Stale,
    ReadOnly,
    KdeNoPeer,
}

fn request_shutdown(pid: u32) {
    kill_process(
        Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
        Signal::TERM,
    )
    .unwrap();
}

async fn shutdown_on_private_bus(address: &str, scenario: Shutdown) {
    let kde = scenario == Shutdown::KdeNoPeer;
    let backend = if kde { "kde" } else { "gnome" };
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let state = home.join("state");
    let ipc = state.join("s.sock");
    let wal = state.join("recovery.json");
    let before = seed_journal(&wal);
    let mut child = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", &state)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", address)
        .args((scenario == Shutdown::ReadOnly).then_some("--read-only"))
        .args(["--backend", backend, "--socket"])
        .arg(&ipc)
        .arg("--wal-path")
        .arg(&wal)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let socket = if kde {
        ipc.clone()
    } else {
        state.join("aerogrid-gnome.sock")
    };
    // Wait for the daemon's SIGTERM handler before requesting graceful exit.
    loop {
        assert!(child.try_wait().unwrap().is_none());
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        if socket.exists()
            && status.lines().any(|line| {
                line.strip_prefix("SigCgt:").is_some_and(|mask| {
                    u64::from_str_radix(mask.trim(), 16).unwrap() & (1 << 14) != 0
                })
            })
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if kde {
        // No KWin bridge has connected. The empty live snapshot cannot
        // authorize deleting the previous process's journal (#163).
        request_shutdown(pid);
        assert!(child.wait().await.unwrap().success());
        assert_eq!(std::fs::read(&wal).unwrap(), before);
        return;
    }
    let mut peer = BufReader::new(UnixStream::connect(socket).await.unwrap());
    // No live windows: the new coordinator has no entries, independently
    // of the previous process's on-disk recovery responsibilities.
    peer.write_all(b"{\"type\":\"Hello\",\"protocol_version\":1,\"windows\":[]}\n")
        .await
        .unwrap();
    let mut line = String::new();
    assert!(peer.read_line(&mut line).await.unwrap() > 0);
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    request_shutdown(pid);
    let token = loop {
        line.clear();
        if peer.read_line(&mut line).await.unwrap() == 0 {
            assert!(scenario == Shutdown::ReadOnly);
            assert!(child.wait().await.unwrap().success());
            assert_eq!(std::fs::read(&wal).unwrap(), before);
            return;
        }
        if let DaemonToGnomeBridge::RestoreAll { token } = serde_json::from_str(&line).unwrap() {
            assert!(scenario != Shutdown::ReadOnly, "read-only sent RestoreAll");
            break token;
        }
    };
    assert!(matches!(
        try_acquire_socket_lock(&ipc).unwrap(),
        SocketLockAttempt::HeldByAnotherProcess
    ));
    let reply = serde_json::json!({
        "type": "RestoreSummary", "token": if scenario == Shutdown::Stale { token - 1 } else { token },
        "restored": 0, "failed": usize::from(scenario == Shutdown::Partial)
    });
    peer.write_all(format!("{reply}\n").as_bytes())
        .await
        .unwrap();
    assert!(child.wait().await.unwrap().success());
    assert!(matches!(
        try_acquire_socket_lock(&ipc).unwrap(),
        SocketLockAttempt::Acquired(_)
    ));
    if scenario == Shutdown::Confirmed {
        assert!(!wal.try_exists().unwrap());
    } else {
        let after = std::fs::read(&wal).unwrap_or_else(|e| panic!("lost journal: {e}"));
        assert_eq!(after, before);
    }
}

#[tokio::test]
async fn gnome_restore_shutdown_requires_confirmation_to_clear_journal() {
    tokio::time::timeout(Duration::from_secs(12), async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("session-bus.sock");
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .arg(format!("--address=unix:path={}", socket.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut address = String::new();
        let bytes = BufReader::new(bus.stdout.take().unwrap())
            .read_line(&mut address)
            .await
            .unwrap();
        assert!(bytes > 0, "private dbus-daemon exited before startup");
        let address = address.trim();
        let shell = zbus::connection::Builder::address(address)
            .unwrap()
            .build()
            .await
            .unwrap();
        shell.request_name("org.gnome.Shell").await.unwrap();
        for scenario in [
            Shutdown::Confirmed,
            Shutdown::Partial,
            Shutdown::Stale,
            Shutdown::ReadOnly,
            Shutdown::KdeNoPeer,
        ] {
            shutdown_on_private_bus(address, scenario).await;
        }
        bus.kill().await.unwrap();
    })
    .await
    .unwrap();
}
