"""Repository update policy. Only explicitly listed projects are maintained."""

from collections import defaultdict
from fnmatch import fnmatchcase
from pathlib import Path
import json
import os
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
MISE = os.environ.get("UPGRADE_MISE", os.environ.get("MISE_BIN_PATH", "mise"))
AGE = "7d"
PROJECTS = {
    "tools": ".",
    "benchmark-large": "benchmarks/large-fixture",
    "tools-breaking-node": ".",
    "benchmark-large-breaking-node": "benchmarks/large-fixture",
    "benchmark-sub-breaking-node": "benchmarks/large-fixture/sub",
    "benchmark-perf": "benchmarks/perf-fixture",
    "benchmark-perf-breaking-node": "benchmarks/perf-fixture",
}
# Families with coupled releases take precedence over separate breaking PRs.
FAMILIES = {
    "aube": ("aube", "aube-*"),
    "usage": ("usage-*",),
    "rattler": ("rattler", "rattler_*"),
    "sigstore": ("sigstore-*",),
    "notify": ("notify", "notify-debouncer-full"),
    "phf": ("phf", "phf_codegen"),
}
OWNED = set(
    """
aqua-registry asset-picker aube aube-codes aube-linker aube-lockfile aube-manifest
aube-registry aube-resolver aube-runtime aube-scripts aube-settings aube-store aube-util aube-workspace cible cible-core clap-sort clap_usage clonedir
clonedir_lib clx communique deepmerge deepmerge-derive demand ensembler
entrepot expr-lang fnox fnox-client fnox-core gabarit garni hk jdx-csv-lint jdx-tar
mise mise-cache mise-interactive-config mise-sigstore nd nd_lib osv-bloom
osv-bloom-build pitchfork-cli pklr quick-bool rpkl-jdx rtx-cli
sigstore-verification spinners-jdxcode tak-cli vfox wait-for-gh-rate-limit xx
""".split()
)


def read(path):
    return tomllib.loads((ROOT / path).read_text())


def family(name):
    for key, patterns in FAMILIES.items():
        if any(fnmatchcase(name, pattern) for pattern in patterns):
            return key
    return "jdx" if name in OWNED else None


def docs_release_changes(text):
    def release(ref):
        data = json.loads(
            subprocess.check_output(
                ["gh", "api", "repos/jdx/mise/releases/" + ref],
                text=True,
            )
        )
        return data["tag_name"].removeprefix("v"), data["published_at"]

    version, published = release("latest")
    if not re.fullmatch(r"\d{4}\.\d+\.\d+", version) or not published:
        raise ValueError("expected a stable mise release")
    pins = {}
    for match in re.finditer(
        r"^          version: (\d{4}\.\d+\.\d+)(?=\r?$)", text, re.M
    ):
        current = match[1]
        if current == version:
            continue
        if current not in pins:
            # GitHub can designate an older release as latest.
            pins[current] = release("tags/v" + current)[1]
        if pins[current] and pins[current] < published:
            yield match.span(1), version


def locked_crates():
    for pkg in read("Cargo.lock")["package"]:
        if pkg.get("source") == "registry+https://github.com/rust-lang/crates.io-index":
            yield pkg["name"], pkg["version"]


def deps(provider):
    args = ["deps", "upgrade", provider, "--minimum-release-age", AGE]
    if provider == "cargo":
        for name in sorted(
            {
                name
                for name, _ in locked_crates()
                if name in OWNED or name.startswith("usage-")
            }
        ):
            args.extend(["--age-exclude", name])
    return args


def run(*args, directory=".", capture=False, env=None):
    return subprocess.run(
        [MISE, *args],
        cwd=ROOT / directory,
        check=True,
        text=True,
        stdout=subprocess.PIPE if capture else sys.stderr,
        env={
            **os.environ,
            "MISE_EXPERIMENTAL": "1",
            # Built-in providers need no project config. The rust provider
            # is declared in mise.upgrade.toml.
            **(
                {"MISE_ENV": "upgrade"}
                if args[:3] == ("deps", "upgrade", "rust")
                else {"MISE_NO_CONFIG": "1"}
                if args[0] == "deps"
                else {}
            ),
            **(env or {}),
        },
    ).stdout


