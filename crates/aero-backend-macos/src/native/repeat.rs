//! One active physical press, confined to the `AppKit` main thread.
//! Delayed work carries only an identity, never a pointer to Carbon or the engine.
use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aero_platform::{KeyModifiers, backend::RepeatPermit};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2_app_kit::NSEvent;
use objc2_core_graphics::{CGEventFlags, CGEventSource, CGEventSourceStateID};

use super::carbon::{CarbonHotkeyManager, HotkeyCallback};
use crate::keymap::CarbonHotkeySpec;

const MAX_HOLD: Duration = Duration::from_secs(30);

struct Hold {
    identity: Arc<()>,
    cookie: u32,
    spec: CarbonHotkeySpec,
    callback: HotkeyCallback,
    started: Instant,
    interval: Duration,
    pending: Option<RepeatPermit>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(permit) = self.pending.take() {
            permit.cancel();
        }
    }
}

thread_local! {
    static HELD: RefCell<Option<Hold>> = const { RefCell::new(None) };
}

pub(super) fn cancel() {
    HELD.with(|held| held.borrow_mut().take());
}

pub(super) fn release(cookie: u32) {
    HELD.with(|cell| {
        let mut held = cell.borrow_mut();
        if held.as_ref().is_some_and(|h| h.cookie == cookie) {
            held.take();
        }
    });
}

fn timing(delay: f64, interval: f64) -> Option<(Duration, Duration)> {
    let delay = Duration::try_from_secs_f64(delay).ok()?;
    let interval = Duration::try_from_secs_f64(interval).ok()?;
    if delay.is_zero() || interval.is_zero() || delay >= MAX_HOLD || interval >= MAX_HOLD {
        return None;
    }
    Some((delay, interval.max(Duration::from_millis(16))))
}

pub(super) fn press(cookie: u32, spec: &CarbonHotkeySpec, callback: &HotkeyCallback) {
    cancel();
    if !spec.repeatable || CarbonHotkeyManager::is_secure_input_enabled() {
        return;
    }
    let Some((delay, interval)) = timing(NSEvent::keyRepeatDelay(), NSEvent::keyRepeatInterval())
    else {
        return;
    };
    let identity = Arc::new(());
    HELD.with(|cell| {
        cell.replace(Some(Hold {
            identity: Arc::clone(&identity),
            cookie,
            spec: spec.clone(),
            callback: Arc::clone(callback),
            started: Instant::now(),
            interval,
            pending: None,
        }))
    });
    schedule(identity, delay);
}

fn schedule(identity: Arc<()>, delay: Duration) {
    let when = DispatchTime::NOW.time(i64::try_from(delay.as_nanos()).unwrap_or(i64::MAX));
    if DispatchQueue::main()
        .after(when, move || {
            if std::panic::catch_unwind(|| tick(&identity)).is_err() {
                cancel();
            }
        })
        .is_err()
    {
        cancel();
    }
}

fn modifiers(flags: CGEventFlags) -> KeyModifiers {
    let mut mods = KeyModifiers::empty();
    for (flag, key) in [
        (CGEventFlags::MaskShift, KeyModifiers::SHIFT),
        (CGEventFlags::MaskControl, KeyModifiers::CTRL),
        (CGEventFlags::MaskAlternate, KeyModifiers::ALT),
        (CGEventFlags::MaskCommand, KeyModifiers::SUPER),
    ] {
        mods.set(key, flags.contains(flag));
    }
    mods
}

fn tick(identity: &Arc<()>) {
    let Some((key, expected)) = HELD.with(|cell| {
        let held = cell.borrow();
        let h = held
            .as_ref()
            .filter(|h| Arc::ptr_eq(&h.identity, identity))?;
        Some((
            u16::try_from(h.spec.virtual_keycode).ok()?,
            h.spec.modifiers,
        ))
    }) else {
        return;
    };
    // Only check the key that Carbon already delivered. No keyboard event tap.
    let state = CGEventSourceStateID::CombinedSessionState;
    let pressed = !CarbonHotkeyManager::is_secure_input_enabled()
        && modifiers(CGEventSource::flags_state(state)) == expected
        && CGEventSource::key_state(state, key);
    let Some((callback, spec, interval, permit)) = HELD.with(|cell| {
        let mut held = cell.borrow_mut();
        let h = held
            .as_mut()
            .filter(|h| Arc::ptr_eq(&h.identity, identity))?;
        if !pressed || h.started.elapsed() >= MAX_HOLD {
            held.take();
            return None;
        }
        let permit = RepeatPermit::default();
        if let Some(old) = h.pending.replace(permit.clone()) {
            old.cancel();
        }
        Some((Arc::clone(&h.callback), h.spec.clone(), h.interval, permit))
    }) else {
        return;
    };
    callback(&spec, Some(permit));
    schedule(Arc::clone(identity), interval);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_release_supersession_and_stale_timer() {
        let hold = |cookie, permit| Hold {
            identity: Arc::new(()),
            cookie,
            started: Instant::now(),
            callback: Arc::new(|_, _| panic!("stale tick dispatched")),
            interval: Duration::from_millis(40),
            pending: Some(permit),
            spec: CarbonHotkeySpec {
                binding_id: 1,
                keymap_gen: 1,
                mode: "main".to_owned(),
                registration: None,
                repeatable: true,
                raw_notation: "alt-r".to_owned(),
                modifiers: KeyModifiers::ALT,
                virtual_keycode: 15,
                carbon_modifiers: crate::keymap::CARBON_OPTION_KEY,
            },
        };
        let old = RepeatPermit::default();
        let first = hold(7, old.clone());
        let stale = Arc::clone(&first.identity);
        HELD.with(|cell| cell.replace(Some(first)));
        let next = RepeatPermit::default();
        HELD.with(|cell| cell.replace(Some(hold(8, next.clone()))));
        assert!(!old.claim());
        release(7);
        tick(&stale);
        assert!(HELD.with(|cell| cell.borrow().as_ref().is_some_and(|h| h.cookie == 8)));
        release(8);
        assert!(!next.claim());
        let pending = RepeatPermit::default();
        HELD.with(|cell| cell.replace(Some(hold(8, pending.clone()))));
        cancel();
        assert!(!pending.claim());
        assert!(HELD.with(|cell| cell.borrow().is_none()));
    }

    #[test]
    fn repeat_settings_and_modifiers_fail_closed() {
        for invalid in [0.0, -0.1, f64::NAN, f64::INFINITY, 500.0] {
            assert!(timing(invalid, 0.05).is_none());
            assert!(timing(0.5, invalid).is_none());
        }
        assert_eq!(
            timing(0.5, 0.001),
            Some((Duration::from_millis(500), Duration::from_millis(16)))
        );
        let chord = CGEventFlags::MaskShift | CGEventFlags::MaskAlternate;
        assert_eq!(modifiers(chord), KeyModifiers::SHIFT | KeyModifiers::ALT);
        assert_ne!(
            modifiers(chord),
            modifiers(chord | CGEventFlags::MaskCommand)
        );
        assert_ne!(modifiers(chord), modifiers(CGEventFlags::MaskShift));
    }
}
