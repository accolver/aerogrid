use super::{design, display};
use eframe::egui::{self, Color32, Rect, StrokeKind, Ui, pos2, vec2};
use toml_edit::Value;

const ORANGE: Color32 = Color32::from_rgb(245, 139, 74);
const EDGE: Color32 = Color32::from_rgb(212, 86, 24);

fn window(ui: &Ui, rect: Rect, fill: Color32, stroke: Color32, front: bool) {
    let painter = ui.painter();
    painter.rect(rect, 5, fill, (1.0, stroke), StrokeKind::Inside);
    let handle = rect.min + vec2(5., 6.);
    let ink = if front { Color32::WHITE } else { stroke };
    painter.line_segment([handle, handle + vec2(6., 0.)], (2., ink));
}

pub(super) fn placement(ui: &Ui, focused: bool, width: f32, left: egui::Pos2) {
    let scale = width / 206.;
    let rect = Rect::from_center_size(left + vec2(width / 2., 0.), vec2(width, 84. * scale));
    let blocks = if focused {
        [(2., 72.), (80., 96.), (94., 96.), (108., 96.)]
    } else {
        [(2., 59.), (67., 59.), (81., 59.), (146., 58.)]
    };
    let dark = ui.visuals().dark_mode;
    for (i, (x, w)) in blocks.into_iter().enumerate() {
        let r = Rect::from_min_size(rect.min + vec2(x, 4.) * scale, vec2(w, 75.) * scale);
        let (fill, edge) = match i {
            3 => (ORANGE, EDGE),
            2 => (design::surface(ui), design::muted(ui)),
            _ if dark => (Color32::from_gray(74), Color32::from_gray(139)),
            _ => (
                Color32::from_rgb(224, 226, 231),
                Color32::from_rgb(162, 165, 174),
            ),
        };
        window(ui, r, fill, edge, i == 3);
    }
}

fn sample(ui: &Ui, rect: Rect, tiles: bool, selected: bool) {
    let edge = if selected {
        EDGE
    } else {
        Color32::from_rgb(144, 151, 160)
    };
    let front = if selected {
        ORANGE
    } else if ui.visuals().dark_mode {
        Color32::from_gray(106)
    } else {
        Color32::from_rgb(194, 199, 205)
    };
    let back = if ui.visuals().dark_mode {
        Color32::from_gray(60)
    } else {
        Color32::from_rgb(242, 243, 245)
    };
    let tile = |x, y, w, h, active: bool| {
        let scale = rect.width() / 82.;
        let r = Rect::from_min_size(rect.min + vec2(x, y) * scale, vec2(w, h) * scale);
        window(ui, r, if active { front } else { back }, edge, active);
    };
    if tiles {
        tile(0., 0., 40., 57., true);
        tile(43., 0., 39., 27., false);
        tile(43., 30., 39., 27., false);
    } else {
        for x in [17., 8.5, 0.] {
            tile(x, 0., 65., 57., x == 0.);
        }
    }
}

pub(super) fn layouts(ui: &mut Ui, current: &str) -> Option<Value> {
    let mut change = None;
    let (pair, _) = ui.allocate_exact_size(vec2(ui.available_width(), 104.), egui::Sense::hover());
    let width = (pair.width() - 12.) / 2.;
    for (name, help, left) in [
        ("tiles", "Fit windows side by\nside.", pair.left()),
        (
            "accordion",
            "Stack windows with\nvisible edges.",
            pair.center().x + 6.,
        ),
    ] {
        let selected = name == current;
        let rect = Rect::from_min_size(pos2(left, pair.top()), vec2(width, pair.height()));
        let response = ui.interact(
            rect,
            ui.make_persistent_id(("layout", name)),
            egui::Sense::click(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::RadioButton,
                ui.is_enabled(),
                selected,
                display(name),
            )
        });
        let painter = ui.painter();
        let fill = if selected {
            design::tint(ui)
        } else {
            design::surface(ui)
        };
        let stroke = if response.has_focus() || selected {
            (1.5, design::accent(ui))
        } else if response.hovered() {
            (1., design::muted(ui))
        } else {
            (1., design::border(ui))
        };
        painter.rect(rect, 10, fill, stroke, StrokeKind::Inside);
        let radio = rect.right_top() + vec2(-20., 20.);
        if selected {
            painter.circle_filled(radio, 7.5, design::accent(ui));
            painter.circle_filled(radio, 3.5, Color32::WHITE);
        } else {
            painter.circle_stroke(radio, 7., (1., design::border(ui)));
        }
        let w = (width - 188.).clamp(56., 82.);
        let preview = Rect::from_center_size(
            pos2(rect.left() + 16. + w / 2., rect.center().y),
            vec2(w, w * 57. / 82.),
        );
        sample(ui, preview, name == "tiles", selected);
        let text = Rect::from_min_max(
            pos2(preview.right() + 14., rect.top() + 22.),
            rect.right_bottom() - vec2(8., 4.),
        );
        let mut copy = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        copy.add(egui::Label::new(design::bold(display(name), 14.)).selectable(false));
        copy.add(
            egui::Label::new(egui::RichText::new(help).color(design::muted(ui))).selectable(false),
        );
        if response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
            && !selected
        {
            change = Some(name.into());
        }
    }
    change
}
