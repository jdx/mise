import re
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path

from linux_overflow import CHECKS, HOSTS, route, slot_count


class Overflow(unittest.TestCase):
    def setUp(self):
        self.job = dict(
            id=2,
            run_id=1,
            run_attempt=1,
            status="queued",
            name="maintainer / lint",
            labels=[
                "namespace-profile-endev-linux-amd64-large;overrides.cache-tag=cache"
            ],
            created_at="1970-01-01T00:00:01Z",
        )
        self.run_info = dict(id=1, run_number=1, run_attempt=1, status="queued")
        self.jobs = dict(jobs=[self.job], total_count=1)
        self.pages = {
            "workflows/test.yml/runs?event=pull_request&status=in_progress&per_page=100": dict(
                workflow_runs=[], total_count=0
            ),
            "workflows/test.yml/runs?event=pull_request&status=queued&per_page=100": dict(
                workflow_runs=[self.run_info], total_count=1
            ),
            "runs/1/jobs?filter=latest&per_page=100": self.jobs,
            "runs/1": self.run_info.copy(),
            "jobs/2": self.job.copy(),
        }

    def choose(self, number=10, now=601, **options):
        with redirect_stdout(StringIO()):
            return route(number, now, self.pages.__getitem__, **options)

    def test_boundary_and_recovery(self):
        self.assertEqual(self.choose(now=600), {})
        self.assertEqual(self.choose(), {"lint": 0, "e2e": 5})
        self.job["status"] = "in_progress"
        self.assertEqual(self.choose(), {})

    def test_concurrent_snapshots(self):
        # Same snapshot before any of the other decisions become visible.
        groups = [g for n in range(100) for g in self.choose(n).values()]
        self.assertEqual(set(groups), set(range(10)))
        self.assertEqual(len(set(groups[:10])), 10)

    def test_busy_across_checks(self):
        self.jobs.update(
            total_count=2,
            jobs=[
                self.job,
                dict(
                    self.job,
                    id=3,
                    name="maintainer / e2e",
                    labels=["ubuntu-latest"],
                    status="in_progress",
                ),
            ],
        )
        self.assertEqual(self.choose(6), {"e2e": 1})

    def test_waiting_for_dependencies(self):
        waiting = dict(self.job, id=3, name="maintainer / e2e", labels=[], status="waiting")
        self.jobs.update(total_count=2, jobs=[self.job, waiting])
        self.assertEqual(self.choose(), {"lint": 0, "e2e": 5})

    def test_pending_group(self):
        pending = dict(self.job, id=3, name="maintainer / e2e", status="pending")
        self.jobs.update(total_count=2, jobs=[self.job, pending])
        for labels in ([], ["ubuntu-latest"]):
            pending["labels"] = labels
            self.assertEqual(self.choose(6), {"e2e": 1})

    def test_old_job_names(self):
        self.job["name"] = self.pages["jobs/2"]["name"] = "trusted / lint"
        self.assertEqual(self.choose(), {"lint": 0, "e2e": 5})

    def test_names_match_the_workflow(self):
        # Renaming the caller must not silently hide its queue.
        workflow = Path(__file__).parents[1] / ".github/workflows/test.yml"
        jobs = re.split(r"^  ([\w-]+):\n", workflow.read_text(), flags=re.M)
        callers = [
            name
            for name, body in zip(jobs[1::2], jobs[2::2])
            if re.search(r"^      runner-policy: maintainer$", body, flags=re.M)
        ]
        self.assertTrue(callers)
        for caller in callers:
            self.assertLessEqual({f"{caller} / lint", f"{caller} / e2e"}, CHECKS)

    def test_our_machines(self):
        build = dict(self.job, id=3, name="maintainer / build-ubuntu / local-build")
        self.jobs.update(total_count=2, jobs=[self.job, build])
        overflow = {"lint": 0, "e2e": 5}
        both = {"bamboo": True, "elm": True}
        for host, other in (("bamboo", "elm"), ("elm", "bamboo")):
            build["labels"] = [HOSTS[host]]
            one, two = {"bamboo": 1, "elm": 1}, {"bamboo": 2, "elm": 2}
            for status in ("queued", "in_progress"):
                build["status"] = status
                self.assertEqual(self.choose(host_slots=one), {other: True, **overflow})
                self.assertEqual(self.choose(host_slots=two), {**both, **overflow})
                # They are worth trying without a wait on Namespace too.
                self.assertEqual(self.choose(now=600, host_slots=two), both)
            build["status"] = "completed"
            self.assertEqual(self.choose(host_slots=one), {**both, **overflow})
            self.assertEqual(
                self.choose(host_slots={host: 0, other: 1}), {other: True, **overflow}
            )

    def test_slot_count(self):
        for value, count in {"0": 0, "4": 4, "x": 2, "": 2, "10": 2, "-1": 2}.items():
            self.assertEqual(slot_count(value), count)

    def test_unrelated(self):
        for name in (
            "hosted / lint",
            "maintainer / windows-lint",
            "maintainer / unit",
        ):
            self.job["name"] = name
            self.assertEqual(self.choose(), {})

    def test_stale(self):
        self.pages["jobs/2"]["status"] = "completed"
        self.assertEqual(self.choose(), {})
        self.pages["jobs/2"] = self.job
        self.pages["runs/1"]["run_attempt"] = 2
        self.assertEqual(self.choose(), {})

    def test_incomplete(self):
        self.jobs["total_count"] = 101
        with self.assertRaises(ValueError):
            self.choose()
        self.jobs["total_count"] = 1
        self.job["labels"] = []
        with self.assertRaises(ValueError):
            self.choose()

    def test_api_failure_after_threshold(self):
        del self.pages["jobs/2"]
        with self.assertRaises(KeyError):
            self.choose()


if __name__ == "__main__":
    unittest.main()
