"""Offline replay of the KWin #134 observer shape, with private fields replaced."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from desktop import build_daemon_env
from kwin_failure import kwin_wal_snapshot, save_kwin_failure


class TraceSelection(unittest.TestCase):
    def test_failure_export_preserves_runner_status_and_only_shares_projection(self):
        runner = Path(__file__).resolve().parent / "linux-wayland/run-compositor.sh"
        with tempfile.TemporaryDirectory() as root:
            diagnostics = Path(root) / "diagnostics"
            diagnostics.mkdir()
            timeout = Path(root) / "timeout"
            timeout.write_text("""#!/bin/sh
echo raw-shell-marker > "$XDG_RUNTIME_DIR/shell.log"
echo '{}' > "$XDG_RUNTIME_DIR/failure.json"
exit 37
""")
            timeout.chmod(0o700)
            # Keep the deliberately failed run inside the test's temporary directory.
            mktemp = Path(root) / "mktemp"
            mktemp.write_text('#!/bin/sh\nexec /usr/bin/mktemp -d "$AEROGRID_DIAGNOSTICS/../run.XXXXXXXX"\n')
            mktemp.chmod(0o700)
            result = subprocess.run(["bash", runner, "kde"], timeout=3, capture_output=True,
                                    env=dict(PATH=root + ":" + os.environ["PATH"],
                                             AEROGRID_DIAGNOSTICS=str(diagnostics),
                                             AEROGRID_KWIN_WAL_TIMINGS="1",
                                             AEROGRID_WAYLAND_SOAK_SECONDS="6"))
            self.assertEqual(result.returncode, 37, result.stderr)
            self.assertNotIn(b"raw-shell-marker", result.stderr)
            self.assertEqual(list(diagnostics.iterdir()), [diagnostics / "failure.json"])

    def test_reject_before_private_session(self):
        runner = Path(__file__).resolve().parent / "linux-wayland/run-compositor.sh"
        base = dict(PATH=os.environ["PATH"], AEROGRID_KWIN_WAL_TIMINGS="1",
                    AEROGRID_WAYLAND_SOAK_SECONDS="6")
        for backend, key, value in [
                ("gnome", "BUDGETS", "0"), ("kde", "WAYLAND_SOAK_SECONDS", ""),
                ("kde", "WAYLAND_SOAK_SECONDS", "86401"), ("kde", "KWIN_WAL_TIMINGS", ""),
                ("kde", "KWIN_WAL_TIMINGS", "yes"), ("kde", "MEASURE_LOADED", "1"),
                ("kde", "KWIN_LOADED_SERVICE", "1"), ("kde", "BUDGETS", "1"),
                ("kde", "BUDGETS", "loaded"), ("kde", "BUDGETS", "loaded-live")]:
            with self.subTest(backend=backend, key=key, value=value):
                result = subprocess.run(["bash", runner, backend, "--invalid"], timeout=3,
                                        capture_output=True, env={**base, "AEROGRID_" + key: value})
                self.assertEqual(result.returncode, 2, result.stderr)

    def test_daemon_requires_explicit_selection(self):
        base = dict(AEROGRID_KWIN_WAL_TIMINGS="1", AEROGRID_LOADED_TIMINGS="private")
        control = build_daemon_env(base, timings=False)
        self.assertNotIn("AEROGRID_KWIN_WAL_TIMINGS", control)
        self.assertNotIn("AEROGRID_LOADED_TIMINGS", control)
        self.assertEqual(build_daemon_env(base, timings=False, kwin_wal=True),
                         dict(control, AEROGRID_KWIN_WAL_TIMINGS="1"))
        with self.assertRaises(RuntimeError):
            build_daemon_env(base, timings=False, kwin_wal=True, kwin_service=True)


class FailureCapture(unittest.TestCase):
    @patch.dict("os.environ", AEROGRID_KWIN_WAL_TIMINGS="1")
    def test_unavailable_trace_does_not_erase_pre_query_journal(self):
        report = self.capture()
        self.assertEqual(report["journal"]["wal_seq"], 5)
        self.assertEqual(report["kwin_wal"], "unavailable")

    def trace(self):
        target = dict(handle=1, tx_gen=2**64-1, inserted=True, superseded_us=None,
                      retired_us=None, receipt_us=3000, batch=4, receipt="hidden")
        delivery = dict(epoch=5, dispatch_epoch=5, total=8, translated=8, queued_us=100,
                        seq=1, poll=2, offered_us=300, ack_us=None, evicted_us=None, replays=0,
                        targets=[dict(target, handle=i+1) for i in range(8)])
        attempt = dict(plan=9, wal_seq=5, submitted_us=0, worker_us=1, locked_us=3, rename_us=5,
                       renamed_us=15, returned_us=16, wait_us=6, verdict_us=30, stage_us=31,
                       dispatch_us=32, dispatch_return_us=None, published=True, current=True, authorized=True,
                       current_on_return=None, writer="ok", verdict="ack", delivery=delivery)
        return dict(pid=42, evicted=False, attempts=[dict(attempt, plan=i) for i in range(6)])

    @patch.dict("os.environ", AEROGRID_KWIN_WAL_TIMINGS="1")
    def test_bare_debug_first_after_publishing_sanitized_failure(self):
        (self.work / "shell.log").write_text('qml: AG-FRAMES:{"seq":99,"windows":[]}\n')
        (self.work / "trace").write_text(json.dumps(self.trace()))
        cli = self.work / "cli"
        cli.write_text("""#!/bin/sh
