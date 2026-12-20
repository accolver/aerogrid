"""Deterministic private-export replays, independent of the compositor."""

from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import tempfile
import unittest

from loaded_timings import MAX_BYTES, Probe, read_export, summary, validate


def evidence(backend="gnome"):
    x11 = backend == "x11"
    txs, intents, attempts = [], [], []
    targets = [1] + [2, 1] * (401 if x11 else 102)
    for i, target in enumerate(targets):
        hides = 25 if x11 and i else 50 if target == 2 else 0
        shows = 25 if x11 and i >= 2 else 50 if target == 1 and i else 0
        if hides:
            intents.append(dict(plan=i, seq=len(intents)+1, hides=hides, disposition="submitted"))
            attempts.append(dict(ordinal=len(intents), plan=i, seq=len(intents), ns=i,
                                 worker="ok", verdict="ack",
                                 admission="accepted" if backend == "gnome" else "dispatched"))
        txs.append(dict(ordinal=i+1, origin="hotkey" if i >= 403 else "ipc", target=target,
                        ns=i+1, outcome="ok", plan=i, seq=len(intents), hides=hides,
                        shows=shows, kind="hide" if hides else "show" if i else "none"))
        if x11 and i:
            base = i * 100_000
            attempts[-1].update(show_us=base+i if shows else None, hide_us=base+20_000, invalid=False)
            if i >= 403:
                txs[-1]["ingress_us"] = base
    return dict(version=1, pid=42, backend=backend, restored=True, handoff=True,
                resumed=0, suspended=0, capacities=dict(transactions=1024, attempts=2048, intents=2048),
                overflow=dict(transactions=0, attempts=0, intents=0),
                transactions=txs, attempts=attempts, intents=intents)


class LoadedTimingTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.work = Path(work.name)
        previous = os.environ.get("AEROGRID_DIAGNOSTICS")
        if previous is None:
            self.addCleanup(os.environ.pop, "AEROGRID_DIAGNOSTICS")
        else:
            self.addCleanup(os.environ.__setitem__, "AEROGRID_DIAGNOSTICS", previous)
        os.environ["AEROGRID_DIAGNOSTICS"] = work.name
        self.probe = Probe(self.work, "gnome")

    def test_exact_coverage(self):
        for backend in ("gnome", "kde"):
            data = evidence(backend)
            data["attempts"][0]["show_us"] = None
            with self.assertRaises(ValueError):
                validate(data, backend, 42)
            self.assertEqual(validate(evidence(backend), backend, 42), {
                ("ipc", 2, "brain"): list(range(6, 206, 2)),
                ("ipc", 1, "brain"): list(range(7, 207, 2)),
                ("ipc", 2, "wal"): list(range(5, 205, 2)),
            })
        data = evidence("x11")
        samples = validate(data, "x11", 42)
        self.assertEqual(len(samples), 12)
        for target, start in ((2, 403), (1, 404)):
            self.assertEqual(samples["hotkey", target, "first_show"], list(range(start, start+400, 2)))
            self.assertEqual(samples["hotkey", target, "final_hide"], [20_000]*200)
        for origin, start in (("ipc", 3), ("hotkey", 403)):
            for target, first in ((2, start), (1, start+1)):
                for metric, offset in (("brain", 1), ("wal", 0)):
                    self.assertEqual(samples[origin, target, metric],
                                     list(range(first+offset, first+offset+400, 2)))
        data["transactions"][403]["origin"] = "ipc"
        with self.assertRaises(ValueError):
            validate(data, "x11", 42)

    def test_x11_invalid_dispatch(self):
        for section, fields in (
            ("transactions", dict(ingress_us=None, shows=0, kind="none", outcome="suspended")),
            ("attempts", dict(show_us=0, hide_us=0, invalid=True, admission="superseded",
                              verdict="deadline", seq=1, plan=1)),
        ):
            for key, value in fields.items():
                data = evidence("x11")
                data[section][-1][key] = value
                with self.subTest(key=key), self.assertRaises(ValueError):
                    validate(data, "x11", 42)
        for key in ("show_us", "hide_us", "ingress_us"):
            for value in (None, 2**64, True, -1):
                data = evidence("x11")
                data["transactions" if key == "ingress_us" else "attempts"][-1][key] = value
                with self.assertRaises(ValueError):
                    validate(data, "x11", 42)
        for section, index, fields in (("attempts", 0, dict(show_us=1)),
                                       ("attempts", -1, dict(invalid=0)),
                                       ("attempts", -1, dict(show_us=802*100_000+20_001)),
                                       ("transactions", 1, dict(ingress_us=1))):
            data = evidence("x11")
            data[section][index].update(fields)
            with self.assertRaises(ValueError):
                validate(data, "x11", 42)

    def test_x11_failure_preserves_bounded_ingress_and_invalid_flag(self):
        probe = Probe(self.work, "x11")
        data = evidence("x11")
        data["attempts"][-1].update(invalid=True)
        data["transactions"][-2].update(ingress_us="private")
        probe.path.write_text(json.dumps(data))
        probe.path.chmod(0o600)
        with redirect_stderr(io.StringIO()) as err, self.assertRaises(RuntimeError):
            probe.finish(42)
        report = json.loads(Path(err.getvalue().split()[-1]).read_text())
        self.assertIs(report["attempts"][-1]["invalid"], True)
        self.assertEqual(report["ingress"][-1], dict(ordinal=803, plan=802, seq=802, ingress_us=80200000))
        self.assertEqual(len(report["ingress"]), 399)

    def test_x11_directional_rank_and_native_failure(self):
        probe = Probe(self.work, "x11")
        data = evidence("x11")
        for i in range(403, 425, 2):
            data["attempts"][i-1]["show_us"] = i*100_000+16_000
        for boundary in (15_999, 16_000):
            data["attempts"][402]["show_us"] = 403*100_000+boundary
            probe.path.write_text(json.dumps(data))
            probe.path.chmod(0o600)
            with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()):
                if boundary == 15_999:
                    probe.finish(42)
                    self.assertIn("p95_us': 15999", out.getvalue())
                    self.assertIn("p95_us': 20000", out.getvalue())
                    with redirect_stderr(io.StringIO()) as err, self.assertRaisesRegex(RuntimeError, "native"):
                        try:
                            raise RuntimeError("native")
                        finally:
                            probe.finish(42)
                    self.assertNotIn("p95_us", err.getvalue())
                else:
                    with self.assertRaises(RuntimeError):
                        probe.finish(42)
                    self.assertEqual(out.getvalue(), "")

    def test_reject_incomplete_or_inconsistent(self):
        for section in ("transactions", "attempts", "intents"):
            for change in ("drop", "extra", "duplicate", "reorder"):
                data = evidence()
                rows = data[section]
                if change == "drop":
                    rows.pop()
                elif change == "extra":
                    rows.append(rows[-1])
                elif change == "duplicate":
                    rows[2] = rows[1]
                else:
                    rows[2], rows[1] = rows[1], rows[2]
                with self.subTest(section=section, change=change), self.assertRaises(ValueError):
                    validate(data, "gnome", 42)
        for section, fields in (
            (None, dict(pid=43, backend="kde", restored=False, handoff=False, version=True,
                        resumed=1, suspended=1, capacities={}, overflow=dict.fromkeys(
                            ("transactions", "intents", "attempts"), 1))),
            ("transactions", dict(origin="hotkey", ordinal=0, target=True, outcome="error",
                                  kind="none", seq=0, plan=0, hides=0, shows=1, ns=-1)),
            ("intents", dict(plan=99, seq=99, hides=49, disposition="superseded")),
            ("attempts", dict(plan=99, seq=99, ordinal=True, admission="dispatched",
                              worker="write_error", verdict="deadline", ns=None)),
        ):
            for key, value in fields.items():
                data = evidence()
                row = data[section][0 if section != "transactions" else 1] if section else data
                row[key] = value
                with self.subTest(section=section, key=key), self.assertRaises(ValueError):
                    validate(data, "gnome", 42)

    def test_private_export(self):
        path = self.probe.path
        path.write_text('{"a":1,"a":2}')
        path.chmod(0o600)
        with self.assertRaises(ValueError):
            read_export(path)
        with self.assertRaises(ValueError):
            Probe(self.work, "gnome")
        path.write_text("{}")
        path.chmod(0o644)
        with self.assertRaises(ValueError):
            read_export(path)
        link = self.work / "link"
        link.symlink_to(path)
        with self.assertRaises(OSError):
            read_export(link)
        path.chmod(0o600)
        os.link(path, self.work / "hardlink")
        with self.assertRaises(ValueError):
            read_export(path)
        path.unlink()
        path.write_bytes(b" " * MAX_BYTES + b"{}")
        path.chmod(0o600)
        with self.assertRaises(ValueError):
            read_export(path)

    def test_setup_show_and_dispatch(self):
        for index, fields in ((0, dict(plan=1)), (2, dict(seq=2)), (2, dict(hides=1))):
            data = evidence()
            data["transactions"][index].update(fields)
            with self.assertRaises(ValueError):
                validate(data, "gnome", 42)
        for backend in ("kde", "x11"):
            data = evidence(backend)
            data["attempts"][0]["admission"] = "accepted"
            with self.assertRaises(ValueError):
                validate(data, backend, 42)

    def test_rank_and_strict_gate(self):
        self.assertEqual(summary([999, 500] + [499]*198, 500),
                         dict(n=200, p99_ns=499, max_ns=999, misses=2))
        for section, limit in (("transactions", 500_000), ("attempts", 200_000)):
            data = evidence()
            rows = data[section][1::2] if section == "transactions" else data[section]
            rows[-1]["ns"] = limit+1
            for duration in (limit-1, limit):
                rows[-2]["ns"] = duration
                self.probe.path.write_text(json.dumps(data))
                self.probe.path.chmod(0o600)
                with redirect_stdout(io.StringIO()) as output, redirect_stderr(io.StringIO()) as errors:
                    if duration < limit:
                        self.probe.finish(42)
                    else:
                        with self.assertRaises(RuntimeError):
                            self.probe.finish(42)
                        path = Path(errors.getvalue().split()[-1])
                        self.addCleanup(path.unlink)
                        self.assertEqual(output.getvalue(), "")
                        self.assertEqual(path.parent, self.work)
                        self.assertEqual(len(json.loads(path.read_text())["attempts"]), 102)

    def test_late_success_preserved_without_masking_fixture_error(self):
        data = evidence()
        data["attempts"][0].update(verdict="deadline", admission="blocked", ns=1234567)
        data["attempts"][1].update(worker="write_error", ns=999999)
        data["transactions"][1]["origin"] = "private-content"
        self.probe.path.write_text(json.dumps(data))
        self.probe.path.chmod(0o600)
        with redirect_stderr(io.StringIO()) as errors, self.assertRaisesRegex(RuntimeError, "native"):
            try:
                raise RuntimeError("native")
            finally:
                self.probe.finish(42)
        path = Path(errors.getvalue().split()[-1])
        self.addCleanup(path.unlink)
        self.assertNotIn("private-content", errors.getvalue() + path.read_text())
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        attempts = json.loads(path.read_text())["attempts"]
        self.assertEqual(attempts[0]["verdict"], "deadline")
        self.assertEqual([a["ns"] for a in attempts if a["worker"] == "ok"],
                         [1234567, *range(5, 205, 2)])

    def test_failed_fixture_never_publishes_scores(self):
        self.probe.path.write_text(json.dumps(evidence()))
        self.probe.path.chmod(0o600)
        with redirect_stdout(io.StringIO()) as output, redirect_stderr(io.StringIO()) as errors:
            with self.assertRaisesRegex(RuntimeError, "restoration"):
                try:
                    raise RuntimeError("restoration")
                finally:
                    self.probe.finish(42)
        path = Path(errors.getvalue().split()[-1])
        self.addCleanup(path.unlink)
        self.assertEqual(output.getvalue(), "")
        self.assertIn("invalid loaded run", errors.getvalue())
        self.assertIn("p99_ns", errors.getvalue())

    def test_foreign_or_unreadable_export_never_attributed(self):
        with redirect_stderr(io.StringIO()), self.assertRaises(RuntimeError):
            self.probe.finish(42)
        for raw in ("", "{", "[]", "null", json.dumps(dict(evidence(), pid=99))):
            self.probe.path.write_text(raw)
            self.probe.path.chmod(0o600)
            with redirect_stderr(io.StringIO()) as errors, self.assertRaises(RuntimeError):
                self.probe.finish(42)
            if "diagnostics:" in errors.getvalue():
                self.addCleanup(Path(errors.getvalue().split()[-1]).unlink)
            self.assertNotIn("diagnostics:", errors.getvalue())
