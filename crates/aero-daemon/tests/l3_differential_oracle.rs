#![forbid(unsafe_code)]

//! L3 Upstream Differential Oracle — Rust End-to-End Scenario Runner (`TDD.md §1.3, §12.1 L3`).
//!
//! Runs every scenario in `tests/differential/scenarios.json` through `AeroGrid`'s REAL production
//! pipeline (`parse_config_str` -> `DaemonBrain` -> `aero_cli_args::shell` -> `aero_core` layout
//! solver -> `MockPlatformBackend` with macOS `tiling_height_inset = 1`), asserts `WorldState`
//! invariants (`I1`–`I10`), verifies exact pixel rects, exit codes, stdouts, focus, and allowlist
//! schema integrity.
//!
//! When `AERO_ORACLE_OUT=<path>` is set (invoked by `cargo xtask diff-oracle`), also dumps the
//! normalized JSON output array for bidirectional comparison against upstream `a35cf19`'s Swift 6.2
//! `DifferentialOracle` executable.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_daemon::{
    BrainConfig, DaemonBrain, FaultWalWriter, PlanCoordinator, PlanCoordinatorConfig,
};
use aero_ipc::ClientRequest;
use aero_ipc::subscribe::SubscriberHub;
use aero_platform::mock::{MockDispatch, MockPlatformBackend};
use aero_platform::{
    Clock, CoordSpace, MonitorInfo, PlatformEvent, PlatformWindowHandle, Rect, RpcPayload,
    SimClock, WindowCreationInfo,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
struct ScenarioRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Debug, Deserialize)]
struct ScenarioMonitor {
    id: u32,
    name: String,
    rect: ScenarioRect,
    visible_rect: Option<ScenarioRect>,
    is_primary: bool,
}

#[derive(Debug, Deserialize)]
struct ScenarioWindow {
    id: u64,
    workspace: String,
    title: Option<String>,
    floating: Option<bool>,
    rect: Option<ScenarioRect>,
}

#[derive(Debug, Deserialize)]
struct ExpectedRust {
    config_errors: usize,
    exit_codes: Vec<i32>,
    stdouts: Vec<String>,
    focused_workspace: String,
    focused_window: Option<u64>,
    window_rects: BTreeMap<String, OutputRect>,
}

