"""Real KWin workspace return: cut before or after one-survivor WAL publication (#35)."""

from contextlib import ExitStack
import json
import os
import re
import stat
import time


def install(bridge, inject, drop):
    inject(bridge, "property var held: null", """property var held: null
    function evidence(stage, detail) {
        console.log("AG-PARTIAL:" + JSON.stringify({
            stage, detail, bridge: root.bridgeId, epoch: root.daemonEpoch,
            floor: root.snapshotFloor, connected: root.connected
        }))
    }""")
    inject(bridge, "root.connected = true;", """
            if (!root.connected) root.evidence("connect", envelope.daemon_epoch)
            root.connected = true;""")
    inject(bridge, "saved.epoch = epoch;", """saved.epoch = epoch;
                    root.evidence("hide", {id: h.internal_id, hide: saved.hideGen})""")
    inject(bridge, "root.restoreOwned(win, id, () => live(previous));", """
                        const show = {internal_id: op.internal_id, tx_gen: op.tx_gen,
                                      unhide: op.unhide, hide: saved.hideGen}
                        if (win.caption === "AeroGridFixture-1") {
                            root.held = show
                            root.evidence("hold", show)
                            return
                        }
                        root.evidence("show", show)
                        root.restoreOwned(win, id, () => live(previous));""")
    # Keep geometry settlement live, removing only the ownership proof from
    # every genuine receipt for this generation (including later layouts).
    if drop:
        inject(bridge, "const events = root.pendingEvents.splice(0, 256);", """
            const events = root.pendingEvents.splice(0, 256);
            for (const ev of events) {
                if (ev.type === "FrameApplied" && ev.restored_hide) {
                    root.evidence("drop", ev)
                    delete ev.restored_hide
                }
            }""")
    inject(bridge, "pushCall.call();", """
        const batch = JSON.parse(root.inFlightBatch)
        for (const ev of batch.events) {
            if (ev.type === "FrameApplied")
                root.evidence("send", {batch: batch.batch_seq, bridge: batch.bridge_id,
                                       epoch: batch.daemon_epoch, ev})
        }
        pushCall.call();""")
    inject(bridge, "if (root.inFlightGrabRisk && !accepted)", """
            if (accepted && root.inFlightBatch)
                root.evidence("ack", JSON.parse(root.inFlightBatch).batch_seq)
            if (root.inFlightGrabRisk && !accepted)""")


def pending_candidate(wal, marker, pid, initial, survivor, stack):
    try:
        marker.lstat()
    except FileNotFoundError:
        return None
    # The temporary filename has a writer-local counter, not the WAL sequence.
    # Never follow the marker or retry a bad candidate as a transient read.
    try:
        src = os.readlink(marker)
        prefix = str(wal.with_name(f".{wal.name}.tmp.{pid}."))
        if not re.fullmatch(re.escape(prefix) + r"[1-9][0-9]*", src):
            raise RuntimeError(f"unexpected rename source: {src}")
        fd = os.open(src, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        stack.callback(os.close, fd)
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077
                or info.st_nlink != 1 or not 0 < info.st_size <= 65536 or os.path.samefile(wal, fd)):
            raise RuntimeError("expected separate private regular WAL candidate")
        data = os.pread(fd, info.st_size + 1, 0)
        doc = json.loads(data)
        if (len(data) != info.st_size or doc["daemon_pid"] != pid
                or doc["wal_seq"] != initial["wal_seq"] + 1 or doc["entries"] != [survivor]
                or any(doc[k] != initial[k] for k in ("schema_version", "os_boot_id", "monitors"))
                or not re.fullmatch("[0-9a-f]{64}", doc["blake3_hex"])
                or doc["blake3_hex"] == initial["blake3_hex"]):
            raise RuntimeError(f"wrong rename candidate: {doc}")
        return src, fd, data
    except (OSError, ValueError) as error:
        raise RuntimeError("invalid marked WAL candidate") from error


