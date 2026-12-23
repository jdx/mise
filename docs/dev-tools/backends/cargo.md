---
description: "Install Rust command-line tools from crates.io or Git, as prebuilt binaries or built with Cargo."
---

# cargo backend

The `cargo` backend installs Rust command-line tools from
[crates.io](https://crates.io/) or a Git repository. It downloads a prebuilt
binary when cargo-binstall can find one and builds the crate with Cargo
otherwise. It is for executables; add library crates to your project with
`cargo add`.

## Requirements

<span id="dependencies"></span>

Install Rust so mise can run `cargo install`. To skip compiling for crates that
publish prebuilt binaries, add cargo-binstall too:

```sh
mise use -g rust cargo-binstall
```

When `rust`, `cargo-binstall` or `sccache` is in your config, mise installs it
before your Cargo tools. Source builds also need a linker and any native
libraries the crate uses.

## Usage

Declare Rust and eza together in the current project:

```sh
mise use rust@stable cargo:eza
mise exec -- eza --version
```

This records both tools in `mise.toml`. Add `-g` to `mise use` for your global
config.

```toml
[tools]
rust = "stable"
"cargo:eza" = "latest"
```

Run `mise ls-remote cargo:eza` to list releases, and pin one with
`mise use cargo:eza@0.23.5`.

### Install from Git {#using-git}

Give a Git repository URL, or `owner/repo` for GitHub, and pick a tag, branch
or commit as the version. Quote the argument:

```sh
mise use 'cargo:https://github.com/eza-community/eza@tag:v0.23.5'
mise use 'cargo:eza-community/eza@branch:main'
mise use 'cargo:eza-community/eza@rev:<commit>'
```

mise runs `cargo install --git` with the matching `--tag`, `--branch` or
`--rev`. A Git source lists only `HEAD` as a version, so `latest`, or no
version at all, installs the default branch.

For a private repository, keep the credentials in git's credential helper
rather than in the URL. mise records the tool without URL credentials, but
cargo writes the `--git` URL it was given, credentials included, to
`.crates.toml` in the install directory.

## How mise installs a crate

mise uses the first method that applies:

1. A Git source always builds with `cargo install --git`.
2. The `features` option, or `default-features = false`, needs a source build,
   so mise runs `cargo install`.
3. If [`cargo.binstall`](/dev-tools/backends/cargo.html#cargo.binstall) is on (the default) and
   `cargo-binstall` is installed through mise or on `PATH`, mise runs
   cargo-binstall with its compile strategy turned off. When cargo-binstall
   reports that no prebuilt binary exists (exit code 94), mise runs
   `cargo install` instead. Other cargo-binstall errors fail the install.
4. If cargo-binstall is not installed and
   [`cargo.binstall_native = true`](/dev-tools/backends/cargo.html#cargo.binstall_native), mise tries its own
   prebuilt-binary installer and runs `cargo install` when it finds no binary.
   That installer only reads crates.io, so mise skips it when the tool's
   [`registry`](#registry) option or
   [`cargo.registry_name`](/dev-tools/backends/cargo.html#cargo.registry_name) names another registry, or when your Cargo
   configuration sets `registry.default` (or `CARGO_REGISTRY_DEFAULT`) to a
   registry other than `crates-io` or replaces the crates.io source. A crate's
   `pkg-url` must be an `https` URL: a crate whose `pkg-url` gives another
   scheme is built with `cargo install`. Your
   [`url_replacements`](/url-replacements.html) still apply to that URL, and a
   rule that rewrites it to `http` downloads the binary over `http`. When the
   crate declares a minisign key in `package.metadata.binstall.signing`, a
   binary whose signature does not verify against that key is not installed,
   and mise runs `cargo install`.
5. Otherwise mise runs `cargo install`.

Set [`cargo.binstall_only = true`](/dev-tools/backends/cargo.html#cargo.binstall_only) to fail instead of
building from source; options that need a source build then fail too. A Git
source is unaffected and still builds with `cargo install --git`. Set
`cargo.binstall = false` to always build. A prebuilt binary ignores your Cargo
build configuration, so turn binstall off when that configuration must apply.

By default, mise also stops cargo-binstall from using the third-party
[cargo-quickinstall](https://github.com/cargo-bins/cargo-quickinstall) artifact
host, so it uses only artifacts published by the crate's authors. Set
[`cargo.binstall_quickinstall = true`](/dev-tools/backends/cargo.html#cargo.binstall_quickinstall) to allow
it. mise's own installer never uses quickinstall.

## Tool options

Set these on the tool's entry in `[tools]`, or inline, as in
`'cargo:eza[locked=false]'`. Options every backend accepts are described under
[tool options](/dev-tools/tool-options.html).

mise records the `features`, `default-features`, `bin`, `rename_exe`, `crate`
and `locked` values with each installed version. Changing one reinstalls that
version instead of reusing a binary built with other options. Feature names are
normalized, so reordering them or switching between a string and an array does
not trigger a reinstall.

| Option                     | Passed as               | Skips cargo-binstall |
| -------------------------- | ----------------------- | -------------------- |
| `features`                 | `--features`            | Yes                  |
| `default-features = false` | `--no-default-features` | Yes                  |
| `bin`                      | `--bin`                 | No                   |
| `crate`                    | the crate name          | No                   |
| `locked`                   | `--locked`              | No                   |

### `install_env`

Set environment variables for `cargo install` or `cargo-binstall`:

```toml
[tools]
"cargo:eza" = { version = "latest", install_env = { CARGO_NET_GIT_FETCH_WITH_CLI = "true" } }
```

### `features`

Enable crate features:

```toml
[tools]
"cargo:sqlx-cli" = { version = "latest", features = ["postgres", "rustls"] }
```

### `default-features`

Turn off the crate's default features:

```toml
[tools]
"cargo:cargo-edit" = { version = "latest", default-features = false }
```

### `bin`

Install one executable from a crate that has several:

```toml
[tools]
"cargo:sqlx-cli" = { version = "latest", bin = "sqlx" }
```

`bin` is the one option here that can differ by platform: set it under
`platforms.<os>-<arch>`, as described in
[inline or table syntax](/dev-tools/tool-options.html#table-format).

### `rename_exe`

Rename the installed executable, for example to avoid a clash with another tool
on `PATH`:

```toml
[tools."cargo:https://github.com/Michael-F-Bryan/wit-lsp"]
version = "rev:c90addb21d37f2bd62a9474adca1dd8f6320d437"
crate = "wit-cli"
bin = "wit"
rename_exe = "wit-lsp"
```

When a crate installs several executables, give a table of file name or glob to
new name instead, as for the
[github backend's `rename_exe`](/dev-tools/backends/github.html#rename-exe).

### `crate`

Choose the crate to install from a Git repository that contains several, such
as a Cargo workspace:

```toml
[tools]
"cargo:https://github.com/astral-sh/ruff" = { version = "tag:0.6.0", crate = "ruff" }
```

### `locked`

Build with the crate's own `Cargo.lock` (`cargo install --locked`). This is the
default; set `false` to let Cargo resolve dependencies again:

```toml
[tools]
"cargo:eza" = { version = "latest", locked = false }
```

This is the crate's `Cargo.lock`, not [`mise.lock`](/dev-tools/mise-lock.html),
which records the version of the tool mise installed.

### `registry`

Install a crate from a different registry than the rest. The value is the name of
an [alternate registry](https://doc.rust-lang.org/cargo/reference/registries.html#using-an-alternate-registry)
in your Cargo configuration, and it overrides
[`cargo.registry_name`](/dev-tools/backends/cargo.html#cargo.registry_name). Use `crates-io` to take one tool
from crates.io while that setting names another registry.

```toml
[settings]
cargo.registry_name = "mirror"

[tools]
"cargo:ripgrep" = "latest"                                # from mirror
"cargo:my-tool" = { version = "0.2", registry = "corp" }  # from corp
"cargo:eza" = { version = "latest", registry = "crates-io" }
```

Define each registry in `$CARGO_HOME/config.toml`, or with
`CARGO_REGISTRIES_<NAME>_INDEX`:

<!-- schema: skip -->

```toml
[registries.corp]
index = "sparse+https://cargo.example.com/index/"
```

mise lists versions from a sparse index. If the registry requires authentication,
mise sends the token from `CARGO_REGISTRIES_<NAME>_TOKEN` or from
`$CARGO_HOME/credentials.toml` (written by `cargo login --registry <name>`). It
does not run other Cargo credential providers. With a git index, or when it finds
no token for a registry that requires one, mise cannot list the versions of a tool
that has the `registry` option, so request an exact version such as `"0.2.1"`. For
a registry selected by `cargo.registry_name`, it lists them from crates.io in
both cases.

#### Index URL in `mise.toml`

To name an index URL without any Cargo configuration, as
`cargo install --index` does, set it in the tool's
[`install_env`](/dev-tools/backends/cargo.html#install-env). The registry name,
`corp` here, is then any name you choose:

```toml
[tools."cargo:my-tool"]
version = "latest"
registry = "corp"
install_env = { CARGO_REGISTRIES_CORP_INDEX = "sparse+https://cargo.example.com/index/" }
```

If the registry requires authentication, Cargo also needs a credential provider.
To have it use a token, add
`CARGO_REGISTRIES_CORP_CREDENTIAL_PROVIDER = "cargo:token"` to `install_env`.
Keep the token out of `mise.toml`: set `CARGO_REGISTRIES_CORP_TOKEN` in your
environment, or store it in `$CARGO_HOME/credentials.toml`.

This also keeps apart projects that use one registry name for different indexes.
With [`install_layout = "identity"`](/configuration/settings.html#install_layout),
`install_env` is part of what identifies an install, so each index gets its own.
An index set in `[env]`, the shell or Cargo's config files is not, and projects
that differ only there share one install. The default `legacy` layout keeps one
install per tool version either way.

## Settings

<script setup>
import Settings from '/components/settings.vue';
</script>
<Settings child="cargo" :level="3" />

## Troubleshooting

| Symptom                                                         | What to do                                                                                                                                 |
| --------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| Compiler or linker error                                        | Read the first Cargo error and install the crate's native build dependencies. `features` always builds from source.                        |
| No executable installed                                         | The crate must have a binary target. Use `bin`, or `crate` for a Git workspace.                                                            |
| A prebuilt binary ignores your Cargo config                     | Set `cargo.binstall = false` to build locally.                                                                                             |
| `cargo-binstall cannot honor cargo install-only tool option(s)` | `cargo.binstall_only` is set and the tool uses `features` or `default-features = false`. Remove the option or unset `cargo.binstall_only`. |

Implementation: [`src/backend/cargo.rs`](https://github.com/jdx/mise/blob/main/src/backend/cargo.rs).
