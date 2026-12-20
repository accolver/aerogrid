"""Deterministic tests for the GNOME loaded workspace chord harness (#32)."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import desktop
import wayland_budgets


REPO_ROOT = Path(__file__).resolve().parents[2]
RUNNER = REPO_ROOT / "tests/e2e/linux-wayland/run-compositor.sh"


def make_private_tree(base):
    root = Path(base) / "aerogrid-test.Ab12Cd34"
    root.mkdir(mode=0o700)
    os.chmod(root, 0o700)
    for sub in ("home", "run", "data", "config", "cache", "state"):
        p = root / sub
        p.mkdir(mode=0o700)
        os.chmod(p, 0o700)
    return root, root / "run"


def make_env(root, shell_pid=4242, **overrides):
    env = {
        "AEROGRID_BUDGETS": "loaded",
        "AEROGRID_GNOME_LOADED_CHORDS": "1",
        "AEROGRID_MEASURE_LOADED": "0",
        "AEROGRID_GNOME_TRACE": "0",
        "AEROGRID_GNOME_WAL_TIMINGS": "0",
        "AEROGRID_X11_WAL_TIMINGS": "0",
        "AEROGRID_SHELL_PID": str(shell_pid),
        "GSETTINGS_BACKEND": "keyfile",
        "HOME": str(root / "home"),
        "XDG_RUNTIME_DIR": str(root / "run"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "XDG_STATE_HOME": str(root / "state"),
        "WAYLAND_DISPLAY": "aerogrid-test",
        "DBUS_SESSION_BUS_ADDRESS": "unix:abstract=/tmp/dbus-private",
        "DBUS_SYSTEM_BUS_ADDRESS": "unix:abstract=/tmp/dbus-private",
        "AEROSPACE_SOCKET": str(root / "run/aerospace-rs/s.sock"),
    }
    env.update(overrides)
    return env


def make_proc(base, pid, argv):
    proc = Path(base) / "proc"
    pdir = proc / str(pid)
    pdir.mkdir(parents=True, exist_ok=True)
    (pdir / "cmdline").write_bytes(("\0".join(argv) + "\0").encode())
    return proc


def make_windows(hidden=False, focus_id=100):
    windows = []
    for i in range(50):
        left = 4 if i else 0
        right = 4 if i < 49 else 0
        windows.append({
            "id": 100 + i,
            "handle": 100 + i,
            "pid": 2000 + (i % 15),
            "title": f"AeroGridFixture-{i}",
            "frame": [8 + 160 * i + left, 8, 160 - left - right, 784],
            "minimized": hidden,
            "focused": (not hidden) and (100 + i == focus_id),
        })
    return windows


def make_frame(seq, *, hidden=False, focus_id=100, actions=None, serial=0,
               receipt=None, ready=True, observer_gen=1, error=None):
    return {
        "seq": seq,
        "area": [0, 0, 8016, 800],
        "windows": make_windows(hidden=hidden, focus_id=focus_id),
        "outputs": [[0, 0, 8016, 800]],
        "primary": 1,
        "areas": [[0, 0, 8016, 800]],
        "chords": {
            "observer_gen": observer_gen,
            "ready": ready,
            "overview": not ready,
            "normal": ready,
            "modal_count": 0,
            "grabbed": False,
            "has_grab_actor": False,
            "none_action": 0,
            "actions": actions or {"2": 71, "1": 72},
            "serial": serial,
            "receipt": receipt,
            "error": error,
        },
    }


class FakeProcess:
    def __init__(self, pid, exit_code=0):
        self.pid = pid
        self.args = ["fake"]
        self.returncode = None
        self._exit_code = exit_code
        self.terminated = False

    def poll(self):
        return self.returncode

    def terminate(self):
        self.terminated = True
        self.returncode = self._exit_code

    def wait(self, timeout=None):
        return self.returncode


class RunnerGuardTests(unittest.TestCase):
    def run_runner(self, desktop_arg, extra_env):
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "AEROGRID_BUDGETS": "loaded",
            "AEROGRID_GNOME_LOADED_CHORDS": "1",
        }
        env.update(extra_env)
        return subprocess.run(
            ["bash", str(RUNNER), desktop_arg],
            env=env,
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_runner_rejects_disallowed_chord_combinations(self):
        cases = [
            ("kde", {}),
            ("gnome", {"AEROGRID_BUDGETS": "loaded-live"}),
            ("gnome", {"AEROGRID_BUDGETS": "1"}),
            ("gnome", {"AEROGRID_BUDGETS": "0"}),
            ("gnome", {"AEROGRID_TOOLKIT": "qt"}),
            ("gnome", {"AEROGRID_MODAL": "1"}),
            ("gnome", {"AEROGRID_GESTURES": "1"}),
            ("gnome", {"AEROGRID_MIXED": "1"}),
            ("gnome", {"AEROGRID_MINIMIZE_REFRESH": "1"}),
            ("gnome", {"AEROGRID_KWIN_EXISTING": "1"}),
            ("gnome", {"AEROGRID_GNOME_WAL_COLLISION": "1"}),
            ("gnome", {"AEROGRID_EXPERIMENTAL_MINIMIZE": "1"}),
            ("gnome", {"AEROGRID_EXPERIMENTAL_RESIZE_PARK": "1"}),
            ("gnome", {"AEROGRID_GNOME_LOADED_CHORDS": "2"}),
            ("gnome", {"AEROGRID_MEASURE_LOADED": "2"}),
        ]
        for desktop_arg, extra in cases:
            with self.subTest(desktop_arg=desktop_arg, extra=extra):
                res = self.run_runner(desktop_arg, extra)
                self.assertEqual(res.returncode, 2, f"expected exit 2, got {res.returncode}: {res.stderr}")

    def test_runner_forces_trace_off_and_480s_only_for_gnome_chords(self):
        text = RUNNER.read_text()
        self.assertIn("unset AEROGRID_LOADED_TIMINGS AEROGRID_GNOME_CHORD_TIMINGS", text)
        self.assertIn("limit=480", text)
        self.assertIn("AEROGRID_GNOME_LOADED_CHORDS", text)

    def test_runner_has_single_private_session_guard_and_single_experimental_loop(self):
        text = RUNNER.read_text()
        # Only one experimental-variable loop (inside the shared helper).
        self.assertEqual(text.count("compgen -v AEROGRID_EXPERIMENTAL_"), 1)
        # Only one GNOME chords private-session guard block, strictly before WAYLAND_DISPLAY is exported
        # and before exec_ready.
        wayland_export = text.index("export WAYLAND_DISPLAY=aerogrid-test")
        exec_ready = text.index("if [[ ${exec_ready:-0} != 1 ]]; then")
        launch = text.index("/usr/bin/python3 -B tests/e2e/desktop.py")
        self.assertLess(exec_ready, launch)
        self.assertIn("\n    exit 1\nfi", text[exec_ready:launch])
        guard_marker = "${AEROGRID_GNOME_TRACE:-} == 0 && ${AEROGRID_GNOME_WAL_TIMINGS:-} == 0"
        self.assertEqual(text.count(guard_marker), 1)
        guard_pos = text.index(guard_marker)
        self.assertLess(guard_pos, wayland_export)
        self.assertLess(guard_pos, exec_ready)
        self.assertNotIn("AEROGRID_GNOME_LOADED_CHORDS", text[wayland_export:])


class DesktopConfigAndEnvTests(unittest.TestCase):
    def test_daemon_env_strips_selectors_and_gates_v2_opt_in(self):
        inherited = {
            "PATH": "/usr/bin",
            "XDG_RUNTIME_DIR": "/tmp/aerogrid-test.Ab12Cd34/run",
            "AEROGRID_BUDGETS": "loaded",
            "AEROGRID_GNOME_LOADED_CHORDS": "1",
            "AEROGRID_MEASURE_LOADED": "1",
            "AEROGRID_LOADED_TIMINGS": "/tmp/stale.json",
            "AEROGRID_GNOME_CHORD_TIMINGS": "1",
            "AEROGRID_GNOME_WAL_TIMINGS": "1",
            "AEROGRID_X11_WAL_TIMINGS": "1",
            "AEROGRID_GNOME_TRACE": "1",
            "AEROGRID_EXPERIMENTAL_MINIMIZE": "1",
        }

        # Uninstrumented GNOME chord control: stripped selectors, zero opt-ins.
        control = desktop.build_daemon_env(inherited, timings=False, probe=None, chords=True)
        self.assertNotIn("AEROGRID_LOADED_TIMINGS", control)
        self.assertNotIn("AEROGRID_GNOME_CHORD_TIMINGS", control)
        self.assertNotIn("AEROGRID_BUDGETS", control)
        self.assertNotIn("AEROGRID_GNOME_LOADED_CHORDS", control)
        self.assertNotIn("AEROGRID_EXPERIMENTAL_MINIMIZE", control)
        self.assertEqual(control["AEROGRID_GNOME_WAL_TIMINGS"], "0")
        self.assertEqual(control["AEROGRID_X11_WAL_TIMINGS"], "0")

        # Measured GNOME chord run: both opt-ins come from Probe(work, "gnome", gnome_chords=True).
        class FakeProbe:
            def __init__(self, gnome_chords):
                self.env = {
                    "AEROGRID_LOADED_TIMINGS": "/tmp/aerogrid-test.Ab12Cd34/run/loaded-timings.json",
                    "AEROGRID_X11_WAL_TIMINGS": "0",
                    "AEROGRID_GNOME_WAL_TIMINGS": "0",
                }
                if gnome_chords:
                    self.env["AEROGRID_GNOME_CHORD_TIMINGS"] = "1"

        measured = desktop.build_daemon_env(inherited, timings=False, probe=FakeProbe(True), chords=True)
        self.assertEqual(measured["AEROGRID_GNOME_CHORD_TIMINGS"], "1")
        self.assertTrue(measured["AEROGRID_LOADED_TIMINGS"].endswith("loaded-timings.json"))
        self.assertNotIn("AEROGRID_GNOME_LOADED_CHORDS", measured)

        # IPC-only measured run: no chord timings opt-in.
        ipc_only = desktop.build_daemon_env(inherited, timings=False, probe=FakeProbe(False), chords=False)
        self.assertNotIn("AEROGRID_GNOME_CHORD_TIMINGS", ipc_only)
        self.assertIn("AEROGRID_LOADED_TIMINGS", ipc_only)

        # Missing AEROGRID_GNOME_CHORD_TIMINGS in measured chord probe fails closed.
        with self.assertRaises(RuntimeError):
            desktop.build_daemon_env(inherited, timings=False, probe=FakeProbe(False), chords=True)

    def test_config_includes_alt_bindings_only_when_chords_enabled(self):
        base = desktop.build_config(chords=False)
        self.assertNotIn("[mode.main.binding]", base)
        chords_cfg = desktop.build_config(chords=True)
        self.assertIn("[mode.main.binding]", chords_cfg)
        self.assertIn("alt-2 = 'workspace 2'", chords_cfg)
        self.assertIn("alt-1 = 'workspace 1'", chords_cfg)


class SessionIsolationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        # Create canonical /tmp/aerogrid-test.XXXXXXXX directly for exact regex test.
        self.root = Path(tempfile.mkdtemp(prefix="aerogrid-test.", dir="/tmp"))
        # Rename to exact 8-alnum suffix if mkdtemp included underscores.
        target = self.root
        if not target.name.removeprefix("aerogrid-test.").isalnum() or len(target.name) != len("aerogrid-test.12345678"):
            clean = Path("/tmp") / f"aerogrid-test.T{os.getpid() % 10000000:07d}"
            if clean.exists():
                clean = Path("/tmp") / f"aerogrid-test.U{os.getpid() % 10000000:07d}"
            self.root.rename(clean)
            self.root = clean
        os.chmod(self.root, 0o700)
        for sub in ("home", "run", "data", "config", "cache", "state"):
            p = self.root / sub
            p.mkdir(mode=0o700)
            os.chmod(p, 0o700)
        self.work = self.root / "run"
        self.addCleanup(lambda: subprocess.run(["rm", "-rf", str(self.root)], check=False))
        self.argv = [
            "gnome-shell", "--wayland", "--no-x11", "--headless",
            "--virtual-monitor", "8016x800", "--wayland-display", "aerogrid-test",
        ]
        self.proc = make_proc(self.tmp, 4242, self.argv)

    def test_valid_private_session_passes(self):
        env = make_env(self.root, 4242)
        wayland_budgets.verify_private_gnome_session(
            self.work, 4242, env=env, proc_root=self.proc, dbus_owner=lambda: "(uint32 4242,)"
        )

    def test_isolation_guards_reject_host_leaks(self):
        env = make_env(self.root, 4242)
        for selector in ("1", "", "true"):
            with self.assertRaisesRegex(RuntimeError, "KWIN_WAL_TIMINGS"):
                wayland_budgets.verify_private_gnome_session(
                    self.work, 4242, env={**env, "AEROGRID_KWIN_WAL_TIMINGS": selector},
                    proc_root=self.proc, dbus_owner=lambda: "(uint32 4242,)"
                )
        # Wrong D-Bus owner
        with self.assertRaises(RuntimeError):
            wayland_budgets.verify_private_gnome_session(
                self.work, 4242, env=env, proc_root=self.proc, dbus_owner=lambda: "(uint32 9999,)"
            )
        # Leaked DISPLAY
        with self.assertRaises(RuntimeError):
            wayland_budgets.verify_private_gnome_session(
                self.work, 4242, env={**env, "DISPLAY": ":0"}, proc_root=self.proc,
                dbus_owner=lambda: "(uint32 4242,)"
            )
        # Wrong GSETTINGS_BACKEND
        with self.assertRaises(RuntimeError):
            wayland_budgets.verify_private_gnome_session(
                self.work, 4242, env={**env, "GSETTINGS_BACKEND": "dconf"}, proc_root=self.proc,
                dbus_owner=lambda: "(uint32 4242,)"
            )
        # Missing --no-x11 in cmdline
        bad_proc = make_proc(self.tmp, 4243, ["gnome-shell", "--wayland", "--headless",
                                              "--virtual-monitor", "8016x800", "--wayland-display", "aerogrid-test"])
        with self.assertRaises(RuntimeError):
            wayland_budgets.verify_private_gnome_session(
                self.work, 4243, env={**env, "AEROGRID_SHELL_PID": "4243"}, proc_root=bad_proc,
                dbus_owner=lambda: "(uint32 4243,)"
            )
        # Loose root permissions
        os.chmod(self.root, 0o755)
        try:
            with self.assertRaises(RuntimeError):
                wayland_budgets.verify_private_gnome_session(
                    self.work, 4242, env=env, proc_root=self.proc, dbus_owner=lambda: "(uint32 4242,)"
                )
        finally:
            os.chmod(self.root, 0o700)


class ChordSettlingAndTeardownTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.work = Path(tmp.name)
        (self.work / "observer-generation").write_text("1\n")
        self.original = {w["id"]: w for w in make_windows(hidden=False, focus_id=100)}
        self.pinned = {"2": 71, "1": 72, "none": 0}
        self.manager = FakeProcess(5000)
        self.clients = [FakeProcess(2000 + i) for i in range(15)]

    def test_chords_free_before_launch_and_pin_after_connect(self):
        # Not free before launch -> rejects.
        (self.work / "frames.json").write_text(json.dumps(make_frame(1, actions={"2": 71, "1": 0})))
        with self.assertRaises(RuntimeError):
            wayland_budgets.verify_chords_free(
                self.work, 4242, dbus_owner=lambda: "(uint32 4242,)"
            )

        # Both free -> passes.
        (self.work / "frames.json").write_text(json.dumps(make_frame(2, actions={"2": 0, "1": 0})))
        wayland_budgets.verify_chords_free(
            self.work, 4242, dbus_owner=lambda: "(uint32 4242,)"
        )

        # Duplicate non-NONE action IDs -> rejected by registration wait.
        (self.work / "frames.json").write_text(json.dumps(make_frame(3, actions={"2": 71, "1": 71})))
        def immediate_wait(label, probe, children, timeout=5):
            res = probe()
            if not res:
                raise TimeoutError(label)
            return res
        with self.assertRaises(TimeoutError):
            wayland_budgets.wait_chords_registered(
                self.work, 4242, [self.manager], immediate_wait, dbus_owner=lambda: "(uint32 4242,)"
            )

        # Distinct non-NONE actions -> pinned.
        (self.work / "frames.json").write_text(json.dumps(make_frame(4, actions={"2": 71, "1": 72})))
        pinned = wayland_budgets.wait_chords_registered(
            self.work, 4242, [self.manager], immediate_wait, dbus_owner=lambda: "(uint32 4242,)"
        )
        self.assertEqual(pinned, {"2": 71, "1": 72, "none": 0})

    def test_two_frame_streak_ignores_rereads_and_resets_on_mismatch(self):
        receipt = {"serial": 1, "target": "2", "press_us": 1000, "release_us": 1010}
        frames = iter([
            # Pre-injection stale receipt (serial=0) -> ignored
            make_frame(11, hidden=True, serial=0, receipt=None),
            # First matching frame (seq 12) -> streak 1
            make_frame(12, hidden=True, serial=1, receipt=receipt),
            # Reread of seq 12 -> MUST NOT advance streak to 2
            make_frame(12, hidden=True, serial=1, receipt=receipt),
            # Mismatch on seq 13 (not hidden) -> resets streak to 0
            make_frame(13, hidden=False, serial=1, receipt=receipt),
            # Fresh match on seq 14 -> streak 1 (this becomes first_match_ns)
            make_frame(14, hidden=True, serial=1, receipt=receipt),
            # Reread of seq 14 -> ignored
            make_frame(14, hidden=True, serial=1, receipt=receipt),
            # Second distinct matching frame on seq 15 -> streak 2 -> done!
            make_frame(15, hidden=True, serial=1, receipt=receipt),
        ])
        times = iter(range(100, 1000, 10))

        result = wayland_budgets.wait_chord_settled(
            self.work,
            self.manager,
            self.clients,
            self.original,
            self.pinned,
            expected_serial=1,
            target="2",
            expected_focus=None,
            pre_seq=10,
            last_release_us=None,
            probes=[],
            reader=lambda: next(frames),
            clock_ns=lambda: next(times),
            sleep=lambda _: None,
            timeout=5,
        )
        self.assertEqual(result["seq"], 15)
        self.assertEqual(result["release_us"], 1010)
        self.assertIsNone(result["focus"])
        # First matching frame of the confirmed streak (seq 14) must be strictly after receipt (seq 12)
        # and strictly before confirmation frame (seq 15).
        self.assertGreater(result["first_match_ns"], result["first_receipt_ns"])

    def test_rejects_regressing_serial_action_drift_and_observer_restart(self):
        receipt = {"serial": 1, "target": "2", "press_us": 1000, "release_us": 1010}
        bad = make_frame(11, hidden=True, serial=1, receipt=receipt)
        bad["chords"]["observer_gen"] = True
        with self.assertRaisesRegex(RuntimeError, "generation"):
            wayland_budgets.check_chord_frame_meta(self.work, bad)
        invalid = iter([make_frame(i, hidden=True, serial=1, receipt=dict(receipt, serial=True))
                        for i in (11, 12)])
        with self.assertRaisesRegex(RuntimeError, "receipt"):
            wayland_budgets.wait_chord_settled(
                self.work, self.manager, self.clients, self.original, self.pinned,
                expected_serial=1, target="2", expected_focus=None, pre_seq=10,
                last_release_us=None, probes=[], reader=lambda: next(invalid), sleep=lambda _: None,
            )

        # Regressing serial after receipt seen
        regressing = iter([
            make_frame(11, hidden=True, serial=1, receipt=receipt),
            make_frame(12, hidden=True, serial=0, receipt=None),
        ])
        with self.assertRaisesRegex(RuntimeError, "serial"):
            wayland_budgets.wait_chord_settled(
                self.work, self.manager, self.clients, self.original, self.pinned,
                expected_serial=1, target="2", expected_focus=None, pre_seq=10,
                last_release_us=None, probes=[], reader=lambda: next(regressing), sleep=lambda _: None,
            )

        # Action drift mid-wait
        drift = iter([make_frame(11, hidden=True, serial=1, receipt=receipt, actions={"2": 88, "1": 72})])
        with self.assertRaisesRegex(RuntimeError, "action"):
            wayland_budgets.wait_chord_settled(
                self.work, self.manager, self.clients, self.original, self.pinned,
                expected_serial=1, target="2", expected_focus=None, pre_seq=10,
                last_release_us=None, probes=[], reader=lambda: next(drift), sleep=lambda _: None,
            )

        # Sticky observer error
        errored = iter([make_frame(11, hidden=False, serial=0, receipt=None, error="release_failed")])
        with self.assertRaisesRegex(RuntimeError, "release_failed"):
            wayland_budgets.wait_chord_settled(
                self.work, self.manager, self.clients, self.original, self.pinned,
                expected_serial=1, target="2", expected_focus=None, pre_seq=10,
                last_release_us=None, probes=[], reader=lambda: next(errored), sleep=lambda _: None,
            )

        # Observer restart detected via persistent generation file
        (self.work / "observer-generation").write_text("2\n")
        with self.assertRaisesRegex(RuntimeError, "observer"):
            wayland_budgets.wait_chord_settled(
                self.work, self.manager, self.clients, self.original, self.pinned,
                expected_serial=1, target="2", expected_focus=None, pre_seq=10,
                last_release_us=None, probes=[], reader=lambda: make_frame(11), sleep=lambda _: None,
            )

    def test_post_exit_restore_requires_newer_frame_visible_none_actions_and_no_journal(self):
        # Write stale journal first; remove it only before the final passing frame.
        wal = self.work / "recovery.json"
        wal.write_text("{}")

        step = {"n": 0}
        def reader():
            step["n"] += 1
            n = step["n"]
            if n == 1:
                # Baseline captured right after daemon exit
                return make_frame(50, hidden=False, actions={"2": 71, "1": 72})
            if n == 2:
                # Same seq as baseline -> must NOT qualify
                return make_frame(50, hidden=False, actions={"2": 0, "1": 0})
            if n == 3:
                # Newer frame, actions still grabbed -> must NOT qualify
                return make_frame(51, hidden=False, actions={"2": 71, "1": 0})
            if n == 4:
                # Newer frame, actions NONE, but journal still exists -> must NOT qualify
                return make_frame(52, hidden=False, actions={"2": 0, "1": 0})
            # Journal removed, newer frame, all 50 visible at original frames, actions NONE -> PASS!
            if wal.exists():
                wal.unlink()
            return make_frame(53, hidden=False, actions={"2": 0, "1": 0})

        seq = wayland_budgets.verify_post_exit_restore(
            self.work, 4242, self.clients, self.original,
            reader=reader, dbus_owner=lambda: "(uint32 4242,)", sleep=lambda _: None, timeout=5,
        )
        self.assertEqual(seq, 53)

    def test_full_loaded_measure_executes_102_ipc_and_100_chord_pairs_with_teardown(self):
        from contextlib import redirect_stdout
        import io
        from unittest import mock

        work = self.work
        before = make_frame(10, hidden=False, focus_id=100, actions={"2": 71, "1": 72}, serial=0)
        state = {
            "seq": 10,
            "workspace": "1",
            "hidden": False,
            "wal_seq": 0,
            "serial": 0,
            "receipt": None,
            "release_us": 10_000,
            "ipc_calls": [],
            "chord_calls": [],
            "terminated": False,
        }

        def write_journal():
            entries = (
                [{"handle": 100 + i, "pid": 2000 + (i % 15), "hide_method": "WaylandMinimize"} for i in range(50)]
                if state["workspace"] == "2" else []
            )
            (work / "recovery.json").write_text(json.dumps({
                "daemon_pid": self.manager.pid,
                "wal_seq": state["wal_seq"],
                "entries": entries,
            }))

        write_journal()

        def fake_timed(argv):
            if argv[0] == "/bin/true":
                return 0, 100_000
            target = argv[-1]
            state["ipc_calls"].append(target)
            state["workspace"] = target
            state["hidden"] = target == "2"
            state["wal_seq"] += 1 if target == "2" else 50
            write_journal()
            return 100, 1_000_000

        def fake_latest(w, kde):
            req_path = Path(w) / "chord.json"
            if req_path.exists():
                req = json.loads(req_path.read_text())
                req_path.unlink()
                state["chord_calls"].append((req["serial"], req["target"]))
                state["serial"] = req["serial"]
                state["workspace"] = req["target"]
                state["hidden"] = req["target"] == "2"
                press_us = state["release_us"] + 100
                release_us = press_us + 50
                state["release_us"] = release_us
                state["receipt"] = {
                    "serial": req["serial"],
                    "target": req["target"],
                    "press_us": press_us,
                    "release_us": release_us,
                }
                state["wal_seq"] += 1 if req["target"] == "2" else 50
                write_journal()
            state["seq"] += 1
            actions = {"2": 0, "1": 0} if state["terminated"] else {"2": 71, "1": 72}
            hidden = False if state["terminated"] else state["hidden"]
            return make_frame(
                state["seq"], hidden=hidden, focus_id=100, actions=actions,
                serial=state["serial"], receipt=state["receipt"],
            )

        def fake_query(*args):
            if args[:2] == ("list-workspaces", "--focused"):
                return state["workspace"]
            if args[:2] == ("list-windows", "--focused"):
                return "100"
            if args[:3] == ("list-windows", "--workspace", "1"):
                return "\n".join(f"{100 + i}|{2000 + (i % 15)}|AeroGridFixture-{i}" for i in range(50))
            raise AssertionError(f"unexpected query: {args}")

        orig_terminate = self.manager.terminate
        def terminate_and_clean():
            orig_terminate()
            state["terminated"] = True
            wal = work / "recovery.json"
            if wal.exists():
                wal.unlink()
        self.manager.terminate = terminate_and_clean

        checkpoints = {}
        out = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"AEROGRID_BUDGETS": "loaded"}),
            mock.patch.object(wayland_budgets, "idle_cpu", return_value=0.01),
            mock.patch.object(wayland_budgets, "memory", return_value=(4000, 4200, 4500)),
            mock.patch.object(wayland_budgets, "timed", side_effect=fake_timed),
            mock.patch.object(wayland_budgets, "latest", side_effect=fake_latest),
            mock.patch.object(wayland_budgets.time, "sleep", lambda _: None),
            redirect_stdout(out),
        ):
            wayland_budgets.measure(
                work, self.manager, self.clients, "aerospace", fake_query,
                before, False, checkpoints, chords=self.pinned, shell_pid=4242,
                dbus_owner=lambda: "(uint32 4242,)",
            )

        self.assertEqual(len(state["ipc_calls"]), 204)
        self.assertEqual(state["ipc_calls"], ["2", "1"] * 102)
        self.assertEqual(len(state["chord_calls"]), 200)
        self.assertEqual(state["chord_calls"], [(i + 1, "2" if i % 2 == 0 else "1") for i in range(200)])
        self.assertEqual(state["wal_seq"], 202 * 51)
        self.assertTrue(self.manager.terminated)
        stdout_text = out.getvalue()
        self.assertIn("chord workspace 2 request-to-receipt (100 ms observer) n=100", stdout_text)
        self.assertIn("chord workspace 1 request-to-first-matching-frame upper bound (100 ms observer) n=100", stdout_text)
        self.assertIn("chord workspace 2 verify/probe cost n=100", stdout_text)
        self.assertIn("PASS: post-exit restoration, Mutter action ungrab, and journal removal", stdout_text)


if __name__ == "__main__":
    unittest.main()
