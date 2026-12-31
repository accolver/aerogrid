"""Unprivileged Debian package transactions against two built source trees."""

import fcntl
import os
from pathlib import Path
import select
import shutil
import signal
import struct
import subprocess as sp
import sys
import tempfile
import time
from contextlib import contextmanager


CURRENT = Path(__file__).resolve().parents[3]
BRIDGES = {
    Path("gnome-shell/extensions/aerogrid@aerogrid.io") / name:
    Path("bridges/gnome-shell") / name
    for name in ("metadata.json", "extension.js", "compat.js", "protocol.js")
}
BRIDGES.update({
    Path("kwin/scripts/aerogrid") / name: Path("bridges/kwin-plasma6") / name
    for name in ("metadata.json", "contents/ui/main.qml")
})
PAYLOAD = {
    Path("bin/aerogrid"): Path("target/release/aerogrid"),
    Path("bin/aerogrid-daemon"): Path("target/release/aerogrid-daemon"),
    Path("lib/systemd/user/aerogrid.service"): Path("packaging/linux/aerogrid.service"),
    Path("share/xsessions/aerogrid.desktop"): Path("packaging/linux/aerogrid.desktop"),
    **{Path("share") / name: src for name, src in BRIDGES.items()},
}
SETTINGS = {
    Path("bin/aerogrid-settings"): Path("target/release/aerogrid-settings"),
    Path("share/applications/org.aerogrid.Settings.desktop"):
        Path("packaging/linux/org.aerogrid.Settings.desktop"),
}
OPTIONAL_ICON = (
    Path("share/icons/hicolor/scalable/apps/aerogrid.svg"),
    Path("docs/assets/aerogrid.svg"),
)
CONFIG = b"""config-version = 2
[mode.main.binding]
cmd-h = []
alt-minus = 'resize smart -50'
alt-equal = 'resize smart +50'
alt-shift-s = 'mode service'
[mode.service.binding]
esc = ['reload-config', 'mode main']
"""


def run(*args, **kwargs):
    return sp.run(args, check=True, text=True, stdout=sp.PIPE, timeout=60, **kwargs).stdout.strip()


def check(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def package(source, work, version):
    build = work / version
    build.mkdir()
    for name in ("packaging", "bridges", "target"):
        (build / name).symlink_to(source / name)
    if (source / "docs").exists():
        (build / "docs").symlink_to(source / "docs")
    shutil.copytree(source / "packaging/linux/debian", build / "debian")
    # Use local test revisions even when the checkout has a release changelog.
    (build / "debian/changelog").write_text(
        f"aerogrid ({version}) unstable; urgency=medium\n\n"
        "  * Local lifecycle fixture.\n\n"
        " -- Fixture <test@example.invalid>  Thu, 01 Jan 2026 00:00:00 +0000\n"
    )
    run("make", "-f", "debian/rules", "override_dh_auto_install", cwd=build)
    stage = build / "debian/aerogrid"
    (stage / "DEBIAN").mkdir()
    binaries = ["debian/aerogrid/usr/bin/aerogrid", "debian/aerogrid/usr/bin/aerogrid-daemon"]
    if (source / "crates/aero-settings").is_dir():
        binaries.append("debian/aerogrid/usr/bin/aerogrid-settings")
    run("dpkg-shlibdeps", *binaries, cwd=build)
    run("dpkg-gencontrol", "-Pdebian/aerogrid", "-Vmisc:Depends=", cwd=build)
    deb = build / "aerogrid.deb"
    run("dpkg-deb", "--root-owner-group", "-Zgzip", "--build", stage, deb)
    depends = run("dpkg-deb", "-f", deb, "Depends")
    check("libc6" in depends, depends)
    print(version, depends, flush=True)
    return deb


@contextmanager
def process(*args, exits=(0,)):
    child = sp.Popen(args, start_new_session=True, stdout=sp.PIPE)
    clean = False
    try:
        yield child
        check(child.poll() is None, args)
        child.terminate()
        code = child.wait(timeout=8)
        check(code in exits, f"{args} exited {code}")
        try:
            os.killpg(child.pid, 0)
        except ProcessLookupError:
            clean = True
            return
        raise RuntimeError(f"surviving child of {args}")
    finally:
        if not clean:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        child.wait(timeout=5)
        child.stdout.close()


def ready_line(child):
    check(select.select([child.stdout], [], [], 10)[0], child.args)
    line = os.read(child.stdout.fileno(), 4096)
    check(line.endswith(b"\n"), line)
    return line.decode().strip()


def xauthority(path):
    # FamilyWild, empty address/display: -displayfd picks a free number later.
    fields = (b"", b"", b"MIT-MAGIC-COOKIE-1", os.urandom(16))
    path.write_bytes(b"\xff\xff" + b"".join(struct.pack(">H", len(s)) + s for s in fields))
    path.chmod(0o600)
    os.environ["XAUTHORITY"] = str(path)


def session(usr, home, source):
    cli = usr / "bin/aerogrid"
    print(run(cli, "--version"), flush=True)
    for _ in range(2):
        for target in ("gnome", "kde"):
            run(cli, "install-bridge", target)
        verify_bridges(home, source)

    with process(usr / "bin/aerogrid-daemon", "--backend", "x11",
                 "--socket", os.environ["AEROGRID_SOCKET"]) as daemon:
        deadline = time.monotonic() + 10
        while True:
            check(daemon.poll() is None, "daemon exited before IPC readiness")
            result = sp.run([cli, "config", "--config-path"], capture_output=True,
                            text=True, timeout=2)
            if result.returncode == 0:
                break
            check(time.monotonic() < deadline, result.stderr)
        check(result.stdout.strip() == str(home / ".aerogrid.toml"), result.stdout)
        run(cli, "reload-config")
        for mode, key, expected in (("main", "cmd-h", "main"),
                                    ("main", "alt-shift-s", "service"),
                                    ("service", "esc", "main")):
            run(cli, "trigger-binding", "--mode", mode, key)
            check(run(cli, "list-modes", "--current") == expected, key)
    with Path(os.environ["AEROGRID_SOCKET"]).with_name("s.lock").open() as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)


