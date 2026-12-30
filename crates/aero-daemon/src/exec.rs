//! Audited off-Brain process spawner and 0-Hz event-driven child reaper for `exec-and-forget`
//! and `exec-on-workspace-change` (`TDD.md §4.2, §10.1`, `AGENTS.md §1.2, §4, §5.2`).
//!
//! Security & reliability invariants enforced here:
//! - Strictly `#![forbid(unsafe_code)]` (inherits crate attribute).
//! - Runs strictly off-Brain: `try_dispatch` is `< 1 µs` non-blocking, blocking `is_dir()` +
//!   `spawn()` run strictly inside `tokio::task::spawn_blocking` (never stalling async Tokio
//!   worker threads shared with `DaemonBrain` or `IpcServer`, `H4`).
//! - Dynamic workspace context (`AEROGRID_FOCUSED_WORKSPACE`, `AEROGRID_PREV_WORKSPACE`) is
//!   passed strictly via `.env(...)`, NEVER interpolated into shell command strings (`AGENTS.md §4`).
//! - Uses `env_clear()` + `envs(&job.env)` so `[exec] inherit-env-vars = false` and macOS Homebrew
//!   `PATH` overrides are honored verbatim without leaking daemon secrets or stale `PWD` (`L2`).
//! - Detaches children into their own process group (`process_group(0)` on Unix;
//!   `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` on Windows) with `kill_on_drop(false)` so
//!   daemon exit/restart never kills launched user terminals/GUI apps (`C2`, `H4`).
//! - On macOS, resets `SIGTERM`/`SIGINT` back to `SIG_DFL` and unblocks the signal mask via
//!   `aero_backend_macos::native::spawn::spawn_exec` (`C1`, `H4`).
//! - Uses event-driven `JoinSet` awaiting `child.wait().await` (`SIGCHLD` / Windows wait handle)
//!   capped at `MAX_TRACKED_CHILDREN` for **0 Hz idle wakeups** (`< 0.1%` idle CPU budget, `M5`).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
#[cfg(not(all(windows, feature = "ui_access")))]
use std::process::Stdio;

#[cfg(target_os = "macos")]
use aero_backend_macos::native::spawn::ExecChild as Child;
#[cfg(not(any(target_os = "macos", all(windows, feature = "ui_access"))))]
use tokio::process::Child;
#[cfg(not(all(windows, feature = "ui_access")))]
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// Handle to a Windows child process de-escalated via Explorer (`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`)
/// when compiled with `feature = "ui_access"` (`TDD.md §9.4`, `AGENTS.md §4`).
#[cfg(all(windows, feature = "ui_access"))]
#[derive(Debug)]
pub struct DeescalatedChild {
    pid: u32,
}

#[cfg(all(windows, feature = "ui_access"))]
impl DeescalatedChild {
    /// Returns the OS process ID of the de-escalated child spawned via Explorer.
    #[must_use]
    pub const fn id(&self) -> Option<u32> {
        Some(self.pid)
    }

    /// Completes immediately: `spawn_deescalated_child` parents the child to `explorer.exe` and
    /// closes handles immediately so the `uiAccess` daemon holds no handles to user processes.
    pub async fn wait(&mut self) -> std::io::Result<()> {
        let _ = self;
        std::future::ready(Ok(())).await
    }
}

#[cfg(all(windows, feature = "ui_access"))]
type Child = DeescalatedChild;

/// Maximum queued off-Brain exec jobs before new burst jobs are dropped with a warning (`C2`).
pub const MAX_PENDING_EXEC_JOBS: usize = 128;

/// Maximum tracked background child wait tasks before dropping oldest handle with `kill_on_drop(false)` (`C2`, `M5`).
pub const MAX_TRACKED_CHILDREN: usize = 1024;

