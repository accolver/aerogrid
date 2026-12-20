//! Native #191 fixture. The observer must not retain the session or its lock FD.

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, mpsc};

use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};

static SOCKET: OnceLock<PathBuf> = OnceLock::new();
static VERIFIED: OnceLock<()> = OnceLock::new();

fn contended(socket: &Path) -> bool {
    // Linux flock conflicts even in one process when the contender uses a
    // separate open file description. This opens s.lock afresh each time.
    matches!(
        try_acquire_socket_lock(socket),
        Ok(SocketLockAttempt::HeldByAnotherProcess)
    )
}

struct OnCancel(PathBuf, mpsc::SyncSender<bool>);

impl Drop for OnCancel {
    fn drop(&mut self) {
        let _ = self.1.try_send(contended(&self.0));
    }
}

pub(super) fn arm(rt: &tokio::runtime::Runtime) -> Option<mpsc::Receiver<bool>> {
    let socket = SOCKET.get()?;
    let (tx, rx) = mpsc::sync_channel(1);
    // Capture before spawning: cancellation need not wait for a first poll.
    // Dropping the JoinHandle detaches the task; only runtime shutdown can
    // cancel it. No timer, signal or parent scheduling is used to sample it.
    let probe = OnCancel(socket.clone(), tx);
    drop(rt.spawn(async move {
        std::future::pending::<()>().await;
        drop(probe);
    }));
    Some(rx)
}

pub(super) fn verify(probe: Option<mpsc::Receiver<bool>>) {
    if let Some(rx) = probe {
        let during = rx.try_recv();
        let after = SOCKET.get().is_some_and(|socket| contended(socket));
        if during != Ok(true) || !after {
            eprintln!("s.lock contention during shutdown: {during:?}, after timeout: {after}");
            std::process::exit(2);
        }
        println!("PASS: s.lock contended during cancellation and after runtime shutdown");
        let _ = VERIFIED.set(());
    }
}

#[test]
#[ignore = "v0.5.0 L5 #191: started by the disposable blocked-reload compositor fixture"]
fn blocked_reload_daemon() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = serde_json::from_str(&std::env::var("AEROGRID_LOCK_PROBE_ARGS")?)?;
    let socket = PathBuf::from(std::env::var("AEROSPACE_SOCKET")?);
    let _ = SOCKET.set(socket.clone());
    let status = super::run_args(&args);
    if status != 0 {
        std::process::exit(status.into());
    }
    if VERIFIED.get().is_none()
        || !matches!(
            try_acquire_socket_lock(&socket)?,
            SocketLockAttempt::Acquired(_)
        )
    {
        return Err("missing lock evidence or session lock still held".into());
    }
    Ok(())
}
