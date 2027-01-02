---
description: "Configure tools, environment variables, and tasks in mise.toml, and control where mise finds and writes config files."
socialDescription: "Configure tools, environment variables, and tasks in mise.toml, and where mise finds config files."
---

# mise.toml {#mise-toml-reference}

When a project's behavior surprises you, follow one value through these steps.

1. **Which files load?** Run `mise config` in the directory where the command
   runs. Check [the search order](#configuration-hierarchy) for parent and local files.
2. **Which value wins?** Look up [how that section merges](#merge-behavior-by-section).
   For a tool, `mise ls --current` shows the request and its source.
3. **Where will my change go?** Preview `mise use --dry-run node@24` and
   check [the write target](#target-file-for-write-operations) before editing.

Here is a complete project file with one tool, variable and task.

```mise-toml [mise.toml]
[tools]
node = "24"

[env]
NODE_ENV = "development"

[tasks.hello]
run = "node --eval 'console.log(process.env.NODE_ENV)'"
```

Run `mise run hello` to install Node.js if it is missing and print `development`.
Run [`mise config`](/cli/config.html) to list the config files mise loaded, and
`mise ls --current` to see the selected tool versions.

| Configure                                       | Reference                                                      |
| ----------------------------------------------- | -------------------------------------------------------------- |
| Tool versions and installation options          | [Dev tools](/dev-tools/)                                       |
| Environment variables passed to commands        | [Environment variables](/environments/)                        |
| Values reused inside templates                  | [Config variables](/configuration/vars.html)                   |
| Development, test, and production overlays      | [Config environments](/configuration/environments.html)        |
| Commands and their dependencies                 | [Tasks](/tasks/)                                               |
| Commands run on `cd`, on install, or on changes | [Hooks](/hooks.html)                                           |
| Checks that a machine can build the project     | [Project diagnostics](/configuration/project-diagnostics.html) |
| Long-running services                           | [Daemons](/daemons.html)                                       |
| mise's own behavior                             | [Settings](/configuration/settings.html)                       |

[Top-level keys](#top-level-keys) lists every section a `mise.toml` can contain.

## How config files combine {#configuration-hierarchy}

mise loads config in this order, and a later file overrides an earlier one:

1. System config in `/etc/mise`.
2. Global config in `~/.config/mise`.
3. Config files in every directory from the filesystem root down to the current
   directory. The search starts below the nearest
   [`ceiling_paths`](/configuration/settings.html#ceiling_paths) directory when
   one is set; files in the ceiling directory itself are not loaded.
4. [Global override files](#override-file) (`config.override.toml`), which beat
   everything above, including `mise.local.toml`.

So a file in a deeper directory overrides one in a parent directory. In each
directory, mise reads the files in [Config file locations](#mise-toml), and
that table's order decides which one wins. Selecting a
[config environment](/configuration/environments.html) adds environment files
at each level of this search. An environment file in a parent directory does not
override an ordinary file in a child directory.

```text
/
├── etc/mise/                         # system config (lowest precedence)
│   ├── conf.d/*.toml
│   ├── config.toml
│   └── config.<env>.toml
└── home/user/
    ├── .config/mise/                 # global config
    │   ├── config.override.toml          # beats all project config
    │   ├── config.<env>.override.toml
    │   ├── conf.d/*.toml
    │   ├── config.toml
    │   ├── config.<env>.toml
    │   ├── config.local.toml
    │   └── config.<env>.local.toml
    └── work/
        ├── mise.toml                 # shared by every project in work/
        └── myproject/
            ├── mise.toml             # project config
            ├── mise.<env>.toml       # environment config
            ├── mise.local.toml       # personal overrides, not committed
            ├── mise.<env>.local.toml
            └── backend/
                └── mise.toml         # nearest file (highest precedence)
```

Values merge rather than replace whole files. With these three files, mise uses
the `node` request from `mise.local.toml` and the `python` request from the
global config when you work in `~/src/app`:

::: code-group

```toml [~/.config/mise/config.toml]
[tools]
node = "22"
python = "3.13"
```

```toml [~/src/app/mise.toml]
[tools]
node = "24"
```

```toml [~/src/app/mise.local.toml]
[tools]
node = "25"
```

:::

These are version requests, which mise then resolves to concrete versions.

### How each section merges {#merge-behavior-by-section}

| Section              | How files combine                                                                                                                                                                                                                                     |
| -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `[tools]`            | Per tool. The nearest file's entry replaces that tool's whole entry, including its options. Other tools are inherited.                                                                                                                                |
| `[env]`              | Per variable; the nearest file wins. See [Environment variables](/environments/).                                                                                                                                                                     |
| `[vars]`             | Per variable; the nearest file wins.                                                                                                                                                                                                                  |
| `[settings]`         | Per setting.                                                                                                                                                                                                                                          |
| `[tasks]`            | Per task name. A task from a nearer directory replaces the parent's task. Within one directory, a block without `run`, `run_windows`, or `file` adds metadata instead. See [which definition wins](/tasks/task-discovery.html#which-definition-wins). |
| `[tool_config]`      | Not merged. It applies only to tools declared in the same [config root](#config-root).                                                                                                                                                                |
| `[completions]`      | Per command; the nearest file wins.                                                                                                                                                                                                                   |
| `[secrets.*]`        | Per field; the nearest project file wins. Ignored in global config.                                                                                                                                                                                   |
| `[daemons]`          | Per daemon. The nearest declaration replaces the whole daemon.                                                                                                                                                                                        |
| `[daemons_settings]` | Per key, and inherited by child projects. Ignored in global and system config.                                                                                                                                                                        |

## Config file locations {#mise-toml}

These are the file names mise looks for in each directory it searches, from the
filesystem root down to the current directory. Within one directory, a file
higher in the table overrides one lower down. System and global config use the
names in [Global and system config](#global-config).

| File                              | Use                                                                                    |
| --------------------------------- | -------------------------------------------------------------------------------------- |
| `mise.local.toml`                 | Personal overrides. Keep it out of version control.                                    |
| `mise.toml`                       | Shared project config                                                                  |
| `mise/config.toml`                | Project config in a `mise/` directory                                                  |
| `mise/conf.d/*/mise.toml`         | Folder fragments in `mise/`; see [conf.d folders](#conf-d-folders)                     |
| `mise/conf.d/*.toml`              | Config fragments, loaded in alphabetical order; see [conf.d](#conf-d)                  |
| `.mise/config.toml`               | Project config in a hidden `.mise/` directory                                          |
| `.mise/conf.d/*/mise.toml`        | Folder fragments in `.mise/`                                                           |
| `.mise/conf.d/*.toml`             | Fragments in `.mise/`                                                                  |
| `.config/mise.toml`               | Project config under `.config/`                                                        |
| `.config/mise/mise.toml`          | Project config in `.config/mise/`                                                      |
| `.config/mise/config.toml`        | Project config in `.config/mise/`                                                      |
| `.config/mise/conf.d/*/mise.toml` | Folder fragments in `.config/mise/`                                                    |
| `.config/mise/conf.d/*.toml`      | Fragments in `.config/mise/`                                                           |
| `.tool-versions`                  | Tool versions in the [`.tool-versions` format](/dev-tools/versions.html#tool-versions) |

- `mise.toml` and `mise.local.toml` also work as dotfiles. `.mise.toml`
  overrides `mise.toml`, and `.mise.local.toml` overrides `mise.local.toml`.
- Each `config.toml` can have a `config.local.toml` beside it, such as
  `.config/mise/config.local.toml`, and each other `mise.toml` can have a
  `mise.local.toml`, such as `.config/mise.local.toml`. Every local file
  overrides every shared file in the same directory.
- Environment files such as `mise.production.toml` override the shared files
  when their environment is selected, and the local files override them in
  turn. Environment local files such as `mise.production.local.toml` override
  all of these. With several environments selected, a later environment's file
  overrides an earlier one's of the same kind. See
  [Config environments](/configuration/environments.html#file-names-and-precedence).
- The [`override_config_filenames`](/configuration/settings.html#override_config_filenames)
  setting replaces the TOML names in this list with your own (environment files
  still load), and
  [`override_tool_versions_filenames`](/configuration/settings.html#override_tool_versions_filenames)
  replaces `.tool-versions`.
  [`default_config_filename`](/configuration/settings.html#default_config_filename)
  changes the name mise creates.

`mise config` lists the files mise loaded, lowest precedence first: later files
override earlier ones.

## Split config with conf.d {#conf-d}

Put `*.toml` files in a `conf.d` directory to split config by topic. mise loads
them in alphabetical order, before the directory's own `config.toml`, so
`config.toml` overrides its fragments. This works in `mise/conf.d`,
`.mise/conf.d`, and `.config/mise/conf.d` in a project, and in the global
(`~/.config/mise/conf.d`) and system (`/etc/mise/conf.d`) directories. Files
whose names start with `.` are skipped.

Dots in fragment names, such as `node.tools.toml`, are deprecated; rename the
file to `node-tools.toml`. See
[conf.d environments](/configuration/environments.html#conf-d-environments).

### conf.d folders {#conf-d-folders}

A folder inside a `conf.d` directory is a fragment that keeps its config next to
the files it uses:

```text
~/.config/mise/conf.d/
├── git.toml                  # single-file fragment
└── git-tools/                # folder fragment
    ├── mise.toml             # always loaded
    ├── mise.local.toml       # always loaded, usually gitignored
    ├── mise.linux.toml       # loaded when the linux environment is active
    ├── mise.linux.local.toml
    └── gitconfig
```

The folder is the [config root](#config-root) for its files. Relative paths,
such as a [dotfile](/dotfiles.html) source of `"gitconfig"`, resolve inside the
folder, <code v-pre>{{ config_root }}</code> is the folder's path, and tasks
defined in the folder run there by default. The folder can be a symlink, so a
dotfiles checkout can keep its own layout:

```sh
ln -s ~/src/dotfiles/git ~/.config/mise/conf.d/git-tools
```

mise reads only `mise.toml`, `mise.local.toml`, `mise.<env>.toml`, and
`mise.<env>.local.toml` from a folder, and does not search folders recursively.
Folders whose names start with `.` are ignored. `mise.<env>.toml` files load for
explicit [config environments](/configuration/environments.html) and
[platform environments](/configuration/environments.html#platform-environments),
and are not affected by the `env_conf_d` migration.

Folder fragments load after single-file fragments in the same `conf.d`
directory, in alphabetical order by folder name, and before the directory's own
config such as `config.toml`. Their environment files take the same place as
`conf.d/<name>.<env>.toml` and `conf.d/<name>.<env>.local.toml` would. A
folder's `mise.local.toml` loads just before the directory's own
`config.local.toml`: it overrides the `.<env>.toml` files in the folder and the
directory, but not their `.<env>.local.toml` files, following the
[environment file order](/configuration/environments.html#file-names-and-precedence).
With [`env_conf_d`](/configuration/environments.html#conf-d-environments) on,
single-file `conf.d/<name>.local.toml` fragments load in the same place, before
the folders' `mise.local.toml` files.
Tools declared in a project folder fragment share the project's lockfile.

To install a folder from a separate repository, see
[Load folders from Git](/bootstrap/modules.html#git-folders).

For tasks, a folder is its own root. Its `[task_config]` applies only to the
tasks it defines, and `task_config.includes = ["tasks"]` loads file tasks from
the folder's `tasks/` directory without replacing the default task directories
of the surrounding config, such as `~/.config/mise/tasks`. `[task_config]`
values that the surrounding config sets with `cascade = true` still apply,
except `includes`. When a folder and other config define a task with the same
name, the task from the higher-precedence file wins, and a task found only in a
default task directory, such as `.mise/tasks`, loses to one a config file
defines. See [Task discovery and precedence](/tasks/task-discovery.html).

## Global and system config {#global-config}

Global config applies in every directory. It lives in `~/.config/mise`
([`MISE_CONFIG_DIR`](/directories.html#config-mise)), normally in `config.toml`.
The directory can also hold `mise.toml`, `conf.d/` fragments, `config.local.toml`
for machine-specific values, and environment files such as `config.work.toml`.
`mise use --global` and `mise settings` write to it.

```toml [~/.config/mise/config.toml]
[tools]
node = "lts"
python = ["3.14", "3.13"]

[settings]
idiomatic_version_file_enable_tools = ["node"]
trusted_config_paths = ["~/work"]

[settings.status]
show_env = false
show_tools = false
```

Global config differs from project config in a few ways:

- Its [config root](#config-root) is your home directory, or
  [`global_config_root`](/configuration/settings.html#global_config_root).
- `[secrets.*]` and `[daemons_settings]` are ignored there, and
  `[daemon_providers]` is allowed only there.
- [`global_config_file`](/configuration/settings.html#global_config_file)
  (`MISE_GLOBAL_CONFIG_FILE`) replaces all of these files with one file. mise
  loads no `MISE_ENV` variants (such as `mise.ci.toml`) or `.local` files beside
  it as global config, so point it at the variant file itself to use one. Those
  files can still load as project config when the file sits in a directory a
  project walks up through. The setting also turns off the
  [override files](#override-file). It does not hide
  `~/.config/mise/config.toml` from projects under your home directory, which
  still load it as a project config; add `~/.config/mise/config.toml` to
  [`ignored_config_paths`](/configuration/settings.html#ignored_config_paths)
  to skip it.

System config applies to every user on the machine and has the lowest
precedence. It lives in `/etc/mise`
([`MISE_SYSTEM_CONFIG_DIR`](/directories.html#system-config)) and accepts the
same file names as the global directory, such as `/etc/mise/config.toml`.
[`system_config_file`](/configuration/settings.html#system_config_file)
(`MISE_SYSTEM_CONFIG_FILE`) replaces them with a single file. As with
`MISE_GLOBAL_CONFIG_FILE`, mise loads no `MISE_ENV` variants (such as
`mise.ci.toml`) or `.local` files beside it as system config.

## Global override files {#override-file}

Global config normally loses to project config, so a project's `mise.toml` can
replace your `node` version or an environment variable you set globally. When
you want your own value to win in every project, put it in
`config.override.toml` next to your global `config.toml`:

```toml [~/.config/mise/config.override.toml]
[env]
AWS_PROFILE = "personal"

[tools]
node = "24"

[settings]
jobs = 8

[tasks.lint]
run = "my-lint --strict"
```

With that file, `AWS_PROFILE`, the `node` request, `jobs`, and the `lint` task
come from it even when a project's `mise.toml` or `mise.local.toml` sets the
same thing. Values the override file does not mention still come from the
project and from your other global config.

The override tier works for every section that global config accepts: `[env]`,
`[vars]`, `[tools]`, `[tasks]`, `[settings]`, hooks, and the rest. Each section
merges as described in [How each section merges](#merge-behavior-by-section);
the override files are the highest-precedence files in that merge. The
override file is global config, so it is [trusted](/cli/trust.html) by path and
is subject to the same restrictions as other global config.

### Which files count

mise reads these files from `~/.config/mise`
([`MISE_CONFIG_DIR`](/directories.html#config-mise)), lowest precedence first:

| File                         | Loaded                                                                                                                                   |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `config.override.toml`       | Always.                                                                                                                                  |
| `config.<env>.override.toml` | When `<env>` is in `MISE_ENV` (or `-E`), or is an active [platform environment](/configuration/environments.html#platform-environments). |

The environment-specific file beats the base override file. With several
environments, such as `MISE_ENV=dev,test`, a later environment beats an earlier
one, the same as for other [config environments](/configuration/environments.html).
The whole override tier ranks above all project config, including project
`mise.<env>.toml` and `mise.local.toml` files.

The name is `config.override.toml`, not `override.toml`. It is unrelated to
[`MISE_OVERRIDE_CONFIG_FILENAMES`](/configuration/settings.html#override_config_filenames),
which only renames the files mise looks for in each directory.

[`MISE_GLOBAL_CONFIG_FILE`](/configuration/settings.html#global_config_file)
means "this is the only global config", so when it is set mise does not load any
override file.

### Seeing and editing the override tier

[`mise config ls`](/cli/config/ls.html) marks override files with `override` in a
`Tier` column, and `mise config ls --json` adds `"override": true`, so you can
see what outranks the project. [`mise doctor`](/cli/doctor.html) labels them in
its `config_files` list.

The override file is never a default write target. `mise use`, `mise set`,
`mise settings set`, `mise trust`, and the other commands in
[Which file mise writes to](#target-file-for-write-operations) write to the
files described there. To write to it, pass `--override`, which conflicts with
`--global` and `--path`:

```sh
mise set --override AWS_PROFILE=personal   # config.override.toml
mise use --override node@24
mise settings set --override jobs 8
mise set --override --env work TOKEN=x     # config.work.override.toml
```

`--override` is available on `mise use`, `mise unuse`, `mise set`,
`mise unset`, `mise settings set|add|unset`, and `mise config get|set`.

### Lockfiles

A tool declared in an override file shadows the same tool in the project, and it
is resolved on its own: mise does not look it up in the project's `mise.lock`,
and [`--locked`](/cli/install.html) does not require the project lock to pin it.
Its lock entries live in the global `mise.lock` next to your global config. Every
other tool is still checked against its lockfile in locked mode.

## Which file mise writes to {#target-file-for-write-operations}

When [`mise use`](/cli/use.html), [`mise set`](/cli/set.html),
[`mise unset`](/cli/unset.html), `mise settings --local`, and
[`mise tasks add`](/cli/tasks/add.html) change project config, they write to the
lowest-precedence file in the nearest directory that has config. Shared config
is updated by default, and personal and environment files change only when you
ask for them:

```sh
# In a directory with mise.toml and mise.local.toml:
mise use node@24                # writes mise.toml
mise set NODE_ENV=production    # writes mise.toml
mise use --env local node@25    # writes mise.local.toml
mise use --env staging node@24  # writes mise.staging.toml
```

For example, suppose `mise.toml` requests Node 20 and `mise.local.toml`
requests Node 22. After `mise use node@24`, the shared file requests 24.
Your local file still requests 22, so `mise ls --current node` can still
show 22. Compare the source column with `git diff -- mise.toml`. A teammate
without your local override gets the shared request.

When the directory has only `mise.local.toml`, writes go to `mise.local.toml`.
From a subdirectory without config, writes go to the parent directory's file.
When no directory has a config file, mise creates `mise.toml` in the current
directory; in your home directory, it writes the global config instead. Use
`--global` to write the global config, or `--path` to choose a file.

Other commands choose differently:

- [`mise config get`](/cli/config/get.html),
  [`mise config set`](/cli/config/set.html) and
  [`mise config unset`](/cli/config/unset.html) use the highest-precedence loaded
  TOML file, which can be `mise.local.toml`. They skip the
  [override files](#override-file) unless you pass `--override`. Use `--file`
  to choose another project file.
- [`mise tasks set`](/cli/tasks/set.html) and [`mise tasks rm`](/cli/tasks/rm.html)
  use the one loaded config file that defines the task, and stop when several
  do. Use `--env`, `--global` or `--path` to choose one.
- [`mise unuse`](/cli/unuse.html) uses the first loaded config that declares a
  requested tool, other than an [override file](#override-file). A
  version-qualified argument matches the configured request literally:
  `node@20` matches `node = "20"`, not `node = "20.0.0"`. Use `--path` to
  choose the file.

### Send global writes to separate files {#global-section-write-targets}

To keep global tools, bootstrap packages, and dotfiles in separate files, set a
target for each in [`write_targets`](/configuration/settings.html#write_targets):

```toml [~/.config/mise/config.toml]
[settings.write_targets]
tools = "~/.config/mise/conf.d/10-tools.toml"
packages = "~/.config/mise/conf.d/20-packages.toml"
dotfiles = "~/.config/mise/conf.d/30-dotfiles.toml"
```

New declarations from `mise use --global`,
`mise bootstrap packages use --global`,
`mise bootstrap packages import --global`, `mise dotfiles add` (which
writes global config by default), and `mise dotfiles track` then go to those
files. A target must point to
a file mise loads from the global config directory: `config.toml`, `mise.toml`,
or a `conf.d` fragment. A path such as `~/.config/mise/tools.toml` is not
loaded, so mise rejects it.

A target can be absolute, start with `~/`, or be relative to the
[`config_root`](/configuration.html#config-root) of the config file that sets
it, as with other path settings. For a global file that is your home directory,
so use a [template](/templates.html) to stay independent of where the config
directory lives. <code v-pre>{{ config_source | dirname }}</code> is the
directory of the file that sets the target:

```toml [~/.config/mise/conf.d/settings.toml]
[settings.write_targets]
tools = "{{ config_source | dirname }}/tools.toml" # ~/.config/mise/conf.d/tools.toml
```

Only new entries move. An existing tool, package, or dotfile stays in the file
that declares it, and when one command updates entries found in more than one
global file, mise stops and asks for `--path`. `--path` always wins, and project
writes such as `mise use --env staging` are not affected. Unset targets use the
normal global config file.

## .miserc.toml {#miserc}

`.miserc.toml` holds settings mise needs before it looks for config files, such
as which [config environments](/configuration/environments.html) to load. mise
reads it before any `mise.toml`, so setting these values under `[settings]` in
`mise.toml` has no effect on config discovery.

```toml [.miserc.toml]
env = ["development"]
```

It accepts only these keys:
[`env`](/configuration/settings.html#env),
[`auto_env`](/configuration/settings.html#auto_env),
[`env_conf_d`](/configuration/settings.html#env_conf_d),
[`env_sets`](/configuration/settings.html#env_sets),
[`ceiling_paths`](/configuration/settings.html#ceiling_paths),
[`ignored_config_paths`](/configuration/settings.html#ignored_config_paths),
[`override_config_filenames`](/configuration/settings.html#override_config_filenames),
and
[`override_tool_versions_filenames`](/configuration/settings.html#override_tool_versions_filenames).
Its JSON schema is
[schema/miserc.json](https://github.com/jdx/mise/blob/main/schema/miserc.json).
Relative paths in `ignored_config_paths` resolve from the directory that holds
the `.miserc.toml` file.

`env` holds names, so mise ignores one that contains a path separator. It also
ignores an override filename that is absolute or contains `..`: both only select
files in the directories mise already searches. An override filename from a file
found from the current directory must also be a file name without a directory,
ending in `.toml` for `override_config_filenames` or `tool-versions` for
`override_tool_versions_filenames`; set any other name in
`~/.config/mise/miserc.toml`.

A `.miserc.toml` found from the current directory loads without trust, and on
every command mise looks for the files of each selected environment and for each
override filename in every directory it searches. mise therefore uses only the
first 64 entries of such a file's `env` and of each of its override filename
lists, and the `env_sets` of all such files may name 64 environments between
them: a set that would go past that is ignored. mise warns about what it leaves
out. The global and system files, `MISE_ENV` and `-E` are not limited.

### Where mise looks for .miserc.toml {#miserc-locations}

From highest to lowest precedence:

1. The current directory, then each parent: `.miserc.local.toml`,
   `.miserc.toml`, then `.config/miserc.toml`. The search ends after your home
   directory, or at the filesystem root when you are outside it, and stops
   before any directory listed in the `MISE_CEILING_PATHS` environment
   variable, which is not searched. In the home directory and at the root, only
   `.miserc.local.toml` and `.miserc.toml` are read.
2. `~/.config/mise/miserc.local.toml`, then `~/.config/mise/miserc.toml`, read
   from any directory.
3. `/etc/mise/miserc.toml`.

With `-C`/`--cd` or `MISE_CD`, the directory they name counts as the current
directory here, so `mise -C app run build` reads the same files as `mise run
build` inside `app`.

A file overrides only the keys it sets; the others keep their inherited values.
`env` replaces the inherited list, and `env = []` clears it, with one exception:
a file found from the current directory cannot drop an environment that
`~/.config/mise/miserc.local.toml`, `~/.config/mise/miserc.toml` or
`/etc/mise/miserc.toml` selects. Those names stay in the list in their own
order, ahead of the project's own, so a project cannot turn off a baseline such as
`paranoid = true` that you load from a global environment. A project's
`env_conf_d` likewise applies only to project directories: fragments in
`~/.config/mise/conf.d` and `/etc/mise/conf.d` follow the global and system
files. The `-E` flag and environment variables such as `MISE_ENV` and
`MISE_ENV_CONF_D` override every `.miserc.toml` file.

The environments a file found from the current directory selects, through
`env`, `env_sets` or `auto_env`, load the matching files in `~/.config/mise`
and `/etc/mise` too, such as `config.ci.toml`, as well as the project's own. A
project can turn `auto_env` on, but cannot turn off an `auto_env = true` set in
the global or system `miserc.toml`.

`ignored_config_paths` is the other exception. A file found from the current
directory adds its entries to the list it inherits, from the global and system
files and from the files in parent directories, and cannot remove one, so a
checkout under an ignored path cannot un-ignore itself with
`ignored_config_paths = []`. The global and system files still replace each
other's list, and `MISE_IGNORED_CONFIG_PATHS` replaces them all.

Environment names in a file found from the current directory, in `env` and in
`env_sets`, may use only letters, digits, `_`, `-` and `.`, and start with a
letter or digit. mise ignores any other name with a warning, since the names
reach every config's templates as `mise_env`. Select such an environment with
`-E`, `MISE_ENV` or `~/.config/mise/miserc.toml`.

### Personal and machine-wide choices

Use `.miserc.local.toml` for a choice that belongs to your checkout rather than
the whole project:

```toml [.miserc.local.toml]
env = ["native"]
```

Commands such as `mise install` and `mise run dev` then load `mise.native.toml`.
Add `.miserc.local.toml` to your global Git ignore file (`core.excludesFile`) so
it stays untracked in every repository, and create it separately in each
worktree.

To choose for the whole machine without editing a shared global
`miserc.toml`, use `miserc.local.toml` in `~/.config/mise`:

```toml [~/.config/mise/miserc.local.toml]
env = ["work"]
```

Project `.miserc.toml` and `.miserc.local.toml` files can add environments to
it but cannot remove `work`. Use `-E` or `MISE_ENV` to replace it for one
command.

### Templates in .miserc.toml

Values in `.miserc.toml` can use [Tera templates](/templates.html) with a
limited context, such as <code v-pre>ceiling_paths = ["{{ env.HOME }}"]</code>.
See [templates in .miserc.toml](/templates.html#miserc-template-support) for
what is available. If a template fails to render, mise uses the file's raw
content without printing a warning.

## config_root {#config-root}

`config_root` is the directory a config file's relative paths resolve against,
and the value of <code v-pre>{{ config_root }}</code> in its templates. For
project config it is the project directory, even when the file is
`.config/mise.toml`, `.config/mise/config.toml`, `.mise/config.toml`,
`mise/config.toml`, or a `conf.d/*.toml` fragment, and even when you run mise
from a subdirectory. Tasks defined in the file run there by default. The
exceptions are `.config/mise/mise.toml` and `.config/mise/mise.local.toml`,
whose root is `.config/mise/` itself.

| Config file                                  | `config_root`                |
| -------------------------------------------- | ---------------------------- |
| `~/src/app/mise.toml`                        | `~/src/app`                  |
| `~/src/app/.config/mise.toml`                | `~/src/app`                  |
| `~/src/app/.config/mise/config.toml`         | `~/src/app`                  |
| `~/src/app/.config/mise/conf.d/tools.toml`   | `~/src/app`                  |
| `~/src/app/.mise/config.toml`                | `~/src/app`                  |
| `~/src/app/mise/conf.d/node/mise.toml`       | `~/src/app/mise/conf.d/node` |
| `~/.config/mise/config.toml` (global config) | `~`                          |

A [conf.d folder](#conf-d-folders) is its own root. For global config, set
[`global_config_root`](/configuration/settings.html#global_config_root) to use
another directory.

```toml
[env]
# Both entries resolve against the project root
_.path = ["tools/bin", "{{ config_root }}/tools/bin"]

# Same as "{{ config_root }}/scripts/env.sh"
_.source = "scripts/env.sh"
```

## Top-level keys {#top-level-keys}

| Key                                 | Purpose                                                                 | Documentation                                                          |
| ----------------------------------- | ----------------------------------------------------------------------- | ---------------------------------------------------------------------- |
| `[tools]`                           | Tool versions and per-tool options                                      | [Dev tools](/dev-tools/), [tool options](/dev-tools/tool-options.html) |
| `[tool_config]`                     | Policy for the tools this config root declares                          | [`[tool_config]`](#tool-config)                                        |
| `[tool_alias]`                      | Custom version names for a tool                                         | [Tool aliases](/dev-tools/aliases.html)                                |
| `[plugins]`                         | Plugin repository URLs and local plugin paths                           | [`[plugins]`](#plugins)                                                |
| `[env]`                             | Environment variables for commands and tasks                            | [Environment variables](/environments/)                                |
| `[vars]`                            | Values for templates, not exported                                      | [Config variables](/configuration/vars.html)                           |
| `redactions`                        | `env` or `vars` keys to hide in output                                  | [Redaction](/environments/secrets/#redaction)                          |
| `[secrets.*]` (experimental)        | Sources for mise secrets; project config only                           | [fnox](/environments/secrets/fnox.html)                                |
| `[tasks]`                           | Tasks                                                                   | [Tasks](/tasks/)                                                       |
| `[task_config]`                     | Task includes, excludes, and defaults                                   | [Task configuration reference](/tasks/task-configuration.html)         |
| `[task_templates]`                  | Shared task definitions for `extends`                                   | [Task templates](/tasks/templates.html)                                |
| `[settings]`                        | mise's own behavior                                                     | [Settings](/configuration/settings.html)                               |
| `[hooks]`                           | Commands run on `cd`, enter, leave, and install                         | [Hooks](/hooks.html)                                                   |
| `[[watch_files]]`                   | Commands run when files change                                          | [Hooks](/hooks.html)                                                   |
| `[shell_alias]`                     | Shell aliases defined while you are in the directory; needs activation  | [Shell aliases](/shell-aliases.html)                                   |
| `[wrappers]`                        | Commands that intercept a binary name                                   | [Command wrappers](/dev-tools/shims.html#command-wrappers)             |
| `[upgrade_prs]` (experimental)      | Groups and settings for automated update pull requests                  | [Update pull requests](/dev-tools/upgrade-prs.html)                    |
| `[completions]` (experimental)      | Shell completions for active tools; needs `activate_completions`        | [Completions](/dev-tools/packslip-resources.html#declared-completions) |
| `include`                           | Config files merged into this one                                       | [`include`](#include)                                                  |
| `min_version`                       | Oldest mise release that can use this file                              | [`min_version`](#minimum-mise-version)                                 |
| `monorepo_root`, `[monorepo]`       | `//path:task` addressing; trusting the root trusts the configs below it | [Monorepo tasks](/tasks/monorepo.html)                                 |
| `[doctor]`                          | Project checks for `mise doctor project`                                | [Project diagnostics](/configuration/project-diagnostics.html)         |
| `[deps]` (experimental)             | Project dependency providers                                            | [Project dependencies](/dev-tools/deps.html)                           |
| `[oci]` (experimental)              | Settings for `mise oci build`                                           | [OCI images](/dev-tools/mise-oci.html)                                 |
| `[daemons]` (experimental)          | Background processes and service presets                                | [Daemons](/daemons.html)                                               |
| `[daemon_groups]` (experimental)    | Named sets of daemons                                                   | [Groups](/daemons.html#groups)                                         |
| `[daemons_settings]` (experimental) | Namespace for daemon IDs and hostnames                                  | [Ports, URLs, and worktrees](/daemons/worktrees.html#namespaces)       |
| `[daemon_providers]` (experimental) | Shared servers; global config only                                      | [Share daemons across projects](/daemons/sharing.html)                 |
| `[bootstrap]`                       | Machine setup: packages, repositories, services, and more               | [Bootstrap](/bootstrap.html)                                           |
| `[dotfiles]`                        | Files mise manages in your home directory                               | [Dotfiles](/dotfiles.html)                                             |
| `[dotfile_groups]`                  | Named directory trees of dotfiles                                       | [Groups](/dotfiles/groups.html)                                        |
| `[history]`                         | What dotfiles history captures                                          | [History](/dotfiles/history.html)                                      |
| `[_]`                               | Free-form data that mise ignores                                        | [`[_]`](#free-form-data)                                               |

Every key, with its type and description, is listed in the
[mise.toml reference](/configuration/reference.html).

Version requests, prefixes such as `prefix:1.25`, and `.tool-versions` are
described in [Version requests and version files](/dev-tools/versions.html).
A global tool can update itself with
[`auto_update`](/dev-tools/#automatic-tool-updates).

These keys are deprecated:

| Deprecated key               | Use instead     | Removed in  |
| ---------------------------- | --------------- | ----------- |
| `[alias]`                    | `[tool_alias]`  | No date set |
| `env_file`, `dotenv`         | `env._.file`    | 2027.4.0    |
| `env_path`                   | `env._.path`    | 2027.4.0    |
| `experimental_monorepo_root` | `monorepo_root` | 2027.12.0   |

### `[tool_config]` {#tool-config}

`[tool_config]` applies policy to the tools declared by config files that share
its [config root](#config-root). Policy in `mise.local.toml` also applies to the
tools in `mise.toml` beside it. It does not affect tools inherited from global,
system, or parent config roots.

```toml
[tool_config]
locked = true

[tools]
node = "24"
```

`locked` is the only policy. It requires this config root's tools to resolve and
install from their lockfiles; see
[strict lockfile mode](/dev-tools/lock-ci.html#strict-lockfile-mode).

### `[plugins]` {#plugins}

`[plugins]` sets the repository for a plugin name, so everyone on the project
installs the same plugin:

```toml
[plugins]
elixir = "https://github.com/my-org/mise-elixir.git"
node = "https://github.com/my-org/mise-node.git#v1.2.0" # a branch, tag, or full commit SHA
"vfox-backend:myplugin" = "https://github.com/jdx/vfox-npm"
```

A ref pinned to a commit must be the full SHA; mise rejects abbreviated SHAs
because they cannot be fetched from the remote. The plugin type prefix, such as
`asdf:`, `vfox:`, or `vfox-backend:`, is optional. Without it, mise clones the
plugin and detects its type from the plugin's files.

When more than one config file names the same plugin, the closest one wins, so a
project's entry replaces a global one. This holds even if only one of the two
keys has a type prefix.

An entry applies only to new installs. When an installed plugin no longer
matches its entry (a different URL, or a ref that is not checked out),
`mise install`, `mise plugins install`, and `mise doctor` warn about it. Run
`mise plugins install --force <name>` to reinstall it from `[plugins]`. To
install a plugin from a URL once without sharing it, run
`mise plugins install <name> <git-url>` instead.

An entry can also point at a local directory. Absolute paths and paths starting
with `~/` are used as they are. Relative paths starting with `./` or `../`
resolve from the [config root](#config-root) of the file that declares them:

```toml
[plugins]
example = "./plugins/mise-example"
```

mise symlinks a local plugin into its plugin directory, as
[`mise plugins link`](/cli/plugins/link.html) does, so changes to the source
are available immediately. `file://` URLs are Git repositories and are cloned.

`[plugins]` replaces the `shorthands_file` setting (`MISE_SHORTHANDS_FILE`),
which was removed in 2026.12.0: move its `shortname = "backend-or-url"` rows here.
A row whose value starts with a plugin type moves that type to the key. A
signed packslip source drops `vfox:` from the value, so
`foo = "vfox:packslip:github.com/example/tool"` becomes:

```toml
[plugins]
"vfox:foo" = "packslip:github.com/example/tool"
```

### `include` {#include}

`include` merges other config files into this one, so an organization can
publish a baseline that every repository uses, or a repository can split a
large config into parts:

```toml
include = [
  "./config/tools.toml",
  "git::https://github.com/myorg/platform.git//mise.toml?ref=main",
  "oci::ghcr.io/myorg/platform-config@sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0",
  "zip::https://example.com/platform-config.zip",
]

[tools]
node = "24" # this file's own entries override the included ones
```

A local include is a path to a `.toml` file, relative to the including file or
absolute. A `git::` include points at a `.toml` file. An `oci::` include points
at an artifact with a `mise.toml` at its root. A `zip::` include downloads a zip
archive over http(s) and reads the `mise.toml` at its root. A URL names no
content, so a zip is refreshed like a branch, and [paranoid mode](/paranoid)
rejects it.

An included file ranks directly below the file that includes it, and a later entry
in `include` overrides an earlier one. Its relative paths, such as `_.file` or a
skill's `path:` source, and <code v-pre>{{ config_root }}</code> resolve against the including file. Its
tools are locked in the including file's lockfile, and its `min_version` is
enforced.

An included file can contain `[tools]`, `[tool_alias]`, `[env]`, `[vars]`,
`[hooks]`, `[shell_alias]`, `[plugins]`, `[wrappers]`, `[bootstrap]`,
[`[skills]`](/dev-tools/skills.html#shared-skill-sets), `min_version`, and `[_]`. The deprecated `[alias]` and `env_path` keys are also
accepted. Its hooks
run before the including file's hooks for the same event. `[bootstrap]` entries
merge key by key, and the including file's own entry wins. Any other key is an
error: `include` (includes do not nest), `[settings]` and the monorepo keys
(mise reads them before it resolves includes), `[tasks]`, `task_config`, and
`task_templates` (share tasks with
[`task_config.includes`](/tasks/task-discovery.html)), and machine sections such
as `[dotfiles]` and `[daemons]`.

An include uses the including file's trust. An untrusted project cannot make
mise fetch a URL when you `cd` into it. In
[safe mode](/security.html#safe-mode), which asks for no trust, mise reads only
these includes of a project, and skips the rest:

- a file inside the project or its git checkout
- a file on github.com pinned to a full commit SHA:
  `git::https://github.com/org/repo.git//mise.toml?ref=<sha>`

Once you trust the file, the included content runs with that trust, as a
`mise.toml` that changes on `git pull` does. In
[paranoid mode](/paranoid.html#remote-includes), an include must be pinned to a
commit SHA or an OCI digest, and a local include is an error because its content
is not covered by the file's trust hash.

A local include is read on every load and is never cached. mise caches each
remote included file under `MISE_CACHE_DIR` and never refetches a commit SHA or
an OCI digest. Commands such as `mise install`, `mise use`, and
`mise upgrade` refresh a branch, tag, or OCI tag once the cached copy is older
than
[`fetch_remote_versions_cache`](/configuration/settings.html#fetch_remote_versions_cache).
Files included from one Git repository at one commit SHA share a single clone,
also with [`task_config.includes`](/tasks/task-discovery.html) from that commit.
Shell activation, `mise exec`, `mise env`, `mise ls`, shims, and
[offline](/configuration/settings.html#offline) mode always use the cached copy.
If a refresh fails or returns a file this mise cannot load, mise warns and keeps
the cached copy; with nothing cached, it is an error. Offline, an include that
was never fetched is an error too. `mise cache clear` forces a refetch.

### `min_version` {#minimum-mise-version}

A plain string is a hard minimum. Older mise releases stop with an error and
print upgrade instructions:

```toml
min_version = "2026.1.0"
```

Add a soft minimum to warn without failing:

```toml
min_version = { hard = "2025.6.0", soft = "2026.1.0" }
```

Set `hard` to the oldest release that understands this file and `soft` to the
release you want teammates on. `{ soft = "2026.1.0" }` on its own is also valid.

#### Why a minimum and not an exact version {#no-exact-mise-version}

One mise serves your whole machine. In your shell it puts your global tools and
the project's tools on the same `PATH`, and it loads your global config together
with the project's. If each project chose the exact mise to run, an older release
would have to read a global config that may use newer features, and work with
tools and state that a newer release wrote. mise does not support going back to
an older release that way.

With a minimum, one up-to-date mise can satisfy every project you work on.
To keep a team's versions close, raise `min_version` when the project starts
using a newer feature, and suggest
[automatic updates](/installing-mise.html#updating). In GitHub Actions, the
`min_version` input of [mise-action](https://github.com/jdx/mise-action) replaces
a cached mise that is too old.

When a job needs one exact release, such as in CI, use the
[localized wrapper](/continuous-integration.html#bootstrapping). It runs a pinned
mise that, by default, ignores your global config and keeps its own tools.

### `[_]` {#free-form-data}

mise never reads the `[_]` table, so you can keep your own data in a config
file without mise rejecting the key:

```toml
[_]
owner = "platform-team"
```

### Editor schema {#mise-toml-schema}

The JSON schema for `mise.toml` is at <https://mise.jdx.dev/schema/mise.json>
and in the [JSON Schema Store](https://www.schemastore.org/), so editors such as
[VS Code](https://code.visualstudio.com/docs/languages/json#_json-schemas-and-settings),
[IntelliJ](https://www.jetbrains.com/help/idea/json.html#ws_json_using_schemas),
and [Neovim](https://github.com/b0o/SchemaStore.nvim) can complete and validate
it. Task files loaded through `task_config.includes` use a separate schema:
<https://mise.jdx.dev/schema/mise-task.json>.

## Idiomatic version files {#idiomatic-version-files}

mise can read the version files other tools use, such as `.nvmrc` and
`.python-version`, once you enable them for a tool. See
[Idiomatic version files](/dev-tools/versions.html#idiomatic-version-files) for
the supported files and how to enable them.
