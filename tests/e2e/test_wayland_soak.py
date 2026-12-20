"""Offline fault controls for the #33 native runner."""

import io
import json
import os
from pathlib import Path
import tempfile
import unittest

from wayland_budgets import journal_generation, latest
from wayland_soak import capture, tiles_match, workspace_event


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

    def test_transient_unhide_while_control_is_still_mapping(self):
        original = {1: dict(frame=[8, 8, 628, 784]), 2: dict(frame=[644, 8, 628, 784])}
        hidden = {i: dict(w, minimized=True, focused=False, flags=[True] * 3)
                  for i, w in original.items()}
        transient = {**hidden, 1: dict(hidden[1], minimized=False), 3: dict(frame=[0, 0, 360, 240])}
        self.assertFalse(tiles_match(transient, original, True, True))
