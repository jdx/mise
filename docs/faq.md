---
description: "Get short answers about mise commands, version requests, shell activation, config trust, and related tools."
socialDescription: "Short answers about mise commands, version requests, activation, and config trust."
outline: [2, 3]
---

# FAQ

Compare commands and settings here. If something went wrong,
[follow a symptom](/diagnose.html) or [look up the exact message](/errors.html).

## Daily commands

### What is the difference between `mise install` and `mise use`?

`mise install` installs tools. `mise use` installs a tool and also writes its
version request to a config file:

```sh
mise use node@24      # add Node 24 to mise.toml and install it
mise install          # install every tool the project declares
mise install node@24  # install Node 24 without changing config
```

Neither command changes the environment of the shell you run it from. With
shell activation, the next prompt picks up the change; otherwise, run the tools
with `mise exec` or `mise run`. Given no version, `mise install node`
installs the version the project asks for, or `latest` if it asks for none.
Without arguments, `mise install` skips tools marked `lazy = true`; add
`--include-lazy` to install those too.

### Where does `mise use` write to?

`mise use` writes to the nearest config file that applies to the current
directory. That can be a `mise.toml` in a parent directory, or a
`.tool-versions` file. When a directory has both `mise.toml` and
`mise.local.toml`, mise writes to `mise.toml`. See
[Which file mise writes to](/configuration.html#target-file-for-write-operations).

To choose the file yourself:

```sh
mise use --path mise.toml node@24  # this file
mise use --global node@24          # your global config
mise use --env local node@24       # mise.local.toml, for personal versions
```

`mise use --dry-run node@24` shows what would change, and `mise config ls`
lists the config files mise loads in the current directory.

### Does `node@20` use the newest Node 20 release? {#does-node20-mean-the-newest-available-version-of-node}

An installed Node 20 can satisfy `node = "20"` even after a newer release
appears. A matching lockfile entry takes precedence. Compare
`mise ls --current node` with `mise latest node@20` to see the selected
version and the newest available match. See
[how requests resolve](/dev-tools/versions.html#how-requests-resolve)
before [upgrading](/dev-tools/#upgrade-tools).

### Does `latest` mean the newest release? {#does-latest-mean-the-newest-remote-version}

In config, `node = "latest"` can reuse a locked or installed version.
Run `mise upgrade node` to update it. On the command line, `mise install node@latest`,
`mise exec node@latest -- node -v`, and `mise latest node` ask the backend for
its newest release.

Each backend decides what `latest` means. It is not always the highest version
number, and most backends leave out prereleases. See
[Version requests and version files](/dev-tools/versions.html) and
[Upgrade tools](/dev-tools/#upgrade-tools).

### How does `mise exec` work?

[`mise exec`](/cli/exec.html) reads the config for the current directory,
installs any missing tools, and runs the command after `--` with the project's
tools and environment variables:

```sh
mise exec -- node --version          # the Node version the project selects
mise exec node@24 -- node --version  # Node 24 for this one command
```

The command and its children get the environment; your shell does not change.

## Shells and editors

### What does `mise activate` do?

`mise activate` prints a script for your shell. When your startup file runs it,
mise sets `PATH` and your `[env]` variables for the current directory, then
adds a hook that runs before each prompt and, in most shells, after each `cd`.
The hook updates the environment for the directory you are in and removes the
previous project's values. Activation also defines a `mise` shell function so
that `mise shell` and `mise deactivate` can change the current session.

Set it up from [Shell setup](/shell-setup.html). Scripts and CI jobs never show
a prompt, so use `mise exec` or `mise run` there.

### How do `mise activate`, shims, `mise exec`, and `mise env` relate?

They make mise tools available in different places. `mise activate` updates
your interactive shell, shims serve editors and other programs that find tools
through `PATH`, `mise exec` and `mise run` set up one command or task, and
`mise env` prints the variables for another program to load. See
[Choose how to use mise tools](/dev-tools/shims.html#overview) for a comparison.

### Does mise work on Windows? {#windows-support}

Yes. mise runs natively on Windows, with PowerShell activation, shims,
`mise exec`, and `mise run`. Install it with `irm https://mise.run/powershell | iex`, or see
[Windows](/installing-mise.html#windows) for winget, Scoop and Chocolatey. To set up
PowerShell, Git Bash, or `cmd.exe`, see [Shell setup](/shell-setup.html#windows).

Tools from asdf plugins do not run on native Windows, because the plugins are
shell scripts. Core tools and backends such as aqua, github, http, npm, and
vfox work when the tool itself supports Windows. `mise registry <tool>` lists the
backends a tool can use. In WSL, install the Linux build of mise and manage
Linux tools there. For Windows problems, see
[Troubleshooting](/troubleshooting.html#windows-problems).

### How do I turn color output off or force it on? {#how-do-i-disable-force-cli-color-output}

Set `NO_COLOR=1` or `MISE_COLOR=0` to turn color off, and `CLICOLOR_FORCE=1` to
keep it on when output goes to a pipe:

```sh
NO_COLOR=1 mise ls
CLICOLOR_FORCE=1 mise ls | less -R
```

`NO_COLOR=1` and `MISE_COLOR=0` win over `CLICOLOR_FORCE=1`. These variables
control mise's own output; tools that mise runs have their own color options.

## Configuration and networking

### How do I keep personal configuration out of Git? {#i-don-t-want-to-put-a-mise-toml-tool-versions-file-into-my-project-since-git-shows-it-as-an-untracked-file}

Put personal settings in `mise.local.toml` and keep shared tools and tasks in a
committed `mise.toml`. To ignore `mise.local.toml` in one checkout, add it to
`.git/info/exclude`; to ignore it in every project, add it to your global Git
ignore file.

The same works for keeping `mise.toml` itself private, or the team can list it
in the project's `.gitignore`. Ignore rules apply only to untracked files, so
they do not hide changes to a file that is already in Git.

### What is the difference between "nodejs" and "node" (or "golang" and "go")?

They are the same tool. mise accepts `nodejs` and `golang` as aliases for
`node` and `go` on the command line, in `mise.toml`, and in `.tool-versions`.
When `mise use` changes a `mise.toml` entry written as `nodejs`, it renames the
entry to `node` and keeps its comments. In `.tool-versions`, mise writes
`nodejs` and `golang`, the names asdf reads.

### Why does mise ask me to trust a config file? {#my-config-file-is-being-ignored-mise-trust-issues}

A project's config file can run code: templates can run commands, `[env]`
directives and hooks run scripts, and tool options such as `postinstall` run
during installs. mise loads a file that only lists tool versions,
`min_version`, and plain tasks without asking. Anything else waits until you
trust it, so cloning a repository and entering its directory does not run its
code. Read the file, then run [`mise trust`](/cli/trust.html).

Commands that run a project's code, such as `mise run`, `mise install` and
`mise exec`, [trust its config themselves](/security.html#implicit-trust). In CI,
mise treats config as trusted. Outside CI, `--yes` or `MISE_YES=1` answers the
trust prompt with yes, so use them only for configs you have reviewed.
[Paranoid mode](/paranoid.html) turns off this automatic trust. Your global
config, `~/.config/mise/config.toml`, never needs trust.

If mise seems to ignore a config file:

- Run `mise trust --show` to see the trust status of each config directory from
  the current one up. `mise doctor` reports an untrusted file only as
  `failed to load config: error parsing config file: <path>`.
- If you answered No at the trust prompt, mise skips that config without asking
  again. Run `mise trust path/to/mise.toml` after you review it.
- Without a terminal, such as in an editor extension, mise cannot ask, and the
  command fails with
  [`Config files in <path> are not trusted`](/errors.html#untrusted-config).
  Trust the file from a terminal first.
- A `mise.<env>.toml` file loads only when that
  [config environment](/configuration/environments.html) is selected.

See [Configuration trust](/security.html#configuration-trust) for the full
rules, including symlinked configs and trusting every project under a
directory.

### Does mise read `.nvmrc` or `.python-version`? {#how-do-idiomatic-version-files-python-version-node-version-etc-work}

Only for tools you enable. mise reads other version managers' files, such as
`.nvmrc`, `.node-version`, `.python-version`, and `.ruby-version`, only after
you turn them on for a tool:

```sh
mise settings add idiomatic_version_file_enable_tools node  # read .nvmrc, .node-version, package.json
mise settings unset idiomatic_version_file_enable_tools     # stop reading them for every tool
```

To keep one file off while the tool's other files stay on, add a `tool:file`
pair to
[`idiomatic_version_file_disable_files`](/configuration/settings.html#idiomatic_version_file_disable_files),
such as `node:package.json`. See
[Idiomatic version files](/dev-tools/versions.html#idiomatic-version-files) for
the files each tool reads.

### How does mise map a short tool name to a source? {#how-do-the-shorthand-plugin-names-map-to-repositories}

The [registry](/registry.html), which ships with mise, maps short names such as
`ripgrep` to backend identifiers such as `aqua:BurntSushi/ripgrep`. Its source
is the [`registry/`](https://github.com/jdx/mise/tree/main/registry) directory
of the mise repository. Most tools need no plugin.

`mise registry ripgrep` lists the backends a tool can use, and
`mise tool ripgrep` shows the one mise selected. See
[How mise picks a backend](/dev-tools/backends/#how-backend-selection-works).

### How do I use mise with HTTP proxies?

mise reads the standard `https_proxy`, `http_proxy`, `all_proxy`, and
`no_proxy` variables, in lowercase or uppercase:

```sh
export https_proxy=http://proxy.example.com:8080
mise install
```

Nix flakes use the same proxy, including macOS and Windows system proxy
settings, for the sources their evaluation or local builds download, such as
`fetchTarball` URLs and Go modules. Because the flake chooses those URLs, mise connects
directly only to public addresses outside your own network, and refuses a URL that
names a private IP address or the proxy itself. Through a proxy, the proxy resolves
the name and decides where the request goes. Either way, mise checks each download
against the hash the flake pins.

Flake inputs are an exception. Through a proxy, mise downloads only those that are
archives of a GitHub commit or releases from `releases.nixos.org`. Other inputs
[need a direct connection](/dev-tools/backends/nix.html#input-hosts).

To route downloads through an internal mirror instead, use
[URL replacements](/url-replacements.html). Package managers and plugins that
mise runs, such as npm, pip, cargo, and asdf plugins, read their own proxy and
certificate settings.

### How does mise handle TLS certificates? {#tls-certificates}

mise verifies HTTPS connections against your operating system's trust store, so
a certificate authority (CA) installed there, such as a corporate or
traffic-inspecting proxy CA, is trusted. That holds for the official release
binaries, including the deb and rpm packages built from them. They use rustls
with the platform's certificate verifier. A build from source with default
Cargo features, such as `cargo install`, uses the platform TLS library instead
(OpenSSL on Linux), except on macOS, where it uses rustls too. See [build features](/packaging.html#build-features).

On Linux, the release binaries also honor `SSL_CERT_FILE` and `SSL_CERT_DIR`.
Setting either one **replaces** the system store rather than adding to it, so a
bundle that holds only your private CA makes every public site fail with
`UnknownIssuer`:

```sh
# trusts only this file: the bundle must include the public roots too
export SSL_CERT_FILE=/etc/ssl/corporate-bundle.pem
mise install
```

To trust an extra CA without replacing the system store, on any platform, point
[`extra_ca_certs`](/configuration/settings.html#extra_ca_certs) at a PEM bundle
that holds it. mise adds those certificates to the roots it already trusts:

```sh
# adds to the system store: the bundle only needs the extra CA
export MISE_EXTRA_CA_CERTS=/etc/ssl/proxy-ca.pem
mise install
```

It is read only from the environment and the global config, never from a
project's `mise.toml`.

If no certificates can be loaded at all, for example in a minimal container
without the `ca-certificates` package, or `SSL_CERT_FILE` points at a missing
file, mise warns and trusts a bundled copy of Mozilla's root certificates for
its own HTTP clients, such as downloads, `mise self-update`, vfox plugins, the
remote task cache and attestation lookups. Git operations and sigstore's
trust-root updates use separate clients that this does not cover. Install
`ca-certificates` or fix the path to use your system store again. Certificates
that do load are never supplemented, so a bundle that loads still replaces the
system store as described above. This fallback applies to Linux and other Unix
systems except macOS, and only to the rustls release binaries.

The npm backend always trusts the same bundled roots in addition to the system
store. Package managers and plugins that mise runs read their own certificate
settings, for example `NODE_EXTRA_CA_CERTS` for node or `REQUESTS_CA_BUNDLE`
for Python's requests. For programs from nixpkgs on macOS, see
[HTTPS certificates on macOS](/dev-tools/backends/nix.html#macos-certificates).

## Coming from asdf {#migration}

### How do I switch from asdf? {#how-do-i-migrate-from-asdf}

<a id="how-compatible-is-mise-with-asdf"></a>

mise reads `.tool-versions` files, so you can try it in one project before you
change your shell setup, and teammates can keep using asdf.
[Migrating from asdf](/dev-tools/comparison-to-asdf.html) gives the steps, the
command equivalents, and how to share `.tool-versions` with asdf users. One
difference to know up front: `mise set` sets environment variables, while
`mise use` chooses tool versions.

## Scope and related tools

### Can mise install system packages, or tools that work without mise? {#mise-is-for-dev-tools-not-applications-or-system-packages}

<a id="how-do-i-install-tools-other-users-can-run-without-mise"></a>

`[tools]` is for per-project versions that mise switches as you change
directories. For something installed once for the whole machine, such as a
system library, a desktop app, or a command other users run without mise, use
one of these:

- [`[bootstrap.packages]`](/bootstrap/packages/) declares packages for apt,
  dnf, Homebrew, WinGet, and other package managers, and `mise bootstrap`
  installs them. mise installs `brew:` and `brew-cask:` entries itself, so
  Homebrew does not need to be installed; see
  [Homebrew formulae](/bootstrap/packages/brew.html).
- [`mise install-into`](/cli/install-into.html) installs one version of any
  tool mise supports into a directory you choose:

  ```sh
  mise install-into node@24 ~/standalone-node
  ~/standalone-node/bin/node --version
  ```

  Use a new or empty directory: `install-into` deletes what is already there
  after asking, or without asking under `--yes`. Add its `bin` directory to
  `PATH`, and set variables such as `JAVA_HOME` yourself.

Shells such as `bash` and `zsh` belong here too, not in `[tools]`. Declare
them in `[bootstrap.packages]`.

Both give every user one version, with no switching per project. To give each
user mise-managed tools instead, keep them in `[tools]` and let
[`mise bootstrap`](/bootstrap.html) set up each user's activation and tools.

### Is mise secure?

mise checks downloads where the backend supports it, asks before it runs code
from a project's config, and has safe and paranoid modes for stricter limits.
What each check covers depends on the backend. See [Security](/security.html),
and report vulnerabilities as described in
[Reporting a vulnerability](/security.html#reporting-a-vulnerability).

### Does mise phone home? {#does-mise-phone-home}

No. mise sends no analytics or install reports. Every request it makes fetches
something the command needs:

- **Listing and installing tools.** mise lists versions from
  [mise-versions](https://mise-versions.jdx.dev), a cache of public version
  lists and GitHub release data, and downloads tools from where they are
  published. Set
  [`use_versions_host`](/configuration/settings.html#use_versions_host) to
  `false` to list versions from each tool's source instead. That setting does
  not cover every request to these hosts: Java lists and installs its builds
  from a catalog on `mise-java.jdx.dev`
  ([How mise installs Java](/lang/java.html#how-mise-installs-java)), and
  CPython's precompiled builds are listed, installed and locked from an index
  on mise-versions
  ([How mise installs Python](/lang/python.html#precompiled-python-binaries)).
- **Checking for a newer mise.** `mise version` and `mise --version` fetch
  `mise.jdx.dev/releases.tsv` at most once a day, except in CI, under an AI
  agent, or with
  [`disable_update_warning`](/configuration/settings.html#disable_update_warning)
  set. `mise doctor` and `mise self-update` check it too.
- **Opt-in features.** `mise patrons` and
  [`registry_floating`](/configuration/settings.html#registry_floating)
  download from `jdx.dev` and `mise.jdx.dev`.

As with any HTTP request, the server sees your IP address and a User-Agent with
the mise version, platform, and shell. What mise-versions logs, and for how
long, is described under
[`use_versions_host`](/configuration/settings.html#use_versions_host).
To work without the network, see
[`offline`](/configuration/settings.html#offline).

mise 2026.11.14 and older also reported each install of a core or registry
tool; set
[`use_versions_host_track`](/configuration/settings.html#use_versions_host_track)
to `false` to turn that off in them.

### What is usage?

[usage](https://usage.jdx.dev/) is a spec for describing a command's arguments,
flags, and completions. mise has it built in: task arguments,
`mise run <task> --help`, and completions for mise and its tasks all come from
usage specs, so you do not need the separate `usage` CLI. See
[Task arguments](/tasks/task-arguments.html).

### What is pitchfork?

[pitchfork](https://pitchfork.jdx.dev/) is a process supervisor for development
services. mise's experimental [daemons](/daemons.html) feature uses it to run
the databases and development servers declared in `mise.toml`, check that they
are ready, and restart them. Use [tasks](/tasks/) for commands that finish, and
daemons for processes that keep running.

### How does mise versioning work?

mise uses calendar versions such as `2026.10.4`, and the numbers say nothing
about compatibility. See [Version numbers](/releases.html#versioning).
