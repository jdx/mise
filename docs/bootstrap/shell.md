---
description: "Write mise activation into bash, zsh, and fish startup files, and set your login shell, as part of mise bootstrap."
socialDescription: "Write mise activation into shell startup files and set your login shell."
---

# Shell activation and login shell

`[bootstrap.mise_shell_activate]` writes mise activation into your shell
startup files, and `[bootstrap.user]` sets your login shell. `mise bootstrap`
applies both, so a new machine's shell is ready after one run.

## Activate mise in your shell

For zsh, one key is enough:

```toml
[bootstrap.mise_shell_activate]
zsh = true
```

`zsh = true` adds shims to `~/.zprofile` and activation to `~/.zshrc`. Use
`bash = true` for `~/.bash_profile` and `~/.bashrc`. For fish, use
`fish = "auto"`, which writes `~/.config/fish/config.fish`; see
[fish: activation interactively, shims otherwise](#fish-activation-interactively-shims-otherwise).
Apply the section on its own, or as part of a full run:

```sh
mise bootstrap mise-shell-activate apply
mise bootstrap
```

The blocks are the same lines [Shell setup](/shell-setup.html) shows for adding
activation by hand.

### Put mise on PATH first

The blocks call `mise` by name, so `mise` must already be on `PATH` when the
startup file runs. A package manager install, such as Homebrew, takes care of
this. For the [mise.run](/installing-mise.html) install in `~/.local/bin`, put
that directory on `PATH` before the blocks run, for example with a
[`[dotfiles]` line entry](/dotfiles/edits.html) in `~/.zshenv`, which zsh reads
first:

```toml
[dotfiles]
"~/.zshenv/local-bin" = { line = 'export PATH="$HOME/.local/bin:$PATH"' }
```

For Bash, add the same line to `~/.bash_profile` and `~/.bashrc` with
`position = "prepend"`, so it comes before the blocks. For fish, prepend a line
that adds `~/.local/bin` to `PATH` in `~/.config/fish/config.fish`.
`mise bootstrap` applies `[dotfiles]` before shell activation, so one run writes
both.

### Why login files get shims

Activation applies the environment when the activation line runs, then updates
it from hooks at each prompt and directory change. An editor or other program
reads your login profile once, when it starts, and keeps that environment, so
activation there would fix the tool versions of the directory the login shell
started in. Shims choose the version each time a tool runs, from the directory
it runs in. That is why the login files, `~/.zprofile` and `~/.bash_profile`,
get shims, while `~/.zshrc` and `~/.bashrc`, which interactive shells read, get
full activation. fish has one startup file, `config.fish`, so `fish = "auto"`
splits it: full activation in interactive shells and shims everywhere else. See
[Shims](/dev-tools/shims.html#overview) for how the two compare.

Bash login shells read `~/.bash_profile` but not `~/.bashrc`. If your
`~/.bash_profile` does not source `~/.bashrc`, an interactive login shell gets
shims but not activation.

## Choose files and modes

Each key names a shell or a startup file. A shell key is a shortcut for that
shell's default files, and a file key sets one file:

| Key            | Shell | File                         | Default mode | Block in the default mode              |
| -------------- | ----- | ---------------------------- | ------------ | -------------------------------------- |
| `bash_profile` | bash  | `~/.bash_profile`            | `shims`      | `eval "$(mise activate bash --shims)"` |
| `bashrc`       | bash  | `~/.bashrc`                  | `activate`   | `eval "$(mise activate bash)"`         |
| `zprofile`     | zsh   | `~/.zprofile`                | `shims`      | `eval "$(mise activate zsh --shims)"`  |
| `zshrc`        | zsh   | `~/.zshrc`                   | `activate`   | `eval "$(mise activate zsh)"`          |
| `zshenv`       | zsh   | `~/.zshenv`                  | `shims`      | `eval "$(mise activate zsh --shims)"`  |
| `fish`         | fish  | `~/.config/fish/config.fish` | `activate`   | `mise activate fish \| source`         |

The other mode adds or removes `--shims`. The `bash` and `zsh` shortcuts cover
the login and interactive startup files above. They never write `~/.zshenv`,
which zsh reads for every script; set `zshenv` explicitly if you want it.

Every key takes one of these values:

| Value                                | Effect                                                |
| ------------------------------------ | ----------------------------------------------------- |
| `true`                               | Enable with the default mode                          |
| `false`                              | Disable, even when a broader config enables it        |
| `"activate"` or `"shims"`            | Enable with that mode; on a shell key, for every file |
| `"auto"`                             | fish only: activation interactively, shims otherwise  |
| `{ enabled = true, mode = "shims" }` | The same settings as a table; `enabled` is required   |

For example, this puts shims in both zsh files:

```toml
[bootstrap.mise_shell_activate]
zsh = "shims"
```

Within one config file, shell keys apply before file keys, so `zsh = true` with
`zshrc = false` writes only `~/.zprofile`. Across config files, the most local
value for each file wins, so a project config can turn off one file that your
global config enables without changing the others.

These files are fixed paths in your home directory and ignore `ZDOTDIR`. If you
set `ZDOTDIR`, set `zsh = false` and add the blocks with
[`[dotfiles]` edits](/dotfiles/edits.html) on the files in that directory:

```toml
[dotfiles]
"~/.config/zsh/.zprofile/activate" = { block = 'eval "$(mise activate zsh --shims)"' }
"~/.config/zsh/.zshrc/activate" = { block = 'eval "$(mise activate zsh)"' }
```

Only bash, zsh, and fish are supported here. For PowerShell, Nushell, or another
shell, add its `mise activate` line from [Shell setup](/shell-setup.html) with a
`[dotfiles]` edit.

### fish: activation interactively, shims otherwise

fish reads `config.fish` for interactive shells and for scripts alike. To get
full activation at the prompt and shims everywhere else, use the `auto` mode,
which only fish accepts:

```toml
[bootstrap.mise_shell_activate]
fish = "auto"
```

It writes this block:

```fish
if status is-interactive
    mise activate fish | source
else
    mise activate fish --shims | source
end
```

bash and zsh already split the two cases across their login and interactive
files, so `auto` on those shells is ignored with a warning.

## Existing startup files

mise owns only the lines between its markers and leaves the rest of the file
alone. The markers are the same ones [`[dotfiles]` edits](/dotfiles/edits.html)
use:

```sh
# >>> mise:activate >>> managed by mise — do not edit between markers
eval "$(mise activate zsh)"
# <<< mise:activate <<<
```

If the file already has an `eval "$(mise activate zsh)"` line outside the
markers, delete it, or activation runs twice. After applying, open a new shell
and run `mise doctor`: editing a startup file does not change a shell that is
already running. mise edits these files only when you run `mise bootstrap` or
`mise bootstrap mise-shell-activate apply`.

mise skips its own block for a file, without a warning, when `[dotfiles]`
already covers it:

- An entry that deploys the whole file to the same path.
- An edit with the id `activate` on the same path, such as
  `"~/.zshrc/activate"`.

A file tracked with `mode = "track"` or `mode = "track-local"` still gets the
block, because tracking records the file's history without writing it. To write
a custom block, use a `[dotfiles]` edit like the `ZDOTDIR` example above.

## Preview and apply

```sh
mise bootstrap mise-shell-activate status            # show each block's state
mise bootstrap mise-shell-activate status --missing  # exit 1 if a block is missing or differs
mise bootstrap mise-shell-activate apply --dry-run   # print the edits
mise bootstrap mise-shell-activate apply --yes       # apply without a prompt
```

`mise bootstrap shell` is a shorter alias. `status --json` returns one entry per
file with `target`, `shell`, `path`, `mode`, and `state`. The state is
`missing`, `applied`, or `differs`, and a `differs` entry also has a `reason`.

## Set your login shell {#set-your-login-shell}

`[bootstrap.user]` sets the current user's login shell. This installs fish with
Homebrew and makes it the login shell on an Apple Silicon Mac:

```toml
[bootstrap.packages]
"brew:fish" = "latest"

[bootstrap.user]
login_shell = "/opt/homebrew/bin/fish"
```

`mise bootstrap` installs packages before it changes the login shell, so one run
does both. When you run `mise bootstrap user apply` on its own, install the
shell first. The value is an absolute path, such as `/bin/zsh`, or a bare shell
name, as described [below](#use-a-shell-name). mise ignores a relative path
such as `bin/zsh` with a warning.

### Use a shell name {#use-a-shell-name}

To share one config across machines that install the shell in different
places, give the executable's name instead of a path:

```toml
[bootstrap.packages]
"brew:fish" = "latest"

[bootstrap.user]
login_shell = "fish"
```

mise resolves the name when it checks or applies the setting, so after
`bootstrap.packages` has installed the shell. It searches `PATH`, never the mise
shims directory, then the usual package-manager locations in this order
(`~/.linuxbrew/bin`, `/opt/homebrew/bin`, `/usr/local/bin`,
`/home/linuxbrew/.linuxbrew/bin`, `/usr/bin`, and `/bin`), and uses the first
executable it finds. The resolved path is what goes into `/etc/shells` and
`chsh`, and what `mise bootstrap user status` shows (`resolved` in `--json`).

Shells from [package manager plugins](/bootstrap/packages/plugins.html) are
installed after the login shell step in a full `mise bootstrap` run (see the
[run order](/bootstrap.html#how-it-runs)), so a name is not found on a first
run, and an absolute path does not avoid that. Run `mise bootstrap --skip user`
first, which installs the plugin packages, then `mise bootstrap user apply`.

If no executable is found, `status` reports `not installed`, `apply` fails
without touching `/etc/shells` or the account, and `apply --dry-run` says the
path is resolved after installation.

Many systems accept only shells listed in `/etc/shells`, so mise adds the path
there when it is missing. Then, if the account's shell differs, mise changes it
with `chsh`.

`/etc/shells` is usually owned by root. When mise cannot write it directly, it
uses sudo, which can prompt for a password in an interactive terminal; otherwise
mise needs passwordless sudo, and it never elevates when
[`system_packages.sudo`](/configuration/settings.html#system_packages.sudo) is
`false`.

Your own `chsh -s /opt/homebrew/bin/fish` asks for your account password on
Linux and macOS, even when sudo needs none, and it fails in a run that has no
terminal to ask on. Root's `chsh` asks for nothing. So when mise may use sudo,
it tries root's `chsh` first:

- mise runs `sudo -n chsh -s /opt/homebrew/bin/fish <user>`. With `-n`, sudo
  never asks: it runs `chsh` or refuses. It runs it with a `NOPASSWD` rule that
  covers `chsh`, and while sudo still remembers a password you typed earlier in
  the run.
- In a run without a terminal that has a `SUDO_ASKPASS` helper, which includes
  [`--ask-sudo-password`](/bootstrap/remote-fleet.html#sudo), mise runs
  `sudo -A chsh -s /opt/homebrew/bin/fish <user>` instead and the helper
  answers.
- When sudo refuses, mise says so and runs your own
  `chsh -s /opt/homebrew/bin/fish`, which asks for your password in a terminal
  and fails without one. sudo records the refused command in its log.
- mise runs your own `chsh` without trying sudo when sudo is not installed or
  is turned off with `system_packages.sudo = false`. It does not use `doas` or
  `run0` for this step.

An error from `chsh` itself, such as a locked `/etc/passwd`, ends the step.

Root's `chsh` sets a shell that does not exist, or that the account may not
execute, with only a warning, and the account can then no longer log in. So
mise gives sudo's `chsh` only a file that your account can execute; an execute
bit for somebody else, as in mode `0641` on your own file, does not count. For
any other path it asks sudo whether sudo would run `chsh`: if so, the step
fails and the login shell stays as it is; if not, the path goes to your own
`chsh`, which refuses it. When mise itself runs as root (`sudo mise ...`), it
does not make this check.

`apply --dry-run` runs nothing, so it cannot try sudo. It asks sudo whether it
would run the command without a password
(`sudo -n -l chsh -s /opt/homebrew/bin/fish <user>`) and prints
`sudo -n chsh ...` for a yes and `chsh ...` for a no. With a `SUDO_ASKPASS`
helper and no terminal it prints `sudo -A chsh ...` and does not call the
helper. sudo's answer can differ from what a real run does:

- With a `NOPASSWD` rule for some other command, sudo can say yes and still
  need a password to run `chsh`. The real run then ends on your own `chsh`.
- With `Defaults listpw=always` in sudoers, listing needs a password, and sudo
  says no to a command that a `NOPASSWD` rule lets it run. The real run tries
  sudo first regardless, and changes the shell with it.
- A full `mise bootstrap --dry-run` on a host whose sudo needs a password shows
  plain `chsh`, where the real run's `sudo -n chsh` works because an earlier
  step asked for the sudo password.

This changes only the account's login shell. It does not affect the shell you
are in, so `mise bootstrap` ends with a follow-up reminding you to start a new
login session. It also does not set up [activation](#activate-mise-in-your-shell)
in the new shell.

`login_shell` is a template, so it can use `[vars]` and the other
[template variables](/templates.html), such as
<code v-pre>login_shell = "{{ vars.brew_prefix }}/bin/zsh"</code>. mise renders it without
`exec()`.

A project config can override a global `login_shell`; the most local value
wins. mise changes the login shell only when you run `mise bootstrap` or
`mise bootstrap user apply`. When mise itself runs under `sudo`, it checks and
changes the shell of `SUDO_USER` rather than root, while a plain root session,
such as a container, changes root's shell. On Windows, or where `chsh` is
missing, mise skips the setting and `status` reports it as skipped. Android
works [differently](#login-shell-in-termux).

```sh
mise bootstrap user status            # show the login shell state
mise bootstrap user status --missing  # exit 1 if the shell differs or is not listed
mise bootstrap user apply --dry-run   # print the commands instead
mise bootstrap user apply --yes       # apply without a prompt
```

### Termux on Android {#login-shell-in-termux}

Termux starts the shell that `~/.termux/shell` links to, so in Termux mise reads
and updates that link instead. It needs no sudo, `chsh`, or `/etc/shells` there.
The shell can be one from Termux or one that mise installed:

```toml
[bootstrap.packages]
"apt:fish" = "latest"

[bootstrap.user]
login_shell = "fish"
```

```console
$ mise bootstrap user apply --dry-run
ln -sfn /data/data/com.termux/files/usr/bin/fish /data/data/com.termux/files/home/.termux/shell
```

- mise searches `PATH` for a shell name, and then `$PREFIX/bin`.
- `status` shows the shell that a new session starts. Without a link, or with a
  link that Termux passes over, such as one to a shell that is gone, that is
  Termux's default: bash if it is installed, otherwise sh.
- `apply` fails and leaves the link as it is when the new shell is not a file
  that you can execute. `mise bootstrap` installs [`[tools]`](/dev-tools/) after
  it sets the login shell, so for a shell from there, run
  `mise bootstrap --skip user` first, then `mise bootstrap user apply`.
- If `~/.termux/shell` is a file or a directory instead of a link, `apply` fails
  and does not replace it. Move it away first.
- `shell_listed` in `status --json` is `null`.

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where these parts fall in the
  run order.
- [Shell setup](/shell-setup.html) for activating mise by hand and for shell
  completions.
- [Edit part of a file](/dotfiles/edits.html) for custom blocks and lines.
