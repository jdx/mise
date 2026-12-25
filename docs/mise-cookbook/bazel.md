---
description: "Install the Bazel version a project pins in .bazelversion, or run Bazelisk, with mise."
---

# Bazel

Run Bazel builds, tests, and Starlark formatting with mise. Use Bazelisk when
your project relies on `.bazelversion` selectors such as `last_green` or
`rolling`, or let mise install the exact Bazel release declared in
`.bazelversion` directly.

## Set up a Bazel project with Bazelisk {#using-bazelisk-instead}

Bazelisk is a launcher that reads `.bazelversion` itself and downloads the
Bazel release it names, including selectors that mise does not parse. Pair it
with `buildifier` for `BUILD` and Starlark formatting:

```toml [mise.toml]
[tools]
bazelisk = "latest"
buildifier = "latest"

[env]
BAZELISK_HOME = "{{config_root}}/.cache/bazelisk"

[tasks.build]
description = "Build all Bazel targets"
alias = "b"
run = "bazelisk build //..."

[tasks.test]
description = "Run all Bazel tests"
alias = "t"
run = "bazelisk test --test_output=errors //..."

[tasks.fmt]
description = "Format BUILD and Starlark files"
run = "buildifier -r ."

[tasks.lint]
description = "Check BUILD and Starlark formatting"
alias = "l"
run = "buildifier -mode=check -r ."
```

`BAZELISK_HOME` keeps Bazelisk's downloaded Bazel binaries inside the project's
`.cache/bazelisk` directory (add `.cache/` to `.gitignore`), or remove that line
to share Bazelisk's default user cache across repositories.

From a Bazel workspace that has a `MODULE.bazel` (or `WORKSPACE`) and
`.bazelversion`, run:

```sh
mise install
mise exec -- bazelisk --version
mise run build
mise run test
mise run lint
```

`.bazelversion` selects the Bazel version, not the Bazelisk version, so enabling
idiomatic version files for `bazelisk` has no effect.

## Use a project's `.bazelversion` directly {#use-a-project-s-bazelversion}

When your `.bazelversion` pins a concrete release version and you want mise
itself to manage, cache, and lock the `bazel` binary without Bazelisk, enable
[idiomatic version files](/dev-tools/versions.html#idiomatic-version-files) for
`bazel` in `mise.toml`:

```toml [mise.toml]
[settings]
idiomatic_version_file_enable_tools = ["bazel"]

[tools]
buildifier = "latest"

[tasks.build]
description = "Build all Bazel targets"
alias = "b"
run = "bazel build //..."

[tasks.test]
description = "Run all Bazel tests"
alias = "t"
run = "bazel test --test_output=errors //..."

[tasks.fmt]
description = "Format BUILD and Starlark files"
run = "buildifier -r ."

[tasks.lint]
description = "Check BUILD and Starlark formatting"
alias = "l"
run = "buildifier -mode=check -r ."
```

You can also add the setting from the command line:

```sh
mise settings add --local idiomatic_version_file_enable_tools bazel
```

`--local` writes the setting to the project's `mise.toml`, so everyone who
clones the project reads `.bazelversion`. Drop `--local` to enable it for all
your projects in your global config instead.

For example, a project selects Bazel 9.2.0 with this file:

```text [.bazelversion]
9.2.0
```

From that project, install the selected tools and check Bazel:

```sh
mise install
mise exec -- bazel --version
```

`mise tool bazel --requested` shows the version request mise read. If the
project also sets `bazel` under `[tools]` in `mise.toml`, remove that entry so
`.bazelversion` stays the single source of truth.

## Check which values mise reads {#supported-values}

mise reads only the first line of `.bazelversion`. It accepts concrete release
versions, including release candidates and prereleases:

| Value                                                    | Read by mise? |
| -------------------------------------------------------- | ------------- |
| `7.2.1`                                                  | Yes           |
| `8.0.0rc1`                                               | Yes           |
| `5.0.0-pre.20210317.1`                                   | Yes           |
| `latest`, `latest-1`, `last_green`, `last_rc`, `rolling` | No            |
| `8.x`, `8.*`                                             | No            |
| A commit hash or `<FORK>/<VERSION>`                      | No            |

An unsupported value gives no version request, even if a later line contains a
supported version. For repositories that use those selectors, use
[Bazelisk](#using-bazelisk-instead) above. To select Bazel independently of such
a file, set it in `mise.toml`:

```sh
mise use bazel@9.2.0
```
