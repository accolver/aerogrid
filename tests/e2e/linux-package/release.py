"""Check the original Linux tag download and separate distribution PKGBUILD offline."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess as sp
import tomllib
import zlib


URL = "https://github.com/accolver/aerogrid"
SKIP = "sha256sums=('SKIP')"


def git(*args):
    env = dict(os.environ, GIT_ALLOW_PROTOCOL="", GIT_NO_LAZY_FETCH="1",
               GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    env.pop("GIT_CONFIG_PARAMETERS", None)
    env.pop("GIT_CONFIG_COUNT", None)
    return sp.check_output(["git", "--no-replace-objects", "-c", "tar.umask=0002",
                            "-c", "core.autocrlf=false", "-c", "core.eol=lf",
                            "-c", "core.attributesFile=/dev/null", *args], env=env)


def verify_archive(path, commit, version):
    expected = git("archive", "--format=tar", f"--prefix=aerogrid-{version}/", commit)
    if not path.is_file():
        raise ValueError(f"missing archive: {path}")
    # Bound both inputs by the trusted tar size, allowing gzip framing overhead.
    limit = len(expected) + 65536 + len(expected) // 100
    with path.open("rb") as file:
        data = file.read(limit + 1)
    gzip = zlib.decompressobj(16 + zlib.MAX_WBITS)
    if (len(data) > limit or gzip.decompress(data, len(expected) + 1) != expected
            or not gzip.eof or gzip.unused_data):
        raise ValueError(f"archive does not match aerogrid-{version}/ at {commit}")
    return hashlib.sha256(data).hexdigest()


def field(text, key, expected, separator="=", *, shell=False):
    spacing = "" if shell else r"[ \t]*"
    values = re.findall(rf"^[ \t]*{key}{spacing}{separator}{spacing}(.*)$", text, re.M)
    if values != [expected]:
        raise ValueError(f"expected one {key}{separator}{expected}, got {values}")


def verify(commit, archive, recipe):
    if not re.fullmatch("[0-9a-f]{40}", commit) or git("cat-file", "-t", commit) != b"commit\n":
        raise ValueError("expected a full commit ID")

    def read(path):
        return git("cat-file", "blob", f"{commit}:{path}").decode()

    version = tomllib.loads(read("Cargo.toml"))["workspace"]["package"]["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError(f"expected a final workspace version, got {version}")
    digest = verify_archive(archive, commit, version)
    arch = read("packaging/linux/PKGBUILD")
    field(arch, "pkgname", "aerogrid", shell=True)
    field(arch, "pkgver", version, shell=True)
    field(arch, "url", f'"{URL}"', shell=True)
    source = '("${pkgname}-${pkgver}.tar.gz::${url}/archive/refs/tags/v${pkgver}.tar.gz")'
    field(arch, "source", source, shell=True)
    field(arch, "sha256sums", "('SKIP')", shell=True)
    rpm = read("packaging/linux/aerogrid.spec").split("%description", 1)[0]
    for key, value in (("Name", "aerogrid"), ("Version", version), ("URL", URL),
                       ("Source0", "%{url}/archive/refs/tags/v%{version}.tar.gz")):
        field(rpm, key, value, ":")
    deb = read("packaging/linux/debian/changelog").partition("\n")[0]
    header = rf"aerogrid \({re.escape(version)}-[0-9]+\) [a-z][a-z0-9-]*; urgency=\w+"
    if not re.fullmatch(header, deb) or "unreleased" in deb.lower():
        raise ValueError(f"expected released Debian changelog for {version}: {deb}")
    nix = read("flake.nix")
    field(nix, "version", f'"{version}";')
    field(nix, "src", "./.;")
    if json.loads(read("bridges/kwin-plasma6/metadata.json"))["KPlugin"]["Version"] != version:
        raise ValueError(f"expected KWin version {version}")
    locked = tomllib.loads(read("Cargo.lock"))["package"]
    local = {p["name"]: p["version"] for p in locked if "source" not in p}
    binaries = ("aero-cli", "aero-daemon", "aero-settings")
    if not set(binaries) <= local.keys() or set(local.values()) != {version}:
        raise ValueError(f"expected Cargo.lock workspace versions {version}")
    for name in binaries:
        if tomllib.loads(read(f"crates/{name}/Cargo.toml"))["package"]["version"] != {"workspace": True}:
            raise ValueError(f"{name} must inherit workspace version")
    expected = arch.replace(SKIP, f"sha256sums=('{digest}')")
    if arch.count(SKIP) != 1 or not recipe.is_file() or recipe.read_bytes() != expected.encode():
        raise ValueError(f"expected separate PKGBUILD with only SKIP replaced by {digest}")
    print(f"{URL}/archive/refs/tags/v{version}.tar.gz commit={commit} sha256={digest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("commit", help="independently approved full commit ID")
    parser.add_argument("archive", type=Path, help="original downloaded .tar.gz, never repacked")
    parser.add_argument("recipe", type=Path, help="external distribution PKGBUILD")
    args = parser.parse_args()
    try:
        verify(args.commit, args.archive, args.recipe)
    except (KeyError, OSError, ValueError, sp.CalledProcessError, zlib.error) as error:
        parser.exit(1, f"Linux release preflight failed: {error}\n")