set -e
cd "$(dirname "$0")"
echo "$*" >> calls
case "$1" in
  debug-windows)
    cp failure.json original.json
    rm recovery.json shell.log
    cat trace ;;
  list-workspaces) echo 2 ;;
esac
""")
        cli.chmod(0o700)
        save_kwin_failure(self.work, cli, 193, 42, {"workspace": "2"},
                          last_soak_native=dict(seq=98, windows=[self.window]))
        calls = (self.work / "calls").read_text().splitlines()
        self.assertEqual(calls[0], "debug-windows")
        self.assertTrue(calls[1].startswith("list-windows "))
        original = (self.work / "original.json").read_text()
        self.assertNotIn("private", original)
        saved = json.loads(original)
        self.assertEqual(saved["last_soak_native"]["seq"], 98)
        self.assertEqual(saved["native"]["seq"], 99)
        self.assertEqual(saved["journal"]["wal_seq"], 5)
        report = json.loads((self.work / "failure.json").read_text())
        self.assertEqual(report["kwin_wal"], self.trace())
        self.assertEqual(report["after_queries"], dict(native="missing", journal="missing"))
        for key, value in saved.items():
            self.assertEqual(report[key], value)

    def test_trace_rejects_invalid_fields_and_limits(self):
        cli = self.work / "cli"
        cli.write_text('#!/bin/sh\ncat "$(dirname "$0")/trace"\n')
        cli.chmod(0o700)
        trace = self.trace()
        a = trace["attempts"][0]
        d = a["delivery"]
        t = d["targets"][0]
        for obj, key, bad in [
                (trace, "pid", 43), (trace, "evicted", 1), (trace, "attempts", [a]*7),
                (a, "plan", True), (a, "writer", "private"), (a, "verdict", "private"),
                (a, "authorized", 0), (a, "stage_us", -1), (a, "dispatch_us", False), (a, "worker_us", 2**64),
                (d, "targets", [t]*9), (d, "epoch", None), (d, "ack_us", 1.0),
                (t, "inserted", None), (t, "receipt", "private"), (t, "title", "private")]:
            with self.subTest(field=key), patch.dict(obj, {key: bad}):
                (self.work / "trace").write_text(json.dumps(trace))
                self.assertEqual(kwin_wal_snapshot(cli, 42), "unreadable")
        del t["batch"]
        for raw in (json.dumps(trace), '{"pid":42,"evicted":true,"pid":42,"attempts":[]}',
                    "private", " " * 65536 + "busy"):
            (self.work / "trace").write_text(raw)
            self.assertEqual(kwin_wal_snapshot(cli, 42), "unreadable")
        (self.work / "trace").write_text("busy\n")
        self.assertEqual(kwin_wal_snapshot(cli, 42), "busy")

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

    def capture(self, probe=None, owners=193, daemon_pid=42, **checkpoints):
        save_kwin_failure(self.work, self.work / "missing-cli", owners, daemon_pid,
                          {"shown_seq": 18, "after_wal_seq": 4, **checkpoints}, probe)
        text = (self.work / "failure.json").read_text()
        self.assertNotIn("private", text)
        return json.loads(text)

    def test_nested_soak_checkpoint(self):
        report = self.capture(seconds=1.25, workspace="2", previous_wal=-1,
                              daemon=dict(tasks=3, title="private"),
                              compositor=dict(fds=71, rss_KiB="private"), title="private")
        self.assertEqual(report["daemon"], {"tasks": 3})
        self.assertEqual(report["compositor"], {"fds": 71})
        self.assertEqual((report["seconds"], report["workspace"], report["previous_wal"]),
                         (1.25, 2, -1))
        self.assertEqual(report["journal"]["wal_seq"], 5)
        invalid = self.capture(seconds=float("inf"), seq=True, switches=1 << 10000, native="private")
        self.assertTrue({"seconds", "seq", "switches"}.isdisjoint(invalid))
        self.assertEqual(invalid["native"], "missing")

    @unittest.skipUnless(sys.platform == "linux", "private Linux runner")
    def test_pre_daemon_error_survives_failed_budget_write(self):
        with tempfile.TemporaryDirectory(prefix="aerogrid-test.", dir="/tmp") as root:
            work = Path(root) / "run"
            work.mkdir()
            (work / "budget-checkpoints.json").mkdir()
            (work / "shell.log").write_text('qml: AG-FRAMES:{"seq":7,"windows":[]}\n')
            result = subprocess.run(
                [sys.executable, "-B", Path(__file__).with_name("desktop.py"), work,
                 work / "daemon", work / "cli", work / "missing-fixture"],
                timeout=5, capture_output=True, text=True,
                env=dict(XDG_CURRENT_DESKTOP="KDE", XDG_CONFIG_HOME=root + "/config",
                         GSETTINGS_BACKEND="keyfile", WAYLAND_DISPLAY="aerogrid-test",
                         AEROSPACE_SOCKET=root + "/s.sock", AEROGRID_BUDGETS="loaded"))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Budget checkpoints capture unavailable: IsADirectoryError", result.stderr)
            self.assertIn("missing-fixture", result.stderr.splitlines()[-1])
            self.assertEqual(json.loads((work / "failure.json").read_text()),
                             dict(native=dict(seq=7, windows=[]), journal="missing"))

    def test_loaded_queries_cannot_replace_failure_samples(self):
        (self.work / "shell.log").write_text("qml: AG-FRAMES:" + json.dumps(
            dict(seq=10, windows=[self.window])) + "\n")
        cli = self.work / "cli"
        cli.write_text("""#!/bin/sh
