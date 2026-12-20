"""The frozen GNOME failure evidence must not depend on later queries."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from desktop import rehide_trace, save_gnome_failure


class RehideTraceTests(unittest.TestCase):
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
