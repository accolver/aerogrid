"""Manual #260 repeat. Only the filtered first failure leaves the runner."""

import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile

import desktop


CHECKPOINTS = (
    "real single display",
    "two native IDs adopted and tiled with 8px gaps",
    "AG-DROP-MINIMIZE:true",
    "peer fills released tile after lost minimize",
    "AG-DROP-MINIMIZE:false",
    "two tiles after lost unminimize",
    "initial workspace event",
    "native and CLI focus agree",
    "native focus transferred to the other tile",
    "workspace change event",
    "journal and native hide evidence for both windows",
    "same-stream refresh of owned hides",
    "both owned hides return after refresh",
    "both tiles hidden again",
    "same-stream Hello during disable",
    "disable refresh restores both frames and prunes WAL",
    "re-enable hides both tiles under fresh WAL",
    "inactive config replayed before disconnect timer",
    "fast reconnect restores owned tiles and prunes WAL",
    "re-hide after disabled reconnect",
    "visible Hello followed by both delayed Hidden replies",
    "delayed Hidden restores both tiles and prunes WAL",
    "re-hide after delayed acknowledgements",
    "GNOME bridge exported=False",
    "disable restores hidden frames",
    "GNOME bridge exported=True",
    "same daemon re-hides after bridge reload",
    "new workspace 1 event",
    "same frames, flags and native focus after unhide",
    "visible tiles pruned from journal",
    "new workspace 2 event",
    "fresh journal and native re-hide",
    "fresh hidden observation immediately before SIGKILL",
    "observer available after daemon exit",
    "both original frames restored after SIGKILL",
)

# No writable host mounts. Keep Shell, daemon and fixture logs inside the
# disposable container. The original harness owns both the session and timeout.
SESSION = r"""
export AEROGRID_MINIMIZE_REFRESH=1 AEROGRID_TOOLKIT=gtk
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export AEROGRID_DIAGNOSTICS="$work/observations"
mkdir "$AEROGRID_DIAGNOSTICS"
status=0
bash tests/e2e/linux-wayland/run-compositor.sh gnome >"$work/progress" 2>/dev/null || status=$?
grep -E '^(GNOME Shell |PASS: )' "$work/progress" || true
file=$AEROGRID_DIAGNOSTICS/failure.json
if [[ -f $file ]]; then
    printf 'REPORT: '
    head -c 65537 "$file"
fi
exit "$status"
"""


def session():
    args = ["docker", "run", "--rm", "--network", "none", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges"]
    for path in ("tests/e2e", "target/debug/aerogrid-daemon", "target/debug/aerogrid-settings",
                 "target/debug/aerogrid"):
        args.extend(["-v", f"{Path(__file__).resolve().parents[2] / path}:/workspace/{path}:ro"])
    return subprocess.run([*args, "aerogrid-gnome48", "bash", "-ec", SESSION],
                          stdout=subprocess.PIPE, check=False)


def fields(source, **schema):
    return {k: source[k] for k, kind in schema.items() if type(source.get(k)) is kind}


def observation(key, source):
    if source in ("missing", "oversize", "oversized", "unreadable"):
        return source
    if not isinstance(source, dict):
        return "unreadable"
    if key == "bridge":
        try:
            with tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp)
                trace = json.dumps(source, separators=(",", ":"))
                (work / "rehide-live.json").write_text(trace)
                return desktop.rehide_trace(work)
        except (OSError, RecursionError):
            return "unreadable"
    if key == "native":
        sample = fields(source, seq=int)
        items, schema = "windows", dict(id=int, focused=bool, minimized=bool)
    else:
        sample = fields(source, wal_seq=int, same_daemon=bool, total_entries=int)
        items, schema = "entries", dict(handle=int, wayland_minimize=bool)
    entries = source.get(items)
    if not isinstance(entries, list) or len(entries) > 2:
        return "unreadable"
    sample[items] = []
    for entry in entries:
        if not isinstance(entry, dict):
            return "unreadable"
        row = fields(entry, **schema)
        frame = entry.get("frame")
        if key == "native" and isinstance(frame, list) and len(frame) == 4 and all(type(x) is int for x in frame):
            row["frame"] = frame
        sample[items].append(row)
    return sample


def filtered(raw):
    """Retain bounded observations and a workspace enum, never raw CLI output."""
    if len(raw) > 65536:
        return {"report_status": "oversized"}
    if not raw:
        return {"report_status": "missing"}
    try:
        data = json.loads(raw)
    except (ValueError, RecursionError):
        return {"report_status": "unreadable"}
    if not isinstance(data, dict):
        return {"report_status": "unreadable"}
    result = fields(data, before_seq=int, first_hide_seq=int, shown_seq=int, after_wal_seq=int)
    if data.get("focused_workspace") in ("1", "2", "other"):
        result["focused_workspace"] = data["focused_workspace"]
    result["wal_timings"] = desktop.wal_evidence(data.get("wal_timings", []))
    result["hide_decisions"] = desktop.hide_decisions(data.get("hide_decisions", []))
    for key in ("native", "journal", "bridge"):
        result[key] = observation(key, data.get(key, "missing"))
    return result


def repeat(output, launch=session):
    output.mkdir(mode=0o700)
    for attempt in range(1, 11):
        print(f"GNOME 48 GTK refresh {attempt}/10", flush=True)
        run = launch()
        progress, report, raw = run.stdout.partition(b"REPORT: ")
        lines = progress.decode(errors="replace").splitlines()
        versions = [line for line in lines if line.startswith("GNOME Shell ")]
        labels = (re.sub(r"^AG-DROP-MINIMIZE:[0-9]+:", "AG-DROP-MINIMIZE:", line[6:])
                  for line in lines if line.startswith("PASS: "))
        passed = [label for label in labels if label in CHECKPOINTS]
        valid = len(versions) == 1 and re.fullmatch(r"GNOME Shell 48(?:\.[0-9]{1,3}){1,2}", versions[0])
        if run.returncode or report or not valid or tuple(passed) != CHECKPOINTS:
            folder = output / f"attempt-{attempt:02d}"
            folder.mkdir()
            evidence = dict(attempt=attempt, exit_code=run.returncode,
                            shell=versions[0] if valid else None, passed=passed[:len(CHECKPOINTS)])
            evidence.update(filtered(raw))
            (folder / "failure.json").write_text(json.dumps(evidence))
            print(f"Failed or incomplete attempt {attempt}; {len(passed)} checkpoints observed")
            return 1
        print(f"{versions[0]}: final re-hide and SIGKILL recovery passed")
    return 0


if __name__ == "__main__":
    sys.exit(repeat(Path(sys.argv[1])))
