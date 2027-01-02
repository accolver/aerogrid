//! Chromium uses the same window ID scheme for PWAs and extensions. Only
//! recognize IDs backed by an extension directory in the matching profile.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fd::OwnedFd;
use rustix::fs::{Dir, FileType, Mode, OFlags, open, openat};

const BROWSERS: [(&str, &str, &str); 4] = [
    ("brave", "BraveSoftware/Brave-Browser", "com.brave.Browser"),
    ("chrome", "google-chrome", "com.google.Chrome"),
    ("chromium", "chromium", "org.chromium.Chromium"),
    ("msedge", "microsoft-edge", "com.microsoft.Edge"),
];
const FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

pub(super) async fn discover() -> BTreeSet<String> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return BTreeSet::new();
    };
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let task = tokio::task::spawn_blocking(move || scan(&home, &config));
    tokio::time::timeout(Duration::from_millis(250), task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

// All components below the trusted roots are opened relative to their parent.
fn descend(parent: &OwnedFd, path: &str) -> Option<OwnedFd> {
    let mut parts = path.split('/');
    let mut fd = openat(parent, parts.next()?, FLAGS, Mode::empty()).ok()?;
    for part in parts {
        fd = openat(&fd, part, FLAGS, Mode::empty()).ok()?;
    }
    Some(fd)
}

pub(crate) fn scan(home: &Path, config: &Path) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let native = open(config, FLAGS, Mode::empty()).ok();
    let flatpak = open(home, FLAGS, Mode::empty())
        .ok()
        .and_then(|fd| descend(&fd, ".var/app"));
    for (browser, dir, package) in BROWSERS {
        if let Some(root) = native.as_ref().and_then(|fd| descend(fd, dir)) {
            profiles(&root, browser, &mut ids);
        }
        if let Some(root) = flatpak
            .as_ref()
            .and_then(|fd| descend(fd, &format!("{package}/config/{dir}")))
        {
            profiles(&root, &format!("{package}.flextop.{browser}"), &mut ids);
        }
    }
    ids
}

fn profiles(root: &OwnedFd, prefix: &str, ids: &mut BTreeSet<String>) {
    let Ok(entries) = Dir::read_from(root) else {
        return;
    };
    for entry in entries.take(512).flatten() {
        let Ok(profile) = entry.file_name().to_str() else {
            continue;
        };
        if profile != "Default"
            && !profile.strip_prefix("Profile ").is_some_and(|n| {
                !n.is_empty() && n.len() <= 10 && n.bytes().all(|c| c.is_ascii_digit())
            })
        {
            continue;
        }
        let Some(dir) = descend(root, &format!("{profile}/Extensions")) else {
            continue;
        };
        let Ok(extensions) = Dir::new(dir) else {
            continue;
        };
        let suffix = profile.replace(' ', "_");
        for extension in extensions.take(512).flatten() {
            let Ok(id) = extension.file_name().to_str() else {
                continue;
            };
            if extension.file_type() == FileType::Directory
                && id.len() == 32
                && id.bytes().all(|c| (b'a'..=b'p').contains(&c))
            {
                // Only the Flatpak package disambiguates Chromium's `chrome` alias.
                let alias = (prefix == "org.chromium.Chromium.flextop.chromium")
                    .then_some("org.chromium.Chromium.flextop.chrome");
                for name in [Some(prefix), alias].into_iter().flatten() {
                    if ids.len() >= 4096 {
                        return;
                    }
                    ids.insert(format!("{name}-{id}-{suffix}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_symlinked_profile_extension_and_invalid_ids() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().join("chromium");
        let dir = root.join("Default/Extensions");
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        std::fs::create_dir_all(dir.join(id))?;
        std::fs::create_dir_all(dir.join("not-an-id"))?;
        std::os::unix::fs::symlink(root.join("Default"), root.join("Profile 1"))?;
        std::os::unix::fs::symlink(dir.join(id), dir.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"))?;
        assert_eq!(
            scan(home.path(), home.path()),
            BTreeSet::from([format!("chromium-{id}-Default")]),
            "native Chromium must not claim Chrome's unqualified ID"
        );
        Ok(())
    }
}
