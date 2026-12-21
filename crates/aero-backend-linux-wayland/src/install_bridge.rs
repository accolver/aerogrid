//! Embedded GNOME Shell & KDE Plasma 6 compositor bridge installer (`aerospace install-bridge`,
//! `TDD.md §8.3, §11`, `R2-H7`).
//!
//! Embeds bridge sources directly via `include_str!` so installed binaries never depend on an
//! external source checkout, refuses symlinks at every ancestor and target path component using
//! Linux `openat(..., O_DIRECTORY | O_NOFOLLOW)` + `O_EXCL` atomic writes (`R1-H5`), and creates
//! non-clobbering `0600` conflict backup snapshots when `--resolve-conflicts` is requested.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static INSTALL_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Canonical GNOME Shell extension UUID (`bridges/gnome-shell/metadata.json`).
pub const GNOME_EXTENSION_UUID: &str = "aerospace-rs@aerospace-rs.io";
/// Canonical KDE Plasma 6 `KWin` script plugin ID (`bridges/kwin-plasma6/metadata.json`).
pub const KDE_SCRIPT_ID: &str = "aerospace-rs";

const GNOME_METADATA_JSON: &str = include_str!("../../../bridges/gnome-shell/metadata.json");
const GNOME_COMPAT_JS: &str = include_str!("../../../bridges/gnome-shell/compat.js");
const GNOME_PROTOCOL_JS: &str = include_str!("../../../bridges/gnome-shell/protocol.js");
const GNOME_EXTENSION_JS: &str = include_str!("../../../bridges/gnome-shell/extension.js");

const KDE_METADATA_JSON: &str = include_str!("../../../bridges/kwin-plasma6/metadata.json");
const KDE_MAIN_QML: &str = include_str!("../../../bridges/kwin-plasma6/contents/ui/main.qml");

/// Target bridge requested via `aerospace install-bridge <gnome|kde|auto>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallBridgeTarget {
    Auto,
    Gnome,
    Kde,
}

/// Summary of an `install-bridge` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallBridgeReport {
    pub target: InstallBridgeTarget,
    pub install_dir: PathBuf,
    pub files_written: Vec<PathBuf>,
    pub dry_run: bool,
    pub notes: Vec<String>,
}

/// Resolves `$XDG_DATA_HOME` (honoring absolute env override, else `$HOME/.local/share`).
pub fn resolve_xdg_data_home() -> Result<PathBuf, String> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Ok(p);
        }
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| "HOME is unset or non-absolute".to_owned())?;
    Ok(home.join(".local").join("share"))
}

/// Installs the embedded GNOME Shell 46-51 extension into
/// `<data_home>/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/`.
pub fn install_gnome_bridge(
    data_home: &Path,
    resolve_conflicts: bool,
    dry_run: bool,
) -> Result<InstallBridgeReport, String> {
    let root_components = ["gnome-shell", "extensions", GNOME_EXTENSION_UUID];
    let ext_dir = data_home
        .join("gnome-shell")
        .join("extensions")
        .join(GNOME_EXTENSION_UUID);
    let files = [
        (&[][..], "metadata.json", GNOME_METADATA_JSON),
        (&[][..], "compat.js", GNOME_COMPAT_JS),
        (&[][..], "protocol.js", GNOME_PROTOCOL_JS),
        (&[][..], "extension.js", GNOME_EXTENSION_JS),
    ];
    let written = write_bridge_tree(data_home, &root_components, &files, dry_run)?;
    let mut notes = vec![format!(
        "Enable with: gnome-extensions enable {GNOME_EXTENSION_UUID} (on Wayland, log out/in once if GNOME Shell has not scanned the extension yet)."
    )];
    if resolve_conflicts {
        notes.push(backup_conflicts_snapshot(
            InstallBridgeTarget::Gnome,
            data_home,
            dry_run,
        ));
    }
    Ok(InstallBridgeReport {
        target: InstallBridgeTarget::Gnome,
        install_dir: ext_dir,
        files_written: written,
        dry_run,
        notes,
    })
}

