//! Shared typography, surfaces and navigation for the native settings window.
use eframe::egui::{
    self, Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Frame, Pos2, Rect,
    RichText, Stroke, StrokeKind, TextStyle, Ui, vec2,
};

type Color = Color32;
const fn rgb(hex: u32) -> Color {
    let [_, r, g, b] = hex.to_be_bytes();
    Color::from_rgb(r, g, b)
}

struct Palette {
    canvas: Color,
    surface: Color,
    side: Color,
    footer: Color,
    border: Color,
    text: Color,
    muted: Color,
    accent: Color,
    tint: Color,
}

const LIGHT: Palette = Palette {
    canvas: rgb(0xf9_f9_fa),
    surface: Color::WHITE,
    side: rgb(0xf0_ef_ed),
    footer: rgb(0xf5_f6_f6),
    border: rgb(0xdc_dd_e0),
    text: rgb(0x24_25_27),
    muted: rgb(0x60_62_67),
    accent: rgb(0xb6_43_05),
    tint: rgb(0xff_f6_eb),
};
const DARK: Palette = Palette {
    canvas: rgb(0x1c_1d_1f),
    surface: rgb(0x27_28_2b),
    side: rgb(0x22_22_25),
    footer: rgb(0x23_24_27),
    border: rgb(0x41_42_47),
    text: rgb(0xf4_f4_f5),
    muted: rgb(0xb9_bb_c1),
    accent: rgb(0xff_98_57),
    tint: rgb(0x42_2e_22),
};

fn palette(dark: bool) -> &'static Palette {
    if dark { &DARK } else { &LIGHT }
}
fn colors(ui: &Ui) -> &'static Palette {
    palette(ui.visuals().dark_mode)
}
pub(super) fn accent(ui: &Ui) -> Color {
    colors(ui).accent
}
pub(super) fn muted(ui: &Ui) -> Color {
    colors(ui).muted
}
pub(super) fn surface(ui: &Ui) -> Color {
    colors(ui).surface
}
pub(super) fn border(ui: &Ui) -> Color {
    colors(ui).border
}
pub(super) fn tint(ui: &Ui) -> Color {
    colors(ui).tint
}
pub(super) fn rail(ctx: &egui::Context) -> Color {
    palette(ctx.style().visuals.dark_mode).side
}
pub(super) fn footer(ctx: &egui::Context) -> Color {
    palette(ctx.style().visuals.dark_mode).footer
}
pub(super) fn card(ui: &Ui) -> Frame {
    Frame::new()
        .fill(surface(ui))
        .stroke(Stroke::new(1_f32, border(ui)))
        .corner_radius(10)
        .inner_margin(14)
}
fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("Inter SemiBold".into()))
}
pub(super) fn bold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(semibold(size))
}

#[cfg(test)]
mod cursor_tests;

pub(super) fn install(ctx: &egui::Context) {
    // Visuals::interact_cursor only covers buttons. Use the actual hit targets
    // for rows, checkboxes and menus too, after text/resize cursors are set.
    ctx.on_end_pass(
        "settings-click-cursor",
        std::sync::Arc::new(|ctx| {
            if ctx.output(|out| out.cursor_icon != egui::CursorIcon::Default) {
                return;
            }
            let hovered = ctx.interaction_snapshot(|state| state.hovered.clone());
            if hovered.into_iter().any(|id| {
                ctx.read_response(id)
                    // Modal backdrops and drag surfaces also consume clicks.
                    .is_some_and(|r| {
                        r.enabled()
                            && r.hovered()
                            && r.sense.senses_click()
                            && !r.sense.senses_drag()
                    })
            }) {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }),
    );
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        (
            "Inter",
            include_bytes!("../../assets/fonts/Inter-Regular.ttf").as_slice(),
        ),
        (
            "Inter SemiBold",
            include_bytes!("../../assets/fonts/Inter-SemiBold.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), FontData::from_static(bytes).into());
    }
    let normal = fonts.families.entry(FontFamily::Proportional).or_default();
    normal.insert(0, "Inter".into());
    let mut heavy = normal.clone();
    heavy.insert(0, "Inter SemiBold".into());
    fonts.families.insert(semibold(13.).family, heavy);
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::ThemePreference::System);
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            style.spacing.item_spacing = vec2(9., 7.);
            style.spacing.button_padding = vec2(11., 6.);
            style.spacing.interact_size.y = 30.;
            style.spacing.icon_width = 16.;
            style.text_styles.extend([
                (TextStyle::Small, FontId::proportional(12.)),
                (TextStyle::Body, FontId::proportional(13.)),
                (TextStyle::Button, FontId::proportional(13.)),
                (TextStyle::Heading, semibold(23.)),
            ]);
            let v = &mut style.visuals;
            let p = palette(v.dark_mode);
            v.panel_fill = p.canvas;
            v.window_fill = p.surface;
            v.extreme_bg_color = p.surface;
            v.faint_bg_color = p.footer;
            v.hyperlink_color = p.accent;
            v.warn_fg_color = if v.dark_mode {
                rgb(0xf2_b1_5a)
            } else {
                rgb(0x9a_4a_00)
            };
            v.selection.bg_fill = p.surface.lerp_to_gamma(p.accent, 0.18);
            v.selection.stroke = Stroke::new(1_f32, p.accent);
            v.window_stroke = Stroke::new(1_f32, p.border);
            let w = &mut v.widgets;
            for widget in [
                &mut w.noninteractive,
                &mut w.inactive,
                &mut w.active,
                &mut w.hovered,
                &mut w.open,
            ] {
                widget.corner_radius = 7.into();
                widget.bg_stroke = Stroke::new(1_f32, p.border);
                widget.fg_stroke = Stroke::new(1_f32, p.text);
                widget.bg_fill = p.surface;
                widget.weak_bg_fill = p.surface;
                widget.expansion = 0.;
            }
            w.noninteractive.bg_fill = p.canvas;
            w.hovered.bg_stroke.color = p.muted;
            w.hovered.weak_bg_fill = p.footer;
            w.active.bg_stroke.color = p.accent;
            w.active.weak_bg_fill = p.tint;
        });
    }
}

