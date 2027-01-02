"""Choose where the trusted Linux PR checks run.

Prints a shared GitHub Actions concurrency group for each check that should move
from Namespace to GitHub, and which of our machines lint may try first.
"""

import json
import os
import re
import subprocess
import time
from datetime import datetime, timezone


# Job names start with the job in test.yml that calls test-impl.yml.
# Branches from before its rename still use "trusted".
CHECKS = {
    f"{caller} / {check}"
    for caller in ("maintainer", "trusted")
    for check in ("lint", "e2e")
}

# Our machines that can run lint, in the order the workflow tries them.
HOSTS = {"bamboo": "jdx-linux-trusted-v1", "elm": "jdx-linux-rented-v1"}


def api(path):
    return json.loads(
        subprocess.check_output(
            ["gh", "api", f"repos/{os.environ['GITHUB_REPOSITORY']}/actions/{path}"],
            timeout=10,
        )
    )


def slot_count(value):
    # The same rule as the build's queue scan. A typo must not stop the
    # fallback to GitHub. 0 turns a host off.
    return int(value) if re.fullmatch("[0-9]", value) else 2


def complete(page, key):
    items = page[key]
    if not isinstance(items, list) or len(items) != page["total_count"]:
        raise ValueError("incomplete Actions response")
    return items


def slots(number):
    # Five consecutive full runs can use all ten groups. A lint-only run
    # rotates through all ten too. Never derive a group from API text.
    return {"lint": number % 10, "e2e": (number + 5) % 10}


def route(number, now, fetch=api, host_slots={}):
    runs = {}
    host_jobs = dict.fromkeys(host_slots, 0)
    for status in ("in_progress", "queued"):
        page = fetch(
            f"workflows/test.yml/runs?event=pull_request&status={status}&per_page=100"
        )
        for run in complete(page, "workflow_runs"):
            if run["status"] != status or run["id"] in runs:
                raise ValueError("inconsistent run snapshot")
            runs[run["id"]] = run

    # Bound API usage per invocation. Never allocate from a sample.
    if len(runs) > 40:
        return {}
    busy = set()
    oldest = now
    candidate = None
    for run_id, run in runs.items():
        page = fetch(f"runs/{run_id}/jobs?filter=latest&per_page=100")
        for job in complete(page, "jobs"):
            if job["run_id"] != run_id:
                raise ValueError("wrong run")
            if job["status"] != "completed":
                for host in host_jobs:
                    host_jobs[host] += HOSTS[host] in (job["labels"] or [])
            # Jobs blocked on dependencies may have no runner labels yet.
            if job["status"] in ("completed", "waiting", "requested"):
                continue
            if job["name"] not in CHECKS:
                continue
            if job["run_attempt"] != run["run_attempt"]:
                raise ValueError("stale attempt")
            slot = slots(run["run_number"])[job["name"].split()[-1]]
            # A pending job can already be waiting for its concurrency
            # group, even before GitHub reports a runner label.
            if job["status"] == "pending":
                busy.add(slot)
                continue
            if job["status"] not in ("queued", "in_progress"):
                raise ValueError("unknown job status")
            labels = job["labels"]
            if not isinstance(labels, list) or not labels:
                raise ValueError("missing runner labels")
            if "ubuntu-latest" in labels:
                busy.add(slot)
            elif job["status"] == "queued" and any(
                label.split(";")[0] == "namespace-profile-endev-linux-amd64-large"
                for label in labels
            ):
                created = datetime.strptime(job["created_at"], "%Y-%m-%dT%H:%M:%SZ")
                queued_at = created.replace(tzinfo=timezone.utc).timestamp()
                if queued_at < oldest:
                    oldest = queued_at
                    candidate = job

    print(
        f"Oldest Namespace wait: {now - oldest:.0f}s, occupied groups: {sorted(busy)}, "
        f"jobs on our machines: {host_jobs} of {host_slots}"
    )
    # A host can still refuse, so always choose the next place as well.
    chosen = {host: True for host, jobs in host_jobs.items() if jobs < host_slots[host]}
    if candidate is None or now - oldest < 600:
        return chosen

    # Runs can finish or restart while we walk the list.
    current = fetch(f"runs/{candidate['run_id']}")
    if (
        current["id"] != candidate["run_id"]
        or current["status"] not in ("queued", "in_progress")
        or current["run_attempt"] != candidate["run_attempt"]
    ):
        return chosen
    fresh = fetch(f"jobs/{candidate['id']}")
    if any(
        fresh[key] != candidate[key]
        for key in (
            "id",
            "run_id",
            "run_attempt",
            "status",
            "name",
            "labels",
            "created_at",
        )
    ):
        return chosen
    return chosen | {
        name: slot for name, slot in slots(number).items() if slot not in busy
    }


if __name__ == "__main__":
    chosen = route(
        int(os.environ["GITHUB_RUN_NUMBER"]),
        time.time(),
        host_slots={
            host: slot_count(os.environ.get(f"{host.upper()}_SLOTS", "0"))
            for host in HOSTS
        },
    )
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        for host in HOSTS:
            if chosen.pop(host, False):
                print(f"{host}=true", file=output)
        for name, slot in chosen.items():
            print(f"{name}=mise-linux-overflow-{slot}", file=output)
