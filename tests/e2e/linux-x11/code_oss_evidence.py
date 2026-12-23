"""#185: force native and journal failures on a private authenticated display."""

from contextlib import ExitStack, redirect_stdout
import io
import json
import os
from pathlib import Path
import tempfile
import unittest

from Xlib import X, XK
from Xlib.ext import xtest

import browser
import code_oss


class EditorEvidence(unittest.TestCase):
    def test_missing_switch_then_stale_journal(self):
        binary = Path(__file__).resolve().parents[3] / "target/debug/aerogrid-daemon"
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            home = Path(directory)
            x = browser.isolate(stack, home)
            root = x.screen().root
            atom = x.intern_atom
            cfg = home / "test.toml"
            cfg.write_text("config-version = 2\n[mode.main.binding]\n"
                           "alt-shift-2 = 'move-node-to-workspace 2'\nalt-2 = 'workspace 2'\n")
            wal = home / "state/recovery.json"
            sock = home / "run/s.sock"
            cli = binary.with_name("aerogrid")
            wm = browser.start(stack, binary, "--backend", "x11", "--display",
                               os.environ["DISPLAY"], "--config-path", cfg, "--socket",
                               sock, "--wal-path", wal, env=code_oss.daemon_env(cli))

            def prop(w, name):
                return browser.property_snapshot(w, atom(name))

            browser.wait("WM", lambda: prop(root, "_NET_SUPPORTING_WM_CHECK"))
            targets = {}
            pid = os.getpid()
            birth = int(Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()[19])
            for label in ("A", "B"):
                w = root.create_window(0, 0, 400, 300, 0, X.CopyFromParent)
                w.set_wm_class("fixture", "Fixture")
                w.change_property(atom("_NET_WM_NAME"), atom("UTF8_STRING"), 8, b"PRIVATE-TITLE")
                w.change_property(atom("_NET_WM_PID"), atom("CARDINAL"), 32, [pid])
                w.map()
                browser.wait(label, lambda: prop(root, "_NET_ACTIVE_WINDOW") == [w.id])
                targets[label] = (w.id, pid, prop(w, "_AEROGRID_WINDOW_LIFETIME"))

            def press(*names):
                keys = [x.keysym_to_keycode(XK.string_to_keysym(name)) for name in names]
                for key in keys:
                    xtest.fake_input(x, X.KeyPress, key)
                for key in reversed(keys):
                    xtest.fake_input(x, X.KeyRelease, key)
                x.sync()

            def failure(stage, path, probe, expected):
                output = io.StringIO()
                message = f"^timeout: {stage}$" if expected is RuntimeError else "Expecting value"
                with redirect_stdout(output), self.assertRaisesRegex(expected, message):
                    code_oss.wait_for_workspace(stage, probe, path, wm, targets, timeout=0.15)
                line = output.getvalue()
                self.assertEqual(len(line.splitlines()), 1)
                self.assertLess(len(line), 2048)
                for private in ("PRIVATE", directory, *(str(t[2]) for t in targets.values())):
                    self.assertNotIn(private, line)
                prefix = f"{stage} snapshot daemon alive True "
                self.assertTrue(line.startswith(prefix), line)
                return line.removeprefix(prefix).strip()

            press("Alt_L", "Shift_L", "2")
            browser.wait("park B", lambda: w.get_attributes().map_state == X.IsUnmapped
                         and prop(root, "_NET_ACTIVE_WINDOW") == [targets["A"][0]])
            # Omit Alt+2. The native state and the WAL should both still point to B parked.
            report = json.loads(failure("remap B", wal, lambda: w.get_attributes().map_state
                                        == X.IsViewable, RuntimeError))
            self.assertEqual(report["input"], "A")
            self.assertTrue(report["A"]["active"])
            self.assertEqual(report["B"]["mapped"], X.IsUnmapped)
            self.assertTrue(report["B"]["hidden"] and report["wal"]["B"]["identity"])

            # Force a failed move assertion after an actual successful hide.
            # The pre-query evidence must precede the allowlisted daemon trace.
            output = io.StringIO()
            transition = code_oss.transitions(wal, wm, targets, cli, sock, timeout=0.15)
            with redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "^timeout: move B$"):
                transition("move B", lambda: w.get_attributes().map_state == X.IsViewable)
            lines = output.getvalue().splitlines()
            self.assertTrue(lines[0].startswith("move B snapshot daemon alive True "))
            self.assertTrue(lines[1].startswith("move B trace B x11_worker: "))
            self.assertTrue(any(row.startswith("move B trace B x11_wal_us: ")
                                and "in_first32=true" in row and "hide_dispatch=Some(" in row
                                and " sched=complete " in row
                                for row in lines), lines)
            for private in ("PRIVATE", directory, *(str(t[2]) for t in targets.values())):
                self.assertNotIn(private, output.getvalue())

            press("Alt_L", "2")
            stage = "A hidden and journaled"

            def journal(path):
                return code_oss.journal_matches(path, wm.pid, targets["A"], birth)

            browser.wait("real journal", lambda: prop(root, "_NET_ACTIVE_WINDOW") == [w.id]
                         and journal(wal))
            # Change only process birth in a copy; never edit the watchdog's live journal.
            bad = home / "PRIVATE"
            doc = json.loads(wal.read_text())
            doc["entries"][0]["process_start_time"] += 1
            doc["private"] = "PRIVATE-WAL"
            bad.write_text(json.dumps(doc))
            report = json.loads(failure(stage, bad, lambda: journal(bad), RuntimeError))
            self.assertEqual(report["input"], "B")
            self.assertTrue(report["B"]["active"])
            for label in targets:
                item = report[label]
                self.assertTrue(item["pid"] and item["lifetime"])
                self.assertEqual(item["frame"], [0, 0, 1920, 1080])
                self.assertEqual(item["wm_state"], 3 if label == "A" else 1)
                self.assertEqual(item["hidden"], label == "A")
            self.assertTrue(report["wal"]["daemon"])
            self.assertEqual(report["wal"]["A"], {"handles": 1, "identity": False})
            bad.write_text("PRIVATE-invalid")
            self.assertEqual(json.loads(failure(stage, bad, lambda: journal(bad),
                                                json.JSONDecodeError))["wal"], "invalid")
            x.grab_server()
            x.sync()
            try:
                self.assertEqual(failure(stage, bad, lambda: journal(bad), json.JSONDecodeError),
                                 "timeout")
            finally:
                x.ungrab_server()
                x.sync()


if __name__ == "__main__":
    unittest.main()
