"""Manual #200 reproduction. Only allowlisted evidence goes to the Actions log."""

import os
from pathlib import Path
import re
import subprocess
import sys

NUMBER = r"[0-9]{1,20}"
STAMP = rf"(?:None|Some\({NUMBER}\))"
BOOL = r"(?:true|false)"
VISIBLE = rf"(?:None|Some\({BOOL}\))"


def result(values):
    return rf"(?:None|Some\(\({NUMBER}, (?:{values})\)\))"


WRITER = result('"ok"|"cancelled"|"prepare_error"|"write_error"')
VERDICT = result('"ack"|"superseded"|"write_error"|"join_error"|"deadline"')
RETRY = (rf"(?:None|Some\((?:Exhausted|(?:Final)?Dispatched|"
         rf"(?:Timeout)?Scheduled\(SimInstant\({NUMBER}\)\))\))")
SCHED = (
    rf" sched=(?:incomplete|complete pre_ns={NUMBER} post_ns={NUMBER} bracket_ns={NUMBER} "
    rf"(?:schedstat=unavailable|cpu_ns={NUMBER} rq_ns={NUMBER} slices={NUMBER}) "
    rf"(?:switches=unavailable|voluntary={NUMBER} involuntary={NUMBER}))"
)
TIMING = (
    rf"x11_wal_us: plan={NUMBER} seq={NUMBER} in_first32={BOOL}(?: reused={BOOL})? queue={STAMP} "
    rf"locked={STAMP} rename={STAMP} renamed={result(BOOL)} returned={WRITER} "
    rf"wait={STAMP} verdict={VERDICT} hide_dispatch={STAMP}(?:{SCHED})?"
    r'(?=$|"(?=, |\]|$))'
)
EVIDENCE = re.compile(
    rf"{TIMING}|x11_wal_us: busy"
    rf"|x11_last_wal_error: plan={NUMBER} seq={NUMBER} failure=(?:Deadline|Write|Worker)"
    rf"|x11_worker: hide_gen={NUMBER} hide_result=(?:unmapped|minimized) verified_show={STAMP}"
    rf"|x11_plan: {STAMP} pending_hide={result(BOOL)} retry={RETRY}"
    rf"|turn {NUMBER}: expected hidden=\[{NUMBER}(?:, {NUMBER})?\], "
    rf"tiles=\[{VISIBLE}, {VISIBLE}\], control={VISIBLE}, split={BOOL}, full={BOOL}"
    rf"|left={VISIBLE}, right={VISIBLE}, control={VISIBLE}"
    rf"|wal_seq: {NUMBER}\b"
    r"|^---- [a-zA-Z0-9_:]{1,160} stdout ----$",
    re.MULTILINE,
)
PASS = re.compile(
    r"test result: ok\. ([0-9]+) passed; 0 failed; ([01]) ignored; 0 measured; "
    r"0 filtered out; finished in [0-9]+(?:\.[0-9]+)?s"
)
LOCK_FIXTURE = ('test runtime_lock_test::blocked_reload_daemon ... ignored, v0.5.0 L5 #191: '
                'started by the disposable blocked-reload compositor fixture')
DAEMON = re.compile(r'unittests src/main\.rs \((?:[^()]+/)?aerogrid_daemon-[0-9a-f]+\)')


def evidence(output):
    # Rust Debug escapes the trace strings inside the same panic as the full
    # recovery journal. Never print the surrounding line, even on parse errors.
    text = output.replace(r"\n", "\n").replace(r'\"', '"')
    for i, match in enumerate(EVIDENCE.finditer(text)):
        if i == 96:
            break
        yield match.group()


def x11_summary(output, workspace):
    # Cargo writes target headers to stderr and libtest writes to stdout.
    # Keep them ordered so another binary's success cannot fill a missing result.
    blocks = re.split(r"(?m)^ *Running ", output)[1:] if workspace else [output]
    found = []
    fixture_seen = False
    for block in blocks:
        lines = block.splitlines()
        summaries = [s for s in lines if s.startswith("test result:")]
        if len(summaries) != 1 or not (passed := PASS.fullmatch(summaries[0])):
            return None
        ignored = int(passed[2])
        ignored_rows = [s for s in lines if s.startswith("test ") and " ... ignored" in s]
        if len(ignored_rows) != ignored:
            return None
        if ignored:
            # #191 launches this entry point only inside a disposable compositor.
            if (not workspace or fixture_seen or not DAEMON.fullmatch(lines[0])
                    or ignored_rows != [LOCK_FIXTURE]):
                return None
            fixture_seen = True
        if workspace:
            counts = [s for s in lines if re.fullmatch(r"running [0-9]+ tests?", s)]
            if (len(counts) != 1 or counts[0].split()[1] != str(int(passed[1]) + ignored)
                    or lines.index(counts[0]) > lines.index(summaries[0])
                    or (ignored and not lines.index(counts[0]) < lines.index(LOCK_FIXTURE)
                        < lines.index(summaries[0]))):
                return None
            if not lines[0].startswith("tests/l5_linux_x11_e2e.rs ("):
                continue
        if passed[1] != "49":
            return None
        found.append(summaries[0])
    return found[0] if len(found) == 1 else None


