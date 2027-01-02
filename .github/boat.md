# Linux PR build overflow

Leave `BOAT_WINDOW` unset for normal routing. Only the hosted Linux test
artifact build in test.yml can overflow. The existing Bamboo permit path
takes precedence when enabled. Namespace remains the primary hosted runner.
The first attempt must be a trusted same-repository PR outside `release/`.
The build uses the read-only job token, local mbx with a cold store, and
the usual artifact name. No release, signing or deployment job moves.

## Before enabling

The owner must approve the cost and runner trust boundary. A third party
will run the compiler and produce a binary used by downstream PR tests.
[Boat CI](https://docs.boat.dev/ci) supports a personal GitHub account.
Connect its CI GitHub App only to this repository and verify which Boat
wallet owns it. Public runs are disabled by default. In the CI dashboard
enable public runs only for jdx and mise-en-dev. Both author and starter
must be allowed. Never allow everyone. The public policy is account-wide.
Check that the plan includes boat-large and that the app can pick up jobs
before setting any repository variable. No Boat API key is needed.

[CI pricing](https://docs.boat.dev/ci#cost) for boat-large (8 vCPU, 16 GB)
is $0.007/minute billed per second from VM creation through deletion,
normally requiring a $100/month plan or higher. The $100 plan includes
$105 of shared VM time. Overage draws on the wallet.
[Personal billing](https://docs.boat.dev/billing) has no hard dollar cap.
Leave auto top-up off and limit the wallet. Check actual usage before
renewing any window.

## Repository variables

- `BOAT_WINDOW` is `YYYY-MM:first:count`. For example, `2027-01:42001:3`
  allows only test workflow run numbers 42001 through 42003 during January
  UTC. Choose the next number from the test workflow, not a PR number or
  run ID. Count is 1–100. Pushes, idle periods with runs and skipped builds
  can waste numbers. The window expires automatically. Use one fixed window
  per month. Replacing it can spend more. At the 60-minute job timeout,
  budget $0.42 per number plus provisioning and teardown. This limits
  admissions, not invoices. UTC months may differ from billing cycles.
- `BOAT_WAIT_MINUTES` defaults to 15 (1–999). One queued Namespace Linux
  job at least that old in the active test runs qualifies. Age uses GitHub
  job creation time, an approximation of runner wait.
- `BOAT_FAVOR_RELEASE=true` drops the threshold to zero for a queued
  Namespace Linux job on a release/ branch. Only new PR builds divert.

Check the classification queue step for window eligibility, run IDs,
thresholds, pressure and busy decisions. The scan targets one Boat job at
a time. An active Boat job, an older unfinished classifier, an incomplete
scan, or API failure prevents overflow. The shared scan covers eight runs
(up to 40 when Bamboo is enabled) and 100 jobs per run.
Concurrent scans can race before GitHub shows the jobs. There is no atomic
reservation. A one-number window limits a trial to one dispatch.

For a pilot, compare one to three ordinary trusted PR builds to similar
Namespace builds. Record queue delay, cold compile time, artifact availability,
downstream results and dashboard cost. Check rustup setup, the mbx action,
local object storage, target/debug output, the built mise version and
artifact upload separately. Downstream tests run elsewhere. For other tools,
use a separate approved smoke test on the same image. Compare failures
against Namespace at the same revision and record tool versions, runner
image, memory and disk pressure. Check for existing issues before filing
reproducible tool failures with sanitized logs and a run link.

Clear the window to disable. Already queued jobs cannot
move. Refusal, runner outages and build failures may block or fail CI.
After disabling, rerun failed builds on the usual route.

Run `bash .github/test-boat.sh` with Bash, GNU date and jq for offline cases.
