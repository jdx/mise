# Dependency updates in mise

From the repository root, use a mise build with project dependency upgrades and Python 3.11 or newer. Use Cargo 1.97 or newer for previews and applies. Planning can check Cargo releases against the age cutoff even when you select a non-Cargo group. For a local build, run `mise run build` and export `UPGRADE_MISE="$PWD/target/debug/mise"`.

```sh
mise run deps:updates
mise run deps:updates --scope daily
mise run deps:updates --apply cargo-usage
mise run deps:updates --apply npm-regular
python3 -m unittest discover -s scripts/upgrades
```

The default command lists groups and proposed direct package requirements.
Tool groups always show an empty list. Applying one can change tool pins in
`mise.toml`, including the benchmark fixtures. Any empty group can still
refresh locks. Use `--apply` in a clean
checkout to write one group. Inspect the diff and run the project's checks
before merging. The task does not commit, push or merge.

- The daily scope covers aube, usage and the other jdx crates. The aube group
  also keeps the development tool in sync with the embedded crates.
- The weekly scope covers the remaining Cargo families, npm and tool projects.
  Releases wait seven days unless the repository has a specific exemption.
  npm keeps exact versions already in the lockfile eligible.
- Breaking requirement changes get separate groups. Coupled families such as
  rattler, notify and phf move together. Cargo can move other packages if the
  selected packages require it.
- Regular tool refreshes keep Node major requests in place. Review a new
  major separately with the corresponding `-breaking-node` group.
- Tool groups are explicit. The benchmark fixtures have their own baselines,
  so review each separately. The nested benchmark must not update its parent.
  The docs and vfox task files declare no tools. Vendor trees, test inputs and
  generated npm sidecars are never independent projects.

## Actions and container images

The weekly scope includes CI. Preview just these updates with
`mise run deps:updates --scope ci`. Use the repository's jactionlint,
`gh-actions-lock@0.5.1` and an authenticated GitHub CLI. The perf runner's
publication time requires package read access. An unknown date holds that
image back. The separate `docker-perf-runner` group changes the image,
baseline note and runner identifier together.

The first-party `ghcr.io/jdx/mise` builders (alpine, deb and rpm) can take a new
digest immediately, preserving the exemption in the shared
[jdx preset](https://github.com/jdx/renovate-config/blob/main/default.json).
This exemption does not extend to `ghcr.io/jdx/perf-runner`.

jactionlint resolves releases and checks existing SHA pins. Leave
`taiki-e/install-action` and the untagged link-discussions commit alone.
When upgrading a group, pass `--no-narrow` to gh-actions-lock to preserve
SHA references in workflows. Docker updates cover the images named in
`images.py`. Fedora majors and the locally rebuilt copr image are manual.

## Rust toolchain

`rust-toolchain.toml` pins the Rust release that CI and the release builds
use; it is not the MSRV in `Cargo.toml`. The weekly scope has a `rust` group
that moves the pin to the newest release at least seven days old in its own
PR, so new compiler warnings and Clippy lints show up there before main. The
perf builds keep the machine's default toolchain, which on the perf runner is
the image's: the hidden `perf:build` task in `mise.toml` sets
`RUSTUP_TOOLCHAIN`, as do `perf.yml` and `perf-pr.yml`.

The group runs `mise deps upgrade rust --bump` with `MISE_ENV=upgrade`, which
loads the custom provider in `mise.upgrade.toml`. `scripts/upgrades/rust_toolchain.py`
plans the change from `mise ls-remote rust` and rewrites the channel. Without
`--bump` the provider stays on the pinned minor release. Released mise 2026.12.10
and older cannot parse the provider, so it moves into `mise.toml` once
`min_version` reaches a release that can.

```sh
MISE_ENV=upgrade mise deps upgrade rust --bump --dry-run --json
mise run deps:updates --apply rust
```

## Scheduled updates

The dependency-updates workflow builds the checkout on main and generates
each patch in a fresh clone with read-only credentials. The publisher applies
the patches to a temporary index in a separate job. It checks the paths and
workflow edits before using the existing GitHub App. The App needs contents,
pull request and workflow write permissions.

Run the workflow manually on main with the all scope. Check the patch stats
and download the dependency-patches artifact to inspect the changes. A preview
requests a short-lived token to verify installation permissions and publishes
nothing. Fix any groups listed in `failures.json` and rerun the affected scope.

Scheduled runs publish one PR per changed group. Tuesday runs all groups
and other days run daily groups. Manual runs default to preview. Enable
the publish input to update the branches. Each push checks that main
has stayed put and uses a lease for the previous bot commit. Human edits
to an update branch stop automatic refreshes.

When a group in the current scope no longer changes anything, the publisher
closes its managed PR. Failed or deferred groups keep their PRs. A refused
branch update fails the job after the other groups have been processed.
