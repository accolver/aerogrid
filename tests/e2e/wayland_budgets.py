"""Opt-in release measurements inside the private Wayland runner."""

import json
import math
import os
from pathlib import Path
import re
import select
import stat
import subprocess
import time


PRIVATE_RUN_RE = re.compile(r"^/tmp/aerogrid-test\.[A-Za-z0-9]{8}/run$")
FORBIDDEN_CHORD_FLAGS = (
    "AEROGRID_MODAL",
    "AEROGRID_GESTURES",
    "AEROGRID_MIXED",
    "AEROGRID_MINIMIZE_REFRESH",
    "AEROGRID_KWIN_EXISTING",
    "AEROGRID_GNOME_WAL_COLLISION",
)


def _has_single_flag_pair(argv, flag, value):
    count = 0
    matches = 0
    for index, item in enumerate(argv):
        if item == flag:
            count += 1
            if index + 1 < len(argv) and argv[index + 1] == value:
                matches += 1
    return count == 1 and matches == 1


def _check_owner_dir(path):
    info = os.lstat(path)
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise RuntimeError(f"expected real directory at {path}")
    if info.st_uid != os.getuid() or (info.st_mode & 0o777) != 0o700:
        raise RuntimeError(f"expected owner-only 0700 directory at {path}")


def check_shell_owner(shell_pid, *, dbus_owner=None):
    if type(shell_pid) is not int or shell_pid <= 0:
        raise RuntimeError(f"invalid Shell PID: {shell_pid!r}")
    if dbus_owner is None:
        owner = subprocess.check_output(
            [
                "gdbus", "call", "--session",
                "--dest", "org.freedesktop.DBus",
                "--object-path", "/org/freedesktop/DBus",
                "--method", "org.freedesktop.DBus.GetConnectionUnixProcessID",
                "org.gnome.Shell",
            ],
            text=True,
            timeout=5,
            stderr=subprocess.STDOUT,
        ).strip()
    else:
        owner = dbus_owner()
    if owner != f"(uint32 {shell_pid},)":
        raise RuntimeError(f"Unexpected Shell owner: {owner}")


def verify_private_loaded_session(work, shell_pid, env, selector):
    work = Path(work)
    if work != work.resolve() or not PRIVATE_RUN_RE.fullmatch(str(work)):
        raise RuntimeError(f"expected canonical private runtime dir, got {work}")
    root = work.parent
    if root != root.resolve():
        raise RuntimeError(f"expected canonical private root, got {root}")
    _check_owner_dir(root)
    _check_owner_dir(work)

    if env.get(selector) != "1" or env.get("AEROGRID_BUDGETS") != "loaded":
        raise RuntimeError(f"expected {selector}=1 and AEROGRID_BUDGETS=loaded")
    if env.get("AEROGRID_MEASURE_LOADED", "0") not in ("", "0", "1"):
        raise RuntimeError("AEROGRID_MEASURE_LOADED must be 0 or 1")
    if env.get("AEROGRID_TOOLKIT", "gtk") != "gtk":
        raise RuntimeError("loaded shortcuts require the GTK fixture")
    if env.get("AEROGRID_KWIN_WAL_TIMINGS", "0") != "0":
        raise RuntimeError("AEROGRID_KWIN_WAL_TIMINGS must be 0 for loaded shortcuts")
    for key in ("AEROGRID_GNOME_TRACE", "AEROGRID_GNOME_WAL_TIMINGS", "AEROGRID_X11_WAL_TIMINGS"):
        if env.get(key) != "0":
            raise RuntimeError(f"{key} must be 0 for loaded shortcuts")
    for key in FORBIDDEN_CHORD_FLAGS:
        if env.get(key, "0") not in ("", "0"):
            raise RuntimeError(f"concurrent flag {key} is forbidden with loaded shortcuts")
    for key, value in env.items():
        if key.startswith("AEROGRID_EXPERIMENTAL_") and value not in ("", "0"):
            raise RuntimeError(f"experimental override {key} is forbidden with loaded shortcuts")

    if (env.get("GSETTINGS_BACKEND") != "keyfile"
            or env.get("HOME") != str(root / "home")
            or env.get("XDG_RUNTIME_DIR") != str(work)
            or env.get("XDG_DATA_HOME") != str(root / "data")
            or env.get("XDG_CONFIG_HOME") != str(root / "config")
            or env.get("XDG_CACHE_HOME") != str(root / "cache")
            or env.get("XDG_STATE_HOME") != str(root / "state")
            or env.get("WAYLAND_DISPLAY") != "aerogrid-test"
            or env.get("DISPLAY")
            or env.get("WAYLAND_SOCKET")
            or not env.get("DBUS_SESSION_BUS_ADDRESS")
            or env.get("DBUS_SYSTEM_BUS_ADDRESS") != env.get("DBUS_SESSION_BUS_ADDRESS")):
        raise RuntimeError("loaded shortcuts require an isolated private session environment")

    if env.get("AEROGRID_SHELL_PID") != str(shell_pid):
        raise RuntimeError("AEROGRID_SHELL_PID mismatch")


