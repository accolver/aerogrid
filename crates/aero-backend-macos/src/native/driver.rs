//! Live macOS [`MacOsSystemDriver`] backed by Per-PID `CFRunLoop` workers, GCD Main Queue
//! async hops, and parallel crash-recovery AX routines (`TDD.md §7`, `C1`, `C3`, `H1`, `M3`).
//!
//! Zero `unsafe` code is needed here: all raw FFI is isolated inside `ffi.rs`, `carbon.rs`,
//! `ax.rs`, `worker.rs`, and `app.rs`.

use std::sync::Arc;
use std::time::Duration;

use aero_platform::{
    NativeWindowStateOp, PlatformError, PlatformWindowHandle, Point, RecoveryEntry, Rect,
    RestoreSummary, Size, TrayMenuState, VolumeOp,
};
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};

use crate::engine::{
    DiscoveredMacOsWindow, HotkeyReplaceDoneCb, MacOsDiscoveryOutcome, MacOsEngine,
    MacOsSystemDriver, PidDrainSchedule, VolumeAdjustDoneCb,
};
use crate::eui::AxCallResult;
use crate::keymap::CarbonHotkeySpec;
use crate::native::audio::{CoreAudioVolumeController, adjust_default_output_volume_sync};
use crate::native::ax::{
    cg_query_pointer_position, cg_warp_pointer, cg_window_layer_snapshot,
    is_left_mouse_button_down, recover_macos_entries_parallel,
};
use crate::native::ffi::process_start_time_us;
use crate::native::login_item::{LoginItemManager, set_login_item_sync};
use crate::native::worker::{
    PidWorkerEngineCallbacks, PidWorkerPool, tls_ax_close_window, tls_ax_dump_debug,
    tls_ax_fetch_title, tls_ax_get_eui, tls_ax_get_frame, tls_ax_raise_and_make_main,
    tls_ax_set_eui, tls_ax_set_native_window_state, tls_ax_set_position, tls_ax_set_size,
};
use crate::recovery::MacOsRecoveryMonitor;
use crate::tabs::ObservedTabWindow;

/// Callback invoked to replace Carbon hotkeys asynchronously on the macOS Main Queue (`C3`).
pub(crate) type ReplaceHotkeysAsyncFn =
    Arc<dyn Fn(Vec<CarbonHotkeySpec>, HotkeyReplaceDoneCb) + Send + Sync>;

/// Callback invoked to trigger a Main-Queue display + running-apps full refresh (`M3`).
pub(crate) type FullRefreshAsyncFn = Arc<dyn Fn(u64) + Send + Sync>;

/// Callback invoked to reconcile `NSEventMask::MouseMoved` FFM global monitor on Main Thread (`C6`).
pub(crate) type FfmMonitorToggleFn = Arc<dyn Fn(bool) + Send + Sync>;

/// Callback invoked to update the Main-Thread `NSStatusBar` tray snapshot (`C3`).
pub(crate) type TrayUpdateFn = Arc<dyn Fn(TrayMenuState) + Send + Sync>;

/// Callback invoked to trigger a debounced Main-Thread Secure Event Input probe (`C4`).
pub(crate) type SecureInputProbeFn = Arc<dyn Fn() + Send + Sync>;

/// Live macOS system driver plugging `objc2` / Carbon / `AXUIElement` / `CoreGraphics` /
/// `CoreAudio` / `SMAppService` into [`MacOsEngine`].
pub struct LiveMacOsDriver {
    pool: Arc<PidWorkerPool>,
    macos_version: Option<(u32, u32)>,
    replace_hotkeys_async: ReplaceHotkeysAsyncFn,
    full_refresh_async: FullRefreshAsyncFn,
    volume: CoreAudioVolumeController,
    login_item: LoginItemManager,
    toggle_ffm_monitor: FfmMonitorToggleFn,
    update_tray: TrayUpdateFn,
    probe_secure_input: SecureInputProbeFn,
}

