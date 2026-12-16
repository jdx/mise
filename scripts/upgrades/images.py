"""Image references used by mise's builders, packaging and CI."""

from datetime import datetime
from functools import cache
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]
DIGEST = r"sha256:[a-f0-9]{64}"
# Dockerfile stages and variable references deliberately stay out.
REFERENCE = re.compile(
    r"^(?:FROM (?:--platform=\S+ )?|# syntax=| +(?:container|image): +)"
    r"(?P<ref>(?P<name>docker/dockerfile|ubuntu|debian|alpine|fedora|rust|ghcr.io/jdx/(?:mise|perf-runner))"
    r"(?::(?P<tag>[\w.-]+))?(?:@(?P<digest>" + DIGEST + r"))?)(?=\s|$)",
    re.M,
)


def fetch(url, headers=None):
    with urlopen(Request(url, headers=headers or {}), timeout=30) as response:
        return json.load(response)


def series(name, tag):
    if name == "fedora":
        return None  # Only move the digest until the release build has been checked.
    if re.fullmatch(r"\d+(?:\.\d+)*", tag):
        return "", tuple(map(int, tag.split(".")))
    if match := re.fullmatch(r"(resolute-)(\d{8})", tag):
        return match[1], (int(match[2]),)
    return None


def select(name, tag, entries, cutoff):
    current = series(name, tag)
    best = None
    for entry in entries:
        candidate = entry["name"]
        version = series(name, candidate)
        if candidate != tag and (
            not current
            or not version
            or version[0] != current[0]
            or len(version[1]) != len(current[1])
            or version < current
        ):
            continue
        # Ubuntu's even-year April releases are LTS. An interim
        # October release must not replace the LTS builder.
        if (
            name == "ubuntu"
            and re.fullmatch(r"\d[02468]\.04", tag)
            and not re.fullmatch(r"\d[02468]\.04", candidate)
        ):
            continue
        pushed = entry.get("tag_last_pushed")
        if not pushed or datetime.fromisoformat(pushed) > cutoff:
            continue
        if best is None or version and version > best[0]:
            best = version, candidate, entry["digest"]
    return None if best is None else best[1:]


@cache
def resolve(name, tag, pinned, cutoff):
    if name.startswith("ghcr.io/"):
        repo = name.removeprefix("ghcr.io/")
        token = fetch(
            f"https://ghcr.io/token?scope=repository:{repo}:pull&service=ghcr.io"
        )["token"]
        headers = {
            "Authorization": "Bearer " + token,
            "Accept": "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json",
        }
        request = Request(
            f"https://ghcr.io/v2/{repo}/manifests/{tag}", headers=headers, method="HEAD"
        )
        with urlopen(request, timeout=30) as response:
            digest = response.headers["Docker-Content-Digest"]
        # The shared jdx/renovate-config preset waives the age delay for
        # our own mise builders. perf-runner is a separate package.
        if name == "ghcr.io/jdx/mise":
            return tag, digest
        if pinned and digest != pinned:
            # GitHub Packages records publication time independently of the image.
            try:
                versions = json.loads(
                    subprocess.check_output(
                        [
                            "gh",
                            "api",
                            "users/jdx/packages/container/perf-runner/versions?per_page=100",
                        ]
                    )
                )
                version = next(v for v in versions if v["name"] == digest)
            except (subprocess.CalledProcessError, StopIteration):
                print(
                    "::warning::Cannot verify perf-runner publication time, keeping current digest",
                    file=sys.stderr,
                )
                return None
            if datetime.fromisoformat(version["created_at"]) > cutoff:
                return None
        return tag, digest
    repo = name if "/" in name else "library/" + name
    base = f"https://hub.docker.com/v2/repositories/{repo}/tags/"
    exact = fetch(base + tag)
    if not pinned:
        return tag, exact["digest"]
    entries = [exact]
    if current := series(name, tag):
        url = base + "?page_size=100&name=" + current[0]
        while url:
            data = fetch(url)
            entries.extend(data["results"])
            url = data["next"]
    return select(name, tag, entries, cutoff)


def changes(text, cutoff, deferred=None):
    for match in REFERENCE.finditer(text):
        name, tag, digest = match.group("name", "tag", "digest")
        if (name, tag) == ("ghcr.io/jdx/mise", "copr"):
            continue
        key = "docker-perf-runner" if name == "ghcr.io/jdx/perf-runner" else "docker"
        breaking = key + "-breaking-" + name.replace("/", "-")
        updated = resolve(name, tag or "latest", digest, cutoff)
        if not updated:
            # An unknown publication date is not evidence that a previously
            # reported update is obsolete. Preserve its open PR.
            if deferred is not None:
                deferred.add(key)
                # Until we have an eligible tag we cannot tell which
                # kind of PR an earlier resolution produced.
                if tag and (current := series(name, tag)) and not current[0]:
                    deferred.add(breaking)
            continue
        new, pin = updated
        if not re.fullmatch(DIGEST, pin or ""):
            raise ValueError(f"invalid digest for {name}")
        ref = name + (":" + new if tag else "") + "@" + pin
        if ref == match["ref"]:
            continue
        if (
            tag
            and tag != new
            and not series(name, tag)[0]
            and tag.split(".")[0] != new.split(".")[0]
        ):
            key = breaking
        yield key, match.span("ref"), ref
        if name == "ghcr.io/jdx/perf-runner" and digest:
            # Both the baseline note and the runner key identify the
            # measurement environment. A new image needs a new baseline.
            for runner in re.finditer(
                r"^  TAK_RUNNER: [\w.-]+-img([0-9a-f]{8})$", text, re.M
            ):
                if runner[1] != digest[7:15]:
                    raise ValueError("perf runner identity does not match its image")
                yield key, runner.span(1), pin[7:15]
            for note in re.finditer(
                r"echo 'image: ghcr.io/jdx/perf-runner@(" + digest + ")'", text
            ):
                yield key, note.span(1), pin


def updates(cutoff, deferred=None):
    paths = (
        subprocess.check_output(
            ["git", "ls-files", "-z", "*Dockerfile", ".github/workflows/*.yml"],
            cwd=ROOT,
        )
        .decode()
        .split("\0")
    )
    for filename in paths:
        if not filename or set(Path(filename).parts) & {
            "test",
            "tests",
            "vendor",
            "examples",
        }:
            continue
        path = ROOT / filename
        for key, span, ref in changes(path.read_bytes().decode(), cutoff, deferred):
            yield key, path, span, ref
