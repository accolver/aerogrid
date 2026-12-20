"""Private Linux loaded probes: validate the entire TDD §12.2 run before scoring."""

from collections import defaultdict
import json
import os
import stat
import sys
import tempfile


CAPACITY = {"transactions": 1024, "intents": 2048, "attempts": 2048}
LIMIT = {"brain": 500_000, "wal": 200_000}
MAX_BYTES = 2 << 20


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


def schedule(x11):
    # origin, target, expected hides, expected shows, scored
    yield "ipc", 1, 0, 0, False
    if x11:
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


def validate(data, backend, pid):
    require(backend in ("x11", "gnome", "kde"), "unknown backend")
    header = dict(version=1, backend=backend, pid=pid, restored=True, handoff=True,
                  capacities=CAPACITY, overflow=dict.fromkeys(CAPACITY, 0), suspended=0, resumed=0)
    arrays = {key: data[key] for key in CAPACITY}
    # JSON equality distinguishes true, 1 and 1.0, including in nested counters.
    actual = {k: v for k, v in data.items() if k not in arrays}
    require(json.dumps(actual, sort_keys=True) == json.dumps(header, sort_keys=True),
            "wrong run, restoration, handoff, bounds or exclusions")
    expected = list(schedule(backend == "x11"))
    writes = sum(bool(row[2]) for row in expected)
    for key, count in (("transactions", len(expected)), ("intents", writes), ("attempts", writes)):
        require(type(arrays[key]) is list and len(arrays[key]) == count, f"wrong {key} count")

    samples = defaultdict(list)
    admission = "accepted" if backend == "gnome" else "dispatched"
    last_plan = last_seq = index = 0
    for ordinal, (origin, target, hides, shows, scored) in enumerate(expected, 1):
        tx = arrays["transactions"][ordinal - 1]
        plan, seq, ns = (number(tx[k]) for k in ("plan", "seq", "ns"))
        kind = "hide" if hides else "show" if shows else "none"
        if ordinal == 1:
            require(plan == seq == 0, "unexpected setup packet")
        else:
            require(plan > last_plan and (seq > last_seq if hides else seq == last_seq),
                    f"invalid packet identity at transaction {ordinal}")
        last_plan, last_seq = plan, seq
        check_row(tx, "transaction", ordinal=ordinal, origin=origin, target=target,
                  outcome="ok", kind=kind, plan=plan, seq=seq, hides=hides, shows=shows, ns=ns)
        if scored:
            samples[origin, target, "brain"].append(ns)
        if hides:
            intent = arrays["intents"][index]
            attempt = arrays["attempts"][index]
            check_row(intent, "intent", plan=plan, seq=seq, hides=hides, disposition="submitted")
            duration = number(attempt["ns"])
            index += 1
            check_row(attempt, "attempt", ordinal=index, plan=plan, seq=seq, worker="ok",
                      ns=duration, verdict="ack", admission=admission)
            if scored:
                samples[origin, target, "wal"].append(duration)
    return samples


def check_row(row, label, **expected):
    require(row == expected and all(type(row[k]) is type(v) for k, v in expected.items()),
            f"invalid {label} at plan {expected['plan']}")


def summary(values, limit):
    rank = (99 * len(values) + 99) // 100
    return dict(n=len(values), p99_ns=sorted(values)[rank - 1], max_ns=max(values),
                misses=sum(v >= limit for v in values))


class Probe:
    def __init__(self, work, backend):
        self.backend = backend
        self.path = work.resolve() / "loaded-timings.json"
        info = self.path.parent.stat()
        require(info.st_uid == os.getuid() and not info.st_mode & 0o077
                and not os.path.lexists(self.path), "expected fresh private fixture")
        self.env = dict(AEROGRID_LOADED_TIMINGS=str(self.path),
                        AEROGRID_X11_WAL_TIMINGS="0", AEROGRID_GNOME_WAL_TIMINGS="0")

    def finish(self, pid):
        """Called in finally after shutdown. Never mask an existing fixture failure."""
        failed = sys.exc_info()[0] is not None
        physical = []
        reason = None
        try:
            data = read_export(self.path)
            if isinstance(data, dict) and isinstance(data.get("attempts"), list):
                physical = [a["ns"] for a in data["attempts"][:CAPACITY["attempts"]]
                            if isinstance(a, dict) and a.get("worker") == "ok"
                            and type(a.get("ns")) is int and 0 <= a["ns"] < 2**64]
            samples = validate(data, self.backend, pid)
            misses = []
            for (origin, target, metric), values in samples.items():
                stats = summary(values, LIMIT[metric])
                print(self.backend, origin, f"to={target}", metric, stats, flush=True)
                if stats["p99_ns"] >= LIMIT[metric]:
                    misses.append((origin, target, metric))
            require(not misses, f"p99 budget failures: {misses}")
        except (ValueError, KeyError, TypeError, AttributeError, OSError) as error:
            reason = str(error) if isinstance(error, Invalid) else type(error).__name__
            print(f"{self.backend} invalid loaded run: {reason}", file=sys.stderr)
        if failed or reason:
            # Keep late/rejected physical successes too, outside the disposable HOME.
            try:
                with tempfile.NamedTemporaryFile("w", prefix="ag-wal-", suffix=".json",
                                                 delete=False) as out:
                    json.dump(dict(backend=self.backend, pid=pid, physical_ns=physical), out)
                    print("Unscored WAL diagnostics:", out.name, file=sys.stderr)
            except OSError:
                print("WAL diagnostics unavailable", file=sys.stderr)
        if reason and not failed:
            raise RuntimeError("loaded timing gate failed")
