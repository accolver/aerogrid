"""Deterministic private-export replays, independent of the compositor."""

from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import tempfile
import unittest

from loaded_timings import MAX_BYTES, Probe, read_export, summary, validate


def evidence(backend="gnome", gnome_chords=False, kwin_service=False):
    x11 = backend == "x11"
    v2 = gnome_chords or kwin_service
    txs, intents, attempts, dispatches = [], [], [], []
    pairs = 401 if x11 else 202 if v2 else 102
    targets = [1] + [2, 1] * pairs
    for i, target in enumerate(targets):
        hotkey = i >= (403 if x11 else 205) if (x11 or v2) else False
        hides = 25 if x11 and i else 50 if target == 2 else 0
        shows = 25 if x11 and i >= 2 else 50 if target == 1 and i else 0
        if hides:
            intents.append(dict(plan=i, seq=len(intents)+1, hides=hides, disposition="submitted"))
            attempts.append(dict(ordinal=len(intents), plan=i, seq=len(intents), ns=i,
                                 worker="ok", verdict="ack",
                                 admission="accepted" if backend == "gnome" else "dispatched"))
        txs.append(dict(ordinal=i+1, origin="hotkey" if hotkey else "ipc", target=target,
                        ns=i+1, outcome="ok", plan=i, seq=len(intents), hides=hides,
                        shows=shows, kind="hide" if hides else "show" if i else "none"))
        if x11 and i:
            base = i * 100_000
            attempts[-1].update(show_us=base+i if shows else None, hide_us=base+20_000, invalid=False)
            if hotkey:
                txs[-1]["ingress_us"] = base
        elif v2 and hotkey:
            base = i * 100_000
            txs[-1]["ingress_us"] = base
            proof = (dict(bridge_gen=1, dispatched=True, status="returned") if kwin_service
                     else dict(epoch=7, admit_called=True, admit_ok=True, accepted=True, status="ok"))
            dispatches.append(dict(ordinal=i+1, plan=i, seq=len(intents),
                                   shows=shows, unhides=shows, hides=hides,
                                   current=True, return_us=base+i, **proof))
    capacities = dict(transactions=1024, attempts=2048, intents=2048)
    overflow = dict(transactions=0, attempts=0, intents=0)
    payload = dict(version=2 if v2 else 1, pid=42, backend=backend,
                   restored=True, handoff=True, resumed=0, suspended=0,
                   capacities=capacities, overflow=overflow,
                   transactions=txs, attempts=attempts, intents=intents)
    if v2:
        capacities["dispatches"] = 256
        overflow["dispatches"] = 0
        payload.update(unexpected_packets=0, invalid=False, dispatches=dispatches)
        if kwin_service:
            payload.update(snapshots=1, continuity_faults=0)
            for row in txs[1:] + intents + attempts + dispatches:
                row["seq"] = 2 + (row["seq"] - 1) * 51
            for attempt in attempts:
                attempt["release_prunes"] = 50
        else:
            payload.update(hellos=1, cancellations=0)
    return payload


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

    def test_gnome_chords_probe_env_and_mode_guards(self):
        self.assertNotIn("AEROGRID_GNOME_CHORD_TIMINGS", self.probe.env)
        self.assertEqual(self.probe.env["AEROGRID_LOADED_TIMINGS"], str(self.probe.path))
        self.assertEqual(self.probe.env["AEROGRID_X11_WAL_TIMINGS"], "0")
        self.assertEqual(self.probe.env["AEROGRID_GNOME_WAL_TIMINGS"], "0")

        probe = Probe(self.work, "gnome", gnome_chords=True)
        self.assertEqual(probe.env, dict(
            AEROGRID_LOADED_TIMINGS=str(probe.path),
            AEROGRID_GNOME_CHORD_TIMINGS="1",
            AEROGRID_X11_WAL_TIMINGS="0",
            AEROGRID_GNOME_WAL_TIMINGS="0",
        ))
        for backend in ("x11", "kde"):
            with self.subTest(backend=backend), self.assertRaises(ValueError):
                Probe(self.work, backend, gnome_chords=True)
            with self.subTest(validate_backend=backend), self.assertRaises(ValueError):
                validate(evidence("gnome", gnome_chords=True), backend, 42, gnome_chords=True)
        with self.assertRaises(ValueError):
            Probe(self.work, "gnome", gnome_chords=1)
        with self.assertRaises(ValueError):
            validate(evidence("gnome", gnome_chords=True), "gnome", 42, gnome_chords=1)

        # Cross-version isolation: v1 rejects v2 and v2 rejects v1 without attributing diagnostics.
        v1 = evidence("gnome")
        v2 = evidence("gnome", gnome_chords=True)
        with self.assertRaises(ValueError):
            validate(v2, "gnome", 42)
        with self.assertRaises(ValueError):
            validate(v1, "gnome", 42, gnome_chords=True)
        for active_probe, payload in ((self.probe, v2), (probe, v1)):
            active_probe.path.write_text(json.dumps(payload))
            active_probe.path.chmod(0o600)
            with redirect_stderr(io.StringIO()) as err, self.assertRaises(RuntimeError):
                active_probe.finish(42)
            self.assertNotIn("diagnostics:", err.getvalue())

    def test_gnome_chords_exact_coverage(self):
        data = evidence("gnome", gnome_chords=True)
        samples = validate(data, "gnome", 42, gnome_chords=True)
        self.assertEqual(samples, {
            ("ipc", 2, "brain"): list(range(6, 206, 2)),
            ("ipc", 1, "brain"): list(range(7, 207, 2)),
            ("ipc", 2, "wal"): list(range(5, 205, 2)),
            ("hotkey", 2, "brain"): list(range(206, 406, 2)),
            ("hotkey", 1, "brain"): list(range(207, 407, 2)),
            ("hotkey", 2, "wal"): list(range(205, 405, 2)),
            ("hotkey", 2, "dispatch"): list(range(205, 405, 2)),
            ("hotkey", 1, "dispatch"): list(range(206, 406, 2)),
        })
        # Zero-latency (return_us == ingress_us) is valid.
        zero = evidence("gnome", gnome_chords=True)
        zero["dispatches"][0]["return_us"] = zero["transactions"][205]["ingress_us"]
        self.assertEqual(validate(zero, "gnome", 42, gnome_chords=True)["hotkey", 2, "dispatch"][0], 0)

        for mutate in (
            lambda d: d["attempts"][0].update(show_us=None),
            lambda d: d["attempts"][0].update(admission="dispatched"),
            lambda d: d["transactions"][1].update(ingress_us=100),
            lambda d: d["transactions"][205].update(origin="ipc"),
            lambda d: d["transactions"][206].update(seq=d["transactions"][206]["seq"] + 1),
            lambda d: d["transactions"][206].update(hides=1),
            lambda d: d["transactions"][205].update(shows=1),
        ):
            bad = evidence("gnome", gnome_chords=True)
            mutate(bad)
            with self.assertRaises(ValueError):
                validate(bad, "gnome", 42, gnome_chords=True)

    def test_gnome_chords_invalid_header_and_sections(self):
        for section in ("transactions", "intents", "attempts", "dispatches"):
            for change in ("drop", "extra", "duplicate", "reorder"):
                data = evidence("gnome", gnome_chords=True)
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
                    validate(data, "gnome", 42, gnome_chords=True)

        bad_headers = (
            dict(version=1),
            dict(version=True),
            dict(hellos=0),
            dict(hellos=2),
            dict(hellos=True),
            dict(cancellations=1),
            dict(cancellations=False),
            dict(unexpected_packets=1),
            dict(unexpected_packets=False),
            dict(invalid=True),
            dict(invalid=0),
            dict(extra=1),
            dict(capacities=dict(transactions=1024, attempts=2048, intents=2048)),
            dict(capacities=dict(transactions=1024, attempts=2048, intents=2048, dispatches=200)),
            dict(capacities=dict(transactions=1024, attempts=2048, intents=2048, dispatches=256.0)),
            dict(overflow=dict(transactions=0, attempts=0, intents=0)),
            dict(overflow=dict(transactions=0, attempts=0, intents=0, dispatches=1)),
            dict(overflow=dict(transactions=0, attempts=0, intents=0, dispatches=False)),
            dict(dispatches=[]),
            dict(dispatches=None),
        )
        for patch in bad_headers:
            data = evidence("gnome", gnome_chords=True)
            data.update(patch)
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                validate(data, "gnome", 42, gnome_chords=True)

        missing = evidence("gnome", gnome_chords=True)
        del missing["dispatches"]
        with self.assertRaises(ValueError):
            validate(missing, "gnome", 42, gnome_chords=True)

    def test_gnome_chords_invalid_dispatch_rows(self):
        # Hide dispatch (index 0, ordinal 206, target 2).
        for key, bad_values in (
            ("ordinal", (1, 207, True, None)),
            ("plan", (0, 206, True, None)),
            ("seq", (0, 102, 104, True, None)),
            ("epoch", (0, None, True, -1, 2**64)),
            ("shows", (1, 50, False)),
            ("unhides", (1, 50, False)),
            ("hides", (0, 49, 51, True)),
            ("admit_called", (False, 1, None)),
            ("admit_ok", (False, 1, None)),
            ("accepted", (False, 1, None)),
            ("current", (False, 1, None)),
            ("status", ("unfinished", "no_hello", "restore_only", "superseded",
                         "minimize_failed", "blocked_wal", "rejected", "admit_failed", None, 1)),
            ("return_us", (None, -1, True, 2**64, 205 * 100_000 - 1)),
        ):
            for value in bad_values:
                data = evidence("gnome", gnome_chords=True)
                data["dispatches"][0][key] = value
                with self.subTest(target=2, key=key, value=value), self.assertRaises(ValueError):
                    validate(data, "gnome", 42, gnome_chords=True)

        # Show dispatch (index 1, ordinal 207, target 1): filtered, partial, mixed, empty, epoch drift.
        for patch in (
            dict(shows=50, unhides=49, hides=0),
            dict(shows=49, unhides=49, hides=0),
            dict(shows=50, unhides=50, hides=1),
            dict(shows=0, unhides=0, hides=0),
            dict(epoch=8),
            dict(return_us=207 * 100_000 + 1),  # next chord already arrived
            dict(return_us=206 * 100_000 - 1),
            dict(extra=True),
        ):
            data = evidence("gnome", gnome_chords=True)
            data["dispatches"][1].update(patch)
            with self.subTest(target=1, patch=patch), self.assertRaises(ValueError):
                validate(data, "gnome", 42, gnome_chords=True)

        for key in ("status", "return_us", "admit_called", "unhides"):
            data = evidence("gnome", gnome_chords=True)
            del data["dispatches"][1][key]
            with self.subTest(missing_key=key), self.assertRaises(ValueError):
                validate(data, "gnome", 42, gnome_chords=True)

        for value in (None, -1, True, 2**64):
            data = evidence("gnome", gnome_chords=True)
            data["transactions"][205]["ingress_us"] = value
            with self.subTest(ingress_us=value), self.assertRaises(ValueError):
                validate(data, "gnome", 42, gnome_chords=True)
        missing_ingress = evidence("gnome", gnome_chords=True)
        del missing_ingress["transactions"][205]["ingress_us"]
        with self.assertRaises(ValueError):
            validate(missing_ingress, "gnome", 42, gnome_chords=True)

    def test_kwin_service(self):
        data = evidence("kde", kwin_service=True)
        probe = Probe(self.work, "kde", kwin_service=True)
        self.assertEqual(probe.env, dict(self.probe.env, AEROGRID_KWIN_SERVICE_TIMINGS="1"))
        self.assertEqual(validate(data, "kde", 42, kwin_service=True),
                         validate(evidence("gnome", gnome_chords=True), "gnome", 42, gnome_chords=True))
        for backend, flag in (("gnome", True), ("x11", True), ("kde", 1), ("kde", "1")):
            with self.assertRaises(ValueError):
                Probe(self.work, backend, kwin_service=flag)
            with self.assertRaises(ValueError):
                validate(data, backend, 42, kwin_service=flag)
        with self.assertRaises(ValueError):
            validate(data, "kde", 42)
        with self.assertRaises(ValueError):
            validate(evidence("kde"), "kde", 42, kwin_service=True)

    def test_kwin_exact_generation_across_all_joins(self):
        # Even mutually consistent joins cannot establish the initial H or the stride.
        for first, stride in ((1, 51), (3, 51), (2, 1), (2, 50), (2, 52)):
            data = evidence("kde", kwin_service=True)
            for section in ("transactions", "intents", "attempts", "dispatches"):
                for row in data[section]:
                    if row["seq"]:
                        row["seq"] = first + (row["seq"] - 2) // 51 * stride
            with self.subTest(first=first, stride=stride), self.assertRaises(ValueError):
                validate(data, "kde", 42, kwin_service=True)

    def test_kwin_invalid_evidence(self):
        for count in (None, True, 50.0, -1, 49, 51):
            data = evidence("kde", kwin_service=True)
            attempt = data["attempts"][-1]
            if count is None:
                del attempt["release_prunes"]
            else:
                attempt["release_prunes"] = count
            with self.subTest(count=count), self.assertRaises(ValueError):
                validate(data, "kde", 42, kwin_service=True)
        for section, index, fields in (
            (None, None, dict(snapshots=True, continuity_faults=False, unexpected_packets=1,
                              invalid=True, hellos=1, cancellations=0)),
            ("transactions", 205, dict(ingress_us=True, origin="ipc", plan=204)),
            ("attempts", 0, dict(release_prunes=49, admission="accepted", seq=1)),
            ("attempts", -1, dict(verdict="deadline", worker="unfinished")),
            ("dispatches", 0, dict(bridge_gen=True, dispatched=1, current=False, epoch=1,
                                   hides=49, shows=1, plan=206, ordinal=207, seq=103,
                                   status="blocked_wal", return_us=20500000-1)),
            ("dispatches", 1, dict(bridge_gen=2, dispatched=False, shows=49, unhides=49,
                                   hides=1, status="ok", return_us=20700000)),
            ("dispatches", -1, dict(status="unfinished", return_us=None)),
        ):
            for key, value in fields.items():
                data = evidence("kde", kwin_service=True)
                row = data[section][index] if section else data
                row[key] = value
                with self.subTest(section=section, key=key), self.assertRaises(ValueError):
                    validate(data, "kde", 42, kwin_service=True)
        for section in ("transactions", "intents", "attempts", "dispatches"):
            data = evidence("kde", kwin_service=True)
            rows = data[section]
            rows[-1] = rows[-2]
            with self.assertRaises(ValueError):
                validate(data, "kde", 42, kwin_service=True)
            rows.pop()
            with self.assertRaises(ValueError):
                validate(data, "kde", 42, kwin_service=True)

    def test_kwin_bounded_failure(self):
        probe = Probe(self.work, "kde", kwin_service=True)
        data = evidence("kde", kwin_service=True)
        data.update(continuity_faults=4, snapshots=2)
        data["dispatches"][0].update(status="blocked_wal", dispatched=False, return_us=None)
        data["dispatches"][1].update(status="private", title="private", dispatched="private")
        data["dispatches"].extend([data["dispatches"][-1]] * 60)
        data["overflow"]["dispatches"] = 4
        probe.path.write_text(json.dumps(data))
        probe.path.chmod(0o600)
        with redirect_stderr(io.StringIO()) as err, self.assertRaises(RuntimeError):
            probe.finish(42)
        raw = Path(err.getvalue().split()[-1]).read_text()
        self.assertNotIn("private", raw + err.getvalue())
        report = json.loads(raw)
        self.assertEqual(report["scores"], {})
        self.assertEqual(report["continuity_faults"], 4)
        self.assertEqual(report["attempts"][-1]["release_prunes"], 50)
        self.assertEqual(report["snapshots"], 2)
        self.assertEqual(report["overflow"]["dispatches"], 4)
        self.assertEqual(len(report["dispatches"]), 256)
        self.assertEqual(report["dispatches"][0], data["dispatches"][0])
        self.assertEqual(report["dispatches"][2], data["dispatches"][2])
        self.assertEqual(len(report["ingress"]), 200)

    def test_kwin_directional_rank_and_native_failure(self):
        self.check_directional_rank_and_native_failure("kde", kwin_service=True)

    def test_gnome_chords_directional_rank_and_native_failure(self):
        self.check_directional_rank_and_native_failure("gnome", gnome_chords=True)

    def check_directional_rank_and_native_failure(self, backend, **mode):
        probe = Probe(self.work, backend, **mode)
        # Test exact n=100 nearest-rank p95 (95th smallest = 6th largest) for both directions independently.
        for target, offset in ((2, 0), (1, 1)):
            data = evidence(backend, **mode)
            # Indices for this direction: offset, offset+2, ..., offset+198 (100 entries).
            # Set 5 entries (ranks 96..100) to 16_000 and vary the 6th (rank 95) at 15_999 vs 16_000.
            for slot in range(5):
                idx = offset + 2 * slot
                tx_i = 205 + idx
                data["dispatches"][idx]["return_us"] = tx_i * 100_000 + 16_000
            idx95 = offset + 10
            tx95 = 205 + idx95
            for boundary in (15_999, 16_000):
                data["dispatches"][idx95]["return_us"] = tx95 * 100_000 + boundary
                probe.path.write_text(json.dumps(data))
                probe.path.chmod(0o600)
                with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
                    if boundary == 15_999:
                        probe.finish(42)
                        self.assertIn(
                            f"{backend} hotkey to={target} dispatch {{'n': 100, 'p95_us': 15999, 'max_us': 16000, 'misses': 5}}",
                            out.getvalue(),
                        )
                    else:
                        with self.assertRaises(RuntimeError):
                            probe.finish(42)
                        self.assertEqual(out.getvalue(), "")
                        path = Path(err.getvalue().split()[-1])
                        self.addCleanup(path.unlink)
                        report = json.loads(path.read_text())
                        self.assertEqual(len(report["dispatches"]), 200)
                        self.assertEqual(len(report["ingress"]), 200)

        # Hotkey Brain and WAL strict gates (n=100, rank 99 = 2nd largest).
        for section, limit in (("transactions", 500_000), ("attempts", 200_000)):
            data = evidence(backend, **mode)
            rows = data[section][205::2] if section == "transactions" else data[section][102:]
            rows[-1]["ns"] = limit + 1
            for duration in (limit - 1, limit):
                rows[-2]["ns"] = duration
                probe.path.write_text(json.dumps(data))
                probe.path.chmod(0o600)
                with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
                    if duration < limit:
                        probe.finish(42)
                    else:
                        with self.assertRaises(RuntimeError):
                            probe.finish(42)
                        self.assertEqual(out.getvalue(), "")
                        path = Path(err.getvalue().split()[-1])
                        self.addCleanup(path.unlink)

        # Native fixture failure keeps dispatch unscored without masking the fixture error.
        probe.path.write_text(json.dumps(evidence(backend, **mode)))
        probe.path.chmod(0o600)
        with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
            with self.assertRaisesRegex(RuntimeError, "native"):
                try:
                    raise RuntimeError("native")
                finally:
                    probe.finish(42)
        self.assertEqual(out.getvalue(), "")
        self.assertNotIn("p95_us", err.getvalue())
        path = Path(err.getvalue().split()[-1])
        self.addCleanup(path.unlink)
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        report = json.loads(path.read_text())
        self.assertEqual(report["hellos" if backend == "gnome" else "snapshots"], 1)
        self.assertEqual(report["cancellations" if backend == "gnome" else "continuity_faults"], 0)
        self.assertEqual(report["unexpected_packets"], 0)
        self.assertIs(report["invalid"], False)
        self.assertEqual(len(report["dispatches"]), 200)
        self.assertEqual(len(report["ingress"]), 200)

    def test_gnome_chords_failure_preserves_bounded_sanitized_diagnostics(self):
        probe = Probe(self.work, "gnome", gnome_chords=True)
        data = evidence("gnome", gnome_chords=True)
        data.update(hellos=2, cancellations=1, unexpected_packets=3, invalid=True)
        data["overflow"]["dispatches"] = 4
        data["dispatches"][0].update(
            status="blocked_wal", return_us=None, admit_called=True, admit_ok=False,
            accepted=False, current=False, title="private-window",
        )
        data["dispatches"][1].update(
            status="private_content", return_us="secret", admit_called="yes",
            epoch=0, shows=50, unhides=49,
        )
        data["dispatches"][2].update(status="superseded", return_us=12_345_678, current=False)
        # Pad dispatches past capacity (256) to verify bounded truncation.
        data["dispatches"].extend([dict(data["dispatches"][-1])] * 60)
        data["transactions"][-2]["ingress_us"] = "private-ingress"
        data["transactions"][1]["origin"] = "private-origin"
        probe.path.write_text(json.dumps(data))
        probe.path.chmod(0o600)

        with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
            with self.assertRaises(RuntimeError):
                probe.finish(42)
        self.assertEqual(out.getvalue(), "")
        path = Path(err.getvalue().split()[-1])
        self.addCleanup(path.unlink)
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        raw = path.read_text()
        for secret in ("private-window", "private-content", "secret", "private-ingress", "private-origin"):
            self.assertNotIn(secret, err.getvalue() + raw)

        report = json.loads(raw)
        self.assertEqual(report["hellos"], 2)
        self.assertEqual(report["cancellations"], 1)
        self.assertEqual(report["unexpected_packets"], 3)
        self.assertIs(report["invalid"], True)
        self.assertEqual(report["overflow"]["dispatches"], 4)
        self.assertEqual(report["counts"]["dispatches"], 260)
        self.assertEqual(len(report["dispatches"]), 256)
        self.assertEqual(report["dispatches"][0], dict(
            ordinal=206, plan=205, seq=103, epoch=7, shows=0, unhides=0, hides=50,
            admit_called=True, admit_ok=False, accepted=False, current=False,
            status="blocked_wal", return_us=None,
        ))
        self.assertNotIn("status", report["dispatches"][1])
        self.assertNotIn("return_us", report["dispatches"][1])
        self.assertNotIn("admit_called", report["dispatches"][1])
        self.assertEqual(report["dispatches"][1]["epoch"], 0)
        self.assertEqual(report["dispatches"][1]["unhides"], 49)
        self.assertEqual(report["dispatches"][2]["status"], "superseded")
        self.assertEqual(report["dispatches"][2]["return_us"], 12_345_678)
        self.assertIs(report["dispatches"][2]["current"], False)
        self.assertEqual(len(report["ingress"]), 199)
        self.assertEqual(report["ingress"][-1], dict(ordinal=405, plan=404, seq=202, ingress_us=40400000))

        # Empty dispatches on early failure still preserves v2 diagnostics without scoring.
        early = evidence("gnome", gnome_chords=True)
        early.update(restored=False, handoff=False, hellos=0, dispatches=[],
                     transactions=early["transactions"][:5], intents=early["intents"][:2],
                     attempts=early["attempts"][:2])
        probe.path.write_text(json.dumps(early))
        probe.path.chmod(0o600)
        with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
            with self.assertRaises(RuntimeError):
                probe.finish(42)
        self.assertEqual(out.getvalue(), "")
        early_path = Path(err.getvalue().split()[-1])
        self.addCleanup(early_path.unlink)
        early_report = json.loads(early_path.read_text())
        self.assertEqual(early_report["version"], 2)
        self.assertIs(early_report["restored"], False)
        self.assertIs(early_report["handoff"], False)
        self.assertEqual(early_report["hellos"], 0)
        self.assertEqual(early_report["dispatches"], [])
        self.assertEqual(early_report["ingress"], [])
        self.assertEqual(early_report["counts"],
                         dict(transactions=5, intents=2, attempts=2, dispatches=0))
