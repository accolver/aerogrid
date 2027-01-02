"""Black-box, single-display L5 test shared by GNOME, KWin and Aqua."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time


def wait(label, probe, processes, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for process in processes:
            if process.poll() is not None:
                raise RuntimeError(f"{process.args[0]} exited with {process.returncode}")
        try:
            result = probe()
            if result:
                print(f"PASS: {label}", flush=True)
                return result
        except (FileNotFoundError, json.JSONDecodeError, subprocess.CalledProcessError):
            pass  # Waiting for the first report, socket, or committed journal.
        time.sleep(0.1)
    raise TimeoutError(label)


def close(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def near(a, b):
    return len(a) == len(b) and all(abs(x - y) <= 1 for x, y in zip(a, b))


def at_corner(frame, area, position, title_bar):
    x, y, width, height = area
    if not 0 < title_bar <= height:
        return False
    bottom = y + height - title_bar
    anchors = ([x - frame[2] + 1, bottom], [x + width - 1, bottom])
    return position and any(
        [position["x"], position["y"]] == anchor and near(frame[:2], anchor)
        for anchor in anchors
    )


def tiled(windows, area):
    """The two actual frames must partition the work area minus configured gaps."""
    x, y, w, h = area
    frames = sorted(window["frame"] for window in windows)
    if any(window["minimized"] for window in windows):
        return False
    left, right = frames
    return (
        near(left, [x + 8, y + 8, (w - 24) / 2, h - 16])
        and near(right, [x + 8 + left[2] + 8, y + 8, (w - 24) / 2, h - 16])
        and right[0] - left[0] - left[2] == 8
    )


def fixture_snapshot(data, fixture_pid, gesture):
    windows = [w for w in data["windows"] if w["pid"] == fixture_pid]
    valid = len(windows) == 2 and len({w["id"] for w in windows}) == 2
    if gesture:
        from gnome_gestures import record_probe
        record_probe(gesture, data, valid)
    if not valid:
        return None
    data["windows"] = sorted(windows, key=lambda w: w["id"])
    return data


def diagnostic_rect(value):
    if (isinstance(value, list) and len(value) == 4
            and all(type(n) is int and abs(n) < 2**53 for n in value)):
        return value
    return None


def adoption_trace(data, native, bridge):
    """Validate the private Qt heartbeat independently of the re-hide ring."""
    def counter(value):
        if type(value) is not int or not 0 <= value < 2**53:
            raise ValueError
        return value

    result = {k: counter(data[k]) for k in (
        "observerSeq", "flushedUs", "order", "bridgeOrder", "dropped", "errors", "flushErrors")}
    events = data["events"]
    if (not isinstance(events, list) or len(events) > 64
            or len(events) + result["dropped"] != result["order"]):
        raise ValueError
    result["events"] = []
    previous = 0
    for order, row in enumerate(events, result["dropped"] + 1):
        kind = row["kind"]
        if kind not in ("created", "destroyed", "target", "geometry", "readback",
                        "focus", "focus-notify", "focus-attempt"):
            raise ValueError
        event = {k: counter(row[k]) for k in ("order", "us", "stream")}
        if event["order"] != order or not previous <= event["us"] <= result["flushedUs"]:
            raise ValueError
        previous = event["us"]
        event["kind"] = kind
        if not kind.startswith("focus") or "id" in row:
            event["id"] = counter(row["id"])
        if kind in ("created", "target", "geometry", "readback"):
            event["rect"] = diagnostic_rect(row["rect"])
            if event["rect"] is None:
                raise ValueError
            if kind in ("target", "readback"):
                event["tx"] = counter(row["tx"])
        elif kind in ("focus", "focus-attempt"):
            event["focus"] = counter(row["focus"])
        result["events"].append(event)
    result["sameSample"] = isinstance(native, dict) and native.get("seq") == result["observerSeq"]
    result["bridgeAligned"] = isinstance(bridge, dict) and bridge["order"] == result["bridgeOrder"]
    return result


def rehide_trace(work):
    """Freeze the last observer flush without trusting arbitrary JSON fields."""
    numbers = {"us", "stream", "depth", "id", "pending", "tx", "focus", "wal", "order", "count"}
    flags = {"locked", "refresh", "minimized", "owned", "unhide", "reconnect", "active"}
    kinds = {"hello", "close", "notify", "warning", "runtime", "restore",
             "hidden-attempt", "frame-attempt", "focus-notify", "focus-attempt", "activation-attempt"}
    kinds.update(op + suffix for op in ("hide", "show", "focus", "disable")
                 for suffix in ("", "-result", "-error"))

    def event(row):
        if not isinstance(row, dict) or row.get("kind") not in kinds:
            raise ValueError
        result = {"kind": row["kind"]}
        for key, value in row.items():
            if key in numbers and type(value) is int and 0 <= value < 2**53:
                result[key] = value
            if key in flags and type(value) is bool:
                result[key] = value
        if row.get("warning") in ("collision", "timeout", "other"):
            result["warning"] = row["warning"]
        return result

    try:
        with (work / "rehide-live.json").open("rb") as source:
            raw = source.read(65537)
        if len(raw) > 65536:
            return "oversized"
        trace = json.loads(raw)
        if not isinstance(trace, dict) or not isinstance(trace["events"], list) or len(trace["events"]) > 96:
            raise ValueError
        frozen = {"events": [event(row) for row in trace["events"]]}
        for key in ("observerSeq", "flushedUs", "order", "streams", "dropped", "errors"):
            if type(trace[key]) is not int or not 0 <= trace[key] < 2**53:
                raise ValueError
            frozen[key] = trace[key]
        frozen["locked"] = trace.get("locked") is True
        for key in ("reconnect", "disable", "close", "warning"):
            if key in trace:
                frozen[key] = event(trace[key])
        return frozen
    except FileNotFoundError:
        return "missing"
    except (KeyError, TypeError, ValueError, OSError, RecursionError):
        return "unreadable"


def gnome_wal_lines(text):
    """Accept only complete daemon timing snapshots, never general debug output."""
    if len(text) > 4096:
        return []
    lines = text.strip("\n").split("\n")
    if len(lines) > 6:
        return []
    number = r"[0-9]{1,20}"
    stamp = rf"(?:None|Some\({number}\))"

    def result(values):
        return rf"(?:None|Some\(\({number}, (?:{values})\)\))"

    writer = result('"ok"|"cancelled"|"prepare_error"|"write_error"')
    verdict = result('"ack"|"superseded"|"write_error"|"join_error"|"deadline"')
    # Linux debug builds add opening. Require a single format across the snapshot.
    debug = " opening=" in lines[0]
    stages = ("queue", "locked", "dir_ready", "encoded")
    if debug:
        stages += ("opening",)
    stages += ("opened", "write_done", "closed", "rename")
    scheduler = re.compile(
        rf"complete pre_ns=({number}) post_ns=({number}) bracket_ns=({number}) "
        rf"(?:schedstat=unavailable|cpu_ns={number} rq_ns={number} slices={number}) "
        rf"(?:switches=unavailable|voluntary={number} involuntary={number})"
    )
    publication = " ".join(rf"{key}=(?:None|Some\(({number})\))" for key in stages)
    row = re.compile(
        rf"gnome_wal_us: plan={number} submitted_us=({number}) seq={number} {publication} "
        rf"renamed=(?:None|Some\(\(({number}), (?:true|false)\)\)) returned={writer} "
        rf"wait={stamp} verdict={verdict} hide_dispatch={stamp}"
    )
    previous = None
    for line in lines:
        timing, separator, sample = line.partition(" open_sched=")
        match = row.fullmatch(timing)
        if not match:
            return []
        start = int(match[1])
        if (previous is None and start != 0) or (previous is not None and start < previous):
            return []
        # A concurrent snapshot can end at any stage. Wait and verdict run independently.
        offsets = match.groups()[1:]
        for earlier, later in zip(offsets, offsets[1:]):
            if later is not None and (earlier is None or int(later) < int(earlier)):
                return []
        if separator:
            if not debug or offsets[stages.index("encoded")] is None:
                return []
            stamps = dict(zip(stages, offsets))
            if sample == "incomplete":
                if stamps["write_done"] is not None or " returned=None " not in timing:
                    return []
            else:
                report = scheduler.fullmatch(sample)
                if not report or stamps["opening"] is None:
                    return []
                pre, post, bracket = map(int, report.groups())
                duration = bracket - pre - post
                if duration < 0:
                    return []
                if stamps["opened"] is not None:
                    # The two offsets are independently truncated to microseconds.
                    elapsed = int(stamps["opened"]) - int(stamps["opening"])
                    if abs(duration - elapsed * 1000) >= 1000:
                        return []
        previous = start
    return lines


def verify_collision(rows, visible_seq, delayed):
    if not rows or gnome_wal_lines("\n".join(rows)) != rows:
        raise RuntimeError("malformed GNOME WAL collision snapshot")

    def attempt(seq):
        matches = [line for line in rows if f" seq={seq} " in line]
        if len(matches) != 1:
            raise RuntimeError(f"expected one GNOME WAL attempt for sequence {seq}")
        return matches[0].partition(" open_sched=")[0]

    for seq in (visible_seq, visible_seq + 3):
        row = attempt(seq)
        if not (re.search(r"renamed=Some\(\([0-9]+, true\)\)", row)
                and '"ok")) wait=' in row and '"ack")) hide_dispatch=Some(' in row):
            raise RuntimeError(f"missing GNOME WAL authorization for hide {seq}")
    failed = attempt(visible_seq + 2)
    if not (re.search(r'encoded=Some\([0-9]+\) (?:opening=Some\([0-9]+\) )?opened=None write_done=None closed=None '
                      r'rename=None renamed=None returned=Some\(', failed)
            and '"write_error")) wait=' in failed
            and failed.endswith('"write_error")) hide_dispatch=None')):
        raise RuntimeError("missing GNOME WAL collision timing evidence")
    if delayed:
        late = attempt(visible_seq - 1)
        rename = re.search(r"renamed=Some\(\(([0-9]+), true\)\)", late)
        deadline = re.search(r'verdict=Some\(\(([0-9]+), "deadline"\)\) hide_dispatch=None$', late)
        if not (rename and deadline and int(rename[1]) > int(deadline[1]) and '"ok")) wait=' in late):
            raise RuntimeError("expected late publication without hide after initial WAL timeout")


def hide_decisions(rows):
    if not isinstance(rows, list) or len(rows) > 8:
        return []
    if rows == ["gnome_hide: busy"]:
        return rows
    number = r"([0-9]{1,20})"
    pattern = re.compile(
        rf"gnome_hide: plan={number} seq={number} epoch=(?:None|Some\({number}\)) "
        r"hides=([1-9][0-9]{0,19}) decision=(pending|no_hello|shutdown|superseded|"
        r"minimize_failed|stage_a_rejected|stage_a_superseded|submitted)"
    )
    for row in rows:
        match = isinstance(row, str) and pattern.fullmatch(row)
        if not match or any(int(n) >= 2**64 for n in match.groups()[:-1] if n is not None):
            return []
        if match[5] != "pending" and (match[3] is None) != (match[5] == "no_hello"):
            return []
    return rows


def wal_evidence(rows):
    if rows == ["gnome_wal_us: busy"]:
        return rows
    if not isinstance(rows, list) or len(rows) > 6 or not all(isinstance(row, str) for row in rows):
        return []
    return gnome_wal_lines("\n".join(rows))


def gnome_snapshot(text):
    """Keep the two independent histories separate, including before the first write."""
    if len(text) > 6144:
        return [], []
    timings, decisions = [], []
    for line in text.strip("\n").split("\n"):
        if line.startswith("gnome_wal_us: ") and not decisions:
            timings.append(line)
        elif line.startswith("gnome_hide: "):
            decisions.append(line)
        else:
            return [], []
    return wal_evidence(timings), hide_decisions(decisions)


def gnome_wal_snapshot(cli):
    from wayland_failure import inspect

    try:
        return gnome_snapshot(inspect(cli, "debug-windows"))
    except (ValueError, OSError, subprocess.SubprocessError):
        return [], []


def save_gnome_failure(work, cli, fixture_pid, daemon_pid, checkpoints, gesture=None,
                       *, timings=False, last_mid_show=None, wal=None):
    """Capture independent evidence before closing the fixture and pruning the WAL."""

    from wayland_failure import checkpoint_summary, logical_summary

    pids = fixture_pid if isinstance(fixture_pid, set) else {fixture_pid}

    def sample(name, read):
        try:
            with (work / name).open("rb") as stream:
                raw = stream.read(65537)
            if len(raw) > 65536:
                return "oversize"
            return read(json.loads(raw))
        except FileNotFoundError:
            return "missing"
        except (KeyError, TypeError, ValueError, OSError, RecursionError, OverflowError):
            return "unreadable"

    def native(data):
        result = {
            "seq": int(data["seq"]),
            "windows": [
                {"id": int(w["id"]), "frame": list(map(int, w["frame"])),
                 **({"changes": int(w["changes"])} if "changes" in w else {}),
                 **({"flags": [v if isinstance(v, bool) else None for v in w["flags"][:5]]}
                    if "flags" in w else {}),
                 "minimized": w["minimized"] is True, "focused": w["focused"] is True}
                for w in data["windows"] if w["pid"] in pids
            ],
        }
        if area := diagnostic_rect(data.get("area")):
            result["area"] = area
        if cut := data.get("midShow"):
            result["midShow"] = {
                key: value for key, value in cut.items()
                if key in ("id", "hide", "show", "connected", "disconnected", "armed",
                           "armedUs", "firedUs", "timerRestored", "timerFailed",
                           "shownUs", "nowUs", "offlineUs", "restores", "cleanDisconnect",
                           "streams", "stream", "firstStream", "firstHide", "hides", "disabled",
                           "visibleHello", "withheld", "arms", "fires", "enables", "fresh",
                           "hellos", "stateChanges")
                and (value is None or isinstance(value, int))
            }
            result["midShow"]["owned"] = [int(i) for i in cut["owned"][:2]]
        if "input" in data:
            from gnome_gestures import input_summary
            result["input"] = input_summary(data["input"])
        return result

    def journal(data):
        return {
            "wal_seq": int(data["wal_seq"]),
            "same_daemon": daemon_pid is not None and data["daemon_pid"] == daemon_pid,
            "total_entries": len(data["entries"]),
            "entries": [
                {"handle": int(e["handle"]), "wayland_minimize": e["hide_method"] == "WaylandMinimize"}
                for e in data["entries"] if e["pid"] in pids
            ],
        }

    def capture():
        result = {"native": sample("frames.json", native), "journal": sample(wal or "recovery.json", journal)}
        if os.getenv("AEROGRID_GNOME_WAL_COLLISION") == "1":
            result["warning"] = sample("wal-warning.json", lambda data: {
                "seq": int(data["seq"]),
                "collision": None if data["collision"] is None else int(data["collision"]),
                "timeout": None if data.get("timeout") is None else int(data["timeout"]),
            })
        return result

    def publish():
        tmp = work / "failure.json.tmp"
        tmp.write_text(json.dumps(evidence, allow_nan=False))
        tmp.replace(work / "failure.json")

    # Even a read-only CLI request can trigger a new layout transaction. Keep
    # the failing observation separate and never use the queries as a probe.
    evidence = checkpoint_summary(checkpoints)
    if gesture:
        evidence["gesture"] = gesture
    evidence.update(capture())
    evidence["bridge"] = rehide_trace(work)
    if os.getenv("AEROGRID_TOOLKIT") == "qt" and os.getenv("AEROGRID_GNOME_TRACE") != "0":
        evidence["adoption"] = sample("adoption-live.json", lambda data:
                                      adoption_trace(data, evidence["native"], evidence["bridge"]))
    if last_mid_show is not None:
        evidence["last_mid_show"] = native(last_mid_show)
    publish()
    if daemon_pid is None:
        return
    if timings:
        evidence["wal_timings"], evidence["hide_decisions"] = gnome_wal_snapshot(cli)
        publish()

    logical_summary(evidence, cli, fixture_pid)
    evidence["after_queries"] = capture()
    publish()


def build_config(*, chords=False):
    config = """config-version = 2
