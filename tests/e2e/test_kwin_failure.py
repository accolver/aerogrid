"""Offline replay of the KWin #134 observer shape, with private fields replaced."""

import json
from pathlib import Path
import tempfile
import unittest

from kwin_failure import save_kwin_failure


class FailureCapture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.window = dict(id="{00000000-0000-0000-0000-000000000001}", pid=193,
                           title="private-caption", frame=[8, 8, 628, 784],
                           minimized=False, focused=True, flags=[False, False, False])
        self.journal = dict(daemon_pid=42, wal_seq=5, entries=[
            dict(handle=1, pid=193, hide_method="WaylandMinimize", title="private-caption"),
            dict(handle=999, pid=194, hide_method="other")])
        (self.work / "recovery.json").write_text(json.dumps(self.journal))

    def capture(self, probe=None):
        save_kwin_failure(self.work, self.work / "missing-cli", 193, 42,
                          {"shown_seq": 18, "after_wal_seq": 4}, probe)
        text = (self.work / "failure.json").read_text()
        self.assertNotIn("private", text)
        return json.loads(text)

    def test_last_complete_kwin_sample_precedes_partial_record(self):
        native = {"seq": 168, "windows": [self.window, dict(self.window, pid=194)]}
        (self.work / "shell.log").write_text(
            "private" * 20000 + "\nqml: AG-FRAMES:" + json.dumps(native)
            + "\nprivate warning\nqml: AG-FRAMES:{")
        (self.work / "before.json").write_text(json.dumps({"windows": [dict(self.window, handle=1)]}))
        report = self.capture((dict(native, seq=167), dict(self.journal, wal_seq=4, entries=[])))
        self.assertEqual(report["last_rehide_probe"]["native"]["seq"], 167)
        self.assertEqual(report["last_rehide_probe"]["journal"]["entries"], [])
        self.assertEqual(report["native"]["seq"], 168)
        self.assertEqual(report["native"]["windows"], [
            dict(id=self.window["id"], handle=1, frame=self.window["frame"],
                 minimized=False, focused=True, flags=[False, False, False])])
        self.assertEqual(report["journal"], dict(wal_seq=5, same_daemon=True, total_entries=2,
                                                 entries=[dict(handle=1, wayland_minimize=True)]))
        self.assertEqual(report["cli_error"], "FileNotFoundError")

    def test_malformed_native_does_not_lose_journal(self):
        (self.work / "shell.log").write_text('qml: AG-FRAMES:{"windows":[null]}\n')
        report = self.capture()
        self.assertEqual(report["native"], "unreadable")
        self.assertEqual(report["journal"]["wal_seq"], 5)

    def test_oversized_retained_probe_keeps_native_and_count(self):
        probe = (dict(seq=167, windows=[self.window]),
                 dict(self.journal, entries=self.journal["entries"] * 20000))
        report = self.capture(probe)
        last = report["last_rehide_probe"]
        self.assertEqual(last["native"]["seq"], 167)
        self.assertEqual(last["journal"]["total_entries"], 40000)
        self.assertEqual(last["journal"]["entries"], "oversize")
        self.assertLess((self.work / "failure.json").stat().st_size, 4096)

    def test_replacement_uuid_and_oversize_journal(self):
        replaced = dict(self.window, id="{00000000-0000-0000-0000-000000000002}", handle=1)
        (self.work / "before.json").write_text(json.dumps({"windows": [replaced]}))
        (self.work / "shell.log").write_text("qml: AG-FRAMES:" + json.dumps(
            {"seq": 29, "windows": [self.window]}) + "\n")
        (self.work / "recovery.json").write_text(" " * 100000 + json.dumps(self.journal))
        report = self.capture()
        self.assertEqual(report["journal"], "unreadable")
        self.assertIsNone(report["native"]["windows"][0]["handle"])


if __name__ == "__main__":
    unittest.main()
