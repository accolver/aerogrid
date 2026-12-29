#![allow(unsafe_code)]

//! Kernel-level macOS process-exit watcher (`kqueue` `EVFILT_PROC` + `NOTE_EXIT`).
//!
//! `NSWorkspaceDidTerminateApplicationNotification` is not reliably delivered for `.accessory`,
//! `.prohibited`, or non-LaunchServices helper processes (such as `com.valvesoftware.steam.helper`)
//! and can be missed on forced exits (`SIGKILL`). Without kernel exit notification, windows
//! belonging to a terminated helper process that are corner-parked or idle on an inactive workspace
//! remain stuck in `WorldState` and `recovery.json` indefinitely.
//!
//! Architectural guarantees:
//! - Uses a single `kqueue` FD (`FD_CLOEXEC`) shared via `Arc<OwnedFd>` across all watched PIDs
//!   (`O(1)` FDs total, safe under macOS's 256 soft `RLIMIT_NOFILE` limit).
//! - Runs one lightweight background thread (`"pid-exit-watcher"`, 256 KiB stack) blocked in
//!   `kevent` with 0% idle CPU.
//! - Uses `EVFILT_USER` (`EV_ADD | EV_CLEAR`) + `stopped: AtomicBool` + `done_rx` for bounded,
//!   deterministic teardown inside `PidWorkerPool::shutdown_all` and `Drop`.
//! - Carries each worker's monotonic `worker_gen` in `kevent.udata` (via strict-provenance
//!   `without_provenance_mut` / `.addr()`) so a late exit event can never kill a newer worker for
//!   a recycled PID.

use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

/// Stack size for the single kernel process-exit watcher thread (`256 KiB`).
const WATCHER_STACK_BYTES: usize = 256 * 1024;
/// `EVFILT_USER` ident used to wake `"pid-exit-watcher"` cleanly on shutdown.
const SHUTDOWN_WAKE_IDENT: usize = 1;
/// Batch size for draining burst process-exit events from `kevent`.
const KEVENT_BATCH_LEN: usize = 32;

/// Outcome of attempting to arm an `EVFILT_PROC` (`NOTE_EXIT`) watch on a PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PidWatchError {
    /// Target PID already exited before `EVFILT_PROC` was registered (`ESRCH`).
    ProcessExited,
    /// Caller lacks permission to watch this PID (`EPERM`); degrade to `NSWorkspace`/AX.
    PermissionDenied,
    /// Invalid PID/generation or unexpected `kqueue` error; degrade gracefully.
    Other(i32),
}

/// Callback invoked when the kernel reports `NOTE_EXIT` for `(pid, worker_gen)`.
pub(crate) type PidExitCallback = Arc<dyn Fn(u32, u64) + Send + Sync>;

/// Single-FD `kqueue` watcher monitoring `EVFILT_PROC | NOTE_EXIT | EV_ONESHOT` for all active
/// Per-PID workers.
pub(crate) struct PidExitWatcher {
    kq: Arc<OwnedFd>,
    stopped: Arc<AtomicBool>,
    done_rx: Mutex<mpsc::Receiver<()>>,
}

