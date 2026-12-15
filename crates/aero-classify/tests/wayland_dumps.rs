#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Offline L2 Linux Wayland (GNOME Mutter & KDE Plasma 6 `KWin`) window dump regression suite
//! (`TDD.md §8.3, §12.1 L2`, `AGENTS.md §2.2`).

use std::fs;
use std::path::{Path, PathBuf};

use aero_classify::WindowDecision;
use aero_classify::wayland::{
    WaylandCompositor, WaylandWindowSnapshot, classify_wayland_window, classify_wayland_window_full,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaylandDumpFixture {
    snapshot: WaylandWindowSnapshot,
    expected_base_decision: WindowDecision,
    expected_effective_decision: WindowDecision,
    expected_canonical_app_id: String,
}

fn collect_json_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => panic!("failed to read '{}': {err}", dir.display()),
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

#[test]
fn all_sanitized_wayland_dumps_classify_accurately_across_gnome_and_kde() {
    let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("wayland-dumps");
    let mut files = Vec::new();
    collect_json_files(&fixtures_root, &mut files);
    files.sort();

    assert!(
        files.len() >= 24,
        "expected >= 24 sanitized wayland-dump fixtures under {}, found {}",
        fixtures_root.display(),
        files.len()
    );

    let mut gnome_count = 0usize;
    let mut kde_count = 0usize;
    let mut tile = 0usize;
    let mut float = 0usize;
    let mut fullscreen = 0usize;
    let mut ignore = 0usize;

    for path in &files {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => panic!("failed to read '{}': {err}", path.display()),
        };
        let parsed: WaylandDumpFixture = match serde_json::from_str(&raw) {
            Ok(f) => f,
            Err(err) => panic!("failed to parse '{}': {err}", path.display()),
        };

        match parsed.snapshot.compositor {
            WaylandCompositor::GnomeMutter => gnome_count += 1,
            WaylandCompositor::KdeKwin => kde_count += 1,
        }

        let full = classify_wayland_window_full(&parsed.snapshot);
        assert_eq!(
            full.base_decision,
            parsed.expected_base_decision,
            "base_decision mismatch in {}",
            path.display()
        );
        assert_eq!(
            full.effective_decision(),
            parsed.expected_effective_decision,
            "effective_decision mismatch in {}",
            path.display()
        );
        assert_eq!(
            classify_wayland_window(&parsed.snapshot),
            parsed.expected_effective_decision,
            "classify_wayland_window mismatch in {}",
            path.display()
        );
        assert_eq!(
            full.canonical_app_id,
            parsed.expected_canonical_app_id,
            "canonical_app_id mismatch in {}",
            path.display()
        );

        match parsed.expected_effective_decision {
            WindowDecision::Tile => tile += 1,
            WindowDecision::Float => float += 1,
            WindowDecision::Fullscreen => fullscreen += 1,
            WindowDecision::Ignore => ignore += 1,
            WindowDecision::Popup => {}
        }
    }

    assert!(
        gnome_count >= 12,
        "expected >= 12 GNOME fixtures, got {gnome_count}"
    );
    assert!(
        kde_count >= 12,
        "expected >= 12 KDE fixtures, got {kde_count}"
    );
    assert!(
        tile >= 6 && float >= 7 && fullscreen >= 2 && ignore >= 8,
        "unexpected distribution: tile={tile}, float={float}, fullscreen={fullscreen}, ignore={ignore}"
    );
}
