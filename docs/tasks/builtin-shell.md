---
description: "Run task scripts with mise's built-in shell, so a task written for sh works the same on Windows, macOS and Linux without bash."
socialDescription: "One task script for Windows, macOS and Linux, with no bash."
---

# Built-in shell <Badge type="warning" text="experimental" />

mise runs a task's `run` script with `sh -c` on Linux and macOS and with
`cmd /c` on Windows. A script such as `rm -rf dist && FOO=1 cargo build` works
under `sh` but not under `cmd`, so on Windows it needs Git Bash or MSYS2, and
then it depends on how that bash finds your tools.

Set `shell = "mise"` and mise runs the script itself, with the same rules and
the same commands on every platform:

```toml
[settings]
experimental = true

[tasks.build]
shell = "mise"
run = "rm -rf dist && mkdir -p dist && FOO=1 cargo build && cp target/*.wasm dist"
```

The built-in shell is [`deno_task_shell`](https://github.com/denoland/deno_task_shell),
the cross-platform shell that `deno task` runs `package.json` scripts with.
It reads a subset of POSIX `sh` and has its own `rm`, `cp`, `mkdir` and similar
commands, so these work on Windows without coreutils.

## Opting in

The built-in shell is experimental: set `experimental = true` in `[settings]`,
or `MISE_EXPERIMENTAL=1`.

- One task: `shell = "mise"` on the task.
- Every task in a project: `shell = "mise"` in
  [`[task_config]`](/tasks/task-configuration.html#task_config.shell). A
  task's own `shell` takes precedence.

  ```toml
  [task_config]
  shell = "mise"
  ```

- One run: `mise run --shell mise build`.

The value is exactly `mise`, with no arguments. A file task opts in with a
`#MISE shell="mise"` header; the built-in shell then reads the file, and the
task's arguments go to its last command. A file whose last command is a
subshell, such as `(cd sub && make)`, takes no arguments: passing it any is an
error. A file that ends with an assignment, such as `echo hi; FOO=bar`, runs the
arguments as a command with `FOO` set, as `sh` would with them appended.

On Linux and macOS an executable file task runs directly, under its shebang,
unless
[`use_file_shell_for_executable_tasks`](/configuration/settings.html#use_file_shell_for_executable_tasks)
is set, as with any other `shell`.

The `unix_default_inline_shell_args` and `windows_default_inline_shell_args`
settings do not accept `mise`: they also choose the shell for hooks,
`postinstall` and template `exec()`, which do not run under the built-in shell
yet.

## Tools and environment

A command the script starts gets the task's environment: the task's `[env]`,
its tools' `bin` directories on `PATH`, and anything the script sets with
`NAME=value` or `export`. The shell finds commands on `PATH` itself, and on
Windows it uses `PATHEXT`, so `node` finds `node.exe` or `node.cmd`. `PATH`
keeps its native form on every platform.

The script runs in a child mise process, so a task with the built-in shell
behaves like any other task: output prefixes, redactions, timeouts and Ctrl-C
work as they do with `sh -c`.

Arguments after the task name are quoted for the shell and appended to the
script, as with `sh -c`:

```shell
mise run build -- --release
```

## What it supports

- Sequences and conditions: `;`, `&&`, `||`, and `&` to run a command in the
  background.
- Pipes `|` and `|&`, and `!` to negate an exit code.
- Redirects: `>`, `>>`, `<`, `2>&1` and `&>`. `> /dev/null` also works on
  Windows.
- `NAME=value command` and `NAME=value`, `export` and `unset`.
- `$NAME`, `$?`, command substitution with `$(...)` or backticks, `~` for the
  home directory, and brace expansion such as `{a,b}`.
- Single and double quotes, and backslash escapes.
- Globs: `*`, `?`, `[...]` and `**`, expanded by the shell, also on Windows.
- Subshells: `( ... )`.
- `set -e` and `set -o pipefail`; `shopt -s nullglob`, `failglob` and
  `globstar`.
- `#` comments.

## Built-in commands

The shell runs these itself, before looking on `PATH`:

| Command              | Supports                                                |
| -------------------- | ------------------------------------------------------- |
| `cat`                | files and stdin                                         |
| `cd`                 | a directory                                             |
| `cp`                 | `-r` (copy directories)                                 |
| `echo`               | its arguments                                           |
| `exit`               | an exit code                                            |
| `export`, `unset`    | variables                                               |
| `head`               | `-n`                                                    |
| `mkdir`              | `-p`                                                    |
| `mv`                 | files and directories                                   |
| `pwd`                | the current directory                                   |
| `rm`                 | `-r`, `-f`, `-d`                                        |
| `set`, `shopt`       | the options above                                       |
| `sleep`              | seconds, with a fraction                                |
| `test`               | file and string tests (`-f`, `-d`, `-e`, `-z`, `-n`, …) |
| `true`, `false`, `:` | an exit code                                            |
| `xargs`              | `-0`, `-d` (not `-n`)                                   |

Any other command, such as `ls`, `grep`, `sed` or `touch`, is a program the
shell looks up on `PATH`. On Windows those come from Git for Windows, MSYS2 or
another coreutils if you install one, or from a mise tool.

## What it does not support

The built-in shell is a subset of `sh`. A script that uses one of these fails
with a parse error before anything runs:

- `if`, `case`, `for`, `while` and `until`.
- Here-documents (`<<EOF`).
- `$$`, `$#` and `$*`.
- More than one redirect on a command, such as `> out.txt 2> err.txt`.

These are not parse errors, but do not do what `sh` does:

- `${NAME}`, and operators such as `${NAME:-default}`, stay as literal text.
  Write `$NAME`.
- `$@` stays as literal text and `$1`, `$2`, … are empty: arguments after the
  task name are appended to the script instead.
- `$((1 + 1))` is not arithmetic; it runs `(1 + 1)` as a command.
- `name() { ...; }` does not define a function; it runs `name` as a command.
- `wait`, `read`, `source`, `trap` and `ls`, among others, are not built in:
  the shell looks for a program with that name on `PATH`.

Use [`shell`](/tasks/task-configuration.html#shell) with `bash -c`, a
[shebang](/tasks/toml-tasks.html#shell-shebang), or a
[file task](/tasks/file-tasks.html) for scripts that need these.
