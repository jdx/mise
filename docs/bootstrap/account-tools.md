---
description: "Install tools as another account, such as a CI runner's service account, with mise bootstrap."
---

# Tools for other accounts

`[tools]` installs tools for the account that runs `mise bootstrap`.
`[bootstrap.tools.<account>]` installs tools as another account on the same
machine, into that account's own mise data directory, such as a Rust toolchain
for the service account a CI runner runs as.

## Example

This installs stable Rust with rustfmt and clippy for the `mise-ci` account,
with rustup and cargo in directories outside its home:

```toml
[bootstrap.tools.mise-ci]
tools = { "rust[components=rustfmt,clippy]" = "stable" }
env = { CARGO_HOME = "/opt/mise-ci/cargo", RUSTUP_HOME = "/opt/mise-ci/rustup" }
mise = "/usr/local/libexec/mise"
```

`mise` names the mise executable the account runs; see
[Which mise the account runs](#which-mise).

mise installs as the account, so the account must be able to create or write
`CARGO_HOME` and `RUSTUP_HOME`. mise does not create those directories for it;
declare `/opt/mise-ci` in [`[bootstrap.directories]`](/bootstrap/files.html)
with `mise-ci` as its owner, or create it some other way first.

Preview it, then apply it. `files` applies `[bootstrap.directories]` before
`tools` installs; add `accounts` when bootstrap also creates the account:

```sh
mise bootstrap --only files,tools --dry-run
mise bootstrap --only files,tools
```

`mise bootstrap status` lists each tool as an `account-tool` row, with the
directory it is installed in.

Each entry works like a small `mise.toml` for that account: `tools` names the
tools and versions, as `[tools]` does, and `env` sets the environment variables
the install runs with. The account must exist when the tools step runs; declare
it in [`[bootstrap.users]`](/bootstrap/accounts.html) to create it earlier in
the same run.

## How mise runs as the account

The bootstrap user often cannot read another account's home or write its data
directory, so mise does not install these tools itself. It starts a privileged
copy of itself with sudo, as it does for
[users and groups](/bootstrap/accounts.html#before-you-apply), and that copy
runs `mise install` as the account:

- with the account's user ID, primary group, and supplementary groups;
- in a clean environment: `HOME`, `USER`, and `LOGNAME` come from the account,
  `SHELL` is `/bin/sh`, and `PATH` is the system default, so an account whose
  login shell is `/usr/bin/false` works;
- in `/` as its working directory, so it does not matter that the account cannot
  enter the directory you ran `mise bootstrap` from;
- with `--no-config`, so neither your config nor a `mise.toml` in the account's
  home changes what is installed.

### Which mise the account runs {#which-mise}

By default the account runs the same `mise` executable as you do. On macOS,
and on many Linux systems, other accounts cannot enter your home directory, so
a mise in `~/.local/bin`, where
[`mise bootstrap remote`](/bootstrap/remote.html) installs it, fails with
`account 'mise-ci' cannot run ...`.

Set `mise` to a mise the account can run, such as the root-owned copy that
[pull mode](/bootstrap/pull.html) runs:

```toml
[bootstrap.tools.mise-ci]
tools = { "rust[components=rustfmt,clippy]" = "stable" }
mise = "/usr/local/libexec/mise"
```

mise starts it only as the account, after it has switched to the account's
user and groups, so it runs with the account's privileges rather than
bootstrap's. An account with UID 0, such as `root`, therefore runs it as root.
mise refuses a setuid or setgid executable, which would not run with only the
account's privileges. It resolves links before that check and runs the resolved
file. When bootstrap runs as root, the file and every directory and link on the
way to it must be root's alone, owned by root and writable by no group or other
user, so nobody else can swap the file between the check and the run. On Linux
it also stops exec from granting privileges (`PR_SET_NO_NEW_PRIVS`), including
file capabilities. It must be an absolute path, and it must exist
on every host the configuration applies to. Alternatively, install mise where
every account can run it, such as `/usr/local/bin/mise`, and run bootstrap
with that copy.

Tools that mise installs as the account land in that account's mise data
directory, by default `~/.local/share/mise` under its home. Set `MISE_DATA_DIR`
in `env` to use another one.

## Versions and options

A version can be anything `mise install` accepts, such as `"22"`, `"stable"`,
or `"latest"`. A list installs several versions side by side. Options go in
brackets after the tool name:

```toml
[bootstrap.tools.mise-ci]
tools = { node = ["22", "24"], "rust[profile=minimal]" = "stable" }
```

mise runs `mise install` as the account with every declared tool, so only the
missing ones are installed and installed versions stay in place. Status and
`--dry-run` check each tool with `mise where` as the account. A version that resolves
to a new release, such as `"latest"`, is installed when it is not yet present;
older installs stay. Status and `--dry-run` count such a version as installed
while any release of it is, so a new release shows up only when the tools step
installs it.

## How configs combine

When several config files in one config root declare the same account, the
most local declaration is used as a whole, and an included file's declaration
sits below the file that includes it. mise does not merge `tools`, `env`,
or `mise` across files. Declarations of one account in different config roots must agree,
or mise stops with an error.

## Reference

| Field   | Default                    | Effect                                                                                                  |
| ------- | -------------------------- | ------------------------------------------------------------------------------------------------------- |
| `tools` | `{}`                       | Tools to install, keyed by tool name; each value is a version or a list of versions                     |
| `env`   | `{}`                       | Environment variables for the install, such as `CARGO_HOME`; it cannot set `HOME`, `USER`, or `LOGNAME` |
| `mise`  | the mise running bootstrap | Absolute path of the mise executable the account runs, such as `/usr/local/libexec/mise`                |

`[bootstrap.tools]` works on Linux and macOS.