def verify_private_gnome_session(work, shell_pid, *, env=None, proc_root=Path("/proc"), dbus_owner=None):
    verify_private_loaded_session(work, shell_pid, os.environ if env is None else env,
                                  "AEROGRID_GNOME_LOADED_CHORDS")
    cmdline = (proc_root / str(shell_pid) / "cmdline").read_bytes().decode(errors="replace").split("\0")
    if ("--wayland" not in cmdline or "--headless" not in cmdline or "--no-x11" not in cmdline
            or not _has_single_flag_pair(cmdline, "--virtual-monitor", "8016x800")
            or not _has_single_flag_pair(cmdline, "--wayland-display", "aerogrid-test")):
        raise RuntimeError("Shell command line does not match headless 8016x800 no-X11 session")
    check_shell_owner(shell_pid, dbus_owner=dbus_owner)


def check_observer_generation(work):
    gen_path = Path(work) / "observer-generation"
    try:
        raw = gen_path.read_text().strip()
    except OSError as error:
        raise RuntimeError("missing observer generation marker") from error
    if raw != "1":
        raise RuntimeError(f"observer restarted in private session (generation {raw!r})")


def check_chord_frame_meta(work, data, *, pinned=None, expected_serial=None):
    check_observer_generation(work)
    chords = data.get("chords") if isinstance(data, dict) else None
    if not isinstance(chords, dict):
        raise RuntimeError("missing observer chords metadata")
    if type(chords.get("observer_gen")) is not int or chords["observer_gen"] != 1:
        raise RuntimeError(f"observer generation mismatch: {chords.get('observer_gen')!r}")
    if chords.get("error") is not None:
        raise RuntimeError(f"observer injection error: {chords.get('error')}")
    none_action = chords.get("none_action")
    actions = chords.get("actions")
    if (type(none_action) is not int or not isinstance(actions, dict)
            or type(actions.get("2")) is not int or type(actions.get("1")) is not int):
        raise RuntimeError("invalid observer Mutter action metadata")
    if pinned is not None:
        if (none_action != pinned["none"]
                or actions["2"] != pinned["2"]
                or actions["1"] != pinned["1"]):
            raise RuntimeError(f"pinned Mutter action IDs changed: {actions} != {pinned}")
    if expected_serial is not None:
        if type(chords.get("serial")) is not int or chords["serial"] != expected_serial:
            raise RuntimeError(f"unexpected chord serial {chords.get('serial')!r}, expected {expected_serial}")
    return chords


def verify_chords_free(work, shell_pid, *, reader=None, dbus_owner=None):
    check_shell_owner(shell_pid, dbus_owner=dbus_owner)
    data = reader() if reader is not None else latest(work, False)
    if not data:
        raise RuntimeError("missing observer frame before daemon launch")
    chords = check_chord_frame_meta(work, data, expected_serial=0)
    if chords.get("receipt") is not None:
        raise RuntimeError("unexpected chord receipt before daemon launch")
    if chords.get("ready") is not True:
        raise RuntimeError("Shell not ready before daemon launch")
    none_action = chords["none_action"]
    if chords["actions"]["2"] != none_action or chords["actions"]["1"] != none_action:
        raise RuntimeError(f"chords must be free before daemon launch: {chords['actions']}")


