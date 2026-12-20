"""Drive GTK CSD grabs through the disposable Shell's Clutter seat."""

import json


def safe_integer(value):
    return type(value) is int and -(2**53) < value < 2**53


def input_summary(state):
    """Keep only bounded scalar evidence from the independent observer."""
    if not isinstance(state, dict):
        return "unreadable"
    result = {}
    for key in ("serial", "x", "y", "mode", "owner", "target"):
        value = state.get(key)
        if safe_integer(value):
            result[key] = value
        elif key in ("owner", "target") and key in state and value is None:
            result[key] = None
    for key in ("alt", "down", "hit", "normal", "overview"):
        if type(state.get(key)) is bool:
            result[key] = state[key]
    if isinstance(state.get("events"), list):
        result["event_count"] = len(state["events"])
    return result


def record_probe(trace, data, fixture_valid):
    """Retain distinct observer ticks even if fixture or serial checks reject them."""
    seq = data.get("seq")
    probes = trace["probes"]
    if not safe_integer(seq) or seq < 0 or (probes and probes[-1]["seq"] == seq):
        return
    summary = input_summary(data.get("input"))
    probe = {"seq": seq, "fixture_valid": fixture_valid}
    if isinstance(summary, dict):
        probe.update(summary)
    probes.append(probe)
    del probes[:-8]


def gestures(work, before, snapshot, query, children, wait, set_bridge, trace):
    serial = 0
    left, right = sorted(before["windows"], key=lambda w: w["frame"])
    a, b = left["id"], right["id"]
    first, second = left["frame"], right["frame"]
    ax, ay, width, height = before["area"]
    expanded = [ax + 8, ay + 8, width - 16, height - 16]

    def observe(label, test):
        def probe():
            data = snapshot()
            if data and data["input"]["serial"] == serial and test(data):
                return data
            return None
        return wait(label, probe, children, 5)

    def send(action, test, **params):
        nonlocal serial
        serial += 1
        if trace:
            trace["expected"]["serial"] = serial
            trace["waiting_for"] = action
        path = work / "pending-input"
        path.write_text(json.dumps(dict(action=action, serial=serial, **params)))
        path.rename(work / "input.json")
        return observe(f"{action} {params}", lambda d: test(d["input"]))

    def motion(x, y):
        return send("motion", lambda i: (i["x"], i["y"]) == (x, y), x=x, y=y)

    def button(down):
        return send("button", lambda i: i["down"] == down, pressed=down)

    def alt(down):
        return send("alt", lambda i: i["alt"] == down, pressed=down)

    def frames(data):
        return {w["id"]: w["frame"] for w in data["windows"] if not w["minimized"]}

    def verify(label, expected, floating=None):
        # Even read-only CLI queries can cause a layout pass. Observe first.
        data = observe(label, lambda d: frames(d) == expected)
        rows = query("list-windows", "--workspace", "1", "--format",
                     "%{window-id-native}|%{window-layout}").splitlines()
        layouts = {int(k): v for k, v in (row.split("|") for row in rows)}
        if layouts != {k: "floating" if k == floating else "h_tiles" for k in expected}:
            raise RuntimeError(f"{label}: {layouts}")
        print(label, data["input"]["events"][-2:], expected, layouts, flush=True)

    count = 0

    def drag(handle, start, mode):
        nonlocal count
        modified = mode != "plain"
        resize = mode == "resize"
        kind = "resize" if resize else "move"
        x, y, w, h = start
        x += w + 2 if resize else w // 2
        y += h // 2 if resize else 20
        expected = {k: v for k, v in (("id", handle), ("x", x), ("y", y)) if safe_integer(v)}
        trace.update(expected=expected, probes=[], mode=mode)
        motion(x, y)
        if modified:
            alt(True)
        trace["waiting_for"] = "target"
        observe("GTK surface under pointer", lambda d: d["input"].get("target") == handle)
        trace.clear()
        button(True)
        if not resize:
            motion(x + 32, y + 10)
        begun = observe("Mutter grab", lambda d: len(d["input"]["events"]) == count + 1)
        begin = begun["input"]["events"][-1]
        if begin != dict(phase="begin", kind=kind, id=handle, alt=modified, frame=start):
            raise RuntimeError(begin)
        if mode == "early":
            state = alt(False)["input"]
            if not state["down"] or len(state["events"]) != count + 1:
                raise RuntimeError(state)
        if resize:
            motion(x - 80, y)
        else:
            motion(second[0] + 160, y + 40)
        moved = observe("grab displaced", lambda d: d["input"]["down"]
                        and len(d["input"]["events"]) == count + 1
                        and (frames(d)[handle][2] == w - 80 if resize
                             else frames(d)[handle][0] > start[0] + 200))
        if mode == "cancel":
            send("escape", lambda i: len(i["events"]) == count + 2 and i["down"], pressed=True)
            send("escape", lambda i: i["down"], pressed=False)
        if mode == "disable":
            set_bridge(False, children)
            seq = snapshot()["seq"]
            observe("still grabbed after disable", lambda d: d["seq"] > seq and d["input"]["down"]
                    and len(d["input"]["events"]) == count + 1)
        button(False)
        count += 2
        ended = observe("Mutter release", lambda d: len(d["input"]["events"]) == count)
        end = ended["input"]["events"][-1]
        held = modified and mode != "early"
        if held:
            alt(False)
        target = start if mode == "cancel" else frames(moved)[handle]
        if end != dict(phase="end", kind=kind, id=handle, alt=held, frame=target):
            raise RuntimeError((end, target))
        return target

    # On Mutter 51 a fresh headless seat can start in the top-left hot
    # corner. Leave it horizontally before aiming at the GTK header bar.
    if (before["input"]["x"], before["input"]["y"]) == (0, 0):
        motion(first[0] + first[2] // 2, 0)
    drag(a, first, "plain")
    verify("plain swap", {a: second, b: first})
    drag(b, first, "cancel")
    verify("Escape restores both tiles", {a: second, b: first})
    drag(b, first, "disable")
    set_bridge(True, children)
    verify("disable aborts drag", {a: second, b: first})
    resized = drag(b, first, "resize")
    x, y, w, h = second
    verify("Alt resize keeps both tiled", {a: [x - 80, y, w + 80, h], b: resized})
    query("balance-sizes")
    verify("balance restores original split", {a: second, b: first})
    dropped = drag(b, first, "early")
    verify("early Alt release floats at drop", {a: expanded, b: dropped}, b)
    ids = query("list-windows", "--workspace", "1", "--format",
                "%{window-id-native}|%{window-id}").splitlines()
    query("layout", "--window-id", dict(row.split("|") for row in ids)[str(b)], "tiling")
    split = observe("two tiles before held Alt", lambda d: sorted(frames(d).values()) == [first, second])
    source, peer = sorted((a, b), key=frames(split).get)
    dropped = drag(source, first, "held")
    verify("held Alt floats at drop", {peer: expanded, source: dropped}, source)
