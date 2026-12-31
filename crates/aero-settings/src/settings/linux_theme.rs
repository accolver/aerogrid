//! Desktop appearance for the standalone settings process, on both X11 and Wayland.

use std::{collections::HashMap, future::poll_fn, pin::pin, sync::Arc, thread, time::Duration};

use eframe::egui::{Color32, Context, Theme, ThemePreference};
use tokio::{runtime::Builder, time::timeout};
use zbus::{Connection, OwnedVariant, Proxy, export::futures_core::Stream};

const APPEARANCE: &str = "org.freedesktop.appearance";
const GNOME: &str = "org.gnome.desktop.interface";
type Settings = HashMap<String, HashMap<String, OwnedVariant>>;

pub(super) fn follow(ctx: &Context) {
    // Only change the last resort: winit may report a native theme on a later frame.
    if let Ok(name) = std::env::var("GTK_THEME") {
        let name = name.to_ascii_lowercase();
        if let Some((_, variant)) = name.rsplit_once([':', '-']) {
            match variant {
                "dark" => ctx.options_mut(|options| options.fallback_theme = Theme::Dark),
                "light" => ctx.options_mut(|options| options.fallback_theme = Theme::Light),
                _ => {}
            }
        }
    }

    // The helper has no daemon runtime. Its single window owns the process lifetime.
    let ctx = ctx.clone();
    let _ = thread::Builder::new()
        .name("settings-appearance".into())
        .spawn(move || {
            if let Ok(runtime) = Builder::new_current_thread().enable_all().build() {
                let _ = runtime.block_on(watch(&ctx));
            }
        });
}

async fn watch(ctx: &Context) -> zbus::Result<()> {
    let bus = Connection::session().await?;
    let portal = Proxy::new(
        &bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await?;

    // Subscribe before the snapshot so a change during startup stays queued.
    let changes = portal.receive_signal("SettingChanged").await;
    let mut appearance = Appearance::default();
    let namespaces = ([APPEARANCE, GNOME].as_slice(),);
    let read = portal.call::<_, _, Settings>("ReadAll", &namespaces);
    if let Ok(Ok(settings)) = timeout(Duration::from_secs(5), read).await {
        for (namespace, values) in settings {
            for (key, value) in values {
                appearance.update(&namespace, &key, value);
            }
        }
        appearance.apply(ctx, Appearance::default());
    }

    let mut changes = pin!(changes?);
    while let Some(message) = poll_fn(|cx| changes.as_mut().poll_next(cx)).await {
        let Ok((namespace, key, value)) = message
            .body()
            .deserialize::<(String, String, OwnedVariant)>()
        else {
            continue;
        };
        let previous = appearance;
        appearance.update(&namespace, &key, value);
        appearance.apply(ctx, previous);
    }
    Ok(())
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Appearance {
    scheme: Option<Theme>,
    gnome_scheme: Option<Theme>,
    accent: Option<Color32>,
}

impl Appearance {
    fn update(&mut self, namespace: &str, key: &str, value: OwnedVariant) {
        match (namespace, key) {
            (APPEARANCE, "color-scheme") => {
                self.scheme = match u32::try_from(value) {
                    Ok(1) => Some(Theme::Dark),
                    Ok(2) => Some(Theme::Light),
                    _ => None,
                };
            }
            (GNOME, "color-scheme") => {
                self.gnome_scheme = match <&str>::try_from(&value) {
                    Ok("prefer-dark") => Some(Theme::Dark),
                    Ok("prefer-light") => Some(Theme::Light),
                    _ => None,
                };
            }
            (APPEARANCE, "accent-color") => self.accent = accent(value),
            _ => {}
        }
    }

    fn apply(self, ctx: &Context, previous: Self) {
        if self == previous {
            return;
        }
        ctx.options_mut(|options| {
            let scheme = self.scheme.or(self.gnome_scheme);
            if scheme != previous.scheme.or(previous.gnome_scheme) {
                options.theme_preference =
                    scheme.map_or(ThemePreference::System, ThemePreference::from);
            }
            if self.accent == previous.accent {
                return;
            }
            for (theme, style) in [
                (Theme::Dark, &mut options.dark_style),
                (Theme::Light, &mut options.light_style),
            ] {
                let visuals = &mut Arc::make_mut(style).visuals;
                // Tint the surface rather than putting text on an arbitrary solid color.
                visuals.selection.bg_fill = self.accent.map_or_else(
                    || theme.default_visuals().selection.bg_fill,
                    |color| visuals.panel_fill.lerp_to_gamma(color, 0.35),
                );
            }
        });
        ctx.request_repaint();
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn accent(value: OwnedVariant) -> Option<Color32> {
    let (r, g, b) = <(f64, f64, f64)>::try_from(value).ok()?;
    // The portal supplies sRGB components; (-1, -1, -1) means no preference.
    let channel = |c: f64| (0.0..=1.0).contains(&c).then(|| (c * 255.0).round() as u8);
    Some(Color32::from_rgb(channel(r)?, channel(g)?, channel(b)?))
}
