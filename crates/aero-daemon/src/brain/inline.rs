//! Local-only macOS gestures. The Brain owns admission and revocation; the blocking
//! writer can only consume a permit for the immutable request it received.
use super::{DaemonBrain, SimInstant, TargetProfile};
use aero_config::{AppLaunchRule, ParseConfigResult, SynthesizedConfig};
use aero_platform::backend::{
    MacTrayDetails, OneShotPermit, TrayApp, TrayRuleEdit, TrayRuleFeedback, TrayRuleStatus,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct RuleWrite {
    edit: TrayRuleEdit,
    id: String,
    pid: u32,
    generation: u64,
    path: PathBuf,
    explicit: bool,
    native_tabs: bool,
    permit: OneShotPermit,
    lock_epoch: Arc<AtomicU64>,
    authorized_epoch: u64,
    deadline: SimInstant,
}

impl RuleWrite {
    #[cfg(test)]
    pub(super) fn save(&self) -> Result<[u8; 32], String> {
        self.save_at(|| SimInstant(0))
    }

    pub(super) fn save_at(&self, now: impl FnOnce() -> SimInstant) -> Result<[u8; 32], String> {
        crate::app_rules::save_inline(
            Some(&self.path),
            self.explicit,
            self.native_tabs,
            &self.id,
            &self.edit,
            // The epoch load after claiming is the lifecycle linearization point:
            // a lock at ingress wins even if its actor message is still buffered.
            || {
                self.permit.claim()
                    && now() < self.deadline
                    && self.lock_epoch.load(Ordering::Acquire) == self.authorized_epoch
            },
        )
    }
}

enum Phase {
    Queued,
    Writing,
    Confirming([u8; 32]),
}

struct Pending {
    job: Arc<RuleWrite>,
    phase: Phase,
    // One budget covers dispatch, persistence and reload. After expiry, keep only
    // the outstanding worker slot or a replaceable receipt for late confirmation.
    deadline: Option<SimInstant>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.job.permit.cancel();
    }
}

/// Only the launch-rule inputs of differing non-macOS profiles, never the full configs.
#[derive(Debug, Clone, Default)]
pub struct InlineRuleProfiles(Arc<[SynthesizedConfig]>);

impl InlineRuleProfiles {
    /// Use the same accepted parse at startup and reload. Fully shadowed raw layers
    /// are absent from the synthesized profiles; the guarded save still checks them.
    #[must_use]
    pub fn split(parsed: ParseConfigResult) -> (SynthesizedConfig, Self) {
        let active = parsed.active_config().clone();
        if parsed.active_profile != TargetProfile::MacOs {
            return (active, Self::default());
        }
        let profiles = parsed
            .profiles
            .into_values()
            .filter(|cfg| {
                cfg.app_launch != active.app_launch
                    || cfg.on_window_detected != active.on_window_detected
            })
            .map(|cfg| SynthesizedConfig {
                app_launch: cfg.app_launch,
                on_window_detected: cfg.on_window_detected,
                ..Default::default()
            })
            .collect();
        (active, Self(profiles))
    }

    pub(super) fn conflicts(&self, id: &str, active: Option<&AppLaunchRule>) -> bool {
        // None differs from an explicit empty mask, even when both display Off + Current.
        self.0
            .iter()
            .any(|cfg| cfg.effective_app_launch_rule(id).as_ref() != active)
    }
}

#[derive(Default)]
pub(super) struct InlineEditor {
    // Snapshot only on accepted reloads: pause also advances config_generation.
    pub(super) rule_generation: u64,
    pub(super) profiles: InlineRuleProfiles,
    // Unlike the watcher's race detector, the accepted revision survives pause.
    pub(super) revision: Option<[u8; 32]>,
    // IPC activity can thaw the world but cannot unlock a user session.
    pub(super) locked: bool,
    pub(super) lock_epoch: Arc<AtomicU64>,
    // Only an unlock processed by the Brain acknowledges the locks that preceded it.
    pub(super) unlocked_epoch: u64,
    last_request: u64,
    pending: Option<Pending>,
    feedback: Option<TrayRuleFeedback>,
}

