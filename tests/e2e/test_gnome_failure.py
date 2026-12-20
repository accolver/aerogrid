"""Replay the first GTK target timeout with synthetic observer input (#139)."""

import json
from pathlib import Path
import tempfile
import unittest

import desktop
import gnome_gestures


class GestureFailure(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.windows = [dict(id=i, pid=42, title="private", minimized=False, focused=i == 2,
                             frame=[8 + (i - 1) * 636, 40, 628, 752]) for i in (1, 2)]
        self.state = dict(serial=1, x=322, y=60, alt=False, down=False, target=None,
                          hit=True, owner=1, overview=True, normal=False, mode=2,
                          events=["private"] * 1000, extra="private")

    def capture(self, trace=None):
        data = dict(seq=58, windows=self.windows, input=self.state)
        (self.work / "frames.json").write_text(json.dumps(data))
        desktop.save_gnome_failure(self.work, self.work / "missing-cli", 42, 43, {}, trace)
        text = (self.work / "failure.json").read_text()
        self.assertNotIn("private", text)
        self.assertLess(len(text), 4096)
        return json.loads(text)

    def test_timeout_before_button_retains_actual_probes(self):
        trace = {}
        before = dict(seq=6, windows=self.windows, area=[0, 32, 1280, 768],
                      input=dict(x=640, y=400))
        samples = iter([7, *range(8, 58), 57])

        def snapshot():
            seq = next(samples)
            state = dict(self.state, serial=0, target=1) if seq == 57 else self.state
            data = dict(before, seq=seq, input=state)
            if seq == 55:
                data.update(windows=self.windows[:1], input=dict(self.state, target=1))
            return desktop.fixture_snapshot(data, 42, trace)

        def wait(label, probe, children, timeout):
            for _ in range(51):
                if result := probe():
                    return result
            raise TimeoutError(label)

        with self.assertRaisesRegex(TimeoutError, "GTK surface under pointer"):
            gnome_gestures.gestures(self.work, before, snapshot, None, [], wait, None, trace)
        self.assertEqual(json.loads((self.work / "input.json").read_text()),
                         dict(action="motion", serial=1, x=322, y=60))
        report = self.capture(trace)
        target = report["gesture"]
        self.assertEqual(target["waiting_for"], "target")
        self.assertEqual(target["expected"], dict(id=1, x=322, y=60, serial=1))
        self.assertEqual([p["seq"] for p in target["probes"]], list(range(50, 58)))
        self.assertEqual(target["probes"][-1]["serial"], 0)
        self.assertTrue(target["probes"][-1]["fixture_valid"])
        self.assertFalse(target["probes"][-3]["fixture_valid"])
        self.assertEqual(target["probes"][-2]["owner"], 1)
        self.assertIsNone(target["probes"][-2]["target"])
        self.assertEqual(report["native"]["input"]["event_count"], 1000)
        self.assertTrue(report["after_queries"]["native"]["input"]["overview"])

    def test_bad_optional_fields_preserve_native_evidence(self):
        self.state.update(target="private", alt=1, owner=2**100, events="private")
        native = self.capture()["native"]
        self.assertEqual(native["windows"][0]["id"], 1)
        self.assertEqual(native["input"], dict(serial=1, x=322, y=60, down=False, hit=True,
                                               overview=True, normal=False, mode=2))
        self.state = ["private"]
        self.assertEqual(self.capture()["native"]["seq"], 58)

    def test_oversize_input_does_not_erase_journal(self):
        self.state["events"] *= 10
        (self.work / "recovery.json").write_text(json.dumps(dict(wal_seq=5, daemon_pid=43, entries=[])))
        report = self.capture()
        self.assertEqual(report["native"], "oversize")
        self.assertEqual(report["journal"]["wal_seq"], 5)

    def test_deadlines_after_publication_are_separate_from_frozen_evidence(self):
        rows = [
            f'gnome_wal_us: plan={seq + 10} submitted_us={start} seq={seq} queue=Some(1) '
            'locked=Some(2) rename=Some(51000) renamed=Some((52000, true)) '
            'returned=Some((53000, "ok")) wait=Some(3) verdict=Some((50500, "deadline")) '
            'hide_dispatch=None'
            for seq, start in ((9, 0), (10, 151000))
        ]
        cli = self.work / "cli"
        cli.write_text("""#!/bin/sh
case "$1" in
  list-windows) echo '17|1|h_tiles' ;;
  list-workspaces) echo 2 ;;
  debug-windows)
    test "$#" = 1 || exit 1
    rm -f "$(dirname "$0")/recovery.json"
    cat <<'END'
""" + "\n".join(rows) + "\nEND\nesac\n")
        cli.chmod(0o700)
        (self.work / "recovery.json").write_text(json.dumps(dict(wal_seq=10, daemon_pid=43, entries=[])))
        desktop.save_gnome_failure(self.work, cli, 42, 43, dict(shown_seq=16, after_wal_seq=8), timings=True)
        text = (self.work / "failure.json").read_text()
        self.assertNotIn("private", text)
        evidence = json.loads(text)
        self.assertEqual(evidence["journal"]["wal_seq"], 10)
        self.assertEqual((evidence["shown_seq"], evidence["after_wal_seq"]), (16, 8))
        self.assertEqual(evidence["after_queries"]["journal"], "missing")
        self.assertEqual(evidence["wal_timings"], rows)
        pending = rows[1].replace("151000", "0").replace('Some((50500, "deadline"))', "None")
        self.assertEqual(desktop.gnome_wal_lines(rows[0] + "\n" + pending), [rows[0], pending])
        for bad in ("private\n" + rows[0], rows[0] + " private", rows[0].replace("ok", "private"),
                    rows[1], "\n".join([*rows, pending]), rows[0].replace("submitted_us=0 ", ""),
                    rows[0].replace("Some(1)", "Some(" + "1" * 100 + ")"),
                    "\n".join(rows * 4), "x" * 65537 + "\n" + rows[0]):
            self.assertFalse(desktop.gnome_wal_lines(bad))


if __name__ == "__main__":
    unittest.main()
