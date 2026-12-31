#!/usr/bin/env python3
"""
Fetches the answers in answers.jsonl from GitHub again.

    GITHUB_TOKEN=... python3 e2e/fixtures/github_commits/update.py [PATH...]

Each PATH, as a failing test names it, is added to the file, such as
/repos/jdx/mise/commits/refs/tags/v2026.12.2. Only the fields that mise reads
are kept. A line nothing asks for any more can be deleted by hand.
"""

import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

ANSWERS = Path(__file__).with_name("answers.jsonl")


def trim(entry):
    if "ref" in entry:
        return {"ref": entry["ref"]}
    return {
        "sha": entry["sha"],
        "commit": {"committer": {"date": entry["commit"]["committer"]["date"]}},
        "parents": [{"sha": p["sha"]} for p in entry["parents"]],
    }


def fetch(path):
    # mise asks for the commit of one ref as plain text, and for lists as JSON.
    sha_only = "/commits/" in path
    headers = {"User-Agent": "mise-e2e"}
    if sha_only:
        headers["Accept"] = "application/vnd.github.sha"
    if token := os.environ.get("GITHUB_TOKEN"):
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request("https://api.github.com" + path, headers=headers)
    try:
        with urllib.request.urlopen(request) as response:
            status, body = response.status, response.read().decode()
    except urllib.error.HTTPError as err:
        # A missing ref is an answer too. Anything else is a failed lookup.
        if err.code not in (404, 422):
            raise
        body = err.read().decode()
        body = body if sha_only else {"message": json.loads(body)["message"]}
        return {"path": path, "status": err.code, "body": body}
    if not sha_only:
        body = [trim(entry) for entry in json.loads(body)]
    return {"path": path, "status": status, "body": body}


saved = ANSWERS.read_text().splitlines() if ANSWERS.exists() else []
paths = sorted({json.loads(line)["path"] for line in saved} | set(sys.argv[1:]))
answers = [json.dumps(fetch(path), separators=(",", ":")) for path in paths]
ANSWERS.write_text("".join(line + "\n" for line in answers))
