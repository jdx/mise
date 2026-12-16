"""Plan and apply updates of the Rust release pinned in rust-toolchain.toml.

mise runs this as the `rust` upgrade provider ([deps.rust.upgrade] in
mise.toml) with a JSON request on standard input, in a directory holding a
copy of rust-toolchain.toml.
"""

from datetime import datetime
import json
import os
from pathlib import Path
import re
import subprocess
import sys

FILE = "rust-toolchain.toml"
CHANNEL = re.compile(r'^(channel\s*=\s*")([^"]+)(")', re.M)
RELEASE = re.compile(r"\d+\.\d+\.\d+")


def channel(text):
    match = CHANNEL.search(text)
    if not match or not RELEASE.fullmatch(match[2]):
        raise ValueError(f"{FILE} must pin a numbered release, such as 1.97.1")
    return match[2]


def releases():
    # The backend's list is in release order, and versions are not compared
    # here. ls-remote filters nothing so the current pin is always present.
    mise = os.environ.get("UPGRADE_MISE") or "mise"
    out = subprocess.check_output(
        [mise, "ls-remote", "rust", "--json", "--minimum-release-age", "0s"],
        text=True,
    )
    return [
        (item["version"], item.get("created_at"))
        for item in json.loads(out)
        if RELEASE.fullmatch(item["version"])
    ]


def select(current, available, bump, cutoff):
    """The newest release after `current` that the request allows."""
    names = [name for name, _ in available]
    if current not in names:
        raise ValueError(f"rust {current} is not a known release")
    limit = datetime.fromisoformat(cutoff) if cutoff else None
    minor = current.rsplit(".", 1)[0] + "."
    found = None
    for name, created_at in available[names.index(current) + 1 :]:
        if not bump and not name.startswith(minor):
            continue
        if limit and (not created_at or datetime.fromisoformat(created_at) > limit):
            continue
        found = (name, created_at)
    return found


def plan(request):
    if request["packages"] and "rust" not in request["packages"]:
        return []
    current = channel(Path(FILE).read_text())
    found = select(current, releases(), request["bump"], request["cutoff"])
    if not found:
        return []
    name, created_at = found
    change = {"path": FILE, "name": "rust", "from": current, "to": name}
    if created_at:
        change["published_at"] = created_at
    return [change]


def apply(request):
    path = Path(FILE)
    text = path.read_text()
    for change in request["changes"]:
        if change["name"] != "rust" or change["path"] != FILE:
            raise ValueError(f"unexpected change {change}")
        if channel(text) != change["from"]:
            raise ValueError(f"{FILE} no longer pins rust {change['from']}")
        if not RELEASE.fullmatch(change["to"]):
            raise ValueError(f"not a numbered release: {change['to']}")
        text = CHANNEL.sub(lambda m: m[1] + change["to"] + m[3], text, count=1)
    path.write_text(text)


if __name__ == "__main__":
    request = json.load(sys.stdin)
    if sys.argv[1] == "plan":
        json.dump(plan(request), sys.stdout)
    else:
        apply(request)
