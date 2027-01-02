"""Say whether a release commit may be signed before anybody has confirmed it.

check-release-commit.py <commit> <main ref>

Run it in a clone that has both. It passes only if the commit is a single commit
on top of a commit of main and changes nothing but versions and the data that
xtasks/release-plz refreshes. So whoever can push to a release branch, but not
merge into main, can't have code of their own signed.

A refused commit is no error: its macOS binaries are built after confirmation.
"""

import re
import subprocess
import sys
import tomllib

ALLOWED = re.compile(
    r"""
    CHANGELOG\.md | README\.md | default\.nix | snapcraft\.yaml | mise\.lock
    | mise\.usage\.kdl | packaging/rpm/mise\.spec | release-notes/[^/]+\.md
    | docs/\.vitepress/(releases-issues\.json|stars\.data\.ts)
    | completions/.+ | man/.+
    | vendor/aqua-registry/(LICENSE|metadata\.json|registry\.yml)
    """,
    re.VERBOSE,
)
MANIFEST = re.compile(r"Cargo\.toml|crates/[^/]+/Cargo\.toml")


def git(*args):
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def without_own_versions(manifest):
    """Drop the package's version and those of dependencies inside the repository."""
    manifest = tomllib.loads(manifest)
    manifest.get("package", {}).pop("version", None)

    def walk(table):
        for value in table.values():
            if isinstance(value, dict):
                if str(value.get("path", "")).startswith(("crates/", "../")):
                    value.pop("version", None)
                walk(value)

    walk(manifest)
    return manifest


def without_workspace_versions(lock):
    lock = tomllib.loads(lock)
    for package in lock["package"]:
        if "source" not in package:
            package.pop("version")
    return lock


def problem(commit, main):
    parents = git("show", "-s", "--format=%P", commit).split()
    if len(parents) != 1:
        return f"it has {len(parents)} parents"
    parent = parents[0]
    on_main = subprocess.run(["git", "merge-base", "--is-ancestor", parent, main])
    if on_main.returncode:
        return f"its parent {parent} is not on main"
    changes = git("diff", "--raw", "-z", "--no-renames", "--abbrev=40", parent, commit)
    if not changes:
        return "it changes nothing"
    for entry in changes.split("\0:"):
        meta, path = entry.strip("\0").lstrip(":").split("\0")
        old_mode, new_mode, _, _, status = meta.split()
        if status not in "AM" or new_mode not in ("100644", old_mode):
            return f"{path} was removed or changed its type"
        if path == "Cargo.lock":
            normalize = without_workspace_versions
        elif MANIFEST.fullmatch(path):
            normalize = without_own_versions
        elif ALLOWED.fullmatch(path):
            continue
        else:
            return f"it changes {path}"
        if status != "M" or normalize(git("show", f"{parent}:{path}")) != normalize(
            git("show", f"{commit}:{path}")
        ):
            return f"it changes more than our own versions in {path}"
    return None


if __name__ == "__main__":
    reason = problem(*sys.argv[1:])
    if reason:
        sys.exit(f"{sys.argv[1]} can't be signed before confirmation: {reason}")
    print(f"{sys.argv[1]} only changes versions and release data on top of main")
