use super::AppInfo;
use aero_ipc::{ClientRequest, client::IpcClient};
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(2);
type Reply = Option<Vec<AppInfo>>;

fn fetch() -> Reply {
    let mut cfg = super::super::daemon_config().ok()??;
    cfg.io_timeout = DEADLINE;
    // list-apps groups by PID, which can collapse unrelated apps on X11.
    let request = ClientRequest::new(
        [
            "list-windows",
            "--all",
            "--format",
            "%{app-bundle-id} %{app-name}",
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
    for mut row in rows {
        let id = row.remove("app-bundle-id")?;
        let name = row.remove("app-name")?;
        if !id.trim().is_empty() {
            unique.entry(id).or_insert(name);
        }
    }
    Some(
        unique
            .into_iter()
            .map(|(id, name)| AppInfo { id, name })
            .collect(),
    )
}

#[derive(Debug, Default)]
pub(super) struct Refresh {
    worker: Option<SyncSender<(Instant, SyncSender<Reply>)>>,
    pending: Option<(Instant, Receiver<Reply>)>,
    failed: bool,
}

impl Refresh {
    pub fn invalidate(&mut self) {
        self.pending = None;
        self.failed = false;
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
                Ok(Some(apps)) => *current = apps,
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
            ui.ctx().request_repaint_after(Duration::from_millis(30));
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
        let Some(rows) = apps(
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
        assert!(apps("[]").is_some_and(|rows| rows.is_empty()));
        assert!(apps(r#"[{"app-name":"Unknown"}]"#).is_none());
        assert!(apps("[").is_none());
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
        assert!(tx.try_send(Some(vec![])).is_err());
        for json in ["invalid", "[]"] {
            let (tx, rx) = sync_channel(1);
            refresh.pending = Some((Instant::now(), rx));
            assert!(tx.try_send(apps(json)).is_ok());
            refresh.poll(&mut current);
            assert_eq!(current.is_empty(), json == "[]");
        }
    }
}
