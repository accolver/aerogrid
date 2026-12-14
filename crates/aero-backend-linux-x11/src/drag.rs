//! Pure `_NET_WM_MOVERESIZE` drag geometry & button validation helpers (`TDD.md §8.2`, `C4`).

use aero_platform::{Point, Rect};
use x11rb::protocol::xproto::KeyButMask;

/// Minimum width/height enforced during X11 `_NET_WM_MOVERESIZE` drags (`TDD.md §8.2`).
pub const MIN_DRAG_EXTENT_PX: i32 = 50;

/// Validated EWMH `_NET_WM_MOVERESIZE` pointer drag direction (`0..=8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveResizeDirection {
    SizeTopLeft,
    SizeTop,
    SizeTopRight,
    SizeRight,
    SizeBottomRight,
    SizeBottom,
    SizeBottomLeft,
    SizeLeft,
    Move,
}

/// Parsed EWMH `_NET_WM_MOVERESIZE` client-message action (`data[2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveResizeAction {
    Start(MoveResizeDirection),
    Cancel,
    Ignore,
}

/// Parses EWMH `_NET_WM_MOVERESIZE` direction integer (`data[2]`).
///
/// Accepts `0..=8` (pointer move/resize) and `11` (`_NET_WM_MOVERESIZE_CANCEL`).
/// Ignores keyboard-initiated (`9`, `10`) and unknown values (`>= 12`).
#[must_use]
pub const fn parse_moveresize_direction(raw: u32) -> MoveResizeAction {
    match raw {
        0 => MoveResizeAction::Start(MoveResizeDirection::SizeTopLeft),
        1 => MoveResizeAction::Start(MoveResizeDirection::SizeTop),
        2 => MoveResizeAction::Start(MoveResizeDirection::SizeTopRight),
        3 => MoveResizeAction::Start(MoveResizeDirection::SizeRight),
        4 => MoveResizeAction::Start(MoveResizeDirection::SizeBottomRight),
        5 => MoveResizeAction::Start(MoveResizeDirection::SizeBottom),
        6 => MoveResizeAction::Start(MoveResizeDirection::SizeBottomLeft),
        7 => MoveResizeAction::Start(MoveResizeDirection::SizeLeft),
        8 => MoveResizeAction::Start(MoveResizeDirection::Move),
        11 => MoveResizeAction::Cancel,
        _ => MoveResizeAction::Ignore,
    }
}

/// Resolves the initiating mouse button (`1..=5`) and its X11 `KeyButMask` bit against the live
/// pointer button mask returned by `query_pointer(root)` (`C4`).
///
/// Returns `None` if `raw_button > 5` or if the initiating button is already released (preventing
/// permanently stuck active pointer grabs when a client sends a late `_NET_WM_MOVERESIZE`).
#[must_use]
pub fn resolve_initiating_button(raw_button: u32, live_pointer_mask: u16) -> Option<(u8, u16)> {
    let b1 = u16::from(KeyButMask::BUTTON1);
    let b2 = u16::from(KeyButMask::BUTTON2);
    let b3 = u16::from(KeyButMask::BUTTON3);
    let b4 = u16::from(KeyButMask::BUTTON4);
    let b5 = u16::from(KeyButMask::BUTTON5);

    match raw_button {
        0 => {
            // Per EWMH spec, `button == 0` means unspecified; accept only if a primary mouse button
            // (`1..=3`) is currently held, and lock onto that exact button for `ButtonRelease`.
            if (live_pointer_mask & b1) != 0 {
                Some((1, b1))
            } else if (live_pointer_mask & b2) != 0 {
                Some((2, b2))
            } else if (live_pointer_mask & b3) != 0 {
                Some((3, b3))
            } else {
                None
            }
        }
        1 if (live_pointer_mask & b1) != 0 => Some((1, b1)),
        2 if (live_pointer_mask & b2) != 0 => Some((2, b2)),
        3 if (live_pointer_mask & b3) != 0 => Some((3, b3)),
        4 if (live_pointer_mask & b4) != 0 => Some((4, b4)),
        5 if (live_pointer_mask & b5) != 0 => Some((5, b5)),
        _ => None,
    }
}

