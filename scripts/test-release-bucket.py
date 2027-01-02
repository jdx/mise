"""Offline interruption and recovery tests for release-bucket.py."""

import importlib
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.parse import unquote

release = importlib.import_module("release-bucket")
TAG = "v2027.1.2"


class ReleaseBucketTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(tmp.name)
        self.enterContext(patch.dict(os.environ, RELEASE_DIR="releases"))
        self.enterContext(patch.object(release, "aws", self.aws))
        self.bucket = {"mise-latest-linux-x64": b"old", "VERSION": b"old"}
        self.copies = []
        self.fail = None
        self.write(Path(f"releases/{TAG}/SHASUMS256.txt"))
        self.write(Path("releases/mise-latest-linux-x64.tar.gz"))
        latest = ["mise-latest-linux-x64"] + [
            f"SHASUMS{bits}.{ext}"
            for bits in (256, 512)
            for ext in ("txt", "asc", "txt.minisig")
        ]
        sources = {key: Path("releases", key) for key in latest}
        for name in ("mise", "mise.plugin", "mise-task"):
            key = f"schema/{name}.json"
            sources[key] = Path(key)
        sources["registry/latest.tar.zst"] = Path("registry.tar.zst")
        for key in (
            "mise.run/bash",
            "mise.run/fish",
            "mise.run/zsh",
            "rpm/mise.repo",
            "rpm/packages/mise.rpm",
            "rpm/repodata/hash-primary.xml.gz",
            "rpm/repodata/repomd.xml",
            "rpm/repodata/repomd.xml.asc",
            "deb/pool/main/mise.deb",
            "deb/dists/stable/main/binary-amd64/Packages",
            "deb/dists/stable/main/binary-amd64/Packages.gz",
            "deb/dists/stable/main/binary-arm64/Packages",
            "deb/dists/stable/main/binary-arm64/Packages.gz",
            "deb/dists/stable/Release",
            "deb/dists/stable/Release.gpg",
            "deb/dists/stable/InRelease",
        ):
            sources[key] = Path("artifacts", key)
        for path in sources.values():
            self.write(path)
        sources["SHASUMS256.txt"].write_text(
            "abc  ./mise-latest-linux-x64\ndef  ./mise-latest-linux-x64.tar.gz\n"
        )
        self.expected = {key: path.read_bytes() for key, path in sources.items()}
        self.expected["VERSION"] = b"old"

    def write(self, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(str(path))

    def aws(self, operation, *args):
        def arg(flag):
            return args[args.index(flag) + 1]

        if operation == "list-objects-v2":
            return {
                "Contents": [
                    {"Key": k, "ETag": v.hex()}
                    for k, v in self.bucket.items()
                    if k.startswith(arg("--prefix"))
                ]
            }
        key = arg("--key")
        if key == self.fail:
            raise InterruptedError(key)
        if operation == "put-object":
            self.bucket[key] = Path(arg("--body")).read_bytes()
            return {"ETag": self.bucket[key].hex()}
        if operation == "get-object":
            Path(args[-1]).write_bytes(self.bucket[key])
            return {}
        self.assertEqual(operation, "copy-object")
        source = unquote(arg("--copy-source")).split("/", 1)[1]
        self.assertEqual(self.bucket[source].hex(), arg("--copy-source-if-match"))
        self.bucket[key] = self.bucket[source]
        self.copies.append(key)
        return {}

    def test_retry(self):
        old = self.bucket.copy()
        self.fail = f"{TAG}/live/deb/dists/stable/InRelease"
        with self.assertRaises(InterruptedError):
            release.stage(TAG, Path("registry.tar.zst"))
        with self.assertRaisesRegex(ValueError, "incomplete"):
            release.promote(TAG)
        self.assertEqual(
            old, {k: v for k, v in self.bucket.items() if not k.startswith(TAG + "/")}
        )

        self.fail = None
        release.stage(TAG, Path("registry.tar.zst"))
        self.assertEqual(self.bucket["mise-latest-linux-x64"], b"old")
        Path("releases").rename("offline")
        Path("artifacts").rename("offline-artifacts")
        key = f"{TAG}/live/registry/latest.tar.zst"
        data = self.bucket[key]
        self.bucket[key] = b"changed"
        with self.assertRaisesRegex(ValueError, "changed"):
            release.promote(TAG)
        self.assertFalse(self.copies)
        self.bucket[key] = data

        self.fail = "rpm/repodata/repomd.xml"
        with self.assertRaises(InterruptedError):
            release.promote(TAG)
        self.assertIn("rpm/packages/mise.rpm", self.copies)
        self.fail = None
        self.copies.clear()
        release.promote(TAG)
        live = {k: v for k, v in self.bucket.items() if not k.startswith(TAG + "/")}
        self.assertEqual(live, self.expected)
        self.assertLess(
            self.copies.index("rpm/repodata/hash-primary.xml.gz"),
            self.copies.index("rpm/repodata/repomd.xml"),
        )
        self.assertLess(
            self.copies.index("deb/pool/main/mise.deb"),
            self.copies.index("deb/dists/stable/main/binary-arm64/Packages.gz"),
        )
        self.assertEqual(self.copies[-1], "deb/dists/stable/InRelease")
        complete = self.bucket.copy()
        release.promote(TAG)
        self.assertEqual(complete, self.bucket)


if __name__ == "__main__":
    unittest.main()
