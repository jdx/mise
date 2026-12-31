"""Tests for scripts/check-crate-includes.py."""

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check-crate-includes.py"
SPEC = importlib.util.spec_from_file_location("check_crate_includes", SCRIPT)
check = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check)


class CheckCrateTests(unittest.TestCase):
    def problems(self, files, packaged=(), root_file="src/lib.rs"):
        """Check a crate whose package holds its Rust files and `packaged`."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, content in files.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(content)
            found = check.check_crate(
                root, {*files, *packaged}, [root / root_file]
            )
            return [
                (file.relative_to(root).as_posix(), line) for file, line, _ in found
            ]

    def test_missing_file(self):
        files = {"src/a/b.rs": '\nconst A: &str = include_str!("b.rb");\n'}
        self.assertEqual(self.problems(files), [("src/a/b.rs", 2)])
        self.assertEqual(self.problems(files, ["src/a/b.rb"]), [])

    def test_path_forms(self):
        files = {
            "src/lib.rs": """
                include_bytes!(
                    "../key.pub",
                );
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/lua/x.lua"));
                include!(concat!(env!("OUT_DIR"), "/built.rs"));
            """
        }
        self.assertEqual(self.problems(files, ["key.pub", "lua/x.lua"]), [])
        self.assertEqual(
            self.problems(files), [("src/lib.rs", 2), ("src/lib.rs", 5)]
        )

    def test_unreadable_path_is_a_problem(self):
        self.assertEqual(
            self.problems({"src/lib.rs": "include_str!($path);"}), [("src/lib.rs", 1)]
        )

    def test_code_after_a_test_module_is_checked(self):
        # The brace and quote in the literals must not move the module's end.
        source = """
#[cfg(test)]
mod tests {
    const A: &str = r#"
}
"}"#;
    const B: char = '"';
    const C: &str = include_str!("fixture.json");
}
// include_str!("comment")
fn f<'a>(x: &'a str) { include_str!("missing.txt"); }
"""
        self.assertEqual(self.problems({"src/lib.rs": source}), [("src/lib.rs", 11)])

    def test_test_modules_in_other_files(self):
        include = 'include_str!("missing.txt");'
        files = {
            "src/lib.rs": "#[cfg(test)]\nmod tests;\nmod real;",
            "src/tests.rs": "mod deep;" + include,
            "src/tests/deep.rs": include,
            "src/real.rs": '#[cfg(test)]\n#[path = "real_checks.rs"]\nmod t;' + include,
            "src/real_checks.rs": include,
            "tests/integration.rs": include,
        }
        self.assertEqual(self.problems(files), [("src/real.rs", 3)])

    def test_module_shared_with_tests(self):
        include = 'include_str!("missing.txt");'
        files = {
            "src/lib.rs": 'mod shared;\n#[cfg(test)]\n#[path = "shared.rs"]\nmod copy;',
            "src/shared.rs": "mod child;" + include,
            "src/shared/child.rs": include,
        }
        self.assertEqual(
            self.problems(files), [("src/shared.rs", 1), ("src/shared/child.rs", 1)]
        )

    def test_nested_block_comment(self):
        source = '/* outer /* inner */ " */\ninclude_str!("missing.txt");'
        self.assertEqual(self.problems({"src/lib.rs": source}), [("src/lib.rs", 2)])

    def test_shared_module_of_a_custom_crate_root(self):
        files = {
            "src/tool.rs": 'mod shared;\n#[cfg(test)]\n#[path = "shared.rs"]\nmod copy;',
            "src/shared.rs": 'include_str!("missing.txt");',
        }
        self.assertEqual(
            self.problems(files, root_file="src/tool.rs"), [("src/shared.rs", 1)]
        )

    def test_shared_module_inside_an_inline_module(self):
        files = {
            "src/lib.rs": """
mod outer { mod shared; }
#[cfg(test)]
#[path = "outer/shared.rs"]
mod copy;
""",
            "src/outer/shared.rs": 'include_str!("missing.txt");',
        }
        self.assertEqual(self.problems(files), [("src/outer/shared.rs", 1)])

    def test_test_module_of_a_platform_module(self):
        files = {
            "src/lib.rs": '#[cfg_attr(windows, path = "sys_windows.rs")]\nmod sys;',
            "src/sys.rs": "",
            "src/sys_windows.rs": "#[cfg(test)]\nmod tests;",
            "src/tests.rs": 'include_str!("missing.txt");',
        }
        self.assertEqual(self.problems(files), [])

    def test_path_on_an_inline_module_is_a_problem(self):
        for attribute in ('path = "a"', 'cfg_attr(unix, path = "a")'):
            files = {
                "src/lib.rs": f"#[{attribute}]\nmod outer {{ mod shared; }}",
                "src/a/shared.rs": "",
            }
            self.assertEqual(self.problems(files), [("src/lib.rs", 2)])


if __name__ == "__main__":
    unittest.main()
