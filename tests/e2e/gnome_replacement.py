"""#35: kill while Shell owns the replacement hide but has not acknowledged it."""

import json
import re

from gnome_prune import evidence


def check_journal(old, new):
    if (old["schema_version"] != 1 or new["wal_seq"] < old["wal_seq"] + 2
            or new["updated_at_ms"] < old["updated_at_ms"]
            or not re.fullmatch("[0-9a-f]{64}", new["blake3_hex"])
            or new["blake3_hex"] == old["blake3_hex"]
            or new != dict(old, wal_seq=new["wal_seq"], updated_at_ms=new["updated_at_ms"],
                           blake3_hex=new["blake3_hex"])):
        raise RuntimeError("expected a fresh replacement WAL for the same owned hide")


def interrupt_replacement(before, initial, entries, manager, wal, snapshot, wait, children, set_bridge):
    target, control = initial["windows"]
    first = initial["midShow"]
    old = json.loads(evidence(wal)[2])
    if (old["daemon_pid"] != manager.pid or old["entries"] != entries
            or entries[0]["restore_rect"] != dict(zip(("x", "y", "width", "height"), target["frame"]))
            or first["firstHide"] != first["hide"] or first["firstStream"] != first["stream"]
            or first["streams"] != first["stream"] or first["fires"] or first["enables"] != 1
            or first["hides"] != 1 or first["restores"] or first["arms"] or first["withheld"]):
        raise RuntimeError("missing original hide receipt or journal")
    for original, parked in zip(before["windows"], initial["windows"]):
        flags = original["flags"]
        if len(flags) != 5 or any(v is not False for v in flags) or flags != parked["flags"]:
            raise RuntimeError("missing or changed Mutter flags")

    def sample(previous, step):
        data = snapshot()
        if not data:
            raise RuntimeError("lost GTK client")
        if data["seq"] <= previous["seq"]:
            return None
        a, b = data["windows"]
        cut = data["midShow"]
        if (any(w[key] != ref[key] for w, ref in ((a, target), (b, control))
                for key in ("id", "frame", "flags"))
                or b["minimized"] or b["changes"] != control["changes"]
                or cut["id"] != target["id"] or cut["firstHide"] != first["hide"]
                or cut["firstStream"] != first["stream"] or cut["hides"] > 2
                or cut["hellos"] > 1 or cut["stateChanges"] or cut["show"] or cut["enables"] > 2
                or cut["withheld"] > 1 or a["changes"] > target["changes"] + step):
            raise RuntimeError(f"replacement native or stream drift: {data}")
        if (a["changes"] == target["changes"] + step and a["minimized"] == (step == 2)
                and cut.get("disabled") and cut["restores"] == (2 if step == 3 else 1)
                and cut["owned"] == ([target["id"]] if step == 2 else [])):
            return data

    set_bridge(False, children)
    shown = wait("synchronous disable restoration", lambda: sample(initial, 1), children)
    set_bridge(True, children)

    def pending():
        data = sample(shown, 2)
        if data:
            cut = data["midShow"]
            if (cut["connected"] and cut["visibleHello"] and cut["hides"] == 2
                    and cut["fresh"] and cut["enables"] == 2 and cut["hellos"] == 1
                    and cut["stream"] == cut["streams"] == first["stream"] + 1
                    and cut["hide"] > first["hide"] and cut["withheld"] == 1
                    and not cut["arms"] and not cut["fires"]):
                return data

    held = wait("replacement WindowHidden withheld on fresh stream", pending, children)
    durable = evidence(wal)
    journal = json.loads(durable[2])
    check_journal(old, journal)

    def unchanged():
        if evidence(wal) != durable or list(wal.parent.glob(".recovery.json.tmp.*")):
            raise RuntimeError("replacement WAL changed or publication still pending")

    unchanged()
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected daemon SIGKILL")
    children.remove(manager)

    def recovery(previous, fired):
        data = sample(previous, 3 if fired else 2)
        if not data:
            return None
        cut = data["midShow"]
        if any(cut[k] != held["midShow"][k] for k in ("stream", "streams", "hide", "withheld", "hides")):
            raise RuntimeError("lost replacement receipt boundary")
        unchanged()
        if (cut["disconnected"] and cut["arms"] == 1 and cut["fires"] == int(fired)
                and cut["armedUs"] is not None and (cut["firedUs"] is not None) == fired
                and cut["armed"] != fired and cut["timerRestored"] == (1 if fired else None)
                and cut["timerFailed"] == 0):
            return data

    armed = wait("replacement disconnect with owner", lambda: recovery(held, False), children, 3)
    final = wait("exactly one timer restoration", lambda: recovery(armed, True), children, 7)
    cut = final["midShow"]
    grace = cut["firedUs"] - cut["armedUs"]
    if grace < 3_000_000 or cut["armedUs"] != armed["midShow"]["armedUs"]:
        raise RuntimeError("replacement disconnect grace violated")
    print("Replacement SIGKILL:", json.dumps({
        "streams": [first["stream"], cut["stream"]], "hide": [first["hide"], cut["hide"]],
        "wal_seq": [old["wal_seq"], journal["wal_seq"]], "withheld": cut["withheld"],
        "timer_restored": cut["timerRestored"], "grace_us": grace,
        "control_changes": final["windows"][1]["changes"] - control["changes"],
        "windows": [{k: w[k] for k in ("id", "frame", "flags")} for w in final["windows"]],
    }), flush=True)
