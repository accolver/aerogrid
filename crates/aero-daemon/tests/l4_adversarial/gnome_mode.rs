use super::{
    Arc, BrainConfig, ClientRequest, Clock, DaemonBrain, Duration, FaultWalWriter, ParseOptions,
    PlanCoordinator, PlanCoordinatorConfig, PlatformEvent, PrivateGnome, SimClock, SubscriberHub,
    TargetProfile, connected_gnome, parse_config_str, test_monitor,
};
use aero_backend_linux_wayland::protocol::{DaemonToGnomeBridge as Command, GnomeBridgeToDaemon};
use tokio::io::AsyncWriteExt;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Session {
    peer: PrivateGnome,
    clock: SimClock,
    brain: DaemonBrain,
}

impl Session {
    async fn new() -> Result<Self> {
        let peer = connected_gnome().await?;
        let clock = SimClock::new(10_000);
        let profile = TargetProfile::LinuxGnome;
        let parsed = parse_config_str(
            "config-version = 2\n[mode.main.binding]\nalt-s = 'mode first'\n[mode.first.binding]\nh = 'mode second'\n[mode.second.binding]\nh = 'mode main'",
            &ParseOptions {
                active_profile: profile,
                ..ParseOptions::default()
            },
        );
        assert_eq!(parsed.errors, []);
        let brain = DaemonBrain::new(
            BrainConfig {
                profile,
                config: parsed.active_config().clone(),
                explicit_config_path: None,
                config_path: None,
                initial_config_hash: None,
                monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
                read_only: false,
                server_version_and_hash: "l4".into(),
                sync_plan_execution: false,
            },
            peer.backend.clone(),
            Arc::new(PlanCoordinator::new(
                peer.backend.clone(),
                Arc::new(FaultWalWriter::new()),
                PlanCoordinatorConfig::default(),
            )),
            SubscriberHub::new(),
            clock.now(),
        );
        Ok(Self { peer, clock, brain })
    }

    fn reduce(&mut self, event: PlatformEvent) {
        self.brain.push_platform_event(event);
        self.brain.drain_all(self.clock.advance_ms(1));
    }

    async fn event(&mut self) -> Result<PlatformEvent> {
        self.peer
            .events
            .recv()
            .await
            .ok_or_else(|| "missing event".into())
    }

    async fn bindings(&mut self, expected: &str, ok: bool) -> Result<PlatformEvent> {
        loop {
            let line = self.peer.lines.next_line().await?.ok_or("EOF")?;
            match serde_json::from_str(&line)? {
                Command::UpdateRuntimeConfig { .. } | Command::UpdateTrayState { .. } => {}
                Command::SetBindings {
                    token,
                    mode,
                    use_modal_grab,
                    ..
                } => {
                    assert_eq!(mode, expected);
                    assert_eq!(use_modal_grab, mode != "main");
                    let reply = GnomeBridgeToDaemon::BindingsResult {
                        token,
                        mode,
                        ok,
                        warnings: vec![],
                    };
                    self.peer
                        .write
                        .write_all(format!("{}\n", serde_json::to_string(&reply)?).as_bytes())
                        .await?;
                    return self.event().await;
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    fn submit(&mut self, mode: &str) {
        let at = self.clock.advance_ms(1);
        self.brain.submit_ipc_request(
            at.0,
            ClientRequest::new(vec!["mode".into(), mode.into()], String::new(), None, None),
            false,
            at,
        );
        self.brain.drain_all(at);
    }

    async fn enter(&mut self, mode: &str) -> Result<()> {
        self.submit(mode);
        let reply = self.bindings(mode, true).await?;
        self.reduce(reply);
        assert_eq!(self.brain.take_completed_ipc()[0].answer.exit_code, 0);
        assert_eq!(self.brain.active_mode(), Some(mode));
        Ok(())
    }

    async fn failed_replay(&mut self, mode: &str) -> Result<PlatformEvent> {
        self.peer
            .write
            .write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
            .await?;
        assert!(matches!(
            self.event().await?,
            PlatformEvent::BridgeReconnected { .. }
        ));
        self.bindings(mode, false).await
    }

    async fn expect_main(&mut self) -> Result<()> {
        assert_eq!(self.brain.active_mode(), Some("main"));
        let ack = self.bindings("main", true).await?;
        self.reduce(ack);
        Ok(())
    }
}

#[tokio::test]
async fn queued_replay_failure_cannot_exit_a_new_mode() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut s = Session::new().await?;
        s.enter("first").await?;
        let stale = s.failed_replay("first").await?;
        s.enter("second").await?;
        s.reduce(stale);
        assert_eq!(s.brain.active_mode(), Some("second"));

        let current = s.failed_replay("second").await?;
        s.reduce(current.clone());
        s.expect_main().await?;
        s.enter("first").await?;
        s.reduce(current);
        assert_eq!(s.brain.active_mode(), Some("first"));
        s.peer
            .write
            .write_all(b"{\"type\":\"TrayAction\",\"action\":\"ExitModeToMain\"}\n")
            .await?;
        let explicit = s.event().await?;
        s.reduce(explicit);
        s.expect_main().await
    })
    .await?
}
