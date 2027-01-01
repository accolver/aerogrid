# macOS menu bar popover implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement approved #345 full AppKit popover. **Architecture:** native Rust objc2 views, local-only typed gestures, guarded off-Brain persistence. **Stack:** existing AppKit, aero-platform, aero-daemon, toml_edit, Settings.

Base e4d517e. Integration branch feat/macos-popover. Leave unrelated changes in main untouched. Review against docs/superpowers/specs/2026-12-31-macos-menu-popover-design.md. For each lane write regression tests first, verify red, implement, run focused tests + cargo xtask check, inspect and commit only assigned files. No nested agents. Do not install from lane branches.

- [ ] Sequential: adversarial design review; document boundaries in TDD §4; shared platform types and AppKit features. Confirm skipped serialization and crate dependency checks.
- [ ] Parallel A (rules): extract rule transformations to daemon and reuse from Settings; implement guarded save. Verify profile and callback preservation using real config files.
- [ ] Parallel B (host): serialize editor sessions and bounded gestures; Brain validates token, workspace, revision, state and acknowledges hash after reload. Test rejected, stale and successful actions.
- [ ] Parallel C (model): native tray/popover/model.rs presentation state, actions, hit targets and tests. No AppKit calls.
- [ ] Parallel D (views): native tray/popover/view.rs render AppKit controls matching reference, light/dark, scrolling and accessibility.
- [ ] Parallel E (controller): native tray.rs and tray/popover.rs lifecycle, targets, keyboard, callbacks and integration with status button, secure input and teardown.
- [ ] Sequential: integrate A/B, C/D/E; run real configuration tests, build, verify warnings, binary, SAST and workspace tests. Independent review of each path and whole branch; fix substantive findings.
- [ ] Sequential: stage inside-out signed release; local smoke, install with rollback bundle; verify interaction/persistence with isolated config and report exact limitations. Never change user rules for testing. Roll back by gracefully quitting and restoring prior signed bundle.

## Contracts

`aero_platform::backend` exports `TrayRuleEdit { request_id: u64, token: u64, origin: String, revision: [u8;32], floating: bool, workspace: Option<String> }`, `TrayRuleFeedback { request_id:u64, token:u64, status:TrayRuleStatus }`, `TrayRuleStatus::{Saving, Saved, Unconfirmed, Failed(String)}`. `TrayAction::EditAppRule(TrayRuleEdit)` skipped by serde. `MacTrayDetails` adds `rule_revision: Option<[u8;32]>`, `rule_feedback: Option<TrayRuleFeedback>`, `settings_open: bool`, `locked: bool`. No wire changes. Only the local editor generates a typed gesture; source identity is daemon-resolved. No PID, app ID, path, TOML or shell input in gestures.

A exports `crate::app_rules::save_inline(path:Option<&std::path::Path>, explicit:bool, native_tabs:bool, id:&str, edit:&aero_platform::backend::TrayRuleEdit, permit:impl FnOnce()->bool) -> Result<[u8;32], String>` from daemon. B calls this off Brain, compares returned hash to accepted revision, reports errors. A owns daemon lib.rs, config_file.rs (add guarded persist checking permit under lock before replace), app_rules.rs and its submodules, daemon Cargo.toml, Cargo.lock and Settings changes. B owns daemon desktop.rs and brain/* only. Use bounded queues; no callbacks under locks. Revision = same blake3 raw TOML digest as daemon. Don't persist if expected source changed.

C/D/E contract in `tray/popover/`. Controller declares `mod model; mod view;`. Use `pub(super)` or `pub(in crate::native::tray)` visibility as necessary. `model::Model: Default` and `model::Action: Clone + Debug`. Model owns expansion, selected token and pending intent, not AppKit state. `model.reconcile(&TrayMenuState)` on updates, `model.activate(action:Action, state:&TrayMenuState) -> Effect`, `model.escape() -> Effect`, `model.reset()` on close. `Effect::{Render, Close, Dispatch(TrayAction), Submit(TrayAction), ResetAccessibility}`: Dispatch closes, Submit stays open. `model.rows(state:&TrayMenuState,secure:Option<&str>,can_reset:bool)->Vec<Row>` where `Row` variants listed below. Controller handles timeout if Submit is lost: call `model.timeout(request_id:u64)` after 5s then re-render; stale timeout ignored. All native UI lives on main. Controller passes an unretained target that it guarantees alive until controls detached. Actions mapped by positive tags, no stale index reuse across renders.

`view::render(mtm:objc2::MainThreadMarker, rows:&[model::Row], target:&objc2::runtime::AnyObject, selector:objc2::runtime::Sel, first_tag:isize, max_height:f64) -> (objc2::rc::Retained<objc2_app_kit::NSView>,Vec<model::Action>)`. Root view frame defines popover size. Native buttons send `selector` with sender (NSControl with tag = first_tag + zero-based index into returned list). Controller saves/restores scroll via `view::scroll_offset(root:&NSView)->f64` and `view::restore_scroll(root:&NSView, offset:f64)`. View responsible for making editor visible. Render SF Symbols by name for command rows. E also owns native/app.rs for callback borrow/queued focus suppression. Controller handles dismissals. No submenus required; choices inline.

`model::Row` (owned fields; `TrayApp` from aero_platform::backend, all actions model::Action):
```rust
pub enum Row {
 Header { enabled: bool },
 Divider,
 Message(String),
 Workspace { label:String, active:bool, switch:Option<Action>, apps:Vec<(TrayApp,bool,Option<Action>)>, overflow:Option<Action> }, // bool means selected. max 4 icons; reserve room for overflow.
 Editor { app:TrayApp, close:Action, toggle:Option<Action>, destination:String, choose:Option<Action>, manage:Option<Action> }, // app.floating drives switch
 Choices(Vec<(String,bool,Action)>), // label, selected, action; vertical
 Grid(Vec<(String,Option<Action>)>), // 5 per row
 Command { title:String, symbol:String, shortcut:Option<String>, action:Option<Action>, expanded:Option<bool> },
}
```

Use exact paths `crates/aero-backend-macos/src/native/tray/popover/{model,view}.rs`. For independent compilation parent supplies temporary lane-only scaffolds where needed. Do not commit placeholders. Use separate target dirs when running concurrently. Coordinator owns root Cargo.toml changes and resolves lockfile.
