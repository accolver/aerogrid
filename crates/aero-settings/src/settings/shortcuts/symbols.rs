//! Small line icons drawn in points so they do not depend on font coverage.
use eframe::egui::{Color32, Painter, Pos2, Rect, Stroke, StrokeKind, vec2};

pub(super) fn modifier(p: &Painter, center: Pos2, key: &str, ink: Color32) {
    let stroke = Stroke::new(1.2_f32, ink);
    let line = |points: &[(f32, f32)]| {
        for pair in points.windows(2) {
            let [start, end] = pair else { continue };
            p.line_segment(
                [center + vec2(start.0, start.1), center + vec2(end.0, end.1)],
                stroke,
            );
        }
    };
    match key {
        "Option" => {
            line(&[(-6.5, -4.0), (-3.0, -4.0), (3.0, 4.0), (6.5, 4.0)]);
            line(&[(1.5, -4.0), (6.5, -4.0)]);
        }
        "Shift" => line(&[
            (0.0, -6.0),
            (6.0, 0.5),
            (3.0, 0.5),
            (3.0, 5.0),
            (-3.0, 5.0),
            (-3.0, 0.5),
            (-6.0, 0.5),
            (0.0, -6.0),
        ]),
        "Ctrl" => line(&[(-5.0, 2.0), (0.0, -3.0), (5.0, 2.0)]),
        "Command" => {
            p.rect_stroke(
                Rect::from_center_size(center, vec2(5.0, 5.0)),
                0,
                stroke,
                StrokeKind::Middle,
            );
            for x in [-4.2, 4.2] {
                for y in [-4.2, 4.2] {
                    p.circle_stroke(center + vec2(x, y), 1.7, stroke);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn pencil(p: &Painter, center: Pos2, ink: Color32) {
    let tip = center + vec2(-5.0, 5.0);
    let end = center + vec2(4.0, -4.0);
    let side = vec2(1.1, 1.1);
    let start = tip + vec2(2.0, -2.0);
    let stroke = Stroke::new(1.0_f32, ink);
    for offset in [side, -side] {
        p.line_segment([tip, start + offset], stroke);
        p.line_segment([start + offset, end + offset], stroke);
    }
    p.line_segment([end - side, end + side], stroke);
}

pub(super) fn action(p: &Painter, center: Pos2, action: &str, ink: Color32) {
    let stroke = Stroke::new(1.3_f32, ink);
    let direction = match action.split_whitespace().next_back() {
        Some("left") => vec2(-1.0, 0.0),
        Some("right") => vec2(1.0, 0.0),
        Some("up") => vec2(0.0, -1.0),
        Some("down") => vec2(0.0, 1.0),
        _ => {
            for x in [-3.5, 3.5] {
                for y in [-3.5, 3.5] {
                    p.rect_stroke(
                        Rect::from_center_size(center + vec2(x, y), vec2(5.0, 5.0)),
                        1,
                        stroke,
                        StrokeKind::Middle,
                    );
                }
            }
            return;
        }
    };
    let tip = center + direction * 7.0;
    p.line_segment([center - direction * 7.0, tip], stroke);
    for sign in [-1.0, 1.0] {
        p.line_segment(
            [
                tip,
                tip - direction * 5.5 + vec2(direction.y, direction.x) * 5.5 * sign,
            ],
            stroke,
        );
    }
}
