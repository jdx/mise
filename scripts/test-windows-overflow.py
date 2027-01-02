"""Run the actual queue step offline with a fixed clock and mock gh responses."""

import json
import os
import subprocess
import tempfile
from datetime import datetime, timezone
from pathlib import Path
from textwrap import dedent

workflow = Path(".github/workflows/test-impl.yml").read_text()
step = workflow.split("id: self-hosted-queue", 1)[1].split("\n  build-ubuntu:", 1)[0]
assert "inputs.check-job == '' &&" in step.split("continue-on-error")[0]
assert "inputs.check-job == 'windows-unit' && format(" in workflow
assert "toJSON(inputs.check-runner)" in workflow
assert "inputs.runner-policy == 'maintainer' && !inputs.windows-hosted" in workflow
script = dedent(step.split("run: |\n", 1)[1])
now = 1800000000


def stamp(age):
    return datetime.fromtimestamp(now - age, timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def replay(runs, hosted=False, bamboo=False):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        output = root / "outputs"
        output.touch()
        for i, jobs in enumerate(runs, 1):
            if jobs is not None:
                (root / str(i)).write_text(
                    json.dumps(dict(total_count=len(jobs), jobs=jobs))
                )
        mock = """
date() {
  if [[ $1 == +%s ]]; then echo 1800000000; else command date "$@"; fi
}
gh() {
  if [[ $2 == --paginate ]]; then
    if [[ $3 == *status=in_progress* ]]; then
      for ((i=1;i<=N;i++)); do printf '%04d\\t%d\\n' "$i" "$i"; done
    fi
  else
    id=${2%/jobs*}
    echo "${id##*/}" >> calls
    cat "${id##*/}" 2>/dev/null
  fi
}
"""
        env = dict(
            os.environ,
            N=str(len(runs)),
            REPO="jdx/mise",
            MAX_RUNS="8",
            MAX_WAIT_MINUTES="15",
            GITHUB_OUTPUT=str(output),
            GITHUB_RUN_ID="10",
            WINDOWS_SELF_HOSTED=str(not hosted).lower(),
            MACOS_SELF_HOSTED="true",
            BAMBOO=str(bamboo).lower(),
        )
        log = subprocess.check_output(
            ["bash", "-c", mock + script],
            cwd=root,
            env=env,
            text=True,
            stderr=subprocess.STDOUT,
        )
        calls = (root / "calls").read_text().splitlines()
        assert len(calls) == len(set(calls)) <= 40
        return output.read_text(), log


pool = ["self-hosted", "jdx-win-trusted-v1"]
running = dict(status="in_progress", labels=pool)
queued = dict(status="queued", labels=pool, created_at=stamp(900))
old = dict(queued, created_at=stamp(901))
stale = [dict(old, status="completed")]
classifier = dict(name="maintainer / classify-changes", status="in_progress")
overflow = "windows-self-hosted=false\n"

assert replay([stale] * 8 + [[queued]])[0] == ""
out, log = replay([stale] * 8 + [[old]])
assert out == overflow and "scanned=9/9 active=1" in log and "oldest=901s" in log
assert replay([[old]] + [stale] * 45)[0] == overflow
assert replay([stale] * 45 + [[old]])[0] == overflow
assert replay([[running] * 4 + [queued]])[0] == overflow
assert replay([[classifier]] * 2)[0] == overflow
legacy = dict(classifier, name="trusted / classify-changes")
assert replay([[legacy], [classifier]])[0] == overflow
assert replay([[dict(classifier, name="hosted / classify-changes")]] * 2)[0] == ""
assert replay([stale] * 8 + [[classifier]] * 3)[0] == ""  # ignore self and later runs
done = dict(
    classifier, status="completed", conclusion="success", completed_at=stamp(10)
)
assert replay([[done], [classifier]])[0] == overflow
for name in ["build-windows", "windows-unit", "windows-lint"]:
    visible = dict(running, name="maintainer / " + name)
    out, log = replay([[done, visible], [running]])
    assert out == "" and "pending_jobs=2" in log
    assert replay([[done, visible], [running] * 2])[0] == overflow
    hosted = dict(visible, labels=["windows-latest"])
    assert replay([[done, hosted], [running] * 4])[0] == ""
assert replay([[dict(done, completed_at=stamp(31))], [classifier]])[0] == ""
assert replay([[dict(classifier, name="untrusted / classify-changes")]] * 2)[0] == ""
assert replay([[dict(old, labels=["self-hosted", "Windows", "jdx-xps"])]])[0] == ""
assert replay([[old]], hosted=True)[0] == ""
assert replay([None])[0] == ""
assert replay([[dict(old, created_at="bad")]])[0] == ""
mac = dict(old, labels=["jdx-mac-trusted-v1"])
assert replay([[mac], None])[0] == "macos-self-hosted=false\n"
assert replay([stale] * 8 + [[mac, old]])[0] == overflow
assert replay([stale] * 40 + [[old]], bamboo=True)[0] == overflow
assert replay([[old]], bamboo=True)[0] == "bamboo=true\n" + overflow
assert (
    replay([[old, dict(queued, labels=["jdx-linux-trusted-v1"])]], bamboo=True)[0]
    == overflow
)
print("Windows overflow fixtures passed")
