---
description: "Install npm command-line packages, each in its own directory, with the embedded aube installer."
---

# npm backend

The `npm` backend installs command-line packages from npm registries, each into
its own directory. It installs them with mise's embedded
[aube](https://github.com/aubepkg/aube) package manager, so you need Node.js only
to run the tools. Keep your application's dependencies in `package.json` and
install them with its package manager or [mise deps](/dev-tools/deps.html).

## Requirements

<span id="dependencies"></span>

With the embedded installer, mise needs neither Node.js nor npm to list or
install npm tools. Most CLIs still need Node.js to run, and so do some lifecycle
scripts. Add `node` to `[tools]`: mise installs it before your npm tools, but
never adds it for you.

Other installers need their own executable; see
[choosing an installer](#choosing-an-installer).

## Usage {#usage}

<span id="quick-start"></span>

Prettier needs Node.js to run, so declare both tools in the current project:

```sh
mise use node@24 npm:prettier
mise exec -- prettier --version
```

This writes the following to `mise.toml`. Add `-g` for your global config.

```toml
[tools]
node = "24"
"npm:prettier" = "latest"
```

If your project already lists Prettier in `package.json`, run that copy through
a package script instead, so its version and plugins match the project.

For a scoped package, quote the identifier: `mise use 'npm:@biomejs/biome'`.
The command it installs is `biome`, not the package name.

### Install plugins with a tool {#plugins}

Some CLIs load plugins from the directory they are installed in. Each `npm:`
tool has its own, so a plugin added as a second tool is not found. List it in
the [`with`](#with) option of the tool that loads it:

```toml
[tools]
node = "24"
"npm:textlint" = { version = "16.2.5", with = ["textlint-rule-no-todo@2.0.1"] }
```

### Install from Git

To install from a Git repository instead of the registry, use a Git URL or a
`github:`, `gitlab:` or `bitbucket:` shorthand. The version is a Git ref (a tag,
branch or commit), and `latest` is the repository's default branch:

```sh
mise use 'npm:git+https://github.com/owner/repo'
mise use 'npm:github:owner/repo@v1.2.0'
```

In a project's config, a version that can be a commit ID or a pull request's ref
needs [trust](/security.html#git-refs), because it can name code that nobody
published in the repository.

For a private repository, keep the credentials in git's credential helper
rather than in the URL. mise records the tool, and its dependency graph beside
`mise.lock`, without URL credentials, but the `package.json` and
`aube-lock.yaml` in the install directory keep the URL they were installed
from, credentials included.

### Install from a tarball URL

An `https://` tarball URL is also a source, such as a preview build from
[pkg.pr.new](https://pkg.pr.new). A tarball has no version list, so `latest` is
what the URL serves now: mise uses the tarball's whole SHA-256 as the
version. `mise outdated` and `mise up` fetch the URL again and compare the
digest for equality, so they update when it differs from the installed one.

```toml
[tools."npm:https://pkg.pr.new/owner/repo/@scope/pkg@343"]
version = "latest"
allow_exotic_deps = ["@scope/pkg-linux-x64"]
```

The whole URL is the tool name, including any `@` in its path, so
`mise use 'npm:https://…/pkg@343'` does not read `343` as a version. Installing
downloads the tarball once, compares its digest with the version (it
fails if they differ, until `mise up`), and installs that file, so a push between
the check and the install cannot change what is installed. The package keeps
the name in its own `package.json`.

A tarball URL in a project's config, other than one on github.com, gitlab.com
or bitbucket.org, needs [trust](/security.html#what-needs-trust): mise sends
your `~/.netrc` login for the URL's host when it downloads the tarball. So does
a Git URL over `http(s)` on another host, which git fetches with your
credential helper and `~/.netrc` logins.

`http://` URLs and the `checksum` option are not supported. `mise.lock` records
the version but no dependency graph for a tarball URL, because aube would
resolve it without the tarball's `optionalDependencies`. With embedded aube or `aube_cli`, a tarball's own
dependencies on other URLs, such as per-platform `optionalDependencies`, need
[`allow_exotic_deps`](#allow-exotic-deps). Name the ones you need, as above,
rather than `true`, which exempts the whole graph; npm, pnpm and Bun do not
enforce that check.

## Private registries {#registry-configuration}

mise reads package metadata from the registry over HTTP, and embedded aube
installs from it. Both read registries, scoped registries (`@scope:registry`),
auth tokens, `ca` and `cafile`, `strict-ssl`, per-registry `cert` and `key`
client certificates, and `tokenHelper` from your user `~/.npmrc` (or the file in
`NPM_CONFIG_USERCONFIG`) and from `NPM_CONFIG_*` environment variables. Neither
reads a `.npmrc` in your project.

Set [`npm.shell_out`](/dev-tools/backends/npm.html#npm.shell_out) to use `npm view` for metadata and, with
the default `auto` installer, `npm install -g` for installs. This requires npm.
Use it for npm-only behavior the built-in client does not replicate, or to debug
a registry problem with npm itself.

## Dependency locking

With the embedded aube installer, `mise.lock` records each npm tool's full
dependency graph. That needs lockfile format 2 or later. `mise lock --upgrade`
creates the lockfile, or raises an existing one to the current format; then
install from it:

```sh
mise lock --upgrade
mise install --locked
```

For a new lockfile, plain `mise lock` is enough. To refresh a tool's
dependencies when its own version has not changed:

```sh
mise lock --bump npm:prettier
```

Ordinary locking reuses the recorded graph, and locked installs replay it
without resolving dependencies again. Other installers cannot replay an
embedded-aube graph; use embedded aube, or refresh the lockfile for the
installer you select.

<span id="dependency-sidecars"></span>

Commit the tool's sidecar directory (by default
`.mise/locks/npm-<package>/<version>/`) with `mise.lock`; `mise lock --sidecars`
lists it. It holds the graph as `package.json` and `aube-lock.yaml`, in aube's format rather
than `package-lock.json`, so scanners that read only npm lockfiles may miss its
dependencies. See [dependency graphs](/dev-tools/mise-lock.html#dependency-graphs).

## Minimum release age

mise applies [`minimum_release_age`](/configuration/settings.html#minimum_release_age)
to the tool's dependencies as well as the tool. Embedded aube handles it
itself, and it gets no gate when the setting is off for the tool (a zero
value or an excluded tool) rather than aube's own 24h default. An exact version
request is not filtered itself, but its dependencies still get the cutoff. For a locked graph, the cutoff applies when the graph is resolved;
installs replay the committed dependencies.

External installers need a version that supports the flag mise passes:

| Installer | Minimum version | Flag                                                                                          |
| --------- | --------------- | --------------------------------------------------------------------------------------------- |
| pnpm      | 10.16.0         | `--config.minimum-release-age=<minutes>`                                                      |
| Bun       | 1.3.0           | `--minimum-release-age <seconds>`                                                             |
| npm       | 6.9.0           | `--before <timestamp>`; from 11.10.0, `--min-release-age=<days>` for windows of a day or more |

Older versions may reject the flag.

## Build scripts and supply-chain checks

<span id="lifecycle-scripts"></span>
<span id="allow-builds"></span>

Lifecycle scripts (`preinstall`, `install`, `postinstall`, `prepare`) run code
from the package and its dependencies during installation. By default mise does
not run dependency scripts. Approve specific packages with `allow_builds`:

```toml
[tools]
"npm:some-tool" = { version = "latest", allow_builds = ["esbuild", "sharp"] }
```

`allow_builds = true` allows every dependency script. How the option reaches
each [installer](#choosing-an-installer):

| Installer               | Without `allow_builds`                     | `allow_builds = ["pkg"]`                       | `allow_builds = true`                  |
| ----------------------- | ------------------------------------------ | ---------------------------------------------- | -------------------------------------- |
| embedded aube (default) | Dependency scripts do not run              | Written to the install's `aube.allowBuilds`    | Every dependency script runs           |
| `aube_cli`              | mise passes `--ignore-scripts`             | `--allow-build=<pkg>`                          | `--dangerously-allow-all-builds`       |
| `pnpm` 10.4 or later    | pnpm's default; pnpm 10 skips them         | `--allow-build=<pkg>`                          | `--dangerously-allow-all-builds`       |
| `npm` 11.16 or later    | mise passes `--ignore-scripts=true`        | `--allow-scripts=<pkg>`                        | `--dangerously-allow-all-scripts`      |
| older `npm`             | mise passes `--ignore-scripts=true`        | Not supported; mise warns                      | Not supported; mise warns              |
| `bun`                   | mise writes an empty `trustedDependencies` | Written to the install's `trustedDependencies` | `bun pm trust --all` after the install |

Approvals for one installer do not change another's behavior. With npm 11.16 or
later, mise drops `--ignore-scripts=true` when `allow_builds` is set, because
npm's `ignore-scripts` setting would override the allowlist. With older npm,
upgrade npm, switch to aube or pnpm, or accept every script in the install with
`npm_args = "--ignore-scripts=false"`.

Bun reads `trustedDependencies` from the `package.json` in the install
directory. mise always writes that list unless `allow_builds = true`, so Bun's
[default trusted packages](https://bun.com/docs/install/lifecycle) (such as
`argon2` and `node-pty`) do not run their scripts unless you approve them. Bun
cannot trust every package during an install, so with `allow_builds = true`
mise runs `bun pm trust --all` once the install finishes.

With pnpm, use `allow_builds` rather than running `pnpm approve-builds` from a
`postinstall` hook: global `approve-builds -g` existed only in pnpm 10.4 to 10.x
and was removed in pnpm 11.

### Trust policy

<span id="trust-policy-excludes"></span>

aube's `trustPolicy=no-downgrade` check fails an install when an earlier release
of a dependency had stronger npm trusted-publisher, staged-publish or provenance
evidence than the selected release. After reviewing such a dependency, exempt it
with `trust_policy_excludes`. It applies to embedded aube (the default) and
`aube_cli`:

```toml
[tools]
"npm:some-tool" = { version = "latest", trust_policy_excludes = ["undici@^5 || >=6 <7"] }
```

Use aube's package-version patterns to exempt only reviewed versions. A bare
package name, such as `"undici"`, exempts every future version too. mise writes
the list to the install's `.config/aube/config.toml` as `trustPolicyExclude`.
See [investigating trust downgrades](#investigating-trust-downgrades) before you
add an exception, and aube's
[trust-policy documentation](https://aube.sh/security#trust-policy).

### Provenance {#provenance}

The trust policy reads the shape of a release's attestation metadata but does
not verify the signed bundle. mise verifies it by default
([`npm.provenance`](/configuration/settings.html#npm.provenance); the
`provenance` category of [`paranoid`](/configuration/settings.html#paranoid)
turns it on even when that is off). It verifies the Sigstore provenance npm
publishes for the tool's own package. The attestation must name the same sha512
integrity the install locks, which aube checks every tarball against before it extracts it.

A package that publishes no provenance installs as it does with the setting off,
unless `mise.lock` pins the tool's
[provenance repository](/dev-tools/mise-lock-reference.html#npm-package-provenance):
then a package that no longer publishes provenance fails to install. mise asks
`https://registry.npmjs.org/` for the attestations, so a package that `.npmrc`
routes to another registry installs unchecked too, unless `mise.lock` pins its
repository: then mise asks that registry, with the credentials `.npmrc` gives it,
and the install fails if it serves none. To verify packages from a mirror of the
public registry that also serves its attestations, such as an authenticated
Artifactory or Nexus npm remote, list it in
[`npm.provenance_mirrors`](/configuration/settings.html#npm.provenance_mirrors):

```toml
[settings.npm]
provenance_mirrors = ["https://artifactory.example.com/artifactory/api/npm/npm-remote/"]
```

Dependencies
and [`with`](#with) packages are not checked. Only the
embedded aube package manager supports this; with any other
[`npm.package_manager`](/configuration/settings.html#npm.package_manager) the
install is unchecked. A package manager that `package.json` pins with a
[checksum suffix](/lang/node.html#package-manager-versions-in-package-json)
installs from a downloaded archive, which has no provenance to verify unless it
is locked. With the paranoid
`provenance` category on, both of those installs fail instead of going unchecked,
and so does an install through another package manager of a tool whose
`mise.lock` entry pins a provenance repository.
Set `npm.provenance = false` to skip verification; that does not skip it while the
paranoid `provenance` category is on.

### Low-download and new packages

<span id="allow-low-downloads"></span>

aube refuses to add a package that has fewer weekly downloads than its
`lowDownloadThreshold` (1000 by default), a name similar to a popular package, or
a newly registered name:

```text
refusing to add some-tool: only 930 weekly downloads (threshold: 1000).
```

After checking the package name and publisher, approve it with
`allow_low_downloads`:

```toml
[tools]
"npm:some-tool" = { version = "latest", allow_low_downloads = true }
```

The exemption covers only the package you asked for and those in its
[`with`](#with) option. mise writes it to the
install's `.config/aube/config.toml` under `allowedUnpopularPackages`; the
thresholds stay unchanged, dependencies are still checked, and aube's
malicious-package advisory check still runs. A tool resolved from `mise.lock`
passes these three checks automatically, so the option is needed only for the
first unlocked install. These are reputation signals, not proof that a package
is unsafe. The option applies to embedded aube and `aube_cli`.

### Dependencies from outside the registry

<span id="allow-exotic-deps"></span>

aube refuses dependencies that come from outside the npm registry (a `git+` URL,
a `file:` path or a tarball URL), because the registry's protections never see
them. Its [`blockExoticSubdeps`](https://aube.sh/settings/#setting-blockexoticsubdeps)
setting fails the install with an error like:

```text
registry error for xlsx: uses exotic specifier "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz"
which is blocked by blockExoticSubdeps (declared by @gmickel/gno)
```

Check where that dependency comes from, then allow it by name with
`allow_exotic_deps`:

```toml
[tools]
"npm:@gmickel/gno" = { version = "2.3.0", allow_exotic_deps = ["xlsx"] }
```

mise writes the list to the install's `.config/aube/config.toml` as
`blockExoticSubdepsExclude`, so every other package is still checked, including
ones a later version adds. `allow_exotic_deps = true` exempts the whole graph,
future additions included, so prefer the list. If you can, ask the upstream
project to depend on a registry release instead. The option applies to embedded
aube and `aube_cli`; npm, pnpm and Bun do not enforce this check.

### Socket security scanner {#socket-security}

<span id="bun-compatible-security-scanner"></span>

Embedded aube implements
[Bun's Security Scanner API](https://bun.sh/docs/pm/security-scanner-api) and
works with Socket's
[`@socketsecurity/bun-security-scanner`](https://socket.dev/blog/socket-integrates-with-bun-1-3-security-scanner-api).
Set `AUBE_SECURITY_SCANNER` to enable it:

```sh
MISE_NPM_PACKAGE_MANAGER=aube \
AUBE_SECURITY_SCANNER=/absolute/path/to/scanner.mjs \
  mise install npm:prettier@latest
```

Setting `MISE_NPM_PACKAGE_MANAGER=aube` makes sure the scanner runs even if your
settings select npm, Bun or pnpm.

The scanner runs after dependency resolution and before package tarballs are
downloaded. It receives the resolved direct and transitive registry packages,
and a fatal finding blocks the install. A configured scanner also fails closed
if it cannot start or finish. See
[aube's security scanner documentation](https://aube.sh/package-manager/security-scanner)
for its configuration.

mise installs each `npm:` tool in a separate project directory, so a bare
scanner package name does not resolve from that project's `node_modules`. Point
the variable at an absolute module path instead. For example, install the Socket
scanner in a separate, stable directory and put this wrapper next to that
directory's `node_modules`:

```js
// scanner.mjs
export { scanner } from "@socketsecurity/bun-security-scanner";
```

The scanner bridge needs Node.js 22.6 or newer. It inherits Socket variables
such as `SOCKET_SECURITY_API_KEY`, while aube removes common npm and GitHub
credentials from the scanner's environment.

### Socket Firewall

[Socket Firewall](https://docs.socket.dev/docs/socket-firewall-free) can
instead wrap mise itself:

```sh
sfw mise install npm:prettier@latest
sfw mise use -g npm:prettier
```

This works at the network layer. mise's npm metadata client and embedded aube
both use aube-registry, which honors `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY`
and loads the `NODE_EXTRA_CA_CERTS` bundle. mise's other HTTP clients, such as
the ones that look up versions for other backends, trust the proxy's CA only
through [`extra_ca_certs`](/configuration/settings.html#extra_ca_certs), which
sfw does not set. Pass its CA along yourself:

```sh
sfw sh -c 'MISE_EXTRA_CA_CERTS="$NODE_EXTRA_CA_CERTS" mise upgrade'
```

Socket does not list mise or aube as supported package managers, so Socket does
not guarantee this setup.

## Choosing an installer

Use [`npm.package_manager`](/dev-tools/backends/npm.html#npm.package_manager) to select the installer:

| Setting          | Installer                                         | Separate executable required |
| ---------------- | ------------------------------------------------- | ---------------------------- |
| `auto` (default) | Embedded aube, or npm when `npm.shell_out = true` | Only when using npm          |
| `aube`           | Embedded aube                                     | No                           |
| `aube_cli`       | `aube add --global`                               | `aube`                       |
| `pnpm`           | pnpm                                              | `pnpm`                       |
| `bun`            | Bun                                               | `bun`                        |
| `npm`            | npm                                               | `npm`                        |

For example:

```toml
[settings]
npm.package_manager = "pnpm"
```

An explicit installer takes precedence over `npm.shell_out` for installation.
Installer-specific options such as `pnpm_args` apply only to the selected
installer.

A tool that is itself the configured installer, such as `npm:pnpm` under
`npm.package_manager = "pnpm"`, is installed by a copy of that installer from
outside mise's shims if there is one, and otherwise by an npm from outside them.
npm also installs `npm:pnpm` when that copy is pnpm 11 or newer, which refuses
to add pnpm.
pnpm adding itself, and npm doing any of these installs, run from the filesystem
root, so that no project's `packageManager` picks their version; give any path in
`pnpm_args` or `npm_args` as an absolute one.

npm skips install scripts by default, and `npm:bun` and pnpm 12 need their
`postinstall` to run. A checksum-pinned `packageManager` in `package.json`
already approves it, which takes npm 11.16 or later. Otherwise set
`allow_builds = true` on the tool, or with an older npm,
`npm_args = "--ignore-scripts=false"`.

## Tool options

Set these on the tool's entry in `[tools]`, or inline, as in
`'npm:some-tool[allow_low_downloads=true]'`. Options every backend accepts are
described under [tool options](/dev-tools/tool-options.html).

| Option                  | Installers                                               | What it does                                                                                                                         |
| ----------------------- | -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `with`                  | embedded aube                                            | Installs plugins or other packages beside the tool; see below                                                                        |
| `allow_builds`          | embedded aube, `aube_cli`, pnpm, Bun, npm 11.16 or later | Approves dependency build scripts; see [build scripts](#build-scripts-and-supply-chain-checks)                                       |
| `trust_policy_excludes` | embedded aube, `aube_cli`                                | Exempts reviewed packages from the trust policy; see [trust policy](#trust-policy)                                                   |
| `allow_low_downloads`   | embedded aube, `aube_cli`                                | Approves the requested package for reputation checks; see [low-download and new packages](#low-download-and-new-packages)            |
| `allow_exotic_deps`     | embedded aube, `aube_cli`                                | Allows dependencies from outside the registry; see [dependencies from outside the registry](#dependencies-from-outside-the-registry) |
| `aube_args`             | `aube_cli`                                               | Extra arguments for `aube add --global`                                                                                              |
| `pnpm_args`             | pnpm                                                     | Extra arguments for `pnpm add --global`                                                                                              |
| `bun_args`              | Bun                                                      | Extra arguments for `bun install --global`                                                                                           |
| `npm_args`              | npm                                                      | Extra arguments for `npm install -g`                                                                                                 |
| `install_env`           | `aube_cli`, pnpm, Bun, npm                               | Environment variables for the installer; see below                                                                                   |
| `node`                  | embedded aube                                            | Runs the tool's executables on this mise-managed Node; see below                                                                     |

### `with`

Install more registry packages into the tool's directory, so the tool can load
them. Each entry is a package name, optionally with a version, range or
dist-tag:

```toml
[tools]
"npm:semantic-release" = { version = "26.0.3", with = ["@semantic-release/git@12.0.0"] }
```

- `mise.lock` records the packages in the tool's
  [dependency graph](#dependency-locking), so locked installs replay the same
  versions. Without a lockfile, an entry that is not an exact version gets the
  newest match when the tool installs, and stays there until it is reinstalled.
  A [tarball URL](#install-from-a-tarball-url) has no dependency graph, so in
  locked mode its entries must be exact versions.
- Their commands get no shims and are not on `PATH`. The install fails if one has
  the same name as a command of the tool.
- Changing the list installs a separate copy of the tool, as changing
  [`node`](#node) does.
- An exact version is exempt from the
  [minimum release age](#minimum-release-age), like the tool's own. Build scripts
  still need [`allow_builds`](#build-scripts-and-supply-chain-checks).
- Git and tarball URLs, local paths and aliases are not accepted.
- Only the embedded aube installer supports this. With another
  `npm.package_manager`, the option is an error.

### `aube_args`, `pnpm_args`, `bun_args` and `npm_args`

<span id="aube-args"></span>
<span id="pnpm-args"></span>
<span id="bun-args"></span>
<span id="npm-args"></span>

Raw arguments added to the selected installer's command. Embedded aube ignores
`aube_args` with a warning. `npm_args` applies with `npm.package_manager = "npm"`,
or with `auto` and `npm.shell_out = true`. For example, to set pnpm's log level:

```toml
[tools]
"npm:some-tool" = { version = "latest", pnpm_args = "--loglevel=warn" }
```

### `install_env`

Set environment variables for an external installer (`aube_cli`, `pnpm`, `bun`
or `npm`). Embedded aube runs inside mise rather than as a separate process, so
it ignores `install_env` with a warning. For install-scoped aube settings, use
`allow_builds`, `allow_exotic_deps`, `allow_low_downloads` or
`trust_policy_excludes`; set anything else in mise's own environment.

```toml
[settings]
npm.package_manager = "npm"

[tools]
"npm:some-tool" = { version = "latest", install_env = { NODE_OPTIONS = "--max-old-space-size=4096" } }
```

### `node`

Pin the Node a CLI runs on, separately from the project's Node. Without it, an
npm executable starts with `#!/usr/bin/env node` and runs on whichever `node` is
on `PATH`, so a project that pins an older Node can break a globally installed
CLI.

```toml
[tools]
"npm:@earendil-works/pi-coding-agent" = { version = "0.86.1", node = "26" }
```

mise installs the selected Node alongside the tool and writes the tool's
launchers with that Node's absolute path. `PATH` is left alone, so processes the
CLI starts still see the project's `node`. `mise prune` keeps the bound Node
while a tool uses it.

- Only the embedded aube installer can bind executables. With another
  `npm.package_manager`, the option is an error.
- The binding is fixed when the tool installs. A tool with `node` is installed
  apart from the same version without it, and each `node` value gets its own
  copy, so two projects that pin different Nodes do not fight over one install.
  Changing `node` installs a new copy, and `mise prune` removes the old one once
  nothing uses it; a newer Node matching the same request takes effect on the
  next reinstall.
- The selected Node is not yet recorded in `mise.lock`, so locked mode
  (`--locked`, `locked = true` or `tool_config.locked`) refuses the option.

## Settings

<script setup>
import Settings from '/components/settings.vue';
</script>
<Settings child="npm" :level="3" />

## Troubleshooting

| Symptom                                               | What to do                                                                                                             |
| ----------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| `node` is missing when the CLI starts                 | Add `node` to `[tools]`, or set the tool's [`node`](#node) option.                                                     |
| A native dependency is missing                        | Its build script did not run. Approve only that package with [`allow_builds`](#build-scripts-and-supply-chain-checks). |
| Version listing works but installation fails          | Check which installer you selected and whether it can read the registry and credentials.                               |
| aube refuses a package for trust, downloads or source | Read the error, then the matching section under [supply-chain checks](#build-scripts-and-supply-chain-checks).         |

### Investigating trust downgrades

A `trustPolicy=no-downgrade` failure is a supply-chain signal, not an ordinary
version-resolution error. It means an earlier release had stronger npm
trusted-publisher, staged-publish or provenance evidence than the selected
release. Before you add an exception:

1. Inspect the npm release, its source tag or commit, the publisher identity
   and the tarball. Compare the metadata with npmjs.org and confirm nothing
   appears tampered with.
2. Check whether the maintainer published manually, backported outside the
   trusted workflow, skipped provenance, or used a registry that stripped
   metadata.
3. Report inconsistent evidence upstream. Release drift belongs with the
   package's maintainer; metadata present on npmjs.org but missing from a proxy
   or mirror belongs with that registry's operator.
4. Exempt only the reviewed version, as `"<package>@<version>"` in
   [`trust_policy_excludes`](#trust-policy). A bare package name exempts every
   future version.

With the default `auto` installer, `mise settings npm.shell_out=true` switches
to the npm CLI and skips this check entirely, so use it only as a last resort.
An explicit `npm.package_manager = "aube_cli"` still installs with standalone
aube and keeps the check.

Implementation: [`src/backend/npm.rs`](https://github.com/jdx/mise/blob/main/src/backend/npm.rs).
