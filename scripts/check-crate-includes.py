#!/usr/bin/env python3
"""Check that published crates contain the files their source embeds.

`include_str!`, `include_bytes!` and `include!` read files at compile time. If a
file is missing from the `include` list in Cargo.toml, the repository still
builds, but `cargo install` fails. The release publishes with `--no-verify`, so
Cargo does not notice either.

This reads the source instead of building it, so it takes seconds and also
covers code that only compiles on macOS or Windows. Tests are skipped, since
they are never built from a published crate: items under `#[cfg(test)]`, files
named `tests.rs` and everything in a `tests` directory. A test module in a file
with another name is checked like the rest. Loading a test file from code that
is not under `#[cfg(test)]` is an error, since that file is skipped. Files that a build script opens at
run time are not covered.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

# Comments and literals, so that braces and macro names in them are not code.
# Of a block comment this matches only the start, since they nest.
TOKEN = re.compile(
    r"""
    //[^\n]*
    | (?P<block>/\*)
    | \b[bc]?r(?P<hashes>\#*)".*?"(?P=hashes)
    | \b[bc]?"(?:\\.|[^"\\])*"
    | "(?:\\.|[^"\\])*"
    | '(?:\\(?:u\{[^}]*\}|x..|.)|[^'\\])'
    """,
    re.S | re.X,
)
CFG_TEST = re.compile(r"#\[cfg\((?:test|all\(\s*test\b[^\]]*)\)\]")
ATTRIBUTE = re.compile(r"\s*#\[[^\]]*\]")
MACRO = re.compile(r"\binclude(_str|_bytes)?\s*!\s*[(\[{]")
TESTS_MODULE = re.compile(r"\bmod\s+tests\s*;")
PATH_ATTRIBUTE = re.compile(r"#\[[^\]]*\bpath\s*=")
PATH = re.compile(r'\s*"([^"]*)"')
LITERAL = re.compile(r'\s*"([^"\\]*)"\s*,?\s*[)\]}]')
MANIFEST_DIR = re.compile(
    r'\s*concat!\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"\\]*)"\s*,?\s*\)'
)
OUT_DIR = re.compile(r'\s*concat!\(\s*env!\(\s*"OUT_DIR"\s*\)')


def is_test_file(path):
    """Whether this check takes a file for a test because of its name."""
    parts = path.split("/")
    return parts[-1] == "tests.rs" or "tests" in parts[:-1]


def mask(source):
    """Blank out comments and literals, keeping every offset."""
    parts = []
    at = 0
    while match := TOKEN.search(source, at):
        end = match.end()
        if match["block"]:
            depth = 1
            while depth and (edge := re.compile(r"/\*|\*/").search(source, end)):
                depth += 1 if edge[0] == "/*" else -1
                end = edge.end()
            if depth:
                end = len(source)
        parts.append(source[at : match.start()])
        parts.append(re.sub(r"[^\n]", " ", source[match.start() : end]))
        at = end
    return "".join(parts) + source[at:]


def item_end(code, start):
    """The offset after the item at `start`: its `;` or its closing brace."""
    depth = 0
    for at in range(start, len(code)):
        char = code[at]
        if char in "([{":
            depth += 1
        elif char in ")]}":
            depth -= 1
            if depth < 0:
                return at
            if depth == 0 and char == "}":
                return at + 1
        elif char in ";," and depth == 0:
            return at + 1
    return len(code)


def scan(source):
    """Return the (line, kind, path) of each file that a Rust file embeds.

    `kind` is "file" for a path relative to the source file, "manifest" for one
    relative to the crate, or "unknown" for one this cannot read. "tests" marks
    code outside tests that loads a test file.
    """
    code = mask(source)
    tests = []
    for match in CFG_TEST.finditer(code):
        start = match.end()
        while attribute := ATTRIBUTE.match(code, start):
            start = attribute.end()
        tests.append((match.start(), item_end(code, start)))

    includes = []
    for match in [
        *MACRO.finditer(code),
        *TESTS_MODULE.finditer(code),
        *PATH_ATTRIBUTE.finditer(code),
    ]:
        if any(start <= match.start() < end for start, end in tests):
            continue
        line = source.count("\n", 0, match.start()) + 1
        if match.re is TESTS_MODULE:
            includes.append((line, "tests", ""))
            continue
        if match.re is PATH_ATTRIBUTE:
            path = PATH.match(source, match.end())
            if path and is_test_file(path[1]):
                includes.append((line, "tests", ""))
            continue
        if literal := LITERAL.match(source, match.end()):
            kind, path = "file", literal[1]
        elif literal := MANIFEST_DIR.match(source, match.end()):
            kind, path = "manifest", literal[1].lstrip("/")
        elif OUT_DIR.match(source, match.end()):
            continue
        else:
            kind, path = "unknown", ""
        # Only `.rs` files are scanned, so other included code would be missed.
        if not match[1] and not path.endswith(".rs"):
            kind = "unknown"
        elif not match[1] and is_test_file(path):
            kind = "tests"
        includes.append((line, kind, path))
    return includes


def check_crate(root, packaged):
    """Return a problem for each embedded file that `packaged` lacks."""
    problems = []
    for name in sorted(packaged):
        file = root / name
        if not name.endswith(".rs") or not file.is_file():
            continue
        if is_test_file(name):
            continue
        for line, kind, path in scan(file.read_text(encoding="utf-8")):
            if kind == "unknown":
                problems.append((file, line, "embeds a path this check cannot read"))
                continue
            if kind == "tests":
                problems.append((file, line, "loads a test file without #[cfg(test)]"))
                continue
            base = file.parent if kind == "file" else root
            target = os.path.relpath(os.path.normpath(base / path), root)
            target = target.replace(os.sep, "/")
            if target not in packaged:
                problems.append(
                    (file, line, f"embeds {target}, which the package does not contain")
                )
    return problems


def main():
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"]
        )
    )
    workspace = Path(metadata["workspace_root"])
    failed = False
    checked = 0
    for package in metadata["packages"]:
        if package["publish"] == []:
            continue
        listing = subprocess.check_output(
            ["cargo", "package", "--list", "--allow-dirty", "-p", package["name"]],
            cwd=workspace,
            text=True,
        )
        checked += 1
        manifest = Path(package["manifest_path"])
        files = set(listing.replace("\\", "/").splitlines())
        for file, line, problem in check_crate(manifest.parent, files):
            failed = True
            print(
                f"{file.relative_to(workspace)}:{line}: {package['name']} {problem}",
                file=sys.stderr,
            )
    if failed:
        print(
            "\n`cargo install` fails for a crate that lacks a file. Add missing files to"
            " `include` in the crate's Cargo.toml.",
            file=sys.stderr,
        )
        return 1
    print(f"{checked} published crates contain every file their source embeds.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