impl InlineEditor {
    pub(super) fn new(revision: Option<[u8; 32]>) -> Self {
        Self {
            rule_generation: 1,
            revision,
            ..Self::default()
        }
    }

    pub(super) fn is_locked(&self) -> bool {
        self.locked || self.lock_epoch.load(Ordering::Acquire) != self.unlocked_epoch
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.deadline.is_some())
    }

    fn blocks_write(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.deadline.is_some() || matches!(p.phase, Phase::Writing))
    }

    pub(super) fn cancel(&self) {
        if let Some(pending) = &self.pending {
            pending.job.permit.cancel();
        }
    }

    fn report(&mut self, edit: &TrayRuleEdit, status: TrayRuleStatus) {
        if edit.request_id != self.last_request {
            return;
        }
        self.feedback = Some(TrayRuleFeedback {
            request_id: edit.request_id,
            token: edit.token,
            status,
        });
    }
}

fn representative<'a>(mac: &'a MacTrayDetails, edit: &TrayRuleEdit) -> Option<&'a TrayApp> {
    mac.by_workspace
        .get(&edit.origin)?
        .iter()
        .find(|app| app.token != 0 && app.token == edit.token && !app.id.trim().is_empty())
}

impl DaemonBrain {
    pub(super) fn populate_inline_details(&self, mac: &mut MacTrayDetails) {
        mac.locked =
            self.inline.is_locked() || self.world.is_lock_frozen() || self.shutdown_requested;
        mac.settings_open = self
            .settings_editor
            .as_ref()
            .is_some_and(crate::desktop::Editor::is_open);
        mac.rule_generation = self.inline.rule_generation;
        mac.rule_revision = self.config_path.as_ref().and(self.inline.revision);
        mac.rule_feedback.clone_from(&self.inline.feedback);
    }

    fn may_edit(&self, mac: &MacTrayDetails, edit: &TrayRuleEdit) -> bool {
        self.profile == TargetProfile::MacOs
            && !self.read_only_daemon
            && !mac.locked
            && !mac.settings_open
            && mac.rule_generation == edit.rule_generation
            && mac.rule_revision == Some(edit.revision)
            && edit.workspace.as_ref().is_none_or(|name| {
                self.world
                    .workspaces()
                    .values()
                    .any(|ws| ws.name.as_str() == name)
            })
    }

