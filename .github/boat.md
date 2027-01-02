# Linux PR build overflow

Leave `BOAT_ENABLED` unset for normal routing. Only the hosted Linux test
artifact build in test.yml can overflow. The existing Bamboo permit path
takes precedence when enabled. elm comes next with `ELM_BUILDS=true`. If
neither takes the build, an eligible run checks the Boat budget. Namespace
remains the primary hosted runner.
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
before enabling overflow. The free trial cannot run GitHub Actions.

Use the same personal wallet for the CI installation and the
[limits key](https://docs.boat.dev/api-keys/scopes). Create a personal
key with only `account.read` and store it as the Actions secret
`BOAT_LIMITS_KEY`. This scope also reads account metadata. Only the
GitHub-hosted budget step receives the key in its environment. It runs
without checkout or actions and returns only an admission decision.
As with any repository secret, trust everyone who can edit workflows
on repository branches.

[CI pricing](https://docs.boat.dev/ci#cost) for boat-large (8 vCPU, 16 GB)
is $0.007/minute billed per second from VM creation through deletion,
normally requiring a $100/month plan or higher. The $100 plan includes
$105 of shared VM time. Overage draws on the wallet.
[Personal billing](https://docs.boat.dev/billing) has no hard dollar cap.
Keep auto top-up off. The wallet can still go negative during a grace period.

After the queue scan selects Boat, the budget job reads
[`GET /limits`](https://docs.boat.dev/openapi/boat-v1.yaml) for the personal
wallet. Multiply remaining included default VM hours by the default hourly
price to get remaining dollars. Require at least $1, a current billing period,
available capacity and access to large machines. Ignore wallet funds.
At the 60-minute job timeout one build costs $0.42 plus overhead.
Missing credentials, API errors and incomplete data keep the Namespace route.
The next eligible run checks again, including after Boat renews the allowance.
Metering lag, concurrent starts and other users of the same allowance can
still cause overages.

## Repository variables

- Set `BOAT_ENABLED=true` to opt in. Remove the old `BOAT_WINDOW` variable
  before enabling so branches using the old workflow cannot bypass the check.
- `BOAT_QUEUED_JOBS` defaults to 3 (1–99) and `BOAT_WAIT_MINUTES` to 15
  (1–999). Boat is only for a real backlog: at least that many jobs in the
  active test runs must have waited that long for the large Namespace runners
  that the build would use. One starved job does not count as a backlog. Age
  uses GitHub job creation time, an approximation of runner wait.
- `BOAT_FAVOR_RELEASE=true` lets a single job queued for those runners on a
  release/ branch qualify, without a wait. Only new PR builds divert.

Check the classification queue step for run IDs,
thresholds, pressure and busy decisions. The scan targets one Boat job at
a time. An active Boat job, an older unfinished classifier or budget check, an incomplete
scan, or API failure prevents overflow. The shared scan covers eight runs
(up to 40 when Bamboo or elm is enabled) and 100 jobs per run.
Concurrent scans can race before GitHub shows the jobs. A run waiting for
Bamboo's or elm's answer does not count as a Boat job yet, which widens that race.
There is no atomic reservation.

`LINUX_SLOTS` (1–9, default 2) is the number of registered runners on each of
Bamboo and elm. Raise it only after registering more. Lint also tries Bamboo
and elm after the build, then uses GitHub or Namespace.

For a pilot, compare one to three ordinary trusted PR builds to similar
Namespace builds. Record queue delay, cold compile time, artifact availability,
downstream results and dashboard cost. Check rustup setup, the mbx action,
local object storage, target/debug output, the built mise version and
artifact upload separately. Downstream tests run elsewhere. For other tools,
use a separate approved smoke test on the same image. Compare failures
against Namespace at the same revision and record tool versions, runner
image, memory and disk pressure. Check for existing issues before filing
reproducible tool failures with sanitized logs and a run link.

Clear `BOAT_ENABLED` to disable new runs. Runs already queued can keep
their original settings. If Boat refuses before the first workflow step,
the hosted job builds on Namespace once. Once the first step succeeds,
a checkout, compile or upload failure fails CI. A manual rerun skips Boat.
Jobs stuck waiting for a runner cannot switch until GitHub ends the attempt.

Run `bash .github/test-boat.sh` with Bash, GNU date and jq for offline cases.
