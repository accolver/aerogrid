#![allow(unsafe_code)]
//! Darwin spawn attributes replace child-side callbacks, which force fork in a Cocoa process.
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

fn check(rc: i32) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

struct Options {
    attrs: libc::posix_spawnattr_t,
    actions: libc::posix_spawn_file_actions_t,
}

impl Drop for Options {
    fn drop(&mut self) {
        // SAFETY: Both handles were initialized on this thread. No callbacks or outstanding
        // borrows. Destroy exactly once, with no recovery possible on teardown failure.
        unsafe {
            libc::posix_spawn_file_actions_destroy(&raw mut self.actions);
            libc::posix_spawnattr_destroy(&raw mut self.attrs);
        }
    }
}

impl Options {
    fn new(job: bool, cwd: Option<&CString>) -> io::Result<Self> {
        let mut attrs = ptr::null_mut();
        let mut actions = ptr::null_mut();
        // SAFETY: Thread-local handles and signal sets, no callbacks. Darwin returns errno
        // directly. Clean up partial initialization before transferring both handles to Drop.
        unsafe {
            check(libc::posix_spawnattr_init(&raw mut attrs))?;
            if let Err(e) = check(libc::posix_spawn_file_actions_init(&raw mut actions)) {
                libc::posix_spawnattr_destroy(&raw mut attrs);
                return Err(e);
            }
            let mut opts = Self { attrs, actions };
            let mut defaults = 0;
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGPIPE] {
                if libc::sigaddset(&raw mut defaults, sig) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let attr = &raw mut opts.attrs;
            check(libc::posix_spawnattr_setsigdefault(
                attr,
                &raw const defaults,
            ))?;
            check(libc::posix_spawnattr_setsigmask(attr, &0))?;
            let mut flags = libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_SETSIGMASK
                | libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
            if job {
                flags |= libc::POSIX_SPAWN_SETPGROUP;
                check(libc::posix_spawnattr_setpgroup(attr, 0))?;
            }
            check(libc::posix_spawnattr_setflags(
                attr,
                i16::try_from(flags).map_err(io::Error::other)?,
            ))?;
            let files = &raw mut opts.actions;
            if let Some(path) = cwd {
                check(libc::posix_spawn_file_actions_addchdir_np(
                    files,
                    path.as_ptr(),
                ))?;
            }
            for fd in 0..=2 {
                if !job && fd != 0 && libc::fcntl(fd, libc::F_GETFD) >= 0 {
                    check(libc::posix_spawn_file_actions_adddup2(files, fd, fd))?;
                } else {
                    check(libc::posix_spawn_file_actions_addopen(
                        files,
                        fd,
                        c"/dev/null".as_ptr(),
                        libc::O_RDWR,
                        0,
                    ))?;
                }
            }
            Ok(opts)
        }
    }
}

fn cstring(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(Into::into)
}

fn pointers(strings: &[CString]) -> Vec<*mut libc::c_char> {
    strings
        .iter()
        .map(|s| s.as_ptr().cast_mut())
        .chain([ptr::null_mut()])
        .collect()
}

