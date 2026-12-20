"""Cross-output moves and occupied 2× removal on the private KWin 6.3.6 runner."""

import json
import os

from kwin_priority import doctor
from kwin_reload import active


SCALE = 1 if os.environ.get("AEROGRID_KWIN_OCCUPIED") == "equal" else 2
OUTPUTS = [["Virtual-0", 1, 0, 0, 1280, 800], ["Virtual-1", SCALE, 1280, 0, 1280 // SCALE, 800 // SCALE]]
FIXED = [8, 8, 1264, 784]
SECONDARY = [1288, 8, 1264, 784] if SCALE == 1 else [1288, 8, 624, 384]
PAIR = [[8, 8, 628, 784], [644, 8, 628, 784]]


def configure(work, enabled):
    def read():
        outputs = json.loads(doctor(work, "--json"))["outputs"]
        if sorted(o["name"] for o in outputs) != ["Virtual-0", "Virtual-1"]:
            raise RuntimeError("expected exactly two KWin virtual devices")
        return sorted(outputs, key=lambda o: o["name"])

    if ("DISPLAY" in os.environ or "KSCREEN_BACKEND" in os.environ or work.resolve() != work
            or work.stat().st_uid != os.getuid() or work.stat().st_mode & 0o077):
        raise RuntimeError("expected private Wayland runtime")
    read()
    if enabled:
        doctor(work, "output.Virtual-0.priority.1", "output.Virtual-1.enable",
               f"output.Virtual-1.scale.{SCALE}", "output.Virtual-1.position.1280,0",
               "output.Virtual-1.priority.2")
    else:
        doctor(work, "output.Virtual-1.disable")
    state = [(o["name"], o["scale"], o["priority"]) for o in read() if o["enabled"]]
    if state != [("Virtual-0", 1, 1), ("Virtual-1", SCALE, 2)][:1 + enabled]:
        raise RuntimeError(f"unexpected KScreen configuration: {state}")
    print("Active KScreen outputs:", state, flush=True)


def run_occupied(work, before, snapshot, query, wait, children, manager, wal, pid):
    control, migrant = sorted(before["windows"], key=lambda w: w["flags"])
    handles = {w["id"]: w["handle"] for w in before["windows"]}
    if sorted(w["frame"] for w in before["windows"]) != PAIR:
        raise RuntimeError("unexpected initial tiles")
    ids = dict(row.split("|") for row in query("list-windows", "--workspace", "1", "--pid",
               str(pid), "--format", "%{window-id-native}|%{window-id}").splitlines())
    seq = before["seq"]

    def confirm(label, outputs, check):
        nonlocal seq
        previous = None

        def probe():
            nonlocal previous, seq
            data = snapshot()
            if not data or data["instance"] != before["instance"]:
                raise RuntimeError("lost fixture pair or observer")
            if data["seq"] <= seq:
                return None
            seq = data["seq"]
            windows = {w["id"]: w for w in data["windows"]}
            if windows.keys() != handles.keys():
                raise RuntimeError("KWin replaced a fixture UUID")
            c, m = windows[control["id"]], windows[migrant["id"]]
            result = None
            if (sorted(data["outputs"]) == outputs and data["order"] == [o[0] for o in outputs]
                    and not c["minimized"] and c["flags"] == control["flags"]
                    and c["focused"] and not m["focused"]):
                result = check(data, c, m)
            if result and result == previous:
                print(label, seq, c["frame"], m["frame"], m["flags"], flush=True)
                return result
            previous = result
            return None

        return wait(label, probe, children, 7)

    def membership(data, count, monitor):
        rows = query("list-monitors", "--format", "%{monitor-id}|%{monitor-name}|%{monitor-is-main}")
        if (rows.splitlines() != ["1|Virtual-0|true", "2|Virtual-1|false"][:count]
                or active(data, query, handles) != control["id"]):
            return None
        rows = query("list-windows", "--monitor", "all", "--pid", str(pid), "--format",
                     "%{window-id-native}|%{window-id}|%{workspace}|%{monitor-id}").splitlines()
        ch, mh = map(str, (control["handle"], migrant["handle"]))
        fixed = f"{ch}|{ids[ch]}|1|1"
        if len(rows) == 2 and fixed in rows:
            rows.remove(fixed)
            handle, logical, ws, monitor_id = rows[0].split("|")
            if (handle, logical, monitor_id) == (mh, ids[mh], str(monitor)):
                return ws
        return None

    def move(monitor):
        query("move-node-to-monitor", "--window-id", ids[str(migrant["handle"])],
              "--fail-if-noop", str(monitor))

    def paired(data, c, m):
        return (sorted([c["frame"], m["frame"]]) == PAIR and not m["minimized"]
                and m["flags"] == migrant["flags"] and membership(data, 2, 1) == "1")

    secondary = SECONDARY.copy()

    def split(data, c, m):
        if (c["frame"] == FIXED and m["frame"] == secondary
                and not m["minimized"] and m["flags"] == migrant["flags"]):
            ws = membership(data, 2, 2)
            return ws if ws != "1" else None
        return None

    try:
        query("focus", "--window-id", ids[str(control["handle"])])
        confirm("focused control", OUTPUTS, paired)
        if "AEROGRID_KWIN_DELTA" in os.environ:
            from kwin_delta import bridge_counts, gtk_counts, samples
            delta = int(os.environ["AEROGRID_KWIN_DELTA"])
            reverse = os.environ.get("AEROGRID_KWIN_REVERSE") == "1"
            secondary[2] = 628 + delta
            if reverse:
                query("resize", "width", "+64")
                confirm("unequal start", OUTPUTS,
                        lambda data, c, m: c["frame"][2] == 692 and m["frame"][2] == 564)
                move(2)
                confirm("staged setup", OUTPUTS, split)

            def original(data, c, m):
                return [c["frame"], m["frame"]] == PAIR and paired(data, c, m)

            dest = original if reverse else split
            target = PAIR if reverse else [FIXED, secondary]
            start = seq
            gtk = work / "gtk"
            bus = work / "bus"
            offset = gtk.stat().st_size
            mark = bus.stat().st_size
            print("probe", migrant["id"], start, offset, mark, target, flush=True)
            move(1 if reverse else 2)
            timeout = None
            try:
                confirm("exact target", OUTPUTS, dest)
                for _ in range(4):
                    confirm("stable target", OUTPUTS, dest)
            except TimeoutError as err:
                timeout = err
            failures = []
            for check, args in (
                (samples, (work, before, start, control, migrant, target)),
                (gtk_counts, (gtk.read_bytes(), offset, migrant["title"], -delta if reverse else delta)),
                (bridge_counts, (bus.read_bytes(), mark, control["id"], migrant["id"], target[1])),
            ):
                try:
                    if not check(*args):
                        failures.append(check.__name__)
                except Exception as err:
                    failures.append(f"{check.__name__}: {err!r}")
            if failures:
                print("missing evidence:", failures, flush=True)
            if timeout:
                raise timeout
            if failures:
                raise RuntimeError("missing native, GTK or bridge confirmation")
            return
        move(2)
        workspace = confirm(f"occupied {SCALE}× secondary", OUTPUTS, split)
        move(1)
        confirm("both tiles back on primary", OUTPUTS,
                lambda data, c, m: [c["frame"], m["frame"]] == PAIR and paired(data, c, m))
        if SCALE == 1:
            return
        move(2)
        if confirm("reoccupied 2× secondary", OUTPUTS, split) != workspace:
            raise RuntimeError("secondary workspace changed")
    except TimeoutError:
        print("Monitors:", query("list-monitors", "--format",
                                "%{monitor-id}|%{monitor-name}|%{monitor-is-main}"), flush=True)
        print("Tiles:", query("list-windows", "--monitor", "all", "--pid", str(pid), "--format",
                             "%{window-title}|%{window-id-native}|%{window-id}|%{workspace}|%{monitor-id}|%{window-layout}"),
              flush=True)
        print("Native:", snapshot(), flush=True)
        raise
    start = seq
    configure(work, False)

    def hidden(data, c, m):
        if (c["frame"] != FIXED or not m["minimized"] or m["flags"] != [True] * 3
                or membership(data, 1, 1) != workspace):
            return False
        journal = json.loads(wal.read_text())
        entries = [(e["pid"], e["handle"], e["hide_method"]) for e in journal["entries"]]
        return (journal["daemon_pid"] == manager.pid and journal["wal_seq"] > 0
                and entries == [(pid, migrant["handle"], "WaylandMinimize")])

    confirm("only displaced tile hidden and journaled", OUTPUTS[:1], hidden)
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected SIGKILL")
    children.remove(manager)
    seq = snapshot()["seq"]

    def restored(data, c, m):
        x, y, width, height = m["frame"]
        return (not m["minimized"] and m["flags"] == migrant["flags"] and c["frame"] == FIXED
                and any(left <= x < x + width <= left + w and top <= y < y + height <= top + h
                        for _, _, left, top, w, h in data["outputs"]) and m["frame"])

    confirm("reachable while disconnected", OUTPUTS[:1], restored)
    configure(work, True)
    confirm("reachable after re-enable", OUTPUTS, restored)

    # Include intermediate observations that fell between polls.
    for line in (work / "shell.log").read_text(errors="replace").splitlines():
        if "AG-FRAMES:" not in line or not line.endswith("}"):
            continue
        data = json.loads(line.split("AG-FRAMES:", 1)[1])
        if start <= data["seq"] <= seq:
            c, = (w for w in data["windows"] if w["id"] == control["id"])
            if c["minimized"] or c["frame"] != FIXED or c["flags"] != control["flags"]:
                raise RuntimeError(f"stationary control changed at tick {data['seq']}: {c}")
