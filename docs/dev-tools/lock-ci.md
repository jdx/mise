---
description: "Prepare lockfile entries for your build platforms and make CI fail when an entry is missing or stale."
---

# Use lockfiles in CI

Prepare lockfile entries for your build platforms and make CI fail when an entry is missing or stale.

**The install works locally but fails on the runner.** Run `mise config`
in the failing step after checkout. If the expected project file is
missing, correct the working directory. If it is present, compare the
[lockfile entries](#checking-the-lockfile) with the runner's platform.
After fixing the [missing entry or URL](/errors.html#not-in-lockfile),
retry `mise install --locked` on that runner.

## Strict lockfile mode {#strict-lockfile-mode}

`mise install --locked` fails instead of resolving a version when the lockfile
has no matching entry, which catches an incomplete lockfile in CI:

```sh
mise install --locked
MISE_LOCKED=1 mise install   # the same, set through the environment
```

For backends that record download URLs, the entry also needs a URL for the
current platform. For the backends that record no URL, the locked version is
enough; [backend support](/dev-tools/mise-lock.html#backend-support) lists both groups. npm and PyPI
tools in a format version 2 or newer lockfile also need their
[dependency graph](/dev-tools/mise-lock.html#dependency-graphs).

Each of those URLs also needs a checksum, or mise fails before downloading,
naming the tool, platform and URL. `mise lock` records the missing checksums,
downloading and hashing an artifact when its release publishes none. When the
release declares a checksum file, such as one an `aqua:` recipe names, and that
file cannot be downloaded or does not list the artifact, what `mise lock` does
depends on whether it verified a signature or attestation for the artifact. If
it did, it records the checksum of the artifact it verified, in either mode. If
it did not, generate mode fails for that platform instead of hashing the
download, as `mise install` would refuse it, and merge mode carries on without
adding a checksum. A hand-written entry, or one from
[`lockfile_mode = "merge"`](/configuration/settings.html#lockfile_mode), can
lack one; merge mode does not require it. Set
[`locked_require_checksum`](/configuration/settings.html#locked_require_checksum)
to `false` to install such entries anyway:

```sh
MISE_LOCKED_REQUIRE_CHECKSUM=0 mise install --locked
```

To make locked mode your personal default, set
[`locked = true`](/configuration/settings.html#locked) in your global config.
Locked mode reads the lockfile, so it fails when `lockfile = false`.

### Running commands in locked mode {#locked-commands}

In locked mode, `mise exec`, `mise run`, `mise env` and shims also need the
lockfile. When it has no entry for a tool, or mise cannot read it, they stop
with an error before anything starts. Without that, another program of the same
name on `PATH` would run instead:

```console
$ MISE_LOCKED=1 mise exec -- jq --version
mise ERROR jq@latest is not in the lockfile ~/app/mise.lock
hint: Run `mise lock` to add it
```

`mise exec` and `mise env` check every tool of the current config, and
`mise run` checks the tools of the tasks you name and of their dependencies
before the first one starts. With `--on`, each task is checked when its turn
comes, and so is a task that another one starts from its `run` list.
`mise exec TOOL` checks only the tools you name, and a shim only the tool it
runs; they warn about the others. A tool that
[`os`](/dev-tools/tool-options.html#os-specific-tools) excludes on this machine
or that [`locked_scopes`](#locking-selected-scopes) exempts needs
no entry. `mise activate` only warns, so your shell keeps working.

### Locking selected scopes

By default, `--locked`, `MISE_LOCKED=1` and `locked = true` apply to tools from
project, user-global and system config. Use
[`locked_scopes`](/configuration/settings.html#locked_scopes) to exclude config
scopes that intentionally contain rolling or distribution-managed tools:

```toml [~/.config/mise/config.toml]
[settings]
locked = true
locked_scopes = ["project"]
```

Valid scopes are `project`, `global` and `system`. Tools given on the command
line or in environment variables stay locked, because they do not belong to a
config scope. [Declared
skills](/dev-tools/skills.html#declared-skills) follow the scope
of the config that declares them. Excluding a scope relaxes locked mode for
that scope; mise still uses an existing lockfile there. If global tools should
be locked and are missing from the lockfile, run `mise lock --global`.
For a tool inherited from a separate parent project, run `mise lock` in
that parent directory. For example, if `~/work/mise.toml` supplies Node
and `~/work/app/mise.toml` supplies Go, lock both roots.

`locked_scopes` is global-only, so a project cannot weaken your locked-mode
policy.

### Locking one configuration root

To require lock entries only for the tools of one config root, set
`tool_config.locked` instead:

```toml [mise.toml]
[tool_config]
locked = true

[tools]
node = "24"
```

The policy covers the tools declared by every config in that root, such as
`mise.toml` and `mise.local.toml`, each checked against its own lockfile. It
covers the [declared
skills](/dev-tools/skills.html#declared-skills) of those configs
too. Tools inherited from the global config or a parent config root keep their
own policy. The policy applies even when `locked_scopes` excludes its scope.

As in locked mode, installing or running tools does not update that root's
lockfiles: run `mise lock` to record new versions or platforms and prune
entries of removed tools, or `mise upgrade` to move to newer versions. A
lockfile shared by several config roots, such as a monorepo lockfile, is left
alone only when every root that writes it sets `tool_config.locked`; otherwise
installs still update it, but do not record new versions that a locked root
pins.

### Preparing platform entries

For backends that record URLs, add entries for every platform that installs the
tools:

```sh
mise lock                                    # refresh the platforms already in the file
mise lock --platform linux-x64,macos-arm64   # add or refresh specific platforms
mise lock --platform common                  # add or refresh the common platforms
```

Without `--platform`, `mise lock` uses
[`lockfile_platforms`](/configuration/settings.html#lockfile_platforms) plus the
current platform when that setting is set. Otherwise it refreshes the platforms
already in the lockfile, or writes the common platforms for a new lockfile.
[Locked tool stubs](/dev-tools/tool-stubs.html#locked-tool-stub) follow the
same rules, using their project's `mise.lock`.

A `lockfile_platforms` list in a project config removes unlisted platforms when
the lockfile is regenerated. One set only in your global or system config does
not: it adds its platforms to the ones the project lockfile already has.

A new lockfile has no platforms yet, so whoever runs `mise lock` first with a
global list creates one with only those platforms plus their own. Create the
lockfile of a shared project with
[`mise lock --platform common`](/dev-tools/mise-lock.html#shared-lockfile-platforms)
instead. To ignore contributors' global lists altogether, set an empty list in
its config:

```toml
# mise.toml
[settings]
lockfile_platforms = []
```

A new lockfile then gets the common platforms, and an existing one keeps the
platforms it has.

## Lockfiles in CI and Docker {#ci-cd}

Commit `mise.lock` for CI jobs and Docker builds. Besides installing the same
versions everywhere, it saves each run from looking up versions. Without a
lockfile, a request such as `node = "24"` or `latest` needs the tool's list of
available versions, fetched from the
[versions host](/configuration/settings.html#use_versions_host) or the tool's
upstream source. A fresh runner or Docker layer has no cached lists, so every
tool costs at least one request before anything downloads. A restored cache
helps only briefly: `mise install` fetches a list again once it is older than
[`fetch_remote_versions_cache`](/configuration/settings.html#fetch_remote_versions_cache)
(1 hour by default). When a tool has a matching lockfile entry, mise takes the
version from it and skips the lookup.

Lock every platform that runs the tools, from CI runners to developer machines
and Docker images:

```sh
mise lock --platform linux-x64,linux-arm64,macos-arm64
```

Commit `mise.lock`, and `.mise/locks/` if mise created it for
[dependency graphs](/dev-tools/mise-lock.html#dependency-graphs). Then install with:

```sh
mise install --locked
```

`jdx/mise-action` adds `--locked` itself when the repository has a `mise.lock`.
In a Dockerfile, copy `mise.lock` with `mise.toml` before `mise install`, and
`.mise/locks/` too if the lockfile records dependency graphs; see
[Docker](/mise-cookbook/docker.html#installing-project-tools).

See [Continuous integration](/continuous-integration.html) for complete
workflows.

### Checking the lockfile {#checking-the-lockfile}

`mise lock --check` fails when `mise.lock` is behind `mise.toml`, so a pull
request that changes one without the other fails in CI instead of at install
time. It reads only the lockfile: it runs in [offline](/configuration/settings.html#offline)
mode and writes nothing. For every configured tool, including the tools tasks
declare and the [tool stubs](/dev-tools/tool-stubs.html) the lockfile lists, on
each platform `mise lock` would lock, it reports what `mise install --locked`
would reject:

- a request with no matching locked version, such as `node = "26"` while
  `mise.lock` still holds 24.11.0 (an update bot that bumps only `mise.toml`)
- a platform entry without a download URL, with a malformed checksum, without
  the extra artifacts a GitHub tool's `additional_asset_patterns` download, or
  without a checksum when
  [`locked_require_checksum`](/configuration/settings.html#locked_require_checksum)
  applies
- a [dependency graph](/dev-tools/mise-lock.html#dependency-graphs) that a locked install needs and
  the lockfile does not record, or a sidecar that is missing, was edited, or
  does not describe the locked package

```sh
mise lock --check
```

```text
✗ ~/src/app/mise.lock has 2 problems
  yq@4.44.1 for linux-x64: none
  yq@4.44.1 for macos-arm64: checksum only
mise ERROR ~/src/app/mise.lock would fail a locked install:
  - jq@1.6 is not in the lockfile
  - No lockfile checksum found for yq@4.44.1 on platform linux-x64 (https://github.com/mikefarah/yq/releases/download/v4.44.1/yq_linux_amd64) (--locked mode)
hint: run `mise lock` to update the lockfile
```

Each platform entry also shows the [provenance](/dev-tools/mise-lock.html#provenance-and-security) type
recorded when the lockfile was generated (`minisign`, `cosign`, `slsa` or
`github-attestations`), `checksum only`, or `none`. That is what `mise lock`
verified, not what every install repeats: when an entry records both a checksum
and provenance, a locked install may check only the checksum unless
[`locked_verify_provenance`](/configuration/settings.html#locked_verify_provenance)
is set. This is informational; the check does not fail on it.

The platforms are chosen as in
[Preparing platform entries](/dev-tools/lock-ci.html#preparing-platform-entries); pass `--platform` to
choose others. Each platform is checked against the entry a locked install
there would use, so a tool that locks one entry per Linux distro, such as
`core:swift`, is checked per distro, and a tool with a per-platform
`asset_pattern` is checked against the entry locked for that platform even when
the current platform has none. The Python that a `pipx` tool selects is checked
with it.

A platform the tool has no build for passes when `mise lock` listed it in the
entry's [`unsupported_platforms`](/dev-tools/mise-lock-reference.html#tool-entry-fields)
and you did not name it with `--platform` or `lockfile_platforms`. A named one
fails with `has no build for platform`, or for a `nix:` tool with
`is not available for`; set the tool's `os` option to the platforms it supports
to skip the others. A platform missing from an entry for any other reason, such
as a failed download during `mise lock`, fails the check.

Like a locked install, the check enforces only the scopes in
[`locked_scopes`](/configuration/settings.html#locked_scopes) and the tools under
`tool_config.locked`, and never the global override config. `--json` prints one
object per platform entry with its `provenance` and `problems`, and still exits
non-zero when there are any problems.

Remote [task includes](/tasks/task-discovery.html#remote-git-includes)
(`git::`, `oci::` and `zip::`) are read from their cached copy, so the check
covers the tools their tasks declare. One that was never fetched is skipped
with a warning, because fetching it is a network request, and so are all of
them with [`task.remote_no_cache`](/configuration/settings.html#task.remote_no_cache).
On a fresh checkout such as CI, run `mise tasks ls --all` first to cache them. In a
[monorepo](/tasks/monorepo.html) with `[monorepo] lockfile = true`, `--all` also fetches the includes of sibling
projects, which the check reads too.
A remote config [include](/configuration.html#include) is read from its
cached copy too, and the check fails when it was never fetched. Naming a tool that
is not configured fails, as it does for `mise lock`.

Return to [the lockfile guide](/dev-tools/mise-lock.html).
