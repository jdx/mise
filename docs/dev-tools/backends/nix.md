---
description: "Install nixpkgs tools and build, run, or develop local Nix flakes with mise, powered by jdix, without installing Nix."
---

# nix backend <Badge type="warning" text="experimental" />

[nixpkgs](https://search.nixos.org/packages) is a very large collection of ready-built programs, made
for the package manager Nix. mise can install programs from it, and use the development shell that a
project describes in a `flake.nix` file. You don't need Nix, a `/nix` folder, a daemon, or root:
[jdix](https://github.com/jdx/jdix), a library in mise, does the work.

Try it with `jq`:

```sh
mise settings experimental=true # once: this backend and `mise nix` may still change
mise use nix:jq                 # install it and add it to mise.toml
mise exec -- jq --version
```

With [`mise activate`](/cli/activate.html) in your shell, `jq` works without `mise exec --`.

Where to go from here:

- **I need a program.** [Install it](#install-tools) by its name in nixpkgs. You don't need a flake.
- **Our repository has a `flake.nix`.** [Try its development shell](#try-flake)
  for one command before making it part of the project environment.
- **I want to undo it.** [Remove a tool, or everything](#cleanup).

What doesn't work:

- Windows, and `nix:` tools on Intel Macs. On Linux, flake shells need Bubblewrap. See the
  [requirements](#requirements).
- Choosing any version: there is usually [only one](#versions) of each program.
- [Some packages](#unsupported-packages). Unfree ones and others that are not in the public cache need
  `build = true`.

To manage packages inside an existing Nix installation's user profile or export
a NixOS module, use the [`nix` package manager](/bootstrap/packages/nix.html) of
`mise bootstrap` instead.

## Requirements and platform support {#requirements}

| Feature                                                     | Supported platforms                  | Extra requirements                                                                                        |
| ----------------------------------------------------------- | ------------------------------------ | --------------------------------------------------------------------------------------------------------- |
| `nix:` tools in `[tools]`                                   | Linux x64/arm64, Apple Silicon macOS | None                                                                                                      |
| Local flakes (`--flake`, `mise nix`)                        | Linux x64/arm64, macOS x64/arm64     | [Bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) on Linux for dev shells and local builds |
| Optional `/nix/store` ([`nix.system_store`](#system-store)) | Linux x64/arm64, macOS x64/arm64     | `sudo` during `mise nix store setup`                                                                      |

Windows is not supported. On Linux, install Bubblewrap from your distribution's
package manager (for example, `sudo apt install bubblewrap`) before running
flake development shells, sandboxed flake apps, or local builds. In a project
that selects a flake shell, `mise doctor` warns if it is missing or can't start.
On macOS, mise uses the built-in Seatbelt sandbox and needs no extra tools.

Standard Linux and macOS release builds of mise, including static musl builds,
include the `nix` feature. Custom builds compiled without the `nix` feature do
not support this backend.

### Disk space and network {#footprint}

A package brings all libraries that it needs, but packages share them. So the first tool of a kind
takes the most space. Examples from Linux x64 on ext4, in December 2026:

| What you install                            | Space on disk |
| ------------------------------------------- | ------------- |
| `nix:jq`                                    | 45 MB         |
| `nix:ripgrep`, `fd`, `fzf` and `just` too   | 210 MB        |
| `nix:jdk`                                   | 1.2 GB        |
| A flake shell with Node.js                  | 1.2 GB        |
| The same without a compiler (`mkShellNoCC`) | 560 MB        |

Flakes, and tools that are not in the [signed catalog](#versions), also need the package descriptions
of nixpkgs, about 210 MB in mise's cache.

mise downloads from these servers:

- `nix.jdx.dev`, for the signed catalog of `nix:` tools
- `cache.nixos.org`, for the packages
- GitHub, for nixpkgs
- the servers that a package or a flake names, for [flake inputs](#input-hosts) and for sources if
  mise [builds something](#local-builds), and `proxy.golang.org` for [Go modules](#go-modules)

A prompt, and a flake shell that is ready and has not changed, downloads nothing.

[Remove tools and reclaim space](#cleanup) says how to get the space back.

## Install nixpkgs tools {#install-tools}

<span id="install-a-tool"></span>

Install a tool from nixpkgs in the current project and run it:

```sh
mise use nix:jq
mise exec -- jq --version
```

`mise use` installs `jq` and adds it to `mise.toml` (pass `-g` for your global
config):

```toml
[tools]
"nix:jq" = "latest"
```

The name after `nix:` is the package's name in nixpkgs, which can have several parts with dots (Nix
calls it the attribute path). Look it up at
[search.nixos.org](https://search.nixos.org/packages):

```toml
[tools]
"nix:ripgrep" = "latest"
"nix:python3Packages.pip" = "latest"
```

The package often has another name than its program: `rg` is in `nix:ripgrep`, and `node` in
`nix:nodejs`. For common programs such as these the error names the package.

To try a tool once without editing `mise.toml`:

```sh
mise exec nix:tree -- tree --version
```

`nix:` tools always install into mise's [private store](#private-store), a folder of your user,
and cannot use `--system`, `--shared`, or an explicit install directory.

If `mise install --force nix:<tool>` fails, or you stop it with Ctrl+C, the tool that was installed
before stays, except with [`always_keep_install`](/configuration/settings.html#always_keep_install).
If you press Ctrl+C twice, mise is killed or the computer loses power meanwhile, the tool can be
missing until you run `mise install` again, which also removes what was left behind.

If you stop the first install of a tool with Ctrl+C, mise removes what there is of it and exits. On a
busy disk this can take about a minute, and an unfinished copy can stay. The same can happen after a second
Ctrl+C, a kill or a power loss. Such a copy never counts as installed and doesn't stop the
[cleanup](#cleanup), which names it. `mise install` completes the tool, and `mise uninstall` removes
what is left.

### Versions, the signed catalog, and lockfiles {#versions}

When you resolve a `nix:` tool, mise checks two sources in order:

1. The signed hosted catalog at `nix.jdx.dev`, which mise refreshes
   automatically. Catalog lookups are fast and require no local nixpkgs
   evaluation.
2. For packages outside the catalog, and for every package on Linux arm64, which
   the catalog does not cover yet, the pinned `nixpkgs` revision embedded in
   your mise release. The first lookup downloads this `nixpkgs` once, which can
   take 10 seconds or more. mise then evaluates the attribute locally, which
   provides a single version.

`mise ls-remote nix:jq` lists the versions you can request on your platform.
That is usually only one, so older versions do not appear there.
Requesting a version that is not available fails and names what is available.
nixpkgs keeps older releases of some tools in packages of their own. The error names
such a package if it has the version of the same program, for example `nix:nodejs_22` for `nix:nodejs@22`.
Set `MISE_NIX_INDEX=nixpkgs` to bypass the hosted catalog and evaluate the
embedded `nixpkgs` directly; in that mode mise cannot replay a lockfile entry
recorded from the hosted catalog.

`"latest"` tracks the catalog, or your mise release for unindexed packages. To
keep a team and CI on identical Nix store paths and hashes, generate a
[lockfile](/dev-tools/mise-lock.html):

```sh
mise lock
git add mise.toml mise.lock
```

Teammates and CI then install the exact locked outputs with
`mise install --locked`.

To go back to an earlier version, restore both files from Git and run
`mise install`, for example after `git checkout HEAD~1 -- mise.toml mise.lock`.

One `nixpkgs` revision can give a package a different version on each platform, such as
`openjdk` 21.0.13.1+2 on Linux and 21.0.13.1 on macOS, or lack it on one, such as `fuse2fs`
on macOS. `mise lock` then locks the platforms that have the version of the entry. It warns
about the others and leaves them out, so the tool does not install there from this lockfile.
A new entry gets the version of the platform that runs `mise lock`. Later runs keep it, also
on the other platform.

A tool from the pinned `nixpkgs` keeps its locked build while its version stays the same,
also after a newer mise release pins another `nixpkgs` revision. So one lockfile can name
several revisions, and mise downloads each one it needs. A platform that is missing from an
entry is added from the revision of that entry. With `MISE_NIX_INDEX=hosted`, an existing
entry from `nixpkgs` keeps its build too, but a missing platform comes from the catalog.

Commands that change another tool, such as `mise use` and `mise unuse`, keep a complete entry
from `nixpkgs` as it is, without evaluating it again, unless it doesn't fit the tool's `build`
option. They still look up entries from the catalog. `mise lock` and `mise upgrade` check all of
them.

So `mise use` of another tool does not repair a wrong entry, for example after a bad merge. After
resolving a conflict in `mise.lock`, run `mise lock`. `mise lock --check` works offline and does
not find such an entry. When mise installs the tool, it refuses a wrong entry for your platform
and names the command that corrects it. A tool that is already installed can hide one, for example
if only its man pages differ.

If your mise does not know a locked revision, `mise install` fails. `mise lock` warns and
locks the tool as if it had no entry, and fails if the version is not available that way.
To take a newer build of the same version, remove the tool's entry from `mise.lock` and
run `mise lock` and `mise install`.

The signed catalog can have a newer version than the pinned `nixpkgs`, so an upgrade can
leave out Linux arm64 in the same way. An upgrade fails instead if it would leave out the
platform that mise runs on, or one that you named with `--platform` or
[`lockfile_platforms`](/configuration/settings.html#lockfile_platforms), and the old
version was locked there.

### Man pages {#man-pages}

Many packages keep their man pages in a separate download. mise installs them with a tool from
the pinned `nixpkgs` if nixpkgs lists them for installation, so that `man tmux` works. `man` finds
them from the tool's `bin` folder on `PATH`, so it does not find them if you only use shims. Tools
from the signed catalog and tools that mise [builds](#build-tools) do not have these separate man pages yet. In [offline mode](/configuration/settings.html#offline),
a tool without an entry in `mise.lock` gets them only if they are already in the store, and its entries for other platforms do not name them.

To add them to a tool that an earlier mise installed, run `mise install --force nix:<tool>`. An
existing entry in `mise.lock` does not gain man pages, not even with `mise lock`. So first remove the
tool's entry from the file and run `mise lock`, which writes it again with man pages.

If you share `mise.lock`, everyone who uses it needs a mise with this feature. In an older one, a plain
`mise install` removes the man pages from the lock file for everybody, and a newer mise does not add
them back by itself. The steps above do. `mise install --locked` leaves the file as it is.

### Names for a part of a package {#named-outputs}

Some names in nixpkgs stand for only one part of a package, a so-called output. For example,
`nix:netcat` is the `nc` of LibreSSL, and `nix:dnsutils` is `dig`, `nslookup` and others of BIND.
mise installs that part if the binary cache shows a program in it for every platform that has this
version of the package. If mise may [build](#build-tools) it, the cache need not have it. Otherwise
mise installs the main part, and says so if it could not find out for some platform. All platforms
in an entry of `mise.lock` get the same part. Some of these names have fewer programs than the whole package:

| Name              | Has           | Does not have       | For those, use              |
| ----------------- | ------------- | ------------------- | --------------------------- |
| `nix:crane`       | `crane`       | `gcrane`            | `nix:gcrane`                |
| `nix:regctl`      | `regctl`      | `regsync`, `regbot` | `nix:regsync`, `nix:regbot` |
| `nix:spire-agent` | `spire-agent` | `spire-server`      | `nix:spire-server`          |
| `nix:jre8`        | `java`        | `javac`             | `nix:jdk8`                  |

Before mise knew these names, it installed the main part of the package. An entry in `mise.lock`
keeps the part it was made with, also for platforms that you add to it, and an installed tool stays
as it is. A new version gets the part that the name stands for. To get it for the version you have,
remove the tool's entry from `mise.lock`, then run `mise lock` and `mise install`. Without a
lockfile, run `mise install --force nix:<tool>`.

If you share `mise.lock`, everyone who uses it needs a mise that knows these names. An older one
refuses an entry with such a part, with the message `mise.lock Nix record is missing or differs from
the verified selection`. If someone runs `mise lock` with the older one, it replaces the entry with
one for the main part, for everybody. If it adds a platform with `mise lock --platform`, only that one
gets the main part, and the tool has different programs there. To repair both, remove the tool's entry
from `mise.lock` and run `mise lock` with the newer mise. It accepts the entries of an older one.

In [offline mode](/configuration/settings.html#offline), a new selection gets the named part only if
it was installed before. Otherwise mise uses the main part and says so, and the install fails if that
is not on the machine. So without a lockfile, a tool that mise [built](#build-tools) cannot be
installed again offline after `mise uninstall`. mise also uses the main part if the cache
cannot be reached and the main part was installed before. `mise.lock` then keeps the main part, also
for platforms that you add later, until you remove the entry.

### Prefer nix for registry tools {#prefer-nix}

<span id="prefer-nix-for-registry-tools"></span>

Set [`nix.prefer`](/dev-tools/backends/nix.html#nix.prefer) to use the `nix` backend by default for
registry short names that offer it on your platform (such as `jq`, `fd`, `fzf`,
`just`, `hyperfine`, and `zoxide`):

```toml
[settings]
experimental = true
nix.prefer = true
```

Run `mise registry jq` to see the backend order for a short name on your
platform. An explicit backend prefix, a `[tool_alias]`, a
`MISE_BACKENDS_<TOOL>` override, or a backend already pinned in `mise.lock`
still takes precedence over `nix.prefer`. If you request a version that nixpkgs
does not provide, select another backend explicitly.

### HTTPS certificates on macOS {#macos-certificates}

Programs from nixpkgs that use its OpenSSL or GnuTLS, such as Git, curl, Python,
Node.js, and Cargo, look for a certificate file that a Mac without Nix doesn't
have. While a `nix:` tool or a flake shell is active, mise therefore sets
`NIX_SSL_CERT_FILE`. Only programs from nixpkgs, and Nix itself, read it.

- It names `nix-certificates.pem` in
  [mise's data directory](/directories.html). That is the list of the `cacert`
  package of nixpkgs, which nixpkgs takes from Mozilla. mise downloads it from
  the signed Nix cache, also with `--locked`, and replaces it when a new mise
  has a newer list. It isn't part of `mise.lock`.
- Without that file it names `/private/etc/ssl/cert.pem`, the file you may know
  as `/etc/ssl/cert.pem`. It comes with macOS, and Apple's own `curl`, `git`,
  `openssl`, and `python3` trust it too. It is from 2021, so programs that use
  it refuse some websites, such as `https://example.com`.

mise downloads the list when it installs a `nix:` tool, fetches or builds a
flake shell, or runs a flake's app with `mise nix run`. `mise install` also gets
it for tools and shells that an older mise installed. Activation, shims, and
commands that install nothing never download it. If the download fails,
everything else works as before, with a warning, and `mise install` tries again.
Don't edit the file, as mise replaces it.

mise leaves the variable alone if you set `NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`,
or `SSL_CERT_DIR` yourself, in your shell or in `[env]`, and if
`/etc/ssl/certs/ca-certificates.crt` or the certificates of Nix's default
profile exist. A script that sets only `SSL_CERT_FILE` for a program from nixpkgs
must set `NIX_SSL_CERT_FILE` too, since that one wins.

These programs don't read the keychain. To use your company's own certificate
authority, export it and look at what you got:

```sh
mkdir -p ~/.config
security find-certificate -c "Example Corp CA" -p /Library/Keychains/System.keychain >~/.config/company-only.pem
openssl x509 -in ~/.config/company-only.pem -noout -subject -enddate -fingerprint -sha256
```

`security` takes the first certificate whose name contains that text, even one
that the keychain doesn't trust. Go on only if you know the certificate, trust
it for every website, and its fingerprint is the one your company gave you. Then
make a file with it and the public authorities, and name that one in `[env]`:

```sh
public=~/.local/share/mise/nix-certificates.pem
[ -f "$public" ] || public=/etc/ssl/cert.pem
cat "$public" ~/.config/company-only.pem >~/.config/company-ca.pem
```

```toml
[env]
NIX_SSL_CERT_FILE = "{{ env.HOME }}/.config/company-ca.pem"
```

Set `NIX_SSL_CERT_FILE = false` there to turn this off.

`mise nix run` doesn't read `[env]`, so set the variable in your shell for it.

### Compilers and apps on macOS {#macos-tools}

Install Apple's Command Line Tools with `xcode-select --install` if you compile
something. `nix:` tools install and run without them, but Rust, Go with cgo, native
Ruby gems, and CMake look for Apple's compiler, linker, and SDK.

Don't add `nix:clang` for them. It comes before Apple's compiler on `PATH`, and
linking then fails with `library not found for -liconv` or `-lresolv`. If you need
libraries or a compiler from nixpkgs, use a [flake's development shell](#flakes),
where nixpkgs sets them up together.

mise doesn't add apps to `/Applications`. If a package has one, open it from the
tool's folder:

```sh
open "$(mise where nix:alacritty)/Applications/Alacritty.app"
```

#### Apple's `git` in a flake shell {#apple-git}

A shell made with `mkShell` sets `DEVELOPER_DIR` to the Apple SDK from nixpkgs. Apple's
own `git`, `python3`, and `swift` in `/usr/bin` can then stop with
`error: tool 'git' not found`, as in `nix develop`. This happens if no developer folder
was ever selected on the Mac. Select one once:

```sh
sudo xcode-select -s /Library/Developer/CommandLineTools
```

If you use Xcode, give its path instead, such as `/Applications/Xcode.app`.
`sudo xcode-select --reset` undoes the change.

Without administrator rights, add `pkgs.git` to the shell's packages, or use
`mkShellNoCC` if you don't need a compiler from nixpkgs.

### Fonts on macOS {#macos-fonts}

Programs from nixpkgs that find fonts with Fontconfig, such as ImageMagick,
FFmpeg, and Inkscape, look for its configuration in `/etc/fonts`, which a Mac
doesn't have. Without it they know a single font. So while a `nix:` tool or a
flake shell with that library is active, mise sets `FONTCONFIG_FILE` to
`nix-fonts/fonts.conf` in [mise's data directory](/directories.html).

- That file names the font folders of the Mac: `/System/Library/Fonts`,
  `/Library/Fonts`, and `~/Library/Fonts`. The font that nixpkgs uses otherwise,
  DejaVu Sans, is there too. A program that asks for no font, or for
  `sans-serif`, gets Helvetica.
- Your rules in `~/.config/fontconfig/fonts.conf` and
  `~/.config/fontconfig/conf.d` come first. Put changes there, since mise writes
  its own file again.
- The first program that uses it reads all fonts once, which takes a second or
  two. Fontconfig keeps the result in `~/.cache/fontconfig`.

**Other programs with Fontconfig read the variable too.** For example, Poppler
from Homebrew, started in the same terminal, then uses mise's file and not the
one in Homebrew's `etc/fonts`. It still finds the Mac's fonts by name. If a font
is missing or none is named, it uses Helvetica or Menlo instead of Verdana or
Andale Mono, and other fonts for Chinese and Japanese. What you changed in
Homebrew's file has no effect then. Homebrew's ImageMagick doesn't use
Fontconfig.

mise leaves the variable alone if you set `FONTCONFIG_FILE` or `FONTCONFIG_PATH`
yourself, in your shell, in `[env]`, or in the flake's shell, and if
`/etc/fonts/fonts.conf` exists. To turn it off, set it to `false`:

```toml
[env]
FONTCONFIG_FILE = false
```

`mise nix run` sets the variable too, but doesn't read `[env]`. `mise nix dev`
never sets it.

### Packages that do not work {#unsupported-packages}

<span id="tools-that-do-not-work"></span>

- Packages marked broken or insecure in nixpkgs.
- [Unfree packages](#unfree-packages) and others missing from `cache.nixos.org`,
  unless you let mise [build them](#build-tools).
- Very large expressions that exceed mise's evaluation limits. The error
  reports when a package hits this limit.
- A few packages with a file that mise cannot adapt to its own store, such as
  `nix:emacs`. The error names the file.

Use another [backend](/dev-tools/backends/) for these tools.

#### Build a tool that the cache does not have {#build-tools}

By default, a `nix:` tool is only downloaded. With `build = true`, mise builds it on
your machine if `cache.nixos.org` does not have it:

```toml
[tools]
"nix:pulumi-bin" = { version = "latest", build = true }
```

mise still asks the cache first, and only builds if the cache has no such package. If it
cannot reach the cache, the install fails instead. The build uses the recipe from mise's
nixpkgs version and runs in the same sandbox as a [local flake build](#local-builds).
A package that is only unpacked is quick. Compiling one can take hours and several
gigabytes of disk space, because compilers and other build inputs are downloaded too.

The entry in `mise.lock` says that the package is built (`nixpkgs-build-v1-sha256:`), and
nobody has signed the result. So:

- Everyone who uses this lockfile needs `build = true`, and a mise that knows the option.
  Older versions refuse the entry.
- `mise install --locked` never builds a tool that was locked as a signed package. Run
  `mise lock nix:pulumi-bin` to allow that.
- If the cache gets the package later, mise downloads the signed one instead of building,
  and the lockfile stays valid. `mise lock` keeps the entry as it is.

For tools written in Go, mise downloads the public modules from `proxy.golang.org`, which
learns their names, and checks them against the hash in nixpkgs. It respects `GOPROXY`,
`GOPRIVATE` and `GONOPROXY`: a private module or another Go proxy stops the build before
any name is sent. [Flakes](#go-modules) get their modules the same way.

`mise lock` never builds. `nix.local_builds = false` also forbids these builds.
After the build, mise deletes its compilers and other inputs, unless
`MISE_NIX_AUTO_GC=0` or `MISE_NIX_ROOT` is set. A finished build stays for at least 7 days
after you last built or installed it. After that, once no installed tool uses it, the
[cleanup](#cleanup) removes it. If the whole folder of installed tools is missing, as with
`MISE_INSTALLS_DIR` on a disk that is not mounted, the builds of its tools stay. If a
finished build has no program to run, the install fails, and installing it again fails the
same way without a new build until the cleanup has removed the old one. If mise is killed
during a build or a cleanup, the next cleanup removes what is left in mise's store.
`mise nix store gc` does all of this too.

On macOS, a build whose mise was killed with `SIGKILL` runs on until it is done, but mise does
not use its result. Until then, installing the same tool again fails and says that the builder
may still run. After that it works, and builds from the start. The working copies in `/tmp`,
in `/tmp/mise-pkg-build-*` and in a folder with a name of five characters, stay until mise
builds the same package again.

#### Unfree packages {#unfree-packages}

`cache.nixos.org` does not have packages with an unfree license, so mise has to build them
on your machine. Set [`build = true`](#build-tools) for the tool:

```toml
[tools]
"nix:claude-code" = { version = "latest", build = true }
```

Many of these are only downloaded from their maker and unpacked, which is quick. Others, such as
`nix:terraform`, are compiled. mise never hosts or uploads the result.

When it installs the tool, mise prints the license that nixpkgs gives for it, and for each
unfree package that it needs. Whether you may use them is up to you: mise does not check that.
It allows only these packages, each by its name. Without `build = true`, the install fails, and
the error names the license.

The [hosted catalog](#versions) has no unfree versions. For a tool that is not in it,
`mise ls-remote` and `mise latest` show an unfree version also without the option. If such a tool
becomes unfree in a newer version, `mise upgrade` fails without it, and the installed version stays.

Packages that nixpkgs marks as broken or insecure stay refused, and mise has no option for them.

mise ignores `NIXPKGS_ALLOW_UNFREE` and Nix's own configuration files, so
your environment does not change which packages a project gets.

In a [flake](#flakes), allow an unfree package by name instead. mise builds it locally if the
cache does not have it:

```nix
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { nixpkgs, ... }: let
    systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
  in {
    devShells = nixpkgs.lib.genAttrs systems (system: let
      pkgs = import nixpkgs {
        inherit system;
        config.allowUnfreePredicate = pkg:
          builtins.elem (nixpkgs.lib.getName pkg) [ "claude-code" ];
      };
    in {
      default = pkgs.mkShell { packages = [ pkgs.claude-code ]; };
    });
  };
}
```

nixpkgs dropped Intel Macs in 26.11. On one, use the `nixpkgs-26.05-darwin`
branch instead of `nixos-unstable` and add `"x86_64-darwin"` to `systems`.

### Extensions, completions, and `JAVA_HOME` {#extensions}

A `nix:` tool is one package on its own. A Python module, a PostgreSQL extension,
or another plugin is a separate package that its program does not look for, so
adding it as a second `nix:` tool has no effect or fails.

nixpkgs instead builds the program together with its extensions, with functions
such as `withPackages`. Use them in the development shell of a [flake](#flakes):

```nix
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { nixpkgs, ... }: let
    systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
  in {
    devShells = nixpkgs.lib.genAttrs systems (system: let
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      default = pkgs.mkShell {
        packages = [
          (pkgs.python3.withPackages (ps: [ ps.numpy ]))
          (pkgs.postgresql.withPackages (ps: [ ps.pgvector ]))
        ];
      };
    });
  };
}
```

In a Git repository, stage `flake.nix` first. Then [trust the project](#prepare-flake), create
`flake.lock` with `mise nix lock`, stage that too, and
[select the shell in `mise.toml`](#project-flake). Remove `nix:python3` and
`nix:postgresql` from the project's `[tools]`, since those win over the shell.

**`JAVA_HOME`:** `nix:jdk` does not set it. On Linux, set it for programs that
read it:

```toml
[tools]
"nix:jdk" = "latest"

[env]
JAVA_HOME = { value = "{{ tools['nix:jdk'].path }}/lib/openjdk", tools = true }
```

**Shell completions:** many packages contain completions, but fish and zsh do
not look for them in mise's folders. Add the folder of a globally installed tool
in your shell's configuration, for zsh before `compinit`:

::: code-group

```sh [zsh]
fpath=("$(mise where nix:ripgrep)/share/zsh/site-functions" $fpath)
```

```fish [fish]
set -a fish_complete_path (mise where nix:ripgrep)/share/fish/vendor_completions.d
```

:::

## Use a local flake {#flakes}

A flake is a folder with a `flake.nix` file. It describes packages, programs to run and development
shells (the tools and variables for working on a project), and names its inputs, usually nixpkgs.
`flake.lock` pins their exact revisions.

mise can evaluate, build, run, and open development shells from a `flake.nix`
in a local directory. If you don't have one yet, start with
[this example](#extensions). For a remote flake on GitHub or another host, clone the repository first.

You can use a flake in three ways:

- Set [`[flake]`](#project-flake) in `mise.toml` to make the flake's development
  shell part of the project's mise environment.
- Pass `--flake` to `mise exec`, `mise run`, or `mise env` to layer the flake's
  development shell on top of your project's `mise.toml` tools, environment,
  and tasks.
- Run [`mise nix`](/cli/nix.html) subcommands (`build`, `run`, `dev`, `eval`,
  `lock`, `update`) to work with the flake on its own, isolated from
  `mise.toml`.

`flake.lock` and `mise.lock` are independent. Updating one never rewrites the
other.

### Trust and Git visibility {#prepare-flake}

Before running any flake command in a local directory:

1. Stage flake files in Git. Inside a Git repository, a flake sees only files
   in the Git index, so run `git add` on `flake.nix`, `flake.lock`, and any new
   source files it imports.
2. Trust the project after reviewing its flake, since evaluating a flake runs
   project code:

   ```sh
   mise trust .
   ```

   If the flake is in a subfolder of a Git repository, trust the root of the
   repository instead, as the flake can use all of it. The error names the folder.

   Trusting the directory works even when the repository has no `mise.toml`. In
   [paranoid mode](/paranoid.html#config) for `config`, trusting a directory is
   not enough: add a `mise.toml` to the project and trust that file instead.
   See [Nix flake trust](/security.html#flakes) for full trust rules.

### Try the project's shell once {#try-flake}

In a reviewed checkout with a committed `flake.lock` and Node in the default
development shell, start at the directory containing `flake.nix`.

```sh
mise trust .
mise nix lock --check
mise exec --flake -- node -p process.execPath
```

The first command [trusts the project](#prepare-flake); for a flake in a
subfolder, name the root of the repository there. The second checks the
inputs without rewriting the lock. If it fails, [review the input
changes](#flake-lock) before proceeding. The third prints the Node executable
in the combined environment. The flake applies to this invocation only. For a
named shell, use
[`--flake=.#ci`](#flake-layer). To load it every time, configure
[`[flake]`](#project-flake).

### Lock and update flake inputs {#flake-lock}

mise evaluates flakes against the revisions pinned in `flake.lock`. If that
file is missing or does not match `flake.nix`, create or complete it with
[`mise nix lock`](/cli/nix/lock.html) and stage it in Git:

```sh
mise nix lock
git add flake.lock
```

`mise nix lock` keeps every already-locked input that still matches `flake.nix`.
To move all inputs, or only the ones you name (including nested inputs such as
`a/b`), to their newest revisions, run
[`mise nix update`](/cli/nix/update.html):

```sh
mise nix update
mise nix update nixpkgs
```

Pass `-n` (`mise -n nix lock` or `mise -n nix update`) to preview what changes
without writing `flake.lock`. In CI, verify that `flake.lock` matches
`flake.nix` without writing or downloading anything:

```sh
mise nix lock --check
```

Only `mise nix lock`, `mise nix update` and
[`mise deps upgrade nix`](/dev-tools/deps.html#nix-flakes) write `flake.lock`, and safe mode
refuses all three. Every other flake command leaves the checkout untouched. Keep
these limits in mind when locking with mise:

- Give each input an explicit URL such as `github:NixOS/nixpkgs/nixos-unstable`.
  mise does not look up short names in the flake registry. For `nixpkgs/nixos-26.05`,
  write `github:NixOS/nixpkgs/nixos-26.05`.
- There is no `--override-input` flag yet; pin a specific revision directly in
  its URL in `flake.nix`.
- Requests use HTTPS without credentials and, unless a proxy is configured,
  reach only public hosts (private repositories cannot be locked).
- mise cannot create or update the lock of a `gitlab:` or `sourcehut:` input yet.
  Lock those with Nix. mise can [use them](#input-hosts) once they are locked.

#### Where inputs come from {#input-hosts}

mise can evaluate and build flakes with inputs from GitHub, GitLab, SourceHut,
FlakeHub, Codeberg or any other public host: `github:`, `gitlab:`,
`sourcehut:`, `git+https:`, and archives and files with an `https:` URL. An
archive or file URL with a port, such as `https://example.org:8443/a.tar.gz`, doesn't
work yet. `git+https:` URLs with a port do.

mise downloads an input only for a [trusted](#prepare-flake) project, and only if
`flake.lock` pins it with a hash. A download that doesn't match the hash is an
error. After that, the input is in mise's cache and works offline. Going into a
folder with a [`[flake]`](#project-flake) shell never downloads anything. Some
commands, such as `mise exec` and `mise install`, [trust the config of the
project you run them in](/security.html#implicit-trust) without a question.

By trusting a project you also accept that its `flake.lock` chooses which
servers mise asks. Such a server, and any that it redirects to, sees your IP
address, which file you ask for, and mise's version. mise tells them nothing
else about you:

- It uses HTTPS only and sends no credentials: no tokens, cookies or logins from
  `.netrc`, even if you have some for that host. So private repositories don't
  work. A URL with a login, or with a parameter that could be a token, is refused.
- It refuses these addresses, also if a name or a redirect leads there:
  - private, local and reserved ones, such as `127.0.0.1`, `192.168.0.1` or `fd00::1`
  - your computer's own addresses, and all others in the address ranges of its
    network interfaces, even if they are public. This includes VPN interfaces and
    the address at the other end of a point-to-point connection. On Linux, mise can't
    see the other end if your address also has a broadcast address.

  Public addresses that your network reaches through a router or a VPN route,
  without being in the range of one of your interfaces, look like any other public
  address to mise. If it can't read the network interfaces, it doesn't connect.
  No setting allows a refused address. If it is in the range of an interface, the
  error names both.

- Behind an HTTP proxy, mise can't see which address the proxy connects to. So
  it then downloads only archives of a GitHub commit, as for `github:` inputs, and
  releases from `releases.nixos.org`. Git inputs from GitHub never use the proxy.
  If your computer can reach another host directly, add that host to `no_proxy`.
  `mise nix lock` does use the proxy, and the proxy then decides what it reaches.

mise unpacks large archives in its cache folder and not in memory. While it does, one
needs about twice its unpacked size there, and all inputs of a flake need at most 12 GiB
besides what stays in the cache. If less than 1 GiB of the disk would stay free, or mise
can't write there, it unpacks them in memory instead.

One archive may unpack to 3 GiB, and all inputs of a flake together to 6 GiB. In memory
it is 1 GiB and 4 GiB. If an input is too large for that, the error also says why mise
couldn't use the disk. A Git input may always have 1 GiB.

#### Separate pins below a dependency {#separate-pins}

A dependency can say in its `flake.nix` that an input of its own dependency
follows another one, for example `inputs.overlay.inputs.nixpkgs.follows =
"nixpkgs"`. After an override with Nix or `jdix`, `flake.lock` can pin a separate
nixpkgs there instead. Like Nix, mise uses the pin and warns:

```text
mise WARN  input 'dep/overlay/nixpkgs' of '~/src/app' is locked to 'github:NixOS/nixpkgs/<rev>', but the flake.nix of 'dep' has it follow 'dep/nixpkgs'. Run `mise nix update dep --flake /home/me/src/app` to update 'dep' and lock its inputs as declared
```

The `overlay` in this example may then use another nixpkgs than the author of
`dep` intended. Every command that evaluates the flake or uses its shell warns
once. In a terminal with `mise activate`, the prompt warns when it loads a
[`[flake]`](#project-flake) shell, and commands that reuse this shell don't
repeat it. A new terminal, another shell, or a changed `flake.lock` warns again.

Without the warning, mise does not use the pin: with `--quiet` or
`log_level = "error"`, commands refuse the lock and
[`mise activate`](#project-flake) leaves the shell out until a prompt can warn.
If your own `flake.nix` has the `follows`, a lock that differs from it is always
an error.

mise does not save an evaluation with such a pin, so commands evaluate the flake
again each time, except for a [`[flake]`](#project-flake) or
[`--flake`](#flake-layer) shell that has not changed.

### Use a flake dev shell in a project {#project-flake}

Name the flake's development shell in the project's `mise.toml`:

```toml
[settings]
experimental = true

[flake]
shell = "default"
```

Then trust the project, and prepare the shell once:

```sh
mise trust
mise install
```

`mise install`, `mise exec`, and `mise run` can
[trust the project themselves](/security.html#implicit-trust), without a
question. Read a flake from somebody else before you run them in its folder.

The first time can take minutes. In a terminal, one line shows what mise is doing, and
how many packages and megabytes it has so far. In CI, or if the output isn't a
terminal, mise prints such a line after 10 seconds and then more and more rarely.

From then on [`mise activate`](/cli/activate.html) loads the shell when you enter
the project and unloads it when you leave, and `mise exec`, `mise run`, and
`mise env` use it without a flag. [Shims](/dev-tools/shims.html) and
[command wrappers](/dev-tools/shims.html#command-wrappers) run their command with it
too, so editors and scripts that use shims get it. A `flake.nix` without
`[flake]` changes nothing.

| `shell`      | Development shell                                     |
| ------------ | ----------------------------------------------------- |
| `"default"`  | The default shell of the flake next to `mise.toml`    |
| `"ci"`       | The shell named `ci` of that flake                    |
| `"./nix"`    | The default shell of the flake in `./nix`             |
| `"./nix#ci"` | The shell named `ci` of the flake in `./nix`          |
| `false`      | None, also if a parent directory's config selects one |

**Precedence.** The project's `[tools]`, every `[env]`, and a task's own
variables win over the shell. The shell wins over tools from outside the
project, such as those in your global config, and over what your terminal
already had. So a project can take most of its tools from the flake and
override one in `mise.toml`.

**Only `mise install`, `mise exec`, `mise run`, `mise env`, and `mise shell`
evaluate, download, or build.** A prompt never does: it applies the shell as
last prepared. If there is none, or the flake changed since, mise says so once
and tells you to run `mise install`. Until then you keep the last working shell,
or an environment without it. A flake that does not evaluate and a missing
network therefore leave your terminal as it was. Commands that may not install
missing tools, because [`auto_install`](/configuration/settings.html#auto_install)
is off or because they run through a shim, behave like the prompt.

**mise runs none of the flake's code on entry.** It does nothing with the flake
before the project is trusted, and doesn't run the `shellHook`. It leaves out the
variables and functions it knows to make programs load code, such as `BASH_ENV`, `PAGER`,
and `LD_PRELOAD`, and applies any other. It lists what it left out when it prepares the
shell and when you enter the project. The variables for libraries, explained next, are
an exception: programs that you or your prompt start can load the shell's packages
through them. To run the hook, ask for it for one command with
[`mise exec --flake --hook`](#flake-layer).

<span id="flake-libraries"></span>

**Libraries of the shell's packages work.** With
`packages = [ pkgs.python3 pkgs.python3Packages.requests ]`, `import requests`
works in the shell. In a trusted project, mise sets these variables if every
directory or file in them is in a package of this shell:

| Language   | Variables                                                          |
| ---------- | ------------------------------------------------------------------ |
| Java       | `CLASSPATH`                                                        |
| Lua        | `LUA_PATH` and `LUA_CPATH`, also with a version, as `LUA_PATH_5_4` |
| Node.js    | `NODE_PATH`                                                        |
| Perl       | `PERL5LIB`                                                         |
| Python     | `PYTHONPATH`                                                       |
| R          | `R_LIBS_SITE`                                                      |
| Ruby       | `RUBYLIB` and `GEM_PATH`                                           |
| Tcl and Tk | `TCLLIBPATH`, `TCL_LIBRARY`, `TK_LIBRARY`, and as `TCL8_6_TM_PATH` |

While you are in the shell, the variable replaces your own value, as with `--hook`.

If one entry is anything else, such as a directory of the project, a relative path, or
an empty entry, mise leaves the whole variable out and lists it, and only `--hook` sets
it. To use a directory of the project, set the variable in `mise.toml`, where it
replaces the shell's:

```toml
[env]
NODE_PATH = "{{config_root}}/lib"
```

`;;` in `LUA_PATH` and `LUA_CPATH` is allowed. It stands for the places where Lua looks
without the variable, and these include the current directory. mise doesn't check
Bundler's variables, such as `BUNDLE_GEMFILE`, which only matter when you run Bundler.

mise checks the paths each time it sets the variable, and warns if one that it set
before is left out now. An activated terminal keeps its value until the next prompt. A
copy of project files in the Nix store, as in `PYTHONPATH = "${./src}"`, counts as a
package of the shell, so your edits there show only after mise has prepared the shell
again.

::: warning
Every program of these languages that starts in the shell looks in these packages, most
of them first, not only the shell's own programs. That includes tools of your system
and what your prompt runs. On Ubuntu, for example, even a mistyped command starts a
Python program, `command-not-found`.

- Such a program can load a module from the flake instead of its own, and can fail if
  that one doesn't fit.
- A package can have code that runs at every start: `sitecustomize` in Python,
  `strict` in nearly every Perl program, `rubygems` in Ruby, and `init.tcl` in Tcl.
- A root shell that keeps these variables runs that code as root. `sudo` normally
  removes them, but a container where you are root doesn't.

:::

<span id="flake-ld-library-path"></span>

**`LD_LIBRARY_PATH` needs `--hook`**, even if it only names the shell's packages. Many
Python flakes set it for packages with compiled parts. Without it, `import numpy` can
fail with `libstdc++.so.6: cannot open shared object file`. mise lists the variable as
left out. To set it for one command, if the shell has a `shellHook`:

```sh
mise exec --flake --hook -- python -c 'import numpy'
```

This is for the default shell of the nearest flake. For another one, name it, as in
`--flake='./nix#ci'`.

Shells from `mkShell` always have a `shellHook`. Without one, `--hook` applies nothing. Then
add an empty one to the shell, `shellHook = "";`, or set `LD_LIBRARY_PATH` in
[`[env]`](/environments/) yourself. From there it reaches every command in the project,
not just one.

mise doesn't set it by itself because it reaches every program that starts in the
shell, and system programs can stop working with the flake's libraries. With
`stdenv.cc.cc.lib`, `zlib`, and `openssl` in it:

- On Ubuntu 22.04 and 24.04 and Debian 12, `git` over HTTPS, `curl`, and `ssh` didn't start
  with a nixpkgs from December 2026, which is built for a newer C library.
- On Ubuntu 26.04, Fedora 45, and Arch Linux, everything tested worked with that nixpkgs.
  With nixpkgs 24.11, programs such as `cmake`, `node`, and `gdb` didn't start.

`--hook` has the same effect on system programs in that command.

Trust a project only if you would run its packages. `mise exec`, `mise run`,
`mise install`, `mise watch`, and `mise daemons start`
[trust the project themselves](/security.html#implicit-trust), without a question, and
in CI every project is trusted. In [paranoid mode's `config` category](/paranoid.html#config),
these variables need `--hook` even if every directory is in a package of the shell.

`MISE_FLAKE` selects a shell for a whole terminal, whatever project you are in.
It takes the same reference as `--flake` and, like it, goes
[on top](#flake-layer) of the mise environment. `MISE_FLAKE=false` turns
`[flake]` off. [`mise shell`](/cli/shell.html) sets it for you:

```sh
mise shell --flake          # the nearest flake's default shell
mise shell --flake=./nix#ci
mise shell --no-flake
mise shell --unset --flake  # back to what the project selects
```

`--flake` and `--no-flake` on a command win over `MISE_FLAKE`, which wins over
`[flake]`.

- `[flake]` belongs in a project's config. mise ignores it in global and system
  configs.
- Packages from a binary cache are on disk once for the shells of all projects,
  in `runtime/i` of mise's [Nix folder](#private-store). A shell with one more package
  only adds that one and what it needs. `NIX_STORE` names the folder that holds
  these and the shell's other packages, such as those that mise built.
- mise keeps each package as downloaded and a copy adapted to its folder. So on a file system
  that can't share the unchanged files between them, such as ext4, a shell takes about twice the
  size of its packages, which is often several gigabytes.
- A prepared shell keeps its packages on disk until its flake is gone or nothing
  used it for 30 days. The [cleanup](#cleanup) then removes them. If the flake is
  only out of reach, such as on a disk that isn't connected, they stay for those 30 days. If you prepare
  more shells than mise has room for, the ones that were prepared earlier can need another `mise install`.
- If you move mise's Nix folder or remove packages from it, commands prepare the shell again,
  and the prompt says that it is not prepared.
- Some flakes read or list a whole directory, such as `src = ./.`, or read their
  own Git revision. Commands compare the whole source for those on every run, and
  evaluate the flake again if it changed. If a commit changes such a shell,
  commands fail offline until you run `mise install` with a connection. The prompt
  can miss changes there. It also does not notice files you add to or remove from
  the Git index.
- A task with `sources` does not run again just because the shell changed, as
  with a tool that `mise.lock` updates. Add `flake.nix` and `flake.lock` to its
  `sources` if its outputs depend on the shell.
- In a Git project, a flake has a folder only while a tracked file in it exists.
  Commands notice when you delete the last one or bring it back, even if the folder
  itself stays. The prompt does not.
- Commands and tasks with [sandbox](/sandboxing.html) restrictions run without
  the shell, with a warning.

**What is checked when.** mise verifies every package of the shell when it
downloads or builds it, and all of them again on each `mise install`. Other
commands don't check the package files:

| Command                             | Evaluates the flake          | Checks the package files               |
| ----------------------------------- | ---------------------------- | -------------------------------------- |
| Prompt of `mise activate`           | Never                        | Never                                  |
| `mise exec`, `mise run`, `mise env` | If something it read changed | Only if they have to prepare the shell |
| `mise install`                      | If something it read changed | Always                                 |

Commands have to prepare the shell if it is another one than before, if
[`nix.local_builds`](/dev-tools/backends/nix.html#nix.local_builds) changed or mise was
updated, and with `--hook`. A flake that fetches sources which `flake.lock` doesn't
have is evaluated by every command that compares the source.

If a program of the shell stopped working, for example after a disk error, run
`mise install`. It finds files that changed and gives the shell new copies. Changed
files that shells share stay until no shell uses them. Those of a shell's own copy
can be replaced right away, also under an open terminal. A package that mise built
itself is built again if its files are missing or not as they were after the build.
Offline that isn't possible, so mise stops and says so.

An edit that doesn't change the shell, such as one in a README, doesn't prepare
it again. The shell is the same if the evaluation gives the same derivation (Nix's build recipe), so
this also covers everything that the shell takes from the project. `mise install`
after such an edit checks all files, but doesn't build or download the packages again.
If the edit does change the shell, it builds only the packages whose derivation is
new. To build all packages again that are not in the cache, run
`mise install --force`, which also reinstalls the project's tools. After an update of
mise, the first edit builds them again, too.

Packages that `mise nix run` or `mise nix build` built from the same flake aren't built
again for the shell, and the other way round. The same goes for the flake's other
shells. mise checks every file against its hash from the build first, and takes nothing
that another version of mise built. Other projects, other flakes in the same project and
`nix:` tools with `build = true` build for themselves. So does a command with
`--go-vendor`, but others can use what it built.

`mise install --force` builds only the shell in `[flake]` again. A package that you run
with `mise nix run` keeps its own finished build until you next change the project, and
another shell until you change that shell. After that, they take what the shell has, and
mise builds the rest of their packages again once if no cache has them.

### Add a flake dev shell to one command {#flake-layer}

<span id="add-the-development-shell-to-your-commands"></span>

Pass `--flake` to `mise exec`, `mise run`, or `mise env` to evaluate the
nearest flake's default development shell in a sandbox and layer its exported
variables and `PATH` on top of your project's mise environment:

```sh
mise exec --flake -- node --version
mise run --flake test
mise env --flake
```

To select a named shell or another local directory, pass the flake reference
after `=`:

```sh
mise exec --flake=.#ci -- node --version
```

The `=` is required; a space-separated flake reference after `--flake` is
rejected so it is not confused with the command to run. Pass `--no-flake` to
explicitly run without a flake development shell.

Where both the flake and `mise.toml` provide a variable or executable, a flake
selected this way wins. One that [`[flake]`](#project-flake) selects is below the
project's own tools and variables instead.

By default, mise runs `stdenv` setup in the sandbox and skips the flake's
`shellHook` (and drops shell-code variables such as `BASH_ENV` and mise trust
variables such as `MISE_PARANOID`). [Library paths](#flake-libraries) such as
`PYTHONPATH` are set if they only name the shell's own packages. To run `shellHook` on the host before your
command, pass `--hook` to `mise exec`:

```sh
mise exec --flake --hook -- mise run test
```

The next command with the same `--flake` uses the shell again if nothing that it
depends on changed. As with [`[flake]`](#project-flake), it then evaluates,
downloads, and checks nothing except that you trust the project. A flake that depends
on its whole folder or its Git revision is still evaluated each time, but if that
gives the same shell, mise uses it as it is. With `--hook`,
every command prepares the shell. What `--flake` prepares changes nothing for the
project's `[flake]` or your prompt. It is kept until its flake is gone or no command
used it for about 7 days, and it makes room for the shells of `[flake]` first. If a
program of it stopped working, run `mise install` in the project, or in one whose
`[flake]` selects a shell of that flake. The next command then checks all of the shell's files, unless the install did.

Only `mise exec` accepts `--hook`. The hook runs in Bash on the host with your
permissions and files, and trusting the project is enough to run it (in
paranoid mode's `config` category, mise displays the hook and asks you to
approve it on a terminal whenever its text changes). When you wrap `mise run`
as above, the task runs inside the hook's environment beneath the project's
`[tools]` and `[env]`.

### Run standalone flake commands {#mise-nix-commands}

<span id="work-with-the-flake-alone"></span>

The `mise nix` commands operate on the flake alone. A `mise.toml` next to the
flake does not add its `[tools]` or `[env]` to the command, even if you run it
from an activated mise shell.

| Command                                   | Purpose                                                                  |
| ----------------------------------------- | ------------------------------------------------------------------------ |
| [`mise nix build`](/cli/nix/build.html)   | Build a package and print the path to a private copy of its output       |
| [`mise nix run`](/cli/nix/run.html)       | Run a flake app                                                          |
| [`mise nix dev`](/cli/nix/dev.html)       | Run a command inside a sandboxed development shell (alias `develop`)     |
| [`mise nix eval`](/cli/nix/eval.html)     | Resolve a package, app, or dev shell to its store paths without building |
| [`mise nix lock`](/cli/nix/lock.html)     | Create or complete `flake.lock`, or verify it with `--check`             |
| [`mise nix update`](/cli/nix/update.html) | Update all or named inputs in `flake.lock`                               |

Common examples, for a flake that has these packages and shells:

```sh
# Build the default package and keep a ./result symlink
mise nix build -o result

# Select a non-default output (--output replaces Nix's ref^out syntax)
mise nix build '.#zlib' --output dev

# Run the default app with arguments
mise nix run . -- --help

# Run tests inside a disposable writable snapshot of the flake
mise nix dev --snapshot -- make test

# Inspect a development shell's resolved derivation and outputs as JSON
mise nix eval '.#ci' --dev-shell --json
```

Key behavior differences to keep in mind:

- `mise nix build` prints an absolute path to a private copy under mise's Nix
  root and does not create `./result` unless you pass `-o` / `--out-link`.
  Outputs without a tracked `--out-link` are eligible for automatic cleanup
  after seven unused days (see [Remove tools and reclaim space](#cleanup)).
  After an update that changes how mise relocates packages, the next build
  prints a new path once: mise relocates the output again from the originals it
  kept, without building again. It downloads only a flake input that a local
  build needs and that is no longer cached. The earlier copy stays in place. If
  a local build can't be relocated again, because an original is missing or
  there is too little space, mise warns and prints the earlier path, after
  checking that this copy hasn't changed. If mise finds that an original is
  damaged, or the disk has no room even for a new folder, it stops with an error.
- `mise nix run` runs the app on the host with your permissions in the current
  directory. On Linux, pass `--sandbox` to run it inside Bubblewrap with
  original `/nix/store` paths and no checkout, host environment, or network
  access.
- `mise nix dev` isolates the command in a sandbox with a temporary home and no
  network. On Linux (Bubblewrap), the checkout is mounted read-only,
  `--shell-hook` runs `shellHook` inside the sandbox, and `--with-packages`
  mounts locked Nix `[packages]` from `mise.toml` read-only for `pkg-config`
  and CMake. On macOS (Seatbelt), the command has no live checkout or stdin and
  its output is buffered until exit. Pass `--snapshot` on either OS to give the
  command a fresh writable copy of the evaluated flake source whose changes are
  discarded on exit. Use `mise exec --flake` for everyday interactive work in
  your checkout.
- Programs that nixpkgs makes with `buildFHSEnv` start a Bubblewrap sandbox of
  their own, which does not work inside the one of `mise nix dev`. Run them with
  `mise exec --flake` or `mise nix run`. Where the system restricts unprivileged
  user namespaces, as Ubuntu 24.04 and later do by default, such a program may
  be refused there too, because it brings its own Bubblewrap.
- `mise nix eval` caches its evaluation result and reuses it until an input
  changes (evaluations that import generated files or fetch extra sources run
  again each time).

### Local builds, approvals, and offline replay {#local-builds}

Like Nix, `mise nix build`, `mise nix run`, `mise nix dev`, and `--flake`
download every available object from `cache.nixos.org`, fetch uncached fixed
outputs (such as source tarballs) over HTTPS and verify their pinned hashes,
and build remaining derivations locally in a sandbox with no network,
credentials, or home directory (Bubblewrap on Linux, Seatbelt on macOS). Before
starting, mise lists what it plans to download and says how many packages it
builds. From 20 downloads on it only gives the numbers, and `--verbose` shows the
list. It always names a builder that gets network access to download something with
a pinned hash. From 100 builds on it warns that they can take hours. Press Ctrl+C to
stop them. mise then doesn't keep what it has built, so the next run starts again.
It doesn't keep the finished builds either if a later one fails. A common reason for
so many builds is a flake with its own binary cache in `nixConfig`: mise ignores that
setting and uses only `cache.nixos.org`. Once the builds start, mise names each build
as it starts. A build that runs for long shows
the last line of its output from time to time. If a build fails, mise shows the
last lines and where the whole log is. To see all output, use `--verbose`. mise
only gets the first 64 KiB of a line, and says so where the rest is missing.

Sources that only a Git server has, such as those of `fetchgit`,
`fetchFromGitHub` with submodules, or Git dependencies in a `Cargo.lock`, are
fetched with Git's own protocol over HTTPS. The server must be public: mise sends
no login and, unless a proxy is configured, reaches only public addresses for
them. Behind a proxy, the proxy decides what it reaches.

There is one exception to the missing network: dependencies that mise cannot
download itself, such as npm packages, are downloaded by their own builder and
checked against their pinned hash. For these builders:

- Linux needs the device `/dev/net/tun` and the `ip` command of iproute2.
  Containers often lack both: start Docker or Podman with
  `--device /dev/net/tun` and install the package `iproute2` (`iproute` on
  Fedora).
- They use a proxy only if it is set in a variable such as `https_proxy`, not
  the proxy from the macOS system settings. They cannot reach a proxy on this
  machine (`localhost`), so mise refuses to start the builder with one.
- mise refuses to start a builder that may run Go if your Go settings name
  private modules, for example with `GOPRIVATE`, because it could send their
  names to public servers.

To forbid local builds and only install from the signed cache, pass `--no-build` or set
[`nix.local_builds`](/dev-tools/backends/nix.html#nix.local_builds) to `false`:

```toml
[settings]
nix.local_builds = false
```

mise then runs no builder, and doesn't download fixed outputs such as source
tarballs that the cache lacks. It still downloads what it needs to evaluate a
[trusted](#prepare-flake) flake, much like Nix with `--max-jobs 0`:

- The inputs in `flake.lock`.
- Sources that the flake's code pins by hash, for example with
  `builtins.fetchTree`, `builtins.fetchTarball` or `builtins.fetchurl`.
- Git repositories on github.com, gitlab.com, codeberg.org and git.sr.ht that it pins by a full
  commit, with `builtins.fetchGit`. The commit ID, a SHA-1 hash, covers every file and submodule.
  Git LFS files stay pointers. With `lfs = true`, mise refuses the source without a request.

It doesn't download [files from derivations](#pinned-files-in-evaluation) then.

Unlike Nix, mise then refuses GitHub's archive of a commit without a `narHash`, as in
`builtins.getFlake "github:owner/repo/<commit>"` or `builtins.fetchTree` with
`type = "github"`, because it can't be checked against the commit. If an earlier run without
this limit, in any project, has recorded the archive, mise uses that copy. To get the same
commit from GitHub without a hash, use `builtins.fetchGit`.

The flake's code chooses the hosts for these downloads, and its URLs can contain what it
reads from the project. mise can check a source only after the download.
Some commands, such as `mise exec`, `mise run` and `mise install`,
[trust a project](/security.html#implicit-trust) with `[flake]` in its `mise.toml` themselves, and
so do most mise commands that you type at a terminal. They download such sources even if you never
ran `mise trust` there. [Paranoid mode](/paranoid.html#config) for `config` prevents this.
To download nothing at all, use `MISE_OFFLINE=1`.

#### Files that a flake reads during evaluation {#pinned-files-in-evaluation}

Some flakes read a file that a derivation downloads, such as the list of Rust versions that
fenix uses. If the flake pins the SHA-256 or SHA-512 hash of that file, mise downloads it for a
[trusted](#prepare-flake) flake without asking, on Linux and macOS. The file must have that hash.
mise uses HTTPS only, sends no credentials, never connects directly to an address in a private
network, and runs no code to get the file. The flake chooses the hosts, and the URL can contain
what it reads from the project.

This covers `builtin:fetchurl` and `fetchurl` of nixpkgs without a script of the flake's own. All
other outputs that a flake reads need the option below, also unpacked archives such as those of
`fetchFromGitHub`.

Some flakes require explicit opt-in flags because they build generated evaluation
inputs or fetch additional external sources:

- On Linux, `--build-import <DRV^OUTPUT>` allows downloading or building one generated import
  during evaluation for this command only. `[flake]` and `--flake` can't use a
  flake that needs one yet. Use `mise nix dev` with this option instead.
- `--allow-shallow-git <PIN>` authorizes a verified shallow Git tree for
  evaluation or local builds.
- `--public-go-module`, `--public-go-sum`, `--go-vendor`, and `--go-toolchain`
  limit a build to a list of [Go modules](#go-modules) that you reviewed.

See [`mise nix build`](/cli/nix/build.html) and
[`mise nix dev`](/cli/nix/dev.html) for the exact flag syntax.

#### Go modules {#go-modules}

A package written in Go needs the source code of its modules. If the cache does not have
them, mise downloads them from `proxy.golang.org`, the public Go proxy, when it builds a
package or a shell of a flake in a project that you trust. It does not ask, but says so:

```text
getting 85 Go modules from proxy.golang.org, which learns their names. GOPRIVATE keeps names private
```

- **What is sent:** the name and version of each module, to `proxy.golang.org`. For large
  modules it redirects mise to its storage at `storage.googleapis.com`, which learns them too.
  mise sends no login and none of your code, and a flake can't choose another server.
- **What is checked:** the modules have to match the hash in the flake. If they don't, the
  build stops. If the hash is missing or empty, or `lib.fakeHash`, mise asks for no module. mise
  can't tell you the right hash either. Get it with Nix, which prints it as `got:`, or commit the
  folder that `go mod vendor` writes and set `vendorHash = null`. One module can have up to
  500 MB, and those of one build 4 GB together.

::: warning
If your project uses private modules, tell mise their names with `GOPRIVATE`. Otherwise their
names go to `proxy.golang.org` like all others.
:::

```toml
[env]
GOPRIVATE = "github.com/my-company/*,git.example.com"
```

If a build needs a module that is private, it stops before mise sends any name. mise can't
download private modules itself. The build also stops if `GOPROXY` names another proxy first,
or `off` or `direct`.

mise reads `GOPRIVATE`, `GONOPROXY` and `GOPROXY` from your environment, from the file that
`go env -w` writes, and from the `[env]` of every mise config that applies to the project or
to the folder you are in, including your own. Each config and dotenv file counts by itself, and
each has to allow a module. So a project can keep more names private than you do, and a folder
more than its project, but neither can turn off what is set elsewhere. A `default` in `[env]`
doesn't count if you have a value in your environment. Variables that the flake sets for its shell
never count.

If mise can't be sure, it downloads no module and says why:

- **A setting that it finds but can't read,** for example since it can't be decrypted, stops the
  build. In a dotenv file, that is also one next to a broken line or a value over several lines.
  So does a URL or a clone address in `GOPRIVATE` or `GONOPROXY`. The message says what to
  write instead.
- **A place that could have a setting** stops it too, unless you set `GOPRIVATE` or `GONOPROXY`
  yourself, in your environment or with `go env -w GOPRIVATE=<PATTERNS>`. Use `none` if no module
  is private. Such places are:
  - a dotenv file that can't be read
  - a [plugin in `[env]`](/environments/#plugin-directives) that is not installed or needs tools
    that are not installed
  - a plugin or `_.source` script, if another entry or file has Go settings too
  - `_.file`, `_.source` and plugins with `MISE_NO_ENV=1` or in safe mode
  - the `[env]` of a mise config or a flake shell that sets any `MISE_*` or `XDG_*` variable except
    `XDG_DATA_DIRS`, or changes `HOME`. That can hide your config from a mise in a task, a flake shell
    or an activated shell. The same goes for removing one that decides which configs mise reads.
  - a project's [`.miserc.toml`](/configuration.html#miserc) that can hide configs or gives another
    meaning to an environment that you chose, and one that can't be read. Your own
    `~/.config/mise/miserc.toml` may do that.
  - a mise config, `.env` or `.env.*` file that mentions Go settings, but that nothing loads here:
    in your mise config folder, the project or a folder above it. One example is
    `mise.work.toml` without `MISE_ENV=work`.

A mise that another mise starts, in a task, a hook or `mise x` for example, downloads no module if
your own Go settings were changed or hidden for it, as by the `env` of a task or
[`deny_env`](/sandboxing.html). It notices by a fingerprint of them in the variable
`__MISE_USER_GO`. A task that you run on another machine with
[`mise run --on`](/tasks/remote-execution.html) doesn't get it. A mise there has only the Go
settings of that machine and of the config files that mise sends, so set `GOPRIVATE` there too.

What mise can't notice, so keep these names private in your environment or with `go env -w`:

- With `MISE_NO_CONFIG=1`, another `MISE_CONFIG_DIR` and the like, mise doesn't read what your mise
  config has. It notices if the `[env]` of a mise config sets one of these, but not if a task or
  `deny_env` changes it. All of this is against accidents: a project that you trust runs with your
  rights and can always change your settings.
- After `eval "$(mise env)"`, mise can't tell which variables were yours before. A project's
  `GOPRIVATE` then replaces the one of your environment, but not the one of `go env -w`, unless
  the project's has a value. Use `mise activate` or `mise x` instead.
- With `age.strict` or `sops.strict` off, a value that can't be decrypted is missing without an
  error in the `env` of a task, or if `GOPRIVATE` only refers to it in a template with a default.
- Some packages download with [a builder that has network access](#local-builds). It doesn't
  see your mise config. If only a mise config keeps names private, mise doesn't start one whose
  name, script or inputs mention Go, but it can miss a Go that none of these mention.

To allow only modules that you reviewed, name each with `--public-go-module` in `mise nix
build`, `run` or `dev`. Then mise asks for no others, and stops if the build needs one. This
is for modules that a flake fetches one by one, as gomod2nix does. nixpkgs' `buildGoModule`
gets all modules of a package at once: leave the option out, or use `--go-vendor`.

`--no-build`, `nix.local_builds = false` and offline mode download no modules, and neither
does entering a folder with `mise activate`.

#### Replay and offline use {#offline-replay}

Every downloaded cache object, fixed output, and recorded receipt is verified
fail-closed against its signature and hash. After one successful online run,
the same command works offline with `MISE_OFFLINE=1` (repeat any approval flags
you used online). Offline mode reuses cached evaluations, signed receipts, and
earlier local builds, but cannot plan new builds that have not run online yet, or
builds of old sources that [cleanup](#cleanup) removed.

Without `MISE_OFFLINE`, mise asks `cache.nixos.org` whether it has a signed copy
of a package before it uses your own build of it. If the cache can't be reached
or can't answer now, `mise nix build` and `mise nix run` verify and use the
finished build with a warning. They don't start a new build then. A refused
request, a wrong signature or certificate, or a damaged file is still an error,
and `--no-build` never uses your own builds.

Flake downloads honor the same [HTTP proxy settings](/faq.html#how-do-i-use-mise-with-http-proxies)
as other mise downloads and verify each download against its pinned hash. Most
inputs that are not GitHub archives [need a direct connection](#input-hosts).

#### Limits for one evaluation {#evaluation-limits}

mise stops the evaluation of a flake that needs too much work or reads too many files.
The limits are high enough for almost every dev shell, and most need under 2 GiB of memory.
A flake written to use much memory can reach about 6 GiB before mise stops it, so only
[trust a project](/security.html#configuration-trust) that you would run code from.

If several mise commands evaluate flakes at once, they wait for each other unless there is
enough free memory: 2 GiB for each. A container without a memory limit of its own evaluates
one at a time, because it can't see whether a limit around it applies. This is per user.
After a minute, a command stops waiting and evaluates too. A flake that hasn't changed is
mostly not evaluated again, and then nothing waits. mise can't save an evaluation that
downloads sources itself or needs a generated import, so that one runs each time.

No option raises the limits. `--large-eval`, which did, is still accepted and has no effect.

## Store management {#store-management}

### Private store and relocation {#private-store}

By default, mise keeps Nix objects in a private directory owned by your user,
either `~/.local/share/mise/nix` or `~/.mpkg`, and relocates downloaded
binaries so they run without `/nix/store`. mise chooses the shorter `~/.mpkg`
path automatically when your data directory path is too long for ELF path
relocation. In a project whose config has `nix:` tools, `nix:` packages or `[flake]`, [`mise doctor`](/cli/doctor.html)
shows which folder it uses, the free space there, and whether something is wrong with it.

If your home directory path is still too long for a package closure, mise tells
you to set `MISE_NIX_ROOT` to a shorter private directory you own outside `/nix`
and outside mise's data, config, and state directories (for example, `/mise` on
a single-user machine):

```sh
sudo install -d -m 700 -o "$(id -u)" /mise # on Linux
export MISE_NIX_ROOT=/mise
```

Keep `MISE_NIX_ROOT` set to the same directory for future commands and
uninstalls. mise never runs automatic cleanup, `mise nix store gc`, or
`mise nix store repair` on a custom `MISE_NIX_ROOT`.

### Optional `/nix/store` without relocation {#system-store}

If you do not have Nix installed and want `mise nix dev` to use inputs at their
original `/nix/store` paths, you can let mise create a `/nix/store` owned by
your user:

```sh
mise nix store setup --dry-run
mise nix store setup
mise nix store status
```

On Linux, setup creates `/nix` and `/nix/store` owned by your user. On macOS,
it creates a hidden, case-sensitive APFS volume mounted at `/nix` via
`/etc/synthetic.conf` and `/etc/fstab`. Setup prints each `sudo` command, asks
before running it, refuses any `/nix` owned by an existing Nix installation or
another user, and enables [`nix.system_store = true`](/dev-tools/backends/nix.html#nix.system_store) in
your global config.

On macOS, `mise nix dev` then runs without copying or re-signing its inputs, unless
it builds some of them locally. Keep these caveats in mind:

- Shells from [`[flake]` or `--flake`](#flake-layer) download into `/nix/store`
  too, but still run from a relocated copy in mise's private folder. For them the
  setting saves neither time nor space.
- `mise nix build`, `mise nix run` and installed `nix:` tools
  (`mise install nix:<tool>`) still use mise's private store and relocate what
  they run or publish. On Linux, `mise nix run --sandbox` uses `/nix/store`.
- Receipts are stored per store, so an offline shell that previously ran from
  the private store needs one online run after switching to `/nix/store`.
- If `nix.system_store = true` is set when `/nix/store` is not ready, commands
  that use it fail rather than falling back silently.

To remove a mise-created `/nix/store` and unset `nix.system_store`:

```sh
mise nix store teardown --dry-run
mise nix store teardown
```

On macOS, the empty `/nix` mountpoint disappears on the next reboot.

### Remove tools and reclaim space {#cleanup}

<span id="remove-tools-and-free-space"></span>

#### Free space now {#cleanup-now}

To remove a tool and free its space:

```sh
mise unuse nix:jq
mise nix store gc --now
```

`mise unuse` takes the tool out of `mise.toml`. If no other project that mise knows needs it, mise then
asks whether to uninstall it. If you say no, it only stays installed. mise knows a project once it has
loaded its config; another one just installs the tool again.
`mise uninstall nix:jq@1.8.2` keeps it in `mise.toml`, so mise can install it again. Both leave
the packages in mise's store, since other tools can share them. The second command deletes those that
nothing uses. `mise nix store gc --now --dry-run` only lists them, most with their size. Installed
tools can share files with them, so less can become free.

If you have deleted a project with a flake, the same command frees all that only this flake used. On a
Mac that is often 2.5 GB or more, even for a shell with a single small tool, as nixpkgs adds a compiler
and Apple's SDK. First close terminals, editors and daemons that you started from its shell, or from a
tool that you uninstalled: their programs can stop working.

`--now` also removes:

- every output of `mise nix build` without an `--out-link`, even one that you just built
- old local builds, except the last one of each project
- what `mise nix dev` and `mise nix run` downloaded, so their next start may need the network

These stay:

- what installed tools, prepared shells and existing projects need
- a shell used with `--flake` in the last 7 days, while its flake is there
- a shell of `--hook`, and one that a new version of the flake replaced, for a day after their last
  use, as open terminals can still use them
- the shell and builds of a project if mise [can't tell that it was deleted](#deleted-projects), until
  nothing has used them for 30 days
- outputs of `mise nix build` from mise versions that kept no record of them
- the sources of nixpkgs (about 210 MB for each version) and saved evaluations in mise's
  [cache folder](/cache-behavior.html), until `mise cache clear`

The command stops with an error while another mise command or a program in a flake shell is running.

#### Remove everything from Nix {#remove-everything}

This keeps mise and your other tools:

1. Run [`mise doctor`](/cli/doctor.html) in a project that uses Nix. It shows which
   [Nix folder](#private-store) mise uses.
2. Uninstall every `nix:` tool that `mise ls` shows, for example with `mise uninstall --all nix:jq`.
   Remove them, `[flake]`, and the `nix:` entries of `[packages]` and of `packages` in tasks from your
   config files. Otherwise mise installs them again.
3. Close the programs and shells that came from them, and let other mise commands finish.
4. Delete the folder and mise's cache. By default, the folder is one of the two in the commands below,
   or both. Before you run them:
   - If you set `MISE_NIX_ROOT` or `MISE_DATA_DIR`, use the folder that `mise doctor` showed instead.
   - If you use more than one mise data directory, look at `~/.mpkg/.mise-data`. It names the one that
     `~/.mpkg` belongs to. If that isn't the one you are removing, leave `~/.mpkg` out of both commands.

   The files are read-only, so `rm` alone fails:

   ```sh
   chmod -R u+w ~/.local/share/mise/nix ~/.mpkg
   rm -rf ~/.local/share/mise/nix ~/.mpkg
   mise cache clear
   ```

If you ran `mise nix store setup`, also run [`mise nix store teardown`](#system-store). To remove mise
itself with everything that it installed, use [`mise implode`](/cli/implode.html).

#### Automatic cleanup {#automatic-cleanup}

mise also cleans up by itself, after it installs, removes or builds something from Nix, and before a
flake's shell or program starts. It removes what nothing has used for 7 days, a little at a time to
keep commands fast:

- **Packages of removed tools:** up to 8 per store and day. The first cleanup after you remove a tool
  only notes which packages are unused, so it usually frees nothing.
- **Outputs of `mise nix build`:** up to 8 a day. Use `-o` / `--out-link` to keep one; a printed path,
  or a symlink you created or moved yourself, is not tracked.
- **Local builds:** up to 8 old ones. mise keeps the sources, tools and libraries of each local build,
  often several gigabytes, and every change to a project makes another set (for a development shell,
  every change of the shell itself). A set goes if you have since used a build of the same package or
  shell from other sources, or if the project's folder is gone. While the project is there, the build
  you used last stays, and so does one whose output has a tracked `--out-link`. If you go back to
  sources whose set is gone, mise downloads and builds them again, also after you move or rename a project.
- **[Flake shells](#flake-layer)** of deleted projects, and those without a project, such as of
  `mise nix dev`.
- **Packages that mise downloaded for flakes.** mise keeps each as the binary cache sent it, beside the
  copy that a shell, program or build output uses, to set that up again without a network. They go once
  nothing that needs them was used for 7 days. Those of prepared shells and of outputs that are still
  there stay.

mise deletes shells and their downloads for only about 0.2 seconds a day. On a busy disk that can be a
single package, so after a large project this can take months.
[`mise nix store gc`](/cli/nix/store/gc.html) does all of the above on demand, with the same 7 days, but
for up to 32 packages of removed tools per store, and for everything else at once. With `--dry-run` it
only counts the packages and lists the rest. `--now` [skips the 7 days and the limit](#cleanup-now). Set
`MISE_NIX_AUTO_GC=0` to disable the automatic cleanup.

<span id="deleted-projects"></span>

**Deleted projects.** If a project's folder may only be missing because its disk isn't connected, mise
keeps its shell and builds until nothing has used them for 30 days. The same goes for a deleted project
if a restart changed the numbers of your disks, or if only mise 2026.12.23 or older used it. But if you
mounted a folder of the same disk there, mise takes the project for deleted. Local builds that mise
2026.12.21 or older made stay until a newer mise uses them again.

**File systems.** Cleanup of packages needs a store on ext4, XFS, Btrfs, ZFS, F2FS, tmpfs or APFS. On
another one, such as NFS or the overlay of a container, `mise nix store gc` stops with an error, and the
automatic cleanup only removes old build outputs and local builds. Tools install and run there as usual,
but unused packages stay on disk. In a container, put mise's data directory and `~/.mpkg` on a volume.

#### After an interruption or damage {#cleanup-blocked}

If mise is killed, or the computer loses power, while a Nix build, program or shell runs, mise
can't know whether parts of it still run and use the store. Cleanup then stops until you delete
the file that the error names. Before you do, close every program that mise started from the Nix
store and let other mise commands finish, or restart the computer.

After a restart, mise ignores and removes such a file by itself, but only if it is certain that
it's still the same computer and that the store is on a local disk (ext4, XFS or APFS). It is
not certain in most containers, on a network or shared folder, without a valid
`/etc/machine-id` on Linux, or for a file that an older mise left. Delete the file yourself then.

If a file like this is older than a day and no mise command uses the store, mise warns about it
at most once a day.

On Linux, Ctrl+C, `SIGTERM` and `SIGHUP` end a build in order. mise then removes the file if it can
confirm that everything has ended. Otherwise the file stays, and you clear it as described above. On
macOS this works for builds: they end, their folders in `/tmp` go, and mise looks for processes that
are still in the sandbox of a build. The file stays if there is one, also of another mise. A second
signal exits without waiting for the build.

`mise nix run` passes `SIGTERM` and `SIGHUP` on to the program and waits until it has ended,
however long that takes. So does `mise nix dev` on Linux. If the program ignores the signal, send
it again to make mise exit without waiting (`SIGHUP` only after a second). The file then stays.
Closing the terminal ends both in order as well. If the program leaves something running in the
background on Linux, mise removes the file once that has ended too.

For programs and shells on macOS, the file always stays after such a signal or a closed terminal,
because mise can't be sure there that everything the program started has ended. This is the case for
`mise nix run`, and for `mise nix dev` with your own `/nix/store`. `mise nix run` prints the command
that deletes the file, and `mise nix store gc` prints it too. After a restart, mise removes the file
by itself as described above. The copy of the program that `mise nix run` made stays as well, in the
folder that it names. mise doesn't remove that folder later, so delete it when nothing uses it any
more.

If the receipt of an installed tool is missing in mise's store, the cleanup keeps the tool and every
package that it may need, removes the rest, and warns with the command that repairs it. If mise doesn't
know whether something uses a copy of a tool, it keeps the copy and its packages too, and names its path.

A damaged package doesn't stop the cleanup. It stays with everything it needs, the rest is
removed as usual, and a warning names it and says [what to do](#repair). The same happens to
a package that only a newer mise can check. If mise can't tell what is still needed, for example
because it can't read a file of a damaged package or a record of the store, it removes nothing
and stops with an error.

If mise can't read its record of a flake shell, because the file is damaged or a newer mise
wrote it, mise warns at most once a day and says what to do. What the record may be for stays.

### Repair damaged objects and receipts {#repair}

Tool installs hard-link files that relocation left unchanged directly from
mise's Nix store, so editing an installed file in place modifies the store
object too. When mise detects a damaged store object, it stops and names
[`mise nix store repair`](/cli/nix/store/repair.html):

```sh
mise nix store repair /nix/store/...
```

Stop other mise commands first. `repair` sets the damaged object aside and
lists every installed tool that shared its files so you can reinstall each one
with `mise install --force <tool>@<version>`.

If another package in the store still needs the damaged one, reinstall the tools that use it
right after the repair. Until then, `mise nix store gc` stops with `missing store object`.

Similarly, when a cached signed flake receipt fails verification, mise leaves
the receipt untouched and refuses to fall back silently. Clear it explicitly
with [`mise nix store forget-receipt`](/cli/nix/store/forget-receipt.html)
using the selection from the error message so the next online run substitutes
and records a fresh receipt:

```sh
mise nix store forget-receipt output:/nix/store/...
```

## Settings and environment variables {#settings}

<script setup>
import Settings from '/components/settings.vue';
</script>
<Settings child="nix" :level="3" />

### Environment variables {#environment-variables}

In addition to the setting variables listed above (`MISE_NIX_LOCAL_BUILDS`,
`MISE_NIX_PREFER`, and `MISE_NIX_SYSTEM_STORE`), mise reads these variables:

| Variable           | Values / format                         | Effect                                                                                                                                                                                      |
| ------------------ | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `MISE_NIX_ROOT`    | Absolute directory outside `/nix`       | Moves mise's private Nix store to a shorter path for ELF relocation; disables automatic GC, `mise nix store gc`, and `repair` on it.                                                        |
| `MISE_NIX_AUTO_GC` | `0` (disable) or `1` / `true`           | Controls automatic cleanup of unreferenced store objects, untracked `mise nix build` outputs and old local builds.                                                                          |
| `MISE_NIX_INDEX`   | Unset (default), `hosted`, or `nixpkgs` | Unset tries the hosted `nix.jdx.dev` catalog first, then embedded `nixpkgs`. `hosted` uses the catalog, or an entry locked from `nixpkgs`; `nixpkgs` evaluates embedded `nixpkgs` directly. |

## Troubleshooting {#troubleshooting}

| Symptom                                       | What to check                                                                                                                                                                  |
| --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Experimental feature error                    | Enable experimental mode with `mise settings experimental=true`.                                                                                                               |
| Missing or stale `flake.lock`                 | Run `mise nix lock` (or `mise nix update` to refresh pinned inputs) and stage it with `git add flake.lock`.                                                                    |
| Flake cannot find a newly created file        | Inside a Git repository, flakes see only tracked files; run `git add` on `flake.nix`, `flake.lock`, and imported files.                                                        |
| Flake rejected as untrusted                   | Review the flake and run `mise trust .` (in paranoid `config` mode, add and trust a `mise.toml` instead).                                                                      |
| Linux dev shell or local build fails to start | Install Bubblewrap: see [requirements](#requirements). If it doesn't work here, `mise doctor` warns about it, but only in a project that selects a flake shell.                |
| Unfree or uncached `nix:` package             | Let mise [build it](#build-tools) with `build = true`, or use another [backend](/dev-tools/backends/).                                                                         |
| Broken or insecure `nix:` package             | Use another [backend](/dev-tools/backends/).                                                                                                                                   |
| Path too long / `prefix cannot fit`           | Set `MISE_NIX_ROOT` to a short private directory you own outside `/nix` and mise's directories (for example `/mise`).                                                          |
| Tool cannot find files in its own `share`     | Installs from mise 2026.12.20 and earlier link only `bin`. Run `mise install nix:<tool>` once to add the other folders. It doesn't reinstall.                                  |
| `other users can write to` a folder           | A Nix store needs parent folders that only you or root can change. Run the `chmod` from the message, or use a folder elsewhere.                                                |
| No space left                                 | Run `mise nix store gc --now` to delete what nothing uses, also of deleted projects. It can't clean up a [`MISE_NIX_ROOT`](#private-store), so free space on its disk instead. |
| Cleanup removes nothing                       | Unused store objects stay for 7 days, and their cleanup doesn't work on every file system. See [Remove tools and reclaim space](#cleanup).                                     |
| Flake `is too large for mise to evaluate`     | No option raises [the limits](#evaluation-limits). Move what you need into a smaller flake, or use Nix for this one.                                                           |
| Store object damaged                          | Stop other mise commands, run `mise nix store repair <PATH>`, and reinstall listed tools with `mise install --force <tool>@<version>`.                                         |
| Store `is not owned by` this installation     | `rm -rf` on mise's data leaves read-only packages. The message has a command to remove them. `mise implode` deletes all data properly.                                         |
| Flake receipt verification failed             | Confirm the failure is expected, then run `mise nix store forget-receipt <SELECTION>` with the selection printed in the error and rerun online.                                |

Implementation: [`src/backend/nix_backend.rs`](https://github.com/jdx/mise/blob/main/src/backend/nix_backend.rs).
