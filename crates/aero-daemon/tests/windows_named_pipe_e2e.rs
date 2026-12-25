#![cfg(windows)]
#![forbid(unsafe_code)]

//! Vertical Windows Named Pipe E2E tests driving real `DaemonBrain` + `PlanCoordinator` +
//! `HeadlessMockBackend` + `DiskWalWriter` behind `aero_ipc::win_server::IpcServer` and
//! synchronous `aero_ipc::client::IpcClient`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aero_config::{ParseOptions, TargetProfile, default_config};
use aero_daemon::echo::{
    APPLY_SETTLE_DEADLINE_US, CROSS_DPI_SETTLE_DEADLINE_US, GeometryEchoFsm, GeometryState,
    SetFrameRequest,
};
use aero_daemon::{
    BrainConfig, DaemonHandle, DiskWalWriter, HeadlessMockBackend, PlanCoordinator,
    PlanCoordinatorConfig,
};
use aero_ipc::ClientRequest;
use aero_ipc::client::{IpcClient, IpcClientConfig};
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::win_server::{IpcServer, IpcServerConfig};
use aero_platform::{
    Clock, CoordSpace, MonitorInfo, PlatformWindowHandle, Rect, SimClock, SimInstant,
};
use tempfile::TempDir;
use tokio::sync::watch;

static PIPE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_pipe_path() -> PathBuf {
    let n = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!(r"\\.\pipe\aerogrid-e2e-{}-{n}", std::process::id()))
}

struct RunningTestDaemon {
    pipe_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    ipc_task: tokio::task::JoinHandle<std::io::Result<()>>,
    _wal_dir: TempDir,
}

impl RunningTestDaemon {
    fn start(read_only: bool) -> Result<Self, Box<dyn std::error::Error>> {
        let wal_dir = TempDir::new()?;
        let wal_path = wal_dir.path().join("recovery.json");
        let pipe_path = unique_pipe_path();

        let opts = ParseOptions {
            active_profile: TargetProfile::Windows,
            inherited_env: std::collections::BTreeMap::new(),
            running_experimental_native_tabs: None,
        };
        let synthesized = default_config(&opts).active_config().clone();

        let hub = SubscriberHub::new();
        let mut ipc_cfg = IpcServerConfig::new(pipe_path.clone(), "0.6.0-e2e");
        ipc_cfg.read_only = read_only;
        let server = IpcServer::bind(ipc_cfg, Arc::clone(&hub))?;

        let backend = Arc::new(HeadlessMockBackend::new(
            TargetProfile::Windows.default_capabilities(),
        ));
        let wal = Arc::new(DiskWalWriter::new(wal_path));
        let coordinator = Arc::new(PlanCoordinator::new(
            backend.clone(),
            wal,
            PlanCoordinatorConfig::default(),
        ));

        let brain_cfg = BrainConfig {
            profile: TargetProfile::Windows,
            config: synthesized,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![MonitorInfo {
                id: "win-mock-1".to_owned(),
                name: "Primary Windows Mock".to_owned(),
                is_primary: true,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 0, 1920, 1040),
                coord_space: CoordSpace::Physical,
                scale_factor: 1.5,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            }],
            read_only,
            server_version_and_hash: "0.6.0-e2e".to_owned(),
            sync_plan_execution: false,
        };

        let handle = DaemonHandle::spawn(brain_cfg, backend.clone(), coordinator, hub);
        backend.attach_handle(handle.clone());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ipc_task =
            tokio::spawn(async move { server.serve(Arc::new(handle), shutdown_rx).await });

