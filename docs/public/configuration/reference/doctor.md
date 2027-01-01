# `doctor` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

Project diagnostic checks, run explicitly with mise doctor project.

- `doctor.checks` (`table`): Checks run by mise doctor project, keyed by check name.
- `doctor.checks.<key>` (`table`): A check: a command that passes when it exits zero.
- `doctor.checks.<key>.run` (`string`): Diagnostic command. Exit zero to pass; other exit codes fail.
- `doctor.checks.<key>.skip_if` (`string`): Shell command that decides whether the check applies: if it exits 0, the check is reported as skipped and run does not run; any other exit status runs it.
- `doctor.checks.<key>.description` (`string`): Human-readable requirement checked by the command.
- `doctor.checks.<key>.hint` (`string`): Remediation guidance displayed on failure; never executed.
- `doctor.checks.<key>.show_output` (`boolean`): Show what run wrote to stdout and stderr when the check fails or errors. Off by default, because the output can contain credentials: mise hides only the values and URL credentials that it redacts elsewhere. Default: `false`.
- `doctor.checks.<key>.timeout` (`string`): Positive timeout for run, and separately for skip_if, such as 5s. Defaults to 10s.
- `doctor.checks.<key>.dir` (`string`): Working directory. Relative paths resolve from the declaring config's root (the invocation directory for global and system config); a leading ~/ and absolute paths are used as given.
- `doctor.checks.<key>.shell` (`string`): Shell command, including the command flag, as in tasks.
- `doctor.checks.<key>.os` (`string | string[]`): OS or OS/arch selectors; omit to run everywhere.
- `doctor.checks.<key>.depends` (`string | string[]`): Names of checks that must pass first. If one fails, errors or is blocked, this check is reported as blocked; if one is skipped, this check is skipped too. Its commands do not run in either case.

## Examples

### `doctor`

```toml
[doctor.checks.openssl]
description = "OpenSSL development files are discoverable"
run = "pkg-config --exists openssl"
hint = "Run `mise bootstrap packages apply` to install the build dependencies."
```

### `doctor.checks.<key>`

```toml
[doctor.checks.database]
description = "PostgreSQL accepts connections"
run = "pg_isready --quiet"
hint = "Start it with `mise daemons start postgres`."
timeout = "5s"
os = ["linux", "macos"]

[doctor.checks.migrations]
description = "Database migrations are applied"
depends = ["database"]
run = "bin/migrate --check"
show_output = true    # list the missing migrations in the report
```
