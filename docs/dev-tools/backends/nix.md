---
description: "Install tools from nixpkgs, and build, run or develop local Nix flakes, without installing Nix."
---

# nix backend <Badge type="warning" text="experimental" />

The `nix` backend installs command-line tools from
[nixpkgs](https://search.nixos.org/packages). It downloads prebuilt packages
from the signed Nix cache. You do not need Nix, a `/nix` directory or root.

mise can also use a project's own [flake](#flakes): build its packages, run its
apps, and add its development shell to `mise exec` and `mise run`.

::: warning Experimental
This backend may change. It needs `experimental = true`:

```sh
mise settings experimental=true
```

:::

To install packages into the profile of a Nix you already have, see the
[`nix` package manager](/bootstrap/packages/nix.html) of `mise bootstrap`
instead.

## Requirements

- Linux x64 or Apple Silicon macOS for `nix:` tools
- [Bubblewrap](https://github.com/containers/bubblewrap) on Linux for flake
  development shells and local builds, such as `sudo apt install bubblewrap`

## Install a tool

```sh
mise use nix:jq
mise exec -- jq --version
```

This writes the following to `mise.toml`. Add `-g` for a global tool.

```toml
[tools]
"nix:jq" = "latest"
```

The name after `nix:` is the package's attribute in nixpkgs, such as `jq`,
`ripgrep` or `python3Packages.pip`. Find it at
[search.nixos.org](https://search.nixos.org/packages).

To try a tool without adding it to a config file:

```sh
mise exec nix:tree -- tree --version
```

### Versions

mise looks the package up in a signed index at `nix.jdx.dev`, which mise updates
by itself. A package that is not in the index comes from the nixpkgs revision
built into your mise release, which has one version of most packages.

`mise ls-remote nix:jq` lists the versions you can install, often a single one.
Asking for another one fails and names the version that is available.

`"latest"` follows the index, or your mise release for packages outside it. To
keep the exact package, turn on the [lockfile](/dev-tools/mise-lock.html).

### Tools that do not work

- Packages with an unfree license, and those nixpkgs marks as broken or
  insecure. mise does not read `NIXPKGS_ALLOW_UNFREE` or Nix's own
  configuration.
- Packages the signed Nix cache does not have. mise builds missing packages
  only for [flakes](#flakes).
- Some large packages that mise cannot evaluate yet. The error says so.

Use another [backend](/dev-tools/backends/) for these.

### Prefer nix for registry tools

With [`nix.prefer`](/configuration/settings.html#nix.prefer), a short name such
as `jq` uses this backend when the registry lists it for your platform:

```toml
[settings]
experimental = true
nix.prefer = true
```

## Use a flake {#flakes}

These commands work on a flake in a local directory. For a flake on GitHub,
clone the repository first.

mise uses the versions in `flake.lock` and never writes that file. If it is
missing or does not match `flake.nix`, create or complete it with
[jdix](https://github.com/jdx/jdix), or with `nix flake lock` if you have Nix:

```sh
mise exec jdix -- jdix lock .
git add flake.lock
```

In a Git repository a flake sees only files in the Git index, so add
`flake.nix`, `flake.lock` and new source files with `git add`.

A flake runs code, so [trust the project](/security.html#flakes) after you
review it. Give the directory, which also works without a mise config:

```sh
mise trust .
```

In [paranoid mode](/paranoid.html) for `config`, trusting a directory is not
enough. Add a `mise.toml` to the project and trust that file instead.

### Add the development shell to your commands

`--flake` adds the flake's development shell to one command, together with the
project's mise tools, environment and tasks:

```sh
mise exec --flake -- node --version
mise run --flake test
```

To use a shell other than the default, put its name after an equals sign:

```sh
mise exec --flake=.#ci -- node --version
```

Where both set the same variable or program, the flake wins. The flake's
`shellHook` does not run unless you add `--hook`, which only `mise exec` has:

```sh
mise exec --flake --hook -- mise run test
```

Shell activation never loads a flake.

### Work with the flake alone

| Command                                 | What it does                                             |
| --------------------------------------- | -------------------------------------------------------- |
| [`mise nix build`](/cli/nix/build.html) | Build a package and print its path                       |
| [`mise nix run`](/cli/nix/run.html)     | Run an app with your permissions                         |
| [`mise nix dev`](/cli/nix/dev.html)     | Run a command in the development shell, inside a sandbox |
| [`mise nix eval`](/cli/nix/eval.html)   | Print the store path of an output without building it    |

```sh
mise nix build -o result
mise nix run . -- --help
mise nix dev --snapshot -- make test
```

On Linux, `mise nix dev` gives the command a read-only checkout, a temporary
home and no network. On macOS the command does not see your checkout. With
`--snapshot`, on either system, it gets a writable copy of the flake's files,
and its changes are discarded. Use `mise exec --flake` for everyday work in the
project.

mise downloads what the signed cache has and builds the rest in a sandbox.
These builds have no network access, with one exception: dependencies that mise
cannot download itself, such as npm packages, are downloaded by their own
builder and checked against their pinned hash. On Linux that needs the device
`/dev/net/tun` and the `ip` command of iproute2. Containers often lack both: start
Docker or Podman with `--device /dev/net/tun` and install the package `iproute2`
(`iproute` on Fedora). These builders use your proxy variables, such as
`https_proxy`, but cannot reach a proxy on this machine (`localhost`), so mise
refuses to start one with such a proxy. It also refuses one that may run Go if
your Go settings name private modules, for example with `GOPRIVATE`, because the
builder could send their names to public servers.

Set [`nix.local_builds`](/configuration/settings.html#nix.local_builds) to
`false`, or pass `--no-build`, to fail instead of building.

After one successful online run, the same command also works with
`MISE_OFFLINE=1`.

## Remove tools and free space

```sh
mise uninstall nix:jq@1.8.2
mise nix store gc --dry-run
```

mise keeps downloaded packages in its own store, in its data directory or in
`~/.mpkg`. Uninstalling a tool leaves its packages in the store. mise removes
unused ones by itself after seven days, a few at a time.
[`mise nix store gc`](/cli/nix/store/gc.html) runs the same cleanup now, with
the same seven days of grace.