set -e
cd "$(dirname "$0")"
case "$1" in
  debug-windows) touch unexpected ;;
  list-windows)
    cp failure.json original.json
    rm recovery.json shell.log
    echo '194|999|1|floating'
    echo '193|1|private|private' ;;
  list-workspaces) echo 2 ;;
esac
""")
        cli.chmod(0o700)
        save_kwin_failure(self.work, cli, {193}, 42, {})
        self.assertFalse((self.work / "unexpected").exists())
        original = json.loads((self.work / "original.json").read_text())
        report = json.loads((self.work / "failure.json").read_text())
        self.assertEqual(report["native"], original["native"])
        self.assertEqual(report["journal"], original["journal"])
        self.assertEqual(report["logical"], [dict(id=1, workspace="other", layout="other")])
        self.assertEqual(report["focused_workspace"], "2")
        self.assertEqual(report["after_queries"], dict(native="missing", journal="missing"))

    def test_loaded_cli_limits_preserve_journal(self):
        cli = self.work / "cli"
        for command in ("head -c 65537 /dev/zero", "yes '193|1|1|floating' | head -101"):
            cli.write_text("#!/bin/sh\n" + command + "\n")
            cli.chmod(0o700)
            save_kwin_failure(self.work, cli, {193}, 42, {})
            report = json.loads((self.work / "failure.json").read_text())
            self.assertEqual(report["cli_error"], "ValueError")
            self.assertEqual(report["journal"]["wal_seq"], 5)
            self.assertNotIn("logical", report)

    def test_loaded_windows_and_journal_are_scoped_to_clients(self):
        windows = [dict(self.window, pid=200+i%15, handle=i,
                        id=f"{{00000000-0000-0000-0000-{i:012x}}}") for i in range(1, 51)]
        (self.work / "before.json").write_text(json.dumps(dict(windows=windows)))
        (self.work / "shell.log").write_text("qml: AG-FRAMES:" + json.dumps(
            dict(seq=23, windows=[self.window, *windows])) + "\n")
        self.journal["entries"].extend(dict(w, hide_method="WaylandMinimize") for w in windows)
        (self.work / "recovery.json").write_text(json.dumps(self.journal))
        owners = set(range(200, 215))
        report = self.capture(owners=owners)
        self.assertEqual([(w["id"], w["handle"]) for w in report["native"]["windows"]],
                         [(w["id"], w["handle"]) for w in windows])
        self.assertEqual([e["handle"] for e in report["journal"]["entries"]], list(range(1, 51)))
        self.assertLess((self.work / "failure.json").stat().st_size, 65536)
        partial = self.capture(owners={201}, daemon_pid=None)
        self.assertEqual(len(partial["native"]["windows"]), 4)
        self.assertNotIn("cli_error", partial)
        self.assertFalse(partial["journal"]["same_daemon"])
        (self.work / "shell.log").write_text("qml: AG-FRAMES:" + json.dumps(
            dict(seq=24, windows=[*windows, windows[0]])) + "\n")
        self.journal["entries"] *= 2
        (self.work / "recovery.json").write_text(json.dumps(self.journal))
        overflow = self.capture(owners=owners)
        self.assertEqual(overflow["native"], dict(seq=24, total_windows=51, windows="oversize"))
        self.assertEqual(overflow["journal"]["entries"], "oversize")
        self.assertEqual(overflow["journal"]["total_entries"], 104)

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
