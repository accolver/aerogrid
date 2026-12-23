use super::{
    Arc, BrainConfig, ClientRequest, Clock, DaemonBrain, Duration, FaultWalWriter, ParseOptions,
    PlanCoordinator, PlanCoordinatorConfig, PlatformEvent, PrivateGnome, SimClock, SubscriberHub,
    TargetProfile, connected_gnome, parse_config_str, test_monitor,
};
use aero_backend_linux_wayland::protocol::{DaemonToGnomeBridge as Command, GnomeBridgeToDaemon};
use aero_platform::PlatformBackend;
use tokio::io::AsyncWriteExt;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Session {
    peer: PrivateGnome,
    clock: SimClock,
    brain: DaemonBrain,
    hub: Arc<SubscriberHub>,
}

impl Session {
    async fn new() -> Result<Self> {
        let peer = connected_gnome().await?;
        let clock = SimClock::new(10_000);
        let profile = TargetProfile::LinuxGnome;
        let parsed = parse_config_str(
            "config-version = 2\n[mode.main.binding]\nalt-s = 'mode first'\n[mode.first.binding]\nh = 'mode second'\n[mode.second.binding]\nj = 'mode main'",
            &ParseOptions {
                active_profile: profile,
                ..ParseOptions::default()
            },
        );
        assert_eq!(parsed.errors, []);
        let hub = SubscriberHub::new();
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
            Arc::clone(&hub),
            clock.now(),
        );
        Ok(Self {
            peer,
            clock,
            brain,
            hub,
        })
    }

    fn reduce(&mut self, event: PlatformEvent) {
        // The real bridge timestamps replies from its own monotonic origin.
        // Brain advances to that timestamp, so start the next simulated
        // timeout from at least the same point, even after a slow handshake.
        if let PlatformEvent::RpcResult { at, .. } = &event {
            self.clock
                .advance_us(at.0.saturating_sub(self.clock.now().0));
        }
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
                    bindings,
                } => {
                    assert_eq!(mode, expected);
                    assert_eq!(use_modal_grab, !mode.is_empty() && mode != "main");
                    let expected_key = match expected {
                        "first" => "h",
                        "second" => "j",
                        _ => "alt-s",
                    };
                    if mode.is_empty() {
                        assert_eq!(bindings.len(), 0);
                    } else {
                        assert_eq!(bindings.len(), 1);
                        assert_eq!(bindings[0].raw_notation, expected_key);
                    }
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
                    if ok && (token == 0 || token >= 1 << 52) {
                        // Successful replay emits no RPC. Fence it with the next wire event.
                        self.peer.write.write_all(
                            b"{\"type\":\"WindowTitleChanged\",\"window_id\":7,\"title\":\"ready\"}\n",
                        ).await?;
                    }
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

    async fn connect(&mut self) -> Result<()> {
        let stream = tokio::net::UnixStream::connect(self.peer.backend.socket_path()).await?;
        let (read, write) = stream.into_split();
        self.peer.write = write;
        self.peer.lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(read));
        Ok(())
    }

    async fn hello(&mut self, replace: bool) -> Result<()> {
        if replace {
            self.connect().await?;
            assert!(matches!(
                self.event().await?,
                PlatformEvent::BridgeDragCancelled { .. }
            ));
        }
        self.peer
            .write
            .write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
            .await?;
        assert!(matches!(
            self.event().await?,
            PlatformEvent::BridgeReconnected { .. }
        ));
        Ok(())
    }

    async fn failed_replay(&mut self, mode: &str) -> Result<PlatformEvent> {
        self.hello(false).await?;
        self.bindings(mode, false).await
    }

    async fn expect_main(&mut self) -> Result<()> {
        assert_eq!(self.brain.active_mode(), Some("main"));
        let ack = self.bindings("main", true).await?;
        self.reduce(ack);
        Ok(())
    }

    async fn user_exit(&mut self) -> Result<()> {
        self.peer
            .write
            .write_all(b"{\"type\":\"TrayAction\",\"action\":\"ExitModeToMain\"}\n")
            .await?;
        let explicit = self.event().await?;
        self.reduce(explicit);
        Ok(())
    }

    async fn saturate(&mut self) -> Result<()> {
        self.fill(256).await
    }

    async fn fill(&mut self, slots: u64) -> Result<()> {
        // Drain prior tray/config work to a wire barrier before filling every
        // slot without yielding on this single-thread runtime.
        self.peer.backend.request_full_refresh(0);
        loop {
            let line = self.peer.lines.next_line().await?.ok_or("EOF")?;
            match serde_json::from_str(&line)? {
                Command::UpdateRuntimeConfig { .. } | Command::UpdateTrayState { .. } => {}
                Command::RequestFullRefresh { epoch: 0 } => break,
                other => panic!("unexpected command: {other:?}"),
            }
        }
        for epoch in 1..=slots {
            self.peer.backend.request_full_refresh(epoch);
        }
        Ok(())
    }

    async fn drain_pressure(&mut self) -> Result<()> {
        for i in 1..=256 {
            let line = self.peer.lines.next_line().await?.ok_or("EOF")?;
            assert!(
                matches!(serde_json::from_str(&line)?, Command::RequestFullRefresh { epoch } if epoch == i)
            );
        }
        Ok(())
    }
}

