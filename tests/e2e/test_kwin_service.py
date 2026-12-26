"""Offline checks for the private KWin service workload."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

from desktop import build_daemon_env
from kwin_service import APP, COMPONENT, Frames, Signals, check_free, is_kwin_wayland_proc, registration, settle
from loaded_timings import Probe
from wayland_budgets import WorkspaceJournal, journal_matches


class Selection(unittest.TestCase):
    def test_reject_before_install(self):
        runner = Path(__file__).resolve().parent / "linux-wayland/run-compositor.sh"
        env = dict(PATH=os.environ["PATH"], AEROGRID_KWIN_LOADED_SERVICE="1", AEROGRID_BUDGETS="loaded")
        cases = [("gnome", {}), ("kde", {"AEROGRID_KWIN_LOADED_SERVICE": "yes"}),
                 ("kde", {"AEROGRID_BUDGETS": "loaded-live"}), ("kde", {"AEROGRID_TOOLKIT": "qt"})]
        cases.extend([("kde", {"AEROGRID_KWIN_DELTA": "0"}), ("kde", {"AEROGRID_KWIN_MID_SHOW": "live"})])
        for key in ("KWIN_REPLACEMENT", "KWIN_DRAW", "KWIN_REVERSE", "KWIN_OCCUPIED",
                    "KWIN_SHORTCUT", "KWIN_PRIORITY", "KWIN_RELOAD", "KWIN_EXISTING", "GNOME_LOADED_CHORDS",
                    "MODAL", "GESTURES", "MIXED", "GNOME_WAL_COLLISION", "MINIMIZE_REFRESH", "EXPERIMENTAL_TEST"):
            cases.append(("kde", {"AEROGRID_" + key: "1"}))
        for backend, overrides in cases:
            with self.subTest(backend=backend, overrides=overrides):
                # Even a broken selector must not launch a desktop in this test.
                result = subprocess.run(["bash", runner, backend, "--invalid"], env={**env, **overrides},
                                        capture_output=True, timeout=3)
                self.assertEqual(result.returncode, 2, result.stderr)

    def test_control_and_measured(self):
        base = dict(AEROGRID_KWIN_SERVICE_TIMINGS="1", AEROGRID_LOADED_TIMINGS="/stale",
                    AEROGRID_GNOME_CHORD_TIMINGS="1", AEROGRID_KWIN_LOADED_SERVICE="1")
        control = build_daemon_env(base, timings=False, kwin_service=True)
        self.assertEqual(control, dict(AEROGRID_GNOME_WAL_TIMINGS="0", AEROGRID_X11_WAL_TIMINGS="0"))
        with tempfile.TemporaryDirectory() as tmp:
            probe = Probe(Path(tmp), "kde", kwin_service=True)
            measured = build_daemon_env(base, timings=False, kwin_service=True, probe=probe)
            self.assertEqual(measured, dict(control, AEROGRID_KWIN_SERVICE_TIMINGS="1",
                                            AEROGRID_LOADED_TIMINGS=str(Path(tmp).resolve() / "loaded-timings.json")))
            with self.assertRaises(RuntimeError):
                build_daemon_env(base, timings=False, probe=probe)
            with self.assertRaises(RuntimeError):
                build_daemon_env(base, timings=False, kwin_service=True, probe=Probe(Path(tmp), "kde"))


class Registration(unittest.TestCase):
    def test_readback(self):
        scope = "_k_session:" + "a" * 32 + ":1.43:"
        a, b = scope + "mode-main-id-6", scope + "mode-main-id-9"
        one, two = [([134217777, 0, 0, 0],)], [([134217778, 0, 0, 0],)]
        keys = {a: one, b: two}
        self.assertEqual(registration([b, a], keys.get), {"1": a, "2": b})
        for invalid in ("mode-main-id-9", b.replace(":1.43:", ":1.44:"),
                        b.replace("a" * 32, "b" * 32), b + "x", b.replace("main", "other")):
            with self.assertRaisesRegex(RuntimeError, "action"):
                registration([a, invalid], lambda name: one if name == a else two)
        keys[b] = []
        self.assertIsNone(registration([a, b], keys.get))
        for keys[b] in (one, two + two, [([134217778],)], [([134217778, 1, 0, 0],)]):
            with self.assertRaises(RuntimeError):
                registration([a, b], keys.get)

    def test_no_release_grace(self):
        pinned = ("/component/aerogrid", {})
        for path in (None, pinned[0]):
            check_free(path, [], [True, True], pinned)
        for args in [(pinned[0], [], [True, False]), (pinned[0], ["stale"], [True, True]),
                     ("/other", [], [True, True])]:
            with self.assertRaises(RuntimeError):
                check_free(*args, pinned)

    def test_delivery_is_single_and_owner_loss_sticky(self):
        expected = (":1.2", "/component/aerogrid", COMPONENT, "globalShortcutPressed", APP, "action")
        press = (*expected[:4], "(ssx)", (*expected[4:], 0))
        observed = Signals()
        observed.expected = expected
        observed.record(*press)
        observed.check()
        for _ in range(199):
            observed.expected = expected
            observed.record(*press)
        observed.check()
        observed.expected = expected
        observed.record(*press)
        self.assertTrue(observed.failed)
        self.assertEqual(observed.count, 200)
        for event in (press, (":1.3", *press[1:]), (*press[:4], "(ssu)", press[5]),
                      (*press[:5], (APP, "other", 0))):
            signals = Signals()
            signals.expected = expected
            if event == press:
                signals.record(*press)
            signals.record(*event)
            with self.assertRaises(RuntimeError):
                signals.check()
        missing = Signals()
        missing.expected = expected
        with self.assertRaises(RuntimeError):
            missing.check()
        missing.closed()  # NameOwnerChanged followed by an otherwise valid delivery.
        missing.record(*press)
        with self.assertRaises(RuntimeError):
            missing.check()


class Observer(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "shell.log"
        self.path.touch()
        self.frames = Frames(self.path)
        self.addCleanup(self.frames.file.close)
        self.window = dict(id="uuid", pid=23, title="fixture", frame=[8, 8, 160, 784],
                           flags=[False, False, True], focused=True, minimized=False)
        self.frames.original = {"uuid": self.window}

    def row(self, seq, instance="first", **window):
        return b"qml: AG-FRAMES:" + json.dumps(dict(instance=instance, seq=seq, screens=1, area=[0, 0, 8016, 800],
                                                  windows=[dict(self.window, **window)])).encode() + b"\n"

    def test_fence_fragment_and_intermediate_mismatch(self):
        fragment = self.row(1)
        self.path.write_bytes(fragment[:-2])
        fence = self.frames.fence()
        with self.path.open("ab") as out:
            out.write(fragment[-2:] + self.row(2) + self.row(3, flags=[False] * 3) + self.row(4))
        with self.assertRaises(TimeoutError):
            settle(self.frames, fence, self.frames.original, False, [], [], time.monotonic() + 0.03)
        self.assertEqual(self.frames.last["seq"], 4)
        self.assertEqual(list(self.frames.read()), [])
        with self.path.open("ab") as out:
            out.write(self.row(5) + self.row(6))
        settle(self.frames, fence, self.frames.original, False, [], [], time.monotonic() + 1)

    def test_reject_hidden_gap_restart_or_identity_change(self):
        for middle in (self.row(2).replace(b'"screens": 1', b'"screens": 2'),
                       self.row(2).replace(b'8016', b'8016.0'),
                       self.row(2).replace(b'"seq": 2', b'"seq": 9, "seq": 2'),
                       self.row(1), self.row(3), self.row(2, "replacement"), self.row(2, pid=24),
                       b"AG-FRAMES:bad\n", b"x" * 65537):
            self.path.write_bytes(self.row(1) + middle + self.row(3))
            cursor = Frames(self.path)
            with self.subTest(record=middle[:90]), cursor.file, self.assertRaises(RuntimeError):
                cursor.original = self.frames.original
                cursor.latest()

    def test_large_idle_backlog_rotation_and_truncation(self):
        self.path.write_bytes(b"".join(self.row(i) for i in range(1, 701)))
        self.assertEqual(self.frames.latest()["seq"], 700)
        self.path.write_bytes(b"")
        with self.assertRaises(RuntimeError):
            self.frames.latest()
        self.path.unlink()
        self.path.write_bytes(b"x" * self.frames.end)
        with self.assertRaises(RuntimeError):
            self.frames.latest()

    def test_pre_adoption_fractional_qrectf_allowed_only_before_original_pinned(self):
        # KWin 6.8 default cascade placement emits fractional QRectF coordinates before tiling.
        self.path.write_bytes(self.row(1, frame=[3995, 273.6666666666667, 360, 286.00000000000006]))
        pre = Frames(self.path)
        with pre.file:
            self.assertEqual(pre.latest()["seq"], 1)
        # Once original tiled integer frames are pinned, even integral floats must be rejected.
        for bad_post in ([3995, 273.6666666666667, 360, 286.00000000000006], [8.0, 8, 160, 784]):
            self.path.write_bytes(self.row(1, frame=bad_post))
            pinned = Frames(self.path)
            with self.subTest(post=bad_post), pinned.file, self.assertRaises(RuntimeError):
                pinned.original = self.frames.original
                pinned.latest()
        # Booleans, non-finite floats, and non-numeric values are always rejected even before adoption.
        for bad_pre in (
            self.row(1, frame=[True, 0, 360, 286]),
            self.row(1, frame=["8", 0, 360, 286]),
            self.row(1, frame=[None, 0, 360, 286]),
            self.row(1).replace(b"160", b"NaN"),
            self.row(1).replace(b"160", b"Infinity"),
            self.row(1).replace(b"160", b"-Infinity"),
        ):
            self.path.write_bytes(bad_pre)
            bad = Frames(self.path)
            with self.subTest(pre=bad_pre), bad.file, self.assertRaises(RuntimeError):
                bad.latest()


class Journal(unittest.TestCase):
    def test_partial_release_and_rechecks_do_not_advance_baseline(self):
        handles = {(i, 500 + i) for i in range(50)}
        entries = [dict(handle=h, pid=p, hide_method="WaylandMinimize") for h, p in handles]
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            tracker = WorkspaceJournal(work, 42, handles, kde=True, service=True)

            def publish(seq, rows):
                (work / "recovery.json").write_text(json.dumps(
                    dict(daemon_pid=42, wal_seq=seq, entries=rows)))

            publish(2, entries)
            self.assertTrue(tracker.observe(True))
            self.assertTrue(tracker.observe(True))
            publish(51, entries[-1:])
            self.assertFalse(tracker.observe(False))
            self.assertEqual(tracker.generation, 2)
            publish(52, [])
            self.assertTrue(tracker.observe(False))
            self.assertTrue(tracker.observe(False))
            publish(53, entries)
            self.assertTrue(tracker.observe(True))

    def test_malformed_service_journal(self):
        for pid, target, entries in (
            (42, "1", {}), (42, "1", ""), (42.0, "1", []),
            (42, "2", [dict(handle=True, pid=53, hide_method="WaylandMinimize")]),
            (42, "2", [dict(handle=1, pid=53.0, hide_method="WaylandMinimize")]),
        ):
            with self.subTest(entries=entries, pid=pid), self.assertRaises(RuntimeError):
                journal_matches(dict(daemon_pid=pid, wal_seq=2, entries=entries),
                                42, 2 if target == "1" else 1, target, {(1, 53)}, exact=True, service=True)

    def test_receipt_recurrence(self):
        handles = {(i, 500 + i % 15) for i in range(1, 51)}
        entries = [dict(handle=h, pid=p, hide_method="WaylandMinimize") for h, p in handles]

        def matches(previous, target, seq, rows):
            journal = dict(daemon_pid=42, wal_seq=seq, entries=rows)
            return journal_matches(journal, 42, previous, target, handles, exact=True, service=True)

        for generation in range(2, 10254, 51):
            self.assertTrue(matches(generation - 1, "2", generation, entries))
            self.assertTrue(matches(generation, "1", generation + 50, []))
        self.assertFalse(matches(1, "2", 1, []))
        self.assertFalse(matches(2, "1", 51, entries[:1]))
        with self.assertRaises(RuntimeError):
            matches(1, "2", 2, entries[:-1] + entries[:1])
        self.assertFalse(matches(2, "1", 2, entries))
        with self.assertRaises(RuntimeError):
            matches(1, "2", 3, entries)
        with self.assertRaises(RuntimeError):
            matches(2, "1", 53, [])
        for stale in (2, 3, 51):
            with self.assertRaises(RuntimeError):
                matches(2, "1", stale, [])


class PrivateKwinIdentity(unittest.TestCase):
    def test_accepts_readable_exe_and_cap_sys_nice_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc = Path(tmp)
            (proc / "comm").write_bytes(b"kwin_wayland\n")
            (proc / "exe").symlink_to("/usr/bin/kwin_wayland")
            argv = [b"/usr/bin/kwin_wayland", b"--virtual", b""]
            self.assertTrue(is_kwin_wayland_proc(proc, argv))

            # Relative exe symlink resolves against proc, not CWD.
            (proc / "exe").unlink()
            (proc / "exe").symlink_to("bin/kwin_wayland")
            self.assertTrue(is_kwin_wayland_proc(proc, argv))

            # Simulate cap_sys_nice=ep / PR_SET_DUMPABLE=0 where readlink(/proc/<pid>/exe) raises EACCES.
            def deny(_path):
                raise PermissionError(13, "Permission denied")

            def missing(_path):
                raise FileNotFoundError(2, "No such file")

            self.assertTrue(is_kwin_wayland_proc(proc, argv, readlink=deny))
            self.assertTrue(is_kwin_wayland_proc(proc, [b"kwin_wayland", b"--virtual", b""], readlink=deny))
            self.assertFalse(is_kwin_wayland_proc(proc, [], readlink=deny))
            self.assertFalse(is_kwin_wayland_proc(proc, [b""], readlink=deny))
            self.assertFalse(is_kwin_wayland_proc(proc, [b"/usr/bin/other", b"--virtual", b""], readlink=deny))
            # Non-PermissionError OSError must not fall back to comm/argv.
            self.assertFalse(is_kwin_wayland_proc(proc, argv, readlink=missing))

            (proc / "comm").write_bytes(b"other\n")
            self.assertFalse(is_kwin_wayland_proc(proc, argv, readlink=deny))
            (proc / "comm").write_bytes(b"\xff\xfe\n")
            self.assertFalse(is_kwin_wayland_proc(proc, argv, readlink=deny))
            (proc / "comm").unlink()
            self.assertFalse(is_kwin_wayland_proc(proc, argv, readlink=deny))

            # Readable exe pointing to another binary must still be rejected even if comm/argv match.
            (proc / "comm").write_bytes(b"kwin_wayland\n")
            (proc / "exe").unlink()
            (proc / "exe").symlink_to("/usr/bin/exe")
            self.assertFalse(is_kwin_wayland_proc(proc, argv))