def verify_bridges(home, source):
    data = home / ".local/share"
    installed = {
        path.relative_to(data)
        for tree in ("gnome-shell/extensions/aerogrid@aerogrid.io",
                     "kwin/scripts/aerogrid")
        for path in (data / tree).rglob("*")
        if path.is_symlink() or not path.is_dir()
    }
    check(installed == BRIDGES.keys(), installed ^ BRIDGES.keys())
    for name, src in BRIDGES.items():
        path = data / name
        check(not path.is_symlink() and path.read_bytes() == (source / src).read_bytes(), path)


def deb_pair(root, debs):
    packages = {}
    versions = {}
    for index, deb in enumerate(debs):
        check(run("dpkg-deb", "-f", deb, "Package") == "aerogrid", deb)
        depends = run("dpkg-deb", "-f", deb, "Depends")
        check({"libc6", "libgcc-s1", "init-system-helpers"} <=
              {term.strip().split()[0] for term in depends.split(",") if term.strip()}, depends)
        run("dpkg-deb", "-I", deb, "postinst", "postrm")
        version = run("dpkg-deb", "-f", deb, "Version")
        if index:
            run("dpkg", "--compare-versions", next(iter(versions)), "lt", version)
        name = f"{index}.deb"
        shutil.copy(deb, root / name)
        packages[version] = "/" + name
        # Recreate the source layout for the shared checks, using the actual
        # stripped package binaries rather than the pre-debhelper Cargo output.
        extracted = root.parent / f"expected-{index}"
        run("dpkg-deb", "-x", deb, extracted)
        # A pre-Settings baseline has neither the helper nor its launcher.
        settings = index or any((extracted / "usr" / path).exists() for path in SETTINGS)
        payload = PAYLOAD | SETTINGS if settings else PAYLOAD
        for path, src in payload.items():
            (extracted / src).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(extracted / "usr" / path, extracted / src)
        icon_dest, icon_src = OPTIONAL_ICON
        if (extracted / "usr" / icon_dest).exists():
            (extracted / icon_src).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(extracted / "usr" / icon_dest, extracted / icon_src)
        versions[version] = extracted
    return packages, versions


