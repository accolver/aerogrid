#![allow(unsafe_code)]

//! Main-Thread-only Carbon global hotkey manager (`TDD.md §7.1, §7.3.4`, `H3`).
//!
//! Allocates a unique monotonic `hotkey_cookie: u32` per registered hotkey so queued Carbon
//! callbacks from superseded modes are dropped deterministically (`H3`, `H7`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use crate::keymap::CarbonHotkeySpec;
use crate::native::ffi::{
    CallNextEventHandler, EVENT_NOT_HANDLED_ERR, EventHandlerCallRef, EventHandlerRef,
    EventHotKeyID, EventHotKeyRef, EventRef, EventTypeSpec, GetApplicationEventTarget,
    GetEventParameter, InstallEventHandler, IsSecureEventInputEnabled, K_EVENT_CLASS_KEYBOARD,
    K_EVENT_HOT_KEY_PRESSED, K_EVENT_PARAM_DIRECT_OBJECT, OSStatus, RegisterEventHotKey,
    RemoveEventHandler, TYPE_EVENT_HOT_KEY_ID, UnregisterEventHotKey,
};

const HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"AGRD");

pub(crate) type HotkeyCallback = Arc<dyn Fn(u32, u64) + Send + Sync>;

struct ActiveHotKey {
    hk_ref: EventHotKeyRef,
    binding_id: u32,
    keymap_gen: u64,
}

/// Shared lookup table accessed strictly on the macOS Main Thread (both `replace_hotkeys` and
/// Carbon's `carbon_hotkey_handler` execute on the Main Thread run loop).
struct CarbonHandlerContext {
    on_hotkey: HotkeyCallback,
    by_cookie: HashMap<u32, ActiveHotKey>,
}

/// Main-Thread-confined Carbon hotkey registration state (`H3`).
pub(crate) struct CarbonHotkeyManager {
    handler_ref: EventHandlerRef,
    ctx_ptr: *mut CarbonHandlerContext,
    next_cookie: u32,
}