def wait_chords_registered(work, shell_pid, children, wait, *, reader=None, dbus_owner=None):
    def registered():
        check_shell_owner(shell_pid, dbus_owner=dbus_owner)
        data = reader() if reader is not None else latest(work, False)
        if not data:
            return None
        chords = check_chord_frame_meta(work, data, expected_serial=0)
        if chords.get("receipt") is not None:
            raise RuntimeError("unexpected chord receipt during registration")
        if chords.get("ready") is not True:
            return None
        none_action = chords["none_action"]
        a2, a1 = chords["actions"]["2"], chords["actions"]["1"]
        if a2 == none_action or a1 == none_action or a2 == a1:
            return None
        return {"2": a2, "1": a1, "none": none_action}

    return wait("GNOME chord Mutter actions registered", registered, children, 5)


def send_chord_request(work, serial, target, pinned):
    if target not in ("2", "1"):
        raise RuntimeError(f"invalid chord target: {target!r}")
    request_path = Path(work) / "chord.json"
    if os.path.lexists(request_path):
        raise RuntimeError("outstanding chord request still pending")
    pending = Path(work) / "chord.tmp"
    payload = {
        "serial": serial,
        "target": target,
        "expected_actions": {"2": pinned["2"], "1": pinned["1"]},
    }
    pending.write_text(json.dumps(payload))
    os.replace(pending, request_path)


def _check_original_identities(windows, original):
    if (len(windows) != len(original)
            or {w["id"] for w in windows} != original.keys()
            or any(w["pid"] != original[w["id"]]["pid"] or w["title"] != original[w["id"]]["title"]
                   for w in windows)):
        raise RuntimeError("original native identity changed")


def wait_chord_settled(
    work, manager, clients, original, pinned, *,
    expected_serial, target, expected_focus, pre_seq, last_release_us,
    probes, reader=None, clock_ns=time.monotonic_ns, sleep=time.sleep, timeout=5,
):
    hidden = target == "2"
    last_seq = pre_seq
    streak = 0
    receipt_seen = False
    pinned_receipt = None
    first_receipt_ns = None
    first_match_ns = None
    deadline = time.monotonic() + timeout

    while time.monotonic() < deadline:
        if manager.poll() is not None or any(client.poll() is not None for client in clients):
            raise RuntimeError("lost daemon or fixture")
        check_observer_generation(work)
        start = clock_ns()
        data = reader() if reader is not None else latest(work, False)
        probes.append(clock_ns() - start)
        if not data:
            sleep(0.005)
            continue
        frame_seq = data.get("seq")
        if type(frame_seq) is not int:
            raise RuntimeError("invalid observer seq")
        if frame_seq < last_seq:
            raise RuntimeError(f"observer seq regressed: {frame_seq} < {last_seq}")
        if frame_seq == last_seq:
            sleep(0.005)
            continue
        last_seq = frame_seq

        chords = check_chord_frame_meta(work, data, pinned=pinned)
        windows = data["windows"]
        _check_original_identities(windows, original)

        c_serial = chords.get("serial")
        if type(c_serial) is not int:
            raise RuntimeError("invalid observer chord serial")
        if receipt_seen:
            if c_serial != expected_serial:
                raise RuntimeError(f"chord serial changed after receipt: {c_serial} != {expected_serial}")
        else:
            if c_serial == expected_serial - 1:
                sleep(0.005)
                continue
            if c_serial != expected_serial:
                raise RuntimeError(f"unexpected chord serial {c_serial}, expected {expected_serial}")

        receipt = chords.get("receipt")
        if (not isinstance(receipt, dict)
                or type(receipt.get("serial")) is not int
                or receipt.get("serial") != expected_serial
                or receipt.get("target") != target
                or type(receipt.get("press_us")) is not int
                or type(receipt.get("release_us")) is not int
                or not (0 < receipt["press_us"] < receipt["release_us"])
                or (last_release_us is not None and receipt["press_us"] <= last_release_us)):
            raise RuntimeError(f"invalid chord receipt: {receipt!r}")
        if not receipt_seen:
            receipt_seen = True
            pinned_receipt = dict(receipt)
            first_receipt_ns = clock_ns()
        elif receipt != pinned_receipt:
            raise RuntimeError("chord receipt mutated between observer frames")

        active = [w for w in windows if w["focused"]]
        focused = None if hidden else (original[active[0]["id"]]["handle"] if len(active) == 1 else None)
        matches = (
            chords.get("ready") is True
            and len(active) == int(not hidden)
            and all(w["minimized"] == hidden and w["frame"] == original[w["id"]]["frame"] for w in windows)
            and (expected_focus is None or focused == expected_focus)
        )
        if matches:
            streak += 1
            if streak == 1:
                first_match_ns = clock_ns()
            elif streak == 2:
                return {
                    "seq": last_seq,
                    "focus": focused,
                    "first_receipt_ns": first_receipt_ns,
                    "first_match_ns": first_match_ns,
                    "second_match_ns": clock_ns(),
                    "release_us": receipt["release_us"],
                }
        else:
            streak = 0
            first_match_ns = None
        sleep(0.005)
    raise TimeoutError(f"chord target={target} serial={expected_serial} timed out, last frame={last_seq}")