def partial(before, manager, fixture, wal, snapshot, query, wait, children, mode):
    negative = mode == "no-receipt"
    pre = mode == "partial-before"
    original = sorted(before["windows"], key=lambda w: w["title"])
    target = original[1]
    ids = [w["id"] for w in original]
    handles = [w["handle"] for w in original]
    if ([w["title"] for w in original] != ["AeroGridFixture-0", "AeroGridFixture-1"]
            or len(set(handles)) != 2 or len(set(ids)) != 2):
        raise RuntimeError("expected two distinct original tiles")

    def sample():
        data = snapshot()
        if not data or any(data[k] != before[k] for k in ("area", "instance")):
            raise RuntimeError("lost original observer, output or fixture")
        windows = sorted(data["windows"], key=lambda w: w["title"])
        for w, old in zip(windows, original):
            if (any(w[k] != old[k] for k in ("id", "pid", "title", "frame"))
                    or w["changes"]["frame"] != old["changes"]["frame"]):
                raise RuntimeError(f"tile identity or geometry changed: {w}")
        return data["seq"], windows

    def focused():
        seq, windows = sample()
        if (seq > before["seq"] and windows[0]["focused"]
                and query("list-windows", "--focused", "--format", "%{window-id-native}") == str(handles[0])):
            return seq

    focus = wait("fixture 0 focused natively and by daemon", focused, children)
    query("workspace", "2")

    def state(previous, shows):
        seq, windows = sample()
        if seq <= previous:
            return None
        for w, old, shown in zip(windows, original, shows):
            if (w["minimized"] == shown or w["flags"] != (old["flags"] if shown else [True] * 3)
                    or w["changes"]["minimized"] != old["changes"]["minimized"] + 1 + int(shown)):
                return None
        return seq, windows

    def parked():
        pair = state(focus, (False, False))
        if not pair:
            return None
        doc = json.loads(wal.read_bytes())
        entries = doc["entries"]
        if (doc["daemon_pid"] == manager.pid and sorted(e["handle"] for e in entries) == sorted(handles)
                and all(e["pid"] == fixture.pid and e["hide_method"] == "WaylandMinimize" for e in entries)):
            return pair, doc

    (hidden, parked_windows), initial = wait("both original tiles hidden and journaled", parked, children)
    survivor, = [e for e in initial["entries"] if e["handle"] == target["handle"]]
    expected = initial["entries"] if negative else [survivor]
    log = wal.parent / "shell.log"

    def evidence(stage):
        text = log.read_text(errors="replace")
        events = [json.loads(line.split("AG-PARTIAL:", 1)[1])
                  for line in text.splitlines() if "AG-PARTIAL:" in line]

        def details(name):
            return [e["detail"] for e in events if e["stage"] == name]

        hides = {h["id"]: h["hide"] for h in details("hide")}
        holds, shows = details("hold"), details("show")
        if not holds or not shows:
            return None
        show, = shows
        session = {(e["bridge"], e["epoch"], e["floor"]) for e in events if e["stage"] != "connect"}
        (bridge, epoch, floor), = session
        if (details("connect") != [epoch] or not bridge or not epoch or not floor
                or any(not e["connected"] for e in events if e["stage"] in ("hide", "show", "hold", "send", "drop"))
                or set(hides) != set(ids) or any(not op["unhide"] or op["internal_id"] != uuid
                    or not 0 < hides[uuid] == op["hide"] < op["tx_gen"]
                    for op, uuid in [(show, ids[0])] + [(h, ids[1]) for h in holds])):
            raise RuntimeError(f"wrong bridge session or owned shows: {events}")
        batches, dropped = details("send"), details("drop")
        proofs = [b["ev"] for b in batches if "restored_hide" in b["ev"]]
        if (negative and proofs) or (not negative and dropped):
            raise RuntimeError("incorrect receipt injection")
        for b in batches:
            if b["bridge"] != bridge or b["epoch"] != epoch or b["batch"] <= floor:
                raise RuntimeError(f"stale receipt batch: {b}")
        rect = dict(zip(("x", "y", "width", "height"), original[0]["frame"]))
        for ev in proofs + dropped:
            if (ev["internal_id"] != ids[0] or ev["tx_gen"] < show["tx_gen"]
                    or ev["restored_hide"] != show["hide"] or ev["observed_rect"] != rect):
                raise RuntimeError(f"unexpected restoration proof: {ev}")
        sent = [b for b in batches if b["ev"]["internal_id"] == ids[0] and b["ev"]["tx_gen"] == show["tx_gen"]]
        if not sent or (negative and not dropped):
            return None
        receipt = dropped[0] if negative else sent[0]["ev"]
        batch = sent[0]["batch"]
        if (receipt["tx_gen"] != show["tx_gen"] or receipt.get("restored_hide") != show["hide"]
                or sent[0]["ev"]["observed_rect"] != rect):
            raise RuntimeError(f"unmatched receipt: {receipt}, {show}")
        if batch not in details("ack"):
            return None
        cuts = [json.loads(line.split("AG-CUT:", 1)[1]) for line in text.splitlines() if "AG-CUT:" in line]
        required = {"live": [], "armed": ["armed"], "fired": ["armed", "fired"]}[stage]
        if len(cuts) < len(required):
            return None
        if [c["stage"] for c in cuts] != required:
            raise RuntimeError(f"unexpected disconnect/reconnect: {cuts}")
        for cut in cuts:
            fired = cut["stage"] == "fired"
            if (cut["bridge"] != bridge or cut["connected"] or cut["armed"] == fired
                    or cut["id"] != ids[1] or cut["show"] != holds[-1]["tx_gen"]
                    or cut["hide"] != hides[ids[1]] or cut["minimized"] == fired
                    or cut["owned"] != ([] if fired else [ids[1]]) or cut["restored"] != int(fired)):
                raise RuntimeError(f"unexpected timer state: {cut}")
        if cuts and "AG-FRAMES:" not in text.rsplit("AG-CUT:", 1)[1]:
            return None
        return dict(bridge=bridge, epoch=epoch, batch=batch, receipt=receipt,
                    transmitted=sent[0]["ev"], held=holds[-1], cuts=cuts)

    with wal.open("rb") as prior, ExitStack() as stack:
        raw = prior.read()
        if json.loads(raw) != initial or not os.path.samefile(wal, prior.fileno()):
            raise RuntimeError("original WAL changed before return")
        marker = wal.with_name(wal.name + ".pending")
        if pre:
            if os.path.lexists(marker) or any(wal.parent.glob(f".{wal.name}.tmp.*")):
                raise RuntimeError("stale rename evidence before arming")
            # Include the final CLI call and all live probes in a single budget
            # shorter than kwin-prune.c's 20-second fail-closed timeout.
            cutoff = time.monotonic() + 15
            os.mkfifo(str(wal) + ".arm", 0o600)

        def live_wait(label, probe, timeout=15):
            return wait(label, probe, children, min(timeout, cutoff - time.monotonic()) if pre else timeout)

        query("workspace", "1")  # Last CLI command.
        live_wait("owned show withheld and control receipt " + ("dropped" if negative else "accepted"),
                  lambda: evidence("live"))
        deadline = time.monotonic() + 2

        def published():
            data = wal.read_bytes()
            doc = json.loads(data)
            if (doc["daemon_pid"] != manager.pid or len(doc["blake3_hex"]) != 64
                    or doc["wal_seq"] < initial["wal_seq"] or doc["entries"] not in (initial["entries"], expected)):
                raise RuntimeError(f"wrong published WAL: {doc}")
            if negative:
                if data != raw or not os.path.samefile(wal, prior.fileno()):
                    raise RuntimeError("WAL rewritten without restoration proof")
                if time.monotonic() < deadline:
                    return None
            elif doc["entries"] != expected:
                return None
            elif doc["wal_seq"] == initial["wal_seq"] or os.path.samefile(wal, prior.fileno()):
                raise RuntimeError("partial prune without newer sequence and replacement inode")
            return data

        candidate = None
        if pre:
            src, fd, data = live_wait("closed one-entry candidate blocked at rename",
                                      lambda: pending_candidate(wal, marker, manager.pid, initial, survivor, stack))
            candidate = dict(source=os.path.basename(src), inode=os.fstat(fd).st_ino, document=json.loads(data))
            published_bytes = raw
        else:
            published_bytes = live_wait("published exact retained entries", published)
        with wal.open("rb") as live:
            def verify():
                if pre and (os.readlink(marker) != src
                            or not os.path.samestat(os.stat(src, follow_symlinks=False), os.fstat(fd))
                            or os.pread(fd, len(data) + 1, 0) != data
                            or not os.path.samestat(wal.lstat(), os.fstat(prior.fileno()))):
                    raise RuntimeError("rename source or destination changed across cut")
                if (not os.path.samefile(wal, live.fileno()) or wal.read_bytes() != published_bytes
                        or os.pread(prior.fileno(), len(raw) + 1, 0) != raw):
                    raise RuntimeError("journal changed across cut")

            verify()
            fence, _ = live_wait("observer fence after WAL read", sample, 2)
            confirmed, middle = live_wait("fresh native split at WAL boundary",
                                          lambda: state(max(hidden, fence), (True, False)))
            live_wait("same live session at cut", lambda: evidence("live"), 2)
            if middle[1]["changes"] != parked_windows[1]["changes"]:
                raise RuntimeError("held tile changed")
            verify()
            if pre and time.monotonic() >= cutoff:
                raise TimeoutError("missed pre-rename kill deadline")
            manager.kill()
            if manager.wait(timeout=5) != -9:
                raise RuntimeError("expected daemon SIGKILL")
            children.remove(manager)
            verify()
            previous = confirmed
            for stage, timeout in (("armed", 3), ("fired", 7)):
                result = wait("disconnect timer " + stage, lambda: evidence(stage), children, timeout)
                fence, _ = wait("observer fence after " + stage, sample, children, 2)
                previous, windows = wait("native state after " + stage,
                                         lambda: state(max(previous, fence), (True, stage == "fired")), children, 2)
                if (windows[0] != middle[0]
                        or (stage == "armed" and windows[1]["changes"] != middle[1]["changes"])):
                    raise RuntimeError(f"unexpected native changes: {windows}")
                verify()
            print("KWin workspace SIGKILL:", json.dumps(dict(
                daemon_pid=manager.pid, exit_code=manager.returncode, seq=[focus, hidden, confirmed, previous],
                inodes=[os.fstat(f.fileno()).st_ino for f in (prior, live)],
                mode=mode, handles=handles, original=original, hidden=parked_windows, split=middle,
                restored=windows, wal_seq=[initial["wal_seq"], json.loads(published_bytes)["wal_seq"]],
                retained=len(json.loads(published_bytes)["entries"]), candidate=candidate, **result)), flush=True)
