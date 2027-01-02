#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use aero_backend_linux_wayland::kde::{KWIN_BRIDGE_BUS_NAME, KWIN_BRIDGE_OBJECT_PATH};
use aero_backend_linux_wayland::protocol::{KWinCommand, KWinPollResponse};
use aero_backend_linux_wayland::sni_tray::{DBUSMENU_OBJECT_PATH, SNI_OBJECT_PATH};
use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};
use serde_json::json;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;
use zbus::{Proxy, Variant as Value};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn private_bus() -> Result<(tokio::process::Child, String)> {
    let mut bus = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut address = String::new();
    BufReader::new(bus.stdout.take().ok_or("no bus stdout")?)
        .read_line(&mut address)
        .await?;
    Ok((bus, address.trim().into()))
}

async fn poll(bridge: &Proxy<'_>, request: serde_json::Value) -> Result<KWinPollResponse> {
    let response: String = bridge.call("PollCommands", &(request.to_string(),)).await?;
    Ok(serde_json::from_str(&response)?)
}

async fn restore_token(bridge: &Proxy<'_>, mut reply: KWinPollResponse) -> Result<u64> {
    loop {
        let request = json!({"bridge_id":"fixture", "daemon_epoch":reply.daemon_epoch,
            "last_ack_seq":reply.seq});
        reply = poll(bridge, request).await?;
        for cmd in reply.commands {
            if let KWinCommand::RestoreAll { token } = cmd {
                return Ok(token);
            }
        }
    }
}

async fn wait_for_menu(menu: &Proxy<'_>, daemon: &mut tokio::process::Child) -> Result<()> {
    while menu
        .call::<_, _, bool>("AboutToShow", &(0i32,))
        .await
        .is_err()
    {
        assert!(daemon.try_wait()?.is_none());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn check_read_only(panel: &zbus::Connection, menu: &Proxy<'_>) -> Result<()> {
    let item = Proxy::new(
        panel,
        KWIN_BRIDGE_BUS_NAME,
        SNI_OBJECT_PATH,
        "org.kde.StatusNotifierItem",
    )
    .await?;
    for result in [
        item.call::<_, _, ()>("Activate", &(0i32, 0i32)).await,
        menu.call::<_, _, ()>("Event", &(14i32, "clicked", Value::from(""), 0u32))
            .await,
        menu.call::<_, _, ()>("Event", &(15i32, "clicked", Value::from(""), 0u32))
            .await,
        menu.call::<_, _, ()>("Event", &(4i32, "clicked", Value::from(""), 0u32))
            .await,
    ] {
        assert!(matches!(
            result,
            Err(zbus::Error::FDO(err))
                if matches!(err.as_ref(), zbus::fdo::Error::AccessDenied(..))
        ));
    }
    let props: Vec<(i32, std::collections::HashMap<String, zbus::OwnedVariant>)> = menu
        .call(
            "GetGroupProperties",
            &(vec![2i32, 3, 4, 5, 14, 15], vec!["enabled"]),
        )
        .await?;
    // Settings and App Rules are omitted in read-only mode, not merely disabled.
    let mut ids: Vec<_> = props.iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    assert_eq!(ids, [2, 4, 5]);
    for (id, prop) in props {
        assert_eq!(bool::try_from(&prop["enabled"])?, id == 5);
    }
    Ok(())
}

async fn quit(read_only: bool, failed: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let socket = home.join("state/s.sock");
    let wal = home.join("recovery.json");
    let config = home.join("config.toml");
    std::fs::write(&config, "config-version = 2\n")?;
    let (mut bus, address) = private_bus().await?;
    let address = address.as_str();
    let panel = zbus::connection::Builder::address(address).build().await?;
    panel.request_name("org.kde.plasmashell").await?;
    let kwin = zbus::connection::Builder::address(address).build().await?;
    kwin.request_name("org.kde.KWin").await?;
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", address)
        .args(["--backend", "kde", "--config-path"])
        .arg(config)
        .args(read_only.then_some("--read-only"))
        .arg("--socket")
        .arg(&socket)
        .arg("--wal-path")
        .arg(&wal)
        .kill_on_drop(true)
        .spawn()?;
    let menu = Proxy::new(
        &panel,
        KWIN_BRIDGE_BUS_NAME,
        DBUSMENU_OBJECT_PATH,
        "com.canonical.dbusmenu",
    )
    .await?;
    let bridge = Proxy::new(
        &kwin,
        KWIN_BRIDGE_BUS_NAME,
        KWIN_BRIDGE_OBJECT_PATH,
        KWIN_BRIDGE_BUS_NAME,
    )
    .await?;
    wait_for_menu(&menu, &mut daemon).await?;
    let reply = poll(
        &bridge,
        json!({"bridge_id":"fixture","monitors":[],"windows":[]}),
    )
    .await?;
    let click = async |id: i32| {
        menu.call::<_, _, ()>("Event", &(id, "clicked", Value::from(""), 0u32))
            .await
    };
    if read_only {
        check_read_only(&panel, &menu).await?;
    }
    std::fs::write(&wal, b"prior journal")?;
    click(5).await?;
    if read_only {
        // Keep polling until the exported service disappears. A read-only
        // daemon must not even attempt a restore that later times out.
        assert!(
            timeout(Duration::from_secs(3), restore_token(&bridge, reply))
                .await?
                .is_err()
        );
    } else {
        let epoch = reply.daemon_epoch;
        let token = timeout(Duration::from_secs(3), restore_token(&bridge, reply))
            .await
            .map_err(|_| "no RestoreAll after Plasma Quit")??;
        assert!(matches!(
            try_acquire_socket_lock(&socket)?,
            SocketLockAttempt::HeldByAnotherProcess
        ));
        click(5).await?;
        let batch = json!({"bridge_id":"fixture","daemon_epoch":epoch,
            "events":[{"type":"RestoreSummary","token":token,"restored":usize::from(!failed),"failed":usize::from(failed)}]});
        assert!(
            bridge
                .call::<_, _, bool>("PushEventBatch", &(batch.to_string(),))
                .await?
        );
    }
    assert!(
        timeout(Duration::from_secs(3), daemon.wait())
            .await??
            .success()
    );
    assert!(!socket.exists());
    assert!(matches!(
        try_acquire_socket_lock(&socket)?,
        SocketLockAttempt::Acquired(_)
    ));
    // No hide was published by this daemon. Even a successful reply
    // cannot authorize removal of the previous session's journal.
    assert_eq!(std::fs::read(wal)?, b"prior journal");
    bus.kill().await?;
    Ok(())
}

#[tokio::test]
async fn plasma_quit_restores_and_releases_socket() -> Result<()> {
    timeout(Duration::from_secs(10), quit(false, false)).await?
}
#[tokio::test]
async fn plasma_failed_restore_retains_journal() -> Result<()> {
    timeout(Duration::from_secs(10), quit(false, true)).await?
}
#[tokio::test]
async fn plasma_read_only_quit_preserves_journal() -> Result<()> {
    timeout(Duration::from_secs(10), quit(true, false)).await?
}