def action_updates():
    # These two actions are intentionally held. jdx workflows may update
    # immediately under the shared project policy.
    return [
        *deps("github-actions"),
        "--exclude-package",
        "taiki-e/install-action",
        "--exclude-package",
        "jdx/workflows/.github/workflows/link-discussions.yml",
        "--age-exclude",
        "jdx/workflows",
        "--age-exclude",
        "jdx/renovate-config",
    ]


def docs_pin():
    path = ROOT / ".github/workflows/docs-impl.yml"
    text = path.read_bytes().decode()
    after = text
    for (start, end), version in reversed(list(docs_release_changes(text))):
        after = after[:start] + version + after[end:]
    return path, text, after


def action_groups():
    changes = json.loads(
        run(*action_updates(), "--bump", "--dry-run", "--json", capture=True)
    )
    _, before, after = docs_pin()
    groups = {"actions": []} if before != after else {}
    for name in sorted({change["name"] for change in changes}):
        key = "actions"
        if any(change["breaking"] for change in changes if change["name"] == name):
            key += "-breaking-" + name.replace("/", "-").lower()
        groups.setdefault(key, []).append(name)
    return groups


def apply_actions(group, names):
    if names:
        args = action_updates()
        if group != "actions":
            args.append("--bump")
        for name in names:
            args.extend(["--package", name])
        run(*args)
    if group == "actions":
        # This version input is specific to mise's own docs jobs.
        path, before, after = docs_pin()
        if before != after:
            path.write_bytes(after.encode())
    subprocess.run(["jactionlint"], cwd=ROOT, check=True, stdout=sys.stderr)


PERF = "ghcr.io/jdx/perf-runner"


def image_updates():
    return [
        *deps("docker"),
        "--exclude-path",
        "test",
        "--exclude-path",
        "tests",
        "--exclude-path",
        "examples",
        "--exclude-package",
        "ghcr.io/jdx/mise:copr",
        "--age-exclude",
        "ghcr.io/jdx/mise",
    ]


def image_groups(deferred):
    # Fedora stays on its current major until we test the release builders.
    updates = []
    for args in (["--bump", "--exclude-package", "fedora"], ["--package", "fedora"]):
        updates.extend(
            json.loads(
                run(*image_updates(), *args, "--dry-run", "--json", capture=True)
            )
        )
    groups = defaultdict(set)
    major = {change["name"] for change in updates if change["breaking"]}
    for change in updates:
        name = change["name"]
        key = "docker-perf-runner" if name == PERF else "docker"
        breaking = "docker-breaking-" + name.replace("/", "-")
        if change["deferred"]:
            if deferred is not None:
                deferred.add(key)
                if name != PERF:
                    deferred.add(breaking)
        elif name in major:
            groups[breaking].add(name)
        else:
            groups[key].add(name)
    return {key: sorted(names) for key, names in groups.items()}


def runner_baseline(path, before):
    text = path.read_bytes().decode()
    digest = r"sha256:([a-f0-9]{64})"
    pattern = re.escape(PERF) + r":[\w.-]+@" + digest
    old = re.search(pattern, before)
    new = re.search(pattern, text)
    if not old or not new or old[1] == new[1]:
        return
    if "  TAK_RUNNER:" in text:
        text, count = re.subn(
            r"^(  TAK_RUNNER: [\w.-]+-img)" + old[1][:8] + r"(?=\r?$)",
            lambda m: m[1] + new[1][:8],
            text,
            flags=re.M,
        )
        if not count:
            raise ValueError("perf runner identity does not match its image")
    path.write_bytes(
        text.replace(PERF + "@sha256:" + old[1], PERF + "@sha256:" + new[1]).encode()
    )


def apply_images(group, names):
    perf = {}
    if group == "docker-perf-runner":
        for filename in ("perf.yml", "perf-pr.yml"):
            path = ROOT / ".github/workflows" / filename
            perf[path] = path.read_bytes().decode()
    for name in names:
        args = image_updates()
        if name != "fedora":
            args.append("--bump")
        run(*args, "--package", name)
    for path, before in perf.items():
        runner_baseline(path, before)