#[tokio::test]
async fn pressure_correction_reaches_shell_without_a_command_or_reconnect() -> Result<()> {
    for disable in [false, true] {
        let action = if disable {
            "ToggleEnable"
        } else {
            "ExitModeToMain"
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            let mut s = Session::new().await?;
            let events =
                s.hub
                    .register(&[aero_cli_args::ServerEventType::ModeChanged], 2, vec![])?;
            s.submit("second");
            let held = s.bindings("second", true).await?;
            s.peer
                .write
                .write_all(
                    format!("{{\"type\":\"TrayAction\",\"action\":\"{action}\"}}\n").as_bytes(),
                )
                .await?;
            let urgent = s.event().await?;
            s.saturate().await?;
            s.reduce(urgent);
            let rejected = s.event().await?;
            assert!(matches!(
                rejected,
                PlatformEvent::RpcResult { result: Err(_), .. }
            ));
            s.reduce(rejected);
            s.reduce(held);
            assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
            assert_eq!(s.brain.active_mode(), (!disable).then_some("main"));
            s.drain_pressure().await?;
            // No marker, refresh, reconnect or additional Brain command. The
            // peer must receive the registration before it sends any reply.
            let desired = if disable { "" } else { "main" };
            assert!(matches!(
                s.bindings(desired, true).await?,
                PlatformEvent::WindowTitleChanged { .. }
            ));
            events.queue().close();
            let expected = if disable {
                vec![aero_ipc::ServerEvent::ModeChanged { mode: None }]
            } else {
                vec![]
            };
            assert_eq!(events.queue().next_batch().await, expected);
            if !disable {
                s.enter("first").await?;
                s.hello(true).await?;
                assert!(matches!(
                    s.bindings("first", true).await?,
                    PlatformEvent::WindowTitleChanged { .. }
                ));
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .await
        .map_err(|_| format!("missing corrective registration after {action}"))??;
    }
    Ok(())
}

#[tokio::test]
async fn disable_supersedes_deferred_main_before_writer_resumes() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), async {
        let mut s = Session::new().await?;
        s.submit("second");
        let held = s.bindings("second", true).await?;
        s.peer.write.write_all(
            b"{\"type\":\"TrayAction\",\"action\":\"ExitModeToMain\"}\n{\"type\":\"TrayAction\",\"action\":\"ToggleEnable\"}\n",
        ).await?;
        let exit = s.event().await?;
        let disable = s.event().await?;
        s.saturate().await?;
        // Both decisions happen in one turn before any queue capacity returns.
        s.reduce(exit);
        assert_eq!(s.brain.active_mode(), Some("main"));
        s.reduce(disable);
        s.reduce(held);
        assert_eq!(s.brain.active_mode(), None);
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
        for _ in 0..2 {
            let rejected = s.event().await?;
            assert!(matches!(rejected, PlatformEvent::RpcResult { result: Err(_), .. }));
            s.reduce(rejected);
        }
        s.drain_pressure().await?;
        assert!(matches!(
            s.bindings("", true).await?,
            PlatformEvent::WindowTitleChanged { .. }
        ));
        // A wire barrier rejects any extra stale registration after ungrab.
        s.fill(0).await?;
        assert_eq!(s.brain.active_mode(), None);
        Ok(())
    }).await?
}