/// Computes the next visible rectangle for an active `_NET_WM_MOVERESIZE` drag (`C4`).
///
/// Performs all arithmetic in `i64` and clamps `width >= 50` / `height >= 50` **before**
/// computing `new_x = start_right - new_w` / `new_y = start_bottom - new_h` so dragging left/top
/// edges past the opposite side never pushes the window off its anchored opposite edge.
#[must_use]
pub fn compute_moveresize_rect(
    direction: MoveResizeDirection,
    start_visible: Rect,
    start_pointer: Point,
    cur_pointer: Point,
) -> Rect {
    let dx = i64::from(cur_pointer.x) - i64::from(start_pointer.x);
    let dy = i64::from(cur_pointer.y) - i64::from(start_pointer.y);
    let sx = i64::from(start_visible.x);
    let sy = i64::from(start_visible.y);
    let sw = i64::from(start_visible.width).max(1);
    let sh = i64::from(start_visible.height).max(1);
    let start_right = sx + sw;
    let start_bottom = sy + sh;
    let min_ext = i64::from(MIN_DRAG_EXTENT_PX);

    if direction == MoveResizeDirection::Move {
        return Rect::new(
            clamp_i32(sx + dx),
            clamp_i32(sy + dy),
            clamp_i32(sw),
            clamp_i32(sh),
        );
    }

    let (new_x, new_w) = match direction {
        MoveResizeDirection::SizeTopLeft
        | MoveResizeDirection::SizeLeft
        | MoveResizeDirection::SizeBottomLeft => {
            let w = (sw - dx).max(min_ext);
            (start_right - w, w)
        }
        MoveResizeDirection::SizeTopRight
        | MoveResizeDirection::SizeRight
        | MoveResizeDirection::SizeBottomRight => (sx, (sw + dx).max(min_ext)),
        MoveResizeDirection::SizeTop | MoveResizeDirection::SizeBottom => (sx, sw),
        MoveResizeDirection::Move => unreachable!(),
    };

    let (new_y, new_h) = match direction {
        MoveResizeDirection::SizeTopLeft
        | MoveResizeDirection::SizeTop
        | MoveResizeDirection::SizeTopRight => {
            let h = (sh - dy).max(min_ext);
            (start_bottom - h, h)
        }
        MoveResizeDirection::SizeBottomLeft
        | MoveResizeDirection::SizeBottom
        | MoveResizeDirection::SizeBottomRight => (sy, (sh + dy).max(min_ext)),
        MoveResizeDirection::SizeLeft | MoveResizeDirection::SizeRight => (sy, sh),
        MoveResizeDirection::Move => unreachable!(),
    };

    Rect::new(
        clamp_i32(new_x),
        clamp_i32(new_y),
        clamp_i32(new_w),
        clamp_i32(new_h),
    )
}

