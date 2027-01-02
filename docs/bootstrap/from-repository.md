---
description: "Bootstrap a machine from a Git repository: a bootstrap project with --from, or global config and setup repositories with --adopt."
socialDescription: "Bootstrap a machine from a Git repository with --from or --adopt."
---

# Bootstrap from a repository

`mise bootstrap` can clone a repository and run from the configuration in it.
Use `--from` for a bootstrap project that lives apart from your global config,
and `--adopt` to make a repository your global mise config or to restore a
setup repository of tracked dotfiles.

## Get a project from another computer

On Linux and macOS you can set up a new computer without signing in to
GitHub on it or enabling SSH. Open a terminal on each computer. Both need
mise and you need to see both screens.

1. On the new computer run `mise bootstrap setup`. Choose a GitHub repository
   or a local project. For GitHub, enter `OWNER/REPO` and optionally a branch
   or tag. Choose **Local network** for automatic discovery. Escape goes
   back through the source questions. Use `mise bootstrap setup --dry-run`
   to stop after the preview.
2. On the computer that has access run `mise bootstrap offer`. It looks for
   setup requests on the local network and shows a live picker if it finds several.
   The picker updates as computers arrive and leave.
   Hostnames are only hints. Use `mise bootstrap setup --anonymous` to hide
   the new computer's name in the list.
3. **Compare the entire name on both screens** (for example,
   `quiet-river-482103`). Cancel if they differ. Each computer derives this
   name independently from the encrypted connection and a random value from each
   side, so nobody in between can search for a matching name. Confirm on both screens.
4. On the offering computer, approve the repository or choose a directory
   and review the exact file list. On the new computer, review the source
   before allowing mise to load it. Even a preview can run project code.
   Review the changes and decide whether to apply them.

A one-time GitHub session uses the offering computer's [GitHub relay](/bootstrap/github-relay.html)
to allow read-only Git access to **one repository**, including its history.
The new computer makes a shallow clone. The token stays on the offering computer.
Access ends with the clone, disconnect or the ten-minute session limit.
Other private dependencies need their own credentials.

A local transfer includes uncommitted changes and untracked files, including
files ignored by Git. It skips Git metadata, `target`, `node_modules`, and
some common credential files such as `.env`. Check the list for secrets.
Use `mise bootstrap offer --exclude 'private*'` to omit additional files.
Snapshots support only regular files. Each snapshot can contain up to 10,000 files and 10,000 directories, with a total size limit of 64 MiB.
Compare the SHA-256 digest on both computers before loading it.

Applying a one-time setup keeps the project under `$MISE_DATA_DIR/bootstrap-projects`.
A declined source or dry run discards the temporary copy. The default **Set up once**
option installs no service and grants no future access.

### Keep this computer updated

Choose **Keep updated automatically** after entering a GitHub repository, or
start with the repository, branch and schedule on the new computer.

```sh
mise bootstrap setup --pull --repo example/workstation --branch main --interval 30m
```

