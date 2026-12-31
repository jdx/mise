---
description: "Require content-bound trust for project config and env files, refuse unregistered plugins, and re-verify provenance, each selectable on its own."
socialDescription: "Pick which paranoid protections to turn on: config trust, env files, plugins, provenance."
---

# Paranoid mode

Paranoid mode makes mise ask before it trusts things it would normally load on
its own. It has four categories, and you can turn on all of them or only the ones
you need:

| Category     | What it requires                                                                                  |
| ------------ | ------------------------------------------------------------------------------------------------- |
| `config`     | Approval of every project config file, bound to its content. No automatic trust, including in CI. |
| `env_files`  | Approval of the files that `env._.file`, `env._.source` and the `env_file` setting load.          |
| `plugins`    | Refuses to install an unregistered community plugin by short name.                                |
| `provenance` | Re-verifies provenance on every install and confirms mise-versions' "none" answers with GitHub.   |

Paranoid mode does not sandbox the commands you approve; see
[Sandboxing](/sandboxing.html).

Turn on every category for one command with `MISE_PARANOID=1`, or for every
command:

```sh
mise settings paranoid=true
```

`mise settings paranoid=false` turns it all off. Name categories to turn on only
those:

```sh
mise settings paranoid=env_files,plugins
```

```toml
# ~/.config/mise/config.toml
[settings]
paranoid = ["env_files", "plugins"]
```

