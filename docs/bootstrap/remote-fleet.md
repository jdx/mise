---
description: "Select hosts from your inventory, forward sudo credentials and roll out changes in batches with health checks."
---

# Roll out to several hosts

Start with [one host](/bootstrap/remote.html#first-run). Once that works,
[select a group](/bootstrap/remote.html#selecting-hosts) and decide how much
can run in parallel. For a service that needs to stay available, use a
[rolling apply](#rolling-apply) with a health check.

## Several hosts {#several-hosts}

By default mise bootstraps one host at a time. After a failed host, it carries
on with the rest and reports every failure at the end. The hosts are separate
machines, so a failure on one does not make the next one less safe to change,
and one unreachable host does not hold up the others. To try a change on a few
hosts first, give those hosts a tag and run `--tag canary` before `--all`.

| Option                 | Effect                                                                                            |
| ---------------------- | ------------------------------------------------------------------------------------------------- |
| `--parallel <N>`       | Run up to N hosts at the same time, in [selection order](/bootstrap/remote.html#selecting-hosts)  |
| `--max-failures <N>`   | Start no more hosts once N have failed; hosts already running finish                              |
| `--fail-fast`          | The same as `--max-failures 1`                                                                    |
| `--rolling`            | Apply in batches with health checks ([Rolling apply](/bootstrap/remote-fleet.html#rolling-apply)) |
| `--ask-sudo-password`  | Ask each host's sudo password once, up front ([Sudo](/bootstrap/remote-fleet.html#sudo))          |
| `--sudo-askpass <CMD>` | Get each host's sudo password from a local command ([Sudo](/bootstrap/remote-fleet.html#sudo))    |

```sh
mise bootstrap remote --tag ci --ask-sudo-password --parallel 4 --max-failures 2
```

With more than one host, each line a host writes starts with its name, padded
so the lines align (`mac-mini-1 | ...`). When they finish, mise prints a
summary table showing each host's result (`ok`, `failed`, `skipped` when
`--max-failures` prevented it from starting, or `unhealthy` after a
[rolling apply](/bootstrap/remote-fleet.html#rolling-apply)), duration, and `Changes`.

`Changes` reports how many resources the run set out to create, update, or
remove from the host's last-applied record (the same record
`mise bootstrap status` reads). It counts resources in the bootstrap plan, not
dotfiles, tools, or the `bootstrap` task, and shows `-` for a failed host, a
dry run, or a host whose mise writes no such record.

For a rolling apply with several batches, mise names the hosts as each batch
starts. With prefixed output or no terminal, mise reports elapsed time once
a minute while each remote bootstrap command runs. The time printed when
the command succeeds excludes setup and health checks.

With [shared progress](/tasks/running-tasks.html#shared-progress-on-unix),
you can follow each host's Brew transfers, service phases, hooks and health
check under its name. Run `mise bootstrap remote --tag canary --parallel 2`
from a terminal. While the bootstrap runs, mise asks SSH to forward
a private Unix socket for progress records. The host sends progress separately
from command output. If the server refuses forwarding or the remote mise is
too old to send records, the apply continues with host-level progress.

With `--parallel` above 1, SSH also runs with `BatchMode=yes`, so several
connections never ask for a key passphrase or a new host key on your terminal
at once: use `ssh-agent`, and connect to each host once beforehand (a run
without `--parallel` works) so its host key is known.

Prefixed output means the hosts do not get your terminal. That is the case
whenever several hosts run with `--parallel` above 1, `--ask-sudo-password` or
`--sudo-askpass`, or with nobody at the terminal. Then no prompt can appear on a
host: sudo uses the password mise collected, or fails at once, and
`--prompt-secrets` is refused. A sequential run of several hosts in a terminal
without those options gives each host the terminal in turn, as a single host
gets it, with no prefixes. Your machine's progress display stops while a host
has the terminal, so a `sudo` prompt on the host stays visible and you can answer
it. The host shows its own progress instead.

During a remote apply the live display shows occupied slots, the concurrency
limit, pending hosts and failures. For a rolling apply it also shows the
current batch. A host holds its slot through the health check.

The final summary separates changed and unchanged hosts. If a host didn't
report a change count, mise lists it separately. For more than eight hosts
the live terminal table keeps the two slowest successes and every failed,
unhealthy or skipped host. Use `--verbose` or redirect output to keep the
full table.

### Watch a fleet {#watch-a-fleet}

To check what the machines in an inventory are doing between deployments,
run this from the project that defines the hosts.

```sh
mise bootstrap status --tag mac-ci --watch
```

Each host gets one row. During a [pull run](/bootstrap/pull.html), the row
shows the current phase, waits and stalled downloads. An idle host reports
the last pull result. A host without a pull pin shows its last recorded apply
when available. To compare a host with the current configuration instead,
use `mise bootstrap remote status`.

Each poll uses noninteractive SSH and the mise already installed on each
host. It never uploads the project or installs mise. Set up SSH access first.
An inaccessible host or one with an older mise that lacks `--live` shows
`unavailable`. A request that exceeds ten seconds shows `timeout`. Up to eight hosts are
queried at once. The next poll starts two seconds after the last finishes.

For a single snapshot, omit `--watch`. Add `--json` for one JSON array per
poll, including every host even when the terminal is too short for all rows.
Check each row's `status` and `action` to find hosts that need attention.
A failed host does not make the status command itself fail.

### Sudo {#sudo}

On a host whose sudo needs a password, an attended run used to ask for it many
times: at a hook, at the files step, and again at each task command. sudo
remembers a password for one terminal session, and mise runs each hook and
task command in a session of its own, so the earlier answer does not count.

`--ask-sudo-password` asks once per host, before anything changes there:

1. Before any host starts, mise connects to each host in turn and runs
   `sudo -k -n -v`. A host whose sudo needs no password (every rule for the
   account is `NOPASSWD`, or there is no sudo at all) is not asked. On a host
   whose sudoers sets `verifypw` to `any` or `never`, this check passes when any
   one rule is `NOPASSWD`, and a sudo that needs a password then fails in the
   run.
2. For each other host, one at a time, mise asks `sudo password on <host>`,
   sends the answer over SSH to `sudo -k -S -v` on the host to check it, and
   asks again up to three times if sudo rejects it. Prompts never interleave,
   even with `--parallel`.
3. The hosts then run, in parallel if you asked for it. On each one, the
   bootstrap finds a small `sudo` wrapper first on `PATH` that adds `-A` and
   drops sudo's own `-n` (which would refuse the answer); a call that passes
   `-S` keeps answering on its own standard input. `SUDO_ASKPASS` names a
   helper that reads the password from a socket that SSH forwards back to mise
   on this machine. Every sudo of the run gets its answer there, whether a hook,
   a step, or a task command calls it.

The answers start once mise is on the host, so they cover adopting a
repository with `--adopt` and everything `mise bootstrap` runs, but not
[`bootstrap_command`](/bootstrap/remote-provisioning.html#provisioning-mise-itself), which runs earlier to put mise
there. In a run without a terminal on the host, a `bootstrap_command` that
needs sudo must be allowed without a password (`NOPASSWD`); a single attended
host still gets the terminal for it.

A host that cannot be checked, or rejects every answer, fails before anything
changes on it. It counts towards `--max-failures` at once: when the check
failures reach the limit, mise asks no further host. The hosts checked before
then still run, as they come first, and mise starts no more of them after the
first one fails. `--dry-run` changes nothing,
so it does not ask. Each host is asked separately; mise never tries one host's
password on another.

For runs without a terminal, such as a scheduled job, `--sudo-askpass <CMD>`
takes the password from a command on this machine instead of a prompt. mise runs
it with `sh -c` once for each host whose sudo needs a password, with
`MISE_REMOTE_HOST` set to the inventory name and `MISE_REMOTE_DESTINATION` to
`[user@]host`, and uses the first line it prints:

```sh
mise bootstrap remote --tag ci --yes \
  --sudo-askpass 'op read "op://ci/$MISE_REMOTE_HOST/sudo-password"'
```

Without either option, a run with no terminal still never hangs on sudo: SSH
gets `BatchMode=yes`, the host has no terminal, and sudo fails at once with
`a terminal is required` or `a password is required`. mise's own steps stop
earlier, at their `sudo -n true` check, with the command to run by hand.

#### What the password is exposed to

The password stays in mise's memory on this machine for the run (mise zeroes its
own copies when it is done), and is never put in a command line, the environment, a log, or a file on
the host. It reaches the host in two ways: once on the standard input of
`sudo -k -S -v`, and once for each sudo prompt, read from the forwarded
socket. That socket is in the host's private staging directory, so only the
account mise logs in as, and root, can connect to it, and it closes with the
run.

The trade-off: while the run lasts, any process running as that account on the
host can read the password from the socket, not only sudo. A task command or a
tool installed by the run could.

A sudo prompt on a terminal is harder to read from another process, but code
running as that account during the run can already run sudo through the same
answers, and could also replace `sudo` on `PATH` for a later interactive login.
The extra exposure is therefore the password itself, which matters when it is
shared with other hosts or services. Use a password unique to that host's
account, or `NOPASSWD` rules for the commands the bootstrap runs, if that is
not acceptable.

`--sudo-askpass` adds the command's own exposure: its output is the password, so
keep it in a password manager or a file only you can read, and never echo it.
Because the helper on the host is the staged mise (`mise ssh --sudo-askpass`),
answering sudo needs a mise of this version or newer on the host; that is the
case unless you set `remote_mise` or `bootstrap_command` to an older one.

### Rolling apply {#rolling-apply}

A bad change that reaches every host at once can take the whole fleet down.
A rolling apply changes the hosts in batches, one host at a time by default,
and runs a health check on each host after its apply. The next batch starts
only when every host of the current one applied and passed its check. When a
host fails either, the rollout stops after its batch and reports which hosts
were done, which failed, and which were never started:

```toml
[bootstrap.remote.rollout]
batch_size = 1
# on this machine: are the host's GitHub runners online again?
health_check = { local = "./scripts/runners-online.sh \"$MISE_REMOTE_HOST\"", timeout = "10m", interval = "15s" }

[bootstrap.remote.hosts.mac1]
host = "mac1.example.com"
tags = ["mac-ci"]

[bootstrap.remote.hosts.mac2]
host = "mac2.example.com"
tags = ["mac-ci"]
# on the host itself, over SSH; replaces the rollout's check for this host
health_check = { host = "launchctl print system/dev.mise.ci.actions-runner | grep -q 'state = running'" }
```

```text
rolling apply stopped after batch 1 of 2
  done: none
  failed: mac1 (health check `./scripts/runners-online.sh "$MISE_REMOTE_HOST"` did not pass within 10m00s (40 attempt(s)): exit status: 1)
  not started: mac2
```

A health check is a shell command, and exit status 0 means healthy. It runs
in one of two places:

- `local`: on this machine, with `sh -c` in the current directory (`cmd /C` on
  Windows, where the variables read as `%MISE_REMOTE_HOST%`), for a check
  that asks another service about the host, such as the GitHub API.
  `MISE_REMOTE_HOST` is the host's inventory name and `MISE_REMOTE_DESTINATION`
  its `[user@]host`.
- `host`: on the host, over SSH, with `MISE_REMOTE_HOST` set. Like the apply,
  it may prompt for a key passphrase or host key only when one host runs at a
  time in an attended run; otherwise SSH runs with `BatchMode=yes`.

mise retries a failing check every `interval` (default `10s`) until it passes
or `timeout` (default `5m`, at most 7 days) has passed, and then counts the host as
`unhealthy`, with the end of the check's output in the error. The last wait is cut
short so one more attempt starts at the deadline. That attempt, and any attempt that
starts less than a second before the deadline, still gets one second (or `timeout`, if
that is shorter), and a pass within it counts: the host can be found healthy up to a
second after `timeout`.

An attempt still running when its time is up is stopped, together with every process a
`local` check started. For a `host` check mise stops its SSH client, but SSH runs
the command without a terminal, so the command itself can keep running on the host
until it exits. Give a command that may hang its own limit there, for example
`timeout 30 ./check.sh`.

A host's own `health_check` replaces the rollout's; a host with neither only has to apply.
In a more local config file, each key of `[bootstrap.remote.rollout]` replaces
the same key of a less local one.

The table turns rolling on for every run of `mise bootstrap remote` that reads
the file. These options change one run:

| Option                               | Effect                                                                     |
| ------------------------------------ | -------------------------------------------------------------------------- |
| `--rolling`                          | Roll out even without `[bootstrap.remote.rollout]`                         |
| `--batch-size <N>`                   | Apply N hosts at the same time in each batch (implies `--rolling`)         |
| `--health-check-local <CMD>`         | Run this check on this machine for every host, replacing configured checks |
| `--health-check-host <CMD>`          | Run this check on every host, replacing configured checks                  |
| `--health-check-timeout <DURATION>`  | Retry each host's check this long                                          |
| `--health-check-interval <DURATION>` | Wait this long between attempts                                            |
| `--no-rolling`                       | Turn the rollout off; `--parallel` and `--max-failures` apply again        |

```sh
# try one host first, then the rest two at a time
mise bootstrap remote mac1 --ask-sudo-password
mise bootstrap remote --tag mac-ci --batch-size 2 --ask-sudo-password
```

`--parallel`, `--max-failures` and `--fail-fast` do not apply to a rolling
apply, which always stops at the first batch with a failure. `--dry-run`
prints the rollout order and each host's check, previews every batch, and
runs no checks, since nothing changed. With `--ask-sudo-password` or
`--sudo-askpass`, every host's sudo is checked before the first batch, and a
host that fails the check stops the rollout before anything changes.

With [`[bootstrap.remote.hooks]`](/bootstrap/remote-fleet.html#controller-hooks), a host's `post-host`
hook runs after its apply and before its health check, and an unhealthy host
counts as failed for `post-run` (`MISE_BOOTSTRAP_REMOTE_OUTCOME` is `failure`).

## Run commands on this machine around a run {#controller-hooks}

`[bootstrap.remote.hooks]` runs commands on the machine where you run
`mise bootstrap remote`, not on the hosts: once before and after the whole run,
and before and after each host. Use them to take hosts out of service while
they change and put them back afterwards. For example, to send CI jobs to
hosted runners while self-hosted Mac minis are bootstrapped:

```toml
[bootstrap.remote.hooks]
pre-run = "gh variable set MACOS_SELF_HOSTED --body false"

[bootstrap.remote.hooks.post-run]
description = "Send macOS jobs back to the self-hosted runners"
run = '''
if [ "$MISE_BOOTSTRAP_REMOTE_OUTCOME" = success ]; then
  gh variable set MACOS_SELF_HOSTED --body true
else
  echo "left MACOS_SELF_HOSTED off: $MISE_BOOTSTRAP_REMOTE_FAILED_HOSTS failed" >&2
fi
'''
```

These are not [`[bootstrap.hooks]`](/bootstrap.html#hooks), which run on each
host as part of its `mise bootstrap`.

| Phase       | Runs                                                                         | When it fails                                        |
| ----------- | ---------------------------------------------------------------------------- | ---------------------------------------------------- |
| `pre-run`   | Once, before the first host starts                                           | No host starts; `post-run` still runs                |
| `pre-host`  | Before each host's apply                                                     | That host fails without being applied                |
| `post-host` | After each host's apply, also when the apply or `pre-host` failed            | That host fails; a host that already failed stays so |
| `post-run`  | Once, after every host is done, also when hosts failed or you pressed Ctrl-C | The command fails, after reporting the hosts' errors |

A phase takes a command string, an array of commands, or a table with `run`
and an optional `description`, which mise prints in place of the command. The
commands of an array run in order, and the first that fails stops the hook.
When several config files set the same phase, the global config's commands run
first.

Each command runs in the current directory with the shell from
[`unix_default_inline_shell_args`](/configuration/settings.html#unix_default_inline_shell_args),
and gets these variables:

| Variable                              | Phases                  | Value                                             |
| ------------------------------------- | ----------------------- | ------------------------------------------------- |
| `MISE_BOOTSTRAP_REMOTE_PHASE`         | all                     | `pre-run`, `post-run`, `pre-host`, or `post-host` |
| `MISE_BOOTSTRAP_REMOTE_HOSTS`         | all                     | The selected hosts' names, separated by spaces    |
| `MISE_BOOTSTRAP_REMOTE_HOST`          | `pre-host`, `post-host` | The host's inventory name                         |
| `MISE_BOOTSTRAP_REMOTE_DESTINATION`   | `pre-host`, `post-host` | `[user@]host`                                     |
| `MISE_BOOTSTRAP_REMOTE_TAGS`          | `pre-host`, `post-host` | The host's tags, separated by spaces              |
| `MISE_BOOTSTRAP_REMOTE_OUTCOME`       | `post-host`, `post-run` | `success` or `failure`                            |
| `MISE_BOOTSTRAP_REMOTE_ERROR`         | `post-host`             | The host's error, when it failed                  |
| `MISE_BOOTSTRAP_REMOTE_FAILED_HOSTS`  | `post-run`              | The hosts that failed, separated by spaces        |
| `MISE_BOOTSTRAP_REMOTE_SKIPPED_HOSTS` | `post-run`              | The hosts that never started                      |

`post-run` reports `failure` when any host failed, `pre-run` failed, or the run
was interrupted; after an interrupt the two host lists are empty. The hooks run
only once a host is about to start: a configuration error, or every host
failing its [sudo check](/bootstrap/remote-fleet.html#sudo), ends the run before `pre-run`. A host that
fails its sudo check gets no `pre-host` or `post-host` hook, and neither does a
host that `--max-failures` kept from starting.

The per-host hooks run with the host, so with `--parallel` they run for several
hosts at once, and their output gets the host's prefix. While output is
prefixed, a hook gets no terminal input. `--dry-run` prints each hook's
commands instead of running them.

### Signals and interrupts

Ctrl-C, SIGTERM, or SIGHUP stops the run so no further host or `pre-*` hook
starts. A running hook receives the signal and gets up to 10 seconds (along
with commands it started) to finish before mise kills it, preventing overlap
with cleanup hooks.

How the signal propagates depends on whether the hook owns the terminal:

- A hook with prefixed output runs in its own process group (like tasks), so
  mise signals and waits for every command in it. When mise itself runs inside
  a mise task, the hook stays in that task's group so stopping the task stops
  the hook too.
- A hook that has the terminal stays in the terminal's process group to read
  input: Ctrl-C reaches all of its commands, while a SIGTERM or SIGHUP sent
  only to mise is forwarded to the hook's shell alone.
- Each hook receives one SIGINT per Ctrl-C, so a cleanup trap is not cut short
  by a second signal.

After the running hook exits, `post-host` hooks for hosts that started and
`post-run` still run; press Ctrl-C again to stop those too. A hook killed by
one of those signals, or exiting with 129, 130, or 143, stops the run the same
way.

These are commands from your config that run on this machine, so they follow
the same trust rules as tasks: mise reads `[bootstrap]` only from
[trusted](/cli/trust.html) config files.
[Safe mode](/security.html#safe-mode) and `MISE_NO_HOOKS=1` skip them, with a
warning, as they skip `[bootstrap.hooks]`.

Return to [remote hosts](/bootstrap/remote.html).
