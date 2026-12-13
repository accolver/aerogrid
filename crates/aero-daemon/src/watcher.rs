//! Parent-directory `notify` configuration file watcher with `200 ms` debounce (`TDD.md §4.1`).
//!
//! Watches the config file's parent directory (not the file inode directly) so atomic editor saves
//! via `write tmp + rename` (Vim, VS Code, Helix, Neovim) are reliably detected. Also follows
//! symlinks cleanly (deduplicating watched directories and matching exact `(parent_dir, file_name)`
//! pairs to prevent cross-directory false triggers).

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchTarget {
    parent_dir: PathBuf,
    canonical_parent_dir: Option<PathBuf>,
    file_name: OsString,
}

impl WatchTarget {
    fn new(parent_dir: PathBuf, file_name: OsString) -> Self {
        let canonical_parent_dir = std::fs::canonicalize(&parent_dir).ok();
        Self {
            parent_dir,
            canonical_parent_dir,
            file_name,
        }
    }

    fn canonical_or_parent(&self) -> &Path {
        self.canonical_parent_dir
            .as_deref()
            .unwrap_or(self.parent_dir.as_path())
    }

    fn matches_path(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        if name != self.file_name {
            return false;
        }
        let Some(ev_parent) = path.parent() else {
            return false;
        };
        if ev_parent == self.parent_dir || self.canonical_parent_dir.as_deref() == Some(ev_parent) {
            return true;
        }
        // Fallback for OS symlinked parent prefixes (e.g. macOS `/var` vs `/private/var`) only
        // when the filename already matched.
        std::fs::canonicalize(ev_parent)
            .is_ok_and(|canon| self.canonical_or_parent() == canon.as_path())
    }
}

/// Builds deduplicated `(parent_dir, file_name)` watch targets and unique directories to register
/// with `notify`.
fn collect_watch_plan(config_path: &Path) -> io::Result<(Vec<WatchTarget>, Vec<PathBuf>)> {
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

    let mut targets: Vec<WatchTarget> = vec![WatchTarget::new(parent_dir, target_name)];
    if let Ok(canon) = std::fs::canonicalize(config_path) {
        if let (Some(canon_parent), Some(canon_name)) = (
            canon.parent().filter(|p| !p.as_os_str().is_empty()),
            canon.file_name(),
        ) {
            let target = WatchTarget::new(canon_parent.to_path_buf(), OsString::from(canon_name));
            let duplicate = targets.iter().any(|existing| {
                existing.file_name == target.file_name
                    && existing.canonical_or_parent() == target.canonical_or_parent()
            });
            if !duplicate {
                targets.push(target);
            }
        }
    }

    let mut unique_dirs: Vec<PathBuf> = Vec::with_capacity(targets.len());
    let mut seen_canon_dirs: Vec<PathBuf> = Vec::with_capacity(targets.len());
    for target in &targets {
        let key = target.canonical_or_parent().to_path_buf();
        if !seen_canon_dirs.contains(&key) {
            seen_canon_dirs.push(key);
            unique_dirs.push(target.parent_dir.clone());
        }
    }

    Ok((targets, unique_dirs))
}

/// Spawns a parent-directory watcher for `config_path` using the current Tokio runtime.
pub fn spawn_config_watcher<F>(
    config_path: &Path,
    debounce: Duration,
    on_reload: F,
) -> io::Result<ConfigWatcherHandle>
where
    F: FnMut() + Send + 'static,
{
    spawn_config_watcher_on(
        config_path,
        debounce,
        &tokio::runtime::Handle::current(),
        on_reload,
    )
}

/// Spawns a parent-directory watcher for `config_path` (and its canonical symlink target's parent,
/// if `config_path` is a symlink), hosting its debounce task on `rt_handle` so watcher setup can
/// safely run inside `tokio::task::spawn_blocking` off the Brain actor (`TDD.md §4.1`, `AGENTS.md §1.2`).
pub fn spawn_config_watcher_on<F>(
    config_path: &Path,
    debounce: Duration,
    rt_handle: &tokio::runtime::Handle,
    mut on_reload: F,
) -> io::Result<ConfigWatcherHandle>
where
    F: FnMut() + Send + 'static,
{
    let (watch_targets, unique_dirs) = collect_watch_plan(config_path)?;
    let bump = std::sync::Arc::new(Notify::new());
    let bump_cb = std::sync::Arc::clone(&bump);

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| match res {
        Ok(event) => {
            if event_matches_any_target(&event, &watch_targets) {
                bump_cb.notify_one();
            }
        }
        Err(_) => bump_cb.notify_one(),
    })
    .map_err(io::Error::other)?;

    for dir in &unique_dirs {
        watcher
            .watch(dir, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    rt_handle.spawn(async move {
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

fn event_matches_any_target(event: &Event, targets: &[WatchTarget]) -> bool {
    let relevant_kind = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    );
    relevant_kind
        && event
            .paths
            .iter()
            .any(|p| targets.iter().any(|target| target.matches_path(p)))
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

    #[cfg(unix)]
    #[test]
    fn watcher_plan_dedups_same_dir_symlinks_and_rejects_cross_dir_filename_collision() {
        use std::os::unix::fs::symlink;

        use notify::event::{CreateKind, ModifyKind};

        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let home = tmp.path().join("home");
        let dotfiles = tmp.path().join("dotfiles");
        assert!(fs::create_dir_all(&home).is_ok());
        assert!(fs::create_dir_all(&dotfiles).is_ok());

        // Case A: Symlink across two directories (`home/.aerospace.toml -> dotfiles/config.toml`).
        let target = dotfiles.join("config.toml");
        assert!(fs::write(&target, "config-version = 2\n").is_ok());
        let link = home.join(".aerospace.toml");
        assert!(symlink(&target, &link).is_ok());

        let Ok((targets, dirs)) = collect_watch_plan(&link) else {
            panic!("collect_watch_plan failed");
        };
        assert_eq!(targets.len(), 2);
        assert_eq!(dirs.len(), 2);

        // Exact matches in each target's own directory MUST match.
        let ok_link_ev = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(link.clone());
        let ok_target_ev = Event::new(EventKind::Create(CreateKind::File)).add_path(target.clone());
        assert!(event_matches_any_target(&ok_link_ev, &targets));
        assert!(event_matches_any_target(&ok_target_ev, &targets));

        // Swapped directories (`home/config.toml` or `dotfiles/.aerospace.toml`) MUST NOT match!
        let wrong_dir_1 =
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(home.join("config.toml"));
        let wrong_dir_2 = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(dotfiles.join(".aerospace.toml"));
        assert!(
            !event_matches_any_target(&wrong_dir_1, &targets),
            "symlink target filename in link parent dir must not trigger reload"
        );
        assert!(
            !event_matches_any_target(&wrong_dir_2, &targets),
            "symlink filename in target parent dir must not trigger reload"
        );

        // Case B: Same-directory symlink (`home/link.toml -> home/real.toml`) must watch `home` ONLY ONCE!
        let real_same = home.join("real.toml");
        let link_same = home.join("link.toml");
        assert!(fs::write(&real_same, "config-version = 2\n").is_ok());
        assert!(symlink(&real_same, &link_same).is_ok());
        let Ok((same_targets, same_dirs)) = collect_watch_plan(&link_same) else {
            panic!("same-dir collect_watch_plan failed");
        };
        assert_eq!(same_targets.len(), 2);
        assert_eq!(
            same_dirs.len(),
            1,
            "same-directory symlink must deduplicate watched parent directories"
        );
    }
}
