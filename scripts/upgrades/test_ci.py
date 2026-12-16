import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import policy


class CI(unittest.TestCase):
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

    @patch.object(policy, "run")
    def test_image_groups(self, run):
        run.side_effect = [
            json.dumps(
                [
                    {"name": "alpine", "breaking": True, "deferred": False},
                    {"name": "alpine", "breaking": False, "deferred": False},
                    {"name": "ubuntu", "breaking": False, "deferred": True},
                    {"name": policy.PERF, "breaking": False, "deferred": True},
                ]
            ),
            "[]",
        ]
        deferred = set()
        self.assertEqual(
            policy.image_groups(deferred), {"docker-breaking-alpine": ["alpine"]}
        )
        self.assertEqual(
            deferred, {"docker", "docker-breaking-ubuntu", "docker-perf-runner"}
        )

    def test_perf_runner_baseline(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "perf.yml"
            old, new = "a" * 64, "b" * 64
            before = f"  TAK_RUNNER: linux-img{old[:8]}\n    image: {policy.PERF}:tag@sha256:{old}\n    echo 'image: {policy.PERF}@sha256:{old}'\n"
            path.write_text(before.replace(old, new, 1))
            policy.runner_baseline(path, before)
            self.assertEqual(path.read_text(), before.replace(old[:8], new[:8]))
