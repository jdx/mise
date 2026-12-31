"""
Stand-in for the commit and ref lookups of GitHub's API, for
`use_saved_github_commits` in e2e/assert.sh.

It answers from answers.jsonl next to this file, which update.py fetched from
GitHub. It never makes an answer up: a request that has none saved is refused
and written to the file given as the argument, which fails the test.
"""

import json
import os
import sys

MISSING = sys.argv[1]
with open(os.path.join(os.path.dirname(sys.argv[0]), "answers.jsonl")) as f:
    ANSWERS = {a["path"]: a for a in map(json.loads, f)}


class Handler(TestHandler):  # noqa: F821 - http_test_server.py provides it
    def do_GET(self):
        saved = ANSWERS.get(self.path)
        sha_only = "github.sha" in self.headers.get("Accept", "")
        if saved is None or sha_only != isinstance(saved["body"], str):
            with open(MISSING, "a") as f:
                f.write(self.path + "\n")
            saved = {"status": 400, "body": {"message": "no saved answer"}}
        body = saved["body"]
        data = (body if isinstance(body, str) else json.dumps(body)).encode()
        self.send_response(saved["status"])
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