def verify_post_exit_restore(
    work, shell_pid, clients, original, *,
    reader=None, dbus_owner=None, sleep=time.sleep, timeout=5,
):
    if any(client.poll() is not None for client in clients):
        raise RuntimeError("lost fixture before post-exit restore")
    check_shell_owner(shell_pid, dbus_owner=dbus_owner)
    check_observer_generation(work)
    baseline = reader() if reader is not None else latest(work, False)
    if not baseline or type(baseline.get("seq")) is not int:
        raise RuntimeError("missing post-exit observer baseline")
    baseline_seq = baseline["seq"]
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if any(client.poll() is not None for client in clients):
            raise RuntimeError("lost fixture during post-exit restore")
        check_shell_owner(shell_pid, dbus_owner=dbus_owner)
        check_observer_generation(work)
        data = reader() if reader is not None else latest(work, False)
        if data and type(data.get("seq")) is int:
            if data["seq"] < baseline_seq:
                raise RuntimeError("observer seq regressed during teardown")
            if data["seq"] > baseline_seq:
                chords = check_chord_frame_meta(work, data)
                windows = data["windows"]
                _check_original_identities(windows, original)
                actions_none = (
                    chords["actions"]["2"] == chords["none_action"]
                    and chords["actions"]["1"] == chords["none_action"]
                )
                all_visible = all(
                    not w["minimized"] and w["frame"] == original[w["id"]]["frame"]
                    for w in windows
                )
                journal_absent = not os.path.lexists(Path(work) / "recovery.json")
                if actions_none and all_visible and journal_absent:
                    return data["seq"]
        sleep(0.05)
    raise TimeoutError(f"post-exit restoration incomplete after frame {baseline_seq}")


def timed(argv):
    # Popen.wait(timeout=...) uses exponential polling on older Python versions.
    env = os.environ.copy()
    # Keep optional compositor package search paths out of the process benchmark.
    env.pop("LD_LIBRARY_PATH", None)
    start = time.monotonic_ns()
    with subprocess.Popen(argv, env=env) as child:
        try:
            with os.fdopen(os.pidfd_open(child.pid), "rb", buffering=0) as fd:
                if not select.select([fd], [], [], 5)[0]:
                    raise TimeoutError(argv)
            status = child.wait()
            elapsed = time.monotonic_ns() - start
        finally:
            if child.poll() is None:
                child.kill()
    if status:
        raise subprocess.CalledProcessError(status, argv)
    return start, elapsed


def report(label, values):
    ordered = sorted(values)
    times = [ordered[math.ceil(len(values) * q / 100) - 1] / 1e6 for q in (50, 95, 99)]
    print(f"{label} n={len(values)} ms p50/p95/p99: {times}", flush=True)
    return times[1]


def latest(work, kde):
    if not kde:
        return json.loads((work / "frames.json").read_bytes())
    # Read only complete records from the tail, including after a minute idle.
    with (work / "shell.log").open("rb") as log:
        log.seek(max(0, os.fstat(log.fileno()).st_size - 65536))
        for line in reversed(log.read(65536).split(b"\n")[:-1]):
            if b"AG-FRAMES:" in line:
                return json.loads(line.split(b"AG-FRAMES:", 1)[1])
    return None


def memory(proc):
    fields = {row[0]: int(row[1]) for line in (proc / "smaps_rollup").read_text().splitlines()
              if (row := line.split())[0] in ("Private_Clean:", "Private_Dirty:", "Private_Hugetlb:",
                                              "Pss:", "Rss:")}
    private = fields["Private_Clean:"] + fields["Private_Dirty:"] + fields.get("Private_Hugetlb:", 0)
    return private, fields["Pss:"], fields["Rss:"]


