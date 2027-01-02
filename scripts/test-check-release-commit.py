"""Only a plain version bump on top of main may be signed before confirmation."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-release-commit.py").resolve()
MANIFEST = """[package]
name = "mise"
version = "{version}"
[dependencies]
serde = {{ version = "{serde}" }}
vfox = {{ path = "crates/vfox", version = "{vfox}" }}
"""
LOCK = """[[package]]
name = "mise"
version = "{version}"
[[package]]
name = "serde"
version = "{serde}"
source = "registry+https://github.com/rust-lang/crates.io-index"
"""


class CheckReleaseCommit(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.git("init", "-q", "-b", "main")
        self.write(version="1.0.0")
        self.file("src/main.rs", "fn main() {}")
        self.file("CHANGELOG.md", "old")
        self.commit()
        self.git("switch", "-q", "-c", "release")

    def git(self, *args, cwd=None):
        config = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]
        subprocess.run(
            ["git", *config, *args], cwd=cwd or self.root, check=True, capture_output=True
        )

    def file(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def write(self, version="1.0.1", serde="1.0.0", vfox="1.0.0"):
        self.file("Cargo.toml", MANIFEST.format(version=version, serde=serde, vfox=vfox))
        self.file("Cargo.lock", LOCK.format(version=version, serde=serde))

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-q", "--no-verify", "-m", "x")

    def upstream(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.git("init", "-q", "-b", "main", cwd=root)
        self.git("config", "uploadpack.allowFilter", "true", cwd=root)
        self.git("config", "uploadpack.allowAnySHA1InWant", "true", cwd=root)
        (root / "registry.yaml").write_text("packages: []")
        (root / "LICENSE").write_text("MIT")
        self.git("add", "-A", cwd=root)
        self.git("commit", "-q", "--no-verify", "-m", "x", cwd=root)
        return root

    def vendor(self, upstream, registry="packages: []"):
        tag = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=upstream, text=True
        ).strip()
        self.git("switch", "-q", "-C", "release", "main")
        self.write()
        self.file("vendor/aqua-registry/metadata.json", json.dumps({"tag": tag}))
        self.file("vendor/aqua-registry/registry.yml", registry)
        self.file("vendor/aqua-registry/LICENSE", "MIT")
        self.commit()

    def check(self, expected=None, **env):
        result = subprocess.run(
            [sys.executable, SCRIPT, "release", "main"],
            cwd=self.root, capture_output=True, text=True,
            env={**os.environ, **env},
        )
        if expected is None:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertEqual(result.returncode, 1)
            self.assertIn(expected, result.stderr)
            self.assertNotIn("Traceback", result.stderr)

    def test_version_bump_is_allowed_after_main_moved_on(self):
        self.write(vfox="1.0.1")
        self.file("CHANGELOG.md", "new")
        self.file("release-notes/1.0.0.md", "new")
        self.commit()
        self.git("switch", "-q", "main")
        self.file("src/main.rs", "fn main() { later() }")
        self.commit()
        self.check()

    def test_changed_code_is_refused(self):
        for name in ["src/main.rs", "build.rs", "scripts/build-tarball.sh", ".cargo/config.toml",
                     "crates/vfox/embedded-plugins/a/metadata.lua", "release-notes/a/b.md"]:
            with self.subTest(name):
                self.git("switch", "-q", "-C", "release", "main")
                self.write()
                self.file(name, "changed")
                self.commit()
                self.check(f"it changes {name}")

    def test_changed_dependency_is_refused(self):
        self.write(serde="1.0.1")
        self.commit()
        self.check("more than our own versions in Cargo.lock")
        self.git("switch", "-q", "-C", "release", "main")
        self.file("Cargo.toml", MANIFEST.format(version="1.0.1", serde="2", vfox="1.0.0"))
        self.commit()
        self.check("more than our own versions in Cargo.toml")

    def test_removed_and_linked_files_are_refused(self):
        (self.root / "CHANGELOG.md").unlink()
        self.commit()
        self.check("CHANGELOG.md was removed")
        self.git("switch", "-q", "-C", "release", "main")
        (self.root / "CHANGELOG.md").unlink()
        (self.root / "CHANGELOG.md").symlink_to("src/main.rs")
        self.commit()
        self.check("CHANGELOG.md was removed or changed its type")

    def test_registry_has_to_be_the_one_of_upstream(self):
        upstream = self.upstream()
        url = upstream.as_uri()
        self.vendor(upstream)
        self.check(AQUA_REGISTRY_URL=url)
        self.vendor(upstream, "packages: [evil]")
        self.check("registry.yml differs from upstream", AQUA_REGISTRY_URL=url)
        self.git("switch", "-q", "-c", "fork", cwd=upstream)
        self.git("commit", "-q", "--no-verify", "--allow-empty", "-m", "x", cwd=upstream)
        self.vendor(upstream)
        self.check("is not on main of", AQUA_REGISTRY_URL=url)

    def test_second_commit_and_empty_commit_are_refused(self):
        self.file("src/main.rs", "evil")
        self.commit()
        self.write()
        self.commit()
        self.check("is not on main")
        self.git("switch", "-q", "-C", "release", "main")
        self.git("commit", "-q", "--no-verify", "--allow-empty", "-m", "x")
        self.check("it changes nothing")


if __name__ == "__main__":
    unittest.main()
