use super::AppInfo;
use aero_ipc::{ClientRequest, client::IpcClient};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(2);
type Titles = BTreeMap<String, BTreeSet<String>>;
type Reply = Option<Snapshot>;
type Job = (Instant, Query, SyncSender<Reply>);

#[derive(Clone)]
pub(super) struct Window {
    pub id: u64,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub workspace: String,
}

struct Snapshot {
    apps: Vec<AppInfo>,
    titles: Titles,
    windows: Vec<Window>,
}

#[derive(Clone, Copy)]
enum Query {
    Apps,
    Windows,
}

impl Query {
    fn format(self) -> &'static str {
        match self {
            Self::Apps => "%{app-bundle-id} %{app-name} %{window-title}",
            Self::Windows => {
                "%{window-id} %{app-bundle-id} %{app-name} %{window-title} %{workspace}"
            }
        }
    }

    fn parse(self, json: &str) -> Reply {
        let rows: Vec<BTreeMap<String, Value>> = serde_json::from_str(json).ok()?;
        let mut unique = BTreeMap::new();
        let mut titles = Titles::new();
        let mut windows = Vec::new();
        for mut row in rows {
            let mut text = |key: &str| match row.remove(key)? {
                Value::String(value) => Some(value),
                _ => None,
            };
            let app_id = text("app-bundle-id")?;
            let app_name = text("app-name")?;
            if app_id.trim().is_empty() {
                continue;
            }
            if let Self::Windows = self {
                if app_id.contains(char::is_control) {
                    continue;
                }
                windows.push(Window {
                    app_id: app_id.clone(),
                    app_name: app_name.clone(),
                    title: text("window-title")?,
                    workspace: text("workspace")?,
                    id: row.get("window-id")?.as_u64()?,
                });
            } else if let Some(value) = row.remove("window-title") {
                let Value::String(title) = value else {
                    return None;
                };
                if !title.trim().is_empty() && !title.contains(char::is_control) {
                    titles.entry(app_id.clone()).or_default().insert(title);
                }
            }
            unique.entry(app_id).or_insert(app_name);
        }
        let apps = unique
            .into_iter()
            .map(|(id, name)| AppInfo { id, name })
            .collect();
        Some(Snapshot {
            apps,
            titles,
            windows,
        })
    }
}

