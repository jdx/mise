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
    for path, changes in by_file.items():
        text = path.read_text()
        for start, end, value in sorted(changes, reverse=True):
            text = text[:start] + value + text[end:]
        path.write_text(text)
    if by_file and provider == "actions":
        actions.relock()
