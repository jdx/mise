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

    @patch.object(policy, "run")
    def test_rust_group_loads_the_upgrade_config(self, run):
        run.return_value = '[{"name":"rust","from":"1.99.0","to":"1.100.1"}]'
        self.assertEqual(policy.rust_groups(), {"rust": []})
        self.assertEqual(run.call_args.args[:3], ("deps", "upgrade", "rust"))
        run.return_value = "[]"
        self.assertEqual(policy.rust_groups(), {})

    @patch.object(policy.subprocess, "run")
    def test_only_the_rust_provider_reads_project_config(self, run):
        policy.run("deps", "upgrade", "rust", "--dry-run")
        env = run.call_args.kwargs["env"]
        self.assertEqual(env["MISE_ENV"], "upgrade")
        self.assertNotIn("MISE_NO_CONFIG", env)
        policy.run("deps", "upgrade", "cargo", "--dry-run")
        self.assertEqual(run.call_args.kwargs["env"]["MISE_NO_CONFIG"], "1")