#[tokio::test]
async fn pressure_correction_survives_late_success_after_timeout() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), async {
        let mut s = Session::new().await?;
        s.enter("first").await?;
        s.user_exit().await?;
        s.expect_main().await?;
        s.submit("second");
        let late = s.bindings("second", true).await?;
        s.saturate().await?;
        s.brain.expire_deadlines(s.clock.advance_ms(1600));
        s.reduce(late);
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
        s.drain_pressure().await?;
        assert!(matches!(
            s.bindings("main", true).await?,
            PlatformEvent::WindowTitleChanged { .. }
        ));
        assert_eq!(s.brain.active_mode(), Some("main"));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn disconnected_foreground_success_must_precede_first_hello() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        for commit in [true, false] {
            let mut s = Session::new().await?;
            s.enter("first").await?;
            s.peer.write.shutdown().await?;
            assert!(matches!(
                s.event().await?,
                PlatformEvent::BridgeDragCancelled { .. }
            ));
            s.submit("second");
            let held = s.event().await?;
            let expected = if commit { "second" } else { "first" };
            if commit {
                s.reduce(held.clone());
            }
            s.connect().await?;
            s.hello(false).await?;
            if !commit {
                s.reduce(held);
            }
            assert_eq!(s.brain.active_mode(), Some(expected));
            assert_eq!(
                s.brain.take_completed_ipc()[0].answer.exit_code,
                if commit { 0 } else { 2 }
            );
            assert!(matches!(
                s.bindings(expected, true).await?,
                PlatformEvent::WindowTitleChanged { .. }
            ));
        }
        Ok(())
    })
    .await?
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
        s.user_exit().await?;
        s.expect_main().await
    })
    .await?
}