#[derive(Debug, Deserialize)]
struct OracleScenario {
    id: String,
    toml: Option<String>,
    monitors: Option<Vec<ScenarioMonitor>>,
    windows: Option<Vec<ScenarioWindow>>,
    initial_focus: Option<u64>,
    commands: Vec<String>,
    expected_rust: ExpectedRust,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OutputRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OracleScenarioOutput {
    id: String,
    config_errors: usize,
    config_warnings: usize,
    exit_codes: Vec<i32>,
    stdouts: Vec<String>,
    stderrs: Vec<String>,
    focused_workspace: String,
    focused_window: Option<u64>,
    window_rects: BTreeMap<String, OutputRect>,
}

#[derive(Debug, Deserialize)]
struct AllowlistDoc {
    upstream_commit: String,
    patch_file: String,
    patch_sha256_file: String,
    entries: Vec<AllowlistEntry>,
}

#[derive(Debug, Deserialize)]
struct AllowlistEntry {
    scenario_id: String,
    tdd_ref: String,
    classification: String,
    rationale: String,
    diverging_fields: Vec<String>,
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn to_monitor_info(m: &ScenarioMonitor) -> MonitorInfo {
    let rect = Rect::new(m.rect.x, m.rect.y, m.rect.width, m.rect.height);
    let work_area = m
        .visible_rect
        .as_ref()
        .map_or(rect, |vr| Rect::new(vr.x, vr.y, vr.width, vr.height));
    MonitorInfo {
        id: m.id.to_string(),
        name: m.name.clone(),
        is_primary: m.is_primary,
        rect,
        work_area,
        coord_space: CoordSpace::Logical,
        scale_factor: 1.0,
        // Match macOS upstream `layoutRecursive.swift:12` (`height - 1`).
        appkit_screen_index: None,
        tiling_height_inset: 1,
    }
}

struct SeededScenario {
    titles_by_handle: BTreeMap<PlatformWindowHandle, String>,
    handle_to_scenario_id: BTreeMap<PlatformWindowHandle, u64>,
    core_id_to_scenario_id: BTreeMap<u64, u64>,
    next_req_id: u64,
}

fn seed_scenario_windows(
    scenario: &OracleScenario,
    brain: &mut DaemonBrain,
    clock: &SimClock,
) -> SeededScenario {
    let mut req_id = 1u64;
    let mut titles_by_handle: BTreeMap<PlatformWindowHandle, String> = BTreeMap::new();
    let mut handle_to_scenario_id: BTreeMap<PlatformWindowHandle, u64> = BTreeMap::new();
    let mut scenario_id_to_core_id: BTreeMap<u64, u64> = BTreeMap::new();
    let mut core_id_to_scenario_id: BTreeMap<u64, u64> = BTreeMap::new();

    for w in scenario.windows.as_deref().unwrap_or(&[]) {
        let now = clock.advance_ms(1);
        let ws_req = req_id;
        req_id += 1;
        brain.submit_ipc_request(
            ws_req,
            ClientRequest::new(
                vec!["workspace".to_owned(), w.workspace.clone()],
                String::new(),
                None,
                None,
            ),
            false,
            now,
        );
        brain.drain_all(now);
        let _ = brain.take_completed_ipc();

        let title = w.title.clone().unwrap_or_else(|| format!("W{}", w.id));
        let handle = PlatformWindowHandle(w.id);
        titles_by_handle.insert(handle, title.clone());
        handle_to_scenario_id.insert(handle, w.id);
        let frame = w.rect.as_ref().map_or_else(
            || {
                let ws = brain.world().global_focus().workspace;
                let mon = brain.world().workspaces()[ws].monitor();
                let wa = brain.world().monitors()[mon].info.work_area;
                Rect::new(
                    wa.x,
                    wa.y,
                    800.min(wa.width.max(1)),
                    600.min(wa.height.max(1)),
                )
            },
            |r| Rect::new(r.x, r.y, r.width, r.height),
        );

        let now = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: WindowCreationInfo {
                handle,
                pid: 100,
                process_start_time: 1000,
                app_id: "io.aerogrid.oracle".to_owned(),
                app_name: "OracleApp".to_owned(),
                title,
                frame,
                is_floating_default: w.floating.unwrap_or(false),
                is_native_fullscreen: false,
                is_minimized: false,
                is_app_hidden: false,
                is_xwayland: false,
            },
            at: now,
        });
        brain.drain_all(now);
        if let Some(wk) = brain.world().window_by_handle(handle) {
            let core_id = brain.world().windows()[wk].id.0;
            scenario_id_to_core_id.insert(w.id, core_id);
            core_id_to_scenario_id.insert(core_id, w.id);
        }
    }

    if let Some(focus_id) = scenario.initial_focus.or_else(|| {
        scenario
            .windows
            .as_deref()
            .and_then(|ws| ws.first().map(|w| w.id))
    }) && let Some(&core_wid) = scenario_id_to_core_id.get(&focus_id)
    {
        let now = clock.advance_ms(1);
        let f_req = req_id;
        req_id += 1;
        brain.submit_ipc_request(
            f_req,
            ClientRequest::new(
                vec![
                    "focus".to_owned(),
                    "--window-id".to_owned(),
                    core_wid.to_string(),
                ],
                String::new(),
                None,
                None,
            ),
            false,
            now,
        );
        brain.drain_all(now);
        let _ = brain.take_completed_ipc();
    }

    SeededScenario {
        titles_by_handle,
        handle_to_scenario_id,
        core_id_to_scenario_id,
        next_req_id: req_id,
    }
}

fn settle_pending_rpcs(
    brain: &mut DaemonBrain,
    backend: &MockPlatformBackend,
    clock: &SimClock,
    titles_by_handle: &BTreeMap<PlatformWindowHandle, String>,
    dispatch_cursor: &mut usize,
) {
    for _ in 0..8 {
        let all_dispatches = backend.dispatches();
        if *dispatch_cursor >= all_dispatches.len() {
            break;
        }
        let batch: Vec<MockDispatch> = all_dispatches[*dispatch_cursor..].to_vec();
        *dispatch_cursor = all_dispatches.len();
        let mut progressed = false;
        for dispatch in batch {
            match dispatch {
                MockDispatch::FetchTitles { token, handles } => {
                    let fetched: Vec<(PlatformWindowHandle, Option<String>)> = handles
                        .into_iter()
                        .map(|h| (h, titles_by_handle.get(&h).cloned()))
                        .collect();
                    let at = clock.advance_ms(1);
                    brain.push_platform_event(PlatformEvent::RpcResult {
                        token,
                        result: Ok(RpcPayload::WindowTitles(fetched)),
                        at,
                    });
                    brain.drain_all(at);
                    progressed = true;
                }
                MockDispatch::CloseWindow { token, handle, .. } => {
                    let at = clock.advance_ms(1);
                    brain.push_platform_event(PlatformEvent::WindowDestroyed { handle, at });
                    brain.push_platform_event(PlatformEvent::RpcResult {
                        token,
                        result: Ok(RpcPayload::CloseDispatched { closed: true }),
                        at,
                    });
                    brain.drain_all(at);
                    progressed = true;
                }
                _ => {}
            }
        }
        if !progressed {
            break;
        }
    }
}

