---
description: "Bootstrap a machine from a Git repository: a bootstrap project with --from, or global config and setup repositories with --adopt."
socialDescription: "Bootstrap a machine from a Git repository with --from or --adopt."
---

# Bootstrap from a repository

`mise bootstrap` can clone a repository and run from the configuration in it.
Use `--from` for a bootstrap project that lives apart from your global config,
and `--adopt` to make a repository your global mise config or to restore a
setup repository of tracked dotfiles.

## Choose `--from` or `--adopt`

The two flags differ in what the repository becomes on this machine.

Use `--from` for a setup project that you apply but do not make your own
configuration. A typical case is a workstation setup repository that a team
maintains: its `mise.toml` installs the team's packages and tools and writes
the files every machine needs. mise keeps a checkout of the project, runs
bootstrap from it, and leaves your global config directory as it was. Your own
configuration stays wherever you keep it, and you can apply the project again
later.

Use `--adopt` when the repository should be this machine's own configuration
from then on. That is either your global mise config, which every later mise
command reads, or a setup repository of tracked dotfiles, which mise restores
and keeps in sync with your other machines.

| Repository holds                                       | Command                        | Where the repository goes                        | Afterwards                                                          |
| ------------------------------------------------------ | ------------------------------ | ------------------------------------------------ | ------------------------------------------------------------------- |
| A bootstrap project: `mise.toml` and the files it uses | `mise bootstrap --from <url>`  | `$MISE_DATA_DIR/bootstrap-repo`, or `--from-dir` | Rerun with `--update` to apply new commits                          |
| Global mise config: `config.toml`, `conf.d/`, `tasks/` | `mise bootstrap --adopt <url>` | A Git checkout at `~/.config/mise`               | Every later mise command reads it; `mise bootstrap --update` pulls  |
| A setup repository created with `mise dot origin set`  | `mise bootstrap --adopt <url>` | mise's history store; files go to their paths    | Later changes arrive through the history watcher or `mise dot pull` |

