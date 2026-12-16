"""Separate breaking upgrades and write one group from a fresh preview."""

from collections import defaultdict
from datetime import datetime, timedelta, timezone

import actions
import images


def edits(provider, deferred=None):
    if provider == "actions":
        return actions.updates()
    return images.updates(datetime.now(timezone.utc) - timedelta(days=7), deferred)


def plan(deferred=None):
    return {
        key: []
        for provider in ("actions", "docker")
        for key, *_ in edits(provider, deferred)
    }


def apply(group):
    by_file = defaultdict(list)
    provider = group.split("-")[0]
    for key, path, span, replacement in edits(provider):
        if key == group:
            by_file[path].append((*span, replacement))
    original = {path: path.read_bytes() for path in by_file}
    if by_file and provider == "actions":
        lock = actions.ROOT / ".github/workflows/actions.lock"
        original[lock] = lock.read_bytes()
    try:
        for path, changes in by_file.items():
            text = original[path].decode()
            for start, end, value in sorted(changes, reverse=True):
                text = text[:start] + value + text[end:]
            path.write_bytes(text.encode())
        if by_file and provider == "actions":
            actions.relock()
    except BaseException:
        for path, contents in original.items():
            path.write_bytes(contents)
        raise