impl std::fmt::Debug for LiveMacOsDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveMacOsDriver")
            .field("pool", &self.pool)
            .field("macos_version", &self.macos_version)
            .field("volume", &self.volume)
            .field("login_item", &self.login_item)
            .finish_non_exhaustive()
    }
}

impl LiveMacOsDriver {
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        pool: Arc<PidWorkerPool>,
        macos_version: Option<(u32, u32)>,
        replace_hotkeys_async: ReplaceHotkeysAsyncFn,
        full_refresh_async: FullRefreshAsyncFn,
        volume: CoreAudioVolumeController,
        login_item: LoginItemManager,
        toggle_ffm_monitor: FfmMonitorToggleFn,
        update_tray: TrayUpdateFn,
        probe_secure_input: SecureInputProbeFn,
    ) -> Self {
        Self {
            pool,
            macos_version,
            replace_hotkeys_async,
            full_refresh_async,
            volume,
            login_item,
            toggle_ffm_monitor,
            update_tray,
            probe_secure_input,
        }
    }
}

impl PidWorkerEngineCallbacks for MacOsEngine<LiveMacOsDriver> {
    fn drain_pid_worker(&self, pid: u32) {
        MacOsEngine::drain_pid_worker(self, pid);
    }

    fn sweep_pid_eui_restore(&self, pid: u32, force: bool) -> Option<Duration> {
        MacOsEngine::sweep_pid_eui_restore(self, pid, force)
    }