def ticks(proc):
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    return fields[19], int(fields[11]) + int(fields[12])


def idle_cpu(manager, proc):
    identity, initial = ticks(proc)
    start = time.monotonic()
    try:
        manager.wait(timeout=60)
    except subprocess.TimeoutExpired:
        pass
    else:
        raise RuntimeError("daemon exited during idle interval")
    seconds = time.monotonic() - start
    final_identity, final = ticks(proc)
    if identity != final_identity or final < initial:
        raise RuntimeError("daemon changed during idle interval")
    hz = os.sysconf("SC_CLK_TCK")
    cpu = 100 * (final - initial) / hz / seconds
    print(f"idle {seconds:.3f}s: {final - initial} ticks at {hz} Hz, {cpu:.5f}% of one CPU",
          flush=True)
    return cpu


def logical_windows(query):
    rows = query("list-windows", "--workspace", "1", "--format",
                 "%{window-id-native}|%{app-pid}|%{window-title}").splitlines()
    return sorted((int(handle), int(pid), title)
                  for handle, pid, title in (row.split("|", 2) for row in rows))


def launch(work, fixture_cmd, children, kde, wait, *, service=None):
    clients = []
    owners = {}
    for index in range(15):
        client = subprocess.Popen([*fixture_cmd, str(index)])
        children.append(client)
        clients.append(client)
        for number in range(index, 50, 15):
            owners[f"AeroGridFixture-{number}"] = client.pid

    def mapped():
        data = service.frames.latest() if service else latest(work, kde)
        if not data or len(data["windows"]) != 50:
            return None
        windows = data["windows"]
        if (len({w["id"] for w in windows}) != 50
                or {w["title"]: w["pid"] for w in windows} != owners):
            raise RuntimeError("unexpected native fixture identities")
        return {w["id"]: (w["pid"], w["title"]) for w in windows}

    return clients, wait("all GTK documents mapped", mapped, children, 30)


def adopt(work, identities, children, query, kde, wait, *, chords=None, service=None):
    previous = None

    def adopted():
        nonlocal previous
        data = service.frames.latest() if service else latest(work, kde)
        if not data:
            return None
        if chords is not None:
            check_chord_frame_meta(work, data, pinned=chords, expected_serial=0)
        windows = data["windows"]
        if len(windows) != 50 or {w["id"]: (w["pid"], w["title"]) for w in windows} != identities:
            raise RuntimeError("original native identity changed during adoption")
        x, y, width, height = data["area"]
        # The 8000 px inset work area splits into 50 slots. Each internal
        # edge contributes half the 8 px gap; outside edges have no padding.
        if width != 8016:
            raise RuntimeError(f"unexpected work area {data['area']}")
        for i, w in enumerate(sorted(windows, key=lambda w: w["frame"][0])):
            left, right = (4 if i else 0), (4 if i < 49 else 0)
            expected = [x + 8 + 160 * i + left, y + 8, 160 - left - right, height - 16]
            if w["minimized"] or w["frame"] != expected or any(type(n) is not int for n in w["frame"]):
                return None
            if kde and w["flags"] != [False, False, w["title"] == "AeroGridFixture-1"]:
                raise RuntimeError("unexpected initial KWin flags")
        rows = logical_windows(query)
        if (len(rows) != 50 or len({handle for handle, _, _ in rows}) != 50
                or {(pid, title) for _, pid, title in rows} != set(identities.values())):
            return None
        handles = {title: handle for handle, _, title in rows}
        for w in windows:
            w["handle"] = handles[w["title"]]
            if not kde and w["id"] != w["handle"]:
                raise RuntimeError("GNOME native handle mismatch")
        focus = [w["handle"] for w in windows if w["focused"]]
        if len(focus) != 1 or query("list-windows", "--focused", "--format",
                                   "%{window-id-native}") != str(focus[0]):
            return None
        current = sorted(windows, key=lambda w: w["id"])
        if previous and data["seq"] > previous[0] and current == previous[1]:
            return data
        previous = data["seq"], current
        return None

    before = wait("50 exact native tiles, 15 GTK clients and stable focus", adopted, children, 45)
    (work / "before.json").write_text(json.dumps(before))
    return before