impl std::fmt::Debug for PidExitWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PidExitWatcher")
            .field("stopped", &self.stopped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PidExitWatcher {
    /// Creates the `kqueue` descriptor (`FD_CLOEXEC`), registers the `EVFILT_USER` shutdown wake
    /// source, and spawns the `"pid-exit-watcher"` thread.
    pub(crate) fn spawn(on_exit: PidExitCallback) -> io::Result<Self> {
        let kq = create_kqueue_with_shutdown_wake()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

        let thread_kq = Arc::clone(&kq);
        let thread_stopped = Arc::clone(&stopped);

        std::thread::Builder::new()
            .name("pid-exit-watcher".to_owned())
            .stack_size(WATCHER_STACK_BYTES)
            .spawn(move || {
                watcher_loop(&thread_kq, &thread_stopped, &on_exit);
                let _ = done_tx.send(());
            })?;

        Ok(Self {
            kq,
            stopped,
            done_rx: Mutex::new(done_rx),
        })
    }

    /// Arms a one-shot kernel `EVFILT_PROC | NOTE_EXIT` watch for `pid` tagged with `worker_gen`.
    ///
    /// Callers MUST hold `PidWorkerPool.workers` across `map.insert` and this call so `watch` and
    /// `unwatch` are strictly serialized per PID.
    pub(crate) fn watch(&self, pid: u32, worker_gen: u64) -> Result<(), PidWatchError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(PidWatchError::Other(libc::ECANCELED));
        }
        if pid == 0 {
            return Err(PidWatchError::Other(libc::EINVAL));
        }
        let pid_t = libc::pid_t::try_from(pid).map_err(|_| PidWatchError::Other(libc::EINVAL))?;
        let gen_usize =
            usize::try_from(worker_gen).map_err(|_| PidWatchError::Other(libc::EINVAL))?;
        let change = libc::kevent {
            ident: usize::try_from(pid_t).map_err(|_| PidWatchError::Other(libc::EINVAL))?,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: ptr::without_provenance_mut::<c_void>(gen_usize),
        };
        match kevent_apply_retry_eintr(self.kq.as_raw_fd(), &change) {
            Ok(()) => Ok(()),
            Err(libc::ESRCH) => Err(PidWatchError::ProcessExited),
            Err(libc::EPERM) => Err(PidWatchError::PermissionDenied),
            Err(errno) => Err(PidWatchError::Other(errno)),
        }
    }

    /// Removes any armed `EVFILT_PROC` watch for `pid` (ignoring `ENOENT` if it already fired).
    ///
    /// Callers MUST hold `PidWorkerPool.workers` and call this only when removing the active entry.
    pub(crate) fn unwatch(&self, pid: u32) {
        if pid == 0 {
            return;
        }
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return;
        };
        let Ok(ident) = usize::try_from(pid_t) else {
            return;
        };
        let change = libc::kevent {
            ident,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_DELETE,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        // `ENOENT` is expected if the one-shot knote already fired or was never installed.
        let _ = kevent_apply_retry_eintr(self.kq.as_raw_fd(), &change);
    }

    /// Signals the watcher thread to exit via `EVFILT_USER` (`NOTE_TRIGGER`) and waits up to
    /// `deadline` for clean teardown. Idempotent across repeated calls.
    pub(crate) fn shutdown(&self, deadline: Instant) -> bool {
        self.signal_stop();
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.done_rx
            .lock()
            .is_ok_and(|rx| match rx.recv_timeout(remaining) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
            })
    }

    fn signal_stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let trigger = libc::kevent {
            ident: SHUTDOWN_WAKE_IDENT,
            filter: libc::EVFILT_USER,
            flags: 0,
            fflags: libc::NOTE_TRIGGER,
            data: 0,
            udata: ptr::null_mut(),
        };
        let _ = kevent_apply_retry_eintr(self.kq.as_raw_fd(), &trigger);
    }
}

impl Drop for PidExitWatcher {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn create_kqueue_with_shutdown_wake() -> io::Result<Arc<OwnedFd>> {
    // SAFETY: `kqueue()` allocates a new descriptor owned exclusively by `OwnedFd`, set to
    // `FD_CLOEXEC` before returning so exec'd children never inherit it (`AGENTS.md §4`).
    let kq = unsafe {
        let fd = libc::kqueue();
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        if libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        owned
    };

    let register_wake = libc::kevent {
        ident: SHUTDOWN_WAKE_IDENT,
        filter: libc::EVFILT_USER,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: ptr::null_mut(),
    };
    if let Err(errno) = kevent_apply_retry_eintr(kq.as_raw_fd(), &register_wake) {
        return Err(io::Error::from_raw_os_error(errno));
    }

