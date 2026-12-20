"""Native modal replay on one disposable GNOME Shell and one live daemon."""

import json
import os
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from desktop import close, wait


def output(*args):
    return subprocess.check_output(args, text=True, timeout=5, stderr=subprocess.STDOUT).strip()


def run(pid, binaries):
    work = Path(os.environ["XDG_RUNTIME_DIR"])

    def check_shell():
        owner = output("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                       "--object-path", "/org/freedesktop/DBus", "--method",
                       "org.freedesktop.DBus.GetConnectionUnixProcessID", "org.gnome.Shell")
        if owner != f"(uint32 {pid},)":
            raise RuntimeError(f"Unexpected Shell owner: {owner}")

    check_shell()
    if (os.environ.get("AEROGRID_MODAL") != "1" or os.environ.get("GSETTINGS_BACKEND") != "keyfile"
            or os.environ.get("XDG_CONFIG_HOME") != str(work.parent / "config")
            or work != work.resolve() or not work.match("/tmp/aerogrid-test.????????/run")
            or "--headless" not in Path(f"/proc/{pid}/cmdline").read_bytes().decode().split("\0")):
        raise RuntimeError("Expected private headless session")

    cfg = work / "modal.toml"
    cfg.write_text("""config-version = 2
[mode.main.binding]
alt-s = 'mode first'
[mode.first.binding]
h = 'mode second'
[mode.second.binding]
j = 'mode main'
""")
    daemon = subprocess.Popen([binaries / "aerospaced", "--backend", "gnome", "--config-path", cfg,
                               "--socket", os.environ["AEROSPACE_SOCKET"], "--wal-path", work / "recovery.json"])
    serial = 0
    seen = set()

    def sample():
        return json.loads((work / "frames.json").read_text())

    def expect(label, mode, depth, key=None):
        nonlocal serial
        check_shell()
        before = sample()["seq"]
        if key:
            serial += 1
            pending = work / "key.tmp"
            pending.write_text(key)
            pending.replace(work / "key")

        def matches():
            state = sample()
            if (state["seq"] <= before or state["serial"] != serial or not state["ready"]
                    or state["depth"] != depth or state["main"] != (mode == "main")
                    or state["grabbed"] != bool(depth) or state["focused"] != bool(depth)
                    or (state["grab"] in seen | {0} if depth else state["grab"] != 0)):
                return None
            if output(binaries / "aerospace", "list-modes", "--current") == mode:
                return state

        actual = wait(label, matches, [daemon])
        if depth:
            seen.add(actual["grab"])

    def bridge(enabled):
        check_shell()
        extensions = ["observer@aerogrid.test"]
        if enabled:
            extensions.append("aerospace-rs@aerospace-rs.io")
        output("gsettings", "set", "org.gnome.shell", "enabled-extensions", str(extensions))

        def exported():
            xml = output("gdbus", "introspect", "--session", "--dest", "org.gnome.Shell",
                         "--object-path", "/org/aerospace_rs/GnomeBridge")
            return ("org.aerospace_rs.GnomeBridge" in xml) == enabled

        wait(f"bridge exported={enabled}", exported, [daemon])

    try:
        expect("main accelerator installed", "main", 0)
        expect("Alt+S enters first modal", "first", 1, "enter")
        bridge(False)
        expect("disable drops grab while daemon retains first", "first", 0)
        bridge(True)
        expect("replacement grabs a new modal actor", "first", 1)
        expect("bare H reaches replacement and enters second", "second", 1, "next")
        expect("unbound Escape releases modal and restores main", "main", 0, "exit")
        expect("recovered Alt+S enters first again", "first", 1, "enter")
        expect("final Escape restores main", "main", 0, "exit")
        check_shell()
    finally:
        close(daemon)


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
