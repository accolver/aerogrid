"""Offline controls for the manual GNOME 48 diagnostic."""

import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import gnome48_refresh as refresh


class Refresh(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.output = self.root / "reports"
        self.fixture = self.root / "tests/e2e/linux-wayland/run-compositor.sh"
        self.fixture.parent.mkdir(parents=True)
        # Recorded private GTK success, with the native ID replaced.
        self.progress = """GNOME Shell 48.7
PASS: real single display
PASS: two native IDs adopted and tiled with 8px gaps
PASS: AG-DROP-MINIMIZE:17:true
PASS: peer fills released tile after lost minimize
PASS: AG-DROP-MINIMIZE:17:false
PASS: two tiles after lost unminimize
PASS: initial workspace event
PASS: native and CLI focus agree
PASS: native focus transferred to the other tile
PASS: workspace change event
PASS: journal and native hide evidence for both windows
PASS: same-stream refresh of owned hides
PASS: both owned hides return after refresh
PASS: both tiles hidden again
PASS: same-stream Hello during disable
PASS: disable refresh restores both frames and prunes WAL
PASS: re-enable hides both tiles under fresh WAL
PASS: inactive config replayed before disconnect timer
PASS: fast reconnect restores owned tiles and prunes WAL
PASS: re-hide after disabled reconnect
PASS: visible Hello followed by both delayed Hidden replies
PASS: delayed Hidden restores both tiles and prunes WAL
PASS: re-hide after delayed acknowledgements
PASS: GNOME bridge exported=False
PASS: disable restores hidden frames
PASS: GNOME bridge exported=True
PASS: same daemon re-hides after bridge reload
PASS: new workspace 1 event
PASS: same frames, flags and native focus after unhide
PASS: visible tiles pruned from journal
PASS: new workspace 2 event
PASS: fresh journal and native re-hide
PASS: fresh hidden observation immediately before SIGKILL
PASS: observer available after daemon exit
PASS: both original frames restored after SIGKILL
"""
        self.calls = 0

    def launch(self):
        self.calls += 1
        return subprocess.run(["bash", "-ec", refresh.SESSION], cwd=self.root,
                              stdout=subprocess.PIPE, check=False)

    def replay(self):
        with contextlib.redirect_stdout(io.StringIO()):
            return refresh.repeat(self.output, self.launch)

    def test_ten_fresh_successes(self):
        self.fixture.write_text("""
set -eu
[[ $1 == gnome && $AEROGRID_TOOLKIT == gtk && $AEROGRID_MINIMIZE_REFRESH == 1 ]]
echo "$AEROGRID_DIAGNOSTICS" >> sessions
cat <<'END'
""" + self.progress + "END\n")
        self.assertEqual(self.replay(), 0)
        self.assertEqual(len(set((self.root / "sessions").read_text().splitlines())), 10)
        self.assertFalse(list(self.output.iterdir()))

    def test_incomplete_or_wrong_version_stops_even_on_zero_exit(self):
        for text in ("", self.progress.replace("48.7", "49.0"), self.progress.rsplit("PASS:", 1)[0],
                     "GNOME Shell 48.7\n" + self.progress, self.progress + "PASS: real single display\n",
                     self.progress.replace("PASS: fresh journal and native re-hide\n", "")):
            with self.subTest(text=text):
                self.output = self.root / f"case-{self.calls}"
                self.fixture.write_text("cat <<'END'\n" + text + "END\n")
                before = self.calls
                self.assertEqual(self.replay(), 1)
                self.assertEqual(self.calls, before + 1)
                report = json.loads((self.output / "attempt-01/failure.json").read_bytes())
                self.assertEqual(report["report_status"], "missing")
                self.assertEqual(report["exit_code"], 0)

    def test_nonzero_after_complete_progress_stops_and_filters(self):
        self.fixture.write_text("cat <<'END'\n" + self.progress + """END
if [[ -f first ]]; then
    echo 'private' > "$AEROGRID_DIAGNOSTICS/shell.log"
    echo '{"native":{"seq":17,"windows":[{"title":"private","id":2}]},"wal_timings":["private"],"private":1}' > "$AEROGRID_DIAGNOSTICS/failure.json"
    exit 7
fi
touch first
""")
        self.assertEqual(self.replay(), 1)
        self.assertEqual(self.calls, 2)
        report = self.output / "attempt-02/failure.json"
        self.assertEqual([p for p in self.output.rglob("*") if p.is_file()], [report])
        self.assertNotIn("private", report.read_text())
        self.assertEqual(json.loads(report.read_text())["exit_code"], 7)
        self.assertEqual(json.loads(report.read_text())["native"], {"seq": 17, "windows": [{"id": 2}]})

    def test_exit_and_failure_report_are_independent(self):
        for status, script in ((0, 'echo bad > "$AEROGRID_DIAGNOSTICS/failure.json"'), (7, "exit 7")):
            self.output = self.root / f"exit-{status}"
            self.fixture.write_text("cat <<'END'\n" + self.progress + "END\n" + script + "\n")
            self.assertEqual(self.replay(), 1)
            report = json.loads((self.output / "attempt-01/failure.json").read_bytes())
            self.assertEqual(report["exit_code"], status)

    def test_busy_histories_are_distinct_from_empty(self):
        data = dict(wal_timings=["gnome_wal_us: busy"], hide_decisions=["gnome_hide: busy"])
        result = refresh.filtered(json.dumps(data).encode())
        for key, rows in data.items():
            self.assertEqual(result[key], rows)

    def test_partial_evidence_keeps_timings_and_source_status(self):
        rows = [
            f'gnome_wal_us: plan={seq} submitted_us={start} seq={seq} queue=Some(21) '
            'locked=Some(24) dir_ready=Some(30) encoded=Some(40) opening=Some(45) opened=Some(70) '
            'write_done=Some(86) closed=Some(95) rename=Some(101) renamed=Some((85234, true)) '
            'returned=Some((85240, "ok")) wait=Some(8) verdict=Some((51406, "deadline")) '
            'hide_dispatch=None' for seq, start in ((38, 0), (39, 175918))
        ]
        journal = dict(wal_seq=39, same_daemon=True, total_entries=2,
                       entries=[dict(handle=i, wayland_minimize=True) for i in (1, 2)])
        bridge = dict(observerSeq=51, flushedUs=888, order=3, streams=3, dropped=0, errors=0,
                      events=[dict(kind="warning", stream=3, warning="timeout", wal=39, title="private")])
        data = dict(after_wal_seq=37, native=dict(windows=None), journal=journal,
                    bridge=bridge, wal_timings=rows)
        data["hide_decisions"] = ["gnome_hide: plan=48 seq=39 epoch=Some(3) hides=2 decision=submitted"]
        result = refresh.filtered(json.dumps(data).encode())
        self.assertEqual(result["wal_timings"], rows)
        self.assertEqual(result["hide_decisions"], data["hide_decisions"])
        data["hide_decisions"].append("private")
        self.assertEqual(refresh.filtered(json.dumps(data).encode())["hide_decisions"], [])
        self.assertEqual(result["journal"], journal)
        self.assertEqual(result["native"], "unreadable")
        self.assertEqual(result["bridge"]["events"][0]["wal"], 39)
        self.assertNotIn("private", str(result))
        for key, sentinel in (("native", "missing"), ("journal", "oversize"), ("bridge", "oversized")):
            data[key] = sentinel
            self.assertEqual(refresh.filtered(json.dumps(data).encode())[key], sentinel)
        self.assertEqual(refresh.filtered(b"x" * 65537), {"report_status": "oversized"})


if __name__ == "__main__":
    unittest.main()