pub(super) fn toggle(ui: &mut Ui, on: &mut bool) -> egui::Response {
    let (rect, mut r) = ui.allocate_exact_size(vec2(34., 21.), egui::Sense::click());
    if r.clicked() {
        *on = !*on;
        r.mark_changed();
    }
    r.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *on, "Toggle")
    });
    let t = ui.ctx().animate_bool(r.id, *on);
    let off = if ui.visuals().dark_mode {
        rgb(0x69_6b_70)
    } else {
        rgb(0x92_94_9a)
    };
    let fill = off.lerp_to_gamma(rgb(0xd6_54_09), t);
    ui.painter().rect_filled(rect, 11, fill);
    let center = rect.left_center() + vec2(10.5 + 13. * t, 0.);
    ui.painter()
        .circle_filled(center + vec2(0., 0.8), 8.6, Color::from_black_alpha(48));
    ui.painter().circle_filled(center, 8.4, Color::WHITE);
    if r.has_focus() || r.hovered() {
        ui.painter().rect_stroke(
            rect.expand(2.),
            12,
            Stroke::new(1_f32, accent(ui)),
            StrokeKind::Outside,
        );
    }
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn navigation(ui: &mut Ui, page: &str, selected: bool, count: usize) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 36.), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, page)
    });
    let p = colors(ui);
    let paint = ui.painter();
    if selected {
        paint.rect_filled(
            rect.translate(vec2(0., 1.)).expand(0.5),
            8,
            Color::from_black_alpha(13),
        );
        paint.rect_filled(rect, 8, p.surface);
    } else if response.hovered() {
        paint.rect_filled(rect, 8, p.side.lerp_to_gamma(p.surface, 0.6));
    }
    if response.has_focus() {
        paint.rect_stroke(rect, 8, Stroke::new(1_f32, p.accent), StrokeKind::Inside);
    }
    let ink = if selected { p.accent } else { p.text };
    icon(
        ui,
        page,
        rect.left_center() + vec2(18., 0.),
        if selected { ink } else { p.muted },
    );
    paint.text(
        rect.left_center() + vec2(38., 0.),
        Align2::LEFT_CENTER,
        page,
        if selected {
            semibold(13.)
        } else {
            FontId::proportional(13.)
        },
        ink,
    );
    if page == "App rules" && count > 0 {
        paint.text(
            rect.right_center() - vec2(12., 0.),
            Align2::RIGHT_CENTER,
            count,
            FontId::proportional(12.),
            ink,
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn icon(ui: &Ui, name: &str, center: Pos2, color: Color) {
    let canvas = ui.painter();
    let point = |x: f32, y: f32| center + vec2(x - 8., y - 8.);
    let stroke = Stroke::new(1.2_f32, color);
    let line = |x, y, a, b| {
        canvas.line_segment([point(x, y), point(a, b)], stroke);
    };
    let outline = |x, y, w, h| {
        canvas.rect_stroke(
            Rect::from_min_size(point(x, y), vec2(w, h)),
            1,
            stroke,
            StrokeKind::Middle,
        );
    };
    match name {
        "General" => {
            for (x, y) in [(5., 3.), (11., 8.), (6., 13.)] {
                line(1., y, x - 1.6, y);
                line(x + 1.6, y, 15., y);
                canvas.circle_stroke(point(x, y), 1.6, stroke);
            }
        }
        "Layout & gaps" => {
            outline(1.5, 2., 13., 12.);
            line(7., 2., 7., 14.);
            line(7., 8., 14., 8.);
        }
        "Workspaces" => {
            for x in [1.5, 9.] {
                for y in [1.5, 9.] {
                    outline(x, y, 5.5, 5.5);
                }
            }
        }
        "App rules" => {
            outline(1., 2., 10., 9.);
            outline(5., 5., 10., 9.);
        }
        "Shortcuts" => {
            outline(1., 3., 14., 10.);
            line(5., 10.5, 11., 10.5);
            for y in [5.5, 8.] {
                for x in [3.5, 6.5, 9.5, 12.5] {
                    line(x - 0.5, y, x + 0.5, y);
                }
            }
        }
        "Automation" => {
            canvas.add(egui::Shape::line(
                vec![
                    point(9., 1.),
                    point(2.5, 9.),
                    point(7., 9.),
                    point(6., 15.),
                    point(13.5, 6.5),
                    point(9., 6.5),
                    point(9., 1.),
                ],
                stroke,
            ));
        }
        "Environment" => {
            outline(1., 2., 14., 12.);
            line(4., 5., 7., 8.);
            line(7., 8., 4., 11.);
            line(8., 11., 12., 11.);
        }
        "Search" => {
            canvas.circle_stroke(point(6.5, 6.5), 4.7, stroke);
            line(10., 10., 14., 14.);
        }
        _ => {
            outline(3., 1.5, 10., 13.);
            line(5., 6., 11., 6.);
            line(5., 9., 11., 9.);
            line(5., 12., 9., 12.);
        }
    }
}
