"""Export a patch per group from independent checkouts, without write credentials."""

from pathlib import Path
import json
import os
import subprocess
import sys
from tempfile import TemporaryDirectory

import policy


def prepare(group, names, destination):
    with TemporaryDirectory() as tmp:
        cwd = Path(tmp) / "mise"
        subprocess.run(
            [
                "git",
                "clone",
                "-q",
                "--local",
                "--no-hardlinks",
                str(policy.ROOT),
                str(cwd),
            ],
            check=True,
        )
        # Resolve in a fresh process so config and tool paths come from this
        # checkout. A failed resolver can never bleed into another group's diff.
        args = [
            sys.executable,
            "-B",
            "scripts/upgrades/prepare.py",
            "apply",
            group,
            json.dumps(names),
        ]
        result = subprocess.run(
            args,
            cwd=cwd,
            capture_output=True,
            text=True,
            env={
                **os.environ,
                "MISE_TRUSTED_CONFIG_PATHS": str(cwd),
                "MISE_EXPERIMENTAL": "1",
            },
        )
        if result.returncode:
            print(result.stderr, file=sys.stderr)
            if (
                group.startswith("cargo-")
                and "no compatible release before" in result.stderr
            ):
                print(f"::notice::Deferring {group} until its dependency is old enough")
                return False
            result.check_returncode()
        subprocess.run(["git", "add", "-A"], check=True, cwd=cwd)
        subprocess.run(["git", "diff", "--cached", "--check"], check=True, cwd=cwd)
        patch = subprocess.check_output(
            ["git", "diff", "--cached", "--binary", "--no-renames"], cwd=cwd
        )
        if patch:
            (destination / (group + ".patch")).write_bytes(patch)
        # CI groups are planned only when an edit exists. If the second
        # lookup can't reproduce it, wait for the next complete scan.
        return bool(patch) or not group.startswith(("docker", "actions", "rust"))


def export(scope, destination):
    destination.mkdir(parents=True, exist_ok=True)
    failures = []
    deferred = set()
    for group, names in policy.plan(scope, deferred).items():
        print(f"::group::{group}", flush=True)
        try:
            if not prepare(group, names, destination):
                deferred.add(group)
        except subprocess.CalledProcessError:
            print(f"::error::Could not prepare {group}", flush=True)
            failures.append(group)
        finally:
            print("::endgroup::", flush=True)
    # Keep the artifact present even on a no-op day. The publisher reports
    # failed groups after processing the independent successful patches.
    (destination / "failures.json").write_text(json.dumps(failures))
    (destination / "deferred.json").write_text(json.dumps(sorted(deferred)))


if __name__ == "__main__":
    if sys.argv[1] == "apply":
        policy.apply(sys.argv[2], json.loads(sys.argv[3]))
    else:
        export(sys.argv[1], Path(sys.argv[2]))