persistent-workspaces = ['1', '2']
default-root-container-orientation = 'horizontal'
[gaps]
inner.horizontal = 8
inner.vertical = 8
outer.left = 8
outer.right = 8
outer.top = 8
outer.bottom = 8
"""
    if chords:
        config += """[mode.main.binding]
alt-2 = 'workspace 2'
alt-1 = 'workspace 1'
"""
    return config


def build_daemon_env(base_env, *, timings, probe=None, chords=False, kwin_service=False, kwin_wal=False):
    env = {k: v for k, v in base_env.items() if not k.startswith("AEROGRID_")}
    env["AEROGRID_GNOME_WAL_TIMINGS"] = "1" if timings else "0"
    env["AEROGRID_X11_WAL_TIMINGS"] = "0"
    if kwin_wal:
        if timings or probe is not None or chords or kwin_service:
            raise RuntimeError("KWin WAL timings conflict with loaded or GNOME timings")
        env["AEROGRID_KWIN_WAL_TIMINGS"] = "1"
    if base_env.get("AEROGRID_GNOME_OPEN_SCHED") == "1":
        if not timings or probe is not None:
            raise RuntimeError("GNOME open sampling requires a traced debug session")
        env["AEROGRID_GNOME_OPEN_SCHED"] = "1"
    if probe is not None:
        env.update(probe.env)
        if kwin_service:
            if (chords or "AEROGRID_LOADED_TIMINGS" not in env
                    or env.get("AEROGRID_KWIN_SERVICE_TIMINGS") != "1"):
                raise RuntimeError("missing or conflicting KWin service timings")
        elif "AEROGRID_KWIN_SERVICE_TIMINGS" in env:
            raise RuntimeError("unexpected KWin service timings")
        if chords:
            if "AEROGRID_LOADED_TIMINGS" not in env or env.get("AEROGRID_GNOME_CHORD_TIMINGS") != "1":
                raise RuntimeError(
                    "measured GNOME chords require AEROGRID_LOADED_TIMINGS and AEROGRID_GNOME_CHORD_TIMINGS=1"
                )
        elif "AEROGRID_GNOME_CHORD_TIMINGS" in env:
            raise RuntimeError("unexpected AEROGRID_GNOME_CHORD_TIMINGS outside GNOME chords")
    return env


def run(work, daemon, cli, fixture_cmd):
    mac = sys.platform == "darwin"
    raw_service = os.getenv("AEROGRID_KWIN_LOADED_SERVICE", "0")
    if raw_service not in ("0", "1"):
        raise RuntimeError("AEROGRID_KWIN_LOADED_SERVICE must be 0 or 1")
    kwin_service = raw_service == "1"
    if mac and os.environ.get("AEROGRID_DISPOSABLE_AQUA") != "1":
        raise RuntimeError("requires a dedicated disposable Aqua login")
    kde = not mac and os.environ.get("XDG_CURRENT_DESKTOP") == "KDE"
    soak = None if mac else os.environ.get("AEROGRID_WAYLAND_SOAK_SECONDS")
    raw_wal = os.getenv("AEROGRID_KWIN_WAL_TIMINGS", "0")
    if raw_wal not in ("0", "1"):
        raise RuntimeError("AEROGRID_KWIN_WAL_TIMINGS must be 0 or 1")
    kwin_wal = raw_wal == "1"
    if kwin_wal and (not kde or not re.fullmatch("[1-9][0-9]{0,4}", soak or "") or int(soak) > 86400
                     or fixture_cmd != ["/usr/bin/python3", "tests/e2e/linux-wayland/fixture.py"]
                     or any(os.getenv("AEROGRID_" + key, "0") != "0" for key in (
                         "BUDGETS", "MEASURE_LOADED", "KWIN_LOADED_SERVICE", "GNOME_LOADED_CHORDS",
                         "KWIN_RELOAD", "BLOCKED_RELOAD", "KWIN_MID_SHOW", "KWIN_REPLACEMENT"))):
        raise RuntimeError("KWin WAL timings require the private KDE soak alone")
    if kwin_service and (not kde or os.getenv("AEROGRID_BUDGETS") != "loaded"
                         or "AEROGRID_KWIN_DELTA" in os.environ
                         or any(os.getenv("AEROGRID_KWIN_" + key, "0") != "0"
                                for key in ("REVERSE", "DRAW", "OCCUPIED", "REPLACEMENT", "MID_SHOW"))
                         or fixture_cmd != ["/usr/bin/python3", "tests/e2e/linux-wayland/fixture.py"]):
        raise RuntimeError("KWin service requires the private KDE loaded GTK runner")
    existing = kde and os.environ.get("AEROGRID_KWIN_EXISTING") == "1"
    mid_show = kde and os.environ.get("AEROGRID_KWIN_MID_SHOW") in (
        "before", "live", "partial", "partial-before", "no-receipt")
    if not mac and (not work.match("/tmp/aerogrid-test.*/run")
                    or Path(os.environ["XDG_CONFIG_HOME"]) != work.parent / "config"
                    or os.environ.get("GSETTINGS_BACKEND") != "keyfile"
                    or os.environ.get("WAYLAND_DISPLAY") != "aerogrid-test"):
        raise RuntimeError("bridge lifecycle requires the private compositor runner")
    outputs = None
    priority = kde and os.environ.get("AEROGRID_KWIN_PRIORITY") == "1"
    occupied_kde = kde and os.environ.get("AEROGRID_KWIN_OCCUPIED") in ("1", "equal")
    delta_probe = occupied_kde and "AEROGRID_KWIN_DELTA" in os.environ
    if occupied_kde:
        from kwin_occupied import configure, run_occupied
        configure(work, True)
    if priority:
        from kwin_priority import doctor, verify
        doctor(work, "output.Virtual-1.scale.2", "output.Virtual-1.priority.1",
               "output.Virtual-0.priority.2")
    mixed = os.environ.get("AEROGRID_MIXED")
    if not mac and not kde and mixed in ("1", "occupied", "pending"):
        from mutter import VirtualOutputs
        outputs = VirtualOutputs(int(os.environ["AEROGRID_SHELL_PID"]))
        outputs.configure(False)
    wal = work / "recovery.json"
    open_sched = os.getenv("AEROGRID_GNOME_OPEN_SCHED") == "1"
    if os.getenv("AEROGRID_GNOME_STATE_WAL") == "1":
        state = work.parent / "state"
        if (not open_sched or mac or kde or os.getenv("AEROGRID_TOOLKIT") != "qt"
                or os.getenv("XDG_STATE_HOME") != str(state) or state.resolve() != state
                or state.stat().st_dev != work.stat().st_dev):
            raise RuntimeError("expected the private Qt state directory on the runtime filesystem")
        wal = state / "aerogrid" / "recovery.json"
    report = work / "frames.json"
    socket = os.environ["AEROGRID_SOCKET"]
    cfg = work / "aerogrid.toml"

    def query(*args):
        return subprocess.check_output(
            [cli, *args], text=True, timeout=6, stderr=subprocess.STDOUT
        ).strip()

    args = [daemon, "--config-path", cfg, "--socket", socket, "--wal-path", wal]
    args += ["--backend", "macos", "--no-ax-prompt"] if mac else ["--backend", "kde" if kde else "gnome"]
    children = []
    manager = None
    fixture = None
    checkpoints = {}
    gesture = {}
    last_rehide_probe = None
    soak_failure = {}
    last_mid_show = None
    budget = os.environ.get("AEROGRID_BUDGETS") if not mac else None
    raw_chords = os.environ.get("AEROGRID_GNOME_LOADED_CHORDS", "0")
    if raw_chords not in ("", "0", "1"):
        raise RuntimeError("AEROGRID_GNOME_LOADED_CHORDS must be 0 or 1")
    raw_measure = os.environ.get("AEROGRID_MEASURE_LOADED", "0")
    if raw_measure not in ("", "0", "1"):
        raise RuntimeError("AEROGRID_MEASURE_LOADED must be 0 or 1")
    chords = raw_chords == "1"
    if chords and (mac or kde or budget != "loaded"):
        raise RuntimeError("AEROGRID_GNOME_LOADED_CHORDS=1 requires the private GNOME loaded runner")
    shell_pid = None
    pinned_actions = None
    if chords:
        from wayland_budgets import verify_chords_free, verify_private_gnome_session, wait_chords_registered
        shell_pid = int(os.environ["AEROGRID_SHELL_PID"])
        verify_private_gnome_session(work, shell_pid)
    service = None
    if kwin_service:
        from kwin_service import Service
        service = Service(work)
    shortcut = kde and os.environ.get("AEROGRID_KWIN_SHORTCUT") == "1"
    config = build_config(chords=chords or kwin_service)
    if shortcut:
        from kwin_shortcut import private_owner
        wait("private virtual KWin owns KGlobalAccel", lambda: private_owner(work), [])
        config += "[mode.main.binding]\nctrl-alt-shift-9 = 'workspace 2'\n"
        config += """[mode.service.binding]
