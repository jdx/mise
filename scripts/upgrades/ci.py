"""Separate breaking upgrades and write one group from a fresh preview."""

from collections import defaultdict
from datetime import datetime, timedelta, timezone

import images


def edits(provider, deferred=None):
    return images.updates(datetime.now(timezone.utc) - timedelta(days=7), deferred)


def plan(deferred=None):
    return {key: [] for key, *_ in edits("docker", deferred)}


def apply(group):
    by_file = defaultdict(list)
    provider = group.split("-")[0]
    for key, path, span, replacement in edits(provider):
        if key == group:
            by_file[path].append((*span, replacement))
    original = {path: path.read_bytes() for path in by_file}
    written = []
    try:
        for path, changes in by_file.items():
            text = original[path].decode()
            for start, end, value in sorted(changes, reverse=True):
                text = text[:start] + value + text[end:]
            written.append(path)
            path.write_bytes(text.encode())
    except BaseException:
        for path in reversed(written):
            path.write_bytes(original[path])
        raise
