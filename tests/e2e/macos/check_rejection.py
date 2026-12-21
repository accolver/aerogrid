"""Check both signed fixtures before launching the supported one in Aqua."""
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile


def check(folder, screens):
    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp) / "frames.json"
        for mode, count in (("single", 1), ("multi", 3)):
            contents = Path(folder) / mode / "AeroGridFixture.app/Contents"
            app = contents / "MacOS/AeroGridFixture"
            for args in ([], [report], ["--empty-desktop"]):
                if args and count == screens:
                    continue
                result = subprocess.run([app, *args], capture_output=True, text=True, timeout=10)
                expected = f"Fixture requires {count} screen(s) and a report path"
                if result.returncode != 2 or expected not in result.stderr or report.exists():
                    raise RuntimeError(f"Unexpected fixture rejection: {result!r}")
            info = plistlib.loads((contents / "Info.plist").read_bytes())
            if info["CFBundleIdentifier"] != f"io.aerogrid.test.fixture.{mode}":
                raise RuntimeError(f"Incorrect {mode} fixture identity")
    print("PASS: unsupported fixture launches rejected without crashing")


if __name__ == "__main__":
    check(sys.argv[1], {"single": 1, "multi": 3}[sys.argv[2]])
