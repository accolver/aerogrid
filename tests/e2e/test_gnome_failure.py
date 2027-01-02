"""Replay GNOME gesture and workload failures with synthetic observer input."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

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

    def test_state_journal_ignores_runtime_decoy(self):
        wal = self.work / "state" / "aerogrid" / "recovery.json"
        wal.parent.mkdir(parents=True)
        for path, seq in ((wal, 3), (self.work / "recovery.json", 99)):
            path.write_text(json.dumps(dict(wal_seq=seq, daemon_pid=43, entries=[])))
        desktop.save_gnome_failure(self.work, self.work / "missing-cli", 42, 43, {}, wal=wal)
        report = json.loads((self.work / "failure.json").read_text())
        for snapshot in (report, report["after_queries"]):
            self.assertEqual(snapshot["journal"]["wal_seq"], 3)

    def test_open_sampler_is_opt_in_and_requires_timings(self):
        flag = "AEROGRID_GNOME_OPEN_SCHED"
        self.assertNotIn(flag, desktop.build_daemon_env({}, timings=True))
        self.assertEqual(desktop.build_daemon_env({flag: "1"}, timings=True)[flag], "1")
        with self.assertRaises(RuntimeError):
            desktop.build_daemon_env({flag: "1"}, timings=False)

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
                         WAYLAND_DISPLAY="aerogrid-test", AEROGRID_SOCKET=root + "/s.sock",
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

    @patch.dict("os.environ", AEROGRID_GNOME_WAL_COLLISION="1")
    def test_collision_warning_keeps_only_sequences(self):
        maximum = 2**64 - 1
        for key in ("collision", "timeout"):
            expected = dict(seq=58, collision=None, timeout=None)
            expected[key] = maximum
            warning = dict(expected, text="private")
            warning[key] = str(maximum)
            (self.work / "wal-warning.json").write_text(json.dumps(warning))
            self.assertEqual(self.capture()["warning"], expected)

    def test_collision_requires_two_authorized_hides_and_no_failed_dispatch(self):
        def row(seq, start, verdict, dispatch):
            failed = verdict == "write_error"
            rename = ("opened=None write_done=None closed=None rename=None renamed=None" if failed else
                      "opened=Some(4) write_done=Some(4) closed=Some(4) rename=Some(4) renamed=Some((80000, true))")
            status = "write_error" if failed else "ok"
            end = 51000 if verdict == "deadline" else 81000
            return (f'gnome_wal_us: plan={seq} submitted_us={start} seq={seq} queue=Some(1) locked=Some(2) '
                    f'dir_ready=Some(3) encoded=Some(3) opening=Some(4) {rename} returned=Some((80001, "{status}")) wait=Some(3) '
                    f'verdict=Some(({end}, "{verdict}")) hide_dispatch={dispatch}')

        rows = [row(2, 0, "deadline", "None"), row(3, 160000, "ack", "Some(82000)"),
                row(5, 500000, "write_error", "None"), row(6, 700000, "ack", "Some(82000)")]
        desktop.verify_collision(desktop.gnome_wal_lines("\n".join(rows)), 3, True)
        suffix = (" open_sched=complete pre_ns=100 post_ns=200 bracket_ns=500 "
                  "schedstat=unavailable switches=unavailable")
        sampled = [line + suffix for line in rows]
        desktop.verify_collision(desktop.gnome_wal_lines("\n".join(sampled)), 3, True)
        release = [line.replace(" opening=Some(4)", "") for line in rows]
        desktop.verify_collision(desktop.gnome_wal_lines("\n".join(release)), 3, True)
        desktop.verify_collision([row(2, 0, "ack", "Some(82000)"), row(4, 500000, "write_error", "None"),
                                  row(5, 700000, "ack", "Some(82000)")], 2, False)
        for index, old, new in ((0, "80000", "51000"), (0, "dispatch=None", "dispatch=Some(6)"),
                                (1, "Some(82000)", "None"), (2, "rename=None", "rename=Some(4)"),
                                (2, "opened=None", "opened=Some(4)"), (2, "encoded=Some(3)", "encoded=None"),
                                (2, "opening=Some(4)", "opening=None"),
                                (2, "opening=Some(4) ", ""),
                                (2, "dispatch=None", "dispatch=Some(6)"), (3, "seq=6", "seq=7")):
            bad = rows.copy()
            bad[index] = bad[index].replace(old, new)
            with self.subTest(index=index, old=old), self.assertRaises(RuntimeError):
                desktop.verify_collision(bad, 3, True)

    def test_unsubmitted_hide_without_wal(self):
        row = "gnome_hide: plan=90000 seq=44614 epoch=Some(1) hides=2 decision=stage_a_rejected"
        cli = self.work / "cli"
        cli.write_text(f"""#!/bin/sh