/// Non-blocking off-Brain process execution job emitted by [`crate::DaemonBrain`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingExecJob {
    /// `exec-and-forget <script>` executed via `[exec].shell` (`["/bin/bash", "-c"]` default on
    /// Unix with `/bin/sh` fallback on `NotFound`, `TDD.md §4.2`).
    ShellScript {
        shell: Vec<String>,
        script: String,
        env: BTreeMap<String, String>,
    },
    /// `exec-on-workspace-change = [program, arg1, ...]` executed directly as argv (zero shell
    /// wrapper), carrying `AEROGRID_FOCUSED_WORKSPACE` & `AEROGRID_PREV_WORKSPACE` in `env`.
    DirectArgv {
        program: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

/// Non-blocking handle used by the Brain actor loop to hand [`PendingExecJob`]s to the dedicated
/// background spawner/reaper task.
#[derive(Debug, Clone)]
pub struct ExecDispatcher {
    tx: mpsc::Sender<PendingExecJob>,
    #[cfg(all(test, unix))]
    spawn_state: tokio::sync::watch::Receiver<String>,
}

impl ExecDispatcher {
    /// Spawns the background exec spawner + 0-Hz event-driven reaper task on the current Tokio runtime.
    #[must_use]
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel(MAX_PENDING_EXEC_JOBS);
        #[cfg(all(test, unix))]
        let (state_tx, spawn_state) = tokio::sync::watch::channel("queued".to_owned());
        let _task = tokio::spawn(run_exec_worker(
            rx,
            #[cfg(all(test, unix))]
            state_tx,
        ));
        Self {
            tx,
            #[cfg(all(test, unix))]
            spawn_state,
        }
    }

    /// Enqueues `job` strictly non-blocking; drops with a warning if the bounded channel is full.
    pub fn try_dispatch(&self, job: PendingExecJob) {
        if let Err(err) = self.tx.try_send(job) {
            match err {
                mpsc::error::TrySendError::Full(_) => {
                    eprintln!("WARN: exec queue full ({MAX_PENDING_EXEC_JOBS}); dropping exec job");
                }
                mpsc::error::TrySendError::Closed(_) => {}
            }
        }
    }
}

async fn run_exec_worker(
    mut rx: mpsc::Receiver<PendingExecJob>,
    #[cfg(all(test, unix))] state_tx: tokio::sync::watch::Sender<String>,
) {
    let rt_handle = tokio::runtime::Handle::current();
    let mut reapers: JoinSet<()> = JoinSet::new();
    #[cfg(all(test, unix))]
    let mut generation = 0_u64;

    loop {
        tokio::select! {
            maybe_job = rx.recv() => {
                let Some(job) = maybe_job else {
                    break;
                };
                while reapers.try_join_next().is_some() {}
                let rt_for_spawn = rt_handle.clone();
                #[cfg(all(test, unix))]
                state_tx.send_replace("spawn pending".to_owned());
                let spawn_res = tokio::task::spawn_blocking(move || {
                    let _enter = rt_for_spawn.enter();
                    spawn_exec_job(&job)
                })
                .await;
                match spawn_res {
                    Ok(Ok(mut child)) => {
                        // Closing the queue may abort the reaper before its first poll.
                        // Snapshot once without delaying shutdown or retaining the child.
                        #[cfg(all(test, unix))]
                        let snapshot = {
                            let pid = child.id();
                            let status = match child.try_wait() {
                                Ok(Some(status)) => status.to_string(),
                                Ok(None) => "pending".to_owned(),
                                Err(e) => format!("error {:?}", e.kind()),
                            };
                            generation = generation.wrapping_add(1);
                            let message = format!("job={generation}; spawned pid={pid:?}; handoff={status}");
                            state_tx.send_replace(message.clone());
                            message
                        };
                        if reapers.len() < MAX_TRACKED_CHILDREN {
                            #[cfg(all(test, unix))]
                            let observation = state_tx.clone();
                            reapers.spawn(async move {
                                #[cfg(not(all(test, unix)))]
                                let _ = child.wait().await;
                                #[cfg(all(test, unix))]
                                {
                                    let status = match child.wait().await {
                                        Ok(status) => status.to_string(),
                                        Err(e) => format!("error {:?}", e.kind()),
                                    };
                                    observation.send_if_modified(|current| {
                                        if *current != snapshot {
                                            return false;
                                        }
                                        *current = format!("{snapshot}; reaped={status}");
                                        true
                                    });
                                }
                            });
                        } else {
                            // `kill_on_drop(false)` keeps the user process alive while the platform
                            // reaper collects its exit status (`C2`).
                            let _ = child;
                        }
                    }
                    Ok(Err(err)) => {
                        #[cfg(all(test, unix))]
                        state_tx.send_replace(format!("spawn failed: {:?} errno={:?}", err.kind(), err.raw_os_error()));
                        eprintln!("WARN: failed to spawn exec job: {err}");
                    }
                    Err(err) => {
                        #[cfg(all(test, unix))]
                        state_tx.send_replace(format!("spawn task failed: panic={}", err.is_panic()));
                        eprintln!("WARN: exec spawn task failed: {err}");
                    }
                }
            }
            Some(_) = reapers.join_next(), if !reapers.is_empty() => {
                while reapers.try_join_next().is_some() {}
            }
        }
    }
}

