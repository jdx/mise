import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import publish


class Publication(unittest.TestCase):
    def test_file_boundaries(self):
        for group, path in [
            ("cargo-jdx", "crates/vfox/Cargo.toml"),
            ("cargo-aube", "mise.lock"),
            ("tools", ".mise/locks/cli/1/package.json"),
            ("benchmark-large", "benchmarks/large-fixture/mise.lock"),
            ("actions", ".github/workflows/actions.lock"),
            ("docker", "packaging/rpm/Dockerfile"),
        ]:
            self.assertTrue(publish.allowed(group, Path(path)))
        for group, path in [
            ("cargo-jdx", "mise.lock"),
            ("cargo-aube", ".github/workflows/release.yml"),
            ("npm-regular", ".npmrc"),
            ("tools", "vendor/aqua-registry/registry.yml"),
            ("tools", ".mise/locks/cli/1/unexpected"),
            ("tools", ".mise/locks/package.json"),
            ("benchmark-sub", "mise.toml"),
            ("actions", ".github/renovate.json"),
            ("docker", "test/fixtures/Dockerfile"),
        ]:
            self.assertFalse(publish.allowed(group, Path(path)))

    def test_patch_uses_private_index(self):
        with (
            TemporaryDirectory() as tmp,
            patch.dict(os.environ, {"GIT_INDEX_FILE": str(Path(tmp) / "index")}),
        ):
            before = Path("Cargo.toml").read_bytes()
            file = Path(tmp) / "cargo-regular.patch"
            first = before.splitlines()[0]
            file.write_bytes(
                b"diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1,2 +1,2 @@\n-"
                + first
                + b"\n+"
                + first
                + b" # test\n "
                + before.splitlines()[1]
                + b"\n"
            )
            publish.publish("cargo-regular", file, True)
            self.assertEqual(before, Path("Cargo.toml").read_bytes())
            with self.assertRaises(ValueError):
                publish.publish("npm-regular", file, True)

    def test_workflow_scope(self):
        line = "    - uses: actions/checkout@" + "a" * 40 + " # v7"
        changed = line.replace("a" * 40, "b" * 40)
        with patch.object(publish, "git", side_effect=[line, changed]):
            publish.check_workflow("actions", ".github/workflows/test.yml")
        with patch.object(
            publish, "git", side_effect=[line, changed + "\n    - run: echo unexpected"]
        ):
            with self.assertRaises(ValueError):
                publish.check_workflow("actions", ".github/workflows/test.yml")