test "$1" = debug-windows || exit 1
echo query >> "$0.calls"
echo '{row}'
""")
        cli.chmod(0o700)
        (self.work / "recovery.json").write_text(json.dumps(dict(wal_seq=44613, daemon_pid=43, entries=[])))
        desktop.save_gnome_failure(self.work, cli, 42, 43, dict(previous_wal=44613), timings=True)
        evidence = json.loads((self.work / "failure.json").read_text())
        self.assertEqual((self.work / "cli.calls").read_text(), "query\n")
        self.assertEqual(evidence["journal"]["wal_seq"], 44613)
        self.assertEqual(evidence["wal_timings"], [])
        self.assertEqual(evidence["hide_decisions"], [row])
        self.assertEqual(desktop.gnome_snapshot("gnome_wal_us: busy\n" + row), (["gnome_wal_us: busy"], [row]))
        for bad in ("private", row + " private", row.replace("Some(1)", "None"),
                    row.replace("stage_a_rejected", "no_hello"), row.replace("hides=2", "hides=0"),
                    row + "\ngnome_wal_us: busy",
                    row.replace("44614", str(2**64)), row.replace("44614", "-1"),
                    row.replace("stage_a_rejected", "unknown"), "\n".join([row] * 9)):
            self.assertEqual(desktop.gnome_snapshot(bad), ([], []))
        self.assertEqual(desktop.gnome_snapshot(row + "\nprivate"), ([], []))
        for decision in ("pending", "shutdown", "superseded", "stage_a_superseded", "minimize_failed",
                         "no_hello", "submitted"):
            line = row.replace("stage_a_rejected", decision)
            if decision == "no_hello":
                line = line.replace("Some(1)", "None")
            self.assertEqual(desktop.gnome_snapshot(line), ([], [line]))
        pending = row.replace("Some(1)", "None").replace("stage_a_rejected", "pending")
        self.assertEqual(desktop.gnome_snapshot(pending), ([], [pending]))

    def test_deadlines_after_publication_are_separate_from_frozen_evidence(self):
        rows = [
            f'gnome_wal_us: plan={seq + 10} submitted_us={start} seq={seq} queue=Some(1) '
            'locked=Some(2) dir_ready=Some(4) encoded=Some(5) opening=Some(5) opened=Some(6) '
            'write_done=Some(7) closed=Some(8) rename=Some(51000) renamed=Some((52000, true)) '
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
        prefix = rows[0] + " open_sched=complete pre_ns=100 post_ns=200 bracket_ns=1300 "
        sampled = prefix + "cpu_ns=0 rq_ns=12 slices=1 voluntary=0 involuntary=1"
        self.assertEqual(desktop.gnome_wal_lines("\n".join([sampled] * 6)), [sampled] * 6)
        decisions = ["gnome_hide: plan=19 seq=9 epoch=Some(1) hides=2 decision=submitted"] * 8
        self.assertEqual(desktop.gnome_snapshot("\n".join([sampled] * 6 + decisions)), ([sampled] * 6, decisions))
        self.assertEqual(desktop.gnome_snapshot(sampled + "\ngnome_hide: busy"), ([sampled], ["gnome_hide: busy"]))
        for counters in ("schedstat=unavailable voluntary=0 involuntary=1",
                         "cpu_ns=0 rq_ns=0 slices=0 switches=unavailable"):
            self.assertEqual(desktop.gnome_wal_lines(prefix + counters), [prefix + counters])
        inflight = (rows[0].split(" opened=")[0] + " opened=None write_done=None closed=None "
                    "rename=None renamed=None returned=None wait=Some(3) verdict=None "
                    "hide_dispatch=None open_sched=incomplete")
        self.assertEqual(desktop.gnome_wal_lines(inflight), [inflight])
        for bad in (sampled + " private", sampled.replace("open_sched", "sched"),
                    sampled.replace("opening=Some(5) ", ""), sampled.replace("rq_ns=12", "rq_ns=-1"),
                    sampled.replace("bracket_ns=1300", "bracket_ns=299"),
                    sampled.replace("bracket_ns=1300", "bracket_ns=2300"), prefix,
                    rows[0] + " open_sched=incomplete", rows[0].replace("opening=Some(5)", "opening=None"),
                    rows[0].replace("opening=Some(5)", "opening=Some(7)"),
                    rows[0] + "\n" + rows[1].replace("opening=Some(5) ", "")):
            self.assertFalse(desktop.gnome_wal_lines(bad), bad)
        for bad in ("private\n" + rows[0], rows[0] + " private", rows[0].replace("ok", "private"),
                    rows[0].replace("opened=Some(6)", "opened=private"),
                    rows[0].replace("encoded=Some(5) ", ""),
                    rows[0].replace("closed=Some(8)", "closed=None"),
                    rows[0].replace("rename=Some(51000)", "rename=None"),
                    rows[0].replace("write_done=Some(7)", "write_done=Some(9)"),
                    rows[1], "\n".join([*rows, pending]), rows[0].replace("submitted_us=0 ", ""),
                    rows[0].replace("Some(1)", "Some(" + "1" * 100 + ")"),
                    "\n".join(rows * 4), "x" * 65537 + "\n" + rows[0]):
            self.assertFalse(desktop.gnome_wal_lines(bad))


if __name__ == "__main__":
    unittest.main()
