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
    r"test result: ok\. 49 passed; 0 failed; 0 ignored; 0 measured; "
    r"0 filtered out; finished in [0-9.]+s"
)


def evidence(output):
    # Rust Debug escapes the trace strings inside the same panic as the full
    # recovery journal. Never print the surrounding line, even on parse errors.
    text = output.replace(r"\n", "\n").replace(r'\"', '"')
    for i, match in enumerate(EVIDENCE.finditer(text)):
        if i == 96:
            break
        yield match.group()


def main(suite):
    flags = {"x11-default": [], "x11-all-features": ["--all-features"]}[suite]
    cmd = ["cargo", "test", "--locked", "--workspace", *flags, "--test", "l5_linux_x11_e2e"]
    for attempt in range(1, 6):
        print(f"Suite {attempt}/5: {' '.join(cmd)}", flush=True)
        run = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                             text=True, errors="replace")
        summaries = [s for s in run.stdout.splitlines() if s.startswith("test result:")]
        if run.returncode or len(summaries) != 1 or not PASS.fullmatch(summaries[0]):
            print(f"Failed or incomplete suite (cargo status {run.returncode})")
            for row in evidence(run.stdout):
                print(row)
            return run.returncode or 1
        print(summaries[0])
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
