#!/usr/bin/env python3
"""Check that published crates contain the files their source embeds.

`include_str!`, `include_bytes!` and `include!` read files at compile time. If a
file is missing from the `include` list in Cargo.toml, the repository still
builds, but `cargo install` fails. The release publishes with `--no-verify`, so
Cargo does not notice either.

This reads the source instead of building it, so it takes seconds and also
covers code that only compiles on macOS or Windows. Code under `#[cfg(test)]`
is skipped: tests are never built from a published crate. Files that a build
script opens at run time are not covered.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

# Comments and literals, so that braces and macro names in them are not code.
# Block comments nest in Rust; none here do, and one that did would only leave
# extra text to scan.
TOKEN = re.compile(
    r"""
    //[^\n]*
    | /\*.*?\*/
    | \b[bc]?r(?P<hashes>\#*)".*?"(?P=hashes)
    | \b[bc]?"(?:\\.|[^"\\])*"
    | "(?:\\.|[^"\\])*"
    | '(?:\\(?:u\{[^}]*\}|x..|.)|[^'\\])'
    """,
    re.S | re.X,
)
CFG_TEST = re.compile(r"#\[cfg\((?:test|all\(\s*test\b[^\]]*)\)\]")
ATTRIBUTE = re.compile(r"\s*#\[[^\]]*\]")
MODULE = re.compile(
    r"(?P<attributes>(?:#\[[^\]]*\]\s*)*)"
    r"(?:\bpub(?:\([^)]*\))?\s+)?\bmod\s+(?:r#)?(?P<name>\w+)\s*;"
)
PATH = re.compile(r'#\[path\s*=\s*"([^"]+)"\]')
MACRO = re.compile(r"\binclude(?:_str|_bytes)?!\s*[(\[{]")
LITERAL = re.compile(r'\s*"([^"\\]*)"\s*,?\s*[)\]}]')
MANIFEST_DIR = re.compile(
    r'\s*concat!\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"\\]*)"\s*,?\s*\)'
)
OUT_DIR = re.compile(r'\s*concat!\(\s*env!\(\s*"OUT_DIR"\s*\)')


def mask(source):
    """Blank out comments and literals, keeping every offset."""
    return TOKEN.sub(lambda m: re.sub(r"[^\n]", " ", m[0]), source)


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
    """Return (includes, modules) of one Rust file.

    An include is (line, kind, path) where kind is "file" for a path relative to
    the source file, "manifest" for one relative to the crate, or "unknown". A
    module is (name, `#[path]` or None, whether it is only for tests) for each
    `mod name;`.
    """
    code = mask(source)
    skipped = []
    for match in CFG_TEST.finditer(code):
        start = match.end()
        while attribute := ATTRIBUTE.match(code, start):
            start = attribute.end()
        skipped.append((match.start(), item_end(code, start)))

    def in_test(at):
        return any(start <= at < end for start, end in skipped)

    modules = []
    for match in MODULE.finditer(code):
        path = PATH.search(source[slice(*match.span("attributes"))])
        modules.append((match["name"], path and path[1], in_test(match.start("name"))))

    includes = []
    for match in MACRO.finditer(code):
        if in_test(match.start()):
            continue
        line = source.count("\n", 0, match.start()) + 1
        if literal := LITERAL.match(source, match.end()):
            includes.append((line, "file", literal[1]))
        elif literal := MANIFEST_DIR.match(source, match.end()):
            includes.append((line, "manifest", literal[1].lstrip("/")))
        elif not OUT_DIR.match(source, match.end()):
            includes.append((line, "unknown", ""))
    return includes, modules


def module_paths(file, name, path):
    """Where the module `name` declared in `file` can live, and its children."""
    if path:
        target = file.parent / path
        return [target, target.with_suffix("")]
    parent = file.parent
    if file.name not in ("mod.rs", "lib.rs", "main.rs"):
        parent = parent / file.stem
    return [parent / f"{name}.rs", parent / name]


def check_crate(root, packaged):
    """Return a problem for each embedded file that `packaged` lacks."""
    scanned = {}
    children = {}
    tests = set()
    for name in sorted(packaged):
        if name.endswith(".rs") and (root / name).is_file():
            file = root / name
            includes, modules = scan(file.read_text(encoding="utf-8"))
            scanned[file] = includes
            children[file] = []
            for module, path, test in modules:
                paths = module_paths(file, module, path)
                if test:
                    tests.update(paths)
                else:
                    children[file] += [paths[0], paths[1] / "mod.rs"]

    # A file can be a test module in one place and a normal one in another, so
    # follow the normal declarations from the files that are not tests.
    shipped = {
        file
        for file in scanned
        if file not in tests and tests.isdisjoint(file.parents)
    }
    pending = list(shipped)
    while pending:
        for child in children[pending.pop()]:
            if child in scanned and child not in shipped:
                shipped.add(child)
                pending.append(child)

    problems = []
    for file, includes in scanned.items():
        relative = file.relative_to(root)
        # Cargo builds these directories only for tests and benchmarks.
        if relative.parts[0] in ("tests", "benches", "examples"):
            continue
        if file not in shipped:
            continue
        for line, kind, path in includes:
            if kind == "unknown":
                problems.append((file, line, "embeds a path this check cannot read"))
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
        for file, line, problem in check_crate(
            manifest.parent, set(listing.replace("\\", "/").splitlines())
        ):
            failed = True
            print(
                f"{file.relative_to(workspace)}:{line}: {package['name']} {problem}",
                file=sys.stderr,
            )
    if failed:
        print(
            "\nInstalling these crates with `cargo install` would fail. Add the files"
            " to `include` in the crate's Cargo.toml.",
            file=sys.stderr,
        )
        return 1
    print(f"{checked} published crates contain every file their source embeds.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