fn clamp_i32(v: i64) -> i32 {
    i32::try_from(v.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_ewmh_moveresize_directions_and_rejects_keyboard_or_unknown() {
        assert_eq!(
            parse_moveresize_direction(0),
            MoveResizeAction::Start(MoveResizeDirection::SizeTopLeft)
        );
        assert_eq!(
            parse_moveresize_direction(1),
            MoveResizeAction::Start(MoveResizeDirection::SizeTop)
        );
        assert_eq!(
            parse_moveresize_direction(2),
            MoveResizeAction::Start(MoveResizeDirection::SizeTopRight)
        );
        assert_eq!(
            parse_moveresize_direction(3),
            MoveResizeAction::Start(MoveResizeDirection::SizeRight)
        );
        assert_eq!(
            parse_moveresize_direction(4),
            MoveResizeAction::Start(MoveResizeDirection::SizeBottomRight)
        );
        assert_eq!(
            parse_moveresize_direction(5),
            MoveResizeAction::Start(MoveResizeDirection::SizeBottom)
        );
        assert_eq!(
            parse_moveresize_direction(6),
            MoveResizeAction::Start(MoveResizeDirection::SizeBottomLeft)
        );
        assert_eq!(
            parse_moveresize_direction(7),
            MoveResizeAction::Start(MoveResizeDirection::SizeLeft)
        );
        assert_eq!(
            parse_moveresize_direction(8),
            MoveResizeAction::Start(MoveResizeDirection::Move)
        );
        assert_eq!(parse_moveresize_direction(9), MoveResizeAction::Ignore);
        assert_eq!(parse_moveresize_direction(10), MoveResizeAction::Ignore);
        assert_eq!(parse_moveresize_direction(11), MoveResizeAction::Cancel);
        assert_eq!(parse_moveresize_direction(99), MoveResizeAction::Ignore);
    }

    #[test]
    fn initiating_button_requires_live_pressed_mask() {
        let b1 = u16::from(KeyButMask::BUTTON1);
        let b3 = u16::from(KeyButMask::BUTTON3);
        assert_eq!(resolve_initiating_button(1, b1), Some((1, b1)));
        assert_eq!(resolve_initiating_button(1, 0), None);
        assert_eq!(resolve_initiating_button(1, b3), None);
        assert_eq!(resolve_initiating_button(0, b3), Some((3, b3)));
        assert_eq!(resolve_initiating_button(0, 0), None);
        assert_eq!(resolve_initiating_button(6, b1), None);
    }

    #[test]
    fn move_and_all_eight_resize_directions_compute_exact_visible_rects() {
        let start = Rect::new(100, 200, 400, 300);
        let p0 = Point::new(300, 350);

        assert_eq!(
            compute_moveresize_rect(MoveResizeDirection::Move, start, p0, Point::new(350, 310)),
            Rect::new(150, 160, 400, 300)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeRight,
                start,
                p0,
                Point::new(380, 400)
            ),
            Rect::new(100, 200, 480, 300)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeBottom,
                start,
                p0,
                Point::new(380, 410)
            ),
            Rect::new(100, 200, 400, 360)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeLeft,
                start,
                p0,
                Point::new(260, 350)
            ),
            Rect::new(60, 200, 440, 300)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeTop,
                start,
                p0,
                Point::new(300, 310)
            ),
            Rect::new(100, 160, 400, 340)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeTopLeft,
                start,
                p0,
                Point::new(340, 390)
            ),
            Rect::new(140, 240, 360, 260)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeTopRight,
                start,
                p0,
                Point::new(340, 390)
            ),
            Rect::new(100, 240, 440, 260)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeBottomLeft,
                start,
                p0,
                Point::new(340, 390)
            ),
            Rect::new(140, 200, 360, 340)
        );
        assert_eq!(
            compute_moveresize_rect(
                MoveResizeDirection::SizeBottomRight,
                start,
                p0,
                Point::new(340, 390)
            ),
            Rect::new(100, 200, 440, 340)
        );
    }

    #[test]
    fn left_and_top_clamping_preserves_anchored_right_and_bottom_edges() {
        let start = Rect::new(100, 200, 400, 300); // right=500, bottom=500
        let p0 = Point::new(100, 200);
        // Drag top-left far past bottom-right (+1000, +1000): must clamp to 50x50 anchored at (450, 450)!
        let clamped = compute_moveresize_rect(
            MoveResizeDirection::SizeTopLeft,
            start,
            p0,
            Point::new(1100, 1200),
        );
        assert_eq!(clamped, Rect::new(450, 450, 50, 50));
        assert_eq!(clamped.right(), start.right());
        assert_eq!(clamped.bottom(), start.bottom());

        // Drag bottom-right far past top-left (-1000, -1000): must clamp to 50x50 anchored at (100, 200)!
        let clamped_br = compute_moveresize_rect(
            MoveResizeDirection::SizeBottomRight,
            start,
            Point::new(500, 500),
            Point::new(-500, -500),
        );
        assert_eq!(clamped_br, Rect::new(100, 200, 50, 50));
    }
}