def transaction(dpkg, action, target):
    if dpkg[0] == "dpkg":
        print(run(*dpkg, action, target), flush=True)
        return
    # No X11 or session bus addresses in maintainer scripts. Paths are guest-local.
    env = dict(PATH=os.environ["PATH"], LC_ALL="C", HOME="/root", TMPDIR="/tmp")
    result = sp.run([*dpkg, action, target], text=True, capture_output=True, env=env, timeout=60)
    print(result.stdout.strip(), flush=True)
    print(result.stderr, end="", file=sys.stderr)
    result.check_returncode()
    # Generated scripts explicitly tolerate helper failure with `|| true`.
    for line in result.stderr.splitlines():
        check(line.startswith("dpkg: warning: downgrading aerogrid ") or
              line in {f"dpkg: warning: while removing aerogrid, directory '/usr/{d}' "
                       "not empty so not removed" for d in ("bin", "lib")}, line)


def lifecycle(work, old, debs=()):
    if debs:
        from debhelper_root import prepare
        proot = shutil.which("proot")
        check(proot, "install proot first")
    root = work / "root"
    usr = root / "usr"
    db = root / "var/lib/dpkg"
    db.mkdir(parents=True)
    # Only dependency records, never copy host triggers or maintainer scripts.
    (db / "info").mkdir()
    arch = run("dpkg", "--print-architecture")
    dependencies = (f"libc6:{arch}", f"libgcc-s1:{arch}")
    if debs:
        check(arch == "amd64", arch)
        dependencies += ("init-system-helpers",)
    (db / "status").write_text(run("dpkg-query", "-s", *dependencies) + "\n")
    for binary in dependencies:
        (db / "info" / f"{binary}.list").write_text("/.\n")
    dpkg = ["dpkg", f"--root={root}", f"--log={work}/dpkg.log",
            "--force-not-root", "--no-triggers"]
    query = ["dpkg-query", f"--admindir={db}", "-W", "-f=${Status} ${Version}"]
    home = root / "home/migrating"
    home.mkdir(parents=True, mode=0o700)
    runtime = work / "run"
    runtime.mkdir(mode=0o700)
    os.environ.clear()
    os.environ.update(PATH="/usr/sbin:/usr/bin:/sbin:/bin", HOME=str(home),
                      XDG_RUNTIME_DIR=str(runtime), XDG_STATE_HOME=str(home / ".local/state"),
                      DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={runtime}/no-system-bus",
                      AEROGRID_SOCKET=str(runtime / "s.sock"), LC_ALL="C", TMPDIR=str(work))
    if debs:
        prepare(root)
        dpkg = [proot, "-0", "-r", root, "-b", "/dev/null", "-w", "/", "/usr/bin/dpkg"]
        packages, versions = deb_pair(root, debs)
    else:
        versions = {"0.1.0-1": old, "0.1.0-2": CURRENT}
        packages = {v: package(src, work, v) for v, src in versions.items()}
    old, current = versions.values()
    for src in BRIDGES.values():
        if src.suffix == ".qml" or src.name == "extension.js":
            check((old / src).read_bytes() != (current / src).read_bytes(), src)
    before, after = versions
    initial = set(usr.rglob("*"))
    state = root / "var/lib/systemd/deb-systemd-user-helper-enabled/aerogrid.service.dsh-also"
    link = root / "etc/systemd/user/graphical-session.target.wants/aerogrid.service"
    expected_state = f"/{link.relative_to(root)}\n"

    def remove(profile, previous):
        transaction(dpkg, "--remove", "aerogrid")
        check(not any(p.is_file() or p.is_symlink() for p in set(usr.rglob("*")) - initial), usr)
        check((profile / ".aerogrid.toml").read_bytes() == CONFIG, profile)
        verify_bridges(profile, previous)
        if debs:
            check(run(*query, "aerogrid") == f"deinstall ok config-files {before}", before)
            check(state.read_text() == expected_state and not os.path.lexists(link), state)

    xauthority(runtime / "Xauthority")
    with process("dbus-daemon", "--session", "--nofork", "--print-address=1",
                 exits=(0, -signal.SIGTERM)) as bus, \
            process("Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp",
                    "-auth", os.environ["XAUTHORITY"]) as xvfb:
        os.environ["DBUS_SESSION_BUS_ADDRESS"] = ready_line(bus)
        os.environ["DISPLAY"] = f":{int(ready_line(xvfb))}"
        cases = [
            (home, (before, after, before), "--remove"),
            (root / "home/fresh", (after,), "--purge"),
        ]
        if debs:
            cases.append((root / "home/reinstall", (before, None, after), "--purge"))
        for profile, sequence, action in cases:
            profile.mkdir(mode=0o700, exist_ok=True)
            os.environ.update(HOME=str(profile), XDG_STATE_HOME=str(profile / ".local/state"),
                              AEROGRID_SOCKET=str(runtime / profile.name / "s.sock"))
            config = profile / ".aerogrid.toml"
            config.write_bytes(CONFIG)
            previous = None
            for version in sequence:
                if version is None:
                    remove(profile, previous)
                    continue
                source = versions[version]
                prior = state.stat().st_ino if state.exists() else None
                transaction(dpkg, "--install", packages[version])
                check(run(*query, "aerogrid") == f"install ok installed {version}", version)
                if debs:
                    # Debian 13's update-state atomically renames a fresh tempfile.
                    check(state.stat().st_ino != prior, "stale deb-systemd-helper state")
                    check(state.read_text() == expected_state and not os.path.lexists(link), state)
                verify_payload(usr, source)
                check(config.read_bytes() == CONFIG, config)
                if previous:
                    verify_bridges(profile, previous)
                session(usr, profile, source)
                check(config.read_bytes() == CONFIG, config)
                previous = source
            if action == "--remove":
                remove(profile, previous)
            if debs or action == "--purge":
                transaction(dpkg, "--purge", "aerogrid")
            check(not any(p.is_file() or p.is_symlink() for p in set(usr.rglob("*")) - initial), usr)
            check(config.read_bytes() == CONFIG, config)
            verify_bridges(profile, previous)
            for tree in (root / "etc", root / "var/lib/systemd"):
                check(not any(p.is_file() or p.is_symlink() for p in tree.rglob("*")), tree)
            check(run(*query) == run(*query, *dependencies), "unexpected package records")


