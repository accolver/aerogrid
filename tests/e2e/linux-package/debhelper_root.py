"""Minimal Debian 13 amd64 PRoot for trusted debhelper packages only."""

from pathlib import Path
import shutil
import subprocess


def prepare(root):
    # Never bind host /usr, /etc, /run or /var. The generated postinst skips
    # its work under DPKG_ROOT, so run dpkg itself inside this private tree.
    for directory in ("tmp", "etc", "dev", "root", "var/log", "usr/bin", "usr/sbin"):
        (root / directory).mkdir(parents=True, exist_ok=True)
    (root / "bin").symlink_to("usr/bin")
    (root / "sbin").symlink_to("usr/sbin")
    dynamic = ("dpkg", "dpkg-deb", "dpkg-split", "dpkg-query", "tar", "rm",
               "diff", "sh", "perl", "start-stop-daemon")
    for tool in (*dynamic, "ldconfig", "deb-systemd-helper"):
        binary = shutil.which(tool)
        if not binary:
            raise FileNotFoundError(tool)
        src = Path(binary)
        shutil.copy(src, root / src.relative_to("/"))
    libs = subprocess.check_output(["ldd", *(shutil.which(t) for t in dynamic)],
                                   text=True, timeout=30)
    for field in set(libs.split()):
        if field.startswith("/") and not field.endswith(":"):
            dst = root / field[1:]
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(field, dst)
    perl = Path("usr/lib/x86_64-linux-gnu/perl-base")
    shutil.copytree(Path("/") / perl, root / perl)