fn build_scenario_monitors(scenario: &OracleScenario) -> Vec<MonitorInfo> {
    scenario
        .monitors
        .as_ref()
        .filter(|m| !m.is_empty())
        .map_or_else(
            || {
                vec![MonitorInfo {
                    id: "1".to_owned(),
                    name: "Test Monitor".to_owned(),
                    is_primary: true,
                    rect: Rect::new(0, 0, 1920, 1080),
                    work_area: Rect::new(0, 0, 1920, 1080),
                    coord_space: CoordSpace::Logical,
                    scale_factor: 1.0,
                    appkit_screen_index: None,
                    tiling_height_inset: 1,
                }]
            },
            |ms| ms.iter().map(to_monitor_info).collect(),
        )
}

fn collect_visible_rects(
    backend: &MockPlatformBackend,
    handle_to_scenario_id: &BTreeMap<PlatformWindowHandle, u64>,
) -> BTreeMap<String, OutputRect> {
    let mut window_rects = BTreeMap::new();
    for (&handle, &sid) in handle_to_scenario_id {
        if !backend.is_hidden(handle)
            && let Some(rect) = backend.observed_rect(handle)
        {
            window_rects.insert(
                sid.to_string(),
                OutputRect {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                },
            );
        }
    }
    window_rects
}

fn run_scenario_commands(
    scenario: &OracleScenario,
    brain: &mut DaemonBrain,
    backend: &MockPlatformBackend,
    clock: &SimClock,
    seeded: &SeededScenario,
) -> (Vec<i32>, Vec<String>, Vec<String>) {
    let mut dispatch_cursor = backend.dispatches().len();
    let mut exit_codes = Vec::with_capacity(scenario.commands.len());
    let mut stdouts = Vec::with_capacity(scenario.commands.len());
    let mut stderrs = Vec::with_capacity(scenario.commands.len());

    for (cur_req, raw_cmd) in (seeded.next_req_id..).zip(scenario.commands.iter()) {
        let now = clock.advance_ms(1);
        brain.submit_ipc_request(
            cur_req,
            ClientRequest::new(
                vec!["eval".to_owned(), raw_cmd.clone()],
                String::new(),
                None,
                None,
            ),
            false,
            now,
        );
        brain.drain_all(now);
        settle_pending_rpcs(
            brain,
            backend,
            clock,
            &seeded.titles_by_handle,
            &mut dispatch_cursor,
        );

        let reply = brain
            .take_completed_ipc()
            .into_iter()
            .find(|r| r.request_id == cur_req);
        assert!(
            reply.is_some(),
            "scenario '{}' command '{raw_cmd}' did not settle synchronously",
            scenario.id
        );
        if let Some(rep) = reply {
            exit_codes.push(rep.answer.exit_code);
            stdouts.push(rep.answer.stdout);
            stderrs.push(rep.answer.stderr);
        }
        brain.world().assert_invariants(true, false);
    }
    (exit_codes, stdouts, stderrs)
}

fn run_single_scenario(scenario: &OracleScenario) -> OracleScenarioOutput {
    let clock = SimClock::new(10_000);
    let toml_src = scenario.toml.as_deref().unwrap_or("");
    let parsed = parse_config_str(
        toml_src,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
        },
    );
    let config_errors = parsed.errors.len();
    let config_warnings = parsed.warnings.len();
    let config = parsed.active_config().clone();
    let monitors = build_scenario_monitors(scenario);

    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors,
            read_only: false,
            server_version_and_hash: "0.3.0-oracle".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        hub,
        clock.now(),
    );

    let seeded = seed_scenario_windows(scenario, &mut brain, &clock);
    let (exit_codes, stdouts, stderrs) =
        run_scenario_commands(scenario, &mut brain, &backend, &clock, &seeded);

    let focus = brain.world().global_focus();
    let focused_workspace = brain.world().workspaces()[focus.workspace]
        .name
        .as_str()
        .to_owned();
    let focused_window = focus.window.and_then(|wk| {
        let core_id = brain.world().windows()[wk].id.0;
        seeded.core_id_to_scenario_id.get(&core_id).copied()
    });
    let window_rects = collect_visible_rects(&backend, &seeded.handle_to_scenario_id);

    OracleScenarioOutput {
        id: scenario.id.clone(),
        config_errors,
        config_warnings,
        exit_codes,
        stdouts,
        stderrs,
        focused_workspace,
        focused_window,
        window_rects,
    }
}

