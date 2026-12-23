//! Safe `#![forbid(unsafe_code)]` private filesystem helpers for Linux sockets, state files,
//! and exclusive recovery scripts (`TDD.md §8.3, §10.2`, `R2-C2`, `R2-C5`).

use std::io;
use std::path::{Component, Path};

/// Validates that `filename` is a single safe path component (no `/`, `..`, `.`, or NUL).
pub fn validate_single_filename(filename: &str) -> io::Result<()> {
    if filename.is_empty() || filename.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filename must be non-empty and free of NUL bytes",
        ));
    }
    let mut comps = Path::new(filename).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a single filename component, got '{filename}'"),
        )),
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use std::io::{self, Write};
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustix::fs::{
        AtFlags, CWD, Mode, OFlags, chmodat, fstat, mkdir, mkdirat, openat, renameat, statat,
        unlinkat,
    };
    use rustix::process::geteuid;

    use super::validate_single_filename;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    /// Walks/creates each `component` under `base` strictly using
    /// `mkdirat` + `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` so an attacker-planted
    /// symlink at ANY intermediate path segment is rejected (`R1-H5`).
    pub fn open_dir_chain_nofollow(
        base: &Path,
        components: &[&str],
        dir_mode: Mode,
    ) -> io::Result<OwnedFd> {
        if !base.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("base dir '{}' must be absolute", base.display()),
            ));
        }
        std::fs::create_dir_all(base)?;
        let mut dir_fd = openat(
            CWD,
            base,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;

        for &comp in components {
            validate_single_filename(comp)?;
            match mkdirat(&dir_fd, comp, dir_mode) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(err) => return Err(io::Error::from(err)),
            }
            dir_fd = openat(
                &dir_fd,
                comp,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
        }
        Ok(dir_fd)
    }

    /// Atomically writes `contents` to `filename` inside an already-verified `dir_fd` using an
    /// `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC` temp file with a monotonic sequence suffix +
    /// `renameat`. Refuses to overwrite a pre-existing symlink at `filename` (`R1-H5`, `R2-M3`).
    pub fn write_atomic_file_in_dirfd(
        dir_fd: &OwnedFd,
        filename: &str,
        file_mode: Mode,
        contents: &[u8],
    ) -> io::Result<()> {
        validate_single_filename(filename)?;
        match statat(dir_fd, filename, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                // `S_IFMT == 0o170000`, `S_IFLNK == 0o120000`
                if (st.st_mode & 0o170_000) == 0o120_000 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("refusing to overwrite symlink '{filename}'"),
                    ));
                }
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(err) => return Err(io::Error::from(err)),
        }

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{filename}.tmp.{}.{seq}", std::process::id());
        let fd = openat(
            dir_fd,
            &tmp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            file_mode,
        )
        .map_err(io::Error::from)?;
        let mut file = std::fs::File::from(fd);
        if let Err(err) = file.write_all(contents).and_then(|()| file.flush()) {
            drop(file);
            let _ = unlinkat(dir_fd, &tmp_name, AtFlags::empty());
            return Err(err);
        }
        drop(file);
        if let Err(err) = renameat(dir_fd, &tmp_name, dir_fd, filename) {
            let _ = unlinkat(dir_fd, &tmp_name, AtFlags::empty());
            return Err(io::Error::from(err));
        }
        Ok(())
    }

    /// Ensures `dir` exists with mode `0700`, opens it with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`,
    /// and verifies ownership (`st_uid == geteuid()`) and private permissions (`mode & 0o077 == 0`).
    pub fn open_private_dir_0700(dir: &Path) -> io::Result<OwnedFd> {
        if !dir.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("private dir '{}' must be absolute", dir.display()),
            ));
        }
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match mkdir(dir, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
        let fd = openat(
            CWD,
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let stat = fstat(&fd).map_err(io::Error::from)?;
        let euid = geteuid().as_raw();
        if stat.st_uid != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "private dir '{}' owned by uid {} (expected {})",
                    dir.display(),
                    stat.st_uid,
                    euid
                ),
            ));
        }
        if (stat.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "private dir '{}' has permissive mode {:04o} (expected 0700)",
                    dir.display(),
                    stat.st_mode & 0o7777
                ),
            ));
        }
        Ok(fd)
    }

    /// Validates `dir` as private `0700`, safely `unlinkat`s only `filename` (never touching
    /// `s.lock` or any other file!), and returns the verified directory FD + full socket path
    /// (`R2-C2`).
    pub fn prepare_private_socket_path(
        dir: &Path,
        filename: &str,
    ) -> io::Result<(OwnedFd, PathBuf)> {
        validate_single_filename(filename)?;
        let dir_fd = open_private_dir_0700(dir)?;
        match unlinkat(&dir_fd, filename, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
        Ok((dir_fd, dir.join(filename)))
    }

    /// Sets mode `0600` on `filename` relative to an already-verified private `dir_fd`.
    pub fn chmod_0600_in_dir(dir_fd: &OwnedFd, filename: &str) -> io::Result<()> {
        validate_single_filename(filename)?;
        chmodat(dir_fd, filename, Mode::RUSR | Mode::WUSR, AtFlags::empty())
            .map_err(io::Error::from)
    }

    /// Unlinks `filename` inside a verified private `dir_fd` (ignoring `ENOENT`).
    pub fn unlink_in_dir(dir_fd: &OwnedFd, filename: &str) -> io::Result<()> {
        validate_single_filename(filename)?;
        match unlinkat(dir_fd, filename, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    /// Creates a brand-new `0600` regular file inside `dir` using
    /// `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC` (refusing any pre-existing file or symlink).
    /// Used for KDE `--recover-only` one-shot `KWin` scripts (`R2-C5`).
    pub fn create_exclusive_file_0600(
        dir: &Path,
        filename: &str,
        contents: &[u8],
    ) -> io::Result<PathBuf> {
        validate_single_filename(filename)?;
        let dir_fd = open_private_dir_0700(dir)?;
        let fd = openat(
            &dir_fd,
            filename,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?;
        let mut file = std::fs::File::from(fd);
        if let Err(err) = file.write_all(contents).and_then(|()| file.flush()) {
            drop(file);
            let _ = unlinkat(&dir_fd, filename, AtFlags::empty());
            return Err(err);
        }
        Ok(dir.join(filename))
    }

    /// Atomically writes `contents` to `filename` inside `dir` with `0600` mode via `O_EXCL` temp
    /// file + `renameat` (zero symlink or same-PID concurrency race).
    pub fn write_atomic_0600_in_dir(dir: &Path, filename: &str, contents: &[u8]) -> io::Result<()> {
        validate_single_filename(filename)?;
        let dir_fd = open_private_dir_0700(dir)?;
        write_atomic_file_in_dirfd(&dir_fd, filename, Mode::RUSR | Mode::WUSR, contents)
    }

    /// Walks/creates `dir_components` under `base` refusing any symlink at any intermediate
    /// component (`O_DIRECTORY | O_NOFOLLOW`), then atomically writes `filename` (`0644`) via
    /// `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC` + `renameat` (`R1-H5`).
    pub fn write_atomic_0644_in_dir_chain(
        base: &Path,
        dir_components: &[&str],
        filename: &str,
        contents: &[u8],
    ) -> io::Result<()> {
        let dir_mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
        let file_mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH;
        let dir_fd = open_dir_chain_nofollow(base, dir_components, dir_mode)?;
        write_atomic_file_in_dirfd(&dir_fd, filename, file_mode, contents)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn single_filename_validation_rejects_traversal_and_separators() {
        assert!(validate_single_filename("aerogrid-gnome.sock").is_ok());
        assert!(validate_single_filename("").is_err());
        assert!(validate_single_filename("..").is_err());
        assert!(validate_single_filename("a/b").is_err());
        assert!(validate_single_filename("../evil").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_private_dir_and_exclusive_file_reject_symlinks_and_0755() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().expect("tempdir");
        let priv_dir = tmp.path().join("state");
        let fd = linux::open_private_dir_0700(&priv_dir).expect("creates 0700 dir");
        drop(fd);

        let script = linux::create_exclusive_file_0600(&priv_dir, "recover-1.js", b"print(1);")
            .expect("exclusive create");
        assert!(script.is_file());
        // Second exclusive create of same filename MUST fail with AlreadyExists!
        assert!(linux::create_exclusive_file_0600(&priv_dir, "recover-1.js", b"x").is_err());

        // Symlinked directory MUST be rejected (`O_NOFOLLOW`)!
        let link_dir = tmp.path().join("link-state");
        symlink(&priv_dir, &link_dir).expect("symlink");
        assert!(linux::open_private_dir_0700(&link_dir).is_err());

        // Group/world-readable `0755` directory MUST be rejected!
        std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755");
        assert!(linux::open_private_dir_0700(&priv_dir).is_err());

        // Intermediate symlink in `open_dir_chain_nofollow` MUST be rejected (`R1-H5`)!
        let real_outside = tmp.path().join("outside");
        std::fs::create_dir_all(&real_outside).expect("outside");
        let base = tmp.path().join("base");
        std::fs::create_dir_all(&base).expect("base");
        symlink(&real_outside, base.join("mid")).expect("mid symlink");
        assert!(
            linux::open_dir_chain_nofollow(&base, &["mid", "leaf"], rustix::fs::Mode::RWXU)
                .is_err()
        );
    }
}
