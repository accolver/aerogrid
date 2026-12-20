"""Shared, bounded diagnostics for private GNOME and KWin workloads."""

import os
import select
import subprocess
import time


LIMIT = 64 * 1024


def inspect(cli, *args):
    # Bound both bytes and elapsed time, even for a child that never closes stdout.
    with subprocess.Popen([cli, *args], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
        deadline = time.monotonic() + 1
        raw = bytearray()
        try:
            while True:
                left = deadline - time.monotonic()
                if left <= 0 or not select.select([child.stdout], [], [], left)[0]:
                    raise TimeoutError
                chunk = os.read(child.stdout.fileno(), LIMIT + 1 - len(raw))
                if not chunk:
                    break
                raw.extend(chunk)
                if len(raw) > LIMIT:
                    raise ValueError("oversize CLI response")
            if child.wait(timeout=max(0, deadline - time.monotonic())):
                raise subprocess.CalledProcessError(child.returncode, args)
            return raw.decode().strip()
        finally:
            if child.poll() is None:
                child.kill()


def checkpoint_summary(checkpoints):
    def counters(source, keys):
        return {key: source[key] for key in keys
                if type(source.get(key)) is int
                and (-1 if key == "previous_wal" else 0) <= source[key] < 2**64}

    evidence = counters(checkpoints, (
        "before_seq", "first_hide_seq", "shown_seq", "after_wal_seq", "pair",
        "switches", "seq", "wal_seq", "previous_seq", "previous_wal", "last_pair_seq",
        *(f"reload_{cycle}_{stage}_seq" for cycle in (1, 2)
          for stage in ("parked", "fence", "shown", "rehidden"))))
    seconds = checkpoints.get("seconds")
    if type(seconds) in (float, int) and 0 <= seconds < 2**64:
        evidence["seconds"] = seconds
    workspace = checkpoints.get("workspace")
    if type(workspace) in (str, int) and workspace in ("1", "2", 1, 2):
        evidence["workspace"] = int(workspace)
    for name in ("daemon", "compositor"):
        metrics = checkpoints.get(name)
        if isinstance(metrics, dict):
            evidence[name] = counters(metrics, ("private_KiB", "pss_KiB", "rss_KiB", "fds", "tasks"))
    return evidence


def logical_summary(evidence, cli, fixture_pid):
    loaded = isinstance(fixture_pid, set)
    try:
        fields = "%{window-id-native}|%{workspace}|%{window-layout}"
        scope = [] if loaded else ["--pid", str(fixture_pid)]
        if loaded:
            fields = "%{app-pid}|" + fields
        rows = inspect(cli, "list-windows", "--monitor", "all", *scope, "--format", fields)
        layouts = {"h_tiles", "v_tiles", "h_accordion", "v_accordion", "floating",
                   "fullscreen", "minimized", "hidden", "popup"}
        logical = []
        for row in rows.splitlines():
            if loaded:
                pid, _, row = row.partition("|")
                if int(pid) not in fixture_pid:
                    continue
            handle, ws, layout = row.split("|")
            logical.append({"id": int(handle), "workspace": ws if ws in ("1", "2") else "other",
                            "layout": layout if layout in layouts else "other"})
            if len(logical) > 100:
                raise ValueError("oversize window list")
        evidence["logical"] = logical
        focused = inspect(cli, "list-workspaces", "--focused", "--format", "%{workspace}")
        evidence["focused_workspace"] = focused if focused in ("1", "2") else "other"
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        evidence["cli_error"] = type(error).__name__
