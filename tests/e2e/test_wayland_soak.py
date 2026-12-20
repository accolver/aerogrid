"""Offline fault controls for the #33 native runner."""

import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from wayland_budgets import WorkspaceJournal, journal_generation, latest
from wayland_soak import capture, endure, tiles_match, workspace_event


class EnduranceEvidence(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)

    def test_log_rotation_preserves_exception_and_last_complete_frame(self):
        log = self.work / "shell.log"
        error = b"aerospace-rs/contents/ui/main.qml: TypeError: failed\n"
        samples = b"qml: AG-FRAMES:{\"seq\":12}\n" * 90000
        capture(io.BytesIO(error + samples + b'AG-FRAMES:{"seq":13}\nAG-FRAMES:{'), log)
        self.assertLessEqual(log.stat().st_size, 1024 * 1024)
        self.assertEqual(latest(self.work, True), {"seq": 13})
        self.assertEqual((self.work / "shell.error").read_bytes(), error)

    def test_only_exact_original_owners_and_current_generation(self):
        first = dict(handle=4, pid=16, hide_method="WaylandMinimize")
        second = dict(first, handle=5)
        expected = {(4, 16), (5, 16)}
        journal = self.work / "recovery.json"
        for pid, seq, entries in [
                (34, 9, [first, second]), (33, 8, [first, second]),
                (33, 9, [first, first]), (33, 9, [first, second, second]),
                (33, 9, [first, dict(second, pid=17)]),
                (33, 9, [first, dict(second, hide_method="Other")])]:
            journal.write_text(json.dumps(dict(daemon_pid=pid, wal_seq=seq, entries=entries)))
            self.assertIsNone(journal_generation(self.work, 33, expected, 9))
        journal.write_text(json.dumps(dict(daemon_pid=33, wal_seq=9, entries=[second, first])))
        self.assertEqual(journal_generation(self.work, 33, expected, 9), 9)
        journal.write_text(json.dumps(dict(daemon_pid=33, wal_seq=9, entries=[])))
        self.assertEqual(journal_generation(self.work, 33, set(), 9), 9)

    def test_stale_snapshot_does_not_prove_a_switch(self):
        read, write = os.pipe()
        with os.fdopen(read, "rb") as stream, os.fdopen(write, "wb") as out:
            out.write(b'{"event":"focused-workspace-changed","workspace":"2","prevWorkspace":"2"}\n')
            out.flush()
            with self.assertRaisesRegex(RuntimeError, "wrong workspace event"):
                workspace_event(stream, "1", "2")

    @patch.dict(os.environ, AEROGRID_SOAK_LOG_PID=str(os.getpid()))
    @patch("wayland_soak.time")
    @patch("wayland_soak.subprocess.Popen")
    def test_native_timeout_retains_only_last_unsettled_frame(self, launch, clock):
        windows = [dict(id=i, handle=i, pid=193, title="private", focused=i == 1,
                        frame=[8 + (i-1)*636, 8, 628, 784], minimized=False, flags=[False]*3)
                   for i in (1, 2)]
        before = dict(seq=1, area=[0, 0, 1280, 800], windows=windows)
        failed = dict(before, seq=2, windows=[dict(w, focused=False) for w in windows])
        settled = dict(before, seq=3)
        launch.return_value.poll.return_value = None
        for converges in (False, True):
            read, write = os.pipe()
            with os.fdopen(read, "rb") as stream, os.fdopen(write, "wb", buffering=0) as out:
                out.write(b'{"event":"focused-workspace-changed","workspace":"1","prevWorkspace":"1"}\n')
                launch.return_value.stdout = stream
                # Subscription, initial focus loop, then observe's five-second window.
                clock.monotonic.side_effect = [0, 0, 0, 0, 0, 1, 2, 3, 5]
                frames = [failed, None, settled if converges else dict(before, seq=2)]
                retained, checkpoints = {}, {}
                def query(*args):
                    raise RuntimeError("after convergence")
                with patch("wayland_soak.latest", side_effect=frames):
                    with self.assertRaisesRegex(RuntimeError if converges else TimeoutError,
                                                "after convergence" if converges else "seq=2"):
                        endure(self.work, launch.return_value, [], [], query, "cli", before,
                               True, checkpoints, 1, soak_failure=retained)
                self.assertEqual(retained, {} if converges else {"native": failed})
                self.assertNotIn("private", json.dumps(checkpoints))

    def test_first_show_and_settled_rechecks(self):
        entry = dict(handle=4, pid=16, hide_method="WaylandMinimize")

        def publish(seq, entries):
            (self.work / "recovery.json").write_text(json.dumps(
                dict(daemon_pid=33, wal_seq=seq, entries=entries)))

        for kde in (True, False):
            with self.subTest(kde=kde):
                journal = WorkspaceJournal(self.work, 33, {(4, 16)}, kde)
                publish(9, [entry])
                self.assertTrue(journal.observe(hidden=True))
                self.assertTrue(journal.observe(hidden=True))  # settled hide
                publish(9, [])
                if kde:
                    self.assertFalse(journal.observe(hidden=False))
                    self.assertFalse(journal.observe(hidden=False))  # polling cannot consume the edge
                    publish(10, [])
                self.assertTrue(journal.observe(hidden=False))
                self.assertTrue(journal.observe(hidden=False))  # post-idle verification
                publish(8, [])
                self.assertFalse(journal.observe(hidden=False))
                publish(10 if kde else 9, [entry])
                self.assertFalse(journal.observe(hidden=True))
                publish(11, [entry])
                self.assertTrue(journal.observe(hidden=True))

    def test_transient_unhide_while_control_is_still_mapping(self):
        original = {1: dict(frame=[8, 8, 628, 784]), 2: dict(frame=[644, 8, 628, 784])}
        hidden = {i: dict(w, minimized=True, focused=False, flags=[True] * 3)
                  for i, w in original.items()}
        transient = {**hidden, 1: dict(hidden[1], minimized=False), 3: dict(frame=[0, 0, 360, 240])}
        self.assertFalse(tiles_match(transient, original, True, True))
