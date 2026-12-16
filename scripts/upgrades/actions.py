"""Use jactionlint's pinned-action resolver and GitHub's lockfile writer."""

import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[2]
USE = re.compile(r"^\s*(?:- )?uses: ([\w./-]+)@[0-9a-f]{40}\s+# v?(\d+)\b")
# This workflow has no tag for its pinned commit. Leave it for manual review.
EXCLUDE = (
    r"^(taiki-e/install-action|jdx/workflows/\.github/workflows/link-discussions\.yml)$"
)


def group(old, new):
    before, after = USE.match(old), USE.match(new)
    if not before or not after or before[1] != after[1]:
        raise ValueError(f"unexpected action change {old!r} -> {new!r}")
    if before[2] != after[2]:
        return "actions-breaking-" + before[1].replace("/", "-").lower()
    return "actions"


def updates():
    # Resolve in a copy without actions.lock. jactionlint --apply would
    # otherwise relock *all* groups through the gh extension at once.
    with TemporaryDirectory() as directory:
        temp = Path(directory)
        subprocess.run(["git", "init", "-q"], cwd=temp, check=True)
        shutil.copytree(
            ROOT / ".github",
            temp / ".github",
            ignore=shutil.ignore_patterns("actions.lock"),
        )
        output = subprocess.check_output(
            [
                "jactionlint",
                "update",
                "--apply",
                "--freeze",
                "--min-age=7",
                "--format=json",
                "--exclude-action=" + EXCLUDE,
                "--action-rule=^jdx/(workflows|renovate-config)[/@]=cooldown:0",
            ],
            cwd=temp,
        )
        for result in json.loads(output):
            if result["kind"] == "update-unverified":
                raise ValueError(result["message"])
        for path in sorted((temp / ".github").rglob("*.yml")):
            source = ROOT / path.relative_to(temp)
            old = source.read_bytes().decode().splitlines(keepends=True)
            new = path.read_bytes().decode().splitlines(keepends=True)
            offset = 0
            for line, changed in zip(old, new, strict=True):
                if changed.rstrip("\r\n") != line.rstrip("\r\n"):
                    ending = line[len(line.rstrip("\r\n")) :]
                    yield (
                        group(line, changed),
                        source,
                        (offset, offset + len(line)),
                        changed.rstrip("\r\n") + ending,
                    )
                offset += len(line)
    # The docs jobs pin the mise binary as a separate mise-action input.
    release = (
        subprocess.check_output(
            ["gh", "api", "repos/jdx/mise/releases/latest", "--jq", ".tag_name"],
            text=True,
        )
        .strip()
        .removeprefix("v")
    )
    if not re.fullmatch(r"\d{4}\.\d+\.\d+", release):
        raise ValueError("expected a stable mise release")
    path = ROOT / ".github/workflows/docs-impl.yml"
    for match in re.finditer(
        r"^          version: (\d{4}\.\d+\.\d+)(?=\r?$)",
        path.read_bytes().decode(),
        re.M,
    ):
        if match[1] != release:
            yield "actions", path, match.span(1), release


def relock():
    for args in (["--no-interactive", "--no-narrow"], ["--verify-local"]):
        subprocess.run(
            ["gh-actions-lock", *args], cwd=ROOT, check=True, stdout=sys.stderr
        )
    subprocess.run(["jactionlint"], cwd=ROOT, check=True, stdout=sys.stderr)
