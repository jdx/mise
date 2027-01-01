---
description: "Set environment variables and Path entries for every account of a Windows machine from mise.toml."
socialDescription: "Set machine-wide Windows environment variables with mise bootstrap."
---

# Windows environment variables

`[bootstrap.windows.environment]` sets environment variables for the whole
machine, and adds directories to its `Path`. Every account gets them, including
the ones that services run as. It replaces `setx /M` and the "System variables"
list in the Windows settings:

```toml
[bootstrap.windows.environment]
path = ['C:\tools\bin', '%ProgramFiles%\LLVM\bin']

[bootstrap.windows.environment.variables]
CARGO_HOME = 'W:\cargo'
RUST_BACKTRACE = 1
OLD_SETTING = false # remove it
```

For variables that only a project, its tasks, or your own shell needs, use
[`[env]`](/environments/) instead.

::: warning
Every account of the machine can read these variables. Do not put passwords or
tokens in them.
:::

## Variables {#variables}

A value is text, a whole number, or `true`. `false` removes the variable, as in
`[env]`. Windows replaces names such as `%ProgramFiles%` in a value.

Windows does not tell `cargo_home` and `CARGO_HOME` apart, so neither does mise.
When several config files set a variable, the most local one wins. mise leaves
variables that the config does not name alone, also ones you delete from the
config. To remove one, set it to `false`.

Text values are [templates](/bootstrap.html#templates).

## Path {#path}

mise adds each directory in `path` to the end of the machine's `Path`, unless it
is there already. It ignores differences in case, slashes, and a slash at the
end, and `%ProgramFiles%\LLVM\bin` is the same as `C:\Program Files\LLVM\bin`. It
never removes or reorders entries, so take one out by hand when you no longer
want it. The directories of all config files add up.

A variable that an entry names should have a value without names of its own.
Windows may not replace those in `Path`, so give `SDK` the value `C:\sdk` rather
than `%SystemDrive%\sdk` when `path` has `%SDK%\bin`.

A directory must be absolute or start with a variable, and it does not have to
exist. Give only directories that other accounts cannot write to. Otherwise they
can put a program there that an administrator later runs.

Setting `Path` under `variables` is an error, since that would replace the
entries that Windows and installers put there.

## Apply {#apply}

Changing these needs administrator rights, so run mise in a terminal opened with
"Run as administrator". Looking and `--dry-run` do not need them:

```sh
mise bootstrap status                                    # what differs
mise bootstrap --dry-run --only windows-environment      # what would change
mise bootstrap --only windows-environment                # change only this
```

A full `mise bootstrap` does this after packages and system files, and before
services.

Programs that are already running keep their old environment, and so does the
rest of the same `mise bootstrap` run. A terminal that you open from the desktop
afterwards has the new one. Over SSH, or when a service must see the change,
restart the computer if a new connection or a restart of the service is not
enough.

Other systems than Windows ignore this section with a warning, so a shared config
can have it.