`MISE_PARANOID=config,env_files` selects categories from the environment. An
unknown name is an error that lists the valid ones. The
[`paranoid`](/configuration/settings.html#paranoid) setting is global-only, so a
project cannot change it.

## Approving only dotenv files {#approving-only-env-files}

A global `find_up` entry loads a dotenv file from whichever repository you are
in. To approve those files without changing how project config is trusted, turn
on `env_files` alone:

```toml
# ~/.config/mise/config.toml
[settings]
paranoid = ["env_files"]

[env]
_.file = [{ path = ".env", find_up = true }]
```

In a repository with a `.env`, mise now refuses to load it until you approve its
current contents, and again after every edit:

```sh
mise trust .env
```

Project config, CI, plugins and provenance behave as they do without paranoid
mode.

## Config files {#config}

The `config` category changes the [normal trust rules](/security.html#configuration-trust)
in these ways:

- Every config file outside global and system config needs trust, including
  files that normally load without it: `.tool-versions`, idiomatic version files
  such as `.nvmrc`, task files, and a `mise.toml` that only lists tools. The
  exception is `.miserc.toml`, which still loads without trust: it can only
  choose which config files load, and those files need trust.
- Trust is bound to content. `mise trust` stores a hash of the file, and any edit
  makes it untrusted again.
- Each file is trusted on its own. Trusting `mise.toml` does not trust
  `mise.local.toml` beside it, the task files beside it, or a local
  [`aqua.registries`](/dev-tools/backends/aqua.html) file it names. Run
  `mise trust <file>` for each of those.
- Trusting `mise.toml` does not trust a script one of its tasks names with
  [`file`](/tasks/toml-tasks.html) either. The task still runs when you run it,
  but shell completion leaves out the commands in the script's `#USAGE` spec,
  such as `complete run=` and `mount`, until you run `mise trust <script>`, and
  again after every edit.
- `mise run`, `mise install`, `mise exec`, `mise watch` and the `mise daemons`
  start, restart and register commands do not trust the config they load.
- CI does not make config trusted, and `--yes`, `MISE_YES=1` and `CI` do not
  answer the trust prompt. In a terminal, mise still asks: a command you type
  there does not [trust the project for you](/security.html#typed-in-a-terminal).
- A [`[skills]`](/dev-tools/skills.html#declared-skills) entry for a
  repository must set `ref` to a full commit SHA, so that the trusted file names
  the content. A `path:` or `node_modules:` source links what is on disk, which
  this does not check.
- Trust is not shared between git worktrees.
- Trusting a project does not approve its flake's `shellHook`.
  [`mise exec --flake --hook`](/cli/exec.html) shows the hook on a terminal and
  asks you to approve it, and asks again when its text changes, but not when a
  script or program it calls does. Without this category, trust in the project
  is enough to run it.
- A flake shell's [library paths](/dev-tools/backends/nix.html#flake-libraries), such
  as `PYTHONPATH`, need an approved hook too, even if they only name the shell's own
  packages.
- Trusting a monorepo root trusts only that file. Trust each subproject's config
  separately.

Read each file, then approve it. `mise trust --show` lists the config files from
the current directory up and whether each is trusted:

```sh
mise trust --show
mise trust path/to/mise.toml
```

For unattended runs, review the config and run `mise trust` before the job loads
it.

These stay trusted by path, without a hash, so editing them needs no new
approval:

- configs under [`trusted_config_paths`](/configuration/settings.html#trusted_config_paths)
- global and system config, which is where you turn paranoid mode on

If [safe mode](/security.html#safe-mode) is also on, it takes precedence: project
config loads without a trust prompt because it cannot run code, and nothing is
marked trusted. Env files that mise finds by searching do not load in safe mode
even when approved, and one that you name by absolute path still needs approval
with `env_files` on.

### Coding agents {#coding-agents}

Without the `config` category, trust is bound to the file's path. A sandbox
around a coding agent usually leaves your workspace writable, so the agent can
edit a `mise.toml` you already trusted, for example to add a `[hooks]` `enter`
command. After the session, `cd` into the project makes
[`mise activate`](/cli/activate.html) run that hook as you, outside the sandbox,
even though you never ran a task.

If you run coding agents in projects you have trusted, turn on the `config`
category in global config. `add` keeps categories you listed in an array or
set to `true`:

```sh
mise settings add paranoid config
```

If `paranoid` is a single name such as `"plugins"`, `add` replaces it, so write
the full list instead, for example `mise settings paranoid=config,plugins`. If
`MISE_PARANOID` is set in your environment, it overrides the global setting
rather than adding to it, so list every category you want there too:
`MISE_PARANOID=config,plugins`.

A project covered by [`trusted_config_paths`](/configuration/settings.html#trusted_config_paths)
stays trusted by path even with `config` on, so remove every entry that covers
it first. With that done, the edit makes the file untrusted, and `mise hook-env` and `mise run`
refuse to load it until you read it and run `mise trust`. Keep `[tools]`-only
edits in mind: they need the same re-approval, because trust is bound to the
whole file. Making the agent's sandbox read-only for `mise.toml` and
`mise.local.toml` is a complementary control.

### Remote includes

A remote [`include`](/configuration.html#include) must be pinned to a full
lowercase commit sha (`?ref=` followed by 40 or 64 hex digits) or to an OCI
digest (`@sha256:` followed by 64 lowercase hex digits), so that the hash of the
trusted file covers what it pulls in. A branch, a tag or a missing ref fails to
load:

```toml
include = [
  "git::https://github.com/myorg/platform.git//mise.toml?ref=0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c",
]
```

The same rule covers
[`upgrade_prs.extends`](/dev-tools/update-groups.html#extends), which can only
be a `git::` URL with a commit sha here, and the remote task sources of project
config: a task `file` that is a URL and a remote entry of
[`task_config.includes`](/tasks/task-configuration.html#task_config.includes). A
task `file` can only be pinned as a `git::` URL with a commit sha, so an
`https://` file fails to load. A remote include can be a `git::` URL with a
commit sha or an `oci::` reference with a digest; a `zip::` include names no
fixed content and fails to load. Global and system config are trusted by their
path, so their remote task sources need no pin.

## Environment files {#environment-files}

With the `env_files` category on, a file that
[`env._.file`](/environments/#env-file) loads, or a script that
[`env._.source`](/environments/#env-source) runs, is not covered by the trust of
the config that names it, because an edit to it changes the environment of every
command. Each existing file needs its own trust, bound to its content, and fails
with an error that names the path and prints none of its values until you
approve it. An edit makes it untrusted again:

```sh
mise trust
```

`mise trust` with no path trusts the nearest untrusted config and every env file
and script that config reads, and again after an edit. `mise trust .env` trusts
only that file. With `env_files` on and `config` off, naming a file trusts its
project when the file has one of mise's own config names, such as `mise.toml`,
`.tool-versions` or `.mise/conf.d/*.toml`, or a name that the
`MISE_OVERRIDE_CONFIG_FILENAMES` or `MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES`
environment variable sets. A name that only a `.miserc.toml` adds does not
count, because a project's `.miserc.toml` loads before anything is trusted.

This applies to every `_.file` format, to `_.source` scripts, and to the files the
[`env_file`](/configuration/settings.html#env_file) setting finds. It includes a
file that a global `find_up = true` entry or a glob finds in a repository, and
one that a global entry reaches through a template or `$VAR`, such as
<span v-pre>`{{cwd}}/.env`</span>. It does not apply to a global `_.file` or
`_.source` entry that names one file without a glob, a template or a `$VAR`,
which you chose.

Approval is bound to the file's content whether or not `config` is on. It
approves the file as an env file only: if the same path is later loaded as a
config, through a symlink, a directory that replaced the file or a filename
setting, it needs trust as a config like any other.

mise 2026.11.14 and earlier recorded an env file approval and a config trusted
with `config` on in the same way, so after an upgrade mise cannot tell them
apart and counts such a record as an env file approval only. A config you
trusted with `config` on is asked about once more; answering the prompt or
running `mise trust` records it as config again. Configs trusted with `config`
off are not affected.

To load a file without approving each change, put it under
[`trusted_config_paths`](/configuration/settings.html#trusted_config_paths).
Like the other settings that stay trusted by path, it is global-only, so a
project cannot opt its own files out.

## Community plugins {#plugins}

Without paranoid mode, installing a community plugin by short name asks for
confirmation. With the `plugins` category on, mise refuses instead. Unlike
config trust, `--yes`, `MISE_YES=1`, CI and `--force` still allow the install.

A short name counts as trusted when its URL matches an asdf or vfox plugin in
mise's registry, or when the plugin is in the `mise-plugins` GitHub
organization. The registry lists only asdf plugins hosted under `jdx` or
`mise-plugins`, so a third-party asdf plugin is never trusted this way. To install any other plugin, give its full Git URL to
`mise plugins install`, or list it in `[plugins]` and run `mise install`.
Naming the URL is your decision to trust that source:

```sh
mise plugins install example https://github.com/example/asdf-example
```

## Provenance re-verification {#provenance}

The `provenance` category turns on
[`locked_verify_provenance`](/configuration/settings.html#locked_verify_provenance).
Each install runs the backend's provenance checks again, such as SLSA, Cosign,
Minisign and GitHub attestations, instead of reusing the result recorded in
[`mise.lock`](/dev-tools/mise-lock.html#provenance-and-security). This can need
network access. It adds no check the backend does not support, and it does not
re-check a tool that is already installed.

The category also tightens two checks that work differently:

- For `npm:` tools, Sigstore provenance verification stays on even when
  [`npm.provenance`](/configuration/settings.html#npm.provenance) is `false`.
  An install mise cannot verify fails instead of going unchecked: one through a
  package manager other than the embedded aube, or one of a local archive
  pinned only by a `checksum` option. See
  [npm provenance](/dev-tools/backends/npm.html#provenance).
- The [download cache](/configuration/settings.html#download_cache) reuses and
  keeps only downloads with a pinned checksum, because only those are checked
  after the download.

## Attestations from mise-versions

mise asks [mise-versions](/configuration/settings.html#use_versions_host)
whether a public GitHub release artifact has GitHub attestations, so installs do
not spend your GitHub API rate limit. mise verifies any attestation it returns
and requires it to name the artifact's repository, so mise-versions cannot vouch
for an artifact. It can, however, answer that an artifact has none. Normal mode
accepts that answer, and a lockfile written afterwards records no provenance.

The `provenance` category confirms a "none" answer with GitHub before it skips
verification. This costs one GitHub API request per artifact without attestations.

Neither mode accepts "none" for a release the mise registry says must have
attestations: a `github:` backend, or an `aqua:` backend whose recipe declares
them, at or after the backend's
[`attestations_since`](/contributing/registry.html#required-attestations)
version. A `github:` tool can ask for the same with its own
[`attestations_since`](/dev-tools/backends/github.html#attestations-since)
option. There a missing attestation fails the install and `mise lock`. A
release named by numbers alone (`v0.72`) is compared by those numbers; a channel
or ref such as `nightly` is not compared and stays unaffected.

In either mode, when mise-versions fails to answer (a timeout, a lost
connection, or a `429` or `5xx` response), mise asks GitHub's attestation API
instead and verifies what GitHub returns the same way.
[`provenance_api_failures_fatal`](/configuration/settings.html#provenance_api_failures_fatal)
then decides what happens if GitHub fails too.

## Release lists from mise-versions

A [packslip](/dev-tools/packslip-verification.html) project on GitHub can
withdraw releases in a signed release list, which mise asks mise-versions for
first. mise verifies any list it returns, but nothing signs the answer that a
repository has none, and a project with no list withdraws nothing. Normal mode
accepts that answer.

The `provenance` category asks GitHub for the list instead, and GitHub's answer
counts: a list there is verified and applied, and a `404` confirms there is
none. When GitHub cannot be read, the command fails. This costs one request to
`raw.githubusercontent.com` per project and command.