def journal_matches(journal, pid, previous, name, handles, *, exact, service, recheck=False):
    expected = handles if name == "2" else set()
    # Both exact modes publish one prune per confirmed release.
    generation = previous + int(name == "2" and not recheck)
    if exact and name == "1" and not recheck:
        generation += len(handles)
    current = journal["wal_seq"]
    entries = journal["entries"]
    if service and (type(journal["daemon_pid"]) is not int or journal["daemon_pid"] != pid
                    or type(current) is not int or current < previous
                    or not isinstance(entries, list)
                    or any(not isinstance(e, dict) or type(e.get("handle")) is not int
                           or type(e.get("pid")) is not int for e in entries)):
        raise RuntimeError("KWin journal identity or generation changed")
    if service:
        members = {(e["handle"], e["pid"]) for e in entries}
        remaining = len(expected) if recheck else (
            len(handles) - (current - previous) if name == "1"
            else len(handles) if current > previous else 0)
        if (len(entries) != remaining or len(members) != remaining or not members <= handles
                or any(e.get("hide_method") != "WaylandMinimize" for e in entries)):
            raise RuntimeError("inconsistent KWin release journal")
    if exact and journal["daemon_pid"] == pid and current > generation:
        raise RuntimeError(f"unexpected wal_seq {current}, expected {generation}")
    return (journal["daemon_pid"] == pid and (current == generation if exact else current >= generation)
            and len(entries) == len(expected)
            and {(e["handle"], e["pid"]) for e in entries} == expected
            and all(e["hide_method"] == "WaylandMinimize" for e in entries))


def journal_generation(work, pid, expected, minimum):
    journal = json.loads((work / "recovery.json").read_bytes())
    entries = journal["entries"]
    if (journal["daemon_pid"] == pid and journal["wal_seq"] >= minimum
            and len(entries) == len(expected)
            and {(e["handle"], e["pid"]) for e in entries} == expected
            and all(e["hide_method"] == "WaylandMinimize" for e in entries)):
        return journal["wal_seq"]
    return None


class WorkspaceJournal:
    """Consume each transition only after the on-disk journal settles."""

    def __init__(self, work, pid, handles, kde, *, service=False):
        self.work = work
        self.pid = pid
        self.handles = handles
        self.kde = kde
        self.service = service
        self.hidden = False
        self.generation = 1 if service else 0

    def observe(self, hidden, *, exact=False):
        if exact or self.service:
            from loaded_timings import unique
            raw = (self.work / "recovery.json").read_bytes()
            journal = json.loads(raw, object_pairs_hook=unique if self.service else None)
            if not journal_matches(journal, self.pid, self.generation, "2" if hidden else "1",
                                   self.handles, exact=True, service=self.service,
                                   recheck=hidden == self.hidden):
                return False
            generation = journal["wal_seq"]
        else:
            advance = hidden != self.hidden and (hidden or self.kde)
            generation = journal_generation(self.work, self.pid, self.handles if hidden else set(),
                                            self.generation + int(advance))
            if generation is None:
                return False
        self.hidden = hidden
        self.generation = generation
        return True


