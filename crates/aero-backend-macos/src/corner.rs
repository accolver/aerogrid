//! macOS display normalization, `tiling_height_inset = 1`, Dock-aware `OptimalHideCorner`,
//! and upstream corner-parking geometry (`TDD.md §7.3.4`, `MacWindow.swift`, `refresh.swift`).

use aero_platform::{CoordSpace, MonitorInfo, Point, Rect, Size};

/// Upstream macOS Zoom bundle ID requiring `0px` corner offset (`#527`, `MacWindow.swift:162,167`).
pub const ZOOM_BUNDLE_ID: &str = "us.zoom.xos";

/// Raw `AppKit`/CoreGraphics display descriptor fed by the macOS driver into [`normalize_macos_monitors`].
#[derive(Debug, Clone, PartialEq)]
pub struct RawMacOsDisplay {
    /// Stable `CGDirectDisplayID` formatted as string (never array index, `M1`).
    pub cg_display_id: u32,
    pub name: String,
    /// Full display frame in `AppKit` bottom-left coordinates (`f64` logical points).
    pub appkit_frame: AppKitRect,
    /// Usable visible frame excluding menu bar & Dock in `AppKit` bottom-left coordinates (`f64`).
    pub appkit_visible_frame: AppKitRect,
    pub backing_scale_factor: f64,
}

