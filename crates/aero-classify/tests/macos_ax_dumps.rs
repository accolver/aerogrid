#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Offline L2 macOS Accessibility dump regression suite (`TDD.md §7.3, §12.1 L2`, `AGENTS.md §2.2`).
//!
//! Executes all 137 sanitized real-world app fixtures under `fixtures/ax-dumps/` against the
//! pure-Rust `aero-classify::macos` classifier without requiring macOS FFI.

use std::fs;
use std::path::{Path, PathBuf};

use aero_classify::WindowDecision;
use aero_classify::macos::{
    AxAttr, AxButtonState, MacosActivationPolicy, MacosAxSnapshot, MacosAxWindowType,
    MacosHiddenAppPolicy, MacosNativeWindowState, MacosWindowLevel, ax_window_type,
    classify_macos_window, classify_macos_window_full, is_dialog_heuristic,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ButtonFixture {
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AxDumpFixture {
    source: String,
    bundle_id: Option<String>,
    activation_policy: MacosActivationPolicy,
    window_level: Option<i32>,
    cg_window_id: u32,
    app_focused_window_id: Option<u32>,
    subrole: Option<String>,
    identifier: Option<String>,
    title: Option<String>,
    is_focused: Option<bool>,
    is_main: Option<bool>,
    is_fullscreen: Option<bool>,
    is_minimized: Option<bool>,
    close_button: Option<ButtonFixture>,
    fullscreen_button: Option<ButtonFixture>,
    zoom_button: Option<ButtonFixture>,
    minimize_button: Option<ButtonFixture>,
    expected_window_type: MacosAxWindowType,
    expected_is_dialog_heuristic: bool,
}

impl AxDumpFixture {
    fn into_snapshot(self) -> (MacosAxSnapshot, MacosAxWindowType, bool, String) {
        let map_btn = |btn: Option<ButtonFixture>| match btn {
            None => AxButtonState::Missing,
            Some(b) => AxButtonState::from_optional_enabled(true, b.enabled),
        };
        let snapshot = MacosAxSnapshot {
            bundle_id: self.bundle_id,
            activation_policy: self.activation_policy,
            window_level: self.window_level.map(MacosWindowLevel::from_cg_layer),
            cg_window_id: self.cg_window_id,
            app_focused_window_id: AxAttr::from_option(self.app_focused_window_id),
            subrole: AxAttr::from_option(self.subrole),
            identifier: AxAttr::from_option(self.identifier),
            title: AxAttr::from_option(self.title),
            is_focused: AxAttr::from_option(self.is_focused),
            is_main: AxAttr::from_option(self.is_main),
            is_fullscreen: AxAttr::from_option(self.is_fullscreen),
            is_minimized: AxAttr::from_option(self.is_minimized),
            close_button: map_btn(self.close_button),
            fullscreen_button: map_btn(self.fullscreen_button),
            zoom_button: map_btn(self.zoom_button),
            minimize_button: map_btn(self.minimize_button),
        };
        (
            snapshot,
            self.expected_window_type,
            self.expected_is_dialog_heuristic,
            self.source,
        )
    }
}

fn collect_json_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => panic!("failed to read fixture dir '{}': {err}", dir.display()),
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => panic!("failed to read dir entry in '{}': {err}", dir.display()),
        };
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            out.push(path);
        }
    }
}

fn assert_fixture_sanitized(path: &Path, raw: &str, title: Option<&str>) {
    for forbidden in ["/Users/", "/home/", "file://"] {
        assert!(
            !raw.contains(forbidden),
            "fixture '{}' appears unsanitized (contains '{forbidden}')",
            path.display()
        );
    }
    if let Some(t) = title {
        assert!(
            t.is_empty() || t == "Window" || t == "<redacted>",
            "fixture '{}' has unsanitized title '{t}'",
            path.display()
        );
    }
    // Verify any UUID-shaped token (8-4-4-4-12 hex) is neutralized to `00000000-0000-0000-0000-000000000001`.
    let bytes = raw.as_bytes();
    if bytes.len() >= 36 {
        for start in 0..=(bytes.len() - 36) {
            let w = &bytes[start..start + 36];
            if w[8] == b'-'
                && w[13] == b'-'
                && w[18] == b'-'
                && w[23] == b'-'
                && w.iter()
                    .enumerate()
                    .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
            {
                assert_eq!(
                    &raw[start..start + 36],
                    "00000000-0000-0000-0000-000000000001",
                    "fixture '{}' contains non-neutralized UUID",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn all_137_sanitized_macos_ax_dumps_match_upstream_oracle_100_percent() {
    let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("ax-dumps");
    let mut files = Vec::new();
    collect_json_files(&fixtures_root, &mut files);
    files.sort();

    assert!(
        files.len() >= 137,
        "expected at least 137 sanitized ax-dump fixtures under {}, found {}",
        fixtures_root.display(),
        files.len()
    );

    let mut tile_count = 0usize;
    let mut float_count = 0usize;
    let mut popup_count = 0usize;

    for path in &files {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => panic!("failed to read '{}': {err}", path.display()),
        };
        let parsed: AxDumpFixture = match serde_json::from_str(&raw) {
            Ok(f) => f,
            Err(err) => panic!("failed to parse '{}': {err}", path.display()),
        };
        assert_fixture_sanitized(path, &raw, parsed.title.as_deref());
        let (snapshot, expected_type, expected_is_dialog, source) = parsed.into_snapshot();

        assert_eq!(
            ax_window_type(&snapshot),
            Ok(expected_type),
            "ax_window_type mismatch for {} ({source})",
            path.display()
        );
        assert_eq!(
            is_dialog_heuristic(&snapshot),
            Ok(expected_is_dialog),
            "is_dialog_heuristic mismatch for {} ({source})",
            path.display()
        );

        let expected_base = match expected_type {
            MacosAxWindowType::Window => {
                tile_count += 1;
                WindowDecision::Tile
            }
            MacosAxWindowType::Dialog => {
                float_count += 1;
                WindowDecision::Float
            }
            MacosAxWindowType::Popup => {
                popup_count += 1;
                WindowDecision::Popup
            }
        };
        let is_fs = matches!(snapshot.is_fullscreen, AxAttr::Present(true));
        let expected_effective = if expected_base != WindowDecision::Popup && is_fs {
            WindowDecision::Fullscreen
        } else {
            expected_base
        };

        assert_eq!(
            classify_macos_window(&snapshot),
            Ok(expected_effective),
            "classify_macos_window mismatch for {} ({source})",
            path.display()
        );
        let Ok(full) =
            classify_macos_window_full(&snapshot, false, MacosHiddenAppPolicy::ParkHiddenApps)
        else {
            panic!(
                "classify_macos_window_full timed out for {}",
                path.display()
            );
        };
        assert_eq!(full.base_decision, expected_base);
        assert_eq!(full.effective_decision(), expected_effective);
        if is_fs && expected_base != WindowDecision::Popup {
            assert_eq!(full.native_state, MacosNativeWindowState::NativeFullscreen);
        }
    }

    assert!(
        tile_count >= 30,
        "expected >= 30 tileable fixtures, got {tile_count}"
    );
    assert!(
        float_count >= 30,
        "expected >= 30 floating dialog fixtures, got {float_count}"
    );
    assert!(
        popup_count >= 20,
        "expected >= 20 popup fixtures, got {popup_count}"
    );
}
