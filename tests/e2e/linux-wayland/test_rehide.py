"""The frozen GNOME failure evidence must not depend on later queries."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from desktop import adoption_trace, rehide_trace, save_gnome_failure


class RehideTraceTests(unittest.TestCase):
    def test_null_focus_preserves_the_whole_history(self):
        events = [dict(kind="focus", focus=1), dict(kind="focus-attempt", focus=1),
                  dict(kind="focus-notify"), dict(kind="geometry", id=17, rect=[460, 48, 628, 752]),
                  dict(kind="readback", id=17, tx=7, rect=[8, 40, 628, 752])]
        for i, event in enumerate(events, 1):
            event.update(order=i, us=i, stream=1)
        trace = dict(observerSeq=138, flushedUs=42, bridgeOrder=21, order=len(events),
                     dropped=0, errors=0, flushErrors=0, events=events)
        self.assertEqual(adoption_trace(trace, "missing", "missing")["events"], events)
        with self.assertRaises(ValueError):
            adoption_trace(dict(trace, dropped=1), "missing", "missing")
        events[-1]["us"] = 1
        with self.assertRaises(ValueError):
            adoption_trace(trace, "missing", "missing")

    @patch.dict(os.environ, AEROGRID_TOOLKIT="qt", AEROGRID_GNOME_TRACE="1")
    def test_qt_gating_and_bad_area(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            (work / "frames.json").write_text(json.dumps(dict(seq=1, area=["private"] * 4, windows=[])))
            for toolkit, mode in (("gtk", "1"), ("qt", "0"), ("qt", "1")):
                with patch.dict(os.environ, AEROGRID_TOOLKIT=toolkit, AEROGRID_GNOME_TRACE=mode):
                    save_gnome_failure(work, None, 1, None, {})
                    report = json.loads((work / "failure.json").read_text())
                    self.assertEqual(report["native"], dict(seq=1, windows=[]))
                    if toolkit == "qt" and mode == "1":
                        self.assertEqual(report["adoption"], "missing")
                    else:
                        self.assertNotIn("adoption", report)
            (work / "adoption-live.json").write_bytes(b"x" * 65537)
            save_gnome_failure(work, None, 1, None, {})
            self.assertEqual(json.loads((work / "failure.json").read_text())["adoption"], "oversize")

    @patch.dict(os.environ, AEROGRID_TOOLKIT="qt", AEROGRID_GNOME_TRACE="1")
    def test_qt_sample_is_frozen_before_queries_and_independent_of_warnings(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            live = work / "adoption-live.json"
            frames = dict(seq=138, area=[0, 32, 1280, 768], windows=[
                dict(id=17, pid=1, frame=[460, 48, 628, 752], title="private",
                     minimized=False, focused=False)])
            (work / "frames.json").write_text(json.dumps(frames))
            (work / "rehide-live.json").write_text(json.dumps(dict(
                observerSeq=7, flushedUs=40, order=21, streams=1, dropped=0, errors=0,
                events=[], warning=dict(kind="warning", warning="timeout", wal=37))))
            row = dict(order=1, us=41, stream=1, id=17, kind="target", tx=7,
                       rect=[-8, 40, 628, 752], title="private")
            trace = dict(observerSeq=138, flushedUs=42, bridgeOrder=21, order=1,
                         dropped=0, errors=0, flushErrors=0, events=[row], extra="private")
            live.write_text(json.dumps(trace))
            cli = work / "query"
            cli.write_text('#!/bin/sh\ncd "$(dirname "$0")" || exit 1\n'
                           'if test -f adoption-live.json; then cp failure.json before.json; '
                           'rm adoption-live.json frames.json; fi\n')
            cli.chmod(0o700)
            save_gnome_failure(work, cli, 1, 2, {})
            text = (work / "failure.json").read_text()
            self.assertNotIn("private", text)
            report = json.loads(text)
            frozen = report["adoption"]
            self.assertEqual(frozen, json.loads((work / "before.json").read_text())["adoption"])
            self.assertTrue(frozen["sameSample"] and frozen["bridgeAligned"])
            self.assertEqual(frozen["events"][0]["rect"], row["rect"])
            self.assertEqual(report["native"]["area"], frames["area"])
            self.assertEqual(report["after_queries"]["native"], "missing")
            for change in [dict(observerSeq=7, bridgeOrder=20), dict(events=[row] * 65, order=65),
                           dict(events=[dict(row, rect=[True, 1, 2, 3])]),
                           dict(events=[dict(row, rect=[1, 1, 2, 2**53])]),
                           dict(events=[dict(row, rect=["private", 1, 2, 3])]),
                           dict(events=[dict(row, order=2)]), dict(flushedUs=40)]:
                live.write_text(json.dumps(dict(trace, **change)))
                (work / "frames.json").write_text(json.dumps(frames))
                save_gnome_failure(work, cli, 1, None, {})
                report = json.loads((work / "failure.json").read_text())
                self.assertEqual(report["bridge"]["warning"]["wal"], 37)
                if "observerSeq" in change:
                    self.assertFalse(report["adoption"]["sameSample"])
                    self.assertFalse(report["adoption"]["bridgeAligned"])
                else:
                    self.assertEqual(report["adoption"], "unreadable")

    def test_freeze_before_query_and_cleanup(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            live = work / "rehide-live.json"
            event = {"order": 1, "kind": "show", "tx": 6, "id": 17, "unhide": True,
                     "title": "private", "warning": "private", "focus": "private"}
            live.write_text(json.dumps({
                "observerSeq": 33, "flushedUs": 42, "order": 1, "streams": 2,
                "dropped": 0, "errors": 0, "events": [event], "secret": "private",
            }))
            # A post-failure query can mutate the live diagnostic file.
            cli = work / "query"
            cli.write_text('#!/bin/sh\nrm -f "$(dirname "$0")/rehide-live.json"\n')
            cli.chmod(0o700)
            save_gnome_failure(work, cli, 1, 2, {})
            self.assertFalse(live.exists())
            failure = (work / "failure.json").read_text()
            self.assertNotIn("private", failure)
            self.assertEqual(json.loads(failure)["bridge"]["events"], [
                {"order": 1, "kind": "show", "tx": 6, "id": 17, "unhide": True},
            ])

    def test_bounds_and_missing_input(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            live = work / "rehide-live.json"
            self.assertEqual(rehide_trace(work), "missing")
            live.write_bytes(b"x" * 65537)
            self.assertEqual(rehide_trace(work), "oversized")
            live.write_text('{"events": [{"kind":"private"}]}')
            self.assertEqual(rehide_trace(work), "unreadable")


if __name__ == "__main__":
    unittest.main()