impl CarbonHotkeyManager {
    /// Installs the Carbon `kEventHotKeyPressed` handler on the application event target.
    ///
    /// Must be called strictly on the macOS OS Main Thread.
    pub(crate) fn install(on_hotkey: HotkeyCallback) -> Result<Self, OSStatus> {
        let ctx = Box::new(CarbonHandlerContext {
            on_hotkey,
            by_cookie: HashMap::new(),
        });
        let ctx_ptr = Box::into_raw(ctx);
        let event_type = EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_PRESSED,
        };
        let mut handler_ref: EventHandlerRef = std::ptr::null_mut();
        // SAFETY: Called on Main Thread; `ctx_ptr` remains alive until `shutdown()` removes the
        // Carbon event handler via `RemoveEventHandler` before reclaiming `ctx_ptr`.
        let status = unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                carbon_hotkey_handler,
                1,
                &raw const event_type,
                ctx_ptr.cast::<c_void>(),
                &raw mut handler_ref,
            )
        };
        if status != 0 || handler_ref.is_null() {
            // SAFETY: Handler was never installed; reclaim `ctx_ptr` immediately.
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            return Err(status);
        }
        Ok(Self {
            handler_ref,
            ctx_ptr,
            next_cookie: 1,
        })
    }

    /// Unregisters all previous Carbon hotkeys BEFORE clearing state, then registers `specs` with
    /// fresh monotonic cookies (`TDD.md §7.3.4`, `H3`). Returns failed `(spec, OSStatus)` pairs.
    pub(crate) fn replace_hotkeys(
        &mut self,
        specs: &[CarbonHotkeySpec],
    ) -> Vec<(CarbonHotkeySpec, OSStatus)> {
        if self.ctx_ptr.is_null() {
            return Vec::new();
        }
        // SAFETY: `CarbonHotkeyManager` and `carbon_hotkey_handler` execute strictly on the macOS
        // Main Thread, so no concurrent access to `*self.ctx_ptr` can occur during this method.
        let ctx = unsafe { &mut *self.ctx_ptr };

        // Unregister-before-clear (`TDD.md §7.3.4`).
        for active in ctx.by_cookie.values() {
            if !active.hk_ref.is_null() {
                // SAFETY: `active.hk_ref` was obtained from a successful `RegisterEventHotKey`.
                unsafe {
                    let _ = UnregisterEventHotKey(active.hk_ref);
                }
            }
        }
        ctx.by_cookie.clear();

        let mut failures = Vec::new();
        // SAFETY: `GetApplicationEventTarget` is safe to query on the Main Thread.
        let target = unsafe { GetApplicationEventTarget() };
        for spec in specs {
            let cookie = self.next_cookie;
            self.next_cookie = self.next_cookie.wrapping_add(1).max(1);
            let hk_id = EventHotKeyID {
                signature: HOTKEY_SIGNATURE,
                id: cookie,
            };
            let mut hk_ref: EventHotKeyRef = std::ptr::null_mut();
            // SAFETY: Registers a hotkey with the Main-Thread application event target.
            let status = unsafe {
                RegisterEventHotKey(
                    spec.virtual_keycode,
                    spec.carbon_modifiers,
                    hk_id,
                    target,
                    0,
                    &raw mut hk_ref,
                )
            };
            if status == 0 && !hk_ref.is_null() {
                ctx.by_cookie.insert(
                    cookie,
                    ActiveHotKey {
                        hk_ref,
                        binding_id: spec.binding_id,
                        keymap_gen: spec.keymap_gen,
                    },
                );
            } else {
                failures.push((spec.clone(), status));
            }
        }
        failures
    }

    /// Queries Carbon's `IsSecureEventInputEnabled()` (`TDD.md §7.3.4`).
    #[must_use]
    pub fn is_secure_input_enabled() -> bool {
        // SAFETY: Read-only Carbon query returning a `Boolean` (`u8`).
        unsafe { IsSecureEventInputEnabled() != 0 }
    }

    /// Unregisters all hotkeys, removes the Carbon handler, and frees context memory (`H3`).
    pub(crate) fn shutdown(&mut self) {
        if !self.ctx_ptr.is_null() {
            let _ = self.replace_hotkeys(&[]);
        }
        if !self.handler_ref.is_null() {
            // SAFETY: Removing handler on Main Thread guarantees Carbon will never invoke
            // `carbon_hotkey_handler` again before `ctx_ptr` is freed below.
            unsafe {
                let _ = RemoveEventHandler(self.handler_ref);
            }
            self.handler_ref = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            // SAFETY: Handler is removed; reclaim unique ownership of `ctx_ptr`.
            unsafe {
                drop(Box::from_raw(self.ctx_ptr));
            }
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

impl Drop for CarbonHotkeyManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Carbon `kEventHotKeyPressed` FFI trampoline (`AGENTS.md §5.1`: catches all panics).
///
/// # Safety
/// Invoked by Carbon Event Manager on the Main Thread with `user_data` pointing to a live
/// `CarbonHandlerContext` while `handler_ref` is installed.
unsafe extern "C" fn carbon_hotkey_handler(
    next_handler: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> OSStatus {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if event.is_null() || user_data.is_null() {
            return EVENT_NOT_HANDLED_ERR;
        }
        let mut hk_id = EventHotKeyID {
            signature: 0,
            id: 0,
        };
        let mut actual_size: usize = 0;
        // SAFETY: Reads `EventHotKeyID` parameter from the Carbon event into aligned stack storage.
        let status = unsafe {
            GetEventParameter(
                event,
                K_EVENT_PARAM_DIRECT_OBJECT,
                TYPE_EVENT_HOT_KEY_ID,
                std::ptr::null_mut(),
                std::mem::size_of::<EventHotKeyID>(),
                &raw mut actual_size,
                (&raw mut hk_id).cast::<c_void>(),
            )
        };
        if status != 0
            || actual_size != std::mem::size_of::<EventHotKeyID>()
            || hk_id.signature != HOTKEY_SIGNATURE
        {
            // SAFETY: Pass unrecognized events to the next Carbon handler in the chain.
            return unsafe { CallNextEventHandler(next_handler, event) };
        }
        // Copy callback + binding metadata and drop `&CarbonHandlerContext` BEFORE invoking user
        // code so no shared reference is held across callback execution (`L1`).
        let matched = {
            // SAFETY: `user_data` is valid for the lifetime of the installed handler on Main Thread.
            let ctx = unsafe { &*user_data.cast::<CarbonHandlerContext>() };
            ctx.by_cookie.get(&hk_id.id).map(|active| {
                (
                    Arc::clone(&ctx.on_hotkey),
                    active.binding_id,
                    active.keymap_gen,
                )
            })
        };
        if let Some((on_hotkey, binding_id, keymap_gen)) = matched {
            on_hotkey(binding_id, keymap_gen);
            return 0;
        }
        // Dropped stale cookie from superseded mode (`H3`, `H7`).
        0
    }));
    result.unwrap_or(EVENT_NOT_HANDLED_ERR)
}
