---
description: "Declare project checks with actionable failures and run them with mise doctor project."
---

# Project diagnostics

`mise doctor project` runs the checks a project declares in `[doctor.checks]`
and reports every result. Use it for requirements that tool versions alone do
not cover, such as whether a compiler can find a native library or whether a
database accepts connections.

```mise-toml [mise.toml]
[doctor.checks.openssl]
description = "OpenSSL development files are discoverable"
run = "pkg-config --exists openssl"
hint = "Run `mise bootstrap packages apply` to install the declared build dependencies."
timeout = "5s"
os = ["linux", "macos"]

[doctor.checks.database]
description = "PostgreSQL accepts connections"
run = "pg_isready --quiet"
hint = "Start PostgreSQL, for example with `mise daemons start postgres`."
timeout = "5s"

[doctor.checks.signtool]
description = "The Windows SDK signing tool is installed"
run = "where signtool"
os = "windows"
```

On Linux, with PostgreSQL running and the OpenSSL headers missing:

```sh
mise doctor project
```

```text
PASS database: PostgreSQL accepts connections
FAIL openssl: OpenSSL development files are discoverable
  Command exited with exit status: 1
  hint: Run `mise bootstrap packages apply` to install the declared build dependencies.
SKIP signtool: The Windows SDK signing tool is installed
  Check does not apply to this operating system
```

Results are listed by check name. One failing check does not stop the others.
Checks never run on their own: not when you `cd` into the project and not
before tasks. Plain [`mise doctor`](/cli/doctor.html) checks mise's own
installation and does not run them.