/// Installs the embedded KDE Plasma 6 `KWin` `declarativescript` into
/// `<data_home>/kwin/scripts/aerospace-rs/`.
pub fn install_kde_bridge(
    data_home: &Path,
    resolve_conflicts: bool,
    dry_run: bool,
) -> Result<InstallBridgeReport, String> {
    let root_components = ["kwin", "scripts", KDE_SCRIPT_ID];
    let script_dir = data_home.join("kwin").join("scripts").join(KDE_SCRIPT_ID);
    let files = [
        (&[][..], "metadata.json", KDE_METADATA_JSON),
        (&["contents", "ui"][..], "main.qml", KDE_MAIN_QML),
    ];
    let written = write_bridge_tree(data_home, &root_components, &files, dry_run)?;
    let mut notes = vec![
        "Enable with: kwriteconfig6 --file kwinrc --group Plugins --key aerospace-rsEnabled true && gdbus call --session --dest org.kde.KWin --object-path /KWin --method org.kde.KWin.reconfigure (or qdbus6 org.kde.KWin /KWin reconfigure; on Plasma 6.8+, log out and back in if KWin does not activate the new script immediately)."
            .to_owned(),
    ];
    if resolve_conflicts {
        notes.push(backup_conflicts_snapshot(
            InstallBridgeTarget::Kde,
            data_home,
            dry_run,
        ));
    }
    Ok(InstallBridgeReport {
        target: InstallBridgeTarget::Kde,
        install_dir: script_dir,
        files_written: written,
        dry_run,
        notes,
    })
}

fn backup_conflicts_snapshot(
    target: InstallBridgeTarget,
    data_home: &Path,
    dry_run: bool,
) -> String {
    let label = match target {
        InstallBridgeTarget::Gnome => "gnome-keybindings",
        InstallBridgeTarget::Kde => "kde-kglobalshortcutsrc",
        InstallBridgeTarget::Auto => "wayland-shortcuts",
    };
    let backup_dir = resolve_state_backup_dir(data_home);
    let filename = format!(
        "conflicts-backup-{label}-{}-{}.txt",
        std::process::id(),
        INSTALL_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let backup_path = backup_dir.join(&filename);
    if dry_run {
        return format!(
            "[dry-run] Would write non-clobbering 0600 conflict snapshot to '{}'",
            backup_path.display()
        );
    }

    let snapshot_body = collect_conflict_snapshot_body(target);
    #[cfg(target_os = "linux")]
    let write_res = aero_backend_linux_common::fs_sec::linux::create_exclusive_file_0600(
        &backup_dir,
        &filename,
        snapshot_body.as_bytes(),
    )
    .map(|_| ());
    #[cfg(not(target_os = "linux"))]
    let write_res = fs::create_dir_all(&backup_dir).and_then(|()| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, snapshot_body.as_bytes()))
    });

    match write_res {
        Ok(()) => format!(
            "Saved non-clobbering 0600 conflict snapshot to '{}'; review before changing stock compositor bindings.",
            backup_path.display()
        ),
        Err(err) => format!(
            "Could not write conflict backup snapshot '{}': {err}",
            backup_path.display()
        ),
    }
}

fn resolve_state_backup_dir(fallback_base: &Path) -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return p.join("aerospace-rs");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(home);
        if p.is_absolute() {
            return p.join(".local").join("state").join("aerospace-rs");
        }
    }
    fallback_base.join("aerospace-rs-backups")
}

fn collect_conflict_snapshot_body(target: InstallBridgeTarget) -> String {
    use std::fmt::Write as _;

    match target {
        InstallBridgeTarget::Gnome => {
            let mut body = String::from(
                "# AeroGrid GNOME Keybindings Conflict Backup Snapshot\n# Restore with: dconf load /org/gnome/desktop/wm/keybindings/ < <this-file>\n",
            );
            let out = aero_backend_linux_common::volume::run_bounded_command(
                "dconf",
                &["dump", "/org/gnome/desktop/wm/keybindings/"],
                std::time::Duration::from_secs(2),
            );
            match out {
                Ok(res) if res.success => body.push_str(&res.stdout),
                Ok(res) => {
                    let _ = writeln!(
                        body,
                        "# dconf dump exited {:?}: {}",
                        res.exit_code,
                        res.stderr.trim()
                    );
                }
                Err(err) => {
                    let _ = writeln!(body, "# dconf unavailable: {err}");
                }
            }
            body
        }
        InstallBridgeTarget::Kde => {
            let mut body =
                String::from("# AeroGrid KDE kglobalshortcutsrc Conflict Backup Snapshot\n");
            let cfg_path = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| {
                    std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .map(|h| h.join(".config"))
                })
                .map(|d| d.join("kglobalshortcutsrc"));
            match cfg_path.and_then(|p| fs::read_to_string(p).ok()) {
                Some(raw) => body.push_str(&raw),
                None => body.push_str("# ~/.config/kglobalshortcutsrc not found\n"),
            }
            body
        }
        InstallBridgeTarget::Auto => "# AeroGrid conflict snapshot\n".to_owned(),
    }
}

