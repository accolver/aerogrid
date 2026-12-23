//! Zero-FFI Linux `PipeWire` (`wpctl`) + `PulseAudio` (`pactl`) volume control and bounded off-Brain
//! auxiliary worker thread (`TDD.md §6.1, §8.2, §8.3`).

use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aero_platform::{CommandToken, PlatformError, PlatformEvent, RpcPayload, SimInstant, VolumeOp};

/// Bounded per-subprocess timeout for `wpctl` / `pactl` invocations (`1.0 s`, `TDD.md §8.3`).
pub const VOLUME_CMD_TIMEOUT: Duration = Duration::from_millis(1_000);
/// Maximum queued auxiliary operations (volume + login-item) before rejecting newest (`AGENTS.md §5.2`).
pub const MAX_AUX_BACKLOG: usize = 16;
/// Maximum stdout/stderr bytes captured from an audio/systemd helper subprocess (`64 KiB`).
const MAX_SUBPROCESS_OUTPUT_BYTES: u64 = 64 * 1024;

/// Callback invoked by [`LinuxAuxWorker`] to deliver `PlatformEvent::RpcResult` off-Brain.
pub type VolumeEventSink = Arc<dyn Fn(PlatformEvent) + Send + Sync>;

/// Captured result of running an audio control CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable command runner enabling deterministic L2 unit testing without real audio daemons.
pub trait CommandRunner {
    fn run(&self, program: &str, args: &[&str], timeout: Duration) -> io::Result<CommandOutput>;
}

/// Production runner executing allowlisted Linux audio/systemd helpers with `LC_ALL=C` and a hard
/// timeout (reaping timed-out children so zombies never accumulate).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsCommandRunner;

impl CommandRunner for OsCommandRunner {
    fn run(&self, program: &str, args: &[&str], timeout: Duration) -> io::Result<CommandOutput> {
        run_bounded_command(program, args, timeout)
    }
}

