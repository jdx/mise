import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import rust_toolchain

RELEASES = [
    ("1.99.0", "2026-10-01T12:41:12.0Z"),
    ("1.99.1", "2026-10-16T04:47:44.0Z"),
    ("1.100.0", "2026-11-12T18:19:42.0Z"),
    ("1.100.1", "2026-11-27T19:31:41.0Z"),
]
TOOLCHAIN = '# pinned\n[toolchain]\nchannel = "1.99.0"\nprofile = "minimal"\n'


class RustToolchain(unittest.TestCase):
    def test_bump_takes_the_newest_release_before_the_cutoff(self):
        self.assertEqual(
            rust_toolchain.select("1.99.0", RELEASES, True, "2026-11-20T00:00:00Z"),
            ("1.100.0", "2026-11-12T18:19:42.0Z"),
        )
        self.assertEqual(
            rust_toolchain.select("1.99.0", RELEASES, True, None)[0], "1.100.1"
        )

    def test_without_bump_stays_on_the_minor_release(self):
        self.assertEqual(
            rust_toolchain.select("1.99.0", RELEASES, False, None)[0], "1.99.1"
        )
        self.assertIsNone(rust_toolchain.select("1.99.1", RELEASES, False, None))

    def test_never_moves_back_in_release_order(self):
        self.assertIsNone(
            rust_toolchain.select("1.100.1", RELEASES, True, "2026-11-20T00:00:00Z")
        )

    def test_unknown_pin_fails(self):
        with self.assertRaises(ValueError):
            rust_toolchain.select("1.42.7", RELEASES, True, None)

    def test_pin_must_be_a_numbered_release(self):
        with self.assertRaises(ValueError):
            rust_toolchain.channel('[toolchain]\nchannel = "stable"\n')

    @patch.object(rust_toolchain, "releases", return_value=RELEASES)
    def test_plan_and_apply_rewrite_only_the_channel(self, _):
        request = {"packages": [], "bump": True, "cutoff": None, "changes": []}
        with TemporaryDirectory() as directory:
            cwd = os.getcwd()
            os.chdir(directory)
            try:
                Path(rust_toolchain.FILE).write_text(TOOLCHAIN)
                changes = rust_toolchain.plan(request)
                self.assertEqual(
                    json.loads(json.dumps(changes)),
                    [
                        {
                            "path": "rust-toolchain.toml",
                            "name": "rust",
                            "from": "1.99.0",
                            "to": "1.100.1",
                            "published_at": "2026-11-27T19:31:41.0Z",
                        }
                    ],
                )
                self.assertEqual(
                    rust_toolchain.plan({**request, "packages": ["serde"]}), []
                )
                rust_toolchain.apply({**request, "changes": changes})
                self.assertEqual(
                    Path(rust_toolchain.FILE).read_text(),
                    TOOLCHAIN.replace("1.99.0", "1.100.1"),
                )
                with self.assertRaises(ValueError):
                    rust_toolchain.apply({**request, "changes": changes})
            finally:
                os.chdir(cwd)