        Ok(Self {
            pipe_path,
            shutdown_tx,
            ipc_task,
            _wal_dir: wal_dir,
        })
    }

    async fn send(
        &self,
        args: &[&str],
    ) -> Result<aero_ipc::ServerAnswer, Box<dyn std::error::Error>> {
        let pipe_path = self.pipe_path.clone();
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let answer = tokio::task::spawn_blocking(move || {
            let client = IpcClient::new(IpcClientConfig::new(pipe_path));
            let req = ClientRequest::new(owned_args, String::new(), None, None);
            client.send_request(&req)
        })
        .await??;
        Ok(answer)
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.ipc_task.await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_named_pipe_list_workspace_switch_and_config_e2e()
-> Result<(), Box<dyn std::error::Error>> {
    let daemon = RunningTestDaemon::start(false)?;

    // 1. `list-workspaces` and `list-monitors` over real Windows Named Pipe.
    let ws = daemon.send(&["list-workspaces", "--all"]).await?;
    assert_eq!(ws.exit_code, 0, "stderr: {}", ws.stderr);
    assert!(
        ws.stdout.lines().any(|line| line.trim() == "1"),
        "expected workspace 1 in stdout: {:?}",
        ws.stdout
    );

    let monitors = daemon.send(&["list-monitors"]).await?;
    assert_eq!(monitors.exit_code, 0, "stderr: {}", monitors.stderr);
    assert!(
        monitors.stdout.contains("Primary Windows Mock"),
        "expected monitor name in stdout: {:?}",
        monitors.stdout
    );

    // 2. `workspace 2` then `list-workspaces --focused` -> `"2"`.
    let sw = daemon.send(&["workspace", "2"]).await?;
    assert_eq!(sw.exit_code, 0, "stderr: {}", sw.stderr);

    let focused = daemon.send(&["list-workspaces", "--focused"]).await?;
    assert_eq!(focused.exit_code, 0, "stderr: {}", focused.stderr);
    assert_eq!(focused.stdout.trim(), "2");

    // 3. `config --major-keys` succeeds with expected output.
    let cfg = daemon.send(&["config", "--major-keys"]).await?;
    assert_eq!(cfg.exit_code, 0, "stderr: {}", cfg.stderr);
    assert!(
        cfg.stdout.contains("mode"),
        "expected `mode` in config --major-keys stdout: {:?}",
        cfg.stdout
    );

    daemon.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_named_pipe_read_only_rejects_mutations_and_allows_queries()
-> Result<(), Box<dyn std::error::Error>> {
    let daemon = RunningTestDaemon::start(true)?;

    // Queries remain allowed under `--read-only`.
    let ws = daemon.send(&["list-workspaces", "--all"]).await?;
    assert_eq!(ws.exit_code, 0, "stderr: {}", ws.stderr);

    // `trigger-binding` and `list-exec-env-vars` are rejected under `--read-only`.
    let trigger = daemon
        .send(&["trigger-binding", "--mode", "main", "alt-1"])
        .await?;
    assert_ne!(
        trigger.exit_code, 0,
        "expected read-only daemon to reject trigger-binding"
    );

    let env_vars = daemon.send(&["list-exec-env-vars"]).await?;
    assert_ne!(
        env_vars.exit_code, 0,
        "expected read-only daemon to reject list-exec-env-vars"
    );

    daemon.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_named_pipe_subscribe_receives_live_workspace_change_jsonl()
-> Result<(), Box<dyn std::error::Error>> {
    let daemon = RunningTestDaemon::start(false)?;

    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<String>(8);
    let sub_pipe = daemon.pipe_path.clone();
    let sub_task = tokio::task::spawn_blocking(move || {
        let client = IpcClient::new(IpcClientConfig::new(sub_pipe));
        let req = ClientRequest::new(
            vec![
                "subscribe".to_owned(),
                "focused-workspace-changed".to_owned(),
            ],
            String::new(),
            None,
            None,
        );
        let mut seen = 0usize;
        let _ = client.subscribe(&req, |line| {
            let _ = line_tx.blocking_send(line.to_owned());
            seen += 1;
            if seen >= 2 {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "received initial and live events",
                ))
            } else {
                Ok(())
            }
        });
    });

    // Wait deterministically for the initial snapshot event proving subscription registration
    // (zero blind sleeps, per AGENTS.md §2.4).
    let initial = tokio::time::timeout(Duration::from_secs(5), line_rx.recv())
        .await?
        .ok_or("subscriber channel closed before initial event")?;
    let initial_parsed: serde_json::Value = serde_json::from_str(&initial)?;
    assert_eq!(initial_parsed["event"], "focused-workspace-changed");

    let sw = daemon.send(&["workspace", "3"]).await?;
    assert_eq!(sw.exit_code, 0, "stderr: {}", sw.stderr);

    let received = tokio::time::timeout(Duration::from_secs(5), line_rx.recv())
        .await?
        .ok_or("subscriber channel closed before receiving live event")?;

    let parsed: serde_json::Value = serde_json::from_str(&received)?;
    assert_eq!(parsed["event"], "focused-workspace-changed");
    assert_eq!(parsed["workspace"], "3");

    let _ = sub_task.await;
    daemon.stop().await;
    Ok(())
}

#[test]
fn cross_dpi_settle_deadline_uses_600ms_window_vs_350ms_default() {
    assert_eq!(APPLY_SETTLE_DEADLINE_US, 350_000);
    assert_eq!(CROSS_DPI_SETTLE_DEADLINE_US, 600_000);

    let clock = SimClock::new(1_000_000);
    let mut fsm = GeometryEchoFsm::new();

    let cross_dpi_handle = PlatformWindowHandle(101);
    let same_dpi_handle = PlatformWindowHandle(102);
    let target = Rect::new(0, 0, 960, 1080);

    assert!(fsm.prepare_set_frame(SetFrameRequest {
        handle: cross_dpi_handle,
        tx_gen: 1,
        req_rect: target,
        prev_rect: Some(Rect::new(0, 0, 800, 600)),
        cross_dpi: true,
        async_configure: false,
        tolerance: 3,
        now: clock.now(),
    }));
    assert!(fsm.prepare_set_frame(SetFrameRequest {
        handle: same_dpi_handle,
        tx_gen: 1,
        req_rect: target,
        prev_rect: Some(Rect::new(0, 0, 800, 600)),
        cross_dpi: false,
        async_configure: false,
        tolerance: 3,
        now: clock.now(),
    }));

    // At +350 ms: non-cross-DPI window times out, while cross-DPI window stays `Applying`.
    let t_350 = clock.advance_ms(350);
    let eff_350 = fsm.expire_deadlines(t_350);
    assert!(eff_350.retry_handles.contains(&same_dpi_handle));
    assert!(!eff_350.retry_handles.contains(&cross_dpi_handle));
    assert!(matches!(
        fsm.state(cross_dpi_handle),
        Some(GeometryState::Applying {
            settle_deadline,
            ..
        }) if *settle_deadline == SimInstant(1_000_000 + CROSS_DPI_SETTLE_DEADLINE_US)
    ));

    // At +550 ms: cross-DPI window STILL stays `Applying` (550 ms < 600 ms).
    let t_550 = clock.advance_ms(200);
    let eff_550 = fsm.expire_deadlines(t_550);
    assert!(!eff_550.retry_handles.contains(&cross_dpi_handle));
    assert!(matches!(
        fsm.state(cross_dpi_handle),
        Some(GeometryState::Applying { .. })
    ));

    // At +600 ms: cross-DPI window hits its 600 ms settle deadline and requests retry.
    let t_600 = clock.advance_ms(50);
    let eff_600 = fsm.expire_deadlines(t_600);
    assert!(eff_600.retry_handles.contains(&cross_dpi_handle));
}

#[test]
fn windows_recover_only_replays_wal_writes_status_and_removes_journal()
-> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;

    use aero_daemon::{WAL_SCHEMA_VERSION, WalDocument, WalPayload, WalWriter, current_os_boot_id};
    use aero_ipc::RecoveryStatusReport;
    use aero_platform::{HideMethod, RecoveryEntry};

    let dir = TempDir::new()?;
    let wal_path = dir.path().join("recovery.json");
    let status_path = dir.path().join("recovery-status.json");

    let doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: 0,
        os_boot_id: current_os_boot_id(),
        wal_seq: 1,
        updated_at_ms: 1,
        monitors: Vec::new(),
        entries: vec![RecoveryEntry {
            handle: PlatformWindowHandle(0xDEAD_BEEF),
            pid: 0,
            process_start_time: 0,
            restore_rect: Rect::new(100, 100, 800, 600),
            parked_corner_pos: None,
            hide_method: HideMethod::Win32Cloak,
            taskbar_removed: false,
            parked_size: None,
        }],
    })?;
    DiskWalWriter::new(wal_path.clone()).write_wal(&doc)?;
    assert!(wal_path.exists(), "WAL file must exist before recovery");

    let output = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
        .arg("--recover-only")
        .arg("--force")
        .arg("--wal-path")
        .arg(&wal_path)
        .arg("--status-file")
        .arg(&status_path)
        .output()?;

    assert_eq!(
        output.status.code(),
        Some(0),
        "expected exit code 0, got {:?}; stdout={:?}; stderr={:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let status_bytes = std::fs::read(&status_path)?;
    let report: RecoveryStatusReport = serde_json::from_slice(&status_bytes)?;
    assert!(report.ok, "expected report.ok == true, got {report:?}");
    assert_eq!(
        report.restored, 1,
        "expected report.restored == 1, got {report:?}"
    );
    assert!(
        !wal_path.exists(),
        "expected WAL file to be removed after clean recovery"
    );

    Ok(())
}
