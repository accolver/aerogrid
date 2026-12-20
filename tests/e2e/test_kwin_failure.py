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

    def test_unload_fence_can_be_the_last_report_even_when_both_clients_are_hidden(self):
        windows = [dict(self.window, minimized=True, focused=False, flags=[True] * 3),
                   dict(self.window, id="{00000000-0000-0000-0000-000000000002}",
                        minimized=True, focused=False, flags=[True] * 3)]
        (self.work / "shell.log").write_text("qml: AG-FRAMES:" + json.dumps(
            {"seq": 22, "windows": windows}) + "\n")
        save_kwin_failure(self.work, self.work / "missing-cli", 193, 42,
                          {"reload_1_parked_seq": 17, "reload_1_fence_seq": 22, "last_pair_seq": 22})
        text = (self.work / "failure.json").read_text()
        self.assertNotIn("private", text)
        report = json.loads(text)
        self.assertEqual(report["native"]["seq"], report["reload_1_fence_seq"])
        self.assertEqual(report["last_pair_seq"], report["after_queries"]["native"]["seq"])
        self.assertEqual(len(report["native"]["windows"]), 2)
        for window in report["native"]["windows"]:
            self.assertTrue(window["minimized"])
            self.assertEqual(window["flags"], [True] * 3)
        self.assertEqual(report["scripts_after_failure"],
                         {"ag-observer": "unavailable", "aerospace-rs": "unavailable"})

    def test_completed_reload_does_not_probe_scripts_on_later_failures(self):
        save_kwin_failure(self.work, self.work / "missing-cli", 193, 42,
                          {"reload_1_parked_seq": 17, "reload_2_rehidden_seq": 39})
        report = json.loads((self.work / "failure.json").read_text())
        self.assertNotIn("scripts_after_failure", report)
        self.assertEqual(report["reload_2_rehidden_seq"], 39)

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