#[tokio::test]
async fn urgent_exit_fences_suspended_foreground_success() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        for from_main in [false, true] {
            let mut s = Session::new().await?;
            if !from_main {
                s.enter("first").await?;
            }
            let events =
                s.hub
                    .register(&[aero_cli_args::ServerEventType::ModeChanged], 2, vec![])?;
            s.submit("second");
            let held = s.bindings("second", true).await?;
            s.user_exit().await?;
            assert_eq!(s.brain.active_mode(), Some("main"));
            s.reduce(held);
            assert_eq!(s.brain.active_mode(), Some("main"), "from_main={from_main}");
            assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
            s.expect_main().await?;
            events.queue().close();
            let expected = if from_main {
                vec![]
            } else {
                vec![aero_ipc::ServerEvent::ModeChanged {
                    mode: Some("main".into()),
                }]
            };
            assert_eq!(events.queue().next_batch().await, expected);
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn rejected_foreground_preserves_committed_map_but_background_exit_is_desired() -> Result<()>
{
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut s = Session::new().await?;
        s.enter("first").await?;
        s.saturate().await?;
        s.submit("second");
        let rejection = s.event().await?;
        s.reduce(rejection);
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
        assert_eq!(s.brain.active_mode(), Some("first"));
        s.drain_pressure().await?;
        let rollback = s.failed_replay("first").await?;

        // Another rejected foreground command cannot revoke that rollback.
        s.saturate().await?;
        s.submit("second");
        let rejection = s.event().await?;
        s.reduce(rejection);
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
        s.drain_pressure().await?;
        s.saturate().await?;
        s.reduce(rollback);
        assert_eq!(s.brain.active_mode(), Some("main"));
        let rejected_background = s.event().await?;
        assert!(matches!(
            rejected_background,
            PlatformEvent::RpcResult { result: Err(_), .. }
        ));
        s.reduce(rejected_background);
        s.drain_pressure().await?;

        // Replace the stream and inspect the actual desired background map.
        s.hello(true).await?;
        assert!(matches!(
            s.bindings("main", true).await?,
            PlatformEvent::WindowTitleChanged { .. }
        ));
        assert_eq!(s.brain.active_mode(), Some("main"));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn admitted_mode_error_or_expiry_restores_committed_bindings() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        for (ack, sweep_first) in [(false, false), (true, true), (true, false)] {
            let mut s = Session::new().await?;
            s.enter("first").await?;
            let events =
                s.hub
                    .register(&[aero_cli_args::ServerEventType::ModeChanged], 2, vec![])?;
            s.submit("second");
            let reply = s.bindings("second", ack).await?;
            if ack {
                // The ACK can run on either side of the ordinary deadline sweep.
                let now = s.clock.advance_ms(1600);
                if sweep_first {
                    s.brain.expire_deadlines(now);
                }
            }
            s.reduce(reply);
            assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
            assert_eq!(s.brain.active_mode(), Some("first"));
            // A marker behind the corrective command catches a missing restore without waiting.
            s.peer.backend.request_full_refresh(153);
            assert!(matches!(
                s.bindings("first", true).await?,
                PlatformEvent::WindowTitleChanged { .. }
            ));
            let marker = s.peer.lines.next_line().await?.ok_or("EOF")?;
            assert!(matches!(
                serde_json::from_str(&marker)?,
                Command::RequestFullRefresh { epoch: 153 }
            ));
            s.hello(true).await?;
            assert!(matches!(
                s.bindings("first", true).await?,
                PlatformEvent::WindowTitleChanged { .. }
            ));
            events.queue().close();
            assert_eq!(events.queue().next_batch().await, []);
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn admitted_mode_cannot_commit_across_replay_or_replacement() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        for replace in [false, true] {
            let mut s = Session::new().await?;
            s.enter("first").await?;
            s.submit("second");
            let held = s.bindings("second", true).await?;
            s.hello(replace).await?;
            assert!(matches!(
                s.bindings("first", true).await?,
                PlatformEvent::WindowTitleChanged { .. }
            ));
            s.reduce(held);
            assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
            assert_eq!(s.brain.active_mode(), Some("first"));
            s.enter("second").await?;
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn late_wire_ack_after_timeout_cannot_replace_recovery() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut s = Session::new().await?;
        s.enter("first").await?;
        s.fill(0).await?;
        s.submit("second");
        let line = s.peer.lines.next_line().await?.ok_or("EOF")?;
        let Command::SetBindings { token, mode, .. } = serde_json::from_str(&line)? else {
            panic!("expected foreground command");
        };
        assert_eq!(mode, "second");
        s.brain.expire_deadlines(s.clock.advance_ms(1600));
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
        let late = GnomeBridgeToDaemon::BindingsResult {
            token,
            mode,
            ok: true,
            warnings: vec![],
        };
        s.peer
            .write
            .write_all(format!("{}\n", serde_json::to_string(&late)?).as_bytes())
            .await?;
        assert!(matches!(
            s.bindings("first", true).await?,
            PlatformEvent::WindowTitleChanged { .. }
        ));
        assert_eq!(s.brain.active_mode(), Some("first"));
        s.submit("second");
        let held = s.bindings("second", true).await?;
        s.peer
            .write
            .write_all(b"{\"type\":\"Hello\",\"protocol_version\":1,\"is_reconnect\":false}\n")
            .await?;
        assert!(matches!(
            s.event().await?,
            PlatformEvent::BridgeReconnected { .. }
        ));
        s.reduce(held);
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 0);
        assert_eq!(s.brain.active_mode(), Some("second"));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn tray_disable_gets_last_slot_before_foreground_cancellation() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut s = Session::new().await?;
        s.enter("first").await?;
        s.submit("second");
        let held = s.bindings("second", true).await?;
        s.peer.write.write_all(b"{\"type\":\"TrayAction\",\"action\":\"ToggleEnable\"}\n").await?;
        let disable = s.event().await?;
        s.fill(255).await?;
        s.reduce(disable);
        s.reduce(held);
        assert_eq!(s.brain.active_mode(), None);
        assert_eq!(s.brain.take_completed_ipc()[0].answer.exit_code, 2);
        for i in 1..=255 {
            let line = s.peer.lines.next_line().await?.ok_or("EOF")?;
            assert!(matches!(serde_json::from_str(&line)?, Command::RequestFullRefresh { epoch } if epoch == i));
        }
        let line = s.peer.lines.next_line().await?.ok_or("EOF")?;
        let Command::SetBindings { token, mode, bindings, .. } = serde_json::from_str(&line)? else {
            panic!("expected ungrab");
        };
        assert_eq!(mode, "");
        assert_eq!(bindings.len(), 0);
        let reply = GnomeBridgeToDaemon::BindingsResult { token, mode, ok: true, warnings: vec![] };
        s.peer.write.write_all(format!("{}\n", serde_json::to_string(&reply)?).as_bytes()).await?;
        let ack = s.event().await?;
        s.reduce(ack);
        assert_eq!(s.brain.active_mode(), None);
        Ok(())
    }).await?
}
