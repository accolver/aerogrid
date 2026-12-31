//! Local settings helper. The actor only hands off owned data on explicit menu
//! requests. No path, app metadata, write request or command crosses the tray bridge.
use aero_config::TargetProfile;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorSnap {
    pub index: usize,
    pub name: String,
    pub is_primary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub profile: TargetProfile,
    pub path: Option<PathBuf>,
    pub explicit: bool,
    pub native_tabs: bool,
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub monitors: Vec<MonitorSnap>,
    pub apps: Vec<AppInfo>,
    #[serde(default, alias = "quick")]
    pub focus_app: Option<String>,
}

pub(crate) struct Editor {
    open: SyncSender<Snapshot>,
    pid: Arc<AtomicU32>,
    accepted: SyncSender<[u8; 32]>,
}

impl Editor {
    pub fn pid_slot(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.pid)
    }

    #[cfg(test)]
    pub fn capture() -> (Self, Receiver<Snapshot>) {
        let (open, requests) = mpsc::sync_channel(4);
        let (accepted, _) = mpsc::sync_channel(1);
        (
            Self {
                open,
                pid: Arc::default(),
                accepted,
            },
            requests,
        )
    }

    pub fn owns(&self, pid: u32) -> bool {
        pid != 0 && self.pid.load(Ordering::Acquire) == pid
    }

    pub fn show(&self, snapshot: Snapshot) -> bool {
        self.open.try_send(snapshot).is_ok()
    }

    pub fn accepted(&self, hash: [u8; 32]) {
        let _ = self.accepted.try_send(hash);
    }

    pub fn start(
        reload: impl Fn() + Send + 'static,
        suspend_hotkeys: impl Fn(bool) + Send + 'static,
    ) -> io::Result<Self> {
        let (open, requests) = mpsc::sync_channel(4);
        let (accepted, hashes) = mpsc::sync_channel(8);
        let pid = Arc::new(AtomicU32::new(0));
        let child_pid = Arc::clone(&pid);
        std::thread::Builder::new()
            .name("settings-host".into())
            .spawn(move || {
                while let Ok(snapshot) = requests.recv() {
                    if let Err(err) = session(
                        &snapshot,
                        &requests,
                        &hashes,
                        &child_pid,
                        &reload,
                        &suspend_hotkeys,
                    ) {
                        eprintln!("Could not open AeroGrid Settings: {err}");
                    }
                    child_pid.store(0, Ordering::Release);
                }
            })?;
        Ok(Self {
            open,
            pid,
            accepted,
        })
    }
}

fn publish(path: &Path, snapshot: &Snapshot) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path)?;
    serde_json::to_writer(tmp.as_file_mut(), snapshot)?;
    tmp.flush()?;
    tmp.persist(path.join("selection"))?;
    Ok(())
}

fn settings_command() -> io::Result<Command> {
    let name = format!("aerogrid-settings{}", std::env::consts::EXE_SUFFIX);
    Ok(Command::new(std::env::current_exe()?.with_file_name(name)))
}

#[cfg(windows)]
fn spawn_settings(command: &Command) -> io::Result<aero_backend_windows::proc_spawn::TrackedChild> {
    let args: Vec<_> = command.get_args().map(ToOwned::to_owned).collect();
    aero_backend_windows::proc_spawn::spawn_deescalated_tracked(
        command.get_program(),
        &args,
        &[],
        false,
        None,
    )
}

pub fn run_settings(
    args: impl Iterator<Item = std::ffi::OsString>,
) -> io::Result<std::process::ExitStatus> {
    let mut command = settings_command()?;
    command.args(args);
    #[cfg(windows)]
    return spawn_settings(&command)?.wait();
    #[cfg(not(windows))]
    command.status()
}

struct RecordingGuard<'a, F: Fn(bool)> {
    recording: bool,
    suspend_hotkeys: &'a F,
}

impl<F: Fn(bool)> RecordingGuard<'_, F> {
    fn set(&mut self, next: bool) {
        if self.recording != next {
            self.recording = next;
            (self.suspend_hotkeys)(next);
        }
    }
}

impl<F: Fn(bool)> Drop for RecordingGuard<'_, F> {
    fn drop(&mut self) {
        if self.recording {
            self.recording = false;
            (self.suspend_hotkeys)(false);
        }
    }
}

fn session(
    initial: &Snapshot,
    requests: &Receiver<Snapshot>,
    hashes: &Receiver<[u8; 32]>,
    pid: &AtomicU32,
    reload: &impl Fn(),
    suspend_hotkeys: &impl Fn(bool),
) -> io::Result<()> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("aerogrid-settings-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let session = builder.tempdir()?;
    let dir = session.path();
    let owner = File::create_new(dir.join("owner"))?;
    owner.try_lock().map_err(io::Error::other)?;
    publish(dir, initial)?;
    for _ in hashes.try_iter() {}
    let mut command = settings_command()?;
    command.arg("--settings-session").arg(dir);
    #[cfg(target_os = "macos")]
    let child = {
        // Darwin's exec helper starts with an empty environment. Carry only the
        // discovery inputs, so the editor sees the same file as its parent.
        for key in ["HOME", "XDG_CONFIG_HOME"] {
            if let Some(path) = std::env::var_os(key).filter(|v| Path::new(v).is_absolute()) {
                command.env(key, path);
            }
        }
        let child = aero_backend_macos::native::spawn::spawn_exec(&command)?;
        pid.store(child.id().unwrap_or(0), Ordering::Release);
        child
    };
    #[cfg(windows)]
    let child = {
        let child = spawn_settings(&command)?;
        pid.store(child.id(), Ordering::Release);
        child
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut child = {
        command.stdin(std::process::Stdio::null());
        let child = command.spawn()?;
        pid.store(child.id(), Ordering::Release);
        child
    };
    let mut requested = false;
    let mut recording_guard = RecordingGuard {
        recording: false,
        suspend_hotkeys,
    };
    loop {
        recording_guard.set(dir.join("recording").is_file());
        // Check saves before exit: closing immediately after Save must still reload.
        if fs::remove_file(dir.join("reload")).is_ok() {
            requested = true;
            reload();
        }
        if let Some(hash) = hashes.try_iter().last()
            && requested
            && let Err(e) = fs::write(dir.join("accepted"), hash)
        {
            eprintln!("Could not confirm AeroGrid configuration: {e}");
        }
        if let Some(status) = child.try_wait()? {
            if fs::remove_file(dir.join("reload")).is_ok() {
                reload();
            }
            if !status.success() {
                eprintln!("AeroGrid settings exited: {status}");
            }
            return Ok(());
        }
        match requests.recv_timeout(Duration::from_millis(50)) {
            Ok(next) => {
                if let Err(e) = publish(dir, &next) {
                    eprintln!("Could not activate AeroGrid Settings: {e}");
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let _ = owner.unlock();
                // Darwin's spawn_exec reaper retains ownership after we drop
                // the handle. Other platforms wait here before session cleanup.
                #[cfg(not(target_os = "macos"))]
                child.wait()?;
                return Ok(());
            }
        }
    }
}
