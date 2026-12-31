use super::{Result, Settings, Snapshot, TargetProfile, io};
use std::fs;

#[test]
fn legacy_overlay_edits_require_migration_even_without_app_rules() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerospace.toml");
    let original = "config-version = 2\n";
    io(fs::write(&path, original))?;
    #[cfg(unix)]
    let selected = {
        let link = dir.path().join(".aerogrid.toml");
        io(std::os::unix::fs::symlink(&path, &link))?;
        link
    };
    #[cfg(not(unix))]
    let selected = path.clone();
    let snapshot = Snapshot {
        profile: TargetProfile::LinuxX11,
        path: Some(selected),
        explicit: true,
        native_tabs: false,
        workspaces: Vec::new(),
        apps: Vec::new(),
        quick: None,
    };
    for edit in [
        "[os.linux]\nauto-reload-config = true",
        "[os.linux.mode.main.binding]\nalt-m = 'workspace M'",
    ] {
        let mut editor = Settings::open(snapshot.clone(), None)?;
        editor.raw = Some(format!("{original}{edit}\n"));
        editor.save(false)?;
        assert!(editor.confirm_copy);
        assert!(
            editor.save(true).is_err(),
            "explicit legacy path must be switched by the user"
        );
        assert_eq!(io(fs::read_to_string(&path))?, original);
    }
    Ok(())
}
