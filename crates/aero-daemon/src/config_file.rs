//! Shared disk operations for the native configuration editors.
use aero_daemon::{LoadedConfigSource, load_config_source_blocking};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub(super) type Result<T> = std::result::Result<T, String>;

pub(super) struct Document {
    pub(super) file: PathBuf,
    target: PathBuf,
    pub(super) original: LoadedConfigSource,
    explicit: bool,
    pub(super) tabs: bool,
}

pub(super) fn io<T>(result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| e.to_string())
}

impl Document {
    pub(super) fn open(path: Option<&Path>, explicit: bool, tabs: bool) -> Result<Self> {
        let original = load_config_source_blocking(if explicit { path } else { None })?;
        if original.active_path.as_deref() != path || explicit && path.is_none() {
            return Err("The active config path changed. Reload Config and try again.".into());
        }
        let (file, target) = if let Some(path) = path {
            (path.to_owned(), io(fs::canonicalize(path))?)
        } else {
            let home = std::env::var_os("HOME")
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

    pub(super) fn check_source(&self) -> Result<()> {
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

    pub(super) fn persist_validated(&self, raw: &str) -> Result<()> {
        self.check_source()?;
        let mut temp = io(NamedTempFile::new_in(
            self.target.parent().ok_or("Missing config directory")?,
        ))?;
        io(temp.write_all(raw.as_bytes()))?;
        if self.original.active_path.is_some() {
            let metadata = io(fs::metadata(&self.target))?;
            if !metadata.is_file() || metadata.permissions().readonly() {
                return Err("Choose a writable configuration file.".into());
            }
            io(temp.as_file().set_permissions(metadata.permissions()))?;
        }
        io(temp.as_file().sync_all())?;
        self.check_source()?;
        if self.original.active_path.is_some() {
            temp.persist(&self.target).map_err(|e| e.to_string())?;
        } else {
            temp.persist_noclobber(&self.target)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}
