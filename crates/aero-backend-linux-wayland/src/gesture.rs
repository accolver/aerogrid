use aero_platform::{PlatformEvent, PlatformWindowHandle, Rect, SimInstant};

const MAX_ID: u64 = (1 << 53) - 1;

/// One compositor grab at a time. IDs never escape the authenticated stream.
#[derive(Default)]
pub(crate) struct Gestures {
    through: u64,
    active: Option<(PlatformWindowHandle, Option<u64>)>,
}

impl Gestures {
    pub fn reconcile(&mut self) {
        self.active = None;
    }

    pub fn start(
        &mut self,
        handle: PlatformWindowHandle,
        id: Option<u64>,
        alt_move_start: Option<Rect>,
        at: SimInstant,
        mut emit: impl FnMut(PlatformEvent),
    ) {
        match id {
            Some(n) if n > self.through && n <= MAX_ID => self.through = n,
            None if self.through == 0 => {}
            _ => return,
        }
        if self.active.replace((handle, id)).is_some() {
            emit(PlatformEvent::BridgeDragCancelled { at });
        }
        emit(PlatformEvent::UserDragStarted {
            handle,
            alt_move_start,
            at,
        });
    }

    // Fence reordered events even before KWin can resolve the UUID. Do not
    // lose the matching end of an earlier grab that is still being manipulated.
    pub fn fence(&mut self, id: Option<u64>) {
        if let Some(n @ 1..=MAX_ID) = id {
            self.through = self.through.max(n);
        }
    }

    pub fn finish(&mut self, handle: PlatformWindowHandle, id: Option<u64>) -> bool {
        self.fence(id);
        if self.active == Some((handle, id)) {
            self.active = None;
            return true;
        }
        false
    }
}
