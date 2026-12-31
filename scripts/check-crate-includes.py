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
MODULE = re.compile(
    r"(?P<attributes>(?:#\[[^\]]*\]\s*)*)"
    r"(?:\bpub(?:\([^)]*\))?\s+)?\bmod\s+(?:r#)?(?P<name>\w+)\s*;"
)
INLINE_MODULE = re.compile(
    r"(?P<attributes>(?:#\[[^\]]*\]\s*)*)"
    r"(?:\bpub(?:\([^)]*\))?\s+)?\bmod\s+(?:r#)?(?P<name>\w+)\s*(?=\{)"
)
PATH = re.compile(r'#\[path\s*=\s*"([^"]+)"\]')
CFG_PATH = re.compile(r'#\[cfg_attr\([^\]]*\bpath\s*=\s*"([^"]+)"')
MACRO = re.compile(r"\binclude(?:_str|_bytes)?!\s*[(\[{]")
LITERAL = re.compile(r'\s*"([^"\\]*)"\s*,?\s*[)\]}]')
MANIFEST_DIR = re.compile(
    r'\s*concat!\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"\\]*)"\s*,?\s*\)'
)
OUT_DIR = re.compile(r'\s*concat!\(\s*env!\(\s*"OUT_DIR"\s*\)')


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
    """Return (includes, modules) of one Rust file.

    An include is (line, kind, path) where kind is "file" for a path relative to
    the source file, "manifest" for one relative to the crate, "unknown", or
    "moved" for an inline module whose children this cannot find. A
    module is (enclosing inline modules, name, `path` attributes, whether the
    name's own file can be used too, whether it is only for tests) for each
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

    inline = [
        (match.end(), item_end(code, match.end()), match["name"])
        for match in INLINE_MODULE.finditer(code)
    ]
    modules = []
    for match in MODULE.finditer(code):
        at = match.start("name")
        attributes = source[slice(*match.span("attributes"))]
        fixed = PATH.findall(attributes)
        modules.append(
            (
                [name for start, end, name in inline if start < at < end],
                match["name"],
                fixed or CFG_PATH.findall(attributes),
                not fixed,
                in_test(at),
            )
        )

    includes = []
    for match in INLINE_MODULE.finditer(code):
        attributes = source[slice(*match.span("attributes"))]
        moved = PATH.search(attributes) or CFG_PATH.search(attributes)
        if moved and not in_test(match.start("name")):
            line = source.count("\n", 0, match.start("name")) + 1
            includes.append((line, "moved", ""))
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


def reach(roots, modules, tests):
    """Return the files that the crate roots pull in with `mod name;`.

    With `tests`, this includes the modules that only tests use.
    """
    # Whether a file's modules are next to it, as for `mod.rs`, or in a directory
    # named after it. Which one depends on how the file itself is declared.
    pending = [(root, True) for root in roots]
    seen = set()
    while pending:
        file, beside = item = pending.pop()
        if item in seen or file not in modules:
            continue
        seen.add(item)
        children = file.parent if beside else file.with_suffix("")
        for inline, name, paths, by_name, test in modules[file]:
            if test and not tests:
                continue
            directory = children.joinpath(*inline)
            for path in paths:
                base = directory if inline else file.parent
                pending.append((Path(os.path.normpath(base / path)), True))
            if by_name:
                pending.append((directory / f"{name}.rs", False))
                pending.append((directory / name / "mod.rs", True))
    return {file for file, _ in seen}


def check_crate(root, packaged, roots):
    """Return a problem for each embedded file that `packaged` lacks.

    `roots` are the files Cargo compiles for the library, binaries and build
    script.
    """
    scanned = {}
    modules = {}
    for name in sorted(packaged):
        if name.endswith(".rs") and (root / name).is_file():
            file = root / name
            scanned[file], modules[file] = scan(file.read_text(encoding="utf-8"))

    # A file that neither finds is checked too, in case a macro declares it.
    only_tests = reach(roots, modules, True) - reach(roots, modules, False)

    problems = []
    for file, includes in scanned.items():
        relative = file.relative_to(root)
        # Cargo builds these directories only for tests and benchmarks.
        if relative.parts[0] in ("tests", "benches", "examples"):
            continue
        if file in only_tests:
            continue
        for line, kind, path in includes:
            if kind == "unknown":
                problems.append((file, line, "embeds a path this check cannot read"))
                continue
            if kind == "moved":
                problems.append(
                    (
                        file,
                        line,
                        "has a path attribute on an inline module, which this check"
                        " cannot follow",
                    )
                )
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
        roots = [
            Path(target["src_path"])
            for target in package["targets"]
            if not {"test", "bench", "example"} & set(target["kind"])
        ]
        files = set(listing.replace("\\", "/").splitlines())
        for file, line, problem in check_crate(manifest.parent, files, roots):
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