#[test]
fn l3_differential_oracle_scenarios_and_allowlist_pass_end_to_end() {
    let root = workspace_root();
    let scenarios_path = root.join("tests/differential/scenarios.json");
    let allowlist_path = root.join("tests/differential/allowlist.json");

    let scenarios_raw = fs::read_to_string(&scenarios_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", scenarios_path.display()));
    let scenarios: Vec<OracleScenario> = serde_json::from_str(&scenarios_raw)
        .unwrap_or_else(|e| panic!("invalid scenarios.json: {e}"));
    assert!(
        scenarios.len() >= 10,
        "expected rich L3 oracle scenario corpus, got {}",
        scenarios.len()
    );

    let allowlist_raw = fs::read_to_string(&allowlist_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", allowlist_path.display()));
    let allowlist: AllowlistDoc = serde_json::from_str(&allowlist_raw)
        .unwrap_or_else(|e| panic!("invalid allowlist.json: {e}"));
    assert_eq!(allowlist.upstream_commit, "a35cf19");
    assert!(root.join(&allowlist.patch_file).is_file());
    assert!(root.join(&allowlist.patch_sha256_file).is_file());

    let mut seen_ids = BTreeSet::new();
    let mut outputs = Vec::with_capacity(scenarios.len());

    for scenario in &scenarios {
        assert!(
            seen_ids.insert(scenario.id.clone()),
            "duplicate scenario id '{}'",
            scenario.id
        );
        let out = run_single_scenario(scenario);
        assert_eq!(
            out.config_errors, scenario.expected_rust.config_errors,
            "scenario '{}' config_errors mismatch",
            scenario.id
        );
        assert_eq!(
            out.exit_codes, scenario.expected_rust.exit_codes,
            "scenario '{}' exit_codes mismatch (stderrs: {:?})",
            scenario.id, out.stderrs
        );
        assert_eq!(
            out.stdouts, scenario.expected_rust.stdouts,
            "scenario '{}' stdouts mismatch",
            scenario.id
        );
        assert_eq!(
            out.focused_workspace, scenario.expected_rust.focused_workspace,
            "scenario '{}' focused_workspace mismatch",
            scenario.id
        );
        assert_eq!(
            out.focused_window, scenario.expected_rust.focused_window,
            "scenario '{}' focused_window mismatch",
            scenario.id
        );
        assert_eq!(
            out.window_rects, scenario.expected_rust.window_rects,
            "scenario '{}' window_rects mismatch",
            scenario.id
        );
        outputs.push(out);
    }

    let valid_fields: BTreeSet<&str> = [
        "config_errors",
        "exit_codes",
        "stdouts",
        "focused_workspace",
        "focused_window",
        "window_rects",
    ]
    .into_iter()
    .collect();
    let mut seen_allowlist = BTreeSet::new();
    for entry in &allowlist.entries {
        assert!(
            seen_ids.contains(&entry.scenario_id),
            "allowlist references unknown scenario '{}'",
            entry.scenario_id
        );
        assert!(
            seen_allowlist.insert(entry.scenario_id.clone()),
            "duplicate allowlist entry '{}'",
            entry.scenario_id
        );
        assert_ne!(entry.tdd_ref.trim(), "");
        assert_ne!(entry.classification.trim(), "");
        assert_ne!(entry.rationale.trim(), "");
        assert_ne!(entry.diverging_fields, Vec::<String>::new());
        for field in &entry.diverging_fields {
            assert!(
                valid_fields.contains(field.as_str()),
                "unknown allowlist diverging field '{field}'"
            );
        }
    }

    if let Ok(out_path) = env::var("AERO_ORACLE_OUT") {
        let json = serde_json::to_string_pretty(&outputs)
            .unwrap_or_else(|e| panic!("failed to serialize oracle output: {e}"));
        fs::write(&out_path, json)
            .unwrap_or_else(|e| panic!("failed to write AERO_ORACLE_OUT '{out_path}': {e}"));
    }
}
