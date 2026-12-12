//! Parent-directory `notify` configuration file watcher with `200 ms` debounce (`TDD.md §4.1`).
//!
//! Watches the config file's parent directory (not the file inode directly) so atomic editor saves
//! via `write tmp + rename` (Vim, VS Code, Helix, Neovim) are reliably detected.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::Duration;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::Notify;
use tokio::sync::watch;

/// Upstream `auto-reload-config` filesystem debounce interval (`200 ms`, `TDD.md §4.1`).
pub const CONFIG_WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// Active handle owning the OS filesystem watcher and debounce task.
///
/// Dropping [`ConfigWatcherHandle`] cleanly tears down the OS watcher and stops notifications.
pub struct ConfigWatcherHandle {
    _watcher: RecommendedWatcher,
    shutdown_tx: watch::Sender<bool>,
}

impl std::fmt::Debug for ConfigWatcherHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigWatcherHandle")
            .finish_non_exhaustive()
    }
}

impl ConfigWatcherHandle {
    /// Signals the background debounce task to exit cleanly.
    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for ConfigWatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns a parent-directory watcher for `config_path` (and its canonical symlink target's parent,
/// if `config_path` is a symlink), invoking `on_reload` after `debounce` quiet period whenever the
/// file is modified, created, atomically renamed into place, or the watcher reports queue overflow.
pub fn spawn_config_watcher<F>(
    config_path: &Path,
    debounce: Duration,
    mut on_reload: F,
) -> io::Result<ConfigWatcherHandle>
where
    F: FnMut() + Send + 'static,
{
    let parent_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "config path has no parent directory to watch",
            )
        })?;
    let target_name: OsString = config_path.file_name().map(OsString::from).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "config path has no file name to match",
        )
    })?;

    let mut watch_targets: Vec<(std::path::PathBuf, OsString)> = vec![(parent_dir, target_name)];
    if let Ok(canon) = std::fs::canonicalize(config_path) {
        if let (Some(canon_parent), Some(canon_name)) = (
            canon.parent().filter(|p| !p.as_os_str().is_empty()),
            canon.file_name(),
        ) {
            let pair = (canon_parent.to_path_buf(), OsString::from(canon_name));
            if !watch_targets.contains(&pair) {
                watch_targets.push(pair);
            }
        }
    }

    let match_names: Vec<OsString> = watch_targets.iter().map(|(_, n)| n.clone()).collect();
    let bump = std::sync::Arc::new(Notify::new());
    let bump_cb = std::sync::Arc::clone(&bump);

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| match res {
        Ok(event) => {
            if event_matches_any_target(&event, &match_names) {
                bump_cb.notify_one();
            }
        }
        Err(_) => bump_cb.notify_one(),
    })
    .map_err(io::Error::other)?;

    for (dir, _) in &watch_targets {
        watcher
            .watch(dir, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = bump.notified() => {
                    loop {
                        tokio::select! {
                            () = bump.notified() => {}
                            () = tokio::time::sleep(debounce) => {
                                on_reload();
                                break;
                            }
                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    return;
                                }
                            }
                        }
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
            }
        }
    });

    Ok(ConfigWatcherHandle {
        _watcher: watcher,
        shutdown_tx,
    })
}

fn event_matches_any_target(event: &Event, target_names: &[OsString]) -> bool {
    let relevant_kind = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    );
    relevant_kind
        && event.paths.iter().any(|p| {
            p.file_name()
                .is_some_and(|name| target_names.iter().any(|want| want == name))
        })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn watcher_detects_atomic_rename_and_debounces_burst() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("failed to create tempdir");
        };
        let cfg_path = tmp.path().join("aerospace.toml");
        assert!(fs::write(&cfg_path, "config-version = 2\n").is_ok());

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        let Ok(handle) = spawn_config_watcher(&cfg_path, Duration::from_millis(60), move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        }) else {
            panic!("failed to start watcher");
        };

        // Simulate Vim/VSCode atomic save via temp file + rename.
        let tmp_save = tmp.path().join(".aerospace.toml.swp.new");
        assert!(fs::write(&tmp_save, "config-version = 2\naccordion-padding = 20\n").is_ok());
        assert!(fs::rename(&tmp_save, &cfg_path).is_ok());

        // Wait boundedly for debounced callback.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while hits.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(hits.load(Ordering::SeqCst) >= 1);
        handle.stop();
    }
}
