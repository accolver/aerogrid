"""Manual #200 reproduction. Only allowlisted evidence goes to the Actions log."""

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
TIMING = (
    rf"x11_wal_us: plan={NUMBER} seq={NUMBER} in_first32={BOOL} queue={STAMP} "
    rf"locked={STAMP} rename={STAMP} renamed={result(BOOL)} returned={WRITER} "
    rf"wait={STAMP} verdict={VERDICT} hide_dispatch={STAMP}"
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
    r"test result: ok\. ([0-9]+) passed; 0 failed; 0 ignored; 0 measured; "
    r"0 filtered out; finished in [0-9]+(?:\.[0-9]+)?s"
)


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
    for block in blocks:
        lines = block.splitlines()
        summaries = [s for s in lines if s.startswith("test result:")]
        if len(summaries) != 1 or not (passed := PASS.fullmatch(summaries[0])):
            return None
        if workspace:
            counts = [s for s in lines if re.fullmatch(r"running [0-9]+ tests?", s)]
            if (len(counts) != 1 or counts[0].split()[1] != passed[1]
                    or lines.index(counts[0]) > lines.index(summaries[0])):
                return None
            if not lines[0].startswith("tests/l5_linux_x11_e2e.rs ("):
                continue
        if passed[1] != "49":
            return None
        found.append(summaries[0])
    return found[0] if len(found) == 1 else None


def main(suite):
    workspace = suite == "x11-workspace"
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