fn fetch(query: Query) -> Reply {
    let mut cfg = super::super::daemon_config().ok()??;
    cfg.io_timeout = DEADLINE;
    // list-apps groups by PID, which can collapse unrelated apps on X11.
    let request = ClientRequest::new(
        [
            "list-windows",
            "--all",
            "--format",
            query.format(),
            "--json",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        String::new(),
        None,
        None,
    );
    let answer = IpcClient::new(cfg).send_request(&request).ok()?;
    if answer.exit_code != 0 {
        return None;
    }
    query.parse(&answer.stdout)
}

#[derive(Default)]
pub(super) struct Refresh {
    worker: Option<SyncSender<Job>>,
    pending: Option<(Instant, Receiver<Reply>)>,
    windows: Vec<Window>,
    next_poll: Option<f64>,
    has_snapshot: bool,
    failed: bool,
    pub(super) titles: Titles,
}

impl fmt::Debug for Refresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Refresh")
            .field("pending", &self.is_pending())
            .field("window_count", &self.windows.len())
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl Refresh {
    #[cfg(test)]
    pub(super) fn from_windows_json(json: &str) -> Self {
        let reply = Query::Windows.parse(json);
        Self {
            failed: reply.is_none(),
            windows: reply.map(|snapshot| snapshot.windows).unwrap_or_default(),
            ..Self::default()
        }
    }

    pub fn invalidate(&mut self) {
        self.pending = None;
        self.next_poll = None;
        self.has_snapshot = false;
        self.titles.clear();
        self.windows.clear();
        self.failed = false;
    }

    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    pub fn has_snapshot(&self) -> bool {
        self.has_snapshot
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn request(&mut self) {
        self.start(Query::Apps);
    }

    pub fn request_windows(&mut self) {
        self.start(Query::Windows);
    }

    fn start(&mut self, query: Query) {
        // Keep the current list usable until its replacement succeeds.
        match query {
            Query::Windows => self.titles.clear(),
            Query::Apps => self.windows.clear(),
        }
        // One worker even if a connect stalls. Each opening owns a fresh reply
        // channel, so a late result cannot replace a newer selection.
        if self.worker.is_none() {
            let (tx, rx) = sync_channel::<Job>(1);
            if std::thread::Builder::new()
                .name("settings-apps".into())
                .spawn(move || {
                    for (start, query, reply) in rx {
                        if start.elapsed() < DEADLINE {
                            let _ = reply.try_send(fetch(query));
                        }
                    }
                })
                .is_ok()
            {
                self.worker = Some(tx);
            }
        }
        let (tx, rx) = sync_channel(1);
        let start = Instant::now();
        self.failed = self
            .worker
            .as_ref()
            .is_none_or(|worker| worker.try_send((start, query, tx)).is_err());
        self.pending = (!self.failed).then_some((start, rx));
    }

    pub fn poll_windows(&mut self, ctx: &eframe::egui::Context) {
        const PERIOD: f64 = 1.0;
        let now = ctx.input(|input| input.time);
        let pending = self.is_pending();
        let mut apps = Vec::new();
        self.poll(&mut apps);
        // Only this visible view drives the timer. A slow or failed response
        // starts a fresh interval rather than a burst of catch-up requests.
        if pending && !self.is_pending() {
            self.next_poll = Some(now + PERIOD);
        }
        let due = *self.next_poll.get_or_insert(now + PERIOD);
        if !self.is_pending() && now >= due {
            self.next_poll = Some(now + PERIOD);
            self.request_windows();
        }
        ctx.request_repaint_after(if self.is_pending() {
            Duration::from_millis(30)
        } else {
            Duration::from_secs_f64((due - now).clamp(0.01, PERIOD))
        });
        if !apps.is_empty() {
            for window in &mut self.windows {
                window.app_name = super::rule_name(ctx, &apps, &window.app_id).into_owned();
            }
        }
    }

    pub fn poll(&mut self, current: &mut Vec<AppInfo>) {
        let Some((start, rx)) = &self.pending else {
            return;
        };
        if start.elapsed() >= DEADLINE {
            self.failed = true;
        } else {
            match rx.try_recv() {
                Ok(Some(snapshot)) => {
                    *current = snapshot.apps;
                    self.titles = snapshot.titles;
                    self.windows = snapshot.windows;
                    self.has_snapshot = true;
                    self.failed = false;
                }
                Err(TryRecvError::Empty) => return,
                _ => self.failed = true,
            }
        }
        self.pending = None;
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn loading(&self, ui: &mut eframe::egui::Ui) -> bool {
        if self.pending.is_some() {
            ui.weak("Refreshing apps…");
            return true;
        }
        if self.failed {
            ui.weak("Couldn’t refresh apps. Showing last known list.");
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_rows_use_exact_app_ids_and_reject_partial_results() {
        let Some(rows) = Query::Apps.parse(
            r#"[
            {"app-bundle-id":"b","app-name":"Browser"},
            {"app-bundle-id":"a","app-name":"Editor"},
            {"app-bundle-id":"b","app-name":"Browser"},
            {"app-bundle-id":" ","app-name":"Unknown"}
        ]"#,
        ) else {
            panic!("valid rows")
        };
        assert_eq!(
            rows.apps.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(
            Query::Apps
                .parse("[]")
                .is_some_and(|rows| rows.apps.is_empty())
        );
        assert!(Query::Apps.parse(r#"[{"app-name":"Unknown"}]"#).is_none());
        assert!(Query::Apps.parse("[").is_none());
    }

    #[test]
    fn running_titles_are_exact_unique_per_app_and_replaced_with_the_apps() {
        let json = r#"[
            {"app-bundle-id":"steam","app-name":"Steam","window-title":"Friends List"},
            {"app-bundle-id":"steam","app-name":"Steam","window-title":"Friends List"},
            {"app-bundle-id":"steam","app-name":"Steam","window-title":" friends List "},
            {"app-bundle-id":"steam","app-name":"Steam","window-title":"friends List"},
            {"app-bundle-id":"other","app-name":"Other","window-title":"Friends List"},
            {"app-bundle-id":"untitled","app-name":"Untitled","window-title":"  "},
            {"app-bundle-id":"untitled","app-name":"Untitled","window-title":"bad\nname"}
        ]"#;
        let mut refresh = Refresh::default();
        let mut current = Vec::new();
        for answer in [json, "invalid", "[]"] {
            let (tx, rx) = sync_channel(1);
            refresh.pending = Some((Instant::now(), rx));
            assert!(tx.try_send(Query::Apps.parse(answer)).is_ok());
            refresh.poll(&mut current);
            if answer == "[]" {
                assert!(current.is_empty());
                assert!(refresh.titles.is_empty());
            } else {
                assert_eq!(current.len(), 3);
                assert!(!format!("{refresh:?}").contains("Friends List"));
                assert_eq!(refresh.titles.len(), 2);
                assert_eq!(
                    refresh.titles["steam"]
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    [" friends List ", "Friends List", "friends List"]
                );
                assert_eq!(refresh.titles["other"].len(), 1);
            }
        }
        refresh.invalidate();
        assert!(refresh.titles.is_empty());
    }

    #[test]
    fn selecting_running_titles_refreshes_and_saves_only_the_chosen_pair() {
        use super::super::{Draft, Rules, tests::panel};
        let rows = r#"[
            {"app-bundle-id":"steam","app-name":"Steam","window-title":"Steam"},
            {"app-bundle-id":"steam","app-name":"Steam","window-title":"Friends List"},
            {"app-bundle-id":"other","app-name":"Other","window-title":"Private document"}
        ]"#;
        let (worker, requests) = sync_channel(1);
        let (tx, rx) = sync_channel(1);
        assert!(tx.try_send(Query::Apps.parse(rows)).is_ok());
        let rules = Rules {
            refresh: Refresh {
                worker: Some(worker),
                pending: Some((Instant::now(), rx)),
                ..Default::default()
            },
            adding: Some(Draft {
                id: "steam".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut click = panel(rules, true);
        let mut doc = toml_edit::DocumentMut::new();
        click(&mut doc, "Manage defaults");
        click(&mut doc, "Steam");
        let Ok((_, Query::Apps, reply)) = requests.try_recv() else {
            panic!("opening the title picker should refresh")
        };
        assert!(reply.try_send(Query::Apps.parse(rows)).is_ok());
        click(&mut doc, "Cancel");
        assert!(doc.is_empty());
        click(&mut doc, "Friends List");
        click(&mut doc, "Floating");
        assert!(doc.is_empty());
        click(&mut doc, "Save window rule");
        assert_eq!(
            doc["window-launch"]["steam"]["Friends List"]["layout"].as_str(),
            Some("floating")
        );
        assert!(doc["window-launch"]["steam"].get("Steam").is_none());
        assert!(!doc.to_string().contains("Private document"));
        assert!(!doc.contains_key("app-launch"));
    }

    #[test]
    fn only_current_successful_replies_replace_the_list() {
        let mut current = vec![AppInfo {
            id: "old".into(),
            name: "Old".into(),
        }];
        let mut refresh = Refresh::default();
        let (tx, rx) = sync_channel(1);
        refresh.pending = Some((Instant::now(), rx));
        refresh.invalidate();
        assert!(tx.try_send(Query::Apps.parse("[]")).is_err());
        for json in ["invalid", "[]"] {
            let (tx, rx) = sync_channel(1);
            refresh.pending = Some((Instant::now(), rx));
            assert!(tx.try_send(Query::Apps.parse(json)).is_ok());
            refresh.poll(&mut current);
            assert_eq!(current.is_empty(), json == "[]");
        }
    }

    const WINDOWS: &str = r#"[
        {"window-id":11,"app-bundle-id":"b","app-name":"Browser","window-title":"private title","workspace":"2"},
        {"window-id":12,"app-bundle-id":"a","app-name":"Editor","window-title":"","workspace":"main"},
        {"window-id":13,"app-bundle-id":"b","app-name":"Browser","window-title":"private title","workspace":"1"},
        {"window-id":14,"app-bundle-id":" ","app-name":"Unknown","window-title":"Other","workspace":"1"}
    ]"#;

    #[test]
    fn app_picker_requests_titles_without_collecting_window_rows() {
        assert_eq!(
            Query::Apps.format(),
            "%{app-bundle-id} %{app-name} %{window-title}"
        );
        let Some(rows) = Query::Apps.parse(r#"[{"app-bundle-id":"a","app-name":"Editor"}]"#) else {
            panic!("valid apps")
        };
        assert_eq!(rows.apps[0].name, "Editor");
        assert!(rows.windows.is_empty());
        assert!(
            Query::Apps
                .parse(WINDOWS)
                .is_some_and(|rows| rows.windows.is_empty())
        );
        assert!(Query::Apps.parse(r#"[{"app-name":"Unknown"}]"#).is_none());
    }

    #[test]
    fn browser_format_round_trips_through_list_windows_json() -> Result<(), String> {
        use aero_cli_args::{AeroObjKind, Primitive, format_rows_json, parse_format_tokens};
        let tokens = parse_format_tokens(Query::Windows.format())?;
        let json = format_rows_json(&[42], &tokens, AeroObjKind::Window, false, |id, field| {
            Ok(match field.as_str() {
                "window-id" => Primitive::Int(*id),
                key => Primitive::String(key.into()),
            })
        })
        .map_err(|err| format!("{err:?}"))?;
        let rows = Query::Windows
            .parse(&json)
            .ok_or("incomplete window fields")?;
        let row = &rows.windows[0];
        assert_eq!(row.id, 42);
        assert_eq!(row.title, "window-title");
        assert_eq!(row.workspace, "workspace");
        Ok(())
    }

    #[test]
    fn browser_rows_use_exact_app_ids_and_reject_partial_results() {
        let Some(rows) = Query::Windows.parse(WINDOWS) else {
            panic!("valid rows")
        };
        assert_eq!(
            rows.apps.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(
            Query::Windows
                .parse(&WINDOWS.replace("\"window-id\":13", "\"window-id\":\"13\""))
                .is_none()
        );
        assert!(
            Query::Windows
                .parse(&WINDOWS.replace("\"window-title\":\"\",", ""))
                .is_none()
        );
        assert!(Query::Windows.parse("[").is_none());
    }

    #[test]
    fn browser_omits_windows_without_a_usable_app_id() {
        let json = WINDOWS.replace(r#""app-bundle-id":"b""#, r#""app-bundle-id":"b\n""#);
        let refresh = Refresh::from_windows_json(&json);
        assert!(!refresh.failed());
        assert_eq!(refresh.windows().len(), 1);
        assert_eq!(refresh.windows()[0].id, 12);
    }

    #[test]
    fn poll_preserves_individual_windows_until_invalidated_without_debugging_titles() {
        let mut refresh = Refresh::default();
        let (tx, rx) = sync_channel(1);
        refresh.pending = Some((Instant::now(), rx));
        assert!(tx.try_send(Query::Windows.parse(WINDOWS)).is_ok());
        let mut apps = Vec::new();
        refresh.poll(&mut apps);
        assert_eq!(apps.len(), 2);
        assert_eq!(
            refresh.windows().iter().map(|w| w.id).collect::<Vec<_>>(),
            [11, 12, 13]
        );
        let first = &refresh.windows()[0];
        assert_eq!(first.app_name, "Browser");
        assert_eq!(first.app_id, "b");
        assert_eq!(first.title, "private title");
        assert_eq!(first.workspace, "2");
        assert_eq!(refresh.windows()[1].title, "");
        assert!(!format!("{refresh:?}").contains("private title"));
        refresh.invalidate();
        assert!(refresh.windows().is_empty());
    }

    #[test]
    fn visible_browser_polls_for_steam_without_blanking_or_overlapping_requests() {
        let ctx = eframe::egui::Context::default();
        let (worker, requests) = sync_channel(1);
        let mut refresh = Refresh::from_windows_json(WINDOWS);
        refresh.worker = Some(worker);
        let frame = |refresh: &mut Refresh, time| {
            let _ = ctx.run(
                eframe::egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ctx| refresh.poll_windows(ctx),
            );
        };
        frame(&mut refresh, 0.0);
        frame(&mut refresh, 0.9);
        assert!(requests.try_recv().is_err());
        frame(&mut refresh, 1.0);
        let Ok((_, Query::Windows, reply)) = requests.try_recv() else {
            panic!("missing automatic list-windows request")
        };
        frame(&mut refresh, 2.1);
        assert!(requests.try_recv().is_err());
        assert_eq!(refresh.windows().len(), 3);
        let steam = r#"[{"window-id":99,"app-bundle-id":"steam","app-name":"Steam","window-title":"Steam","workspace":"1"}]"#;
        assert!(reply.try_send(Query::Windows.parse(steam)).is_ok());
        frame(&mut refresh, 2.2);
        assert_eq!(refresh.windows()[0].app_id, "steam");
        frame(&mut refresh, 3.3);
        let Ok((_, Query::Windows, reply)) = requests.try_recv() else {
            panic!("missing follow-up request")
        };
        assert!(reply.try_send(None).is_ok());
        frame(&mut refresh, 3.4);
        assert!(refresh.failed());
        assert_eq!(refresh.windows()[0].app_id, "steam");
        frame(&mut refresh, 4.5);
        let Ok((_, Query::Windows, reply)) = requests.try_recv() else {
            panic!("missing retry")
        };
        assert!(reply.try_send(Query::Windows.parse("[]")).is_ok());
        frame(&mut refresh, 4.6);
        assert!(refresh.windows().is_empty());
        assert!(!refresh.failed());
    }

    #[test]
    fn only_current_successful_browser_replies_replace_the_list() {
        let mut current = vec![AppInfo {
            id: "old".into(),
            name: "Old".into(),
        }];
        let mut refresh = Refresh::default();
        let (tx, rx) = sync_channel(1);
        refresh.pending = Some((Instant::now(), rx));
        refresh.invalidate();
        assert!(tx.try_send(Query::Windows.parse(WINDOWS)).is_err());
        for json in ["invalid", "[]"] {
            let (tx, rx) = sync_channel(1);
            refresh.pending = Some((Instant::now(), rx));
            assert!(tx.try_send(Query::Windows.parse(json)).is_ok());
            refresh.poll(&mut current);
            assert_eq!(refresh.failed(), json == "invalid");
            assert_eq!(current.is_empty(), json == "[]");
            assert!(refresh.windows().is_empty());
        }
    }
}