fn write_bridge_tree(
    data_home: &Path,
    root_components: &[&str],
    files: &[(&[&str], &str, &str)],
    dry_run: bool,
) -> Result<Vec<PathBuf>, String> {
    if !data_home.is_absolute() {
        return Err(format!(
            "refusing non-absolute bridge install path '{}'",
            data_home.display()
        ));
    }
    // Check `data_home` and EVERY ancestor component in `root_components` (`R1-H5`)!
    reject_symlink_chain(data_home, root_components)?;

    let mut root = data_home.to_path_buf();
    for comp in root_components {
        root.push(comp);
    }

    let mut out = Vec::with_capacity(files.len());
    for &(sub_dirs, filename, content) in files {
        let mut all_dirs: Vec<&str> = Vec::with_capacity(root_components.len() + sub_dirs.len());
        all_dirs.extend_from_slice(root_components);
        all_dirs.extend_from_slice(sub_dirs);
        reject_symlink_chain(data_home, &all_dirs)?;

        let mut dest = root.clone();
        for sub in sub_dirs {
            dest.push(sub);
        }
        dest.push(filename);
        reject_symlink_path(&dest)?;

        if !dry_run {
            #[cfg(target_os = "linux")]
            {
                aero_backend_linux_common::fs_sec::linux::write_atomic_0644_in_dir_chain(
                    data_home,
                    &all_dirs,
                    filename,
                    content.as_bytes(),
                )
                .map_err(|err| {
                    format!(
                        "failed securely installing bridge file '{}': {err}",
                        dest.display()
                    )
                })?;
            }
            #[cfg(not(target_os = "linux"))]
            {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        format!(
                            "failed creating bridge directory '{}': {err}",
                            parent.display()
                        )
                    })?;
                }
                let seq = INSTALL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = dest.with_extension(format!("tmp.{}.{seq}", std::process::id()));
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)
                    .and_then(|mut f| std::io::Write::write_all(&mut f, content.as_bytes()))
                    .map_err(|err| {
                        format!("failed writing temp bridge file '{}': {err}", tmp.display())
                    })?;
                if let Err(err) = fs::rename(&tmp, &dest) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!(
                        "failed installing bridge file '{}': {err}",
                        dest.display()
                    ));
                }
            }
        }
        out.push(dest);
    }
    Ok(out)
}

fn reject_symlink_chain(base: &Path, components: &[&str]) -> Result<(), String> {
    reject_symlink_path(base)?;
    let mut cur = base.to_path_buf();
    for comp in components {
        cur.push(comp);
        reject_symlink_path(&cur)?;
    }
    Ok(())
}

fn reject_symlink_path(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write through symlink '{}'",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn install_gnome_and_kde_bridges_write_embedded_files_and_reject_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let g = install_gnome_bridge(tmp.path(), false, false).expect("install gnome");
        assert_eq!(g.files_written.len(), 4);
        assert!(g.install_dir.join("extension.js").is_file());
        assert!(g.install_dir.join("compat.js").is_file());
        assert!(g.install_dir.join("protocol.js").is_file());
        assert!(g.install_dir.join("metadata.json").is_file());

        let k = install_kde_bridge(tmp.path(), false, false).expect("install kde");
        assert_eq!(k.files_written.len(), 2);
        assert!(k.install_dir.join("metadata.json").is_file());
        assert!(k.install_dir.join("contents/ui/main.qml").is_file());

        // Dry run writes nothing to a clean directory
        let tmp2 = tempfile::tempdir().expect("tempdir 2");
        let dry = install_gnome_bridge(tmp2.path(), false, true).expect("dry run");
        assert_eq!(dry.files_written.len(), 4);
        assert!(!dry.install_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn install_bridge_refuses_symlinked_target_file() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ext_dir = tmp
            .path()
            .join("gnome-shell")
            .join("extensions")
            .join(GNOME_EXTENSION_UUID);
        fs::create_dir_all(&ext_dir).expect("mkdir");
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"do-not-overwrite").expect("write victim");
        symlink(&victim, ext_dir.join("extension.js")).expect("symlink");

        let err =
            install_gnome_bridge(tmp.path(), false, false).expect_err("must refuse symlink target");
        assert!(err.contains("symlink"));
        assert_eq!(
            fs::read_to_string(&victim).expect("read victim"),
            "do-not-overwrite"
        );

        // Ancestor symlink (`gnome-shell` itself symlinked outside `data_home`) MUST be refused (`R1-H5`)!
        let tmp_anc = tempfile::tempdir().expect("tempdir anc");
        let outside = tempfile::tempdir().expect("outside");
        symlink(outside.path(), tmp_anc.path().join("gnome-shell")).expect("ancestor symlink");
        assert!(install_gnome_bridge(tmp_anc.path(), false, false).is_err());
    }
}
