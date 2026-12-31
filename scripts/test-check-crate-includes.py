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
    def problems(self, files, packaged=()):
        """Check a crate whose package holds its Rust files and `packaged`."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, content in files.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(content)
            found = check.check_crate(root, {*files, *packaged})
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

    def test_test_files(self):
        include = 'include_str!("missing.txt");'
        files = {
            "src/tests.rs": include,
            "src/a/tests/deep.rs": include,
            "tests/integration.rs": include,
            "src/a/latests.rs": include,
        }
        self.assertEqual(self.problems(files), [("src/a/latests.rs", 1)])

    def test_nested_block_comment(self):
        source = '/* outer /* inner */ " */\ninclude_str!("missing.txt");'
        self.assertEqual(self.problems({"src/lib.rs": source}), [("src/lib.rs", 2)])

    def test_space_before_the_bang(self):
        source = 'include_str ! ("missing.txt");'
        self.assertEqual(self.problems({"src/lib.rs": source}), [("src/lib.rs", 1)])

    def test_included_code_must_be_an_rs_file(self):
        files = {"src/lib.rs": 'include!("a.rs");\ninclude!("b.inc");'}
        self.assertEqual(
            self.problems(files, ["src/a.rs", "src/b.inc"]), [("src/lib.rs", 2)]
        )

    def test_loading_a_test_file_must_be_for_tests(self):
        for load in (
            "mod tests;",
            'include!("tests.rs");',
            '#[path = "tests/a.rs"] mod a;',
            '#[cfg_attr(unix, path = "tests.rs")] mod a;',
        ):
            files = {
                "src/lib.rs": f"#[cfg(test)]\n{load}",
                "src/a.rs": load,
                "src/tests.rs": "",
                "src/tests/a.rs": "",
            }
            with self.subTest(load):
                self.assertEqual(self.problems(files), [("src/a.rs", 1)])


if __name__ == "__main__":
    unittest.main()