def verify_payload(usr, source):
    settings = (source / "crates/aero-settings").is_dir() or (source / "target/release/aerogrid-settings").exists()
    payload = PAYLOAD | SETTINGS if settings else PAYLOAD
    if not settings:
        for name in SETTINGS:
            check(not os.path.lexists(usr / name), name)
    for name, src in payload.items():
        path = usr / name
        mode = 0o755 if name.parts[0] == "bin" else 0o644
        check(path.lstat().st_mode == 0o100000 | mode, path)
        check(path.read_bytes() == (source / src).read_bytes(), path)
    icon_dest, icon_src = OPTIONAL_ICON
    if (source / icon_src).exists():
        icon_path = usr / icon_dest
        check(icon_path.lstat().st_mode == 0o100644, icon_path)
        check(icon_path.read_bytes() == (source / icon_src).read_bytes(), icon_path)
    links = run("readelf", "-d", usr / "bin/aerogrid-daemon")
    check("libxcb" not in links and "libxkbcommon" not in links, links)
    unit = (usr / "lib/systemd/user/aerogrid.service").read_text().splitlines()
    desktop = (usr / "share/xsessions/aerogrid.desktop").read_text().splitlines()
    check("ExecStart=/usr/bin/aerogrid-daemon" in unit, unit)
    check("Exec=aerogrid-daemon --backend x11" in desktop, desktop)


def interrupt(signum, _frame):
    # Unwind the process groups and temporary root on runner cancellation.
    signal.signal(signum, signal.SIG_IGN)
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    check(os.geteuid() != 0, "run as an unprivileged user")
    signal.signal(signal.SIGTERM, interrupt)
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        if sys.argv[1:] and sys.argv[1] == "--deb-pair":
            check(len(sys.argv) == 4, "expected --deb-pair OLD.deb NEW.deb")
            lifecycle(Path(tmp), None, [Path(arg).resolve(strict=True) for arg in sys.argv[2:]])
        else:
            lifecycle(Path(tmp), Path(sys.argv[1]).resolve(strict=True))
    print("PASS Debian install, upgrade, rollback, remove and purge")