/// Spawns a single [`PendingExecJob`] with clean env, detached process group, and macOS `SIG_DFL`
/// signal + signal-mask restoration (`C1`, `H4`, `M1`).
pub fn spawn_exec_job(job: &PendingExecJob) -> std::io::Result<Child> {
    match job {
        PendingExecJob::ShellScript { shell, script, env } => {
            let Some((program, rest)) = shell.split_first() else {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "[exec].shell must not be empty",
                ));
            };
            if program.is_empty() {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "[exec].shell[0] must not be empty",
                ));
            }
            let mut full_args = Vec::with_capacity(rest.len().saturating_add(1));
            full_args.extend(rest.iter().cloned());
            full_args.push(script.clone());

            match spawn_argv(program, &full_args, env) {
                Ok(child) => Ok(child),
                Err(err)
                    if err.kind() == ErrorKind::NotFound
                        && is_default_unix_bash_shell(program, rest) =>
                {
                    // `TDD.md §4.2`: fall back from `/bin/bash` to `/bin/sh` when bash is absent
                    // (e.g. minimal Alpine/Nix containers). Routed through the audited `spawn_argv`
                    // helper with zero dynamic string interpolation (`M1`).
                    spawn_argv("/bin/sh", &full_args, env)
                }
                Err(err) => Err(err),
            }
        }
        PendingExecJob::DirectArgv { program, args, env } => {
            if program.is_empty() {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "exec-on-workspace-change program must not be empty",
                ));
            }
            spawn_argv(program, args, env)
        }
    }
}

fn is_default_unix_bash_shell(program: &str, rest: &[String]) -> bool {
    program == "/bin/bash" && rest.len() == 1 && rest[0] == "-c"
}