def measure(work, manager, clients, cli, query, before, kde, checkpoints, *,
            chords=None, shell_pid=None, dbus_owner=None, service=None):
    proc = Path("/proc") / str(manager.pid)
    original = {w["id"]: w for w in before["windows"]}
    loaded = len(clients) > 1
    handles = {(w["handle"], w["pid"]) for w in original.values()}
    logical = sorted((w["handle"], w["pid"], w["title"]) for w in original.values())
    seq = before["seq"]
    journal = WorkspaceJournal(work, manager.pid, handles, kde, service=bool(service))
    probes = []
    pre_mapped = os.environ["AEROGRID_BUDGETS"] == "loaded"
    if chords is not None and (kde or not pre_mapped or not loaded or shell_pid is None):
        raise RuntimeError("GNOME chords require the pre-mapped 50-window GNOME loaded runner")
    if service:
        from kwin_service import settle
        if not kde or not pre_mapped or len(handles) != 50 or len(clients) != 15:
            raise RuntimeError("KWin service requires the pre-mapped KDE loaded runner")
        service.frames.original = original
        children = [manager, *clients]

    def native(hidden, expected_focus=None):
        nonlocal seq
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if manager.poll() is not None or any(client.poll() is not None for client in clients):
                raise RuntimeError("lost daemon or fixture")
            start = time.monotonic_ns()
            data = service.frames.latest() if service else latest(work, kde)
            probes.append(time.monotonic_ns() - start)
            if chords is not None:
                check_chord_frame_meta(work, data, pinned=chords, expected_serial=0)
                if data["seq"] < seq:
                    raise RuntimeError("observer sequence regressed during IPC")
            if data and data["seq"] > seq:
                seq = data["seq"]
                windows = data["windows"]
                _check_original_identities(windows, original)
                active = [w for w in windows if w["focused"]]
                if (len(active) == int(not hidden) and all(
                        w["minimized"] == hidden
                        and ((hidden and not loaded) or w["frame"] == original[w["id"]]["frame"])
                        and (not kde or w["flags"] == ([True] * 3 if hidden else original[w["id"]]["flags"]))
                        for w in windows)):
                    focused = None if hidden else original[active[0]["id"]]["handle"]
                    if expected_focus is None or focused == expected_focus:
                        return time.monotonic_ns(), focused
            time.sleep(0.005)
        raise TimeoutError(f"native hidden={hidden}, last frame={seq}")

    def verify(name, focused, *, exact_wal_seq=False):
        # The show packet reuses the hide sequence. Advance the baseline only
        # once the final receipt has settled, never on an intermediate prune.
        # Read before any CLI probes can cause another layout.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if manager.poll() is not None or any(client.poll() is not None for client in clients):
                raise RuntimeError("lost daemon or fixture")
            if journal.observe(hidden=name == "2", exact=exact_wal_seq):
                break
            time.sleep(0.005)
        else:
            raise TimeoutError(f"workspace {name} journal after {journal.generation}")
        if query("list-workspaces", "--focused", "--format", "%{workspace}") != name:
            raise RuntimeError("wrong logical workspace")
        if loaded and logical_windows(query) != logical:
            raise RuntimeError("window handle, PID or title mapping changed")
        if name == "1" and (focused != initial_focus or query(
                "list-windows", "--focused", "--format", "%{window-id-native}") != str(focused)):
            raise RuntimeError("native and logical focus did not return to the original window")

    samples = {"2": [], "1": []}
    observations = {"2": [], "1": []}
    chord_receipts = {"2": [], "1": []}
    chord_observations = {"2": [], "1": []}
    chord_verify_costs = {"2": [], "1": []}
    memory_samples = [memory(proc)]
    if pre_mapped:
        # Preserve a separate resource sample even if a later switch fails.
        cpu = idle_cpu(manager, proc)
        memory_samples.append(memory(proc))
        print(f"before/after idle private/PSS/RSS KiB {memory_samples}", flush=True)
        post_idle = service.frames.latest() if service else latest(work, kde)
        if chords is not None:
            check_chord_frame_meta(work, post_idle, pinned=chords, expected_serial=0)
            if post_idle["seq"] < seq:
                raise RuntimeError("observer sequence regressed during idle")
        seq = post_idle["seq"]
    report("process probe /bin/true", [timed(["/bin/true"])[1] for _ in range(100)])
    adopted_focus = None
    if loaded:
        adopted_focus, = [w["handle"] for w in original.values() if w["focused"]]
    _, initial_focus = native(False, adopted_focus)
    if query("list-windows", "--focused", "--format", "%{window-id-native}") != str(initial_focus):
        raise RuntimeError("initial focus mismatch")
    if service:
        service.registered()
        if os.path.lexists(work / "recovery.json"):
            raise RuntimeError("unexpected journal before first KWin hide")
    for pair in range(102):
        for name in ("2", "1"):
            checkpoints.update(phase="ipc", pair=pair, workspace=int(name), previous_seq=seq, previous_wal=journal.generation)
            if service:
                offset = service.frames.fence()
            start, elapsed = timed([cli, "workspace", name])
            if service:
                observed = settle(service.frames, offset, original, name == "2", children,
                                  probes, time.monotonic() + 5)
                seq = service.frames.last["seq"]
                focus = initial_focus if name == "1" else None
            else:
                observed, focus = native(name == "2", initial_focus if name == "1" else None)
                if pre_mapped:
                    # Keep the first observation timestamp, never time validation.
                    native(name == "2", focus)
            verify(name, focus, exact_wal_seq=bool(service))
            memory_samples.append(memory(proc))
            if pair >= 2:
                samples[name].append(elapsed)
                observations[name].append(observed - start)

    if service:
        service_observations = {"2": [], "1": []}
        for pair in range(100):
            for name in ("2", "1"):
                checkpoints.update(phase="service", pair=pair, workspace=int(name),
                                   previous_seq=seq, previous_wal=journal.generation)
                start, offset, deadline = service.invoke(name, original, children)
                observed = settle(service.frames, offset, original, name == "2", children, probes, deadline)
                seq = service.frames.last["seq"]
                service.registered()
                verify(name, initial_focus if name == "1" else None, exact_wal_seq=True)
                memory_samples.append(memory(proc))
                service_observations[name].append(observed - start)
        for name, values in service_observations.items():
            report(f"service workspace {name} sampled native upper bound (100 ms observer)", values)

    if chords is not None:
        serial = 0
        last_release_us = None
        for pair in range(100):
            for name in ("2", "1"):
                checkpoints.update(
                    phase="chord", pair=pair, workspace=int(name),
                    serial=serial + 1, previous_seq=seq, previous_wal=journal.generation,
                )
                if manager.poll() is not None or any(client.poll() is not None for client in clients):
                    raise RuntimeError("lost daemon or fixture")
                check_shell_owner(shell_pid, dbus_owner=dbus_owner)
                pre = latest(work, False)
                if not pre or type(pre.get("seq")) is not int or pre["seq"] < seq:
                    raise RuntimeError("missing or regressed pre-request observer frame")
                pre_chords = check_chord_frame_meta(work, pre, pinned=chords, expected_serial=serial)
                if pre_chords.get("ready") is not True:
                    raise RuntimeError("Shell not ready before chord injection")
                pre_seq = max(seq, pre["seq"])
                serial += 1
                request_start = time.monotonic_ns()
                send_chord_request(work, serial, name, chords)
                settled = wait_chord_settled(
                    work, manager, clients, original, chords,
                    expected_serial=serial, target=name,
                    expected_focus=initial_focus if name == "1" else None,
                    pre_seq=pre_seq, last_release_us=last_release_us,
                    probes=probes,
                )
                seq = settled["seq"]
                last_release_us = settled["release_us"]
                verify_start = time.monotonic_ns()
                verify(name, settled["focus"], exact_wal_seq=True)
                memory_samples.append(memory(proc))
                chord_verify_costs[name].append(time.monotonic_ns() - verify_start)
                chord_receipts[name].append(settled["first_receipt_ns"] - request_start)
                chord_observations[name].append(settled["first_match_ns"] - request_start)

    failed = []
    for name in samples:
        if report(f"workspace {name} CLI exit", samples[name]) >= 5:
            failed.append(f"workspace {name} CLI")
        report(f"workspace {name} sampled native upper bound (100 ms observer)", observations[name])
    if chords is not None:
        for name in ("2", "1"):
            report(f"chord workspace {name} request-to-receipt (100 ms observer)", chord_receipts[name])
            report(f"chord workspace {name} request-to-first-matching-frame upper bound (100 ms observer)",
                   chord_observations[name])
            report(f"chord workspace {name} verify/probe cost", chord_verify_costs[name])
    report("observer read/parse probe", probes)
    if not pre_mapped:
        cpu = idle_cpu(manager, proc)
        memory_samples.append(memory(proc))
        seq = latest(work, kde)["seq"]
        _, focus = native(False, initial_focus)
        verify("1", focus)
    peak = tuple(map(max, zip(*memory_samples)))
    print(f"max sampled private/PSS/RSS KiB {peak}", flush=True)
    if cpu >= 0.1:
        failed.append("idle CPU")
    if max(peak) * 1024 >= 15_000_000:
        failed.append(f"{len(original)}-window memory")
    manager.terminate()
    if manager.wait(timeout=10):
        raise RuntimeError("daemon SIGTERM failed")
    if service:
        service.restored(original, clients, probes)
        print("PASS: KWin restoration, shortcut release and journal removal", flush=True)
    if chords is not None:
        verify_post_exit_restore(work, shell_pid, clients, original, dbus_owner=dbus_owner)
        print("PASS: post-exit restoration, Mutter action ungrab, and journal removal", flush=True)
    if failed:
        raise RuntimeError(f"over budget: {failed}")
