"""Private Linux loaded probes: validate the entire TDD §12.2 run before scoring."""

from collections import defaultdict
import json
import os
import stat
import sys
import tempfile


CAPACITY = {"transactions": 1024, "intents": 2048, "attempts": 2048}
CAPACITY_V2 = {**CAPACITY, "dispatches": 256}
LIMIT = {"brain": 500_000, "wal": 200_000}
MAX_BYTES = 2 << 20
DISPATCH_STATUS = ("ok", "unfinished", "no_hello", "restore_only", "superseded",
                   "minimize_failed", "blocked_wal", "rejected", "admit_failed",
                   "partial", "mixed", "filtered", "admit_missing", "clock_error")
OUTCOMES = {
    "worker": ("ok", "write_error", "prepare_error", "cancelled", "unfinished"),
    "verdict": ("ack", "write_error", "join_error", "deadline", "superseded",
                "stage_a_rejected", "unfinished"),
    "admission": ("accepted", "dispatched", "rejected", "superseded", "blocked", "unfinished"),
}


class Invalid(ValueError):
    """Only trusted diagnostics may be rendered."""


def require(condition, reason):
    if not condition:
        raise Invalid(reason)


def unique(fields):
    result = dict(fields)
    require(len(result) == len(fields), "duplicate JSON field")
    return result


def number(value):
    require(type(value) is int and 0 <= value < 2**64, "invalid unsigned integer")
    return value