    fn authorize_rule_write(&self, edit: &TrayRuleEdit) -> Result<RuleWrite, &'static str> {
        let stale = "App or configuration changed. Reopen the menu.";
        if self.inline.blocks_write() {
            return Err("Another app rule is saving.");
        }
        let previous = self.last_tray_state.as_ref().ok_or(stale)?;
        let mac = self.local_tray_details();
        if mac.settings_open {
            return Err("Close Settings to edit here.");
        }
        let path = self
            .config_path
            .as_ref()
            .ok_or("Create a configuration in Settings first.")?;
        let app = representative(&mac, edit).ok_or(stale)?;
        if mac.platform_specific_rules.contains(&edit.token) {
            return Err("Platform-specific rule. Edit in Settings.");
        }
        if !self.may_edit(&mac, edit)
            || previous.mac.config_path != mac.config_path
            || previous.mac.rule_generation != mac.rule_generation
            || previous.mac.rule_revision != mac.rule_revision
            || !representative(&previous.mac, edit)
                .is_some_and(|old| old.id == app.id && old.pid == app.pid)
        {
            return Err(stale);
        }
        Ok(RuleWrite {
            edit: edit.clone(),
            id: app.id.clone(),
            pid: app.pid,
            generation: self.config_generation,
            path: path.clone(),
            explicit: mac.explicit,
            native_tabs: mac.native_tabs,
            permit: OneShotPermit::default(),
            lock_epoch: Arc::clone(&self.inline.lock_epoch),
            authorized_epoch: self.inline.unlocked_epoch,
            deadline: self.now.plus_millis(5_000),
        })
    }

    pub(super) fn edit_app_rule(&mut self, edit: &TrayRuleEdit) {
        if self.profile != TargetProfile::MacOs || edit.request_id <= self.inline.last_request {
            return;
        }
        self.inline.last_request = edit.request_id;
        let status = match self.authorize_rule_write(edit) {
            Ok(job) => {
                self.inline.pending = Some(Pending {
                    deadline: Some(job.deadline),
                    job: Arc::new(job),
                    phase: Phase::Queued,
                });
                TrayRuleStatus::Saving
            }
            Err(message) => TrayRuleStatus::Failed(message.into()),
        };
        self.inline.report(edit, status);
        self.sync_tray_state();
    }

    pub(super) fn revalidate_rule_write(&self, mac: &MacTrayDetails) {
        let Some(pending) = &self.inline.pending else {
            return;
        };
        let job = &pending.job;
        if self.config_generation != job.generation
            || mac.config_path.as_ref() != Some(&job.path)
            || !self.may_edit(mac, &job.edit)
            || !representative(mac, &job.edit)
                .is_some_and(|app| app.id == job.id && app.pid == job.pid)
        {
            job.permit.cancel();
        }
    }

    pub(super) fn expire_rule_write(&mut self, now: SimInstant) {
        let Some(pending) = &mut self.inline.pending else {
            return;
        };
        if pending.deadline.is_none_or(|deadline| now < deadline) {
            return;
        }
        pending.deadline = None;
        let job = Arc::clone(&pending.job);
        // A claimed replacement cannot be undone. It still holds the shared
        // editor lock, so opening Settings cannot race a second replacement.
        job.permit.cancel();
        let status = if matches!(pending.phase, Phase::Confirming(_)) {
            TrayRuleStatus::Unconfirmed
        } else {
            if matches!(pending.phase, Phase::Queued) {
                self.inline.pending = None;
            }
            TrayRuleStatus::TimedOut
        };
        self.inline.report(&job.edit, status);
        self.sync_tray_state();
    }

    pub(super) fn take_rule_write(&mut self) -> Option<Arc<RuleWrite>> {
        let pending = self.inline.pending.as_mut()?;
        if !matches!(pending.phase, Phase::Queued) {
            return None;
        }
        pending.phase = Phase::Writing;
        Some(Arc::clone(&pending.job))
    }

    /// True requests a manual reload, never gated by pause or auto-reload.
    pub(super) fn rule_write_completed(
        &mut self,
        job: &Arc<RuleWrite>,
        result: Result<[u8; 32], String>,
    ) -> bool {
        let Some(pending) = self.inline.pending.as_mut() else {
            return false;
        };
        if !Arc::ptr_eq(&pending.job, job) || !matches!(pending.phase, Phase::Writing) {
            return false;
        }
        match result {
            Ok(hash) => {
                pending.phase = Phase::Confirming(hash);
                // A filesystem watcher may have applied the exact save first.
                if self.config_path.as_ref() == Some(&job.path)
                    && self.inline.revision == Some(hash)
                {
                    self.finish_rule_reload();
                } else if pending.deadline.is_none() {
                    self.inline.report(&job.edit, TrayRuleStatus::Unconfirmed);
                    self.sync_tray_state();
                }
                true
            }
            Err(message) => {
                self.inline.pending = None;
                self.inline
                    .report(&job.edit, TrayRuleStatus::Failed(message));
                self.sync_tray_state();
                false
            }
        }
    }

    pub(super) fn finish_rule_reload(&mut self) {
        let Some(pending) = &self.inline.pending else {
            return;
        };
        let Phase::Confirming(hash) = pending.phase else {
            return;
        };
        let job = Arc::clone(&pending.job);
        let status =
            if self.config_path.as_ref() == Some(&job.path) && self.inline.revision == Some(hash) {
                TrayRuleStatus::Saved
            } else {
                TrayRuleStatus::Unconfirmed
            };
        self.inline.pending = None;
        self.inline.report(&job.edit, status);
        self.sync_tray_state();
    }
}
