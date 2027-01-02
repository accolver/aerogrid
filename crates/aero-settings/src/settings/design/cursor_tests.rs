use eframe::egui::{self, CursorIcon};

#[test]
fn clickable_controls_share_a_cursor_without_overriding_text_or_disabled_controls() {
    let ctx = egui::Context::default();
    super::install(&ctx);
    let render = |pointer| {
        let mut positions = Vec::new();
        let output = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    positions.clear();
                    positions.push(ui.button("Cancel").rect.center());
                    positions.push(ui.checkbox(&mut false, "Match Title").rect.center());
                    positions.push(
                        egui::ComboBox::from_label("Workspace")
                            .show_ui(ui, |_| {})
                            .response
                            .rect
                            .center(),
                    );
                    positions.push(
                        ui.allocate_response(egui::vec2(120.0, 30.0), egui::Sense::click())
                            .rect
                            .center(),
                    );
                    positions.push(
                        ui.add_enabled(false, egui::Button::new("Disabled"))
                            .rect
                            .center(),
                    );
                    positions.push(ui.text_edit_singleline(&mut String::new()).rect.center());
                    positions.push(ui.label("Plain label").rect.center());
                });
            },
        );
        (positions, output.platform_output.cursor_icon)
    };
    let (positions, _) = render(egui::Pos2::ZERO);
    for (i, pos) in positions.into_iter().enumerate() {
        let expected = match i {
            0..=3 => CursorIcon::PointingHand,
            // egui also makes ordinary labels selectable by default.
            5 | 6 => CursorIcon::Text,
            _ => CursorIcon::Default,
        };
        assert_eq!(render(pos).1, expected, "control {i}");
    }
}