    fn on_window_discovered_detailed_if_alive(
        &self,
        win: DiscoveredMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> MacOsDiscoveryOutcome {
        MacOsEngine::on_window_discovered_detailed_if_alive(self, win, is_alive)
    }

    fn register_deferred_window_on_worker_if_alive(
        &self,
        win: DiscoveredMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> bool {
        MacOsEngine::register_deferred_window_on_worker_if_alive(self, win, is_alive)
    }

    fn on_app_terminated(&self, pid: u32) {
        MacOsEngine::on_app_terminated(self, pid);
    }

    fn is_window_tracked(&self, handle: PlatformWindowHandle) -> bool {
        MacOsEngine::is_window_tracked(self, handle)
    }

    fn on_window_destroyed(&self, pid: u32, handle: PlatformWindowHandle) {
        MacOsEngine::on_window_destroyed(self, pid, handle);
    }

    fn on_main_window_changed(
        &self,
        pid: u32,
        curr_windows: &[ObservedTabWindow],
        active_main_wid: Option<u32>,
    ) -> bool {
        MacOsEngine::on_main_window_changed_with_active(self, pid, curr_windows, active_main_wid)
    }

    fn on_native_focus_changed(
        &self,
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
    ) -> bool {
        MacOsEngine::on_native_focus_changed(self, handle, explicit_user_click)
    }

    fn on_window_geometry_observed(
        &self,
        handle: PlatformWindowHandle,
        rect: Rect,
        left_mouse_down: bool,
    ) {
        MacOsEngine::on_window_geometry_observed(self, handle, rect, left_mouse_down);
    }

    fn on_window_title_changed(&self, handle: PlatformWindowHandle, title: String) {
        MacOsEngine::on_window_title_changed(self, handle, title);
    }

    fn on_window_state_changed(
        &self,
        handle: PlatformWindowHandle,
        is_native_fullscreen: Option<bool>,
        is_minimized: Option<bool>,
    ) {
        MacOsEngine::on_window_state_changed(self, handle, is_native_fullscreen, is_minimized);
    }

    fn on_app_hidden_state_changed(&self, pid: u32, is_app_hidden: bool) {
        MacOsEngine::on_app_hidden_state_changed(self, pid, is_app_hidden);
    }
}

impl MacOsSystemDriver for LiveMacOsDriver {
    fn is_left_mouse_button_down(&self) -> bool {
        is_left_mouse_button_down()
    }

    fn cg_window_layer_snapshot(&self) -> Vec<(u32, i32)> {
        cg_window_layer_snapshot()
    }

    fn macos_version(&self) -> Option<(u32, u32)> {
        self.macos_version
    }

    fn replace_carbon_hotkeys(&self, _specs: &[CarbonHotkeySpec]) -> Vec<(CarbonHotkeySpec, i32)> {
        // Live path always goes through `replace_carbon_hotkeys_async` (zero `exec_sync`, `C3`).
        Vec::new()
    }

    fn replace_carbon_hotkeys_async(
        &self,
        specs: Vec<CarbonHotkeySpec>,
        on_done: HotkeyReplaceDoneCb,
    ) {
        (self.replace_hotkeys_async)(specs, on_done);
    }

    fn ax_get_enhanced_user_interface(&self, pid: u32) -> AxCallResult<bool> {
        tls_ax_get_eui(pid)
    }

    fn ax_set_enhanced_user_interface(&self, pid: u32, enabled: bool) -> AxCallResult<()> {
        tls_ax_set_eui(pid, enabled)
    }

    fn ax_set_window_size(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        size: Size,
    ) -> AxCallResult<()> {
        tls_ax_set_size(pid, handle, size)
    }

    fn ax_set_window_position(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        origin: Point,
    ) -> AxCallResult<()> {
        tls_ax_set_position(pid, handle, origin)
    }

    fn ax_get_window_frame(&self, pid: u32, handle: PlatformWindowHandle) -> AxCallResult<Rect> {
        tls_ax_get_frame(pid, handle)
    }

    fn ax_raise_and_make_main(&self, pid: u32, handle: PlatformWindowHandle) -> AxCallResult<()> {
        tls_ax_raise_and_make_main(pid, handle)
    }

    fn ax_close_window(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    ) -> AxCallResult<bool> {
        let (res, should_quit) = tls_ax_close_window(pid, handle, quit_if_last);
        if should_quit {
            if let Ok(pid_i32) = libc::pid_t::try_from(pid) {
                DispatchQueue::main().exec_async(move || {
                    if let Some(app) =
                        NSRunningApplication::runningApplicationWithProcessIdentifier(pid_i32)
                    {
                        let _ = app.terminate();
                    }
                });
            }
        }
        res
    }

    fn ax_fetch_window_title(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
    ) -> AxCallResult<Option<String>> {
        tls_ax_fetch_title(pid, handle)
    }

    fn ax_dump_window_debug_info(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
    ) -> AxCallResult<String> {
        tls_ax_dump_debug(pid, handle)
    }

    fn minimized(&self, pid: u32, handle: PlatformWindowHandle) -> Option<bool> {
        super::worker::tls_minimized(pid, handle)
    }
    fn manager_minimize(&self, pid: u32, handle: PlatformWindowHandle, desired: bool) -> bool {
        super::worker::tls_manager_minimize(pid, handle, desired)
    }
    fn ax_set_native_window_state(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) -> AxCallResult<(bool, bool)> {
        tls_ax_set_native_window_state(pid, handle, op)
    }

    fn unhide_app_on_main_thread_async(&self, pid: u32) {
        let Ok(pid_i32) = libc::pid_t::try_from(pid) else {
            return;
        };
        DispatchQueue::main().exec_async(move || {
            if let Some(app) =
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid_i32)
            {
                let _ = app.unhide();
            }
        });
    }

    fn ax_unsubscribe_window(&self, pid: u32, handle: PlatformWindowHandle) {
        if let Ok(wid) = u32::try_from(handle.0) {
            self.pool.unsubscribe_window(pid, wid);
        }
    }

    fn ax_subscribe_window(&self, pid: u32, handle: PlatformWindowHandle) {
        if let Ok(wid) = u32::try_from(handle.0) {
            self.pool.subscribe_window(pid, wid);
        }
    }

    fn activate_app_on_main_thread(
        &self,
        _pid: u32,
        _focus_gen: u64,
        _still_current: Box<dyn FnOnce() -> bool + Send>,
    ) -> bool {
        // Live path always uses `activate_app_on_main_thread_async` (zero `exec_sync`, `C3`).
        false
    }

    fn activate_app_on_main_thread_async(
        &self,
        pid: u32,
        _focus_gen: u64,
        still_current: Box<dyn FnOnce() -> bool + Send>,
        on_done: Box<dyn FnOnce(bool) + Send>,
    ) {
        let Ok(pid_i32) = libc::pid_t::try_from(pid) else {
            on_done(false);
            return;
        };
        // Asynchronous GCD Main-Queue hop with Check 3 (`still_current()`) evaluated immediately
        // before `activateWithOptions` (`C3`, `H7`).
        DispatchQueue::main().exec_async(move || {
            let activated = if still_current() {
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid_i32).is_some_and(
                    |app| {
                        #[allow(deprecated)]
                        app.activateWithOptions(
                            NSApplicationActivationOptions::ActivateIgnoringOtherApps,
                        )
                    },
                )
            } else {
                false
            };
            on_done(activated);
        });
    }