[Try a check that fails on purpose](/learn/first-failure.html#check-the-next-missing-piece)
to see how a hint takes a teammate from a missing file to a working build.
For a compiler check in a real project, use the
[C++ and CMake recipe](/mise-cookbook/cpp.html).

## Check fields

Each `[doctor.checks.<name>]` table accepts:

| Field         | Meaning                                                                                                                                                                                                                                                                                                            |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `run`         | Required. Shell command; exit status 0 passes.                                                                                                                                                                                                                                                                     |
| `skip_if`     | Shell command that decides whether the check applies. Exit status 0 reports the check as `skipped` without running `run`. See [Skip a check that does not apply](#skip-a-check-that-does-not-apply).                                                                                                               |
| `description` | The requirement in words. Text output shows the check name when it is missing.                                                                                                                                                                                                                                     |
| `hint`        | What to do after a failure or error. mise prints it and never runs it.                                                                                                                                                                                                                                             |
| `show_output` | Set to `true` to show what `run` wrote when the check fails or errors. Off by default. See [Show the output of a check](#show-the-output-of-a-check).                                                                                                                                                              |
| `timeout`     | A duration such as `500ms` or `5s`. Applies to `run` and `skip_if` separately. Defaults to `10s`.                                                                                                                                                                                                                  |
| `dir`         | Working directory. Defaults to the [config root](/configuration.html#config-root) of the declaring file, and relative paths resolve from it; `~/` and absolute paths are used as given. In global or system config, the directory mise runs in takes the place of the config root.                                 |
| `shell`       | Program and arguments, including the command flag, such as `"bash -c"` or `"pwsh -Command"`. Defaults to [`unix_default_inline_shell_args`](/configuration/settings.html#unix_default_inline_shell_args) or [`windows_default_inline_shell_args`](/configuration/settings.html#windows_default_inline_shell_args). |
| `os`          | An OS or OS/architecture selector, or a list of them, such as `"linux/arm64"` or `["linux", "macos"]`. Omit it to run everywhere.                                                                                                                                                                                  |
| `depends`     | A check name, or a list of them, that must pass first. If one does not pass, this check does not run and is reported as `blocked`, or as `skipped` when the dependency was skipped. See [Depend on another check](#depend-on-another-check).                                                                       |

`run`, `skip_if`, `description` and `hint` are rendered as templates with the declaring
file's context, so <code v-pre>{{ vars.name }}</code>, <code v-pre>{{ env.NAME }}</code> and the other
[template](/templates.html) values work; use the `quote` filter for paths in
`run` and `skip_if`. `os` accepts the same aliases as tool filters, such as `darwin`, `win`, and
`amd64`; an empty list is rejected. `dir` can point outside the project, such as
a sibling checkout, and is not rendered as a template. A `shell` override follows
task quoting rules and honors
[`windows_powershell_no_profile`](/configuration/settings.html#windows_powershell_no_profile).

Checks follow the [config hierarchy](/configuration.html#configuration-hierarchy),
including [config environments](/configuration/environments.html). A check with
the same name in a higher-precedence file replaces the whole check, including
its hint and `dir`.

Checks run in parallel, up to [`jobs`](/configuration/settings.html#jobs) at a
time. Set `jobs = 1` to run them one at a time.

## Depend on another check

Use `depends` when a check only makes sense after another one passes. The
dependent check waits for the checks it names, so a single root cause is
reported once instead of as several failures:

```toml
[doctor.checks."examplectl:auth"]
description = "Logged in to examplectl"
run = "examplectl auth status"
hint = "examplectl auth login"

[doctor.checks."examplectl:project"]
description = "The default project is set"
depends = ["examplectl:auth"]
run = 'test -n "$(examplectl config get project)"'
hint = "examplectl config set project <name>"
```

When `examplectl:auth` fails, `examplectl:project` is `blocked`: it does not
run and its hint is not shown. A dependency that ends in `fail`, `error` or
`blocked` blocks its dependents. When no dependency blocks a check but one was
`skipped`, by `os` or [`skip_if`](#skip-a-check-that-does-not-apply), the check
is `skipped` too. A `depends` entry that names an unknown check, or a cycle
between checks, is an error and no check runs.

## Show the output of a check

The report leaves out what a check's command wrote, so a probe cannot leak a
credential into it. Set `show_output` on a check whose output says what is
wrong, such as one that goes through a list:

```toml
[doctor.checks.clones]
description = "The project's repositories are cloned"
run = """
status=0
for repo in app api; do
  test -d "repos/$repo" || { echo "missing: repos/$repo"; status=1; }
done
exit $status
"""
show_output = true
hint = "Run `mise run setup`."
```

```text
FAIL clones: The project's repositories are cloned
  Command exited with exit status: 1
  output:
    missing: repos/app
  hint: Run `mise run setup`.
```

The output is shown when the check ends in `fail`, or in `error` after the
command started, such as at its `timeout`. It is not shown for a check that
passes or is skipped, and never for `skip_if`.

- stdout comes first, then stderr. Add `2>&1` to the command to keep them in the
  order they were written.
- mise shows the last 8 KiB, in whole lines, and says so when something is
  missing. Of a command that wrote more than the [limit](#limits), it shows the
  end of what it read before it stopped the command.
- Colors and other control characters are removed, and bytes that are not UTF-8
  become `�`.
- mise hides the values it [redacts](/environments/secrets/#redaction) elsewhere and
  credentials in URLs. It cannot recognize any other secret, or one that the
  command writes in another form, such as base64. Don't set `show_output` on a
  check that prints those, above all when the report ends up in a CI log.

## Skip a check that does not apply

Use `skip_if` for a check on something optional. If the command exits with
status 0, mise reports the check as `skipped` and does not run `run`. Here
`personal_project` is an optional setting:

```toml
[doctor.checks."examplectl:project"]
description = "The default project matches personal_project"
skip_if = "jq -e '.personal_project == null' ~/.config/examplectl.json"
run = 'test "$(examplectl config get project)" = "$(jq -r .personal_project ~/.config/examplectl.json)"'
hint = "examplectl config set project <name>"

[doctor.checks."examplectl:services"]
description = "The API is enabled in personal_project"
depends = ["examplectl:project"]
run = "examplectl services list | grep -q example-api"
hint = "examplectl services enable example-api"
```

Without `personal_project`, neither check runs and `mise doctor project` exits
with status 0:

```text
SKIP examplectl:project: The default project matches personal_project
  skip_if condition met
SKIP examplectl:services: The API is enabled in personal_project
  Skipped: dependency examplectl:project was skipped
```

`skip_if` runs after the check's `depends` pass, with the same shell, directory
and environment as `run`. Any other exit status runs the check, including one
from a command that is missing or could not read its input: in the example, a
missing `examplectl.json` makes `jq` exit with status 2, so the check runs. A
`skip_if` that times out, writes too much output, fails to start or is killed by
a signal makes the check an `error`.

Templates follow the same order: `skip_if` is rendered once the `depends` pass,
and `run` only when `skip_if` does not skip the check. `run` can therefore use a
value that is missing where the check does not apply. A template that calls
`exec()` runs that command as it is rendered, outside the check's `timeout` and
output limit.

## What a check sees

A check runs with the project's environment and tool `PATH`, as
[`mise exec`](/cli/exec.html) would set them. `mise doctor project` does not
install missing tools, and it does not run task dependencies or hooks. Checks
are not sandboxed and `[env]` directives run as usual, so write checks that only
inspect state. In [safe mode](/security.html#safe-mode), checks that apply to
the current platform report `error` instead of running.

An unknown field inside a check is an error, which catches typos. An unknown
key directly under `[doctor]` produces a warning.

## Results

Each check ends with one of these statuses:

| Status    | Meaning                                                                                                                                                                                   |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pass`    | The command exited with status 0.                                                                                                                                                         |
| `fail`    | The command exited with another status. A shell that reports a missing command this way also counts as `fail`.                                                                            |
| `error`   | mise could not run or finish the check: a timeout, too much output, invalid options, a shell that failed to start, or an unavailable project environment.                                 |
| `blocked` | A check named in `depends` ended in `fail`, `error` or `blocked`, so the command was not run. `blocked` does not fail the run by itself; the `fail` or `error` dependency behind it does. |
| `skipped` | The check does not apply: its `os` selection excludes this machine, its `skip_if` command exited with status 0, or a check named in `depends` was skipped.                                |

`mise doctor project` exits with status 1 when any check fails or errors. With
no checks, or only skipped ones, it exits with status 0.

`--json` prints the whole report. `errors` lists config loading errors; when it
is not empty, `checks` is empty. Otherwise each declared check has an entry in
`checks`, and optional fields are `null` when absent:

```json
{
  "errors": [],
  "checks": [
    {
      "name": "openssl",
      "description": "OpenSSL development files are discoverable",
      "source": "/home/user/src/app/mise.toml",
      "status": "fail",
      "message": "Command exited with exit status: 1",
      "hint": "Run `mise bootstrap packages apply` to install the declared build dependencies."
    }
  ]
}
```

A failed check with [`show_output`](#show-the-output-of-a-check) that wrote something
also has `output`, a string, and `output_truncated`, which is `true` when
`output` is only the end of it. Other checks do not have these two fields.

When config loads but the tool environment cannot be prepared, each check that
applies to the machine reports `error`, and checks excluded by `os` stay
`skipped`.

## Run checks in CI

```yaml
- run: mise install
- run: mise doctor project
```

The step fails when any check fails or errors.

## Limits

mise stops a check when it reaches its `timeout` or writes more than 64 KiB of
combined stdout and stderr, and ends the processes the check started. Command
output is not part of the report unless the check sets
[`show_output`](#show-the-output-of-a-check). To see why another check failed, run its
command yourself:

```sh
mise exec -- pkg-config --exists openssl
```

Interrupting `mise doctor project` stops every running check. If a check's
template is running a command with `exec()`, mise stops the other checks and
then waits for that command to end before it exits.

A passing report says that this machine meets the declared requirements. It
does not make the environment reproducible; keep tool and application
lockfiles for that.
