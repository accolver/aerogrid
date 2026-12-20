"""Replay GNOME gesture and workload failures with synthetic observer input."""

import json
from pathlib import Path
import subprocess
import sys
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

    def capture(self, trace=None, checkpoints=None):
        data = dict(seq=58, windows=self.windows, input=self.state)
        (self.work / "frames.json").write_text(json.dumps(data))
        desktop.save_gnome_failure(self.work, self.work / "missing-cli", 42, 43,
                                   checkpoints or {}, trace)
        text = (self.work / "failure.json").read_text()
        self.assertNotIn('"private"', text)
        self.assertLess(len(text), 4096)
        return json.loads(text)

    def test_soak_native_timeout_after_resource_sample(self):
        metrics = dict(private_KiB=100, pss_KiB=200, rss_KiB=300, fds=10, tasks=4)
        checkpoints = dict(before_seq=1, seconds=61.25, switches=30, seq=45, wal_seq=15,
                           daemon=metrics, compositor=dict(metrics, tasks=9), workspace="1",
                           previous_seq=57, previous_wal=20)
        (self.work / "recovery.json").write_text(json.dumps(dict(wal_seq=21, daemon_pid=43, entries=[])))
        report = self.capture(checkpoints=checkpoints)
        self.assertEqual({k: report[k] for k in checkpoints}, dict(checkpoints, workspace=1))
        self.assertEqual(report["native"]["seq"], 58)
        self.assertEqual(report["journal"]["wal_seq"], 21)
        self.assertEqual(report["cli_error"], "FileNotFoundError")
        self.assertEqual(report["after_queries"]["native"], report["native"])

    def test_bad_checkpoint_fields_cannot_replace_native_evidence(self):
        report = self.capture(checkpoints=dict(
            previous_wal=-1, seconds=float("inf"), seq=True, workspace="private",
            native="private", daemon=dict(tasks=3, fds="private", private=42),
            compositor=["private"], switches=1 << 10000))
        self.assertEqual(report["previous_wal"], -1)
        self.assertEqual(report["daemon"], {"tasks": 3})
        self.assertFalse({"seconds", "seq", "workspace", "switches", "compositor"} & report.keys())
        self.assertEqual(report["native"]["seq"], 58)

    def test_loaded_scope_and_pre_query_snapshot(self):
        windows = [dict(self.windows[0], id=i, pid=100 + i % 15) for i in range(50)]
        entries = [dict(pid=w["pid"], handle=w["id"], hide_method="WaylandMinimize")
                   for w in windows + self.windows]
        (self.work / "frames.json").write_text(json.dumps(dict(seq=22, windows=windows + self.windows)))
        (self.work / "recovery.json").write_text(json.dumps(dict(wal_seq=11, daemon_pid=43, entries=entries)))
        cli = self.work / "cli"
        cli.write_text("""#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
  list-windows)
    cp failure.json before.json || exit 1
    rm recovery.json
    echo '42|999|private|private'
    echo '100|0|1|h_tiles' ;;
  list-workspaces) echo 2 ;;
esac
""")
        cli.chmod(0o700)
        desktop.save_gnome_failure(self.work, cli, set(range(100, 115)), 43,
                                   dict(pair=3, workspace=2, previous_seq=20, previous_wal=10))
        before = json.loads((self.work / "before.json").read_text())
        text = (self.work / "failure.json").read_text()
        self.assertLess(len(text), 65536)
        self.assertNotIn("private", text)
        report = json.loads(text)
        self.assertEqual(report["pair"], 3)
        self.assertEqual(report["journal"], before["journal"])
        self.assertEqual([e["handle"] for e in report["journal"]["entries"]], list(range(50)))
        self.assertEqual([w["id"] for w in report["native"]["windows"]], list(range(50)))
        self.assertEqual(report["logical"], [dict(id=0, workspace="1", layout="h_tiles")])
        self.assertEqual(report["after_queries"]["journal"], "missing")

    def test_oversize_cli_cannot_erase_soak_evidence(self):
        cli = self.work / "cli"
        cli.write_text("#!/bin/sh\nprintf '1|1|h_tiles'\nhead -c 65536 /dev/zero | tr '\\000' ' '\n")
        cli.chmod(0o700)
        (self.work / "frames.json").write_text(json.dumps(dict(seq=22, windows=self.windows)))
        desktop.save_gnome_failure(self.work, cli, 42, 43, dict(daemon=dict(tasks=2)))
        text = (self.work / "failure.json").read_text()
        self.assertNotIn("private", text)
        report = json.loads(text)
        self.assertEqual(report["cli_error"], "ValueError")
        self.assertEqual(report["native"]["seq"], 22)
        self.assertEqual(report["daemon"], {"tasks": 2})

    @unittest.skipUnless(sys.platform == "linux", "private Linux runner")
    def test_loaded_launch_error_survives_failed_budget_write(self):
        with tempfile.TemporaryDirectory(prefix="aerogrid-test.", dir="/tmp") as root:
            work = Path(root) / "run"
            work.mkdir()
            (work / "budget-checkpoints.json").mkdir()
            (work / "frames.json").write_text('{"seq":7,"windows":[]}')
            result = subprocess.run(
                [sys.executable, "-B", desktop.__file__, work, work / "daemon", work / "cli",
                 work / "missing-fixture"], timeout=5, capture_output=True, text=True,
                env=dict(XDG_CONFIG_HOME=root + "/config", GSETTINGS_BACKEND="keyfile",
                         WAYLAND_DISPLAY="aerogrid-test", AEROSPACE_SOCKET=root + "/s.sock",
                         AEROGRID_BUDGETS="loaded"))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Budget checkpoints capture unavailable: IsADirectoryError", result.stderr)
            self.assertIn("missing-fixture", result.stderr.splitlines()[-1])
            self.assertEqual(json.loads((work / "failure.json").read_text())["native"]["seq"], 7)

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


if __name__ == "__main__":
    unittest.main()