def mount_summary(line):
    # Never retain mount sources, paths or arbitrary option values.
    fields = line.split()
    if len(fields) != 2 or fields[0] not in {
            'ext4', 'ext3', 'xfs', 'btrfs', 'tmpfs', 'overlay', 'zfs', 'fuseblk'}:
        return 'unavailable'
    allowed = {'ro', 'rw', 'sync', 'async', 'dirsync', 'lazytime', 'relatime',
               'noatime', 'nodiratime', 'strictatime', 'discard', 'nobarrier',
               'data=journal', 'data=ordered', 'data=writeback', 'journal_async_commit'}
    return fields[0] + ' flags=' + ','.join(sorted(allowed.intersection(fields[1].split(','))))


def cpu_quota(membership, root):
    # Only report the process's own unified cgroup, not an unrelated root quota.
    with membership.open('rb') as stream:
        data = stream.read(4097)
    groups = [line[4:] for line in data.splitlines() if line.startswith(b'0::/')]
    if (len(data) > 4096 or not data.endswith(b'\n') or len(groups) != 1
            or groups[0].startswith(b'/') or b'..' in groups[0].split(b'/')):
        return 'unavailable'
    with (root / os.fsdecode(groups[0]) / 'cpu.max').open('rb') as stream:
        value = stream.read(64).decode('ascii')
    if not re.fullmatch(rf'(?:max|{NUMBER}) [1-9][0-9]{{0,19}}\n', value):
        return 'unavailable'
    return value.strip()


def host_context():
    mount = quota = 'unavailable'
    try:
        # Rust temp_dir() uses TMPDIR or /tmp on Linux, not RUNNER_TEMP.
        info = subprocess.run(['findmnt', '-rn', '-o', 'FSTYPE,OPTIONS', '-T',
                               os.environ.get('TMPDIR', '/tmp')],
                              capture_output=True, text=True, timeout=5, check=True)
        mount = mount_summary(info.stdout)
    except (OSError, ValueError, subprocess.SubprocessError):
        pass
    try:
        quota = cpu_quota(Path('/proc/self/cgroup'), Path('/sys/fs/cgroup'))
    except (OSError, ValueError):
        pass
    print(f'fixture_temp_fs={mount} process_cpu.max={quota}')


def main(suite):
    workspace = suite in ('x11-workspace', 'x11-workspace-sched')
    if suite == 'x11-workspace-sched':
        host_context()
    cmd = ["cargo", "test", "--locked", "--workspace"]
    if workspace:
        cmd.append("--all-targets")
    else:
        cmd.extend({"x11-default": [], "x11-all-features": ["--all-features"]}[suite])
        cmd.extend(["--test", "l5_linux_x11_e2e"])
    limit = 3 if workspace else 5
    for attempt in range(1, limit + 1):
        print(f"Suite {attempt}/{limit}: {' '.join(cmd)}", flush=True)
        run = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                             env={**os.environ, 'AEROGRID_L5_X11_SCHED':
                                  '1' if suite == 'x11-workspace-sched' else '0'},
                             text=True, errors="replace")
        output = re.sub(r"\x1b\[[0-9;]*m", "", run.stdout)
        summary = x11_summary(output, workspace)
        if run.returncode or not summary:
            print(f"Failed or incomplete suite (cargo status {run.returncode})")
            blocks = re.split(r"(?m)^ *Running ", output)[1:] if workspace else [output]
            for block in blocks:
                if not workspace or block.startswith("tests/l5_linux_x11_e2e.rs ("):
                    for row in evidence(block):
                        print(row)
                    break
            return run.returncode or 1
        print("l5_linux_x11_e2e:", summary)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
