"""Exercise the native Rust WindowServer adapter without an Accessibility grant."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from desktop import close, wait


def smoke(app, probe):
    with tempfile.TemporaryDirectory() as folder:
        report = Path(folder) / "frames.json"
        fixture = subprocess.Popen([app, report])
        try:
            def read_ids():
                windows = json.loads(report.read_text())["windows"]
                if len(windows) == 2 and all(w["pid"] == fixture.pid and not w["minimized"]
                                             for w in windows):
                    return [str(w["id"]) for w in windows]
                return None

            ids = wait("two visible AppKit windows", read_ids, [fixture])

            def observe():
                return subprocess.check_output(
                    [probe, str(fixture.pid), *ids], text=True, timeout=3
                ).strip().split()

            def both_visible():
                start, state = observe()
                return start if state == "visible" else None

            identity = wait("both native IDs on layer zero", both_visible, [fixture])
            Path(str(report) + ".withdraw").touch()
            wait("first ID withdrawn, control still present with same process identity",
                 lambda: observe() == [identity, "absent"], [fixture])
        finally:
            close(fixture)


if __name__ == "__main__":
    smoke(*sys.argv[1:])