    fn warp_pointer(&self, point: Point) {
        cg_warp_pointer(point);
    }

    fn query_pointer_position(&self) -> Result<Point, PlatformError> {
        cg_query_pointer_position()
    }

    fn query_pointer_position_async(
        &self,
        on_done: Box<dyn FnOnce(Result<Point, PlatformError>) + Send>,
    ) {
        // Offload `CGEventCreate(NULL)` onto GCD global concurrent queue (zero thread churn, `C3`, `M4`).
        let q = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::UserInitiated,
        ));
        q.exec_async(move || {
            on_done(cg_query_pointer_position());
        });
    }

    fn adjust_volume(&self, op: VolumeOp) -> Result<(Option<u8>, Option<bool>), PlatformError> {
        adjust_default_output_volume_sync(op)
    }

    fn adjust_volume_async(&self, op: VolumeOp, on_done: VolumeAdjustDoneCb) {
        self.volume.adjust_async(op, on_done);
    }

    fn set_login_item(&self, enabled: bool) -> Result<bool, PlatformError> {
        set_login_item_sync(enabled)
    }

    fn set_login_item_async(
        &self,
        enabled: bool,
        on_done: Box<dyn FnOnce(Result<bool, PlatformError>) + Send>,
    ) {
        self.login_item.set_enabled_async(enabled, on_done);
    }

    fn on_focus_follows_mouse_changed(&self, enabled: bool) {
        (self.toggle_ffm_monitor)(enabled);
    }

    fn update_tray_state(&self, state: TrayMenuState) {
        (self.update_tray)(state);
    }

    fn on_ax_focused_window_changed(&self) {
        (self.probe_secure_input)();
    }

    fn process_start_time_us(&self, pid: u32) -> Option<u64> {
        process_start_time_us(pid)
    }

    fn schedule_pid_drain(&self, pid: u32) -> PidDrainSchedule {
        if self.pool.schedule_drain(pid) {
            PidDrainSchedule::AsyncScheduled
        } else {
            // Never fall back to inline Brain/Tokio execution on live macOS (`H7`).
            PidDrainSchedule::DroppedUnavailable
        }
    }

    fn arm_pid_eui_restore_timer(&self, pid: u32) {
        self.pool.arm_eui_timer(pid);
    }

    fn schedule_stage0_flush(&self, windows: Vec<DiscoveredMacOsWindow>) -> bool {
        for win in windows {
            let _ = self.pool.schedule_deferred_registration(win);
        }
        true
    }

    fn request_full_refresh_async(&self, epoch: u64) -> bool {
        (self.full_refresh_async)(epoch);
        true
    }

    fn restore_windows_blocking_override(
        &self,
        entries: &[RecoveryEntry],
        monitors: &[MacOsRecoveryMonitor],
        timeout: Duration,
    ) -> Option<RestoreSummary> {
        let outcome = recover_macos_entries_parallel(entries, monitors, timeout);
        Some(outcome.to_restore_summary())
    }
}