esc = 'mode main'
f = ['layout floating tiling', 'mode main']
[os.linux.kde]
modal-overlay = true
"""
    cfg.write_text(config)
    instrument = not mac and raw_measure == "1"
    if instrument and (budget != "loaded" or os.getenv("AEROGRID_GNOME_TRACE") != "0"):
        raise RuntimeError("loaded timings require the untraced loaded compositor runner")
    probe = None
    timings = (not mac and not kde and budget in (None, "0")
               and os.getenv("AEROGRID_GNOME_TRACE") != "0")
    inject = not mac and not kde and os.getenv("AEROGRID_GNOME_WAL_COLLISION") == "1"
    delayed = inject and os.getenv("AEROGRID_GNOME_WAL_DELAY") == "1"
    try:
        if budget in ("loaded", "loaded-live"):
            from wayland_budgets import adopt, launch, measure
            if budget == "loaded":
                clients, identities = launch(work, fixture_cmd, children, kde, wait, service=service)
        if chords:
            verify_chords_free(work, shell_pid)
        if service:
            service.free()
        if delta_probe:
            from kwin_delta import start_panel, traced_fixture
            start_panel(work, children, wait)
        if mac:
            from macos.launch import AquaDaemon
            manager = AquaDaemon(args, work)
        elif mid_show and os.environ["AEROGRID_KWIN_MID_SHOW"] in ("before", "partial-before"):
            manager = subprocess.Popen(args, env=dict(os.environ, LD_PRELOAD=str(work / "kwin-prune.so"),
                                                      AG_TEST_WAL=str(wal)))
        elif not kde and os.getenv("AEROGRID_GNOME_PRUNE") == "1":
            manager = subprocess.Popen(args, env=dict(
                os.environ, LD_PRELOAD=str(work.parent / "prune.so"), AG_TEST_WAL=str(wal),
                AG_TEST_ARM=str(work / "prune.arm"), AG_TEST_CUT=str(work / "prune.cut")))
        elif os.getenv("AEROGRID_BLOCKED_RELOAD") == "1" and os.getenv("AEROGRID_LOCK_PROBE"):
            # Run the real daemon entrypoint in its test binary. The normal
            # successor below still uses the uninstrumented executable.
            manager = subprocess.Popen(
                [os.environ["AEROGRID_LOCK_PROBE"], "--exact", "--ignored", "--nocapture",
                 "runtime_lock_test::blocked_reload_daemon"],
                env=dict(os.environ, AEROGRID_LOCK_PROBE_ARGS=json.dumps(list(map(str, args[1:])))),
            )
        else:
            if instrument:
                from loaded_timings import Probe
                probe = (Probe(work, "kde", kwin_service=True) if service
                         else Probe(work, "gnome", gnome_chords=True) if chords
                         else Probe(work, "kde" if kde else "gnome"))
            env = build_daemon_env(os.environ, timings=timings, probe=probe, chords=chords,
                                   kwin_service=kwin_service, kwin_wal=kwin_wal)
            if inject:
                env["LD_PRELOAD"] = str(work.parent / "collision.so")
                env["AEROGRID_GNOME_WAL_DELAY"] = "1" if delayed else "0"
            manager = subprocess.Popen(args, env=env)
        children.append(manager)

        def connected():
            names = query("list-monitors", "--format", "%{monitor-name}").splitlines()
            if priority or occupied_kde:
                return names == ["Virtual-0", "Virtual-1"]
            return len(names) == 1 and names[0] != "Wayland Display"

        def snapshot():
            nonlocal last_mid_show
            if kde:
                lines = (work / "shell.log").read_text(errors="replace").splitlines()
                for line in lines:
                    if "aerogrid/contents/ui/main.qml:" in line and "Error:" in line:
                        raise RuntimeError(f"KWin bridge exception: {line}")
                data = json.loads(next(line.split("AG-FRAMES:", 1)[1] for line in reversed(lines)
                                       if "AG-FRAMES:" in line))
            else:
                data = json.loads(report.read_text())
                if not mac and os.getenv("AEROGRID_MID_SHOW") == "1":
                    last_mid_show = data
            result = fixture_snapshot(data, fixture.pid, gesture)
            if kde and result:
                checkpoints["last_pair_seq"] = result["seq"]
            return result

        if existing:
            fixture = subprocess.Popen(fixture_cmd)
            children.append(fixture)
            initial = wait("both windows mapped before loading KWin bridge", snapshot, children)
            config = Path(os.environ["XDG_CONFIG_HOME"]) / "kwinrc"
            settings = config.read_text()
            if "aerogridEnabled=false" not in settings or tiled(initial["windows"], initial["area"]):
                raise RuntimeError("expected an inactive KWin bridge")
            config.write_text(settings.replace("aerogridEnabled=false", "aerogridEnabled=true"))
            subprocess.run(["gdbus", "call", "--session", "--dest", "org.kde.KWin",
                            "--object-path", "/KWin", "--method", "org.kde.KWin.reconfigure"],
                           check=True, timeout=5)

        wait("two KWin displays" if priority or occupied_kde else "real single display", connected, children, 30)
        if service:
            deadline = time.monotonic() + 5
            wait("both KWin service actions registered", service.registered, children, 5)
            if time.monotonic() > deadline:
                raise TimeoutError("KWin shortcut registration")
        if chords:
            pinned_actions = wait_chords_registered(work, shell_pid, children, wait)
        if chords or service:
            for target in ("2", "1"):
                if query("config", "--get", f"mode.main.binding.alt-{target}") != f"workspace {target}":
                    raise RuntimeError(f"unexpected live Alt+{target} binding")
        if mac and query("list-windows", "--all", "--count") != "0":
            raise RuntimeError("expected an empty disposable Aqua login")
        if query("list-modes", "--current") != "main" or query("config", "--config-path") != str(cfg):
            raise RuntimeError("unexpected active mode or config path")
        query("workspace", "1")
        if budget in ("loaded", "loaded-live"):
            if budget == "loaded-live":
                clients, identities = launch(work, fixture_cmd, children, kde, wait)
            before = adopt(work, identities, children, query, kde, wait, chords=pinned_actions, service=service)
            measure(work, manager, clients, cli, query, before, kde, checkpoints,
                    chords=pinned_actions, shell_pid=shell_pid, service=service)
            return
        if not existing:
            fixture = (traced_fixture(work, children, fixture_cmd) if delta_probe
                       else subprocess.Popen(fixture_cmd))
            children.append(fixture)

        def adopted():
            data = snapshot()
            if not data or not tiled(data["windows"], data["area"]):
                return None
            if priority:
                rows = query("list-windows", "--monitor", "all", "--pid", str(fixture.pid),
                             "--format", "%{window-id-native}|%{window-title}|%{workspace}|%{monitor-name}").splitlines()
                if len(rows) != 2:
                    return None
                parsed = [row.split("|", 3) for row in rows]
                workspaces = {ws for _, _, ws, _ in parsed}
                monitors = {mon for _, _, _, mon in parsed}
                if len(workspaces) != 1 or monitors != {"Virtual-0"}:
                    return None
                data["workspace"] = next(iter(workspaces))
                ids = {label: int(handle) for handle, label, _, _ in parsed}
            else:
                rows = query("list-windows", "--workspace", "1", "--pid", str(fixture.pid),
                             "--format", "%{window-id-native}|%{window-title}").splitlines()
                if len(rows) != 2:
                    return None
                ids = {label: int(handle) for handle, label in (row.split("|", 1) for row in rows)}
            for window in data["windows"]:
                # KWin's native UUID is mapped to an opaque integer by the backend.
                window["handle"] = ids.get(window["title"]) if kde else window["id"]
            if len(set(ids.values())) != 2 or len(ids) != 2:
                return None
            return data if {w["handle"] for w in data["windows"]} == set(ids.values()) else None

        before = wait("two native IDs adopted and tiled with 8px gaps", adopted, children)
        checkpoints["before_seq"] = before["seq"]
        if not mac and not kde and os.environ.get("AEROGRID_GESTURES") == "1":
            from gnome_gestures import gestures
            gestures(work, before, snapshot, query, children, wait, set_bridge, gesture)
            return
        refresh = not mac and not kde and os.environ.get("AEROGRID_MINIMIZE_REFRESH") == "1"
        if refresh:
            first, second = before["windows"]

            def request(action, value):
                path = work / "request"
                path.write_text(str(first["id"]))
                path.rename(work / action)
                marker = f'AG-DROP-MINIMIZE:{first["id"]}:{value}'
                wait(marker, lambda: marker in (work / "shell.log").read_text(errors="replace"), children)

            def expanded():
                data = snapshot()
                if not data or not data["windows"][0]["minimized"]:
                    return False
                peer = data["windows"][1]
                x, y, w, h = data["area"]
                return (peer["id"] == second["id"] and not peer["minimized"]
                        and near(peer["frame"], [x + 8, y + 8, w - 16, h - 16]))

            request("minimize", "true")
            wait("peer fills released tile after lost minimize", expanded, children)
            request("unminimize", "false")
            before = wait("two tiles after lost unminimize", adopted, children)
        original = {w["id"]: w["frame"] for w in before["windows"]}
        if existing and set(original) != {w["id"] for w in initial["windows"]}:
            raise RuntimeError("the bridge did not adopt the original KWin UUIDs")
        handles = {w["id"]: w["handle"] for w in before["windows"]}
        flags = {w["id"]: w.get("flags") for w in before["windows"]}
        if kde and sorted(flags.values()) != [[False, False, False], [False, False, True]]:
            raise RuntimeError(f"unexpected initial KWin flags: {flags}")
        (work / "before.json").write_text(json.dumps(before))
        if soak:
            from wayland_soak import endure
            endure(work, manager, children, fixture_cmd, query, cli, before, kde, checkpoints, int(soak),
                   soak_failure=soak_failure if kwin_wal else None)
            return
        if not mac and not kde and os.getenv("AEROGRID_MID_SHOW") == "1":
            from gnome_mid_show import interrupt
            return interrupt(before, manager, fixture, wal, snapshot, query, wait, children, set_bridge)
        if priority:
            return verify(work, adopted, query, wait, children, handles)
        if occupied_kde:
            return run_occupied(work, before, snapshot, query, wait, children, manager, wal, fixture.pid)
        if budget == "1":
            from wayland_budgets import measure
            measure(work, manager, [fixture], cli, query, before, kde, checkpoints)
            return
        if kde and os.environ.get("AEROGRID_KWIN_REPLACEMENT") == "1":
            from kwin_replacement import interrupt
            interrupt(before, manager, fixture, wal, snapshot, query, wait, children)
            return
        if mid_show:
            from kwin_mid_show import interrupt
            interrupt(before, manager, fixture, wal, snapshot, query, wait, children)
            return
        if shortcut:
            # A modal ACK requires actual QWindow and key-item focus. Exercise
            # re-entry, then let the shortcut scenario verify restored grabs.
            for _ in range(2):
                try:
                    query("mode", "service")
                except subprocess.CalledProcessError as exc:
                    raise RuntimeError(exc.output) from exc
                wait("KWin service popup focused",
                     lambda: query("list-modes", "--current") == "service", children)
                if query("list-windows", "--all", "--count") != "2":
                    raise RuntimeError("KWin service popup changed managed window count")
                query("mode", "main")
                wait("KWin main mode restored",
                     lambda: query("list-modes", "--current") == "main", children)
        events = work / "subscribe.jsonl"
        with events.open("w") as out:
            topics = ["focused-workspace-changed"]
            if shortcut:
                topics.append("binding-triggered")
            subscriber = subprocess.Popen([cli, "subscribe", *topics], stdout=out)
        children.append(subscriber)

        def observed(name, offset=0):
            return any(json.loads(line).get("workspace") == name
                       for line in events.read_bytes()[offset:].splitlines())

        wait("initial workspace event", lambda: observed("1"), children)
        if not mac:
            def focused(data):
                if not data:
                    return None
                active = [w for w in data["windows"] if w["focused"]]
                if len(active) != 1:
                    return None
                native = query("list-windows", "--focused", "--format", "%{window-id-native}")
                return active[0]["id"] if str(handles[active[0]["id"]]) == native else None

            previous = None

            def stable_focus():
                nonlocal previous
                data = snapshot()
                current = focused(data)
                if current and previous and previous[0] == current and data["seq"] > previous[1]:
                    return current
                previous = (current, data["seq"]) if current else None
                return None

            current = wait("native and CLI focus agree", stable_focus, children)
            other, = original.keys() - {current}
            logical = query("list-windows", "--workspace", "1", "--pid", str(fixture.pid),
                            "--format", "%{window-id-native}|%{window-id}")
            ids = dict(row.split("|") for row in logical.splitlines())
            query("focus", "--window-id", ids[str(handles[other])])
            wait("native focus transferred to the other tile",
                 lambda: focused(snapshot()) == other, children)
            if outputs:
                print("Primary controls", original, "focused", other, flush=True)

                def stable_on_primary(count):
                    data = adopted()
                    rows = query("list-windows", "--all", "--format",
                                 "%{app-pid}|%{window-id-native}|%{workspace}|%{monitor-id}").splitlines()
                    expected = [f"{fixture.pid}|{handle}|1|1" for handle in handles.values()]
                    return (data and focused(data) == other
                            and len(data["outputs"]) == count
                            and {w["id"]: w["frame"] for w in data["windows"]} == original
                            and sorted(r for r in rows if r.startswith(f"{fixture.pid}|")) == sorted(expected))

                outputs.configure(True)
                wait("daemon sees two monitors", lambda: query("list-monitors", "--count") == "2", children)
                wait("two displays with original tiles", lambda: stable_on_primary(2), children)
                if mixed in ("occupied", "pending"):
                    from mutter import occupied
                    close(subscriber)
                    children.remove(subscriber)
                    return occupied(outputs, snapshot, query, wait, children, manager, wal,
                                    fixture, other, current, ids[str(handles[current])],
                                    pending=mixed == "pending")
                outputs.configure(False)
                wait("original tiles after disabling 2x output",
                     lambda: connected() and stable_on_primary(1), children)
        if mac and query("list-windows", "--all", "--count") != "2":
            raise RuntimeError("unexpected windows in disposable Aqua login")
        if kde:
            from kwin_reload import active, replace_script
            last_focus = wait("KWin native and CLI focus agree",
                              lambda: active(snapshot(), query, handles), children)
        if not shortcut:
            query("workspace", "2")
            wait("workspace change event", lambda: observed("2"), children)

        def hidden(after_seq=None):
            nonlocal last_rehide_probe
            data = snapshot()
            journal = json.loads(wal.read_text())
            if kde and after_seq is not None:
                # Retain the actual probe without another CLI, log or WAL read.
                last_rehide_probe = data, journal
            if not data or data["seq"] <= before["seq"] or journal["daemon_pid"] != manager.pid:
                return None
            if after_seq is not None and journal["wal_seq"] <= after_seq:
                return None
            entries = {e["handle"]: e for e in journal["entries"] if e["pid"] == fixture.pid}
            if len(journal["entries"]) != 2 or entries.keys() != set(handles.values()):
                return None
            for window in data["windows"]:
                entry = entries.get(handles.get(window["id"]))
                if not entry or entry["hide_method"] != ("CornerPark" if mac else "WaylandMinimize"):
                    return None
                if mac:
                    pos = entry["parked_corner_pos"]
                    if not at_corner(window["frame"], before["area"], pos, window["titleBar"]):
                        return None
                    if near(window["frame"], original[window["id"]]):
                        return None
                elif not window["minimized"] or (kde and window["flags"] != [True, True, True]):
                    return None
            if kde:
                data["wal_seq"] = journal["wal_seq"]
            return data

        if kde:
            replace_script(work, wait, children, snapshot, hidden, query, events,
                           before, last_focus, manager.pid, checkpoints, shortcut)
            if shortcut:
                from kwin_shortcut import crash_recovery
                close(subscriber)
                children.remove(subscriber)
                crash_recovery(work, manager, args, wait, children, connected, query, snapshot,
                               cli, before, adopted, fixture.pid)
                return
        parked = wait("journal and native hide evidence for both windows", hidden, children)
        checkpoints["first_hide_seq"] = parked["seq"]
        if not mac and not kde and os.getenv("AEROGRID_GNOME_RESTORE_FAILURE") == "1":
            close(subscriber)
            children.remove(subscriber)
            journal = wal.read_bytes()
            (work / "refuse").touch()
            manager.terminate()
            if manager.wait(timeout=6) != 0:
                raise RuntimeError("GNOME shutdown failed")
            children.remove(manager)
            if wal.read_bytes() != journal:
                raise RuntimeError("partial UDS restore changed the journal")
            wait("partial UDS reply and one outstanding native hide", lambda: (
                "AG-RESTORE:1:1" in (work / "shell.log").read_text(errors="replace")
                and (data := snapshot()) and sum(w["minimized"] for w in data["windows"]) == 1
            ), children)
            # Let the disconnect timer try and fail before allowing a D-Bus retry.
            wait("disconnect recovery attempted", lambda: (
                (work / "shell.log").read_text(errors="replace").count("AG-REFUSED") >= 2
            ), children, 7)
            recover = [*args, "--recover-only"]
            result = subprocess.run(recover, text=True, capture_output=True, timeout=6)
            if (not result.returncode or "1 owned hides unresolved" not in result.stderr
                    or wal.read_bytes() != journal):
                raise RuntimeError(f"D-Bus failure did not preserve WAL: {result}")
            # Only the D-Bus handler may lift the refusal; reconnect timers can re-arm.
            (work / "allow-retry").touch()
            result = subprocess.check_output(recover, text=True, timeout=6)
            if "restored 1 hidden windows" not in result or wal.exists():
                raise RuntimeError(f"D-Bus retry did not consume WAL: {result}")
            wait("D-Bus retry restores remaining native hide", lambda: (
                (data := snapshot()) and all(not w["minimized"] and near(w["frame"], original[w["id"]])
                                             for w in data["windows"])
            ), children)
            return
        if refresh:
            wait("same-stream refresh of owned hides",
                 lambda: "AG-REFRESH-HIDDEN" in (work / "shell.log").read_text(errors="replace"), children)
            query("workspace", "1")
            shown = wait("both owned hides return after refresh", adopted, children)
            # Sample once, without waiting for prune: that would change the race.
            journal = json.loads(wal.read_text())
            if (journal["daemon_pid"] != manager.pid or shown["seq"] <= parked["seq"]
                    or {w["id"] for w in shown["windows"]} != set(original)):
                raise RuntimeError("lost original GNOME clients or daemon across refresh")
            checkpoints.update(shown_seq=shown["seq"], after_wal_seq=journal["wal_seq"])
            query("workspace", "2")

            def refreshed_hide():
                data = hidden(after_seq=checkpoints["after_wal_seq"])
                return data if data and data["seq"] > shown["seq"] else None

            parked = wait("both tiles hidden again", refreshed_hide, children)
            query("enable", "off")
            wait("same-stream Hello during disable",
                 lambda: "AG-DISABLE-REFRESH" in (work / "shell.log").read_text(errors="replace"), children)

            def disabled_restored():
                data = snapshot()
                return (data and data["seq"] > parked["seq"] and len(data["windows"]) == 2
                        and all(not w["minimized"] and w["frame"] == original.get(w["id"])
                                for w in data["windows"])
                        and not json.loads(wal.read_text())["entries"])

            wait("disable refresh restores both frames and prunes WAL", disabled_restored, children)
            query("enable", "on")
            parked = wait("re-enable hides both tiles under fresh WAL", hidden, children)
            query("enable", "off")

            def inactive_replayed():
                for line in (work / "shell.log").read_text(errors="replace").splitlines():
                    if "AG-INACTIVE-REPLAY:" in line:
                        return int(line.split("AG-INACTIVE-REPLAY:")[1].split()[0]) < 3_000_000
                return False

            wait("inactive config replayed before disconnect timer", inactive_replayed, children)
            wait("fast reconnect restores owned tiles and prunes WAL", disabled_restored, children)
            query("enable", "on")
            parked = wait("re-hide after disabled reconnect", hidden, children)
            query("enable", "off")
            wait("visible Hello followed by both delayed Hidden replies",
                 lambda: "AG-VISIBLE-BEFORE-HIDDEN" in (work / "shell.log").read_text(errors="replace"), children)
            wait("delayed Hidden restores both tiles and prunes WAL", disabled_restored, children)
            query("enable", "on")
            parked = wait("re-hide after delayed acknowledgements", hidden, children)
        if not mac:
            def switch(name):
                offset = events.stat().st_size
                query("workspace", name)
                wait(f"new workspace {name} event", lambda: observed(name, offset), children)

            def visible(require_focus=True):
                data = snapshot()
                if not data or data["seq"] <= parked["seq"]:
                    return None
                if not all(not w["minimized"] and w.get("flags") == flags.get(w["id"])
                           and w["frame"] == original.get(w["id"]) for w in data["windows"]):
                    return None
                return data if not require_focus or focused(data) == other else None

            def rehidden():
                data = hidden(after_seq=visible_seq)
                return data if data and data["seq"] > shown["seq"] else None

            if not kde:
                if delayed:
                    def timeout_confirmed():
                        data = hidden()
                        warning = json.loads((work / "wal-warning.json").read_text())
                        return (data and warning["seq"] == data["seq"] and warning["timeout"] == "2"
                                and warning["collision"] is None
                                and json.loads(wal.read_text())["wal_seq"] == 3)

                    wait("initial WAL 2 timeout and native hide under WAL 3", timeout_confirmed, children)
                set_bridge(False, children)
                shown = wait("disable restores hidden frames", lambda: visible(False), children)
                visible_seq = json.loads(wal.read_text())["wal_seq"]
                if inject:
                    (work / "collision.arm").touch(exist_ok=False)
                checkpoints.update(shown_seq=shown["seq"], after_wal_seq=visible_seq)
                set_bridge(True, children)
                parked = wait("same daemon re-hides after bridge reload", rehidden, children)
                if inject:
                    # The panel update can lag native minimization. Require a newer
                    # observation of the failed write between the prune and retry.
                    def collision_confirmed():
                        data = rehidden()
                        if not data or data["seq"] <= parked["seq"]:
                            return None
                        warning = json.loads((work / "wal-warning.json").read_text())
                        if (warning.get("seq") != data["seq"] or warning.get("collision") != str(visible_seq + 2)
                                or warning["timeout"] is not None):
                            return None
                        return data if json.loads(wal.read_text())["wal_seq"] == visible_seq + 3 else None

                    parked = wait("GNOME WAL collision and fresh native re-hide without CLI probes",
                                  collision_confirmed, children)
                    reserved, = work.glob(f".recovery.json.tmp.{manager.pid}.*")
                    if reserved.read_bytes() != b"reserved" or (delayed and reserved.suffix != ".4"):
                        raise RuntimeError("missing or clobbered GNOME WAL collision reservation")
                    rows, _ = gnome_wal_snapshot(cli)
                    print("GNOME WAL collision and retry timings", *rows, sep="\n", flush=True)
                    verify_collision(rows, visible_seq, delayed)

            switch("1")
            shown = wait("same frames, flags and native focus after unhide", visible, children)

            def pruned():
                journal = json.loads(wal.read_text())
                if journal["daemon_pid"] == manager.pid and not journal["entries"]:
                    return journal["wal_seq"]
                return None

            visible_seq = wait("visible tiles pruned from journal", pruned, children)
            checkpoints.update(shown_seq=shown["seq"], after_wal_seq=visible_seq)
            switch("2")
            parked = wait("fresh journal and native re-hide", rehidden, children)
        (work / "hidden.json").write_text(json.dumps(parked))
        if open_sched:
            rows, _ = gnome_wal_snapshot(cli)
            if not rows or any(" open_sched=complete " not in row for row in rows):
                raise RuntimeError("missing or incomplete GNOME WAL open diagnostics")
            print("GNOME WAL open diagnostics", *rows, sep="\n", flush=True)
        if mac:
            subprocess.run(["pgrep", "-P", str(manager.pid), "-f", "/aerogrid-watchdog"],
                           check=True, timeout=3)
        close(subscriber)
        children.remove(subscriber)
        if not mac and os.getenv("AEROGRID_BLOCKED_RELOAD") == "1":
            import errno

            # Explicit reload only (the watcher defaults to off). A nonblocking
            # writer can connect only once the daemon has opened the read end.
            config = cfg.read_bytes()
            cfg.unlink()
            os.mkfifo(cfg, 0o600)
            reload_cli = subprocess.Popen([cli, "reload-config"])
            children.append(reload_cli)

            def open_writer():
                try:
                    return os.open(cfg, os.O_WRONLY | os.O_NONBLOCK)
                except OSError as error:
                    if error.errno != errno.ENXIO:
                        raise
                    return None

            writer = wait("daemon reading the reload FIFO", open_writer, children, 5)
            try:
                os.write(writer, b"config-version = 2\n")
                manager.terminate()
                children.remove(manager)
                children.remove(reload_cli)
                wait("native restoration during blocked reload", lambda: visible(False), children, 3)
                try:
                    status = manager.wait(timeout=3)
                except subprocess.TimeoutExpired as error:
                    os.write(writer, b"\n")
                    raise RuntimeError(f"reload still reading after restore; "
                                       f"journal={wal.exists()}, socket={Path(socket).exists()}") from error
                if status != 0:
                    raise RuntimeError("blocked reload changed shutdown status")
                if wal.exists() or Path(socket).exists():
                    raise RuntimeError("confirmed restore left a journal or IPC socket")
            finally:
                os.close(writer)
                close(reload_cli)
                close(manager)
            cfg.unlink()
            cfg.write_bytes(config)
            manager = subprocess.Popen(args)
            children.append(manager)
            wait("successor authenticated on the same socket", connected, children)
            successor = wait("successor owns both tiles", adopted, children)
            handles = {w["id"]: w["handle"] for w in successor["windows"]}
            if handles.keys() != original.keys():
                raise RuntimeError("successor did not adopt the same windows")
            query("workspace", "2")
            parked = wait("successor journal and native hide", hidden, children)
            # A new manager can enumerate the tiles in reverse order. Check
            # the same two frames and restore each ID to its own second hide.
            second = {w["id"]: w["frame"] for w in parked["windows"]}
            if second.keys() != original.keys() or sorted(second.values()) != sorted(original.values()):
                raise RuntimeError("successor changed the native tile geometry")
            original = second
            manager.terminate()
            if manager.wait(timeout=3) != 0:
                raise RuntimeError("normal successor shutdown failed")
            children.remove(manager)
            wait("successor restored both windows", lambda: visible(False), children, 3)
            if wal.exists() or Path(socket).exists():
                raise RuntimeError("successor cleanup failed")
            return
        if not mac and not kde and os.getenv("AEROGRID_GNOME_TRAY_QUIT") == "1":
            request = work / "tray-quit"
            deadline = time.monotonic() + 2.9
            request.touch(exist_ok=False)
            if manager.wait(timeout=deadline - time.monotonic()) != 0 or request.exists():
                raise RuntimeError("GNOME tray Quit did not stop the daemon cleanly")
            children.remove(manager)
            sock = Path(socket)
            if wal.exists() or sock.exists() or sock.with_name("aerogrid-gnome.sock").exists():
                raise RuntimeError("GNOME tray Quit left a journal or socket behind")
            # Require native restoration before the 3s disconnect fallback.
            wait("GNOME tray Quit restored both hidden tiles", lambda: visible(False), children,
                 deadline - time.monotonic())
            return

        def still_hidden():
            fresh = hidden()
            if not fresh:
                raise RuntimeError("windows no longer hidden before SIGKILL")
            return fresh["seq"] > parked["seq"]

        wait("fresh hidden observation immediately before SIGKILL", still_hidden, children, 2)
        if mac and manager.peer() != manager.pid:
            raise RuntimeError("server identity changed")
        manager.kill()
        if manager.wait(timeout=5) != -9:
            raise RuntimeError("daemon did not exit via SIGKILL")
        children.remove(manager)
        after_exit = wait("observer available after daemon exit", snapshot, children, 2)

        def restored():
            data = snapshot()
            return (data and data["seq"] > after_exit["seq"] and (not mac or not wal.exists())
                    and all(not w["minimized"] and w.get("flags") == flags.get(w["id"])
                            and near(w["frame"], original.get(w["id"], []))
                            for w in data["windows"]))

        wait("both original frames restored after SIGKILL", restored, children, 15 if mac else 7)
        if kde:
            from kwin_reload import check_unconfirmed_shutdown
            check_unconfirmed_shutdown(work, args, wal, query, wait, children)
        if outputs:
            outputs.configure(True)
            after_exit = wait("Mutter reports two logical displays", lambda: (
                data if (data := snapshot()) and len(data["outputs"]) == 2 else None), children)
            wait("same recovered frames after re-enabling 2x output", restored, children)
    except Exception:
        # The traced KWin soak uses only the sanitized failure projection below.
        if not kwin_wal and (soak or budget in ("1", "loaded", "loaded-live")):
            # Preserve evidence before fixture teardown prunes the journal.
            for name, source in (("checkpoints", None), ("journal", wal), ("native", report)):
                try:
                    dest = work / f"budget-{name}.json"
                    if source is None:
                        dest.write_text(json.dumps(checkpoints))
                    elif source.exists():
                        with source.open("rb") as stream:
                            raw = stream.read(65537)
                        dest.write_bytes(raw if len(raw) <= 65536 else b'"oversize"')
                except Exception as error:
                    print(f"Budget {name} capture unavailable:", type(error).__name__, file=sys.stderr)
        # Mid-show cuts retain shell.log and the WAL; don't issue diagnostic
        # CLI commands after the workspace return or daemon death.
        replacement = kde and os.environ.get("AEROGRID_KWIN_REPLACEMENT") == "1"
        if (not mac and not mid_show and not replacement
                and (fixture is not None or budget in ("loaded", "loaded-live"))):
            try:
                # Loaded runs only launch GTK clients and the daemon. Even a
                # partial pre-mapped launch can fail before the daemon starts.
                owners = fixture.pid if fixture else {c.pid for c in children if c is not manager}
                daemon_pid = manager.pid if manager else None
                if kde:
                    from kwin_failure import save_kwin_failure
                    save_kwin_failure(work, cli, owners, daemon_pid, checkpoints, last_rehide_probe,
                                      last_soak_native=soak_failure.get("native"))
                else:
                    save_gnome_failure(work, cli, owners, daemon_pid, checkpoints, gesture,
                                       last_mid_show=last_mid_show, timings=timings, wal=wal)
            except Exception as error:
                print("Failure capture unavailable:", type(error).__name__, file=sys.stderr)
        raise
    finally:
        try:
            for child in reversed(children):
                close(child)
        finally:
            if probe and manager:
                probe.finish(manager.pid)


def set_bridge(enabled, children):
    extensions = ["observer@aerogrid.test"]
    if enabled:
        extensions.append("aerogrid@aerogrid.io")
    subprocess.run(["gsettings", "set", "org.gnome.shell", "enabled-extensions",
                    str(extensions)], timeout=5, check=True)

    def exported():
        xml = subprocess.check_output([
            "gdbus", "introspect", "--session", "--dest", "org.gnome.Shell",
            "--object-path", "/org/aerogrid/GnomeBridge",
        ], text=True, timeout=5)
        return ("org.aerogrid.GnomeBridge" in xml) == enabled

    wait(f"GNOME bridge exported={enabled}", exported, children)


if __name__ == "__main__":
    run(Path(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4:])
