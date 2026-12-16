import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import publish


class Publication(unittest.TestCase):
    @patch.object(publish.subprocess, "check_output")
    def test_matching_fork_branch_is_unrelated(self, gh):
        fork = {"isCrossRepository": True, "body": "", "headRefOid": "fork"}
        local = {
            "isCrossRepository": False,
            "body": publish.MARKER,
            "headRefOid": "local",
        }
        gh.return_value = json.dumps([fork])
        self.assertEqual(publish.branch_prs("mise/deps/docker", ""), [])
        gh.return_value = json.dumps([fork, local])
        self.assertEqual(publish.branch_prs("mise/deps/docker", "local"), [local])
        with self.assertRaises(ValueError):
            publish.branch_prs("mise/deps/docker", "other")

    @patch.object(publish.subprocess, "check_output")
    def test_empty_body_is_unmanaged(self, gh):
        gh.return_value = json.dumps(
            [{"isCrossRepository": False, "body": None, "headRefOid": "old"}]
        )
        with self.assertRaisesRegex(ValueError, "unmanaged"):
            publish.branch_prs("mise/deps/docker", "old")

    def test_file_boundaries(self):
        for group, path in [
            ("cargo-jdx", "crates/vfox/Cargo.toml"),
            ("cargo-aube", "mise.lock"),
            ("tools", ".mise/locks/cli/1/package.json"),
            ("benchmark-large", "benchmarks/large-fixture/mise.lock"),
            ("actions", ".github/workflows/actions.lock"),
            ("docker", "packaging/rpm/Dockerfile"),
            ("docker-perf-runner", ".github/workflows/perf-pr.yml"),
            ("rust", "rust-toolchain.toml"),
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
            ("docker-perf-runner", ".github/workflows/release.yml"),
            ("rust", ".github/workflows/release.yml"),
            ("rust", "Cargo.toml"),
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
            publish.publish("cargo-breaking-serde_json", file, True)
            with self.assertRaisesRegex(ValueError, "invalid group"):
                publish.publish("cargo-../serde_json", file, True)
            self.assertEqual(before, Path("Cargo.toml").read_bytes())
            with self.assertRaises(ValueError):
                publish.publish("npm-regular", file, True)

    def test_mode_checks_the_literal_changed_path(self):
        with (
            TemporaryDirectory() as tmp,
            patch.dict(os.environ, {"GIT_INDEX_FILE": str(Path(tmp) / "index")}),
        ):
            publish.git("read-tree", "HEAD")
            blob = publish.git("rev-parse", "HEAD:Cargo.toml").strip()
            for name, mode in [("0aa", "100644"), ("?aa", "120000")]:
                publish.git(
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    mode,
                    blob,
                    f"crates/{name}/Cargo.toml",
                )
            with self.assertRaisesRegex(ValueError, "unexpected mode"):
                publish.check_patch("cargo-regular")

    def test_actions_lock_compared_with_independent_resolution(self):
        with (
            TemporaryDirectory() as tmp,
            patch.dict(
                os.environ,
                {
                    "GIT_INDEX_FILE": str(Path(tmp) / "index"),
                    "GH_TOKEN": "writer",
                    "LOCK_READ_TOKEN": "reader",
                },
            ),
        ):
            publish.git("read-tree", "HEAD")
            lock = ".github/workflows/actions.lock"
            blob = publish.git("rev-parse", "HEAD:Cargo.toml")
            publish.git("update-index", "--cacheinfo", "100644", blob, lock)
            run = publish.subprocess.run

            def resolve(args, **kwargs):
                if args[0] != "gh-actions-lock":
                    return run(args, **kwargs)
                self.assertEqual(kwargs["env"]["GH_TOKEN"], "reader")
                self.assertEqual(
                    (kwargs["cwd"] / lock).read_bytes(),
                    publish.git("show", "HEAD:" + lock).encode() + b"\n",
                )

            with patch.object(publish.subprocess, "run", side_effect=resolve):
                with self.assertRaisesRegex(ValueError, "actions.lock does not match"):
                    publish.check_patch("actions")
                publish.git("read-tree", "HEAD")
                publish.check_actions_lock()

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

    def test_runner_key_tracks_the_verified_image(self):
        def workflow(char):
            return f"  TAK_RUNNER: env-img{char * 8}\n      image: ghcr.io/jdx/perf-runner:tag@sha256:{char * 64}"

        path = ".github/workflows/perf.yml"
        with patch.object(publish, "git", side_effect=[workflow("a"), workflow("b")]):
            publish.check_workflow("docker-perf-runner", path)
        with patch.object(
            publish,
            "git",
            side_effect=[
                workflow("a"),
                workflow("b").replace("imgbbbbbbbb", "imgaaaaaaaa"),
            ],
        ):
            with self.assertRaises(ValueError):
                publish.check_workflow("docker-perf-runner", path)

    @patch.dict(os.environ, {"SCOPE": "all"})
    @patch.object(
        publish, "open_groups", return_value={"cargo-usage", "cargo-jdx", "cargo-aube"}
    )
    @patch.object(
        publish, "publish", side_effect=[ValueError("human edit"), None, None]
    )
    def test_independent_updates_and_stale_prs(self, apply, _groups):
        with TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / "failures.json").write_text('["cargo-usage"]')
            (directory / "deferred.json").write_text('["cargo-aube"]')
            (directory / "actions.patch").touch()
            (directory / "docker.patch").touch()
            with (
                patch.object(publish.sys, "stderr"),
                self.assertRaisesRegex(SystemExit, "cargo-usage, actions"),
            ):
                publish.process(directory, False)
            self.assertEqual(
                [c.args[0] for c in apply.call_args_list],
                ["actions", "cargo-jdx", "docker"],
            )
            self.assertIsNone(apply.call_args_list[1].args[1])

    def test_reconcile_only_completed_scopes(self):
        prs = [
            {
                "headRefName": "mise/deps/" + name,
                "body": publish.MARKER,
                "isCrossRepository": False,
            }
            for name in ("cargo-jdx", "cargo-breaking-test", "docker")
        ]
        prs.append(
            {
                "headRefName": "mise/deps/unmanaged",
                "body": None,
                "isCrossRepository": False,
            }
        )
        with patch.object(
            publish.subprocess, "check_output", return_value=json.dumps(prs)
        ):
            self.assertEqual(publish.open_groups("daily"), {"cargo-jdx"})
            self.assertEqual(publish.open_groups("ci"), {"docker"})
            self.assertEqual(
                publish.open_groups("weekly"), {"docker", "cargo-breaking-test"}
            )

    def test_preserve_human_push_during_closure(self):
        for tips, actions in [(["new"], []), (["old", "new"], ["close", "reopen"])]:
            with (
                patch.object(publish, "git", side_effect=tips),
                patch.object(publish.subprocess, "run") as run,
                self.assertRaises(ValueError),
            ):
                publish.close_obsolete(42, "refs/heads/mise/deps/docker", "old")
            self.assertEqual([call.args[0][2] for call in run.call_args_list], actions)

    def test_amending_generated_commit_prevents_refresh(self):
        bot = "41898282+github-actions[bot]@users.noreply.github.com"
        title = "chore(deps): update docker"
        body = title + "\n\nMise-Update-Tree: abc"
        for tree, committer, expected in [
            ("abc", bot, True),
            ("abc", "human", False),
            ("def", bot, False),
        ]:
            with patch.object(
                publish, "git", side_effect=[tree, bot + "\n" + committer, body]
            ):
                self.assertEqual(publish.managed_tip("old", title), expected)
