"""Offline release controls with real commits and Git archives, without tags."""

import gzip
import hashlib
from pathlib import Path
import re
import subprocess as sp
import sys
import tempfile
import unittest


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


class ReleaseTests(unittest.TestCase):
    def git(self, *args):
        return sp.check_output(["git", *args], cwd=self.repo)

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.git("init", "-q", "--object-format=sha1")
        self.arch = self.repo / "packaging/linux/PKGBUILD"
        self.recipe = self.repo / "PKGBUILD"
        self.archive = self.repo / "source.tar.gz"
        for name in ("Cargo.toml", "Cargo.lock", "crates/aero-cli/Cargo.toml",
                     "crates/aero-daemon/Cargo.toml", "crates/aero-settings/Cargo.toml",
                     "bridges/kwin-plasma6/metadata.json",
                     "flake.nix", "packaging/linux/PKGBUILD",
                     "packaging/linux/aerogrid.spec", "packaging/linux/debian/changelog"):
            path = self.repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            text = re.sub(r"\b\d+\.\d+\.\d+\b", "9.8.7", (ROOT / name).read_text())
            path.write_text(text.replace("UNRELEASED", "unstable"))
            self.git("add", name)
        self.commit = self.snapshot()

    def snapshot(self):
        self.git("-c", "user.name=Test", "-c", "user.email=test@example.org",
                 "commit", "-qam", "fixture", "--allow-empty", "--no-gpg-sign")
        commit = self.git("rev-parse", "HEAD").decode().strip()
        tar = self.git("-c", "tar.umask=0002", "archive", "--prefix=aerogrid-9.8.7/", commit)
        self.stage(gzip.compress(tar))
        return commit

    def stage(self, data):
        self.archive.write_bytes(data)
        digest = hashlib.sha256(data).hexdigest()
        self.recipe.write_text(self.arch.read_text().replace("SKIP", digest))

    def check(self, error=None, commit=None):
        result = sp.run([sys.executable, HERE / "release.py", commit or self.commit,
                         self.archive, self.recipe], cwd=self.repo, capture_output=True, text=True)
        if error:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(self.commit, result.stdout)

    def test_separate_recipe(self):
        self.git("config", "tar.umask", "0022")
        (self.repo / "Cargo.toml").write_text("dirty worktree")
        self.check()
        good = self.recipe.read_text()
        for bad in (self.arch.read_text(), re.sub("[0-9a-f]{64}", "0" * 64, good),
                    good.replace("refs/tags", "refs/heads"), good + "pkgver=1\n"):
            self.recipe.write_text(bad)
            self.check("PKGBUILD")

    def test_provenance(self):
        self.check("full commit", "HEAD")
        self.check("full commit", self.commit[:12])
        self.check("full commit", self.git("rev-parse", "HEAD^{tree}").decode().strip())
        self.stage(self.archive.read_bytes() + gzip.compress(b""))
        self.check("archive")
        self.snapshot()  # Same tree but a different commit.
        self.check("archive")
        tar = self.git("archive", "--prefix=aerogrid-9.8.7/", self.commit)
        self.stage(gzip.compress(tar.replace(b"unstable", b"modified")))
        self.check("archive")  # Correct PAX commit and matching SHA-256, wrong payload.
        self.archive.unlink()
        self.check("source.tar.gz")

    def test_release_metadata(self):
        for path, old, new, error in (
            (self.arch, "pkgver=9.8.7", "pkgver=1", "pkgver"),
            (self.arch, "pkgver=", "pkgver = ", "pkgver"),
            (self.arch, "refs/tags", "refs/heads", "source"),
            (self.arch.with_name("aerogrid.spec"), "9.8.7", "1", "Version"),
            (self.arch.with_name("aerogrid.spec"), "refs/tags", "refs/heads", "Source0"),
            (self.arch.parent / "debian/changelog", "unstable", "UNRELEASED", "Debian"),
            (self.arch.parent / "debian/changelog", "9.8.7", "1", "Debian"),
            (self.repo / "flake.nix", "9.8.7", "1", "version"),
            (self.repo / "Cargo.lock", "9.8.7", "1", "Cargo.lock"),
            (self.repo / "bridges/kwin-plasma6/metadata.json", "9.8.7", "1", "KWin"),
        ):
            with self.subTest(path=path, field=error):
                text = path.read_text()
                path.write_text(text.replace(old, new))
                self.check(error, self.snapshot())
                path.write_text(text)


if __name__ == "__main__":
    unittest.main()
