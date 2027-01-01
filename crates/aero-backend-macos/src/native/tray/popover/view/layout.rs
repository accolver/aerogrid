use std::ops::Range;

use objc2_foundation::{NSPoint, NSRect, NSSize};

pub(super) const WIDTH: f64 = 300.;
pub(super) const WORKSPACE: f64 = 43.;
pub(super) const ICON_SLOT: f64 = 39.;

pub(super) fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

/// Local, top-down coordinates. The last icon owns the trailing gutter too.
pub(super) fn workspace_regions(width: f64, slots: usize) -> Vec<NSRect> {
    let mut areas = Vec::with_capacity(slots + 1);
    let mut edge = width;
    for index in 0..slots {
        let size = ICON_SLOT + if index == 0 { 12. } else { 0. };
        edge -= size;
        areas.push(rect(edge, 0., size, WORKSPACE));
    }
    areas.push(rect(0., 0., edge, WORKSPACE));
    areas.reverse();
    areas
}

use super::super::model::{Action, Row};

/// Only reveal on an explicit opening gesture. A passive snapshot refresh must
/// not pull a user who has scrolled down a long destination list back to the editor.
pub(super) fn opening_offset<'a>(
    offset: f64,
    viewport: f64,
    action: Option<&Action>,
    rows: impl Iterator<Item = (&'a Row, f64)>,
) -> f64 {
    let Some(action) = action else { return offset };
    let mut start = 0.;
    for (row, height) in rows {
        let target = match (action, row) {
            (Action::Select(_), Row::Editor { .. })
            | (Action::Choose(_) | Action::Overflow(_), Row::Choices(_))
            | (Action::Empty, Row::Grid(_)) => Some(start..start + height),
            (
                Action::More,
                Row::Command {
                    expanded: Some(true),
                    action: Some(Action::More),
                    ..
                },
            ) => Some(start..start + 4. * height),
            _ => None,
        };
        if let Some(range) = target {
            return reveal(offset, viewport, range);
        }
        start += height;
    }
    offset
}

fn reveal(offset: f64, viewport: f64, editor: Range<f64>) -> f64 {
    offset.max(editor.end - viewport).min(editor.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_and_app_hit_regions_partition_even_with_overflow_and_a_scrollbar() {
        for width in [300., 285.] {
            for count in 0..=5 {
                let areas = workspace_regions(width, count);
                assert_eq!(areas.len(), count + 1);
                assert!(areas[0].size.width >= 72.);
                let mut edge = 0.;
                for (index, area) in areas.iter().enumerate() {
                    assert_eq!(area.origin.x, edge);
                    assert_eq!(area.size.height, 43.);
                    if index > 0 {
                        assert!(area.size.width >= 39.);
                    }
                    edge += area.size.width;
                }
                assert_eq!(edge, width);
            }
        }
    }

    #[test]
    fn short_screen_reveals_choices_instead_of_jumping_back_to_the_editor() {
        let rows = [
            (Row::Header { enabled: true }, 53.),
            (Row::Divider, 11.),
            (
                Row::Choices(vec![("Finder".into(), false, Action::More)]),
                320.,
            ),
        ];
        let offset = |action| opening_offset(20., 110., action, rows.iter().map(|(r, h)| (r, *h)));
        let overflow = Action::Overflow("G".into());
        assert_eq!(offset(Some(&overflow)), 64.);
        assert_eq!(offset(None), 20.);
    }

    #[test]
    fn editor_scroll_moves_only_as_far_as_needed_and_keeps_first_controls_reachable() {
        let editor = 430.0..614.0;
        assert_eq!(reveal(0., 300., editor.clone()), 314.);
        assert_eq!(reveal(340., 300., editor.clone()), 340.);
        assert_eq!(reveal(580., 300., editor.clone()), 430.);
        assert_eq!(reveal(0., 100., editor), 430.);
    }
}