def read_export(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        require(info.st_mode == stat.S_IFREG | 0o600 and info.st_uid == os.getuid()
                and info.st_nlink == 1 and 0 < info.st_size <= MAX_BYTES, "unsafe export")
        raw = stream.read(MAX_BYTES + 1)
        require(len(raw) == info.st_size, "inconsistent export size")
    try:
        return json.loads(raw.decode(), object_pairs_hook=unique)
    except (ValueError, RecursionError):
        raise Invalid("invalid timing JSON") from None


def check_mode(backend, gnome_chords, kwin_service):
    require(backend in ("x11", "gnome", "kde"), "unknown backend")
    require(type(gnome_chords) is bool and (not gnome_chords or backend == "gnome"),
            "gnome chords require gnome backend")
    require(type(kwin_service) is bool and (not kwin_service or backend == "kde"),
            "kwin service requires kde backend")


def schedule(backend, gnome_chords=False, kwin_service=False):
    # origin, target, expected hides, expected shows, scored
    yield "ipc", 1, 0, 0, False
    if backend == "x11":
        yield "ipc", 2, 25, 0, False
        yield "ipc", 1, 25, 25, False
        for origin in ("ipc", "hotkey"):
            for _ in range(200):
                yield origin, 2, 25, 25, True
                yield origin, 1, 25, 25, True
    else:
        for pair in range(102):
            yield "ipc", 2, 50, 0, pair >= 2
            yield "ipc", 1, 0, 50, pair >= 2
        if gnome_chords or kwin_service:
            for _ in range(100):
                yield "hotkey", 2, 50, 0, True
                yield "hotkey", 1, 0, 50, True


def validate(data, backend, pid, gnome_chords=False, kwin_service=False):
    check_mode(backend, gnome_chords, kwin_service)
    v2 = gnome_chords or kwin_service
    capacities = CAPACITY_V2 if v2 else CAPACITY
    header = dict(version=2 if v2 else 1, backend=backend, pid=pid,
                  restored=True, handoff=True, capacities=capacities,
                  overflow=dict.fromkeys(capacities, 0), suspended=0, resumed=0)
    if gnome_chords:
        header.update(hellos=1, cancellations=0, unexpected_packets=0, invalid=False)
    if kwin_service:
        header.update(snapshots=1, continuity_faults=0, unexpected_packets=0, invalid=False)
    require(isinstance(data, dict) and all(key in data for key in capacities),
            "wrong run, restoration, handoff, bounds or exclusions")
    arrays = {key: data[key] for key in capacities}
    # JSON equality distinguishes true, 1 and 1.0, including in nested counters.
    actual = {k: v for k, v in data.items() if k not in arrays}
    require(json.dumps(actual, sort_keys=True) == json.dumps(header, sort_keys=True),
            "wrong run, restoration, handoff, bounds or exclusions")
    expected = list(schedule(backend, gnome_chords, kwin_service))
    writes = sum(bool(row[2]) for row in expected)
    counts = [("transactions", len(expected)), ("intents", writes), ("attempts", writes)]
    if v2:
        counts.append(("dispatches", sum(row[0] == "hotkey" for row in expected)))
    for key, count in counts:
        require(type(arrays[key]) is list and len(arrays[key]) == count, f"wrong {key} count")

    samples = defaultdict(list)
    admission = "accepted" if backend == "gnome" else "dispatched"
    last_plan = last_seq = index = dispatch_index = 0
    expected_epoch = None
    last_return = None
    for ordinal, (origin, target, hides, shows, scored) in enumerate(expected, 1):
        tx = arrays["transactions"][ordinal - 1]
        require(isinstance(tx, dict), f"invalid transaction at ordinal {ordinal}")
        plan, seq, ns = (number(tx.get(k)) for k in ("plan", "seq", "ns"))
        kind = "hide" if hides else "show" if shows else "none"
        if ordinal == 1:
            require(plan == seq == 0, "unexpected setup packet")
        else:
            require(plan > last_plan and (seq > last_seq if hides else seq == last_seq),
                    f"invalid packet identity at transaction {ordinal}")
            if kwin_service and hides:
                # Initial snapshot, then one hide and 50 confirmed releases per pair.
                require(seq == 2 + index * 51, f"invalid hide generation at transaction {ordinal}")
        last_plan, last_seq = plan, seq
        ingress = number(tx.get("ingress_us")) if origin == "hotkey" else None
        check_row(tx, "transaction", ordinal=ordinal, origin=origin, target=target,
                  **({"ingress_us": ingress} if ingress is not None else {}),
                  outcome="ok", kind=kind, plan=plan, seq=seq, hides=hides, shows=shows, ns=ns)
        if scored:
            samples[origin, target, "brain"].append(ns)
        if hides:
            intent = arrays["intents"][index]
            attempt = arrays["attempts"][index]
            check_row(intent, "intent", plan=plan, seq=seq, hides=hides, disposition="submitted")
            require(isinstance(attempt, dict), f"invalid attempt at plan {plan}")
            duration = number(attempt.get("ns"))
            index += 1
            returns = {}
            if kwin_service:
                returns["release_prunes"] = 50
            if backend == "x11":
                show = number(attempt.get("show_us")) if shows else None
                hide = number(attempt.get("hide_us"))
                returns = dict(show_us=show, hide_us=hide, invalid=False)
                require(not shows or show <= hide, f"reversed dispatch at plan {plan}")
                if ingress is not None:
                    require(ingress <= show, f"reversed ingress at plan {plan}")
                    samples[origin, target, "first_show"].append(show - ingress)
                    samples[origin, target, "final_hide"].append(hide - ingress)
            check_row(attempt, "attempt", ordinal=index, plan=plan, seq=seq, worker="ok",
                      ns=duration, verdict="ack", admission=admission, **returns)
            if scored:
                samples[origin, target, "wal"].append(duration)
        if v2 and origin == "hotkey":
            dispatch = arrays["dispatches"][dispatch_index]
            dispatch_index += 1
            require(isinstance(dispatch, dict), f"invalid dispatch at plan {plan}")
            if kwin_service:
                proof = dict(bridge_gen=1, dispatched=True, status="returned")
            else:
                epoch = number(dispatch.get("epoch"))
                require(epoch > 0, f"invalid epoch at plan {plan}")
                if expected_epoch is None:
                    expected_epoch = epoch
                else:
                    require(epoch == expected_epoch, f"epoch changed at plan {plan}")
                proof = dict(epoch=expected_epoch, admit_called=True, admit_ok=True,
                             accepted=True, status="ok")
            ret = number(dispatch.get("return_us"))
            require(last_return is None or last_return < ingress, f"overlapping hotkeys at plan {plan}")
            require(ingress <= ret, f"reversed dispatch at plan {plan}")
            last_return = ret
            check_row(dispatch, "dispatch", ordinal=ordinal, plan=plan, seq=seq,
                      shows=shows, unhides=shows, hides=hides, current=True, return_us=ret, **proof)
            samples[origin, target, "dispatch"].append(ret - ingress)
    return samples


def check_row(row, label, **expected):
    require(isinstance(row, dict) and row == expected
            and all(type(row[k]) is type(v) for k, v in expected.items()),
            f"invalid {label} at plan {expected['plan']}")


def summary(values, limit):
    rank = (99 * len(values) + 99) // 100
    return dict(n=len(values), p99_ns=sorted(values)[rank - 1], max_ns=max(values),
                misses=sum(v >= limit for v in values))


def dispatch_summary(values):
    rank = (95 * len(values) + 99) // 100
    return dict(n=len(values), p95_us=sorted(values)[rank - 1], max_us=max(values),
                misses=sum(v >= 16_000 for v in values))


def save_failure(data, reason, scores):
    # Even a rejected or superseded write can have a successful physical duration.
    v2 = type(data.get("version")) is int and data["version"] == 2 and data["backend"] in ("gnome", "kde")
    kde = data["backend"] == "kde"
    capacities = CAPACITY_V2 if v2 else CAPACITY
    attempts = []
    if isinstance(data.get("attempts"), list):
        for row in data["attempts"][:CAPACITY["attempts"]]:
            if isinstance(row, dict):
                safe = {k: row[k] for k in ("ordinal", "plan", "seq", "ns", "show_us", "hide_us",
                                            "release_prunes")
                        if type(row.get(k)) is int and 0 <= row[k] < 2**64}
                safe.update({k: row[k] for k, choices in OUTCOMES.items() if row.get(k) in choices})
                if type(row.get("invalid")) is bool:
                    safe["invalid"] = row["invalid"]
                attempts.append(safe)
    report = dict(backend=data["backend"], pid=data["pid"], reason=reason,
                  scores=scores, attempts=attempts)
    if v2:
        report["version"] = 2
    if (data["backend"] == "x11" or v2) and isinstance(data.get("transactions"), list):
        fields = ("ordinal", "plan", "seq", "ingress_us")
        report["ingress"] = [
            {k: tx[k] for k in fields}
            for tx in data["transactions"][:CAPACITY["transactions"]]
            if isinstance(tx, dict) and all(type(tx.get(k)) is int and 0 <= tx[k] < 2**64
                                            for k in fields)
        ]
    if v2 and isinstance(data.get("dispatches"), list):
        dispatches = []
        generation = "bridge_gen" if kde else "epoch"
        flags = ("dispatched", "current") if kde else ("admit_called", "admit_ok", "accepted", "current")
        for row in data["dispatches"][:CAPACITY_V2["dispatches"]]:
            if isinstance(row, dict):
                safe = {k: row[k] for k in ("ordinal", "plan", "seq", generation,
                                            "shows", "unhides", "hides", "return_us")
                        if type(row.get(k)) is int and 0 <= row[k] < 2**64}
                if "return_us" in row and row["return_us"] is None:
                    safe["return_us"] = None
                for k in flags:
                    if type(row.get(k)) is bool:
                        safe[k] = row[k]
                status = row.get("status")
                if status in DISPATCH_STATUS or (kde and status == "returned"):
                    safe["status"] = status
                dispatches.append(safe)
        report["dispatches"] = dispatches
    top_keys = ("restored", "handoff", "suspended", "resumed")
    if v2:
        top_keys += ("snapshots", "continuity_faults") if kde else ("hellos", "cancellations")
        top_keys += ("unexpected_packets", "invalid")
    for key in top_keys:
        expected = bool if key in ("restored", "handoff", "invalid") else int
        if type(data.get(key)) is expected and 0 <= data[key] < 2**64:
            report[key] = data[key]
    report["counts"] = {k: len(data[k]) for k in capacities if isinstance(data.get(k), list)}
    overflow = data.get("overflow")
    if isinstance(overflow, dict):
        report["overflow"] = {k: overflow[k] for k in capacities
                              if type(overflow.get(k)) is int and 0 <= overflow[k] < 2**64}
    directory = os.environ.get("AEROGRID_DIAGNOSTICS") or "/diagnostics"
    if not os.path.isdir(directory):
        directory = None
    with tempfile.NamedTemporaryFile("w", prefix="ag-wal-", suffix=".json",
                                     dir=directory, delete=False) as out:
        json.dump(report, out)
        print("Unscored WAL diagnostics:", out.name, file=sys.stderr)


class Probe:
    def __init__(self, work, backend, gnome_chords=False, kwin_service=False):
        check_mode(backend, gnome_chords, kwin_service)
        self.backend = backend
        self.gnome_chords = gnome_chords
        self.kwin_service = kwin_service
        self.path = work.resolve() / "loaded-timings.json"
        info = self.path.parent.stat()
        require(info.st_uid == os.getuid() and not info.st_mode & 0o077
                and not os.path.lexists(self.path), "expected fresh private fixture")
        self.env = dict(AEROGRID_LOADED_TIMINGS=str(self.path),
                        AEROGRID_X11_WAL_TIMINGS="0", AEROGRID_GNOME_WAL_TIMINGS="0")
        if gnome_chords:
            self.env["AEROGRID_GNOME_CHORD_TIMINGS"] = "1"
        if kwin_service:
            self.env["AEROGRID_KWIN_SERVICE_TIMINGS"] = "1"

    def finish(self, pid):
        """Called in finally after shutdown. Never mask an existing fixture failure."""
        failed = sys.exc_info()[0] is not None
        scores = {}
        current = None
        reason = "fixture failed" if failed else None
        expected_version = 2 if self.gnome_chords or self.kwin_service else 1
        try:
            data = read_export(self.path)
            require(isinstance(data, dict) and data.get("backend") == self.backend
                    and number(data.get("version")) == expected_version
                    and number(data.get("pid")) == pid,
                    "foreign timing export")
            current = data
            samples = validate(data, self.backend, pid, gnome_chords=self.gnome_chords,
                               kwin_service=self.kwin_service)
            misses = []
            for (origin, target, metric), values in samples.items():
                if metric in ("first_show", "final_hide", "dispatch"):
                    if failed:
                        continue
                    stats = dispatch_summary(values)
                    missed = metric in ("first_show", "dispatch") and stats["p95_us"] >= 16_000
                else:
                    stats = summary(values, LIMIT[metric])
                    missed = stats["p99_ns"] >= LIMIT[metric]
                scores[f"{origin} to={target} {metric}"] = stats
                if missed:
                    misses.append((origin, target, metric))
            require(not misses, f"loaded budget failures: {misses}")
        except (ValueError, KeyError, TypeError, AttributeError, OSError, RecursionError) as error:
            reason = str(error) if isinstance(error, Invalid) else type(error).__name__
        if reason:
            print(f"{self.backend} invalid loaded run: {reason}", file=sys.stderr)
        for label, stats in scores.items():
            print(self.backend, label, stats, file=sys.stderr if reason else sys.stdout, flush=True)
        if reason and current is not None:
            try:
                save_failure(current, reason, scores)
            except OSError:
                print("WAL diagnostics unavailable", file=sys.stderr)
        if reason and not failed:
            raise RuntimeError("loaded timing gate failed")