fn launch(cmd: &Command, job: bool) -> io::Result<i32> {
    let program = cmd.get_program();
    let args = std::iter::once(program)
        .chain(cmd.get_args())
        .map(cstring)
        .collect::<io::Result<Vec<_>>>()?;
    let mut env: BTreeMap<OsString, OsString> = if job {
        BTreeMap::new()
    } else {
        std::env::vars_os().collect()
    };
    for (key, value) in cmd.get_envs() {
        if key.is_empty() || key.as_bytes().contains(&b'=') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if let Some(value) = value {
            env.insert(key.to_owned(), value.to_owned());
        } else {
            env.remove(key);
        }
    }
    let vars = env
        .iter()
        .map(|(key, value)| {
            let mut pair = key.clone();
            pair.push("=");
            pair.push(value);
            cstring(&pair)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let arg_ptrs = pointers(&args);
    let envp = pointers(&vars);
    let cwd = cmd
        .get_current_dir()
        .map(|dir| cstring(dir.as_os_str()))
        .transpose()?;
    let opts = Options::new(job, cwd.as_ref())?;
    let spawn = |path: &Path| {
        let path = cstring(path.as_os_str())?;
        let mut pid = 0;
        // SAFETY: No fork hooks. All NUL-terminated buffers, null-ended pointer arrays and
        // initialized handles stay live on this thread through the call. Read PID on success only.
        check(unsafe {
            libc::posix_spawn(
                &raw mut pid,
                path.as_ptr(),
                &raw const opts.actions,
                &raw const opts.attrs,
                arg_ptrs.as_ptr(),
                envp.as_ptr(),
            )
        })?;
        Ok::<_, io::Error>(pid)
    };
    if program.as_bytes().contains(&b'/') {
        return spawn(Path::new(program));
    }
    // Darwin spawnp uses the parent's PATH. Resolve in the job environment instead.
    let path = env
        .get(OsStr::new("PATH"))
        .map_or(OsStr::new("/usr/bin:/bin"), OsString::as_os_str);
    let mut last = io::Error::from_raw_os_error(libc::ENOENT);
    for dir in std::env::split_paths(path) {
        match spawn(&dir.join(program)) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => (),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => last = e,
            result => return result,
        }
    }
    Err(last)
}

fn wait_pid(pid: i32, flags: i32) -> io::Result<Option<ExitStatus>> {
    loop {
        let mut status = 0;
        // SAFETY: Only the owning waiter uses this positive child PID. Stack output stays
        // live, no callbacks, retry interruptions and propagate all other errors.
        match unsafe { libc::waitpid(pid, &raw mut status, flags) } {
            0 => return Ok(None),
            -1 => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            _ => return Ok(Some(ExitStatus::from_raw(status))),
        }
    }
}

pub(super) fn tray_status(cmd: &Command) -> io::Result<ExitStatus> {
    wait_pid(launch(cmd, false)?, 0)?.ok_or_else(|| io::Error::other("missing child status"))
}

#[derive(Debug, Default)]
struct Completion {
    result: Option<io::Result<ExitStatus>>,
    waker: Option<Waker>,
}

type Slot = Arc<Mutex<Completion>>;
type Children = BTreeMap<i32, Slot>;

// Protect registration and waitpid with the same lock, including the immediate check for
// a child that exited before the spawn call returned. Never collect an unrelated child.
static REGISTERED: std::sync::Condvar = std::sync::Condvar::new();
static CHILDREN: Mutex<Children> = Mutex::new(BTreeMap::new());

fn reap(children: &mut Children) -> Vec<Waker> {
    let mut wake = Vec::new();
    children.retain(|&pid, slot| {
        let result = match wait_pid(pid, libc::WNOHANG) {
            Ok(None) => return true,
            Ok(Some(status)) => Ok(status),
            Err(e) => Err(e),
        };
        let mut state = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.result = Some(result);
        wake.extend(state.waker.take());
        false
    });
    wake
}

fn start_reaper() -> io::Result<()> {
    // SAFETY: New descriptor has a single owner. Register a signal filter before any
    // child launches, without changing signal disposition or installing callbacks.
    let queue = unsafe {
        let fd = libc::kqueue();
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let queue = OwnedFd::from_raw_fd(fd);
        let change = libc::kevent {
            ident: libc::SIGCHLD as usize,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
            || libc::kevent(fd, &raw const change, 1, ptr::null_mut(), 0, ptr::null()) < 0
        {
            return Err(io::Error::last_os_error());
        }
        queue
    };
    std::thread::Builder::new()
        .name("exec-reaper".into())
        .spawn(move || {
            loop {
                let mut event = std::mem::MaybeUninit::uninit();
                // SAFETY: This thread owns the queue. One writable output slot, no changes,
                // callback or timeout. Interrupted waits retry without consuming child statuses.
                let rc = unsafe {
                    libc::kevent(
                        queue.as_raw_fd(),
                        ptr::null(),
                        0,
                        event.as_mut_ptr(),
                        1,
                        ptr::null(),
                    )
                };
                if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                let mut children = CHILDREN
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if rc < 0 {
                    // If the kernel cannot deliver events, wait for work while idle.
                    // Retry outstanding exact-PID waits at a bounded rate until recovery.
                    children = if children.is_empty() {
                        REGISTERED
                            .wait_while(children, |jobs| jobs.is_empty())
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    } else {
                        REGISTERED
                            .wait_timeout(children, std::time::Duration::from_millis(100))
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0
                    };
                }
                let wakes = reap(&mut children);
                drop(children);
                for waker in wakes {
                    waker.wake();
                }
            }
        })?;
    Ok(())
}

/// Handle to a job whose exit is collected even after its async waiter is dropped.
#[derive(Debug)]
pub struct ExecChild {
    pid: i32,
    slot: Slot,
}

impl ExecChild {
    /// Historical PID for diagnostics only. It may already have been reaped and reused.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        u32::try_from(self.pid).ok()
    }

    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        let state = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .result
            .as_ref()
            .map(|r| match r {
                Ok(status) => Ok(*status),
                Err(e) => Err(io::Error::from(e.kind())),
            })
            .transpose()
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        std::future::poll_fn(|cx| {
            let mut state = self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(result) = &state.result {
                Poll::Ready(match result {
                    Ok(s) => Ok(*s),
                    Err(e) => Err(io::Error::from(e.kind())),
                })
            } else {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

/// Spawn off the Brain with explicit environment, null streams and a new process group.
pub fn spawn_exec(cmd: &Command) -> io::Result<ExecChild> {
    spawn_with_limit(cmd, 1024)
}

fn spawn_with_limit(cmd: &Command, limit: usize) -> io::Result<ExecChild> {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let mut children = CHILDREN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if STARTED.get().is_none() {
        start_reaper()?;
        let _ = STARTED.set(());
    }
    if children.len() >= limit {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let slot = Slot::default();
    let pid = launch(cmd, true)?;
    children.insert(pid, Arc::clone(&slot));
    REGISTERED.notify_one();
    let wakes = reap(&mut children);
    drop(children);
    for waker in wakes {
        waker.wake();
    }
    Ok(ExecChild { pid, slot })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct Notice(std::sync::mpsc::SyncSender<()>);

    impl std::task::Wake for Notice {
        fn wake(self: Arc<Self>) {
            let _ = self.0.try_send(());
        }
    }

    #[test]
    fn reaper_preserves_other_children_and_reaps_abandoned_jobs() -> io::Result<()> {
        let mut other = Command::new("/usr/bin/false").spawn()?;
        let cmd = Command::new("/usr/bin/true");
        assert_eq!(
            spawn_with_limit(&cmd, 0).err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        // The sleeper is a long-lived fixture, never a synchronization delay.
        let mut long = Command::new("/bin/sleep");
        long.arg("30");
        let mut pending = spawn_exec(&long)?;
        let mut slots = Vec::new();
        for _ in 0..32 {
            let child = spawn_exec(&cmd)?;
            slots.push(Arc::clone(&child.slot));
            drop(child);
        }
        assert_eq!(other.wait()?.code(), Some(1));
        let deadline = Instant::now() + Duration::from_secs(5);
        for slot in slots {
            loop {
                if let Some(result) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .result
                    .take()
                {
                    assert!(result?.success());
                    break;
                }
                assert!(Instant::now() < deadline, "lost child exit");
                std::thread::yield_now();
            }
        }
        let pid = pending.pid;
        let slot = Arc::clone(&pending.slot);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let waker = Waker::from(Arc::new(Notice(tx)));
        let mut context = std::task::Context::from_waker(&waker);
        let mut wait = std::pin::pin!(pending.wait());
        assert!(wait.as_mut().poll(&mut context).is_pending());
        {
            let jobs = CHILDREN
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(jobs.get(&pid).is_some_and(|s| Arc::ptr_eq(s, &slot)));
            // SAFETY: The registry lock prevents reaping or PID reuse while inspecting
            // and terminating only our unreaped test fixture. No pointers or callbacks.
            unsafe {
                assert_eq!(libc::getpgid(pid), pid);
                assert_eq!(libc::kill(pid, libc::SIGTERM), 0);
            }
        }
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        assert!(
            matches!(wait.as_mut().poll(&mut context),Poll::Ready(Ok(status)) if status.signal()==Some(libc::SIGTERM))
        );
        Ok(())
    }

    #[test]
    fn clean_path_is_used_instead_of_parent_search_path() {
        let mut cmd = Command::new("true");
        cmd.env("PATH", "/definitely-not-a-search-directory");
        assert_eq!(
            spawn_exec(&cmd).err().map(|e| e.kind()),
            Some(io::ErrorKind::NotFound)
        );
    }
}
