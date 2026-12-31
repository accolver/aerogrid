//! Shared disk operations for the native configuration editors.
use crate::{LoadedConfigSource, load_config_source_blocking};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug)]
pub struct Document {
    pub file: PathBuf,
    target: PathBuf,
    pub original: LoadedConfigSource,
    explicit: bool,
    pub tabs: bool,
}

pub fn io<T>(result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| e.to_string())
}

impl Document {
    #[must_use]
    pub fn is_legacy(&self) -> bool {
        [&self.file, &self.target].iter().any(|path| {
            path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.eq_ignore_ascii_case("aerospace.toml")
                    || n.eq_ignore_ascii_case(".aerospace.toml")
            })
        })
    }

    pub fn open(path: Option<&Path>, explicit: bool, tabs: bool) -> Result<Self> {
        let original = load_config_source_blocking(if explicit { path } else { None })?;
        if original.active_path.as_deref() != path || explicit && path.is_none() {
            return Err("The active config path changed. Reload Config and try again.".into());
        }
        let (file, target) = if let Some(path) = path {
            (path.to_owned(), io(fs::canonicalize(path))?)
        } else {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .ok_or("No home directory")?;
            let file = home.join(".aerogrid.toml");
            (file.clone(), file)
        };
        Ok(Self {
            file,
            target,
            original,
            explicit,
            tabs,
        })
    }

    pub fn check_source(&self) -> Result<()> {
        let current = Self::open(
            self.original.active_path.as_deref(),
            self.explicit,
            self.tabs,
        )?;
        if current.file != self.file
            || current.target != self.target
            || current.original.content_hash != self.original.content_hash
        {
            return Err("The config changed on disk. Reopen it before saving.".into());
        }
        Ok(())
    }

    pub fn persist_validated(&self, raw: &str) -> Result<()> {
        self.replace(raw, &self.target, self.original.active_path.is_some())
    }

    /// Keep `AeroSpace`'s copy usable when the user opts into AeroGrid-only keys.
    pub fn copy_to_native(&self, raw: &str) -> Result<PathBuf> {
        if self.explicit {
            return Err("An explicit legacy path is active. Switch --config-path to an AeroGrid file before adding these settings.".into());
        }
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or("No home directory")?;
        let path = home.join(".aerogrid.toml");
        self.replace(raw, &path, false)?;
        Ok(path)
    }

    fn replace(&self, raw: &str, target: &Path, overwrite: bool) -> Result<()> {
        // Lock a stable sibling, not the file being replaced. A stale lock file is
        // harmless: the OS releases the actual lock on close or process death.
        let mut lock_name = target.as_os_str().to_os_string();
        lock_name.push(".aerogrid.lock");
        let writer = io(fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_name))?;
        writer
            .try_lock()
            .map_err(|e| format!("Another editor is saving this file: {e}"))?;
        self.check_source()?;
        let mut temp = io(NamedTempFile::new_in(
            target.parent().ok_or("Missing config directory")?,
        ))?;
        io(temp.write_all(raw.as_bytes()))?;
        if overwrite {
            let metadata = io(fs::metadata(target))?;
            if !metadata.is_file() || metadata.permissions().readonly() {
                return Err("Choose a writable configuration file.".into());
            }
            io(temp.as_file().set_permissions(metadata.permissions()))?;
        }
        io(temp.as_file().sync_all())?;
        self.check_source()?;
        if overwrite {
            temp.persist(target).map_err(|e| e.to_string())?;
        } else {
            temp.persist_noclobber(target).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competing_drafts_and_external_changes_never_overwrite_the_winner() -> Result<()> {
        let dir = io(tempfile::tempdir())?;
        let path = dir.path().join("settings.toml");
        io(fs::write(&path, "config-version = 2\n"))?;
        let open = || Document::open(Some(&path), true, false);
        let first = open()?;
        let second = open()?;
        let lock = io(fs::File::create(
            dir.path().join("settings.toml.aerogrid.lock"),
        ))?;
        lock.try_lock().map_err(|e| e.to_string())?;
        assert!(first.persist_validated("# busy").is_err());
        drop(lock);
        first.persist_validated("# saved")?;
        assert!(second.persist_validated("# stale").is_err());
        assert_eq!(io(fs::read_to_string(&path))?, "# saved");
        let fresh = open()?;
        io(fs::write(&path, "# external"))?;
        assert!(fresh.persist_validated("# superseded").is_err());
        assert_eq!(io(fs::read_to_string(path))?, "# external");
        Ok(())
    }
}