Use a [root-owned mise executable](/bootstrap/pull.html#root-owned-mise) on Linux
with systemd or on macOS. If yours is not, setup prints the commands that
install one. This is for a new installation. Change an existing
service with `mise bootstrap pull install`. Pull mode follows `main` by default.
Use a full ref for tags. By default the service acts for the current user.
Use `--user NAME` for another account. Parts of bootstrap still run as root.

On the other computer, run `mise bootstrap offer`. Compare the name on both
screens. Then review two separate permissions.

1. **Read future changes.** The offering computer can allow a single clone
   instead. For ongoing access, the new computer uses sudo to generate a
   [deploy key](/bootstrap/pull.html#use-a-dedicated-github-deploy-key).
   The offering computer adds its public half to GitHub with read-only access.
   If registration fails, a repository administrator can add the displayed
   key manually. The new computer fetches directly from GitHub over SSH even
   when the other computer is offline. The GitHub token stays on the offering computer.
2. **Run future changes as root.** Compare the SSH signing key fingerprint on
   both screens. The offering computer proposes its global Git signing public
   key. To choose another, use `mise bootstrap offer --signer ./ops.pub`.
   The new computer checks the signature before loading the project. Review
   the account, environment, ref and schedule before allowing a preview, which
   can run code as root. Approve installation separately. The service fetches
   and checks the current tip again when it starts.

With `--skip-signature-verification`, anyone who can advance the ref can run
code as root. This requires a separate confirmation on the new machine.

The invitation is valid for ten minutes. Once both sides approve the key
exchange, you can take your time reviewing the preview. Keep both terminals open.
If installation explicitly fails or you cancel the offer, mise tries to remove
the key it just registered. If the final confirmation is lost, the service may
already be running, so access stays in place. Check `sudo mise bootstrap pull status`
on the new computer. After a lost connection or manual registration, check
**Settings → Deploy keys** on GitHub and remove any unused key.
If you stop before installation, a retry uses
the existing local key. If you abandon setup, remove that unused local key
with `sudo mise bootstrap pull uninstall --deploy-key example/workstation`.
If installation fails after writing the pin, inspect `sudo mise bootstrap pull status`.
Setup refuses to overwrite a pin or service. To discard this failed installation
before starting over, use `sudo mise bootstrap pull uninstall --purge`.
This deletes the whole local pull directory, including other deploy keys.

### Prepare setup with an agent

An agent can prepare the commands without pairing, signing in, or loading
the incoming project. Supply `--repo OWNER/REPO` and optionally `--branch REF`,
or `--local` for a snapshot. These flags skip the source questions and use
LAN discovery unless you specify a connection mode.

```sh
mise bootstrap setup --plan --repo example/workstation --branch main --dry-run
```

Use `mise bootstrap setup --plan --repo example/workstation --pull` to
prepare automatic updates without generating a key, contacting GitHub or
installing a service. Use `--plan` instead of `--dry-run` for this mode.

The JSON contains `setup` and `offer` argument arrays for the two computers.
Show the user both commands, quoting each argument for their shell. Run
`setup` on the new computer and `offer` on the computer that has access.
The user needs both terminals for the comparison and approvals. Neither
`--yes` nor piped answers can approve a transfer.

`--plan` ends before pairing. `--dry-run` on the actual setup command
still transfers the project and asks before loading it, since even a preview
can run code. Omit `--dry-run` to get the final apply prompt.

### Connect without discovery

Pass `--direct` to both commands to skip multicast DNS and all relays.
Paste one of setup's `ID@IP:PORT` invitations into offer. You can replace
the IP address with a hostname. The UDP port must be reachable.

### Across networks

Internet mode supports GitHub repositories only. Run `mise bootstrap setup --internet`
and `mise bootstrap offer --internet`. Paste the full invitation into offer.
This contacts [iroh's public relays](https://docs.iroh.computer/add-a-relay)
up front. They are intended for development and testing. To use your own
iroh relay, replace `--internet` with `--relay https://relay.example.org` on both computers.

For a short invitation such as `quiet-river-123456`, use a
[rendezvous Worker](https://github.com/jdx/mise/tree/main/cloudflare/bootstrap-relay).
This mode tries a direct connection before contacting an iroh relay.

```sh
# New computer
mise bootstrap setup --rendezvous wss://pair.example.org --relay https://relay.example.org
# Computer with GitHub access
mise bootstrap offer --rendezvous wss://pair.example.org --relay https://relay.example.org
```

Enter the invitation at the offer prompt. Compare the **new** name on
both screens. Anyone who knows the invitation can try to connect.
Only approve the matching session.

The Worker sees the invitation, endpoint IDs, addresses and connection results.
Both computers use Cloudflare STUN to discover their public UDP ports and try
to connect over IPv4. If that fails, they use the specified iroh relay or,
if omitted, the Worker’s authenticated relay when configured or iroh’s public
relays otherwise. A hosted relay requires a separate confirmation. The Worker
can issue a short-lived grant for each computer and rate-limit fallback by IP.
A relay can carry encrypted Git traffic
and sees network addresses, timing and transfer sizes. The Worker handles
only introductions. If a direct session established without a relay drops,
start a new session.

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
the command, or let [`--review`](#review) show a `--from` project and ask first.
Add `--dry-run` to preview, and `-E <env>` to select a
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
mise bootstrap --from you/workstation
mise -E work bootstrap --from git@github.com:you/workstation.git
```

`OWNER/REPO` expands to `https://github.com/OWNER/REPO.git`. HTTPS and SSH URLs
and local paths work too. Write a relative path as `./OWNER/REPO`: mise refuses
a bare `OWNER/REPO` that also exists in the current directory.

The checkout goes to `$MISE_DATA_DIR/bootstrap-repo`, normally
`~/.local/share/mise/bootstrap-repo`, and stays there for later runs. Use
`--from-dir <DIR>` to choose another directory.

The project does not replace your global config. mise still loads it, as it
does for any directory, so a bootstrap from the project also applies what your
global config declares, such as its `[bootstrap.packages]` and hooks.

To check out a branch, tag, or commit instead of the default branch, add `@` and
its name to `OWNER/REPO`, or `?ref=` to a URL. Quote the URL, because some shells
treat `?` as a pattern. A `git::` prefix is accepted but not needed:

```sh
mise bootstrap --from you/workstation@v1
mise bootstrap --from 'https://github.com/you/workstation.git?ref=v1'
```

When the checkout already exists:

- Its `origin` must be the URL you pass, or the one `OWNER/REPO` expands to.
  mise uses the checkout as it is.
- `--update` pulls new commits first, and accepts only a fast-forward.
- With a ref, `--update` looks the ref up on the remote again. A branch is
  checked out and fast-forwarded, and a branch wins over a tag with the same
  name. A tag moves to the commit it now names. A branch or tag that no longer
  exists on the remote is an error.

`--dry-run` with no checkout yet prints the clone command and stops, because
there is no configuration to preview until the checkout exists.

### Review it first (`--review`) {#review}

`--review` shows what you are about to run and asks before each step. Use it for
a repository you don't know, or on a new machine where you can't look at it
first:

```sh
mise bootstrap --from you/workstation --review
```

1. mise clones the repository into a temporary directory and shows the commit it
   got:

   ```text
   This runs the setup of another repository on this machine, as you:

     repository  https://github.com/you/workstation.git
     commit      016ecdfd6b380fe49b955572b635fc96546a1f73
                 feat: set up a Mac, by You on 2026-12-31
     signature   verified by GitHub: a key of the account you
     role        mac
   ```

   Up to here, nothing from the repository has run and none of its
   configuration is loaded. mise asks before it goes on, because loading it can
   already run code, such as a template that calls `exec()`.

2. mise shows what would change, as `--dry-run` does, and asks again before it
   changes anything.

Only after a yes to the first question does mise create the checkout, or update
the one from an earlier run. It moves only to the commit you reviewed: if the
repository changed in between, mise stops. Without a ref, a checkout from an
earlier run stays on the branch it is on. If it has local edits, mise says so
after the first question, because the setup uses them too. With `--dry-run`, mise asks only the
first question, shows the changes, and leaves no checkout behind.

A role is a [config environment](/configuration/environments.html) of the
repository, such as `mac` for `mise.mac.toml`, or a set from `[env_sets]` in its
`.miserc.toml`. If you don't select one with `-E` or `MISE_ENV`, and neither the
repository nor your own config has a default, mise offers a list. A name given
with `-E` that neither of them has is an error, so a typo can't quietly leave
out part of the setup. If `.miserc.toml` uses templates, mise
can't read it before you approve, so it doesn't check the role and says so.

The signature is what GitHub reports for the commit: whose key signed it, or
that GitHub's own key did, as for commits made on the site or through its API.
Anyone who can use the account's token can make those, so they say less about
who wrote the commit. mise doesn't check it if `url_replacements` sends GitHub's
API to another server. mise doesn't require a signature. To pin exactly
what you run, name a full commit hash after `@`.

`--yes` skips the prompts of the bootstrap itself, but not these two questions.
Without a terminal, in CI, or under an AI agent, `--review` stops before it
clones anything.

For [Git-backed conf.d folders](/bootstrap/modules.html#git-folders), mise
also asks before contacting a source, then shows its commit and signature
status and asks before loading it. The combined preview and apply use the
same exported files, even if a branch moves. These approvals cover the
selected Git folders. They do not pin remote file includes or downloads
that a task makes.

## Global configuration (`--adopt`) {#global-mise-configuration}

Use `--adopt` when the repository is your global mise config, with files such as
`config.toml`, `config.work.toml`, `conf.d/`, and `tasks/`:

```sh
mise bootstrap --adopt you/mise-config
```

`OWNER/REPO`, URLs and local paths work as [for `--from`](#a-bootstrap-project).

mise clones the repository's default branch into `$MISE_CONFIG_DIR`, normally
`~/.config/mise`, and runs bootstrap from it. The files stay in place, so every
later mise command reads them as your global config. If you set
`$MISE_GLOBAL_CONFIG_FILE`, mise clones into that file's directory and loads
that file.

To adopt another branch, such as one that holds a laptop's variant of your
config, add it after `@`, or as `?ref=` on a URL:

```sh
mise bootstrap --adopt you/mise-config@laptop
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

1. Fetches the repository's default branch, or the branch you name, into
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