/// Executes `program` with `LC_ALL=C` / `LANG=C`, `Stdio::null()` stdin, capped stdout/stderr, and
/// a bounded wait loop using `mpsc::Receiver::recv_timeout` (zero `thread::sleep`).
pub fn run_bounded_command(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<CommandOutput> {
    let resolved = resolve_system_binary(program);
    let mut cmd = Command::new(&resolved);
    cmd.args(args)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    // Drain capped `stdout`/`stderr` concurrently on tiny bounded reader threads BEFORE waiting
    // on child exit so >64 KiB output can NEVER deadlock the pipe (`R2-M2`).
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = stdout_pipe.map(|out| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(MAX_SUBPROCESS_OUTPUT_BYTES).read_to_end(&mut buf);
            buf
        })
    });
    let stderr_reader = stderr_pipe.map(|err| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.take(MAX_SUBPROCESS_OUTPUT_BYTES).read_to_end(&mut buf);
            buf
        })
    });

    let (_tx, rx) = mpsc::channel::<()>();
    let deadline = Instant::now() + timeout;

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stdout_reader {
                let _ = h.join();
            }
            if let Some(h) = stderr_reader {
                let _ = h.join();
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "command '{program}' timed out after {} ms",
                    timeout.as_millis()
                ),
            ));
        }
        let rem = deadline.saturating_duration_since(now);
        let _ = rx.recv_timeout(rem.min(Duration::from_millis(10)));
    };

    let stdout_bytes = stdout_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(CommandOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

fn resolve_system_binary(name: &str) -> String {
    for prefix in ["/usr/bin", "/bin", "/run/current-system/sw/bin"] {
        let candidate = PathBuf::from(prefix).join(name);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    name.to_owned()
}

/// Formats `wpctl` CLI argument sequences for `op` (`-l 1.0` enforces `<= 100%` ceiling).
#[must_use]
pub fn wpctl_args_for_op(op: VolumeOp) -> Vec<Vec<String>> {
    match op {
        VolumeOp::Up { step_bps, .. } => {
            let delta = format_bps_fraction(step_bps);
            vec![
                vec![
                    "set-mute".to_owned(),
                    "@DEFAULT_AUDIO_SINK@".to_owned(),
                    "0".to_owned(),
                ],
                vec![
                    "set-volume".to_owned(),
                    "-l".to_owned(),
                    "1.0".to_owned(),
                    "@DEFAULT_AUDIO_SINK@".to_owned(),
                    format!("{delta}+"),
                ],
            ]
        }
        VolumeOp::Down { step_bps, .. } => {
            let delta = format_bps_fraction(step_bps);
            vec![vec![
                "set-volume".to_owned(),
                "-l".to_owned(),
                "1.0".to_owned(),
                "@DEFAULT_AUDIO_SINK@".to_owned(),
                format!("{delta}-"),
            ]]
        }
        VolumeOp::Set { percent, .. } => {
            let clamped = percent.min(100);
            let frac = format!("{:.2}", f64::from(clamped) / 100.0);
            let mut cmds = Vec::with_capacity(2);
            if clamped > 0 {
                cmds.push(vec![
                    "set-mute".to_owned(),
                    "@DEFAULT_AUDIO_SINK@".to_owned(),
                    "0".to_owned(),
                ]);
            }
            cmds.push(vec![
                "set-volume".to_owned(),
                "-l".to_owned(),
                "1.0".to_owned(),
                "@DEFAULT_AUDIO_SINK@".to_owned(),
                frac,
            ]);
            cmds
        }
        VolumeOp::Mute { .. } => vec![vec![
            "set-mute".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            "1".to_owned(),
        ]],
        VolumeOp::Unmute { .. } => vec![vec![
            "set-mute".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            "0".to_owned(),
        ]],
        VolumeOp::MuteToggle { .. } => vec![vec![
            "set-mute".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            "toggle".to_owned(),
        ]],
    }
}

fn format_bps_fraction(step_bps: u16) -> String {
    let clamped = step_bps.min(10_000);
    format!("{:.4}", f64::from(clamped) / 10_000.0)
}

/// Parses `wpctl get-volume @DEFAULT_AUDIO_SINK@` stdout (`"Volume: 0.45"` or `"Volume: 0.45 [MUTED]"`).
#[must_use]
pub fn parse_wpctl_get_volume(stdout: &str) -> Option<(u8, bool)> {
    let muted = stdout.contains("[MUTED]");
    let after = stdout.split("Volume:").nth(1)?;
    let num_tok = after.split_whitespace().next()?;
    let val: f64 = num_tok.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let pct_f = (val * 100.0).round().clamp(0.0, 100.0);
    // Clamped to `[0.0, 100.0]`, lossless conversion.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pct = pct_f as u8;
    Some((pct, muted))
}

/// Parses `pactl get-sink-volume @DEFAULT_SINK@` stdout (`"... /  50% / ..."`).
#[must_use]
pub fn parse_pactl_volume_percent(stdout: &str) -> Option<u8> {
    for tok in stdout.split_whitespace() {
        if let Some(num) = tok.strip_suffix('%') {
            if let Ok(parsed) = num.parse::<u32>() {
                let clamped = parsed.min(100);
                return u8::try_from(clamped).ok();
            }
        }
    }
    None
}

/// Parses `pactl get-sink-mute @DEFAULT_SINK@` stdout (`"Mute: yes"` / `"Mute: no"` under `LC_ALL=C`).
#[must_use]
pub fn parse_pactl_mute(stdout: &str) -> Option<bool> {
    let lower = stdout.to_ascii_lowercase();
    let value = lower
        .split_once("mute:")
        .map_or(lower.as_str(), |(_, rhs)| rhs)
        .split_whitespace()
        .next()?;
    match value {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Computes the exact `0..=100` clamped target percentage for `pactl set-sink-volume` so `PulseAudio`
/// never boosts past `100%` (`TDD.md §8.3`, `R2-H8`).
#[must_use]
pub fn compute_pactl_target_percent(current_pct: u8, op: VolumeOp) -> u8 {
    let cur = current_pct.min(100);
    match op {
        VolumeOp::Up { step_bps, .. } => {
            let step = bps_to_percent_round(step_bps);
            cur.saturating_add(step).min(100)
        }
        VolumeOp::Down { step_bps, .. } => {
            let step = bps_to_percent_round(step_bps);
            cur.saturating_sub(step)
        }
        VolumeOp::Set { percent, .. } => percent.min(100),
        VolumeOp::Mute { .. } | VolumeOp::Unmute { .. } | VolumeOp::MuteToggle { .. } => cur,
    }
}

fn bps_to_percent_round(step_bps: u16) -> u8 {
    let clamped = u32::from(step_bps.min(10_000));
    let rounded = (clamped + 50) / 100;
    u8::try_from(rounded.min(100)).unwrap_or(100)
}

/// Executes a [`VolumeOp`] trying `PipeWire` `wpctl` first and falling back to `PulseAudio` `pactl`
/// on EITHER `ErrorKind::NotFound` OR non-zero exit (`R2-H8`), enforcing a single cumulative
/// deadline (`VOLUME_CMD_TIMEOUT`) so Brain's 1.5 s RPC budget is never exceeded (`R2-M2`).
pub fn execute_volume_op_with_runner(
    op: VolumeOp,
    runner: &impl CommandRunner,
) -> Result<RpcPayload, PlatformError> {
    let deadline = Instant::now() + VOLUME_CMD_TIMEOUT;
    match try_wpctl(op, runner, deadline) {
        Ok(payload) => Ok(payload),
        Err(wpctl_err) => {
            if deadline.saturating_duration_since(Instant::now()).is_zero() {
                return Err(PlatformError::OsError(format!(
                    "Linux volume adjustment timed out (wpctl: {wpctl_err})"
                )));
            }
            match try_pactl(op, runner, deadline) {
                Ok(payload) => Ok(payload),
                Err(pactl_err) => Err(PlatformError::OsError(format!(
                    "Linux volume adjustment failed (wpctl: {wpctl_err}; pactl: {pactl_err})"
                ))),
            }
        }
    }
}

fn remaining_budget(deadline: Instant) -> Result<Duration, String> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        Err("volume adjustment cumulative timeout exceeded".to_owned())
    } else {
        Ok(rem)
    }
}

fn try_wpctl(
    op: VolumeOp,
    runner: &impl CommandRunner,
    deadline: Instant,
) -> Result<RpcPayload, String> {
    for arg_vec in wpctl_args_for_op(op) {
        let budget = remaining_budget(deadline)?;
        let arg_refs: Vec<&str> = arg_vec.iter().map(String::as_str).collect();
        let out = runner
            .run("wpctl", &arg_refs, budget)
            .map_err(|err| err.to_string())?;
        if !out.success {
            let detail = out.stderr.trim();
            return Err(if detail.is_empty() {
                format!("exit {:?}", out.exit_code)
            } else {
                detail.to_owned()
            });
        }
    }
    let (percent, muted) = if let Ok(budget) = remaining_budget(deadline) {
        match runner.run("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"], budget) {
            Ok(out) if out.success => match parse_wpctl_get_volume(&out.stdout) {
                Some((p, m)) => (Some(p), Some(m)),
                None => (None, None),
            },
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    Ok(RpcPayload::VolumeAdjusted { percent, muted })
}

#[allow(clippy::too_many_lines)]
fn try_pactl(
    op: VolumeOp,
    runner: &impl CommandRunner,
    deadline: Instant,
) -> Result<RpcPayload, String> {
    match op {
        VolumeOp::Up { .. } | VolumeOp::Down { .. } => {
            let cur_out = runner
                .run(
                    "pactl",
                    &["get-sink-volume", "@DEFAULT_SINK@"],
                    remaining_budget(deadline)?,
                )
                .map_err(|err| err.to_string())?;
            if !cur_out.success {
                return Err(format!("get-sink-volume failed: {}", cur_out.stderr.trim()));
            }
            let current = parse_pactl_volume_percent(&cur_out.stdout)
                .ok_or_else(|| "could not parse pactl sink volume".to_owned())?;
            let target = compute_pactl_target_percent(current, op);
            if matches!(op, VolumeOp::Up { .. }) {
                let unmute = runner
                    .run(
                        "pactl",
                        &["set-sink-mute", "@DEFAULT_SINK@", "0"],
                        remaining_budget(deadline)?,
                    )
                    .map_err(|err| err.to_string())?;
                if !unmute.success {
                    return Err(format!("set-sink-mute failed: {}", unmute.stderr.trim()));
                }
            }
            let target_arg = format!("{target}%");
            let set = runner
                .run(
                    "pactl",
                    &["set-sink-volume", "@DEFAULT_SINK@", &target_arg],
                    remaining_budget(deadline)?,
                )
                .map_err(|err| err.to_string())?;
            if !set.success {
                return Err(format!("set-sink-volume failed: {}", set.stderr.trim()));
            }
        }
        VolumeOp::Set { percent, .. } => {
            let clamped = percent.min(100);
            if clamped > 0 {
                let unmute = runner
                    .run(
                        "pactl",
                        &["set-sink-mute", "@DEFAULT_SINK@", "0"],
                        remaining_budget(deadline)?,
                    )
                    .map_err(|err| err.to_string())?;
                if !unmute.success {
                    return Err(format!("set-sink-mute failed: {}", unmute.stderr.trim()));
                }
            }
            let target_arg = format!("{clamped}%");
            let set = runner
                .run(
                    "pactl",
                    &["set-sink-volume", "@DEFAULT_SINK@", &target_arg],
                    remaining_budget(deadline)?,
                )
                .map_err(|err| err.to_string())?;
            if !set.success {
                return Err(format!("set-sink-volume failed: {}", set.stderr.trim()));
            }
        }
        VolumeOp::Mute { .. } => {
            let out = runner
                .run(
                    "pactl",
                    &["set-sink-mute", "@DEFAULT_SINK@", "1"],
                    remaining_budget(deadline)?,
                )
                .map_err(|err| err.to_string())?;
            if !out.success {
                return Err(format!("set-sink-mute failed: {}", out.stderr.trim()));
            }
        }
        VolumeOp::Unmute { .. } => {
            let out = runner
                .run(
                    "pactl",
                    &["set-sink-mute", "@DEFAULT_SINK@", "0"],
                    remaining_budget(deadline)?,
                )
                .map_err(|err| err.to_string())?;
            if !out.success {
                return Err(format!("set-sink-mute failed: {}", out.stderr.trim()));
            }
        }
        VolumeOp::MuteToggle { .. } => {
            let out = runner
                .run(
                    "pactl",
                    &["set-sink-mute", "@DEFAULT_SINK@", "toggle"],
                    remaining_budget(deadline)?,
                )
                .map_err(|err| err.to_string())?;
            if !out.success {
                return Err(format!("set-sink-mute failed: {}", out.stderr.trim()));
            }
        }
    }

    let percent = remaining_budget(deadline).ok().and_then(|budget| {
        runner
            .run("pactl", &["get-sink-volume", "@DEFAULT_SINK@"], budget)
            .ok()
            .filter(|o| o.success)
            .and_then(|o| parse_pactl_volume_percent(&o.stdout))
    });
    let muted = remaining_budget(deadline).ok().and_then(|budget| {
        runner
            .run("pactl", &["get-sink-mute", "@DEFAULT_SINK@"], budget)
            .ok()
            .filter(|o| o.success)
            .and_then(|o| parse_pactl_mute(&o.stdout))
    });
    Ok(RpcPayload::VolumeAdjusted { percent, muted })
}

#[derive(Debug)]
enum AuxJob {
    Volume { token: CommandToken, op: VolumeOp },
    SetLoginItem { token: CommandToken, enabled: bool },
}

#[derive(Debug, Default)]
struct AuxQueueState {
    queue: VecDeque<AuxJob>,
    stopped: bool,
}

/// Bounded serial auxiliary worker thread executing Linux `wpctl`/`pactl` volume adjustments and
/// `systemd --user` `start-at-login` synchronization strictly off the Brain & compositor threads
/// (`TDD.md §6.1, §8.2, §8.3`).
pub struct LinuxAuxWorker {
    state: Arc<(Mutex<AuxQueueState>, Condvar)>,
    event_sink: VolumeEventSink,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    shutdown: Arc<AtomicBool>,
    done_rx: Mutex<Option<mpsc::Receiver<()>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for LinuxAuxWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxAuxWorker")
            .field("stopped", &self.shutdown.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl LinuxAuxWorker {
    /// Spawns the bounded `"aero-linux-aux"` background worker thread.
    pub fn spawn(
        event_sink: VolumeEventSink,
        clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    ) -> Self {
        let state = Arc::new((Mutex::new(AuxQueueState::default()), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_state = Arc::clone(&state);
        let worker_sink = Arc::clone(&event_sink);
        let worker_clock = Arc::clone(&clock_now);
        let (done_tx, done_rx) = mpsc::channel();

        let join = thread::Builder::new()
            .name("aero-linux-aux".to_owned())
            .spawn(move || {
                let runner = OsCommandRunner;
                loop {
                    let job = {
                        let (lock, cvar) = &*worker_state;
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while guard.queue.is_empty() && !guard.stopped {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.stopped && guard.queue.is_empty() {
                            break;
                        }
                        guard.queue.pop_front()
                    };
                    let Some(job) = job else {
                        continue;
                    };
                    match job {
                        AuxJob::Volume { token, op } => {
                            let result = execute_volume_op_with_runner(op, &runner);
                            (worker_sink)(PlatformEvent::RpcResult {
                                token,
                                result,
                                at: (worker_clock)(),
                            });
                        }
                        AuxJob::SetLoginItem { token, enabled } => {
                            let exe = std::env::current_exe().ok();
                            let result = match exe.as_deref() {
                                Some(path) => {
                                    crate::systemd::set_login_item_systemd_blocking(enabled, path)
                                        .map(|effective| RpcPayload::LoginItemUpdated {
                                            enabled: effective,
                                        })
                                }
                                None => Err(PlatformError::OsError(
                                    "cannot resolve aerogrid-daemon executable path for systemd unit"
                                        .to_owned(),
                                )),
                            };
                            (worker_sink)(PlatformEvent::RpcResult {
                                token,
                                result,
                                at: (worker_clock)(),
                            });
                        }
                    }
                }
                let _ = done_tx.send(());
            })
            .ok();

        if join.is_none() {
            // Fail fast instead of silently queuing jobs into a dead worker (`R2-M2`).
            shutdown.store(true, Ordering::Release);
            if let Ok(mut guard) = state.0.lock() {
                guard.stopped = true;
            }
        }

        Self {
            state,
            event_sink,
            clock_now,
            shutdown,
            done_rx: Mutex::new(join.as_ref().map(|_| done_rx)),
            handle: Mutex::new(join),
        }
    }

    /// Enqueues a non-blocking volume operation. Never stalls the caller; if the bounded backlog
    /// (`MAX_AUX_BACKLOG`) is full or the worker is stopped, emits an immediate `RpcResult` error.
    pub fn enqueue_volume(&self, token: CommandToken, op: VolumeOp) {
        self.enqueue(token, AuxJob::Volume { token, op });
    }

    /// Enqueues a non-blocking `systemd --user` login-item update.
    pub fn enqueue_set_login_item(&self, token: CommandToken, enabled: bool) {
        self.enqueue(token, AuxJob::SetLoginItem { token, enabled });
    }

    fn enqueue(&self, token: CommandToken, job: AuxJob) {
        if self.shutdown.load(Ordering::Acquire) {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::OsError(
                    "Linux auxiliary worker is shutting down".to_owned(),
                )),
                at: (self.clock_now)(),
            });
            return;
        }
        let (lock, cvar) = &*self.state;
        let accepted = {
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.stopped || guard.queue.len() >= MAX_AUX_BACKLOG {
                false
            } else {
                guard.queue.push_back(job);
                cvar.notify_one();
                true
            }
        };
        if !accepted {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::OsError(
                    "Linux auxiliary worker queue saturated".to_owned(),
                )),
                at: (self.clock_now)(),
            });
        }
    }

    /// Signals graceful worker shutdown and joins the thread within a bounded `500 ms` budget
    /// so daemon teardown can never stall past its clean-shutdown deadline (`R2-M2`).
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
        let (lock, cvar) = &*self.state;
        {
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.stopped = true;
            guard.queue.clear();
            cvar.notify_all();
        }
        let exited_in_time = self
            .done_rx
            .lock()
            .ok()
            .and_then(|mut rx| rx.take())
            .is_none_or(|rx| rx.recv_timeout(Duration::from_millis(500)).is_ok());
        if exited_in_time {
            if let Ok(mut join) = self.handle.lock() {
                if let Some(h) = join.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

impl Drop for LinuxAuxWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unnecessary_wraps)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeRunner {
        responses: RefCell<VecDeque<io::Result<CommandOutput>>>,
        calls: RefCell<Vec<(String, Vec<String>)>>,
    }

    impl FakeRunner {
        fn new(responses: Vec<io::Result<CommandOutput>>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.borrow().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout: Duration,
        ) -> io::Result<CommandOutput> {
            self.calls.borrow_mut().push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::NotFound, "no response")))
        }
    }

    fn ok_out(stdout: &str) -> io::Result<CommandOutput> {
        Ok(CommandOutput {
            success: true,
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn err_out(stderr: &str) -> io::Result<CommandOutput> {
        Ok(CommandOutput {
            success: false,
            exit_code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_owned(),
        })
    }

    #[test]
    fn wpctl_parsing_and_args_honor_standard_notch_and_100pct_ceiling() {
        assert_eq!(parse_wpctl_get_volume("Volume: 0.45\n"), Some((45, false)));
        assert_eq!(
            parse_wpctl_get_volume("Volume: 0.00 [MUTED]\n"),
            Some((0, true))
        );
        assert_eq!(parse_wpctl_get_volume("Volume: 1.50\n"), Some((100, false)));
        assert_eq!(parse_wpctl_get_volume("garbage"), None);

        let up = wpctl_args_for_op(VolumeOp::Up {
            step_bps: VolumeOp::STANDARD_STEP_BPS,
            show_gui: false,
        });
        assert_eq!(
            up,
            vec![
                vec!["set-mute", "@DEFAULT_AUDIO_SINK@", "0"],
                vec!["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", "0.0625+"],
            ]
        );
    }

    #[test]
    fn pactl_fallback_fires_on_wpctl_nonzero_exit_and_clamps_to_100_percent() {
        let runner = FakeRunner::new(vec![
            // wpctl set-mute returns non-zero (PipeWire absent on PulseAudio host!)
            err_out("Could not connect to PipeWire"),
            // pactl get-sink-volume -> 98%
            ok_out("Volume: front-left: 64225 /  98% / -0.52 dB,   front-right: 64225 /  98%"),
            // pactl set-sink-mute 0
            ok_out(""),
            // pactl set-sink-volume 100% (clamped, NOT 104%!)
            ok_out(""),
            // post-op queries
            ok_out("Volume: front-left: 65536 / 100% / 0.00 dB"),
            ok_out("Mute: no\n"),
        ]);

        let payload = execute_volume_op_with_runner(
            VolumeOp::Up {
                step_bps: 625,
                show_gui: false,
            },
            &runner,
        )
        .expect("pactl fallback must succeed when wpctl exits non-zero");

        assert_eq!(
            payload,
            RpcPayload::VolumeAdjusted {
                percent: Some(100),
                muted: Some(false),
            }
        );
        let calls = runner.calls();
        assert_eq!(calls[0].0, "wpctl");
        assert_eq!(calls[1].0, "pactl");
        assert_eq!(
            calls[3],
            (
                "pactl".to_owned(),
                vec![
                    "set-sink-volume".to_owned(),
                    "@DEFAULT_SINK@".to_owned(),
                    "100%".to_owned()
                ]
            )
        );
    }

    #[test]
    fn pactl_fallback_fires_on_wpctl_not_found() {
        let runner = FakeRunner::new(vec![
            Err(io::Error::new(io::ErrorKind::NotFound, "wpctl missing")),
            ok_out(""),
            ok_out("Volume: front-left: 32768 /  50%"),
            ok_out("Mute: yes\n"),
        ]);
        let payload = execute_volume_op_with_runner(VolumeOp::Mute { show_gui: false }, &runner)
            .expect("pactl fallback on NotFound");
        assert_eq!(
            payload,
            RpcPayload::VolumeAdjusted {
                percent: Some(50),
                muted: Some(true),
            }
        );
    }

    #[test]
    fn both_backends_failing_returns_descriptive_error() {
        let runner = FakeRunner::new(vec![
            Err(io::Error::new(io::ErrorKind::NotFound, "no wpctl")),
            Err(io::Error::new(io::ErrorKind::NotFound, "no pactl")),
        ]);
        let err = execute_volume_op_with_runner(VolumeOp::MuteToggle { show_gui: false }, &runner)
            .expect_err("must fail when neither wpctl nor pactl exists");
        assert!(err.to_string().contains("wpctl"));
        assert!(err.to_string().contains("pactl"));
        assert_eq!(parse_pactl_mute("Mute: yes\n"), Some(true));
        assert_eq!(parse_pactl_mute("Mute: no\n"), Some(false));
        assert_eq!(parse_pactl_mute("Mute: unknown\n"), None);
        assert_eq!(parse_pactl_mute("cannot query sink"), None);
    }
}