To share your own setup between machines, start with a setup repository: track
`~/.config/mise` and the files you edit, and connect an origin, as
[Set up a machine](/bootstrap/setup.html) shows. To keep mise's config in a
dotfiles checkout of your own, see
[Global config in another directory](#global-config-elsewhere).

`--adopt` detects a setup repository by the `.mise-history/format.toml` file
that `mise dot origin set` writes on the branch it adopts, so the same flag
covers both kinds. `--from`
and `--adopt` cannot be combined.

Either way, the bootstrap runs from the repository's configuration, and mise
trusts that configuration for this run. Review the repository before you run
the command. Add `--dry-run` to preview, and `-E <env>` to select a
[config environment](/configuration/environments.html), such as `-E work` for
`mise.work.toml` in a bootstrap project or `config.work.toml` in global config.

Cloning needs `git`, and an SSH URL such as `git@github.com:you/setup.git` also
needs `ssh`. On a fresh machine that lacks them, mise offers to install them with
the host package manager (apt, dnf, pacman, zypper, apk, Homebrew, winget,
scoop, or Chocolatey) before it clones. Pass `--yes` to accept without being
asked. The repository's own `[bootstrap.packages]` can't do this, because it has
not been cloned yet. With `--dry-run`, mise reports what is missing instead of
installing it.

## Bootstrap project (`--from`) {#a-bootstrap-project}

A bootstrap project is a repository with a `mise.toml` and the source files it
refers to, such as dotfiles and templates. mise clones it and runs
`mise bootstrap` from the checkout:

```sh
mise bootstrap --from https://github.com/you/workstation.git
mise -E work bootstrap --from git@github.com:you/workstation.git
```

The checkout goes to `$MISE_DATA_DIR/bootstrap-repo`, normally
`~/.local/share/mise/bootstrap-repo`, and stays there for later runs. Use
`--from-dir <DIR>` to choose another directory.

The project does not replace your global config. mise still loads it, as it
does for any directory, so a bootstrap from the project also applies what your
global config declares, such as its `[bootstrap.packages]` and hooks.

To check out a branch, tag, or commit instead of the default branch, add
`?ref=` to the URL. A `git::` prefix is accepted but not needed:

```sh
mise bootstrap --from 'https://github.com/you/workstation.git?ref=v1'
```

When the checkout already exists:

- Its `origin` must be the URL you pass. mise uses the checkout as it is.
- `--update` pulls new commits first, and accepts only a fast-forward.
- With `?ref=`, `--update` looks the ref up on the remote again. A branch is
  checked out and fast-forwarded, and a branch wins over a tag with the same
  name. A tag moves to the commit it now names. A branch or tag that no longer
  exists on the remote is an error.

`--dry-run` with no checkout yet prints the clone command and stops, because
there is no configuration to preview until the checkout exists.

### From a new machine (mise.run/gh) {#mise-run-gh}

A machine without mise can install it and start a bootstrap project from GitHub
with one short command. The last part of the address is the role to set up, such
as `mac` for `mise.mac.toml` or a set from `[env_sets]`:

```sh
curl -fsSL https://mise.run/gh/you/workstation/mac | sh
```

It is short for this:

```sh
curl -fsSL https://mise.run | sh -s -- bootstrap --review --prompt-vars --from you/workstation -E mac
```

mise.run only returns mise's installer. mise itself clones the repository, shows
its commit, who signed it and what would change, and asks before it runs
anything, so the command needs a terminal.

- Leave out the role to choose from a list.
- Name a branch, tag, or commit after the repository, as in
  `/gh/you/workstation@v1/mac`. For a ref with a `/` in its name, use the long
  form.
- Add more flags after `sh -s --`, for example `| sh -s -- --dry-run`.

The repository must be public, unless Git on the machine can already read it.
There is no such address for PowerShell.

## Global configuration (`--adopt`) {#global-mise-configuration}

Use `--adopt` when the repository is your global mise config, with files such as
`config.toml`, `config.work.toml`, `conf.d/`, and `tasks/`:

```sh
mise bootstrap --adopt you/mise-config
```

`OWNER/REPO` expands to `https://github.com/OWNER/REPO.git`. HTTPS and SSH URLs
and local paths work too. Write a relative path as `./OWNER/REPO`: mise refuses
a bare `OWNER/REPO` that also exists in the current directory.

mise clones the repository's default branch into `$MISE_CONFIG_DIR`, normally
`~/.config/mise`, and runs bootstrap from it. The files stay in place, so every
later mise command reads them as your global config. If you set
`$MISE_GLOBAL_CONFIG_FILE`, mise clones into that file's directory and loads
that file.

To adopt another branch, such as one that holds a laptop's variant of your
config, add `?ref=` to the repository:

```sh
mise bootstrap --adopt 'you/mise-config?ref=laptop'
```

The ref must be a branch, because you keep pulling and committing in the
checkout; a tag or a commit is refused. mise never moves an existing checkout
to another branch: if it is on a different one, switch it with Git first.
`--update` then fast-forwards the branch it is on. The same works for a setup
repository and with [`mise bootstrap remote`](/bootstrap/remote.html).

The destination must be missing, empty, or already a Git checkout whose
`origin` is the repository you name. Move an existing `~/.config/mise` aside
before adopting into it. With an existing checkout, `--update` fast-forwards it
before the bootstrap runs, and so does a later `mise bootstrap --update`
without `--adopt`. The checkout is an ordinary Git repository: commit
and pull in it as you would anywhere else.

[`mise dot origin set`](/cli/dotfiles/origin/set.html) does not sync this
checkout. It needs a repository of its own, or a separate branch of this one;
see [The origin and your global config](/dotfiles/sync.html#origin-and-global-config).

## Setup repository (`--adopt`) {#shared-dotfile-history}

A setup repository holds the history of your tracked dotfiles, shared with
[`mise dot origin set`](/cli/dotfiles/origin/set.html). Adopting one restores
your tracked files and runs bootstrap from the restored configuration:

```sh
mise bootstrap --adopt you/setup
```

mise does the following:

1. Fetches the repository's default branch, or the branch `?ref=` names, into
   its own history store.
2. Restores each tracked file to its path on this machine.
3. Remembers the repository as the origin for later synchronization.
4. Runs bootstrap from the restored mise configuration.

mise does not clone a setup repository into `$MISE_CONFIG_DIR`. If that
directory is already a Git checkout, though, its `origin` must be the repository
you adopt. Setup repositories always come from their latest commit, so
`--update` only refreshes package metadata and `[bootstrap.repos]` in the
bootstrap that follows.

Track the mise configuration and any template sources on the first machine, so
bootstrap can recreate tools and services and render templates here. If a file
on this machine differs from the shared version, adoption pauses before it
writes anything or runs bootstrap, so you can decide each file. `--dry-run`
shows the files it would write and those held for a decision.
`--replace-history` discards unrelated local history while adopting. It does
not resolve files that differ; add `--take-remote-all` to take the repository's
version of each, and `--keep-local <path>` for each one to keep. Add `--json` to
`--dry-run` to print the plan for a script.

[Set up a machine](/bootstrap/setup.html#set-up-another-machine) walks through
adopting a setup repository, including files that already exist. For
synchronization after that, see [Sync across machines](/dotfiles/sync.html).

## Global config in another directory {#global-config-elsewhere}

The simplest way to share your global config is to track it: run
`mise dot track ~/.config/mise`, connect an origin, and adopt it on other
machines, as [Set up a machine](/bootstrap/setup.html) shows.

If you keep a dotfiles checkout of your own instead, mise's config can be one
directory in it, beside the other applications' config:

```text
~/.dotfiles/
├── .zshrc
└── .config/
    ├── kitty/kitty.conf
    └── mise/
        ├── config.toml
        ├── config.work.toml
        ├── miserc.toml
        └── conf.d/
```

On a new machine, one command clones the checkout, links `~/.config/mise` to
the directory `--config-dir` names in it, and bootstraps from there:

```sh
mise bootstrap --from https://github.com/you/dotfiles.git --from-dir ~/.dotfiles --config-dir .config/mise
```

From then on, `config.toml`, `config.<env>.toml`, `conf.d/`, and
`miserc.toml` in that directory are your global config, and
`{{ mise_config_dir }}` is `~/.config/mise` on this run and every later one.
The directory `--config-dir` names must exist in the checkout. The link goes
where mise reads its config from, so `XDG_CONFIG_HOME` and `MISE_CONFIG_DIR`
move it too, and that path must be missing, an empty directory, or already
this link; move an existing config aside first. The rest of the checkout
deploys through ordinary entries:

```toml [~/.dotfiles/.config/mise/config.toml]
[dotfiles]
"~/.config/kitty" = { mode = "symlink" }
"~/.zshrc" = {}
```

An entry without a `source` reads the same path under
[`dotfiles.root`](/configuration/settings.html#dotfiles.root), which defaults
to `~/.dotfiles`. If you keep the checkout elsewhere, set `dotfiles.root` to
it. Updating needs no `--from`: `--update` fast-forwards the checkout that
the link points into, then bootstraps from the new commit:

```sh
mise bootstrap --update
```

`mise use -g`, `mise dot add`, and the other commands that write global config
now write to the checkout, through the link. Commit their changes there.

## On other machines

[Try a second machine locally](/dotfiles/second-machine.html) to see how
adoption handles a file you already edited.

To adopt a repository on another machine over SSH, see
[Remote hosts](/bootstrap/remote.html#private-configuration-repositories).

## Keep a host up to date

`--from --update` applies new commits only when someone runs it. For a host
that should follow a repository on its own, such as a CI runner, use
[pull mode](/bootstrap/pull.html): a root service fetches the repository on a
timer and applies only commits signed by SSH keys you allow.
