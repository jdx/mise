import unittest
from unittest.mock import patch
import policy


class Policy(unittest.TestCase):
    @patch("policy.subprocess.check_output")
    def test_documentation_pin_never_moves_to_an_older_release(self, api):
        pin = "          version: 2026.12.9\r\n"
        api.side_effect = [
            '{"tag_name":"v2026.12.8","published_at":"2026-12-13T00:00:00Z"}',
            '{"tag_name":"v2026.12.9","published_at":"2026-12-15T00:00:00Z"}',
        ]
        self.assertEqual(list(policy.docs_release_changes(pin)), [])
        api.side_effect = [
            '{"tag_name":"v2026.12.10","published_at":"2026-12-16T00:00:00Z"}',
            '{"tag_name":"v2026.12.9","published_at":"2026-12-15T00:00:00Z"}',
        ]
        self.assertEqual(
            list(policy.docs_release_changes(pin)), [((19, 28), "2026.12.10")]
        )

    def test_coupled_and_independent_updates(self):
        changes = [
            {"name": name, "breaking": True}
            for name in (
                "rattler_solve",
                "rattler",
                "aube-store",
                "usage-rs",
                "notify",
                "notify-debouncer-full",
                "phf_codegen",
                "sigstore-crypto",
                "independent",
            )
        ]
        changes.append({"name": "compatible", "breaking": False})
        self.assertEqual(
            policy.groups("cargo", changes),
            {
                "cargo-aube": ["aube-store"],
                "cargo-rattler": ["rattler", "rattler_solve"],
                "cargo-usage": ["usage-rs"],
                "cargo-notify": ["notify", "notify-debouncer-full"],
                "cargo-phf": ["phf_codegen"],
                "cargo-sigstore": ["sigstore-crypto"],
                "cargo-breaking-independent": ["independent"],
                "cargo-regular": ["compatible"],
            },
        )

    def test_breaking_wins_across_members(self):
        self.assertEqual(
            policy.groups(
                "npm",
                [
                    {"name": "@types/node", "breaking": True},
                    {"name": "@types/node", "breaking": False},
                ],
            ),
            {"npm-breaking-types--node": ["@types/node"]},
        )

    @patch("policy.rust_groups", return_value={"rust": []})
    @patch("policy.action_groups", return_value={})
    @patch("policy.image_groups", return_value={})
    @patch.object(policy, "manifest_changes", return_value=[])
    def test_weekly_and_daily_partition_the_groups(self, _, _ci, _actions, _rust):
        weekly = policy.plan("weekly")
        daily = policy.plan("daily")
        self.assertIn("rust", weekly)
        self.assertIn("cargo-aube", daily)
        self.assertEqual(policy.family("fnox-client"), "jdx")
        self.assertIn("fnox-client", policy.deps("cargo"))
        self.assertIn("cargo-usage", daily)
        self.assertIn("cargo-regular", weekly)
        self.assertIn("npm-regular", weekly)
        self.assertFalse(daily.keys() & weekly.keys())
        self.assertEqual(daily | weekly, policy.plan("all"))

    @patch.object(policy, "run")
    def test_aube_tool_and_embedded_move_together(self, run):
        policy.packages("cargo", "aube", [])
        first = run.call_args_list[0]
        self.assertTrue(any(arg.startswith("--package=aube@") for arg in first.args))
        self.assertTrue(
            any(arg.startswith("--package=aube-registry@") for arg in first.args)
        )
        target = next(v for n, v in policy.locked_crates() if n == "aube")
        original = policy.read
        with patch.object(
            policy,
            "read",
            side_effect=lambda name: {"tools": {"aube": [{"version": target}]}}
            if name == "mise.lock"
            else original(name),
        ):
            with self.assertRaises(ValueError):
                policy.packages("cargo", "aube", [])
            self.assertEqual(run.call_args.args, ("lock", "--bump", "aube"))

    @patch.object(policy, "node_update", return_value="99.1.0")
    @patch.object(policy, "run")
    def test_nested_configs_are_isolated(self, run, _next):
        policy.tools("benchmark-sub-breaking-node")
        env = run.call_args.kwargs["env"]
        self.assertIn(
            "benchmarks/large-fixture/mise.toml", env["MISE_IGNORED_CONFIG_PATHS"]
        )
        self.assertEqual(env["MISE_LOCKFILE"], "false")
        self.assertIn("node@99", run.call_args.args)
        self.assertNotIn("jq", run.call_args.args)

    def test_discard_unrelated_resolver_churn(self):
        from pathlib import Path
        from tempfile import TemporaryDirectory

        with TemporaryDirectory() as tmp, patch.object(policy, "ROOT", Path(tmp)):
            path = Path(tmp) / "Cargo.lock"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            before = (
                f'[[package]]\nname="usage-lib"\nversion="1.0.0"\nsource="{source}"\n'
            )
            path.write_text(before)
            for after in (before + "# only churn", before.replace("1.0.0", "2.0.0")):
                with patch.object(
                    policy,
                    "run",
                    side_effect=lambda *args, **kwargs: path.write_text(after),
                ):
                    policy.packages("cargo", "usage", [])
                self.assertEqual(
                    path.read_text(), before if "churn" in after else after
                )

    @patch.object(policy, "node_update", return_value="99.1.0")
    @patch.object(policy, "run")
    def test_node_major_is_separate(self, run, _next):
        policy.tools("tools")
        self.assertEqual([c.args[0] for c in run.call_args_list], ["lock"])
        self.assertIn("node", run.call_args.args)
        run.reset_mock()
        policy.tools("tools-breaking-node")
        self.assertEqual(
            run.call_args_list[0].args,
            ("upgrade", "--no-global", "--no-prune", "--bump", "node@99"),
        )

    @patch.object(policy, "run")
    def test_node_release_order_includes_pins_hidden_by_age(self, run):
        releases = "24.1.0\n26.1.0\n26.2.0\n26.10.0\n28.0.0"
        for pin, breaking, candidate, expected in [
            ("26.2.0", False, "26.10.0", "26.10.0"),
            ("26.2.0", False, "26.1.0", None),
            ("26.2.0", True, "24.1.0", None),
            ("26", True, "24.1.0", None),
            ("26.2.0", True, "28.0.0", "28.0.0"),
            ("26.9.0", False, "26.10.0", None),
        ]:
            run.side_effect = [candidate, releases]
            self.assertEqual(policy.node_update(pin, breaking, ".", {}), expected)
            self.assertIn("0s", run.call_args.args)

    @patch.object(policy, "run")
    def test_age_never_downgrades_fixture(self, run):
        run.side_effect = ["3.14.2", "3.14.2\n3.15.1"]
        self.assertIsNone(policy.newer_release("python", "3.15.1", "python", ".", {}))
        self.assertEqual(run.call_args.args[1], "python")

    @patch.object(policy, "newer_release", side_effect=[None, "1.28.0"])
    @patch.object(policy, "node_update")
    @patch.object(policy, "run")
    def test_perf_fixture_keeps_exact_pin_on_current_node_major(
        self, run, update, _release
    ):
        update.return_value = "26.15.0"
        policy.tools("benchmark-perf")
        self.assertIn("node@26.15.0", run.call_args.args)
        self.assertIn("go@1.28.0", run.call_args.args)
        self.assertNotIn("python", run.call_args.args)
        self.assertIn("--pin", run.call_args.args)
        self.assertNotIn("node", run.call_args.args)
        run.reset_mock()
        update.return_value = None
        policy.tools("benchmark-perf-breaking-node")
        run.assert_not_called()
        update.return_value = "99.1.0"
        policy.tools("benchmark-perf-breaking-node")
        self.assertIn("node@99.1.0", run.call_args.args)
        self.assertIn("--pin", run.call_args.args)

    def test_restore_aube_group_on_tool_mismatch(self):
        from pathlib import Path
        from tempfile import TemporaryDirectory

        with TemporaryDirectory() as tmp, patch.object(policy, "ROOT", Path(tmp)):
            files = [
                Path(tmp) / name for name in ("Cargo.toml", "Cargo.lock", "mise.lock")
            ]
            for path in files:
                path.write_bytes(b"original")

            def mismatch(*args):
                for path in files:
                    path.write_bytes(b"updated")
                raise ValueError("mismatch")

            with (
                patch.object(policy, "refresh", side_effect=mismatch),
                self.assertRaises(ValueError),
            ):
                policy.packages("cargo", "aube", [])
            self.assertTrue(all(path.read_bytes() == b"original" for path in files))

    def test_consolidate_duplicate_crate(self):
        from pathlib import Path
        from tempfile import TemporaryDirectory

        with TemporaryDirectory() as tmp, patch.object(policy, "ROOT", Path(tmp)):
            path = Path(tmp) / "Cargo.lock"
            one = '[[package]]\nname="usage-lib"\nversion="1.0.0"\nsource="registry+https://github.com/rust-lang/crates.io-index"\n'
            two = one.replace("1.0.0", "2.0.0")
            path.write_text(one + two)
            with patch.object(
                policy, "run", side_effect=lambda *args: path.write_text(two)
            ):
                policy.packages("cargo", "usage", [])
            self.assertEqual(path.read_text(), two)

    def test_existing_npm_pins_are_exact(self):
        pins = policy.npm_env()["AUBE_MINIMUM_RELEASE_AGE_EXCLUDE"].split(",")
        self.assertGreater(len(pins), 0)
        for pin in pins:
            self.assertRegex(pin, r"@\d+\.\d+\.\d+$")
