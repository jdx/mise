"""Publish one dependency patch using a private index in a clean main checkout."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

from policy import PROJECTS

MARKER = "<!-- mise-dependency-upgrade -->"


def git(*args, **kwargs):
    return subprocess.check_output(
        [
            "git",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
            *args,
        ],
        text=True,
        **kwargs,
    ).removesuffix("\n")


def branch_prs(branch, old):
    prs = json.loads(
        subprocess.check_output(
            [
                "gh",
                "pr",
                "list",
                "--repo",
                "jdx/mise",
                "--head",
                branch,
                "--base",
                "main",
                "--json",
                "number,body,headRefOid,isCrossRepository",
            ]
        )
    )
    # --head can match a fork with the same branch name. Only a PR
    # from this repository represents the ref we would update.
    prs = [pr for pr in prs if not pr["isCrossRepository"]]
    if any(MARKER not in (pr["body"] or "") or pr["headRefOid"] != old for pr in prs):
        raise ValueError(f"unmanaged or changed PR for {branch}")
    return prs


def allowed(group, path):
    if group in PROJECTS:
        root = Path(PROJECTS[group])
        if path in (root / "mise.lock", root / "mise.toml"):
            return True
        # npm tool sidecars are two levels below the locks directory.
        locks = root / ".mise/locks"
        return (
            path.is_relative_to(locks)
            and len(path.relative_to(locks).parts) == 3
            and path.name in ("package.json", "aube-lock.yaml")
        )
    if group.startswith("cargo-"):
        return (
            path in (Path("Cargo.toml"), Path("Cargo.lock"))
            or path.match("crates/*/Cargo.toml")
            and len(path.parts) == 3
            or group == "cargo-aube"
            and path == Path("mise.lock")
        )
    if group.startswith("npm-"):
        return str(path) in ("package.json", "aube-lock.yaml")
    if group == "rust":
        return path == Path("rust-toolchain.toml")
    workflow = path.parent == Path(".github/workflows") and path.suffix == ".yml"
    if group == "docker-perf-runner":
        return path in (
            Path(".github/workflows/perf.yml"),
            Path(".github/workflows/perf-pr.yml"),
        )
    if group == "docker" or group.startswith("docker-breaking-"):
        return (
            workflow
            or path
            in (
                Path("Dockerfile"),
                Path(".oss-scanner/Dockerfile"),
                Path("docs/.vitepress/showreel-capture/Dockerfile"),
            )
            or len(path.parts) == 3
            and path.match("packaging/*/Dockerfile")
        )
    if group == "actions" or group.startswith("actions-breaking-"):
        return (
            workflow
            or str(path) == ".github/workflows/actions.lock"
            or len(path.parts) == 4
            and path.match(".github/actions/*/action.yml")
        )
    return False


def check_workflow(group, name):
    # Resolver output is data. Only the expected pins may move in a
    # workflow, even if a compromised tool writes another job or step.
    def normalize(text):
        if group.startswith("actions"):
            text = re.sub(
                r"^(\s*(?:- )?uses: [\w./-]+@)[a-f0-9]{40} +# v?[0-9.]+$",
                r"\1PIN",
                text,
                flags=re.M,
            )
            if name == ".github/workflows/docs-impl.yml":
                text = re.sub(
                    r"^          version: \d{4}\.\d+\.\d+$",
                    "          version: PIN",
                    text,
                    flags=re.M,
                )
            return text
        if name in (".github/workflows/perf.yml", ".github/workflows/perf-pr.yml"):
            image = re.search(
                r"^ +image: ghcr\.io/jdx/perf-runner:[\w.-]+@sha256:([0-9a-f]{64})$",
                text,
                re.M,
            )
            if image:
                text = re.sub(
                    r"^(  TAK_RUNNER: [\w.-]+-img)" + image[1][:8] + "$",
                    r"\1PIN",
                    text,
                    flags=re.M,
                )
        return re.sub(
            r"(ghcr.io/jdx/(?:perf-runner|mise)(?::[\w.-]+)?@sha256:)[0-9a-f]{64}",
            r"\1PIN",
            text,
        )

    if normalize(git("show", "HEAD:" + name)) != normalize(git("show", ":" + name)):
        raise ValueError(f"unexpected workflow edit in {name}")


def check_actions_lock():
    # Resolve from the trusted base lock, never the proposed one. This
    # also catches changed pins with a missing lockfile update.
    lock = ".github/workflows/actions.lock"
    with TemporaryDirectory() as directory:
        root = Path(directory)
        for name in git(
            "ls-files", "-z", "--", ".github/workflows", ".github/actions"
        ).split("\0"):
            if not name or not name.endswith((".yml", ".yaml")):
                continue
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(
                subprocess.check_output(["git", "cat-file", "blob", ":" + name])
            )
        target = root / lock
        target.write_bytes(
            subprocess.check_output(["git", "cat-file", "blob", "HEAD:" + lock])
        )
        proposed = subprocess.check_output(["git", "cat-file", "blob", ":" + lock])
        env = os.environ.copy()
        env.pop("GIT_INDEX_FILE", None)
        env.pop("GH_TOKEN", None)
        if token := env.pop("LOCK_READ_TOKEN", None):
            env["GH_TOKEN"] = token
        subprocess.run(["git", "init", "-q"], cwd=root, env=env, check=True)
        subprocess.run(
            ["gh-actions-lock", "--no-interactive", "--no-narrow"],
            cwd=root,
            env=env,
            check=True,
        )
        if target.read_bytes() != proposed:
            raise ValueError("actions.lock does not match the proposed workflow pins")


def check_patch(group):
    paths = git("diff", "--cached", "--no-renames", "--name-only", "-z").split("\0")
    for name in filter(None, paths):
        path = Path(name)
        if not allowed(group, path):
            raise ValueError(f"unexpected path for {group}: {path}")
        if path.suffix == ".yml":
            check_workflow(group, name)
        entry = git("--literal-pathspecs", "ls-files", "-s", "--", name)
        if not entry and group in PROJECTS and ".mise/locks/" in name:
            continue
        if not entry.startswith("100644 "):
            raise ValueError(f"unexpected mode for {name}")
    git("diff", "--cached", "--check")
    if group == "actions" or group.startswith("actions-breaking-"):
        check_actions_lock()


def managed_tip(old, title):
    # An amend --no-edit keeps the bot's subject and author. Record the
    # exact tree we produced, and require the bot as committer as well.
    email = "41898282+github-actions[bot]@users.noreply.github.com"
    tree = git("rev-parse", old + "^{tree}")
    return git("log", "-1", "--format=%ae%n%ce", old).splitlines() == [
        email,
        email,
    ] and git("log", "-1", "--format=%B", old).splitlines() == [
        title,
        "",
        "Mise-Update-Tree: " + tree,
    ]


def close_obsolete(number, ref, old):
    # GitHub has no conditional close. Compare immediately beforehand,
    # then compensate if a maintainer pushed while the API call ran.
    def tip():
        return git("ls-remote", "origin", ref).split("\t")[0]

    args = [str(number), "--repo", "jdx/mise"]
    if tip() != old:
        raise ValueError(f"refusing to close updated PR #{number}")
    subprocess.run(["gh", "pr", "close", *args], check=True)
    if tip() != old:
        subprocess.run(["gh", "pr", "reopen", *args], check=True)
        raise ValueError(f"branch changed while closing PR #{number}, reopened")


def publish(group, patch, preview):
    if not re.fullmatch("[a-zA-Z0-9][a-zA-Z0-9._-]{0,119}", group):
        raise ValueError("invalid group")
    branch = "mise/deps/" + group
    ref = "refs/heads/" + branch
    git("read-tree", "HEAD")
    if patch is not None:
        git("apply", "--cached", "--whitespace=error", "--", str(patch))
    check_patch(group)
    if preview:
        print(group, git("diff", "--cached", "--stat"))
        return
    tree = git("write-tree")
    obsolete = tree == git("rev-parse", "HEAD^{tree}")
    old = git("ls-remote", "origin", ref).split("\t")[0]
    prs = branch_prs(branch, old)
    title = "chore(deps): update " + group.replace("-", " ")
    if old:
        git("fetch", "--no-tags", "origin", ref)
        if git("rev-parse", "FETCH_HEAD") != old or not managed_tip(old, title):
            raise ValueError(f"refusing to overwrite {branch}")
        if prs and not obsolete and git("rev-parse", old + "^{tree}") == tree:
            return
    if git("ls-remote", "origin", "refs/heads/main").split("\t")[0] != git(
        "rev-parse", "HEAD"
    ):
        raise ValueError("main advanced during planning, rerun the upgrade")
    if obsolete:
        for pr in prs:
            close_obsolete(pr["number"], ref, old)
        return
    commit = git(
        "-c",
        "user.name=github-actions[bot]",
        "-c",
        "user.email=41898282+github-actions[bot]@users.noreply.github.com",
        "commit-tree",
        tree,
        "-p",
        "HEAD",
        "-m",
        title,
        "-m",
        "Mise-Update-Tree: " + tree,
    )
    git("push", f"--force-with-lease={ref}:{old}", "origin", f"{commit}:{ref}")
    if not prs:
        body = f"{MARKER}\n\nScheduled dependency refresh for `{group}`. Review the diff and CI before merging.\n\nTo reproduce from main, run `mise run deps:updates --apply {group}`."
        subprocess.run(
            [
                "gh",
                "pr",
                "create",
                "--repo",
                "jdx/mise",
                "--base",
                "main",
                "--head",
                branch,
                "--title",
                title,
                "--body",
                body,
            ],
            check=True,
        )


def open_groups(scope):
    # A vanished breaking update no longer appears in the plan. Only
    # reconcile open bot PRs for the scope that actually ran. publish()
    # verifies the ref, bot commit and current main again before closing.
    prs = json.loads(
        subprocess.check_output(
            [
                "gh",
                "pr",
                "list",
                "--repo",
                "jdx/mise",
                "--base",
                "main",
                "--state",
                "open",
                "--limit",
                "1000",
                "--json",
                "body,headRefName,isCrossRepository",
            ]
        )
    )
    groups = set()
    for pr in prs:
        branch = pr["headRefName"]
        if (
            pr["isCrossRepository"]
            or MARKER not in (pr["body"] or "")
            or not branch.startswith("mise/deps/")
        ):
            continue
        group = branch.removeprefix("mise/deps/")
        daily = group in ("cargo-aube", "cargo-jdx", "cargo-usage")
        ci = group.split("-", 1)[0] in ("docker", "actions")
        if (
            scope == "all"
            or (scope == "daily" and daily)
            or (scope == "weekly" and not daily)
            or (scope == "ci" and ci)
        ):
            groups.add(group)
    return groups


def process(directory, preview):
    failures = json.loads((directory / "failures.json").read_text())
    deferred = json.loads((directory / "deferred.json").read_text())
    patches = {path.stem: path for path in directory.glob("*.patch")}
    groups = set(patches)
    if not preview:
        groups |= open_groups(os.environ["SCOPE"]) - set(failures) - set(deferred)
    for group in sorted(groups):
        try:
            patch = patches.get(group)
            if patch is not None and patch.is_symlink():
                raise ValueError("refusing linked artifact")
            publish(group, patch, preview)
        except (ValueError, subprocess.CalledProcessError, OSError) as error:
            print(f"::error::Could not publish {group}: {error}", file=sys.stderr)
            failures.append(group)
    if failures:
        sys.exit("Unresolved groups: " + ", ".join(failures))


def main():
    import argparse

    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--preview", action="store_true")
    args = parser.parse_args()
    with TemporaryDirectory() as directory:
        os.environ["GIT_INDEX_FILE"] = str(Path(directory) / "index")
        process(args.directory, args.preview)


if __name__ == "__main__":
    main()