/// Audited single-point process spawner enforcing `env_clear()`, `Stdio::null()`, detached process
/// group, `kill_on_drop(false)`, `$HOME` CWD fallback (stripping stale `PWD`, `M1`, `L2`), macOS
/// `SIG_DFL` + signal-mask reset (`C1`, `H4`), and Windows `ui_access` Explorer token de-escalation
/// (`TDD.md §9.4`, `AGENTS.md §4`).
#[cfg(all(windows, feature = "ui_access"))]
fn spawn_argv(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> std::io::Result<Child> {
    spawn_windows_deescalated(program, args, env)
}

/// Resolves the child working directory from `env`.
///
/// Prefers `HOME` when it names an existing directory. When `allow_userprofile_fallback` is true
/// (Windows hosts), falls back to `USERPROFILE` so commands do not start inside
/// `C:\Windows\System32` or the install folder.
fn resolve_child_cwd_for_platform(
    env: &BTreeMap<String, String>,
    allow_userprofile_fallback: bool,
) -> Option<&Path> {
    let home = env
        .get("HOME")
        .filter(|v| !v.is_empty())
        .map(Path::new)
        .filter(|p| p.is_absolute() && p.is_dir());
    if home.is_some() || !allow_userprofile_fallback {
        return home;
    }
    env.get("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(Path::new)
        .filter(|p| p.is_absolute() && p.is_dir())
}

fn resolve_child_cwd(env: &BTreeMap<String, String>) -> Option<&Path> {
    resolve_child_cwd_for_platform(env, cfg!(windows))
}

#[cfg(all(windows, feature = "ui_access"))]
fn spawn_windows_deescalated(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> std::io::Result<Child> {
    use std::ffi::{OsStr, OsString};

    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let home_dir = resolve_child_cwd(env);
    let os_env: Vec<(OsString, OsString)> = env
        .iter()
        .filter(|(k, _)| !(home_dir.is_some() && k.as_str() == "PWD"))
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    let pid = aero_backend_windows::proc_spawn::spawn_deescalated_child(
        OsStr::new(program),
        &os_args,
        &os_env,
        true,
        home_dir,
    )?;
    Ok(DeescalatedChild { pid })
}

#[cfg(not(all(windows, feature = "ui_access")))]
fn spawn_argv(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> std::io::Result<Child> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .env_clear()
        .envs(env);

    // Avoid read-only `/` CWD when launched via macOS LaunchServices `.app` (`M1`) and avoid
    // `C:\Windows\System32` on Windows Start Menu / Startup launches by falling back to
    // `USERPROFILE`. Strip any inherited `PWD` so child shells never see a stale `PWD` (`L2`).
    if let Some(home_path) = resolve_child_cwd(env) {
        cmd.current_dir(home_path);
        cmd.env_remove("PWD");
    }

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(target_os = "macos")]
    {
        aero_backend_macos::native::spawn::spawn_exec(cmd.as_std())
    }
    #[cfg(windows)]
    {
        // `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` (`H4`).
        cmd.creation_flags(0x0000_0200 | 0x0800_0000);
    }

    #[cfg(not(target_os = "macos"))]
    cmd.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_child_cwd_supports_windows_userprofile_fallback() {
        let home_dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let profile_dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };

        let mut env = BTreeMap::new();
        env.insert(
            "USERPROFILE".to_owned(),
            profile_dir.path().to_string_lossy().into_owned(),
        );
        assert_eq!(resolve_child_cwd_for_platform(&env, false), None);
        assert_eq!(
            resolve_child_cwd_for_platform(&env, true),
            Some(profile_dir.path())
        );

        // Existing HOME takes precedence over USERPROFILE on all platforms.
        env.insert(
            "HOME".to_owned(),
            home_dir.path().to_string_lossy().into_owned(),
        );
        assert_eq!(
            resolve_child_cwd_for_platform(&env, true),
            Some(home_dir.path())
        );
        assert_eq!(
            resolve_child_cwd_for_platform(&env, false),
            Some(home_dir.path())
        );

        // Missing or non-directory HOME falls back to USERPROFILE on Windows only.
        env.insert(
            "HOME".to_owned(),
            home_dir
                .path()
                .join("does-not-exist")
                .to_string_lossy()
                .into_owned(),
        );
        assert_eq!(resolve_child_cwd_for_platform(&env, false), None);
        assert_eq!(
            resolve_child_cwd_for_platform(&env, true),
            Some(profile_dir.path())
        );

        // Relative USERPROFILE must be rejected.
        env.insert("USERPROFILE".to_owned(), "relative\\dir".to_owned());
        assert_eq!(resolve_child_cwd_for_platform(&env, true), None);

        // Empty or non-directory USERPROFILE yields None.
        env.insert("USERPROFILE".to_owned(), String::new());
        assert_eq!(resolve_child_cwd_for_platform(&env, true), None);
    }

    #[test]
    fn exec_rejects_empty_shell_and_empty_program_and_detects_bash_fallback() {
        let empty_shell = PendingExecJob::ShellScript {
            shell: Vec::new(),
            script: "echo hi".to_owned(),
            env: BTreeMap::new(),
        };
        assert_eq!(
            spawn_exec_job(&empty_shell).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput)
        );
        let blank_shell = PendingExecJob::ShellScript {
            shell: vec![String::new(), "-c".to_owned()],
            script: "echo hi".to_owned(),
            env: BTreeMap::new(),
        };
        assert_eq!(
            spawn_exec_job(&blank_shell).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput)
        );
        let empty_prog = PendingExecJob::DirectArgv {
            program: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
        };
        assert_eq!(
            spawn_exec_job(&empty_prog).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput)
        );
        assert!(is_default_unix_bash_shell("/bin/bash", &["-c".to_owned()]));
        assert!(!is_default_unix_bash_shell("/bin/zsh", &["-c".to_owned()]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_apply_clean_env_pass_workspace_vars_without_interpolation_and_reap() {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let out_file = dir.path().join("ws_out.txt");
        let pwn_file = dir.path().join("should_not_exist");

        let mut env = BTreeMap::new();
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".to_owned(), path);
        }
        env.insert("HOME".to_owned(), dir.path().to_string_lossy().into_owned());
        env.insert("PWD".to_owned(), "/stale/wrong/cwd".to_owned());
        env.insert("AERO_TEST_CUSTOM".to_owned(), "hello-exec".to_owned());
        env.insert(
            "AEROGRID_FOCUSED_WORKSPACE".to_owned(),
            format!("$(touch {})", pwn_file.display()),
        );
        env.insert("AEROGRID_PREV_WORKSPACE".to_owned(), "1".to_owned());
        env.insert(
            "AERO_OUT_FILE".to_owned(),
            out_file.to_string_lossy().into_owned(),
        );

        let job = PendingExecJob::DirectArgv {
            program: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                "printf '%s|%s|%s|%s' \"$AERO_TEST_CUSTOM\" \"$AEROGRID_PREV_WORKSPACE\" \"$AEROGRID_FOCUSED_WORKSPACE\" \"$(pwd -P)\" > \"$AERO_OUT_FILE\""
                    .to_owned(),
            ],
            env,
        };
        let mut child = match spawn_exec_job(&job) {
            Ok(c) => c,
            Err(err) => panic!("spawn_exec_job failed: {err}"),
        };
        let status = match child.wait().await {
            Ok(s) => s,
            Err(err) => panic!("child.wait failed: {err}"),
        };
        assert!(
            status.success(),
            "direct exec child failed: {status}; output bytes: {:?}",
            out_file
                .metadata()
                .map(|meta| meta.len())
                .map_err(|e| e.kind())
        );
        assert!(
            !pwn_file.exists(),
            "malicious workspace name MUST NOT be executed as shell command substitution"
        );
        let canonical_home =
            std::fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
        let written = std::fs::read_to_string(&out_file).unwrap_or_default();
        assert_eq!(
            written,
            format!(
                "hello-exec|1|$(touch {})|{}",
                pwn_file.display(),
                canonical_home.display()
            )
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_dispatcher_reports_reaped_exit_status() {
        let dispatcher = ExecDispatcher::spawn();
        let mut state = dispatcher.spawn_state.clone();
        dispatcher.try_dispatch(PendingExecJob::ShellScript {
            shell: vec!["/bin/sh".to_owned(), "-c".to_owned()],
            script: "exit 17".to_owned(),
            env: BTreeMap::new(),
        });
        let observed = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.wait_for(|s| s.contains("; reaped=")),
        )
        .await;
        let Ok(Ok(result)) = observed else {
            panic!(
                "missing child exit status: {}",
                dispatcher.spawn_state.borrow().as_str()
            );
        };
        assert!(
            result.ends_with("; reaped=exit status: 17"),
            "{}",
            result.as_str()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_dispatcher_runs_off_brain_honors_clean_env_and_survives_drop() {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let out_file = dir.path().join("dispatcher_out");
        let mut env = BTreeMap::new();
        env.insert("ONLY_THIS".to_owned(), "clean".to_owned());
        env.insert("HOME".to_owned(), dir.path().to_string_lossy().into_owned());
        env.insert(
            "AERO_OUT_FILE".to_owned(),
            out_file.to_string_lossy().into_owned(),
        );

        let dispatcher = ExecDispatcher::spawn();
        // Observe without holding the job sender or keeping the reaper alive after drop.
        let spawn_state = dispatcher.spawn_state.clone();
        // Closing the queue aborts the JoinSet, so child.wait() may never run. Record
        // shell entry and normal exit separately; a signal can bypass the EXIT trap.
        dispatcher.try_dispatch(PendingExecJob::ShellScript {
            shell: vec!["/bin/sh".to_owned(), "-c".to_owned()],
            script: r#"trap 'printf "%s" "$?" > "$AERO_OUT_FILE.exit"' 0
                printf '' > "$AERO_OUT_FILE.started"
                printf '%s|%s' "$ONLY_THIS" "${CARGO_MANIFEST_DIR:-absent}" > "$AERO_OUT_FILE""#
                .to_owned(),
            env,
        });
        // Dropping dispatcher immediately MUST NOT kill the spawned child (`kill_on_drop(false)`).
        drop(dispatcher);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut written = String::new();
        while std::time::Instant::now() < deadline {
            if let Ok(content) = std::fs::read_to_string(&out_file)
                && !content.is_empty()
            {
                written = content;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if written != "clean|absent" {
            let exit = std::fs::read_to_string(out_file.with_extension("exit"))
                .map(|s| s.parse::<u8>().ok())
                .map_err(|e| e.kind());
            panic!(
                "dispatcher output mismatch: {}; shell started={:?}; shell exit={exit:?}; \
                 observed bytes={}; output bytes={:?}",
                spawn_state.borrow().as_str(),
                out_file
                    .with_extension("started")
                    .try_exists()
                    .map_err(|e| e.kind()),
                written.len(),
                out_file.metadata().map(|m| m.len()).map_err(|e| e.kind())
            );
        }
    }
}