def rust_groups():
    # rust-toolchain.toml pins the compiler for CI and the release builds.
    # A new Rust release gets its own PR so CI tries it before main does.
    changes = json.loads(
        run(*deps("rust"), "--bump", "--dry-run", "--json", capture=True)
    )
    return {"rust": []} if changes else {}


def manifest_changes(provider):
    return json.loads(
        run(*deps(provider), "--bump", "--dry-run", "--json", capture=True)
    )


def groups(provider, changes):
    by_name = defaultdict(list)
    for change in changes:
        by_name[change["name"]].append(change)
    result = defaultdict(list)
    for name, updates in sorted(by_name.items()):
        key = family(name) if provider == "cargo" else None
        if not key and any(update["breaking"] for update in updates):
            key = "breaking-" + name.removeprefix("@").replace("/", "--")
        result[f"{provider}-{key or 'regular'}"].append(name)
    for key, packages in result.items():
        if "-breaking-" in key and len(packages) > 1:
            raise ValueError(f"conflicting branch names for {packages}")
    return dict(result)


def npm_env():
    # Exempt exact versions already in the v9 lock. Otherwise aube's strict
    # age filter can downgrade versions merged earlier in the week.
    text = (ROOT / "aube-lock.yaml").read_text()
    packages = text.split("\npackages:\n", 1)[1].split("\nsnapshots:\n", 1)[0]
    pins = re.findall(r"^  '?((?:@[\w.-]+/)?[\w.-]+@\d+\.\d+\.\d+)'?:", packages, re.M)
    return {"AUBE_MINIMUM_RELEASE_AGE_EXCLUDE": ",".join(pins)}


def node_update(current, breaking, directory, env):
    major = current.partition(".")[0]
    request = "node" if breaking else "node@" + major
    candidate = newer_release("node", current, request, directory, env)
    if candidate and (candidate.partition(".")[0] != major) == breaking:
        return candidate
    return None


def newer_release(name, current, request, directory, env):
    candidate = run(
        "latest",
        request,
        "--minimum-release-age",
        AGE,
        directory=directory,
        env=env,
        capture=True,
    ).strip()
    if not candidate or candidate == current:
        return None
    # The cutoff may hide the current pin. Compare in backend release order.
    releases = run(
        "ls-remote",
        name,
        "--minimum-release-age",
        "0s",
        directory=directory,
        env=env,
        capture=True,
    ).splitlines()
    seen_current = False
    for release in releases:
        if release == candidate:
            return candidate if seen_current else None
        if release == current or (
            name == "node" and "." not in current and release.startswith(current + ".")
        ):
            seen_current = True
    return None


def tools(group):
    directory = PROJECTS[group]
    pins = read(Path(directory) / "mise.toml")["tools"]
    # The tool option minimum_release_age=0s takes precedence over the
    # setting. An explicit CLI cutoff would override those exemptions.
    env = {
        "MISE_MINIMUM_RELEASE_AGE": AGE,
        "MISE_LOCKFILE": str((ROOT / directory / "mise.lock").exists()).lower(),
    }
    if directory != ".":
        env["MISE_IGNORED_CONFIG_PATHS"] = os.pathsep.join(
            str(parent / "mise.toml")
            for parent in (ROOT / directory).parents
            if parent.is_relative_to(ROOT)
        )
    names = [name for name in pins if group != "tools" or name != "aube"]
    # Keep the configured Node major during routine lock refreshes.
    # Only the separate Node group may change this requirement.
    options = []
    if group.endswith("-breaking-node"):
        target = node_update(pins["node"], True, directory, env)
        if not target:
            return
        names = ["node"]
        if group == "benchmark-perf-breaking-node":
            exact = ["node@" + target]
            options = ["--pin"]
        else:
            exact = ["node@" + target.partition(".")[0]]
    elif group == "benchmark-perf":
        target = node_update(pins["node"], False, directory, env)
        exact = [
            name + "@" + version
            for name in names
            if name != "node"
            and (version := newer_release(name, pins[name], name, directory, env))
        ]
        if target:
            exact.append("node@" + target)
        options = ["--pin"]
    else:
        exact = [
            name
            for name in ("jouet", "oxfmt")
            if name in pins and pins[name] != "latest"
        ]
    if exact:
        run(
            "upgrade",
            "--no-global",
            "--no-prune",
            "--bump",
            *options,
            *exact,
            directory=directory,
            env=env,
        )
    if env["MISE_LOCKFILE"] == "true":
        run("lock", "--bump", *names, directory=directory, env=env)


