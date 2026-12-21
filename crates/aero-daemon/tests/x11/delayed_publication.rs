use super::*;
use aero_daemon::wal::read_and_verify_wal;
use std::fs;

const LIMIT: Duration = Duration::from_secs(3);

fn number(row: &str, field: &str) -> Option<u64> {
    row.split_whitespace()
        .find_map(|part| part.strip_prefix(field))?
        .parse()
        .ok()
}

fn expired(row: &str) -> bool {
    row.starts_with("x11_wal_us:")
        && row.contains("in_first32=true")
        && row.contains("rename=Some(")
        && row.contains("\"deadline\"")
        && row.contains("hide_dispatch=None")
}

fn fresh_dispatch(trace: &str, plan: u64, seq: u64) -> Option<&str> {
    let mut rows = trace.lines();
    rows.find(|row| {
        expired(row)
            && number(row, "plan=") == Some(plan)
            && number(row, "seq=") == Some(seq)
            && row.contains("renamed=Some((")
            && row.contains(", true))")
            && row.contains("\"ok\"")
    })?;
    // Never skip an intervening dispatch to find a later successful retry.
    let row =
        rows.find(|row| row.starts_with("x11_wal_us:") && row.contains("hide_dispatch=Some("))?;
    (number(row, "plan=")? > plan
        && number(row, "seq=")? > seq
        && row.contains("in_first32=true")
        && row.contains("\"ack\""))
    .then_some(row)
}

fn verified(trace: &str, plan: u64, seq: u64) -> Option<(u64, u64)> {
    let row = fresh_dispatch(trace, plan, seq)?;
    (row.contains("in_first32=true reused=true") && row.contains("rename=None renamed=None"))
        .then_some((number(row, "plan=")?, number(row, "seq=")?))
}

