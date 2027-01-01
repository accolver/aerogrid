//! Main-thread presentation state. Only an explicit edit on a live selection can submit.
use std::rc::Rc;

use aero_platform::backend::{
    TRAY_WARNING_MAX_CHARS, TrayApp, TrayRuleEdit, TrayRuleStatus, truncate_tray_label,
};
use aero_platform::{TrayAction, TrayMenuState};

const ICON_SLOTS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Selection {
    origin: String,
    token: u64,
    id: String,
}

impl Selection {
    fn for_app(origin: &str, app: &TrayApp) -> Option<Self> {
        (app.token != 0 && !app.id.trim().is_empty()).then(|| Self {
            origin: origin.to_owned(),
            token: app.token,
            id: app.id.clone(),
        })
    }

    fn app<'a>(&self, state: &'a TrayMenuState) -> Option<&'a TrayApp> {
        if !state.workspaces.contains(&self.origin) {
            return None;
        }
        state
            .mac
            .by_workspace
            .get(&self.origin)?
            .iter()
            .find(|a| a.token == self.token && a.id == self.id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Intent {
    selection: Selection,
    rule_generation: u64,
    revision: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Command(Box<TrayAction>),
    ResetAccessibility,
    Empty,
    More,
    Overflow(String),
    Select(Selection),
    Close(Selection),
    Manage(Selection),
    Toggle(Rc<Intent>),
    Choose(Rc<Intent>),
    Destination(Rc<Intent>, Option<String>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Render,
    Close,
    Dispatch(TrayAction),
    Submit(TrayAction),
    ResetAccessibility,
}

#[derive(Debug)]
pub(super) enum Row {
    Header {
        enabled: bool,
    },
    Divider,
    Message(String),
    Workspace {
        label: String,
        active: bool,
        switch: Option<Action>,
        apps: Vec<(TrayApp, bool, Option<Action>)>,
        overflow: Option<Action>,
    },
    Editor {
        app: TrayApp,
        close: Action,
        toggle: Option<Action>,
        destination: String,
        choose: Option<Action>,
        manage: Option<Action>,
    },
    Choices(Vec<(String, bool, Action)>),
    Grid(Vec<(String, Option<Action>)>),
    Command {
        title: String,
        symbol: String,
        shortcut: Option<String>,
        action: Option<Action>,
        expanded: Option<bool>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Chooser {
    Overflow(String),
    Destination(Rc<Intent>),
}

#[derive(Debug)]
enum Change {
    Toggle,
    Destination(Option<String>),
}

#[derive(Debug)]
enum SaveState {
    Saving,
    // The UI deadline doesn't cancel a write. Keep listening until a reply or explicit retry.
    TimedOut { can_retry: bool },
    Failed(String),
    Unconfirmed { revision: Option<[u8; 32]> },
}

#[derive(Debug)]
struct Submission {
    intent: Rc<Intent>,
    edit: TrayRuleEdit,
    status: SaveState,
}

impl Submission {
    fn resolved(&mut self, state: &TrayMenuState) -> bool {
        let revision = state.mac.rule_revision;
        match self.status {
            // A different revision on the reply itself isn't evidence of a subsequent reload.
            SaveState::Unconfirmed { revision: reported } => {
                return revision.is_some() && revision != reported;
            }
            SaveState::Failed(_) => return revision != Some(self.intent.revision),
            SaveState::Saving | SaveState::TimedOut { .. } => {}
        }
        let Some(reply) = &state.mac.rule_feedback else {
            return false;
        };
        if reply.request_id != self.edit.request_id || reply.token != self.edit.token {
            return false;
        }
        self.status = match &reply.status {
            TrayRuleStatus::Saving => return false,
            TrayRuleStatus::TimedOut if matches!(self.status, SaveState::TimedOut { .. }) => {
                return false;
            }
            TrayRuleStatus::TimedOut => SaveState::TimedOut { can_retry: false },
            TrayRuleStatus::Saved => return true,
            TrayRuleStatus::Failed(reason) => SaveState::Failed(reason.clone()),
            TrayRuleStatus::Unconfirmed => SaveState::Unconfirmed { revision },
        };
        false
    }

    fn message(&self) -> &str {
        match &self.status {
            SaveState::Failed(reason) => reason,
            SaveState::Unconfirmed { .. } => "Saved, reload unconfirmed. Use Reload Config.",
            SaveState::Saving => "Saving…",
            SaveState::TimedOut { .. } => "Save timed out. Check Settings before retrying.",
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Model {
    empty: bool,
    more: bool,
    selection: Option<Selection>,
    chooser: Option<Chooser>,
    request_id: u64,
    submission: Option<Submission>,
}

impl Model {
    pub(super) fn reset(&mut self) {
        // Dismissal doesn't cancel the writer or discard a still-unconfirmed reload.
        self.empty = false;
        self.more = false;
        self.select(None);
    }

    fn select(&mut self, selection: Option<Selection>) {
        self.chooser = None;
        self.selection = selection;
        match self.submission.as_mut().map(|s| &mut s.status) {
            Some(SaveState::Failed(_)) => self.submission = None,
            Some(SaveState::TimedOut { can_retry }) => *can_retry = true,
            _ => {}
        }
    }

    pub(super) fn escape(&mut self) -> Effect {
        if self.chooser.take().is_some() {
            return Effect::Render;
        }
        if self.selection.is_some() {
            self.select(None);
            return Effect::Render;
        }
        Effect::Close
    }

    fn saving(&self) -> bool {
        self.submission
            .as_ref()
            .is_some_and(|s| matches!(s.status, SaveState::Saving))
    }

    fn intent(&self, state: &TrayMenuState) -> Option<Rc<Intent>> {
        if state.read_only || state.mac.locked || state.mac.settings_open {
            return None;
        }
        let selection = self.selection.as_ref()?;
        selection.app(state)?;
        if state.mac.platform_specific_rules.contains(&selection.token) {
            return None;
        }
        let intent = Rc::new(Intent {
            selection: selection.clone(),
            rule_generation: state.mac.rule_generation,
            revision: state.mac.rule_revision?,
        });
        if self.submission.as_ref().is_some_and(|s| match s.status {
            SaveState::Saving | SaveState::Unconfirmed { .. } => true,
            SaveState::TimedOut { can_retry: true } => false,
            SaveState::TimedOut { can_retry: false } | SaveState::Failed(_) => s.intent == intent,
        }) {
            return None;
        }
        Some(intent)
    }

    pub(super) fn reconcile(&mut self, state: &TrayMenuState) {
        if state.mac.locked {
            self.reset();
        }
        if self
            .selection
            .as_ref()
            .is_some_and(|s| state.read_only || s.app(state).is_none())
        {
            self.select(None);
        }
        if self
            .submission
            .as_mut()
            .is_some_and(|sub| sub.resolved(state))
        {
            self.submission = None;
        }
        let close_chooser = match &self.chooser {
            Some(Chooser::Overflow(ws)) => {
                !state.workspaces.contains(ws)
                    || state
                        .mac
                        .by_workspace
                        .get(ws)
                        .is_none_or(|apps| apps.len() <= ICON_SLOTS)
            }
            Some(Chooser::Destination(intent)) => self.intent(state).as_ref() != Some(intent),
            None => false,
        };
        if close_chooser {
            self.chooser = None;
        }
    }

    pub(super) fn timeout(&mut self, request_id: u64) {
        if let Some(sub) = &mut self.submission
            && sub.edit.request_id == request_id
            && matches!(sub.status, SaveState::Saving)
        {
            sub.status = SaveState::TimedOut { can_retry: false };
        }
    }

    pub(super) fn activate(&mut self, action: Action, state: &TrayMenuState) -> Effect {
        self.reconcile(state);
        if state.mac.locked {
            return Effect::Render;
        }
        match action {
            Action::Command(command) if self.allowed(&command, state) => {
                return Effect::Dispatch(*command);
            }
            Action::ResetAccessibility if self.more => return Effect::ResetAccessibility,
            Action::Empty => self.empty = !self.empty,
            Action::More => self.more = !self.more,
            Action::Overflow(ws) => {
                let chooser = Chooser::Overflow(ws);
                self.chooser = (self.chooser.as_ref() != Some(&chooser)).then_some(chooser);
            }
            Action::Select(s) if !state.read_only && s.app(state).is_some() => {
                self.select((self.selection.as_ref() != Some(&s)).then_some(s));
            }
            Action::Close(s) if self.selection.as_ref() == Some(&s) => self.select(None),
            Action::Manage(s) if self.selection.as_ref() == Some(&s) && !self.saving() => {
                return Effect::Dispatch(TrayAction::AppSettings(s.token));
            }
            Action::Choose(intent) if self.intent(state).as_ref() == Some(&intent) => {
                let chooser = Chooser::Destination(intent);
                self.chooser = (self.chooser.as_ref() != Some(&chooser)).then_some(chooser);
            }
            Action::Toggle(intent) => return self.submit(state, intent, Change::Toggle),
            Action::Destination(intent, workspace)
                if matches!(&self.chooser, Some(Chooser::Destination(i)) if *i == intent)
                    && workspace
                        .as_ref()
                        .is_none_or(|ws| state.workspaces.contains(ws)) =>
            {
                return self.submit(state, intent, Change::Destination(workspace));
            }
            _ => {}
        }
        Effect::Render
    }

    fn submit(&mut self, state: &TrayMenuState, intent: Rc<Intent>, change: Change) -> Effect {
        if self.intent(state).as_ref() != Some(&intent) {
            return Effect::Render;
        }
        let Some(app) = intent.selection.app(state) else {
            return Effect::Render;
        };
        self.chooser = None;
        let (floating, workspace) = match change {
            Change::Destination(workspace) if workspace == app.workspace => return Effect::Render,
            Change::Destination(workspace) => (app.floating, workspace),
            Change::Toggle => (!app.floating, app.workspace.clone()),
        };
        let Some(request_id) = self.request_id.checked_add(1) else {
            return Effect::Render;
        };
        self.request_id = request_id;
        let edit = TrayRuleEdit {
            request_id,
            token: app.token,
            origin: intent.selection.origin.clone(),
            rule_generation: intent.rule_generation,
            revision: intent.revision,
            floating,
            workspace,
        };
        self.submission = Some(Submission {
            intent,
            edit: edit.clone(),
            status: SaveState::Saving,
        });
        Effect::Submit(TrayAction::EditAppRule(edit))
    }

    fn allowed(&self, command: &TrayAction, state: &TrayMenuState) -> bool {
        if state.mac.locked {
            return false;
        }
        match command {
            TrayAction::ExitModeToMain => {
                state.enabled
                    && state
                        .active_mode
                        .as_deref()
                        .is_some_and(|mode| mode != "main")
            }
            TrayAction::Quit => true,
            TrayAction::SwitchWorkspace(ws) => {
                !state.read_only && state.enabled && state.workspaces.contains(ws)
            }
            TrayAction::ToggleEnable | TrayAction::RecoverWindows => !state.read_only,
            TrayAction::ReloadConfig | TrayAction::EditConfig | TrayAction::OpenAppRules => {
                !state.read_only && !self.saving()
            }
            TrayAction::AppSettings(_)
            | TrayAction::EditAppRule(_)
            | TrayAction::ResetAccessibilityTcc => false,
        }
    }

    pub(super) fn rows(
        &self,
        state: &TrayMenuState,
        secure: Option<&str>,
        can_reset: bool,
    ) -> Vec<Row> {
        let mut rows = vec![Row::Header {
            enabled: state.enabled,
        }];
        if let Some(mode) = &state.active_mode
            && self.allowed(&TrayAction::ExitModeToMain, state)
        {
            rows.push(Row::command(
                &format!("Exit '{mode}' mode → main"),
                "escape",
                Some(Action::Command(Box::new(TrayAction::ExitModeToMain))),
            ));
        }
        for warning in [
            secure.map(|name| format!("Hotkeys paused: Secure Input ({name})")),
            state
                .wal_warning
                .as_ref()
                .map(|w| format!("WAL warning: {w}")),
            state.login_item_warning.clone(),
        ]
        .into_iter()
        .flatten()
        {
            rows.push(Row::Message(truncate_tray_label(
                &warning,
                TRAY_WARNING_MAX_CHARS,
            )));
        }
        if let Some(sub) = &self.submission
            && self.selection.as_ref() != Some(&sub.intent.selection)
            && !state.mac.locked
        {
            rows.push(Row::Message(sub.message().to_owned()));
        }
        if rows.len() > 1 {
            rows.push(Row::Divider);
        }
        self.workspace_rows(&mut rows, state);
        rows.push(Row::Divider);
        self.commands(&mut rows, state, can_reset);
        rows
    }

    fn workspace_rows(&self, rows: &mut Vec<Row>, state: &TrayMenuState) {
        let mut empty = Vec::new();
        for ws in &state.workspaces {
            let label = state.workspace_label(ws);
            let switch = (state.enabled && !state.read_only && !state.mac.locked)
                .then(|| Action::Command(Box::new(TrayAction::SwitchWorkspace(ws.clone()))));
            let Some(apps) = state
                .mac
                .by_workspace
                .get(ws)
                .filter(|apps| !apps.is_empty())
            else {
                let label = if ws == &state.active_workspace {
                    format!("✓ {label}")
                } else {
                    label
                };
                empty.push((label, switch));
                continue;
            };
            let overflow = apps.len() > ICON_SLOTS;
            let mut displayed: Vec<_> = apps.iter().collect();
            if overflow
                && let Some(selected) = self.selection.as_ref().filter(|s| s.origin == *ws)
                && let Some(index) = apps
                    .iter()
                    .position(|app| app.token == selected.token && app.id == selected.id)
                && index >= ICON_SLOTS - 1
            {
                // Keep the selected overflow app visible and put the displaced icon first in the list.
                displayed[ICON_SLOTS - 2..=index].rotate_right(1);
            }
            let (shown, hidden) =
                displayed.split_at(if overflow { ICON_SLOTS - 1 } else { apps.len() });
            let icons = shown
                .iter()
                .copied()
                .map(|app| {
                    let selection = Selection::for_app(ws, app);
                    let selected = selection.is_some() && selection == self.selection;
                    let action = selection
                        .filter(|_| !state.read_only && !state.mac.locked)
                        .map(Action::Select);
                    (app.clone(), selected, action)
                })
                .collect();
            rows.push(Row::Workspace {
                label,
                active: ws == &state.active_workspace,
                switch,
                apps: icons,
                overflow: overflow.then(|| Action::Overflow(ws.clone())),
            });
            if let Some(selection) = self.selection.as_ref().filter(|s| s.origin == *ws)
                && let Some(app) = selection.app(state)
            {
                self.editor_rows(rows, state, selection, app.clone());
            }
            if matches!(&self.chooser, Some(Chooser::Overflow(name)) if name == ws) {
                self.overflow_rows(rows, state, ws, hidden);
            }
        }
        if !empty.is_empty() {
            rows.push(Row::disclosure(
                "Empty Workspaces",
                "square.grid.3x3",
                Action::Empty,
                self.empty,
            ));
            if self.empty {
                rows.push(Row::Grid(empty));
            }
        }
    }

    fn overflow_rows(
        &self,
        rows: &mut Vec<Row>,
        state: &TrayMenuState,
        ws: &str,
        apps: &[&TrayApp],
    ) {
        let mut entries = Vec::new();
        for app in apps {
            let mut label = if app.name.is_empty() {
                app.id.clone()
            } else {
                app.name.clone()
            };
            if label.is_empty() {
                label = format!("PID {}", app.pid);
            }
            if app.count > 1 {
                label = format!("{label} × {}", app.count);
            }
            if let Some(s) =
                Selection::for_app(ws, app).filter(|_| !state.read_only && !state.mac.locked)
            {
                entries.push((
                    label,
                    self.selection.as_ref() == Some(&s),
                    Action::Select(s),
                ));
            } else {
                if !entries.is_empty() {
                    rows.push(Row::Choices(std::mem::take(&mut entries)));
                }
                rows.push(Row::Message(label));
            }
        }
        if !entries.is_empty() {
            rows.push(Row::Choices(entries));
        }
    }

    fn editor_rows(
        &self,
        rows: &mut Vec<Row>,
        state: &TrayMenuState,
        selection: &Selection,
        mut app: TrayApp,
    ) {
        let intent = self.intent(state);
        let submission = self
            .submission
            .as_ref()
            .filter(|sub| sub.intent.selection == *selection);
        if let Some(sub) = submission
            && matches!(sub.status, SaveState::Saving)
            && state.mac.rule_revision == Some(sub.intent.revision)
        {
            app.floating = sub.edit.floating;
            app.workspace.clone_from(&sub.edit.workspace);
        }
        let destination_label = |ws: &str| {
            let label = state.workspace_label(ws);
            if label == "Current" {
                format!("Workspace: {label}")
            } else {
                label
            }
        };
        let destination = app
            .workspace
            .as_deref()
            .map_or_else(|| "Current".into(), destination_label);
        let workspace = app.workspace.clone();
        rows.push(Row::Editor {
            app,
            close: Action::Close(selection.clone()),
            toggle: intent.clone().map(Action::Toggle),
            destination,
            choose: intent.clone().map(Action::Choose),
            manage: (!self.saving() && !state.read_only && !state.mac.locked)
                .then(|| Action::Manage(selection.clone())),
        });
        if let Some(intent) = intent
            && matches!(&self.chooser, Some(Chooser::Destination(i)) if *i == intent)
        {
            let mut choices = vec![(
                "Current".into(),
                workspace.is_none(),
                Action::Destination(intent.clone(), None),
            )];
            choices.extend(state.workspaces.iter().map(|ws| {
                (
                    destination_label(ws),
                    workspace.as_ref() == Some(ws),
                    Action::Destination(intent.clone(), Some(ws.clone())),
                )
            }));
            rows.push(Row::Choices(choices));
        }
        let message = if state.mac.settings_open {
            "Close Settings to edit here"
        } else if state.mac.platform_specific_rules.contains(&selection.token) {
            "Platform-specific rule. Edit in Settings."
        } else if let Some(sub) = submission {
            sub.message()
        } else if state.mac.rule_revision.is_none() {
            "Configuration unavailable. Edit in Settings."
        } else {
            "Shared across platforms"
        };
        rows.push(Row::Message(message.to_owned()));
    }

    fn commands(&self, rows: &mut Vec<Row>, state: &TrayMenuState, can_reset: bool) {
        let command = |action| {
            self.allowed(&action, state)
                .then(|| Action::Command(Box::new(action)))
        };
        let (title, symbol) = if state.enabled {
            ("Pause AeroGrid", "pause.circle")
        } else {
            ("Resume AeroGrid", "play.circle")
        };
        rows.push(Row::command(
            title,
            symbol,
            command(TrayAction::ToggleEnable),
        ));
        rows.push(Row::Command {
            title: "Settings…".into(),
            symbol: "gearshape".into(),
            shortcut: Some("⌘,".into()),
            action: command(TrayAction::EditConfig),
            expanded: None,
        });
        rows.push(Row::command(
            "Reload Config",
            "arrow.clockwise",
            command(TrayAction::ReloadConfig),
        ));
        rows.push(Row::disclosure(
            "More…",
            "ellipsis.circle",
            Action::More,
            self.more,
        ));
        if self.more {
            rows.push(Row::command(
                "App Rules…",
                "app.badge",
                command(TrayAction::OpenAppRules),
            ));
            rows.push(Row::command(
                "Recover Windows",
                "rectangle.on.rectangle",
                command(TrayAction::RecoverWindows),
            ));
            rows.push(Row::command(
                "Reset Accessibility Permission…",
                "accessibility",
                (can_reset && !state.mac.locked).then_some(Action::ResetAccessibility),
            ));
        }
        rows.push(Row::command(
            "Quit AeroGrid",
            "power",
            command(TrayAction::Quit),
        ));
    }
}

impl Row {
    fn command(title: &str, symbol: &str, action: Option<Action>) -> Self {
        Self::Command {
            title: title.into(),
            symbol: symbol.into(),
            shortcut: None,
            action,
            expanded: None,
        }
    }
    fn disclosure(title: &str, symbol: &str, action: Action, expanded: bool) -> Self {
        Self::Command {
            title: title.into(),
            symbol: symbol.into(),
            shortcut: None,
            action: Some(action),
            expanded: Some(expanded),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_platform::backend::TrayRuleFeedback;

    fn state(count: u64) -> TrayMenuState {
        let mut state = TrayMenuState {
            enabled: true,
            active_workspace: "G".into(),
            workspaces: vec!["G".into(), "7".into(), "2".into()],
            workspace_labels: [("7".into(), "Dev".into())].into(),
            ..Default::default()
        };
        state.mac.rule_revision = Some([1; 32]);
        state.mac.by_workspace.insert(
            "G".into(),
            (1..=count)
                .map(|token| TrayApp {
                    id: format!("app.{token}"),
                    name: format!("App {token}"),
                    pid: 123,
                    count: 2,
                    token,
                    floating: false,
                    workspace: Some("7".into()),
                })
                .collect(),
        );
        state
    }

    fn row(model: &Model, state: &TrayMenuState, matches: impl Fn(&Row) -> bool) -> Row {
        model
            .rows(state, None, false)
            .into_iter()
            .find(matches)
            .unwrap_or_else(|| panic!("missing row"))
    }

    fn workspace(model: &Model, state: &TrayMenuState) -> Row {
        row(model, state, |r| matches!(r, Row::Workspace { .. }))
    }

    fn editor(model: &Model, state: &TrayMenuState) -> Row {
        row(model, state, |r| matches!(r, Row::Editor { .. }))
    }

    fn select(model: &mut Model, state: &TrayMenuState, index: usize) {
        let Row::Workspace { apps, .. } = workspace(model, state) else {
            unreachable!()
        };
        let Some(action) = apps[index].2.clone() else {
            panic!("icon disabled")
        };
        assert_eq!(model.activate(action, state), Effect::Render);
    }

    fn toggle(model: &Model, state: &TrayMenuState) -> Action {
        let Row::Editor {
            toggle: Some(action),
            ..
        } = editor(model, state)
        else {
            panic!("toggle disabled")
        };
        action
    }

    fn submit(model: &mut Model, state: &TrayMenuState) -> TrayRuleEdit {
        let Effect::Submit(TrayAction::EditAppRule(edit)) =
            model.activate(toggle(model, state), state)
        else {
            panic!("not submitted")
        };
        edit
    }

    fn message(model: &Model, state: &TrayMenuState, text: &str) -> bool {
        model
            .rows(state, None, false)
            .iter()
            .any(|r| matches!(r, Row::Message(s) if s.contains(text)))
    }

    #[test]
    fn icons_only_select_and_workspace_switch_is_separate() {
        let state = state(2);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        select(&mut model, &state, 1);
        let Row::Workspace {
            active: true,
            apps,
            switch: Some(switch),
            ..
        } = workspace(&model, &state)
        else {
            panic!()
        };
        assert!(!apps[0].1 && apps[1].1);
        assert!(matches!(editor(&model, &state), Row::Editor { app, .. } if app.token == 2));
        select(&mut model, &state, 1);
        assert_eq!(model.escape(), Effect::Close);
        assert_eq!(
            model.activate(switch, &state),
            Effect::Dispatch(TrayAction::SwitchWorkspace("G".into()))
        );
    }

    #[test]
    fn chooser_uses_labels_but_sends_exact_destination_and_preserves_float() {
        let mut state = state(1);
        let Some(apps) = state.mac.by_workspace.get_mut("G") else {
            panic!()
        };
        apps[0].floating = true;
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let Row::Editor {
            choose: Some(open),
            destination,
            ..
        } = editor(&model, &state)
        else {
            panic!()
        };
        assert_eq!(destination, "[7] Dev");
        assert_eq!(model.activate(open.clone(), &state), Effect::Render);
        assert_eq!(model.escape(), Effect::Render);
        assert_eq!(model.activate(open, &state), Effect::Render);
        let Row::Choices(choices) = row(&model, &state, |r| matches!(r, Row::Choices(_))) else {
            panic!()
        };
        assert_eq!(choices[0].0, "Current");
        assert!(choices[2].1);
        assert_eq!(choices[2].0, "[7] Dev");
        let Effect::Submit(TrayAction::EditAppRule(edit)) =
            model.activate(choices[0].2.clone(), &state)
        else {
            panic!()
        };
        assert_eq!(edit.workspace, None);
        assert!(edit.floating);
        assert_eq!(model.escape(), Effect::Render);
        assert_eq!(model.escape(), Effect::Close);
    }

    #[test]
    fn workspace_named_current_is_distinct_from_no_destination() {
        let mut state = state(1);
        state.workspaces.push("Current".into());
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let Row::Editor {
            choose: Some(open), ..
        } = editor(&model, &state)
        else {
            panic!()
        };
        assert_eq!(model.activate(open, &state), Effect::Render);
        let Row::Choices(choices) = row(&model, &state, |r| matches!(r, Row::Choices(_))) else {
            panic!()
        };
        assert_eq!(choices[0].0, "Current");
        assert_eq!(choices[4].0, "Workspace: Current");
        let Effect::Submit(TrayAction::EditAppRule(edit)) =
            model.activate(choices[4].2.clone(), &state)
        else {
            panic!()
        };
        assert_eq!(edit.workspace.as_deref(), Some("Current"));
        assert!(
            matches!(editor(&model, &state), Row::Editor { destination, .. } if destination == choices[4].0)
        );
    }

    #[test]
    fn destination_must_still_exist_and_manage_only_opens_settings() {
        let mut state = state(1);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let Row::Editor {
            choose: Some(open),
            manage: Some(manage),
            ..
        } = editor(&model, &state)
        else {
            panic!()
        };
        assert_eq!(model.activate(open, &state), Effect::Render);
        let Row::Choices(choices) = row(&model, &state, |r| matches!(r, Row::Choices(_))) else {
            panic!()
        };
        state.workspaces.pop();
        assert_eq!(model.activate(choices[3].2.clone(), &state), Effect::Render);
        state.mac.settings_open = true;
        assert_eq!(
            model.activate(manage, &state),
            Effect::Dispatch(TrayAction::AppSettings(1))
        );
    }

    #[test]
    fn missing_and_replaced_apps_cannot_retarget_gestures() {
        for mutation in 0..4 {
            let mut state = state(1);
            let mut model = Model::default();
            select(&mut model, &state, 0);
            let old_toggle = toggle(&model, &state);
            let Some(apps) = state.mac.by_workspace.get_mut("G") else {
                panic!()
            };
            match mutation {
                0 => apps.clear(),
                1 => apps[0].id = "replacement".into(),
                2 => apps[0].token += 1,
                _ => {
                    state.workspaces.remove(0);
                }
            }
            model.reconcile(&state);
            assert_eq!(model.activate(old_toggle, &state), Effect::Render);
            assert_eq!(model.escape(), Effect::Close);
        }
        let mut state = state(1);
        let Some(apps) = state.mac.by_workspace.get_mut("G") else {
            panic!()
        };
        apps[0].id.clear();
        let Row::Workspace { apps, .. } = workspace(&Model::default(), &state) else {
            panic!()
        };
        assert!(apps[0].2.is_none());
    }

    #[test]
    fn empty_workspaces_expand_in_original_order_with_exact_actions() {
        let mut state = state(0);
        state.active_workspace = "7".into();
        let mut model = Model::default();
        assert!(
            !model
                .rows(&state, None, false)
                .iter()
                .any(|r| matches!(r, Row::Grid(_)))
        );
        let Row::Command {
            action: Some(open),
            expanded: Some(false),
            ..
        } = row(
            &model,
            &state,
            |r| matches!(r, Row::Command { title, .. } if title == "Empty Workspaces"),
        )
        else {
            panic!()
        };
        assert_eq!(model.activate(open, &state), Effect::Render);
        let Row::Grid(grid) = row(&model, &state, |r| matches!(r, Row::Grid(_))) else {
            panic!()
        };
        assert_eq!(
            grid.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(),
            ["G", "✓ [7] Dev", "2"]
        );
        let Some(switch) = grid[1].1.clone() else {
            panic!()
        };
        assert_eq!(
            model.activate(switch, &state),
            Effect::Dispatch(TrayAction::SwitchWorkspace("7".into()))
        );
        model.reset();
        assert!(
            !model
                .rows(&state, None, false)
                .iter()
                .any(|r| matches!(r, Row::Grid(_)))
        );
    }

    #[test]
    fn overflow_reaches_every_remaining_app() {
        let mut model = Model::default();
        assert!(
            matches!(workspace(&model, &state(4)), Row::Workspace { apps, overflow: None, .. } if apps.len() == 4)
        );
        let state = state(6);
        let Row::Workspace {
            apps,
            overflow: Some(open),
            ..
        } = workspace(&model, &state)
        else {
            panic!()
        };
        assert_eq!(apps.len(), 3);
        assert_eq!(model.activate(open, &state), Effect::Render);
        let Row::Choices(entries) = row(&model, &state, |r| matches!(r, Row::Choices(_))) else {
            panic!()
        };
        assert_eq!(entries.len(), 3);
        assert!(entries[2].0.contains("App 6"));
        assert_eq!(model.activate(entries[2].2.clone(), &state), Effect::Render);
        assert!(matches!(editor(&model, &state), Row::Editor { app, .. } if app.token == 6));
        assert!(
            matches!(workspace(&model, &state), Row::Workspace { apps, .. } if apps.iter().any(|(app, selected, _)| app.token == 6 && *selected))
        );
        assert_eq!(model.escape(), Effect::Render);
        assert_eq!(model.escape(), Effect::Close);
    }

    #[test]
    fn mode_warnings_and_read_only_recovery_safeguards() {
        let mut state = state(0);
        state.read_only = true;
        state.active_mode = Some("resize".into());
        state.wal_warning = Some("unavailable".into());
        state.login_item_warning = Some("Login warning".into());
        let mut model = Model::default();
        let rows = model.rows(&state, Some("Terminal"), false);
        let Row::Command {
            action: Some(exit), ..
        } = &rows[1]
        else {
            panic!()
        };
        assert_eq!(
            model.activate(exit.clone(), &state),
            Effect::Dispatch(TrayAction::ExitModeToMain)
        );
        assert!(matches!(&rows[2], Row::Message(w) if w.contains("Terminal")));
        assert!(message(&model, &state, "WAL warning: unavailable"));
        assert!(message(&model, &state, "Login warning"));
        let Row::Command {
            action: Some(more), ..
        } = row(
            &model,
            &state,
            |r| matches!(r, Row::Command { title, .. } if title == "More…"),
        )
        else {
            panic!()
        };
        assert_eq!(model.activate(more, &state), Effect::Render);
        for name in [
            "App Rules…",
            "Recover Windows",
            "Settings…",
            "Reload Config",
            "Reset Accessibility Permission…",
        ] {
            assert!(
                model.rows(&state, None, false).iter().any(
                    |r| matches!(r, Row::Command { title, action: None, .. } if title == name)
                )
            );
        }
        let reset = model
            .rows(&state, None, true)
            .into_iter()
            .find_map(|r| match r {
                Row::Command { title, action, .. } if title.starts_with("Reset Accessibility") => {
                    action
                }
                _ => None,
            });
        let Some(reset) = reset else { panic!() };
        assert_eq!(model.activate(reset, &state), Effect::ResetAccessibility);
    }

    #[test]
    fn rendered_toggle_cannot_target_a_new_generation_with_the_same_revision() {
        let mut state = state(1);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let old_toggle = toggle(&model, &state);
        state.mac.rule_generation += 1;
        assert_eq!(model.activate(old_toggle, &state), Effect::Render);
        let edit = submit(&mut model, &state);
        assert_eq!(edit.rule_generation, state.mac.rule_generation);
        assert_eq!(edit.request_id, 1);
    }

    #[test]
    fn platform_specific_rule_blocks_only_its_editor_and_keeps_settings_available() {
        let mut state = state(2);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let old_toggle = toggle(&model, &state);
        state.mac.platform_specific_rules.insert(1);
        model.reconcile(&state);
        assert!(matches!(
            editor(&model, &state),
            Row::Editor {
                toggle: None,
                choose: None,
                manage: Some(_),
                ..
            }
        ));
        assert!(message(
            &model,
            &state,
            "Platform-specific rule. Edit in Settings."
        ));
        assert_eq!(model.activate(old_toggle, &state), Effect::Render);
        select(&mut model, &state, 1);
        assert!(matches!(toggle(&model, &state), Action::Toggle(_)));
    }

    #[test]
    fn paused_edits_allowed_but_settings_revision_lock_and_read_only_block_writes() {
        let mut state = state(1);
        state.enabled = false;
        let mut model = Model::default();
        assert!(matches!(
            workspace(&model, &state),
            Row::Workspace { switch: None, .. }
        ));
        select(&mut model, &state, 0);
        let old_toggle = toggle(&model, &state);
        state.mac.settings_open = true;
        model.reconcile(&state);
        assert!(message(&model, &state, "Close Settings to edit here"));
        assert!(matches!(
            editor(&model, &state),
            Row::Editor {
                toggle: None,
                choose: None,
                manage: Some(_),
                ..
            }
        ));
        assert_eq!(model.activate(old_toggle.clone(), &state), Effect::Render);
        state.mac.settings_open = false;
        state.mac.rule_revision = Some([2; 32]);
        assert_eq!(model.activate(old_toggle, &state), Effect::Render);
        let fresh = toggle(&model, &state);
        state.mac.locked = true;
        assert_eq!(model.activate(fresh.clone(), &state), Effect::Render);
        state.mac.locked = false;
        state.read_only = true;
        assert_eq!(model.activate(fresh, &state), Effect::Render);
        state.read_only = false;
        select(&mut model, &state, 0);
        let edit = submit(&mut model, &state);
        assert_eq!(
            (edit.origin.as_str(), edit.token, edit.revision),
            ("G", 1, [2; 32])
        );
        assert!(edit.floating);
        assert_eq!(edit.workspace.as_deref(), Some("7"));
    }

    #[test]
    fn save_failure_reverts_and_blocks_until_reselection_ignoring_stale_feedback() {
        let mut state = state(1);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let edit = submit(&mut model, &state);
        for (token, request_id) in [(1, edit.request_id + 1), (2, edit.request_id)] {
            state.mac.rule_feedback = Some(TrayRuleFeedback {
                request_id,
                token,
                status: TrayRuleStatus::Saved,
            });
            model.reconcile(&state);
            assert!(message(&model, &state, "Saving"));
            assert!(matches!(
                editor(&model, &state),
                Row::Editor {
                    toggle: None,
                    manage: None,
                    ..
                }
            ));
        }
        state.mac.rule_feedback = Some(TrayRuleFeedback {
            request_id: edit.request_id,
            token: 1,
            status: TrayRuleStatus::Failed("Platform-specific rule. Edit in Settings.".into()),
        });
        model.reconcile(&state);
        model.timeout(edit.request_id);
        assert!(message(&model, &state, "Platform-specific rule"));
        assert!(
            matches!(editor(&model, &state), Row::Editor { app, toggle: None, choose: None, manage: Some(_), .. } if !app.floating)
        );
        select(&mut model, &state, 0);
        select(&mut model, &state, 0);
        let retry = submit(&mut model, &state);
        assert_ne!(retry.request_id, edit.request_id);
        model.timeout(edit.request_id);
        model.reconcile(&state);
        assert!(message(&model, &state, "Saving"));
        state.mac.rule_feedback = Some(TrayRuleFeedback {
            request_id: retry.request_id,
            token: 1,
            status: TrayRuleStatus::Saving,
        });
        model.reconcile(&state);
        model.timeout(retry.request_id);
        assert!(!message(&model, &state, "Saving"));
        assert!(message(&model, &state, "timed out"));
        assert!(
            matches!(editor(&model, &state), Row::Editor { app, toggle: None, manage: Some(_), .. } if !app.floating)
        );
        state.mac.rule_feedback = Some(TrayRuleFeedback {
            request_id: retry.request_id,
            token: retry.token,
            status: TrayRuleStatus::Unconfirmed,
        });
        model.reconcile(&state);
        assert!(message(&model, &state, "Saved, reload unconfirmed"));
        assert!(!message(&model, &state, "timed out"));
    }

    #[test]
    fn daemon_timeout_can_be_followed_by_a_persisted_write_while_closed() {
        let mut state = state(1);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let edit = submit(&mut model, &state);
        let receipt = |status| TrayRuleFeedback {
            request_id: edit.request_id,
            token: edit.token,
            status,
        };
        state.mac.rule_feedback = Some(receipt(TrayRuleStatus::TimedOut));
        model.reconcile(&state);
        model.reset();
        state.mac.rule_feedback = Some(receipt(TrayRuleStatus::Unconfirmed));
        model.reconcile(&state);
        select(&mut model, &state, 0);
        assert!(message(&model, &state, "Saved, reload unconfirmed"));
    }

    #[test]
    fn timeout_keeps_matching_late_terminal_feedback_across_dismissal() {
        for status in [
            TrayRuleStatus::Saved,
            TrayRuleStatus::Failed("Write rejected".into()),
            TrayRuleStatus::Unconfirmed,
        ] {
            let mut state = state(1);
            let mut model = Model::default();
            select(&mut model, &state, 0);
            let edit = submit(&mut model, &state);
            model.timeout(edit.request_id);
            model.reset();
            select(&mut model, &state, 0);
            assert!(matches!(
                editor(&model, &state),
                Row::Editor {
                    toggle: Some(_),
                    ..
                }
            ));
            for (request_id, token, reply) in [
                (edit.request_id, edit.token, TrayRuleStatus::Saving),
                (edit.request_id + 1, edit.token, TrayRuleStatus::Saved),
                (edit.request_id, edit.token + 1, TrayRuleStatus::Saved),
            ] {
                state.mac.rule_feedback = Some(TrayRuleFeedback {
                    request_id,
                    token,
                    status: reply,
                });
                model.reconcile(&state);
                assert!(message(&model, &state, "timed out"));
            }
            if status == TrayRuleStatus::Unconfirmed {
                state.mac.rule_revision = Some([2; 32]);
            }
            state.mac.rule_feedback = Some(TrayRuleFeedback {
                request_id: edit.request_id,
                token: edit.token,
                status: status.clone(),
            });
            model.reconcile(&state);
            model.timeout(edit.request_id);
            assert!(!message(&model, &state, "timed out"));
            match status {
                TrayRuleStatus::Saved => {
                    assert!(matches!(
                        editor(&model, &state),
                        Row::Editor {
                            toggle: Some(_),
                            ..
                        }
                    ));
                }
                TrayRuleStatus::Failed(reason) => assert!(message(&model, &state, &reason)),
                TrayRuleStatus::Unconfirmed => {
                    assert!(message(&model, &state, "Saved, reload unconfirmed"));
                }
                TrayRuleStatus::Saving | TrayRuleStatus::TimedOut => unreachable!(),
            }
        }
    }

    #[test]
    fn reopening_on_another_app_cannot_replace_saving_or_unconfirmed_feedback() {
        let mut state = state(2);
        let mut model = Model::default();
        select(&mut model, &state, 1);
        let other = toggle(&model, &state);
        select(&mut model, &state, 0);
        let edit = submit(&mut model, &state);
        for (status, text) in [
            (TrayRuleStatus::Saving, "Saving"),
            (TrayRuleStatus::Unconfirmed, "Saved, reload unconfirmed"),
        ] {
            state.mac.rule_feedback = Some(TrayRuleFeedback {
                request_id: edit.request_id,
                token: edit.token,
                status,
            });
            model.reconcile(&state);
            model.reset();
            select(&mut model, &state, 1);
            assert!(message(&model, &state, text));
            assert!(matches!(
                editor(&model, &state),
                Row::Editor {
                    toggle: None,
                    choose: None,
                    ..
                }
            ));
            assert_eq!(model.activate(other.clone(), &state), Effect::Render);
        }
        assert_eq!(
            model.activate(Action::Command(Box::new(TrayAction::ReloadConfig)), &state),
            Effect::Dispatch(TrayAction::ReloadConfig)
        );
    }

    #[test]
    fn reset_never_reuses_request_ids_or_confirms_an_unaccepted_save() {
        let mut state = state(1);
        let mut model = Model::default();
        select(&mut model, &state, 0);
        let first = submit(&mut model, &state);
        model.reset();
        assert!(message(&model, &state, "Saving"));
        state.mac.rule_feedback = Some(TrayRuleFeedback {
            request_id: first.request_id,
            token: 1,
            status: TrayRuleStatus::Unconfirmed,
        });
        model.reconcile(&state);
        assert!(message(&model, &state, "Saved, reload unconfirmed"));
        model.reset();
        model.reconcile(&state);
        assert!(message(&model, &state, "Saved, reload unconfirmed"));
        state.mac.rule_revision = Some([2; 32]);
        model.reconcile(&state);
        assert!(!message(&model, &state, "Saved, reload unconfirmed"));
        select(&mut model, &state, 0);
        let second = submit(&mut model, &state);
        assert_ne!(second.request_id, first.request_id);
        model.reconcile(&state);
        assert!(message(&model, &state, "Saving"));
        state.mac.rule_revision = Some([3; 32]);
        let Some(apps) = state.mac.by_workspace.get_mut("G") else {
            panic!()
        };
        apps[0].floating = true;
        state.mac.rule_feedback = Some(TrayRuleFeedback {
            request_id: second.request_id,
            token: 1,
            status: TrayRuleStatus::Saved,
        });
        model.reconcile(&state);
        assert!(
            matches!(editor(&model, &state), Row::Editor { app, toggle: Some(_), .. } if app.floating)
        );
        assert!(!message(&model, &state, "Saving"));
    }
}
