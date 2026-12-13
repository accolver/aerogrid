#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Offline L2 Linux X11 window dump regression suite (`TDD.md §8.2, §12.1 L2`, `AGENTS.md §2.2`).

use std::fs;
use std::path::{Path, PathBuf};

use aero_classify::WindowDecision;
use aero_classify::x11::{
    X11FocusModel, X11WindowSnapshot, classify_x11_window, classify_x11_window_full,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct X11DumpFixture {
    snapshot: X11WindowSnapshot,
    expected_base_decision: WindowDecision,
    expected_effective_decision: WindowDecision,
    expected_focus_model: X11FocusModel,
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
fn all_sanitized_x11_dumps_classify_and_resolve_icccm_focus_models() {
    let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("x11-dumps");
    let mut files = Vec::new();
    collect_json_files(&fixtures_root, &mut files);
    files.sort();

    assert!(
        files.len() >= 18,
        "expected >= 18 sanitized x11-dump fixtures under {}, found {}",
        fixtures_root.display(),
        files.len()
    );

    let mut tile = 0usize;
    let mut float = 0usize;
    let mut fullscreen = 0usize;
    let mut ignore = 0usize;

    for path in &files {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => panic!("failed to read '{}': {err}", path.display()),
        };
        let parsed: X11DumpFixture = match serde_json::from_str(&raw) {
            Ok(f) => f,
            Err(err) => panic!("failed to parse '{}': {err}", path.display()),
        };

        let full = classify_x11_window_full(&parsed.snapshot);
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
            classify_x11_window(&parsed.snapshot),
            parsed.expected_effective_decision,
            "classify_x11_window mismatch in {}",
            path.display()
        );
        assert_eq!(
            full.focus_model,
            parsed.expected_focus_model,
            "focus_model mismatch in {}",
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

    assert!(tile >= 4 && float >= 5 && fullscreen >= 1 && ignore >= 6);
}