pub(super) fn start(dir: &Path, display: &str, sock: &Path, wal: &Path) -> ChildGuard {
    let shim = dir.join("delay.so");
    assert!(
        Command::new("cc")
            .args(["-shared", "-fPIC", "-Wall", "-Werror"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/x11/delayed_publication.c"))
            .arg("-o")
            .arg(&shim)
            .status()
            .is_ok_and(|s| s.success())
    );
    ChildGuard {
        child: daemon_command(display, sock, wal, &write_test_config(dir))
            .env_remove("AEROGRID_LOADED_TIMINGS")
            .env_remove("AEROGRID_MEASURE_LOADED")
            .env("LD_PRELOAD", shim)
            .env("AG_TEST_WAL", wal)
            .env("AG_TEST_ARM", dir.join("arm"))
            .env("AG_TEST_CUT", dir.join("cut"))
            .env("AG_TEST_AFTER", dir.join("after"))
            .spawn()
            .unwrap_or_else(|e| panic!("{e}")),
    }
}

pub(super) async fn fullscreen_and_churn() {
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let dir = tmp.path();
    let x = XvfbSession::start(1920, 1080).await;
    let sock = dir.join("run/s.sock");
    let wal = dir.join("state/recovery.json");
    let mut daemon = start(dir, &x.display, &sock, &wal);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&x.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let create = |title| {
        create_test_window(
            &conn,
            root,
            &atoms,
            title,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    let command = |args: &[&str]| assert_eq!(ipc_cmd(&sock, args).exit_code, 0);
    let left = create("Left");
    assert!(poll_until(LIMIT, || read_input_focus(&conn) == left).await);
    command(&["macos-native-fullscreen", "on"]);
    let mut windows = vec![left];
    for split in [false, true] {
        if split {
            command(&["macos-native-fullscreen", "off"]);
            windows.push(create("Right"));
            assert!(fs::write(dir.join("after"), []).is_ok());
        }
        let geometry = || {
            if split {
                read_geom(&conn, left) == (0, 0, 960, 1080)
                    && read_geom(&conn, windows[1]) == (960, 0, 960, 1080)
            } else {
                read_geom(&conn, left) == (0, 0, 1920, 1080)
                    && has_state_atom(&conn, &atoms, left, atoms._NET_WM_STATE_FULLSCREEN)
            }
        };
        let visible = |state| {
            windows
                .iter()
                .all(|&w| observed_visibility(&conn, &atoms, w) == Some(state))
        };
        assert!(poll_until(LIMIT, || geometry() && visible(true)).await);
        // Prime a real replacement, not a first-file create.
        command(&["workspace", "2"]);
        assert!(
            poll_until(LIMIT, || visible(false)
                && journal_matches_hidden(&wal, daemon.pid(), &windows))
            .await
        );
        let restored =
            || visible(true) && geometry() && journal_matches_hidden(&wal, daemon.pid(), &[]);
        command(&["workspace", "1"]);
        assert!(poll_until(LIMIT, restored).await);
        // An empty destination keeps the retry's coverage identical. A simultaneous
        // incoming show can prune the journal and require a fresh physical write.
        delayed_switch(dir, &conn, &atoms, daemon.pid(), &windows, split).await;
        if split {
            use std::os::unix::process::ExitStatusExt;
            let control = create("Control");
            let full = || {
                observed_visibility(&conn, &atoms, control) == Some(true)
                    && read_geom(&conn, control) == (0, 0, 1920, 1080)
            };
            assert!(poll_until(LIMIT, full).await);
            assert!(visible(false));
            assert!(journal_matches_hidden(&wal, daemon.pid(), &windows));
            let mask = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
            let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
            assert!(
                conn.change_window_attributes(control, &attrs)
                    .is_ok_and(|c| c.check().is_ok())
            );
            drain_switch_events(&conn);
            assert!(daemon.child.kill().is_ok());
            assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
            assert!(
                poll_until(Duration::from_secs(4), || {
                    matches!(wal.try_exists(), Ok(false)) && visible(true) && geometry() && full()
                })
                .await
            );
            assert_control_untouched(&conn, &atoms, control);
        } else {
            command(&["workspace", "1"]);
            assert!(poll_until(LIMIT, restored).await);
        }
    }
}

fn check_markers(conn: &RustConnection, atoms: &X11Atoms, doc: &aero_daemon::wal::WalDocument) {
    for entry in &doc.payload.entries {
        let aero_platform::HideMethod::X11UnmapMarked(token) = entry.hide_method else {
            panic!("unmarked")
        };
        let win = Window::try_from(entry.handle.0).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            read_cardinal_vec(conn, win, atoms._AEROGRID_WINDOW_LIFETIME),
            Some(token.to_vec())
        );
    }
}

pub(super) struct UnionCut {
    plan: u64,
    seq: u64,
    started: Instant,
    cut: PathBuf,
}

impl UnionCut {
    pub(super) fn arm(dir: &Path) -> Self {
        assert!(fs::write(dir.join("after"), []).is_ok());
        assert!(fs::write(dir.join("arm"), []).is_ok());
        Self {
            plan: 0,
            seq: 0,
            started: Instant::now(),
            cut: dir.join("cut"),
        }
    }

    pub(super) fn remaining(&self) -> Duration {
        LIMIT.saturating_sub(self.started.elapsed())
    }

    pub(super) fn capture(&mut self, conn: &RustConnection, atoms: &X11Atoms, wal: &Path) {
        let Ok(Some(doc)) = read_and_verify_wal(wal) else {
            panic!("missing union")
        };
        check_markers(conn, atoms, &doc);
        self.seq = doc.payload.wal_seq;
    }

    // The recorded wait survives its deadline. The writer remains fenced either
    // way; a slow debug RPC need not sample the brief interval before timeout.
    pub(super) async fn await_writer_fence(&mut self, sock: &Path) {
        let mut trace = String::new();
        assert!(
            poll_until(self.remaining(), || {
                if !self.cut.exists() {
                    return false;
                }
                trace = hide_trace(sock, "Control");
                let Some(row) = trace.lines().find(|row| {
                    row.starts_with("x11_wal_us:")
                        && number(row, "seq=") == Some(self.seq)
                        && row.contains("in_first32=true")
                        && row.contains("wait=Some(")
                        && (row.contains("verdict=None") || expired(row))
                        && row.contains("rename=Some(")
                        && row.contains("renamed=None")
                        && row.contains("hide_dispatch=None")
                }) else {
                    return false;
                };
                self.plan = number(row, "plan=").unwrap_or_else(|| panic!("{row}"));
                true
            })
            .await,
            "missing fenced WAL wait for union seq={}: {trace}",
            self.seq
        );
    }

    pub(super) async fn release(
        &self,
        sock: &Path,
        conn: &RustConnection,
        atoms: &X11Atoms,
        control: Window,
    ) {
        let mut trace = String::new();
        assert!(
            poll_until(self.remaining(), || {
                trace = hide_trace(sock, "Control");
                trace.lines().any(|row| {
                    expired(row)
                        && row.contains("renamed=None")
                        && number(row, "plan=") == Some(self.plan)
                        && number(row, "seq=") == Some(self.seq)
                })
            })
            .await,
            "missing union deadline: {trace}"
        );
        assert_eq!(observed_visibility(conn, atoms, control), Some(true));
        while let Some(event) = conn.poll_for_event().unwrap_or_else(|e| panic!("{e}")) {
            assert!(!matches!(event, Event::UnmapNotify(e) if e.window == control));
        }
        assert!(fs::remove_file(&self.cut).is_ok());
    }

    pub(super) fn authorized(
        &self,
        sock: &Path,
        wal: &Path,
        conn: &RustConnection,
        atoms: &X11Atoms,
        pid: u32,
        control: Window,
    ) -> bool {
        let trace = hide_trace(sock, "Control");
        let Some(row) = fresh_dispatch(&trace, self.plan, self.seq) else {
            return false;
        };
        let Ok(Some(doc)) = read_and_verify_wal(wal) else {
            return false;
        };
        let [entry] = doc.payload.entries.as_slice() else {
            return false;
        };
        if doc.payload.daemon_pid != pid
            || entry.handle.0 != u64::from(control)
            || entry.pid != std::process::id()
            || doc.payload.wal_seq <= self.seq
        {
            return false;
        }
        check_markers(conn, atoms, &doc);
        // Receipt pruning can replace the union before retry, or advance
        // physical coverage after dispatch. Logical and disk seqs may differ.
        let Some(seq) = number(row, "seq=") else {
            return false;
        };
        let reused = row.contains("reused=true");
        let valid = if reused {
            row.contains("rename=None renamed=None")
        } else {
            doc.payload.wal_seq >= seq
                && row.contains("rename=Some(")
                && row.contains("renamed=Some((")
                && row.contains(", true))")
                && row.contains("\"ok\"")
        };
        if valid {
            println!(
                "reversal union={} deadline; Control ack={seq} reused={reused} physical={}",
                self.seq, doc.payload.wal_seq
            );
        }
        valid
    }
}

async fn delayed_switch(
    dir: &Path,
    conn: &RustConnection,
    atoms: &X11Atoms,
    pid: u32,
    windows: &[Window],
    split: bool,
) {
    let sock = dir.join("run/s.sock");
    let wal = dir.join("state/recovery.json");
    let cut = dir.join("cut");
    let visible = |state| {
        windows
            .iter()
            .all(|&w| observed_visibility(conn, atoms, w) == Some(state))
    };
    drain_switch_events(conn);
    assert!(fs::write(dir.join("arm"), []).is_ok());
    let start = Instant::now();
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    // Inspect the held image while the original deadline is still running.
    // Once it expires, release promptly so retries can take the writer lock.
    let held = |row: &str| {
        row.starts_with("x11_wal_us:")
            && row.contains("in_first32=true")
            && row.contains("rename=Some(")
            && row.contains("renamed=None")
    };
    let mut trace = String::new();
    assert!(
        poll_until(LIMIT, || {
            if !cut.exists() {
                return false;
            }
            trace = hide_trace(&sock, "Left");
            trace.lines().any(held)
        })
        .await,
        "missed rename: {trace}"
    );
    let row = trace
        .lines()
        .find(|row| held(row))
        .unwrap_or_else(|| panic!("{trace}"));
    let plan = number(row, "plan=").unwrap_or_else(|| panic!("{row}"));
    let seq = number(row, "seq=").unwrap_or_else(|| panic!("{row}"));
    let staged = if split {
        wal.clone()
    } else {
        assert!(journal_matches_hidden(&wal, pid, &[]));
        wal.with_file_name(format!(".recovery.json.tmp.{pid}.{seq}"))
    };
    assert!(journal_matches_hidden(&staged, pid, windows));
    let Ok(Some(doc)) = read_and_verify_wal(&staged) else {
        panic!("missing staged WAL")
    };
    assert_eq!(doc.payload.wal_seq, seq);
    check_markers(conn, atoms, &doc);
    assert!(
        poll_until(LIMIT.saturating_sub(start.elapsed()), || {
            trace = hide_trace(&sock, "Left");
            trace.lines().any(|row| {
                expired(row)
                    && held(row)
                    && number(row, "plan=") == Some(plan)
                    && number(row, "seq=") == Some(seq)
            })
        })
        .await,
        "missed deadline: {trace}"
    );
    assert!(visible(true));
    while let Some(event) = conn.poll_for_event().unwrap_or_else(|e| panic!("{e}")) {
        assert!(!matches!(event, Event::UnmapNotify(e) if windows.contains(&e.window)));
    }
    assert!(fs::remove_file(&cut).is_ok());
    let mut trace = String::new();
    assert!(
        poll_until(LIMIT.saturating_sub(start.elapsed()), || {
            if !visible(false) || read_and_verify_wal(&wal).ok().flatten().as_ref() != Some(&doc) {
                return false;
            }
            trace = hide_trace(&sock, "Left");
            let Some(retry) = verified(&trace, plan, seq) else {
                return false;
            };
            if split {
                trace = hide_trace(&sock, "Right");
                return verified(&trace, plan, seq) == Some(retry);
            }
            true
        })
        .await,
        "late plan={plan} seq={seq}: {trace} {}",
        hide_trace(&sock, "Left")
    );
}