    Ok(Arc::new(kq))
}

fn kevent_apply_retry_eintr(kq_fd: i32, change: &libc::kevent) -> Result<(), i32> {
    loop {
        // SAFETY: `kq_fd` is kept live by `Arc<OwnedFd>` for the duration of the syscall;
        // `change` is a valid initialized `kevent`, and no output list is supplied (`nevents = 0`).
        let rc = unsafe {
            libc::kevent(
                kq_fd,
                ptr::from_ref(change),
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };
        if rc >= 0 {
            return Ok(());
        }
        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL);
        if errno == libc::EINTR {
            continue;
        }
        return Err(errno);
    }
}

fn watcher_loop(kq: &Arc<OwnedFd>, stopped: &Arc<AtomicBool>, on_exit: &PidExitCallback) {
    let mut events = [zeroed_kevent(); KEVENT_BATCH_LEN];
    loop {
        if stopped.load(Ordering::SeqCst) {
            break;
        }
        // SAFETY: `kq` is kept live by `Arc<OwnedFd>`; `events` has `KEVENT_BATCH_LEN` writable
        // slots; `changelist` and `timeout` are null for an indefinite blocking kernel wait.
        let rc = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                ptr::null(),
                0,
                events.as_mut_ptr(),
                i32::try_from(events.len()).unwrap_or(1),
                ptr::null(),
            )
        };
        if rc < 0 {
            let errno = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL);
            if errno == libc::EINTR {
                continue;
            }
            // Break on fatal kqueue errors (e.g. `EBADF`/`EINVAL`) to guarantee zero CPU spin.
            break;
        }
        if stopped.load(Ordering::SeqCst) {
            break;
        }
        let count = usize::try_from(rc).unwrap_or(0).min(events.len());
        for ev in &events[..count] {
            if (ev.flags & libc::EV_ERROR) != 0 {
                continue;
            }
            if ev.filter == libc::EVFILT_USER && ev.ident == SHUTDOWN_WAKE_IDENT {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                continue;
            }
            if ev.filter == libc::EVFILT_PROC
                && (ev.fflags & libc::NOTE_EXIT) != 0
                && let Ok(pid) = u32::try_from(ev.ident)
                && pid != 0
            {
                let worker_gen = ev.udata.addr() as u64;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    on_exit(pid, worker_gen);
                }));
            }
        }
    }
}

const fn zeroed_kevent() -> libc::kevent {
    libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: ptr::null_mut(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    #[test]
    fn watcher_detects_real_process_normal_exit_and_sigkill()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = mpsc::channel::<(u32, u64)>();
        let watcher = PidExitWatcher::spawn(Arc::new(move |pid, worker_gen| {
            let _ = tx.send((pid, worker_gen));
        }))?;

        // 0. Verify kqueue FD has `FD_CLOEXEC` set so exec'd children never inherit it.
        // SAFETY: `F_GETFD` is a read-only descriptor-flag query on a live `OwnedFd`.
        let fd_flags = unsafe { libc::fcntl(watcher.kq.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        // 1. Spawn a non-LaunchServices child process (never fires NSWorkspaceDidTerminate)
        //    and terminate it with SIGKILL.
        let mut child_kill = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pid_kill = child_kill.id();
        assert_eq!(watcher.watch(pid_kill, 42), Ok(()));
        child_kill.kill()?;
        let _ = child_kill.wait();

        let (got_pid, got_gen) = rx.recv_timeout(Duration::from_secs(2))?;
        assert_eq!((got_pid, got_gen), (pid_kill, 42));

        // 2. Normal exit of a child process.
        let mut child_ok = Command::new("/usr/bin/true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pid_ok = child_ok.id();
        match watcher.watch(pid_ok, 99) {
            Ok(()) => {
                let _ = child_ok.wait();
                let (p, g) = rx.recv_timeout(Duration::from_secs(2))?;
                assert_eq!((p, g), (pid_ok, 99));
            }
            Err(PidWatchError::ProcessExited) => {
                // Fast exit before `watch()` ran: `ESRCH` path caught it cleanly.
                let _ = child_ok.wait();
            }
            Err(other) => return Err(format!("unexpected watch error: {other:?}").into()),
        }

        // 3. Already-exited PID returns `ProcessExited` (`ESRCH`).
        assert_eq!(
            watcher.watch(pid_kill, 100),
            Err(PidWatchError::ProcessExited)
        );

        // 4. Clean bounded shutdown completes well within deadline and is idempotent.
        assert!(watcher.shutdown(Instant::now() + Duration::from_secs(2)));
        assert!(watcher.shutdown(Instant::now() + Duration::from_secs(2)));
        Ok(())
    }

    #[test]
    fn unwatch_suppresses_exit_notification() -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = mpsc::channel::<(u32, u64)>();
        let watcher = PidExitWatcher::spawn(Arc::new(move |pid, worker_gen| {
            let _ = tx.send((pid, worker_gen));
        }))?;

        // 0. Verify kqueue FD has `FD_CLOEXEC` set so exec'd children never inherit it.
        // SAFETY: `F_GETFD` is a read-only descriptor-flag query on a live `OwnedFd`.
        let fd_flags = unsafe { libc::fcntl(watcher.kq.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        assert_eq!(watcher.watch(pid, 7), Ok(()));
        watcher.unwatch(pid);
        child.kill()?;
        let _ = child.wait();

        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "unwatched PID must not deliver NOTE_EXIT"
        );
        assert!(watcher.shutdown(Instant::now() + Duration::from_secs(2)));
        Ok(())
    }
}
