from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import ci
import policy
import images

NOW = datetime(2026, 12, 1, tzinfo=timezone.utc)
OLD = "sha256:" + "a" * 64
NEW = "sha256:" + "b" * 64


def entry(tag, day="01", month="11"):
    return {
        "name": tag,
        "digest": NEW,
        "tag_last_pushed": f"2026-{month}-{day}T00:00:00Z",
    }


class CI(unittest.TestCase):
    def test_preserve_line_endings(self):
        with TemporaryDirectory() as directory:
            image = Path(directory) / "Dockerfile"
            image.write_bytes(b"# comment\r\nFROM alpine:3.9\n")
            with patch.object(
                ci, "edits", return_value=[("docker", image, (23, 26), "3.10")]
            ):
                ci.apply("docker")
            self.assertEqual(image.read_bytes(), b"# comment\r\nFROM alpine:3.10\n")

    @patch.object(policy, "docs_pin", return_value=(None, "same", "same"))
    @patch.object(
        policy,
        "run",
        return_value='[{"name":"actions/checkout","breaking":true},{"name":"jdx/mise-action","breaking":false}]',
    )
    def test_separate_action_major(self, _, _pin):
        self.assertEqual(
            policy.action_groups(),
            {
                "actions-breaking-actions-checkout": ["actions/checkout"],
                "actions": ["jdx/mise-action"],
            },
        )

    def test_release_age_and_series(self):
        tags = [entry("26.04"), entry("26.10"), entry("27.04")]
        self.assertEqual(images.select("ubuntu", "26.04", tags, NOW), ("26.04", NEW))
        self.assertEqual(
            images.select("ubuntu", "26.04", tags + [entry("28.04")], NOW),
            ("28.04", NEW),
        )
        candidates = [
            entry("3.24"),
            entry("3.25"),
            entry("3.26", "02", "12"),
            entry("3.30.0"),
            entry("edge"),
        ]
        self.assertEqual(
            images.select("alpine", "3.24", candidates, NOW), ("3.25", NEW)
        )
        self.assertEqual(
            images.select("fedora", "45", [entry("45"), entry("46")], NOW), ("45", NEW)
        )
        self.assertIsNone(
            images.select("rust", "latest", [entry("latest", "03", "12")], NOW)
        )
        self.assertEqual(
            images.select(
                "ubuntu",
                "resolute-20261101",
                [entry("resolute-20261112"), entry("other-20261124")],
                NOW,
            ),
            ("resolute-20261112", NEW),
        )

    @patch.object(images, "resolve", return_value=("4.0", NEW))
    def test_only_real_images(self, resolve):
        text = f"FROM --platform=$BUILDPLATFORM alpine:3.25@{OLD} AS builder\nFROM builder\nFROM scratch\n  image: ghcr.io/jdx/mise:copr\n"
        [(key, (start, end), ref)] = images.changes(text, NOW)
        self.assertEqual(key, "docker-breaking-alpine")
        self.assertEqual(text[start:end], f"alpine:3.25@{OLD}")
        self.assertEqual(ref, f"alpine:4.0@{NEW}")
        resolve.assert_called_once()

    @patch.object(images, "resolve", return_value=("jdx-perf-v1", NEW))
    def test_perf_provenance_tracks_digest(self, _):
        text = f"  TAK_RUNNER: test-img{OLD[7:15]}\n  image: ghcr.io/jdx/perf-runner:jdx-perf-v1@{OLD}\n    echo 'image: ghcr.io/jdx/perf-runner@{OLD}'\n"
        changes = list(images.changes(text, NOW))
        self.assertEqual(len(changes), 3)
        self.assertEqual({key for key, _, _ in changes}, {"docker-perf-runner"})
        self.assertEqual(sum(v.endswith(NEW) for _, _, v in changes), 2)
        self.assertIn(NEW[7:15], [v for _, _, v in changes])

    @patch.object(images, "resolve", return_value=None)
    def test_held_image_is_deferred(self, _):
        text = f"  image: ghcr.io/jdx/perf-runner:jdx-perf-v1@{OLD}\n"
        deferred = set()
        self.assertEqual(list(images.changes(text, NOW, deferred)), [])
        self.assertEqual(deferred, {"docker-perf-runner"})

    @patch.object(images, "resolve", return_value=None)
    def test_held_numeric_image_preserves_its_breaking_pr(self, _):
        deferred = set()
        self.assertEqual(
            list(images.changes(f"FROM alpine:3.25@{OLD}", NOW, deferred)), []
        )
        self.assertEqual(deferred, {"docker", "docker-breaking-alpine"})

    @patch.object(images.subprocess, "check_output")
    @patch.object(images, "fetch", return_value={"token": "test"})
    @patch.object(images, "urlopen")
    def test_only_mise_builders_skip_the_release_age(self, request, _token, metadata):
        request.return_value.__enter__.return_value.headers = {
            "Docker-Content-Digest": NEW
        }
        for tag in ("deb", "rpm", "alpine"):
            self.assertEqual(
                images.resolve("ghcr.io/jdx/mise", tag, OLD, NOW), (tag, NEW)
            )
        metadata.assert_not_called()
        import json

        metadata.return_value = json.dumps(
            [{"name": NEW, "created_at": "2026-12-02T00:00:00Z"}]
        )
        self.assertIsNone(
            images.resolve("ghcr.io/jdx/perf-runner", "jdx-perf-v1", OLD, NOW)
        )
        metadata.assert_called_once()
