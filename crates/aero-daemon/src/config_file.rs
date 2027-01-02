//! Shared disk operations for the native configuration editors.
use crate::LoadedConfigSource;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub type Result<T> = std::result::Result<T, String>;

// On Unix a concurrently spawned child can still hold a duplicate of the
// open file description between fork and exec. Release on every return path.
struct WriterLock(fs::File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Debug)]
pub struct Document {
    pub file: PathBuf,
    target: PathBuf,
    pub original: LoadedConfigSource,
    explicit: bool,
    limit: Option<u64>,
    pub tabs: bool,
}

pub fn io<T>(result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| e.to_string())
}

/// Opens `path` in the system's default text editor without blocking the caller.
pub fn open_in_external_editor(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut child = io(std::process::Command::new("/usr/bin/open")
            .arg("-t")
            .arg("--")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn())?;
        let _ = std::thread::Builder::new()
            .name("reap-external-editor".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let safe_path = fs::canonicalize(path).unwrap_or_else(|_| {
            if path.is_relative() {
                Path::new(".").join(path)
            } else {
                path.to_owned()
            }
        });
        let mut child = io(std::process::Command::new("xdg-open")
            .arg(&safe_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn())?;
        let _ = std::thread::Builder::new()
            .name("reap-external-editor".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
    }
    #[cfg(windows)]
    {
        let owned = path.to_owned();
        io(std::thread::Builder::new()
            .name("open-config-editor".into())
            .spawn(move || {
                aero_backend_windows::open_config_file(Some(&owned));
            }))?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err("Opening external editor is unsupported on this platform".into())
    }
}

fn native_destination() -> Result<PathBuf> {
    crate::config_discovery::config_home_dir()
        .map(|home| home.join(".aerogrid.toml"))
        .ok_or_else(|| "No home directory".into())
}

impl Document {
    pub(crate) fn has_canonical_path(&self) -> bool {
        self.file.as_os_str() == self.target.as_os_str()
    }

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
        Self::load(path, explicit, tabs, None)
    }

    pub(crate) fn load(
        path: Option<&Path>,
        explicit: bool,
        tabs: bool,
        limit: Option<u64>,
    ) -> Result<Self> {
        let original =
            crate::config_discovery::load_source(if explicit { path } else { None }, limit)?;
        if original.active_path.as_deref() != path || explicit && path.is_none() {
            return Err(
                "The active config path changed. Run `aerogrid reload-config` and try again."
                    .into(),
            );
        }
        let (file, target) = if let Some(path) = path {
            (path.to_owned(), io(fs::canonicalize(path))?)
        } else {
            let file = native_destination()?;
            (file.clone(), file)
        };
        Ok(Self {
            file,
            target,
            original,
            explicit,
            limit,
            tabs,
        })
    }

    pub fn check_source(&self) -> Result<()> {
        let current = Self::load(
            self.original.active_path.as_deref(),
            self.explicit,
            self.tabs,
            self.limit,
        )?;
        if current.file != self.file
            || current.target != self.target
            || current.original.content_hash != self.original.content_hash
        {
            return Err("The config changed on disk. Reopen it before saving.".into());
        }
        Ok(())
    }

    pub(crate) fn revision(&self) -> Result<String> {
        let mut hash = blake3::Hasher::new();
        hash.update(&[u8::from(self.original.active_path.is_some())]);
        let parent = io(fs::canonicalize(
            self.target.parent().ok_or("Missing config directory")?,
        ))?;
        for path in [&self.file, &parent, &self.target] {
            let bytes = path.as_os_str().as_encoded_bytes();
            hash.update(&bytes.len().to_le_bytes());
            hash.update(bytes);
        }
        hash.update(&self.original.content_hash);
        Ok(hash.finalize().to_hex().to_string())
    }

    pub fn persist_validated(&self, raw: &str) -> Result<()> {
        self.persist_guarded(raw, || true)
    }

    /// The one-shot permit must be nonblocking: it runs under the editor lock,
    /// after staging and revalidating the source, immediately before replacement.
    pub(crate) fn persist_guarded(&self, raw: &str, permit: impl FnOnce() -> bool) -> Result<()> {
        self.replace(
            raw,
            &self.target,
            self.original.active_path.is_some(),
            permit,
        )
    }

    /// Keep `AeroSpace`'s copy usable when the user opts into AeroGrid-only keys.
    pub fn copy_to_native(&self, raw: &str) -> Result<PathBuf> {
        if self.explicit {
            return Err("An explicit legacy path is active. Switch --config-path to an AeroGrid file before adding these settings.".into());
        }
        let path = native_destination()?;
        self.replace(raw, &path, false, || true)?;
        Ok(path)
    }

    fn replace(
        &self,
        raw: &str,
        target: &Path,
        overwrite: bool,
        permit: impl FnOnce() -> bool,
    ) -> Result<()> {
        // Lock a stable sibling, not the file being replaced. A stale lock file is
        // harmless: the OS releases the lock when the last descriptor closes.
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
        let _lock = WriterLock(writer);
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
        if !permit() {
            return Err("Edit expired. Try again.".into());
        }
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

    #[cfg(unix)]
    #[test]
    fn duplicate_descriptor_does_not_extend_the_save_lock() -> Result<()> {
        let file = io(tempfile::NamedTempFile::new())?;
        let writer = io(fs::File::open(file.path()))?;
        writer.try_lock().map_err(|e| e.to_string())?;
        let _duplicate = io(writer.try_clone())?;
        drop(WriterLock(writer));
        file.as_file().try_lock().map_err(|e| e.to_string())
    }

    #[test]
    fn revoked_permit_is_checked_with_writer_lock_held() -> Result<()> {
        let dir = io(tempfile::tempdir())?;
        let file = dir.path().join("config.toml");
        io(fs::write(&file, "# original"))?;
        let doc = Document::open(Some(&file), true, false)?;
        let mut checked = false;
        let result = doc.persist_guarded("# revoked", || {
            checked = true;
            assert!(doc.persist_validated("# competing").is_err());
            false
        });
        assert!(checked && result.is_err());
        assert_eq!(io(fs::read_to_string(&file))?, "# original");
        doc.persist_validated("# permitted")?;
        assert_eq!(io(fs::read_to_string(file))?, "# permitted");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn native_destination_without_home_uses_account_directory() -> Result<()> {
        // Resolve only: the account directory is not a test sandbox.
        if std::env::var_os("HOME").is_none() {
            let home = io(aero_ipc::unix_sec::resolve_current_user_home_dir())?;
            assert_eq!(native_destination()?, home.join(".aerogrid.toml"));
            return Ok(());
        }
        let status = io(std::process::Command::new(io(std::env::current_exe())?)
            .env_remove("HOME")
            .args([
                "--exact",
                "config_file::tests::native_destination_without_home_uses_account_directory",
            ])
            .status())?;
        assert!(status.success());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn discovered_legacy_copy_preserves_source_and_reopens_native() -> Result<()> {
        const MARKER: &str = "AEROGRID_TEST_MIGRATION_HOME";
        if let Some(dir) = std::env::var_os(MARKER) {
            let home = PathBuf::from(dir);
            let native = home.join(".aerogrid.toml");
            assert_eq!(native_destination()?, native);
            let doc = Document::open(None, false, false)?;
            assert_eq!(doc.file, native);
            let legacy = home.join(".aerospace.toml");
            io(fs::File::create_new(&legacy))?;
            let source = Document::open(Some(&legacy), false, false)?;
            assert_eq!(source.copy_to_native("# migrated")?, native);
            assert!(source.copy_to_native("# stale").is_err());
            let reopened = Document::open(Some(&native), false, false)?;
            assert_eq!(reopened.original.raw_toml, "# migrated");
            assert_eq!(io(fs::read_to_string(legacy))?, "");
            return Ok(());
        }
        let dir = io(tempfile::tempdir())?;
        let status = io(std::process::Command::new(io(std::env::current_exe())?)
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env(MARKER, dir.path())
            .args([
                "--exact",
                "config_file::tests::discovered_legacy_copy_preserves_source_and_reopens_native",
            ])
            .status())?;
        assert!(status.success());
        assert_eq!(
            io(fs::read_to_string(dir.path().join(".aerogrid.toml")))?,
            "# migrated"
        );
        Ok(())
    }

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
        io(lock.unlock())?;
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