def packages(provider, key, names):
    if provider != "cargo" or key != "aube":
        return refresh(provider, key, names)
    # The embedded crates and development tool form a single update.
    files = [ROOT / name for name in ("Cargo.toml", "Cargo.lock", "mise.lock")]
    originals = {path: path.read_bytes() for path in files}
    try:
        refresh(provider, key, names)
    except (ValueError, subprocess.CalledProcessError, OSError):
        for path, data in originals.items():
            if not path.is_symlink() and (
                not path.exists() or path.read_bytes() != data
            ):
                path.write_bytes(data)
        raise


def refresh(provider, key, names):
    env = npm_env() if provider == "npm" else {}
    if names:
        run(
            *deps(provider),
            "--bump",
            *(arg for name in names for arg in ("--package", name)),
            env=env,
        )
    if provider == "npm":
        if key == "regular":
            run(*deps(provider), env=env)
        return
    if key.startswith("breaking-"):
        return

    def selected():
        return {
            (name, version)
            for name, version in locked_crates()
            if (family(name) or "regular") == key
        }

    before = selected()
    if before:
        # Cargo can rewire unrelated dependencies even when none of the
        # requested versions moved. Keep the result of the manifest bump
        # above and discard this resolver-only diff in that case.
        path = ROOT / "Cargo.lock"
        original = path.read_bytes()
        run(
            *deps(provider),
            *(f"--package={name}@{version}" for name, version in sorted(before)),
        )
        # Merging two versions onto an already locked release is also
        # a change, even though the resulting set has no new entries.
        if selected() == before and path.read_bytes() != original:
            path.write_bytes(original)
    if key == "aube":
        versions = {
            v
            for name, v in locked_crates()
            if name in ("aube", "aube-registry", "aube-store")
        }
        if len(versions) != 1:
            raise ValueError("the embedded aube crates resolved to different releases")
        target = versions.pop()

        def synced():
            return any(
                entry["version"] == target and "latest" in entry.get("specifiers", [])
                for entry in read("mise.lock")["tools"]["aube"]
            )

        if not synced():
            # Resolve the configured request. Locking aube@VERSION loses the
            # latest binding, even when the recorded version is correct.
            run("lock", "--bump", "aube")
            if not synced():
                raise ValueError("aube@latest must resolve to the embedded version")


def plan(scope, deferred=None):
    result = {}
    if scope in ("ci", "all", "weekly"):
        result.update(action_groups())
        result.update(image_groups(deferred))
        if scope == "ci":
            return result
    if scope in ("weekly", "all"):
        result.update(rust_groups())
        result.update({key: [] for key in PROJECTS})
        result["npm-regular"] = []
        result.update(groups("npm", manifest_changes("npm")))
    cargo = {"cargo-" + (family(name) or "regular"): [] for name, _ in locked_crates()}
    cargo.update(groups("cargo", manifest_changes("cargo")))
    for key, names in sorted(cargo.items()):
        immediate = key in ("cargo-aube", "cargo-usage", "cargo-jdx")
        if scope == "all" or immediate == (scope == "daily"):
            result[key] = names
    return result


def apply(group, names):
    if group.split("-")[0] == "actions":
        apply_actions(group, names)
    elif group.split("-")[0] == "docker":
        apply_images(group, names)
    elif group == "rust":
        run(*deps("rust"), "--bump")
    elif group in PROJECTS:
        tools(group)
    else:
        provider, key = group.split("-", 1)
        packages(provider, key, names)


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--scope", choices=["weekly", "daily", "ci", "all"], default="all"
    )
    parser.add_argument("--apply", metavar="GROUP")
    args = parser.parse_args()
    jobs = plan(args.scope)
    if not args.apply:
        print(json.dumps(jobs, indent=2))
    elif args.apply not in jobs:
        parser.error(f"unknown or inactive update group {args.apply}")
    else:
        apply(args.apply, jobs[args.apply])
