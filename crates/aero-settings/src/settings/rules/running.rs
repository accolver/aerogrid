use super::AppInfo;
use aero_ipc::{ClientRequest, client::IpcClient};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(2);
type Titles = BTreeMap<String, BTreeSet<String>>;
type Reply = Option<(Vec<AppInfo>, Titles)>;

fn fetch() -> Reply {
    let mut cfg = super::super::daemon_config().ok()??;
    cfg.io_timeout = DEADLINE;
    // list-apps groups by PID, which can collapse unrelated apps on X11.
    let request = ClientRequest::new(
        [
            "list-windows",
            "--all",
            "--format",
            "%{app-bundle-id} %{app-name} %{window-title}",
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
    apps(&answer.stdout)
}

fn apps(json: &str) -> Reply {
    let rows: Vec<BTreeMap<String, String>> = serde_json::from_str(json).ok()?;
    let mut unique = BTreeMap::new();
    let mut titles = Titles::new();
    for mut row in rows {
        let id = row.remove("app-bundle-id")?;
        let name = row.remove("app-name")?;
        if !id.trim().is_empty() {
            if let Some(title) = row.remove("window-title")
                && !title.trim().is_empty()
                && !title.chars().any(char::is_control)
            {
                titles.entry(id.clone()).or_default().insert(title);
            }
            unique.entry(id).or_insert(name);
        }
    }
    Some((
        unique
            .into_iter()
            .map(|(id, name)| AppInfo { id, name })
            .collect(),
        titles,
    ))
}

#[derive(Default)]
pub(super) struct Refresh {
    worker: Option<SyncSender<(Instant, SyncSender<Reply>)>>,
    pending: Option<(Instant, Receiver<Reply>)>,
    failed: bool,
    pub(super) titles: Titles,
}

impl Refresh {
    pub fn invalidate(&mut self) {
        self.pending = None;
        self.failed = false;
        self.titles.clear();
    }

    pub fn request(&mut self) {
        // One worker even if a connect stalls. Each opening owns a fresh reply
        // channel, so a late result cannot replace a newer selection.
        if self.worker.is_none() {
            let (tx, rx) = sync_channel::<(Instant, SyncSender<Reply>)>(1);
            if std::thread::Builder::new()
                .name("settings-apps".into())
                .spawn(move || {
                    for (start, reply) in rx {
                        if start.elapsed() < DEADLINE {
                            let _ = reply.try_send(fetch());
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
            .is_none_or(|worker| worker.try_send((start, tx)).is_err());
        self.pending = (!self.failed).then_some((start, rx));
    }

    pub fn poll(&mut self, current: &mut Vec<AppInfo>) {
        let Some((start, rx)) = &self.pending else {
            return;
        };
        if start.elapsed() >= DEADLINE {
            self.failed = true;
        } else {
            match rx.try_recv() {
                Ok(Some((apps, titles))) => {
                    *current = apps;
                    self.titles = titles;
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
        let Some((rows, _)) = apps(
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
            rows.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(apps("[]").is_some_and(|(rows, _)| rows.is_empty()));
        assert!(apps(r#"[{"app-name":"Unknown"}]"#).is_none());
        assert!(apps("[").is_none());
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
            assert!(tx.try_send(apps(answer)).is_ok());
            refresh.poll(&mut current);
            if answer == "[]" {
                assert!(current.is_empty());
                assert!(refresh.titles.is_empty());
            } else {
                assert_eq!(current.len(), 3);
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
        assert!(tx.try_send(apps(rows)).is_ok());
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
        click(&mut doc, "Steam");
        let Ok((_, reply)) = requests.try_recv() else {
            panic!("opening the title picker should refresh")
        };
        assert!(reply.try_send(apps(rows)).is_ok());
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
        assert!(tx.try_send(apps("[]")).is_err());
        for json in ["invalid", "[]"] {
            let (tx, rx) = sync_channel(1);
            refresh.pending = Some((Instant::now(), rx));
            assert!(tx.try_send(apps(json)).is_ok());
            refresh.poll(&mut current);
            assert_eq!(current.is_empty(), json == "[]");
        }
    }
}
