#![allow(clippy::expect_used)]

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use zbus::{Connection, connection};

pub(super) struct PrivateDbus {
    _dir: tempfile::TempDir,
    pub(super) address: String,
    child: Child,
}

impl PrivateDbus {
    pub(super) async fn start() -> Self {
        Self::with_policy("--session").await
    }

    pub(super) async fn with_policy(policy: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("session-bus.sock");
        let address = format!("unix:path={}", sock.display());
        let child = Command::new("dbus-daemon")
            .args([
                policy,
                "--nofork",
                "--nopidfile",
                &format!("--address={address}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run live Wayland D-Bus tests");

        // Install the cleanup guard before the first cancellable wait.
        let bus = Self {
            _dir: dir,
            address,
            child,
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sock.exists() {
            assert!(
                Instant::now() < deadline,
                "dbus-daemon failed to bind {}",
                sock.display()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        bus
    }

    pub(super) async fn connect(&self) -> Connection {
        connection::Builder::address(self.address.as_str())
            .expect("valid D-Bus address")
            .build()
            .await
            .expect("connect to private dbus-daemon")
    }
}

impl Drop for PrivateDbus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