/// Floating-point `AppKit` bottom-left-origin rectangle (`NSRect` / `CGRect`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppKitRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl AppKitRect {
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Preferred offscreen hide corner for a macOS monitor (`TDD.md §7.3.4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptimalHideCorner {
    BottomLeft,
    BottomRight,
}

/// Edge where the macOS Dock is pinned when autohide is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockEdge {
    Left,
    Right,
    Bottom,
}

/// Expands a display's `appkit_visible_frame` back to `appkit_frame` along `autohide_dock_edge`.
///
/// When macOS Dock autohide is enabled, Mission Control temporarily reveals the Dock and shrinks
/// `NSScreen.visibleFrame` on that edge. Expanding only that edge preserves the top menu bar/notch
/// and avoids leaving a Dock-sized gap after Mission Control closes.
pub fn expand_autohide_dock_inset(
    display: &mut RawMacOsDisplay,
    autohide_dock_edge: Option<DockEdge>,
) {
    let Some(edge) = autohide_dock_edge else {
        return;
    };
    let frame = display.appkit_frame;
    let vis = &mut display.appkit_visible_frame;
    match edge {
        DockEdge::Left => {
            if vis.x > frame.x {
                let vis_right = (vis.x + vis.width.max(0.0)).min(frame.x + frame.width.max(0.0));
                vis.x = frame.x;
                vis.width = (vis_right - frame.x).max(0.0);
            }
        }
        DockEdge::Right => {
            let frame_right = frame.x + frame.width.max(0.0);
            let vis_right = vis.x + vis.width.max(0.0);
            if vis_right < frame_right {
                vis.width = (frame_right - vis.x).max(0.0);
            }
        }
        DockEdge::Bottom => {
            if vis.y > frame.y {
                let vis_top = (vis.y + vis.height.max(0.0)).min(frame.y + frame.height.max(0.0));
                vis.y = frame.y;
                vis.height = (vis_top - frame.y).max(0.0);
            }
        }
    }
}

/// Result of [`compute_optimal_hide_corner`] including multi-monitor warning metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptimalHideCornerResult {
    pub corner: OptimalHideCorner,
    /// `true` iff BOTH bottom corners collide with adjacent displays (e.g. 3-monitor T-layout).
    /// Dock edges never trigger this warning (`H1`).
    pub all_corners_blocked: bool,
    pub bottom_left_monitor_score: u32,
    pub bottom_right_monitor_score: u32,
}

/// Converts a bottom-left `AppKit` `NSRect` into top-left CoreGraphics/AX coordinates using the
/// primary monitor's height (`withYAxisFlipped.swift`), rounding edges post-flip so `.5`-pt menu
/// bars never overflow `work_area.bottom() > rect.bottom()` (`M1`, `M3`).
#[must_use]
pub fn appkit_rect_to_top_left(appkit: AppKitRect, primary_height: f64) -> Rect {
    let left = round_f64_to_i32(appkit.x);
    let right = round_f64_to_i32(appkit.x + appkit.width.max(0.0));
    let top = round_f64_to_i32(primary_height - (appkit.y + appkit.height.max(0.0)));
    let bottom = round_f64_to_i32(primary_height - appkit.y);
    Rect::new(
        left,
        top,
        right.saturating_sub(left).max(0),
        bottom.saturating_sub(top).max(0),
    )
}

/// Normalizes raw macOS displays into canonical `MonitorInfo` sorted left-to-right, top-to-bottom
/// (`(rect.x, rect.y, id)`), identifying the primary monitor strictly by `origin == (0, 0)` (falling
/// back to index `0` during transient display reconfiguration) with `CoordSpace::Logical` and
/// `tiling_height_inset = 1` (`TDD.md §7.3.4`, `M1`).
#[must_use]
pub fn normalize_macos_monitors(raw: &[RawMacOsDisplay]) -> Vec<MonitorInfo> {
    if raw.is_empty() {
        return Vec::new();
    }

    let primary_idx = raw
        .iter()
        .position(|d| d.appkit_frame.x == 0.0 && d.appkit_frame.y == 0.0)
        .unwrap_or(0);
    let primary_height = raw[primary_idx].appkit_frame.height;

    let mut monitors: Vec<MonitorInfo> = raw
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let rect = appkit_rect_to_top_left(d.appkit_frame, primary_height);
            let work_area = appkit_rect_to_top_left(d.appkit_visible_frame, primary_height);
            let scale = if d.backing_scale_factor.is_finite() && d.backing_scale_factor > 0.0 {
                d.backing_scale_factor
            } else {
                1.0
            };
            MonitorInfo {
                id: format!("cg-display-{}", d.cg_display_id),
                name: d.name.clone(),
                is_primary: idx == primary_idx,
                rect,
                work_area,
                coord_space: CoordSpace::Logical,
                scale_factor: scale,
                appkit_screen_index: u32::try_from(idx + 1)
                    .ok()
                    .and_then(std::num::NonZeroU32::new),
                tiling_height_inset: 1,
            }
        })
        .collect();

    monitors.sort_by(|a, b| {
        a.rect
            .x
            .cmp(&b.rect.x)
            .then_with(|| a.rect.y.cmp(&b.rect.y))
            .then_with(|| a.id.cmp(&b.id))
    });
    monitors
}

/// Computes the optimal offscreen hide corner for `monitors[monitor_idx]` (`refresh.swift:166-188`,
/// `TDD.md §7.3.4`, `H1`).
///
/// Compares `(monitor_collision_score, side_dock_penalty)` lexicographically so an adjacent
/// display strictly outweighs a side-pinned Dock, a bottom-pinned Dock stays neutral (`0` on both
/// corners), and ties break to [`OptimalHideCorner::BottomRight`] matching upstream `<`.
#[must_use]
pub fn compute_optimal_hide_corner(
    monitor_idx: usize,
    monitors: &[MonitorInfo],
) -> OptimalHideCornerResult {
    const DIAGONAL_WEIGHT: u32 = 10;
    let Some(monitor) = monitors.get(monitor_idx) else {
        return OptimalHideCornerResult {
            corner: OptimalHideCorner::BottomRight,
            all_corners_blocked: false,
            bottom_left_monitor_score: 0,
            bottom_right_monitor_score: 0,
        };
    };

    let x_off = (monitor.rect.width / 10).max(1);
    let y_off = (monitor.rect.height / 10).max(1);

    let left_edge_x = monitor.rect.x;
    let right_edge_x = monitor.rect.right();
    let bot_y = monitor.rect.bottom();

    // Upstream 3 exterior probe points per corner (`refresh.swift:170-177`).
    let right_probe_1 = Point::new(right_edge_x.saturating_add(2), bot_y.saturating_sub(y_off));
    let right_probe_2 = Point::new(right_edge_x.saturating_sub(x_off), bot_y.saturating_add(2));
    let right_probe_3 = Point::new(right_edge_x.saturating_add(2), bot_y.saturating_add(2));

    let left_probe_1 = Point::new(left_edge_x.saturating_sub(2), bot_y.saturating_sub(y_off));
    let left_probe_2 = Point::new(left_edge_x.saturating_add(x_off), bot_y.saturating_add(2));
    let left_probe_3 = Point::new(left_edge_x.saturating_sub(2), bot_y.saturating_add(2));

    let mut left_collision_score: u32 = 0;
    let mut right_collision_score: u32 = 0;
    for (idx, other) in monitors.iter().enumerate() {
        if idx == monitor_idx {
            continue;
        }
        left_collision_score = left_collision_score
            .saturating_add(u32::from(other.rect.contains_point(left_probe_1)))
            .saturating_add(u32::from(other.rect.contains_point(left_probe_2)))
            .saturating_add(
                DIAGONAL_WEIGHT.saturating_mul(u32::from(other.rect.contains_point(left_probe_3))),
            );
        right_collision_score = right_collision_score
            .saturating_add(u32::from(other.rect.contains_point(right_probe_1)))
            .saturating_add(u32::from(other.rect.contains_point(right_probe_2)))
            .saturating_add(
                DIAGONAL_WEIGHT.saturating_mul(u32::from(other.rect.contains_point(right_probe_3))),
            );
    }

    // Side-pinned Dock tie-breaker (`visibleRect` inset > 2px on left or right only; bottom Dock
    // affects both corners equally and stays 0 on both sides, `H1`).
    let left_inset = monitor.work_area.x.saturating_sub(monitor.rect.x);
    let right_inset = monitor
        .rect
        .right()
        .saturating_sub(monitor.work_area.right());
    let left_dock_penalty = u32::from(left_inset > 2);
    let right_dock_penalty = u32::from(right_inset > 2);

    let corner = if (left_collision_score, left_dock_penalty)
        < (right_collision_score, right_dock_penalty)
    {
        OptimalHideCorner::BottomLeft
    } else {
        OptimalHideCorner::BottomRight
    };

    OptimalHideCornerResult {
        corner,
        all_corners_blocked: left_collision_score > 0 && right_collision_score > 0,
        bottom_left_monitor_score: left_collision_score,
        bottom_right_monitor_score: right_collision_score,
    }
}

/// Computes the exact macOS corner-park anchor point matching upstream `MacWindow.swift:158-172`
/// (`C2`).
///
/// - Normal apps leave a 1px anchor inside `work_area` so macOS `WindowServer` does not reject or
///   snap the window back onscreen.
/// - `us.zoom.xos` (`#527`) uses a `0px` offset instead of `1px` so macOS does not jump Zoom
///   offscreen.
/// - If `corner == BottomLeft` and `window_size.width <= 0`, falls through to `BottomRight`
///   matching upstream `guard let s = ... else { fallthrough }`.
#[must_use]
pub fn compute_park_position(
    corner: OptimalHideCorner,
    work_area: Rect,
    window_size: Size,
    app_id: &str,
) -> Point {
    let is_zoom = app_id == ZOOM_BUNDLE_ID;
    match corner {
        OptimalHideCorner::BottomLeft if window_size.width > 0 => {
            if is_zoom {
                Point::new(
                    work_area.x.saturating_sub(window_size.width),
                    work_area.bottom(),
                )
            } else {
                Point::new(
                    work_area
                        .x
                        .saturating_sub(window_size.width)
                        .saturating_add(1),
                    work_area.bottom().saturating_sub(1),
                )
            }
        }
        OptimalHideCorner::BottomLeft | OptimalHideCorner::BottomRight => {
            if is_zoom {
                Point::new(work_area.right(), work_area.bottom())
            } else {
                Point::new(
                    work_area.right().saturating_sub(1),
                    work_area.bottom().saturating_sub(1),
                )
            }
        }
    }
}

/// Corner planner using a one-point fallback for unknown title-bar height (`C3`).
#[must_use]
pub fn plan_macos_corner_park_position(
    monitor: &MonitorInfo,
    all_monitors: &[MonitorInfo],
    window_size: Size,
    app_id: &str,
) -> Point {
    plan_with_inset(monitor, all_monitors, window_size, app_id, 1, false)
}

/// Only an exterior horizontal edge preserves one exposed column if `AppKit`
/// later adjusts the vertical position. Reject side Docks and mirrored layouts.
pub(crate) fn resized_park(
    screens: &[MonitorInfo],
    builtin: u32,
    restore: Rect,
    inset: i32,
) -> Option<Rect> {
    if builtin == 0 || screens.len() < 2 {
        return None;
    }
    let mut matches = screens
        .iter()
        .filter(|m| crate::audio_math::parse_macos_monitor_cg_id(&m.id) == Some(builtin));
    let laptop = matches.next()?;
    let r = laptop.rect;
    let a = laptop.work_area;
    if matches.next().is_some()
        || r.contains_rect(restore)
        || !r.contains_rect(a)
        || screens.iter().any(|m| {
            m.id != laptop.id
                && m.rect.x < r.right()
                && m.rect.right() > r.x
                && m.rect.y < r.bottom()
                && m.rect.bottom() > r.y
        })
    {
        return None;
    }
    let width = restore.width.min(1200).min(a.width);
    let height = restore.height.min(800).min(a.height);
    if width <= 1
        || height <= inset
        || a.height <= inset
        || (width, height) == (restore.width, restore.height)
    {
        return None;
    }
    let x = if a.x == r.x && screens.iter().all(|s| s.rect.x >= r.x) {
        r.x.checked_sub(width - 1)?
    } else if a.right() == r.right() && screens.iter().all(|s| s.rect.right() <= r.right()) {
        r.right().checked_sub(1)?
    } else {
        return None;
    };
    Some(Rect::new(x, a.bottom().checked_sub(inset)?, width, height))
}

fn preferred_corner(monitor: &MonitorInfo, all_monitors: &[MonitorInfo]) -> OptimalHideCorner {
    all_monitors
        .iter()
        .position(|m| m.id == monitor.id)
        .or_else(|| all_monitors.iter().position(|m| m.rect == monitor.rect))
        .map_or(OptimalHideCorner::BottomRight, |idx| {
            compute_optimal_hide_corner(idx, all_monitors).corner
        })
}

pub(crate) fn plan_with_inset(
    monitor: &MonitorInfo,
    all_monitors: &[MonitorInfo],
    window_size: Size,
    app_id: &str,
    inset: i32,
    park_shrank: bool,
) -> Point {
    let preferred = preferred_corner(monitor, all_monitors);
    let zoom = app_id == ZOOM_BUNDLE_ID;
    let anchor = |screen: &MonitorInfo, corner| {
        let area = screen.work_area;
        let mut point = compute_park_position(corner, area, window_size, app_id);
        if !zoom {
            point.y = area.bottom().saturating_sub(inset).max(area.y);
        }
        point
    };
    let initial = anchor(monitor, preferred);
    if all_monitors.len() < 2 || window_size.width <= 0 || window_size.height <= 0 {
        return initial;
    }
    // Probe points can miss a short overlap. Check the final title-bar-adjusted
    // frame. Even a single extra column on a lower screen can cause AppKit to
    // relocate the window and invalidate the recorded recovery position.
    let spill = |screen: &MonitorInfo, point: Point| {
        let frame = Rect::new(point.x, point.y, window_size.width, window_size.height);
        all_monitors.iter().fold(0_i64, |total, other| {
            let r = other.rect;
            let allowed = i32::from(!zoom && r == screen.rect);
            let width = frame
                .right()
                .min(r.right())
                .saturating_sub(frame.x.max(r.x));
            let height = frame
                .bottom()
                .min(r.bottom())
                .saturating_sub(frame.y.max(r.y));
            let excess = i64::from(width.saturating_sub(allowed).max(0)) * i64::from(height.max(0));
            total.saturating_add(excess)
        })
    };
    let min_x = all_monitors.iter().map(|m| m.rect.x).min();
    let max_x = all_monitors.iter().map(|m| m.rect.right()).max();
    if spill(monitor, initial) == 0 {
        // A disconnected middle display may replay its parked frames on
        // reconnect, even after recovery exits. A clear far-right anchor
        // also survives a width clamp without changing the journaled x.
        let interior = Some(monitor.rect.x) != min_x && Some(monitor.rect.right()) != max_x;
        let oversized = window_size.width > monitor.work_area.width
            || window_size.height > monitor.work_area.height;
        if !zoom && (interior || oversized) {
            if let Some(point) = all_monitors
                .iter()
                .filter(|m| {
                    Some(m.work_area.right()) == max_x
                        && (oversized
                            || park_shrank
                            || (window_size.height <= m.work_area.height
                                && window_size.width <= m.work_area.width))
                })
                .map(|m| (m, anchor(m, OptimalHideCorner::BottomRight)))
                .filter(|(m, p)| spill(m, *p) == 0)
                .map(|(_, p)| p)
                .min_by_key(|p| (p.y.abs_diff(initial.y), p.y))
            {
                return point;
            }
        }
        return initial;
    }
    // A shorter destination can shrink the frame. Keep ordinary windows
    // on the source display when only its upper edge has clearance.
    if !zoom && window_size.height <= monitor.work_area.height {
        let alternate = match preferred {
            OptimalHideCorner::BottomRight => OptimalHideCorner::BottomLeft,
            OptimalHideCorner::BottomLeft => OptimalHideCorner::BottomRight,
        };
        let other = anchor(monitor, alternate);
        if spill(monitor, other) == 0 {
            return other;
        }
        for corner in [preferred, alternate] {
            let candidate = Point::new(anchor(monitor, corner).x, monitor.work_area.y);
            if spill(monitor, candidate) == 0 {
                return candidate;
            }
        }
    }
    // Prefer the source screen, then an outside edge (less susceptible
    // to a late change in window size), then the nearest anchor. If every
    // corner is obstructed, minimize exposed area with a stable tie break.
    all_monitors
        .iter()
        .flat_map(|screen| {
            [
                OptimalHideCorner::BottomLeft,
                OptimalHideCorner::BottomRight,
            ]
            .map(|corner| (screen, anchor(screen, corner)))
        })
        .min_by_key(|(screen, p)| {
            let distance = u64::from(p.x.abs_diff(initial.x)) + u64::from(p.y.abs_diff(initial.y));
            (
                spill(screen, *p),
                screen.id != monitor.id,
                Some(
                    p.x.saturating_add(window_size.width)
                        .saturating_sub(i32::from(!zoom)),
                ) != min_x
                    && Some(p.x.saturating_add(i32::from(!zoom))) != max_x,
                distance,
                p.x,
                p.y,
            )
        })
        .map_or(initial, |(_, point)| point)
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn round_f64_to_i32(val: f64) -> i32 {
    if !val.is_finite() {
        return 0;
    }
    val.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: &str, rect: Rect, work_area: Rect, is_primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary,
            rect,
            work_area,
            coord_space: CoordSpace::Logical,
            scale_factor: 2.0,
            appkit_screen_index: None,
            tiling_height_inset: 1,
        }
    }

    fn docking_screens(right_x: i32) -> [MonitorInfo; 2] {
        [
            mon(
                "laptop",
                Rect::new(0, 0, 1512, 982),
                Rect::new(0, 33, 1512, 949),
                true,
            ),
            mon(
                "right",
                Rect::new(right_x, 0, 1920, 1080),
                Rect::new(right_x, 30, 1920, 1050),
                false,
            ),
        ]
    }

    #[test]
    fn fitted_park_uses_hardware_not_primary_and_rejects_unsafe_edges() {
        let panel = |id, x, w, primary| {
            let r = Rect::new(x, 0, w, 982);
            mon(id, r, r, primary)
        };
        let left = panel("cg-display-2", 0, 1920, true);
        let laptop = panel("cg-display-1", 1920, 1512, false);
        let right = panel("cg-display-3", 3432, 1600, false);
        let restore = Rect::new(8, 41, 1904, 924);
        let plan = |screens: &[MonitorInfo]| resized_park(screens, 1, restore, 32);
        assert_eq!(
            plan(&[left.clone(), laptop.clone()]),
            Some(Rect::new(3431, 950, 1200, 800))
        );
        assert_eq!(plan(&[left.clone(), right.clone()]), None);
        assert_eq!(plan(&[left.clone(), laptop.clone(), right]), None);
        assert_eq!(plan(&[left.clone(), laptop.clone(), laptop.clone()]), None);
        let mut dock = laptop;
        dock.work_area.width -= 40;
        assert_eq!(plan(&[left, dock]), None);
    }

    #[test]
    fn docking_avoids_leaving_a_parked_frame_on_the_middle_panel() {
        let [left, right] = docking_screens(2952);
        let mut portrait = mon(
            "portrait",
            Rect::new(1512, -137, 1440, 2560),
            Rect::new(1512, -107, 1440, 2530),
            false,
        );
        portrait.scale_factor = 1.0;
        let mut screens = [left, portrait.clone(), right];
        assert_eq!(
            plan_with_inset(
                &portrait,
                &screens,
                Size::new(708, 2513),
                "fixture",
                32,
                false
            ),
            Point::new(2951, 2391)
        );
        for _ in 0..2 {
            let p = plan_with_inset(
                &portrait,
                &screens,
                Size::new(1424, 2513),
                "fixture",
                32,
                true,
            );
            assert_eq!(p, Point::new(4871, 1048));
            screens.reverse();
        }
    }

    #[test]
    fn docking_after_removal_keeps_one_column_when_appkit_shrinks_the_frame() {
        let screens = docking_screens(1512);
        let p = plan_with_inset(
            &screens[0],
            &screens,
            Size::new(1424, 2513),
            "fixture",
            32,
            false,
        );
        assert_eq!(p, Point::new(3431, 1048));
        for width in [1424, 502] {
            assert_eq!((p.x + width).min(screens[1].rect.right()) - p.x, 1);
        }
    }

    #[test]
    fn appkit_y_flip_rounds_after_flip_and_sorts_monitors_with_origin_primary() {
        // Primary display (1440x900) at origin (0,0); secondary (1920x1080) placed to the LEFT.
        let raw = vec![
            RawMacOsDisplay {
                cg_display_id: 20,
                name: "Left External".to_owned(),
                appkit_frame: AppKitRect::new(-1920.0, -180.0, 1920.0, 1080.0),
                appkit_visible_frame: AppKitRect::new(-1920.0, -180.0, 1920.0, 1055.0),
                backing_scale_factor: 1.0,
            },
            RawMacOsDisplay {
                cg_display_id: 10,
                name: "Built-in Retina".to_owned(),
                appkit_frame: AppKitRect::new(0.0, 0.0, 1440.0, 900.0),
                appkit_visible_frame: AppKitRect::new(0.0, 70.4, 1440.0, 804.6),
                backing_scale_factor: 2.0,
            },
        ];

        let normalized = normalize_macos_monitors(&raw);
        assert_eq!(normalized.len(), 2);
        // Sorted left-to-right by rect.x -> Left External first, Built-in second.
        assert_eq!(normalized[0].id, "cg-display-20");
        assert!(!normalized[0].is_primary);
        assert_eq!(normalized[0].rect, Rect::new(-1920, 0, 1920, 1080));
        assert_eq!(normalized[0].work_area, Rect::new(-1920, 25, 1920, 1055));
        assert_eq!(normalized[0].tiling_height_inset, 1);

        assert_eq!(normalized[1].id, "cg-display-10");
        assert!(normalized[1].is_primary);
        assert_eq!(normalized[1].rect, Rect::new(0, 0, 1440, 900));
        // 900.0 - (70.4 + 804.6) = 25.0 exact after flip!
        assert_eq!(normalized[1].work_area, Rect::new(0, 25, 1440, 805));
    }

    #[test]
    fn optimal_hide_corner_avoids_adjacent_monitor_and_lexicographically_breaks_dock_ties() {
        // Side-by-side equal-height monitors; right monitor has a RIGHT-pinned Dock (inset 60px).
        // Even with a right-pinned Dock, the left adjacent monitor collision MUST strictly win,
        // keeping right monitor's corner on BottomRight (`H1`)!
        let left = mon(
            "m-left",
            Rect::new(-1920, 0, 1920, 1080),
            Rect::new(-1920, 25, 1920, 1055),
            false,
        );
        let right_with_right_dock = mon(
            "m-right",
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 25, 1860, 1055),
            true,
        );
        let pair = [left, right_with_right_dock];

        // Left monitor: right edge touches `m-right` -> chooses BottomLeft!
        let res_left = compute_optimal_hide_corner(0, &pair);
        assert_eq!(res_left.corner, OptimalHideCorner::BottomLeft);
        assert!(!res_left.all_corners_blocked);

        // Right monitor: left edge touches `m-left` (score 1 vs 0) -> chooses BottomRight despite right Dock!
        let res_right = compute_optimal_hide_corner(1, &pair);
        assert_eq!(res_right.corner, OptimalHideCorner::BottomRight);
        assert!(!res_right.all_corners_blocked);

        // Single monitor with bottom Dock (neutral) -> upstream tie-break chooses BottomRight.
        let single_bottom_dock = [mon(
            "m1",
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 25, 1920, 985),
            true,
        )];
        let res_bot = compute_optimal_hide_corner(0, &single_bottom_dock);
        assert_eq!(res_bot.corner, OptimalHideCorner::BottomRight);
        assert!(!res_bot.all_corners_blocked);

        // Single monitor with RIGHT-pinned Dock -> tie-breaks away from Dock to BottomLeft!
        let single_right_dock = [mon(
            "m1",
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 25, 1850, 1055),
            true,
        )];
        assert_eq!(
            compute_optimal_hide_corner(0, &single_right_dock).corner,
            OptimalHideCorner::BottomLeft
        );

        // 3-monitor T-layout: middle monitor sandwiched on both left and right -> `all_corners_blocked = true`!
        let triple = [
            mon(
                "m1",
                Rect::new(-1920, 0, 1920, 1080),
                Rect::new(-1920, 25, 1920, 1055),
                false,
            ),
            mon(
                "m2",
                Rect::new(0, 0, 1920, 1080),
                Rect::new(0, 25, 1920, 1055),
                true,
            ),
            mon(
                "m3",
                Rect::new(1920, 0, 1920, 1080),
                Rect::new(1920, 25, 1920, 1055),
                false,
            ),
        ];
        let res_mid = compute_optimal_hide_corner(1, &triple);
        assert!(res_mid.all_corners_blocked);
        assert!(res_mid.bottom_left_monitor_score > 0 && res_mid.bottom_right_monitor_score > 0);
    }

    #[test]
    fn park_position_matches_upstream_sliver_zoom_zero_offset_and_zero_width_fallthrough() {
        let wa = Rect::new(0, 25, 1920, 1055); // bottom = 1080, right = 1920
        let win_sz = Size::new(800, 600);

        // Standard app: 1px sliver inside bottom-left or bottom-right of work_area.
        assert_eq!(
            compute_park_position(
                OptimalHideCorner::BottomRight,
                wa,
                win_sz,
                "com.apple.Safari"
            ),
            Point::new(1919, 1079)
        );
        assert_eq!(
            compute_park_position(
                OptimalHideCorner::BottomLeft,
                wa,
                win_sz,
                "com.apple.Safari"
            ),
            Point::new(-799, 1079)
        );

        // `us.zoom.xos` (#527): 0px corner offset (NEVER top-left visible `(0, 25)`!).
        assert_eq!(
            compute_park_position(OptimalHideCorner::BottomRight, wa, win_sz, ZOOM_BUNDLE_ID),
            Point::new(1920, 1080)
        );
        assert_eq!(
            compute_park_position(OptimalHideCorner::BottomLeft, wa, win_sz, ZOOM_BUNDLE_ID),
            Point::new(-800, 1080)
        );

        // Unknown/zero width on BottomLeft falls through to BottomRight (`MacWindow.swift:161`).
        assert_eq!(
            compute_park_position(
                OptimalHideCorner::BottomLeft,
                wa,
                Size::new(0, 600),
                "com.apple.Safari"
            ),
            Point::new(1919, 1079)
        );
    }

    #[test]
    fn half_point_notched_menubar_never_overflows_work_area_bottom() {
        let monitors = normalize_macos_monitors(&[RawMacOsDisplay {
            cg_display_id: 1,
            name: "MacBook Notch".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1600.0, 1000.0),
            appkit_visible_frame: AppKitRect::new(0.0, 0.0, 1600.0, 962.5),
            backing_scale_factor: 2.0,
        }]);
        assert_eq!(monitors[0].rect, Rect::new(0, 0, 1600, 1000));
        assert_eq!(monitors[0].work_area, Rect::new(0, 38, 1600, 962));
        assert!(monitors[0].work_area.bottom() <= monitors[0].rect.bottom());
    }

    #[test]
    fn autohide_dock_inset_expands_only_dock_edge_and_preserves_menu_bar() {
        let mut left = RawMacOsDisplay {
            cg_display_id: 1,
            name: "Built-in".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1512.0, 982.0),
            // Left Dock temporarily revealed during Mission Control (50pt wide), 38pt menu bar.
            appkit_visible_frame: AppKitRect::new(50.0, 0.0, 1462.0, 944.0),
            backing_scale_factor: 2.0,
        };
        expand_autohide_dock_inset(&mut left, Some(DockEdge::Left));
        assert_eq!(
            left.appkit_visible_frame,
            AppKitRect::new(0.0, 0.0, 1512.0, 944.0)
        );

        let mut right = RawMacOsDisplay {
            cg_display_id: 2,
            name: "External".to_owned(),
            appkit_frame: AppKitRect::new(1512.0, 0.0, 1920.0, 1080.0),
            appkit_visible_frame: AppKitRect::new(1512.0, 0.0, 1870.0, 1055.0),
            backing_scale_factor: 2.0,
        };
        expand_autohide_dock_inset(&mut right, Some(DockEdge::Right));
        assert_eq!(
            right.appkit_visible_frame,
            AppKitRect::new(1512.0, 0.0, 1920.0, 1055.0)
        );

        let mut bottom = RawMacOsDisplay {
            cg_display_id: 3,
            name: "Primary".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1440.0, 900.0),
            appkit_visible_frame: AppKitRect::new(0.0, 60.0, 1440.0, 815.0),
            backing_scale_factor: 2.0,
        };
        expand_autohide_dock_inset(&mut bottom, Some(DockEdge::Bottom));
        assert_eq!(
            bottom.appkit_visible_frame,
            AppKitRect::new(0.0, 0.0, 1440.0, 875.0)
        );

        // When autohide is disabled (`None`), visibleFrame is left untouched.
        let mut pinned = RawMacOsDisplay {
            cg_display_id: 4,
            name: "Pinned".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1512.0, 982.0),
            appkit_visible_frame: AppKitRect::new(50.0, 0.0, 1462.0, 944.0),
            backing_scale_factor: 2.0,
        };
        expand_autohide_dock_inset(&mut pinned, None);
        assert_eq!(
            pinned.appkit_visible_frame,
            AppKitRect::new(50.0, 0.0, 1462.0, 944.0)
        );
    }
}
