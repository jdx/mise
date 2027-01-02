## `build`

- **Usage:** `build`
- **Aliases:** `b`

Build the project

## `ci`

- Depends: format, build, test

- **Usage:** `ci`

Run all CI checks

## `ci-freebsd`

Pause optional FreeBSD checks on trusted mise PRs for an hour or resume early


- **Usage:** `ci-freebsd <action>`

### Arguments
- **`<action>`**

  **Choices:** `pause`, `resume`

## `clean`

- **Usage:** `clean`

Clean build artifacts

## `deps:check-aube`

- **Usage:** `deps:check-aube`

Check that the aube tool in mise.lock is the release whose crates mise embeds

## `docs`

- Depends: docs:setup

- **Usage:** `docs`

Start the documentation development server

## `docs:build`

- Depends: docs:setup

- **Usage:** `docs:build`

Build the documentation site

## `docs:demos`

- **Usage:** `docs:demos`

Create recordings with vhs

## `docs:examples`

- Depends: docs:setup

- **Usage:** `docs:examples`

Install and test the downloadable documentation projects

## `docs:preview`

- Depends: docs:build

- **Usage:** `docs:preview`

Preview the documentation site

## `docs:release`

- Depends: docs:build

- **Usage:** `docs:release`

Release documentation site to production or remote

## `docs:setup`

- **Usage:** `docs:setup`

Install documentation dependencies

## `docs:showreel`

- Depends: docs:setup

- **Usage:** `docs:showreel`

Render the landing-page showreel to docs/public/showreel-120.mp4 and showreel.mp4 with its poster

## `docs:showreel-bed`

- **Usage:** `docs:showreel-bed`

Fit a downloaded track to the showreel's 2 s bar grid as its bed (score/bed.opus)

## `docs:showreel-capture`

- **Usage:** `docs:showreel-capture`

Record the landing-page showreel's terminal captures in containers

## `docs:showreel-test`

- Depends: docs:setup

- **Usage:** `docs:showreel-test`

Type-check and test the landing-page showreel

## `fetch-gpg-keys`

- **Usage:** `fetch-gpg-keys`

Fetch GPG keys for signing or verification

## `flamegraph`

- **Usage:** `flamegraph`

Generate a flamegraph for performance analysis

## `install-dev`

- **Usage:** `install-dev`

Install the current project in debug mode

## `lint`

- Depends: lint:*

- **Usage:** `lint`

Run all lint checks

## `lint-fix`

- **Usage:** `lint-fix`
- **Aliases:** `format`, `fix`

Automatically fix lint issues

## `lint:clippy`

- **Usage:** `lint:clippy`

Run Clippy with the flags CI uses

## `lint:hk`

- **Usage:** `lint:hk`

Lint HK files

## `perf`

- **Usage:** `perf`

## `perf:record`

- **Usage:** `perf:record`

## `perf:task-cache`

- **Usage:** `perf:task-cache`

## `pre-commit`

- **Usage:** `pre-commit`

Run pre-commit hooks

## `release-plz`

Prepare or publish a release


- **Usage:** `release-plz <step>`

### Arguments
- **`<step>`** — prepare: change the files for the next release. publish: publish the checked out release commit

  **Choices:** `prepare`, `publish`

## `render`

- Depends: render:*

- **Usage:** `render`

Run all render tasks

## `render:completions`

- Depends: build

- **Usage:** `render:completions`

Generate shell completions

## `render:help`

- Depends: build

- **Usage:** `render:help`

Render help documentation

## `render:llms`

- Depends: render:usage, render:help, render:schema

- **Usage:** `render:llms`

Generate docs/public/llms.txt and the mise.toml reference as Markdown (docs for AI agents)

## `render:mangen`

- Depends: render:usage

- **Usage:** `render:mangen`

Generate man pages

## `render:schema`

- **Usage:** `render:schema`

Render JSON schema

## `render:usage`

- Depends: build

- **Usage:** `render:usage`

Generate usage documentation

## `show-output-on-failure`

- **Usage:** `show-output-on-failure`

Show output on failure for documentation generation

## `snapshots`

- **Usage:** `snapshots`

update test snapshots

## `test`

- **Usage:** `test`
- **Aliases:** `t`

run all tests

## `test-tool-retry`

Retry failed test-tools with grace period for recent upstream releases


- **Usage:** `test-tool-retry [--grace-period] [--check-only] <tools>…`

### Arguments
- **`<tools>…`** — Failed tools to retry

### Flags
- **`--grace-period`** — Ignore failures from tools whose upstream released &lt;7 days ago
- **`--check-only`** — Skip retrying tools, only check grace period (use with --grace-period)

## `test:agent-plugin-versions`

- **Usage:** `test:agent-plugin-versions`

Test the check that a changed agent plugin has a new version

## `test:agent-plugins`

- Depends: build

- **Usage:** `test:agent-plugins`

test coding agent plugins with the built mise

## `test:build-perf-workspace`

- **Usage:** `test:build-perf-workspace`

task description

## `test:coverage`

- **Usage:** `test:coverage`

Run all tests with coverage report

## `test:crates-standalone`

- **Usage:** `test:crates-standalone`

Check that each workspace crate compiles on its own

## `test:e2e`

- Depends: build

- **Usage:** `test:e2e`
- **Aliases:** `e`, `e2e`

Run end-to-end tests

## `test:perf`

- Depends: test:build-perf-workspace

- **Usage:** `test:perf`

Run performance tests

## `test:registry-add-bins`

- **Usage:** `test:registry-add-bins`

Test how the published registry archive gets top-level bins

## `test:release-prebuilt`

- **Usage:** `test:release-prebuilt`

Test the selection of prebuilt release binaries

## `test:shuffle`

- **Usage:** `test:shuffle`

Run tests with shuffling enabled

## `test:unit`

- **Usage:** `test:unit`

run unit tests

## `test:unit-ci`

- **Usage:** `test:unit-ci`

run unit tests with CI time limits

## `test:windows-overflow`

- **Usage:** `test:windows-overflow`

Replay Windows runner selection with mock GitHub responses
