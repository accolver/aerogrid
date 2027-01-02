use super::*;

#[test]
fn delete_hover_brightens_only_while_pointing_at_the_button() {
    let ctx = egui::Context::default();
    design::install(&ctx);
    ctx.style_mut(|style| style.animation_time = 0.0);
    let confirmation = Confirmation::new(Target::App("steam".into()), &DocumentMut::new());
    let render = |pos| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events: vec![egui::Event::PointerMoved(pos)],
                ..Default::default()
            },
            |ctx| {
                assert!(confirmation.show(ctx, &[], &mut HashMap::new()).is_none());
            },
        )
    };
    let outside = egui::Pos2::ZERO;
    render(outside);
    render(outside);
    let idle = render(outside);
    assert_eq!(
        idle.platform_output.cursor_icon,
        egui::CursorIcon::Default,
        "modal backdrop"
    );
    let (center, base) = idle
        .shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Rect(r) if r.fill == egui::Color32::from_rgb(186, 49, 54) => {
                Some((r.rect.center(), r.fill))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing delete button"));
    let fill = |pos| {
        render(pos).shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Rect(r)
                if r.rect.center().distance(center) < 1.0 && r.fill.r() > r.fill.g() =>
            {
                Some(r.fill)
            }
            _ => None,
        })
    };
    assert!(fill(center).is_some_and(|color| color.r() > base.r()));
    assert_eq!(fill(outside), Some(base));
}
