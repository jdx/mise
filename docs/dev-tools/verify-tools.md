---
description: "Check what a restored cache contains and verify installed tools against their locked artifacts."
---

# Verify installed tools

Check what a restored cache contains and verify installed tools against their locked artifacts.

## Restored caches and installed tools {#restored-caches}

::: warning
`mise.lock` verifies what mise downloads, not what is already on disk. A
restored CI cache or a shared extraction store is trusted as is, unless
[`verify_installs`](/dev-tools/verify-tools.html#verifying-installed-tools) checks the tools it covers.
:::

The checksum covers the downloaded artifact, and installs are mutable on
purpose: tools update themselves and `postinstall` hooks change files. For tools
compiled from source, such as Ruby, the lockfile doesn't vouch for the compiled
output, and a tool that downloads its own source may record no checksum for it
at all.

Downloads are different. mise keeps them in a cache and reuses one only when
the server confirms it is unchanged, or when it hashes to a pinned checksum and
was downloaded from the same URL. A lockfile checksum never hands back a file
another URL served, and a [checksum from mise-versions](/dev-tools/mise-lock.html#checksums) never hands
back a kept file at all. A
pinned checksum is always checked after the download; without one, a cache that
someone can write to is trusted. With `--locked`, only pinned downloads are
reused, so a restored download cache is safe to trust. See
[`download_cache`](/configuration/settings.html#download_cache) and
[caching downloads in CI](/continuous-integration.html#trusted-cache).

So treat a cache of installed files as trusted build input:

- Don't restore caches written by untrusted refs or triggers.
- Record a manifest of the cache outside it, in trusted CI metadata, and check
  the restored files against it. A manifest stored in the cache can be replaced
  along with it. That proves the cache is unchanged since CI saved it, not that
  it matches the lockfile.
- To check an install against the lockfile, run `mise install --locked` with an
  empty data directory. Every artifact is then downloaded and checked against
  the checksum the lockfile records, for the backends that record one.

### Verifying installed tools <Badge type="warning" text="experimental" /> {#verifying-installed-tools}

For tools whose install only unpacks a release artifact, mise can record what
the install should contain and check installed tools against it. Turn on
[`verify_installs`](/configuration/settings.html#verify_installs) in the
project, so that `mise lock` records it and CI checks it:

```toml
[settings]
experimental = true
verify_installs = true
```

`mise lock` and `mise install` then record a `tree` digest next to each
platform's `checksum`: a hash of every file, directory, executable bit and
symlink the install unpacks, taken before any `postinstall` hook runs.
`mise lock` records it for every platform, so the Linux entry is recorded on a
Mac too.

Windows entries get a digest of their own, written `windows-v1-sha256:`, that
an install on Windows and `mise lock` on Linux or macOS compute the same way.
Windows has no executable bits, and an install there copies the files other
platforms link (the `.mise-bins` entries `filter_bins` makes), so the Windows
digest leaves executable bits out and counts a symlink as the file it points
to. A Windows machine that may not make symlinks writes that copy in
place of a symlink a tar archive holds, so its install matches too. mise on
Windows records only Windows entries: it can't make the executable bits and symlinks a Linux or macOS install has. `mise lock` picks
a Windows install's programs (for `bin`, `rename_exe` and `filter_bins`) by
the default
[`windows_executable_extensions`](/configuration/settings.html#windows_executable_extensions),
on every host, so a Windows machine's own setting does not change what
`mise lock` records there. An install on a Windows machine that changes that
setting neither records nor checks digests, and reports its tools as not
verified. When unpacking for
Windows gives files an install there would lay out differently, `mise lock`
records no digest for that entry, and the tool is not verified on Windows:

- a symlink to a directory, to nothing, or out of the install;
- two paths that differ only in case, or a layout that finds a file only by
  ignoring case (a `Bin` directory, or `filter_bins` naming `TOOL.exe` for
  `tool.exe`), which Windows would find and another host does not;
- a name Windows doesn't allow, such as one with a `:`, a trailing dot, or a
  device name like `NUL` or `CON.txt`.

For a public artifact, `mise lock` first asks
[mise-versions](/configuration/settings.html#use_versions_host) for the list of
what the artifact holds: each entry's path, mode, link target and sha256. mise
applies its own install steps (stripping a top directory, `bin`, `rename_exe`,
`filter_bins` and the others) to that list, so the digest comes out as an install
on that platform would, without downloading the artifact. Such a digest is
marked `tree_source = "mise-versions"` until an install confirms it. When
mise-versions has no list yet, it lists the artifact for the next request, and
`mise lock` downloads and unpacks the artifact itself as before. It does the
same for a Windows entry whose layout depends on what a file holds: on
Windows, `bin` and `rename_exe` count a file without an executable extension
as a program when it starts with a shebang, and a list has no contents.

mise asks only about an artifact with a sha256 checksum, an `https` URL on
`github.com`, on `gitlab.com`, on `codeberg.org` or `code.forgejo.org`, or on
a host the [aqua registry](https://github.com/aquaproj/aqua-registry)
downloads from, and no login or headers of its own (such as the http backend's
`headers` option). An `http` artifact is never listed, because an install
names it after the URL it is redirected to, which a list cannot say; `mise lock`
downloads it. A packslip artifact is listed when the URL the statement signed
is one of those hosts, unless `versions_host_exclude` is set. An `s3://` URL
is not. A GitLab or Forgejo release can link to another host; that
URL is listed only when its own host is one of those. A self-hosted GitLab or
Forgejo is not. Neither is a Forgejo asset that has only an `/attachments/`
API URL, such as a default Codeberg release's, which `mise lock` downloads. The GitHub token a release download sends does not count, so
the URL of a private repository's asset is sent too, as its name is for
mise-versions' GitHub mirror; mise-versions cannot download it. It never asks
about a repository in
[`versions_host_exclude`](/configuration/settings.html#versions_host_exclude),
or with [`use_versions_host`](/configuration/settings.html#use_versions_host)
off.

```toml [mise.lock]
[tools."github:BurntSushi/ripgrep"."platforms.linux-x64"]
checksum = "sha256:4cf9f2741e6c465ffdb7c26f38056a59e2a2544b51f7cc128ef28337eeae4d8e"
url = "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz"
tree = "v1-sha256:a5146671af4f3bf736d28174a8282fec0b798a61e36f0fae3c2d69e134eb4717"
```

<!-- cli: skip -->

`mise install` hashes each tool that is already installed and compares it with
the digest for its platform. A tool whose files differ, including one with a
file added next to its executables, is reinstalled from its checksum-verified
download, with a warning:

```text
mise WARN  github:BurntSushi/ripgrep@14.1.1: the installed files differ from mise.lock (tree v1-sha256:b886… for linux-x64, found v1-sha256:3f1a…); reinstalling
```

If that reinstall fails, the version is left uninstalled: files that differ from
`mise.lock` are not put back.

At the end, `mise install` says how many installed tools match and names each
one it could not check. `mise install --verify` checks once without the setting,
and `mise lock --verify` records the digests once without it.

To check without changing anything, run `mise doctor` with the setting on.
Its `install_trees` section lists each installed version in the current
toolset with what it found, and
it fails, without reinstalling anything or writing `mise.lock`, when a tool's
files differ. Use it in CI to stop a build instead of repairing the tools:

```sh
MISE_EXPERIMENTAL=1 MISE_VERIFY_INSTALLS=1 mise doctor
```

<!-- cli: skip -->

```text
install_trees:
  github:BurntSushi/ripgrep@14.1.1  differs from mise.lock
  github:sharkdp/fd@10.2.0          verified
  npm:prettier@3.4.2                not verified: its backend is not covered

1 problem found:

1. github:BurntSushi/ripgrep@14.1.1: the installed files differ from mise.lock (tree v1-sha256:b886… for linux-x64, found v1-sha256:3f1a…); run `mise install --verify` with `MISE_EXPERIMENTAL` set to 1 to reinstall it
```

`mise doctor --json` reports the same as `install_trees`, one object per tool
with `tool`, `version`, `status` (`verified`, `not_verified` or `differs`), and
a `reason`, or the `platform` and the `recorded` and `actual` digests. When a
reinstall would delete files you put in the install, such as commands
`go install` wrote there, `kept` names them and the problem says to move them
out or run `mise install --force` for that tool instead. A tool
whose files differ from a digest from mise-versions that no install has
confirmed, or cannot be read to check one, is not verified, and a warning, not
a problem, as for `mise install`.
With `verify_installs` set but not `experimental = true`, `mise doctor`
reports that as a problem instead of skipping the check.

`mise doctor` reports; it does not stop anything from running. Before it
checks the files, it loads the configuration and its environment like any
mise command, and where mise is activated (`MISE_SHELL` is set) it runs
`$SHELL --version`. Run it in a job where restored tools are not yet on
`PATH`, used by the configuration, or named by `SHELL`, and treat a failure
as a reason to discard the cache, not just to repair it.

When a fresh install unpacks something other than a digest marked
`tree_source = "mise-versions"`, the install is right: its artifacts passed
their checksums. mise warns that the digest from mise-versions was wrong and
records its own, or with `--locked` says to run `mise install --force`
without `--locked` to record it: a plain `mise install` keeps the install
that is already there, and `mise lock` keeps a digest while the artifact is
unchanged. When it matches, an install without `--locked` removes the mark;
a locked install changes nothing in `mise.lock`. A digest mise computed
itself also replaces a different one from mise-versions, taken with the same
tool options, when two lockfiles are merged.

A tool already installed whose files match a marked digest is kept, but
reported as not verified: only mise-versions vouches for that digest. One
whose files differ from a marked digest is kept too, with a warning: the list
may be what is wrong. `mise install --force` (without `--locked`) reinstalls it from
its checked artifacts and removes the mark.

The digest covers the files as the install unpacked them. The files mise writes
about the install at the top of its directory (`.mise-install.toml`,
`.mise.published-at`, `.mise.checksum`, `.mise-additional-assets.toml` and
`.mise-install-options.toml`) are left out; any other file counts, whatever its
name.

What an artifact unpacks to also depends on the tool's options, such as
`bin_path`, `filter_bins` or `rename_exe`. For a tool that sets options, the
digest ends in `;options=` and a fingerprint of them. After you change the
options, the tool is reported as not verified until `mise lock` records the
digest again.

Some tools are not covered and are reported as not verified:

- Backends other than `github`, `gitlab`, `forgejo`, `aqua`, `http`, `s3`,
  `packslip`, and the core tools `node` and `go`, which have
  [rules of their own](/dev-tools/verify-tools.html#verifying-node-and-go). An `aqua` platform that installs from a
  `platforms.<target>.url` fallback is not covered yet, and an `aqua` DMG or
  PKG needs a macOS `mise lock` run to get its digest: other hosts have no
  native tool to unpack it and record only the checksum. An `http` tool with
  `shared_extraction = true`, or whose URL file name does not say the
  archive format and has no `format` option, is not covered. An `s3://`
  URL is recorded by downloading the artifact; mise-versions does not list
  it. A packslip install also writes the verified statement and any
  resources the packslip sources from outside the artifact; those files
  are part of the digest. package-manager backends such as `npm` and
  `pipx` and source builds can't be checked this way.
- A `node` built from source (`install = "source"` in `mise.lock`), since a
  build leaves different files on each machine.
- Tools with a `postinstall` hook, since the hook changes the files.
- Linux and macOS entries, when you run `mise lock` on Windows.
- Entries locked with the deprecated
  [`lockfile_mode = "merge"`](/configuration/settings.html#lockfile_mode), which
  records a digest only for the platform you install on.

#### node and go {#verifying-node-and-go}

`node` and `go` record a digest for each platform whose prebuilt archive
mise installs: the archive's top directory, plus the `bin/npm` wrapper of
[`node.npm_shim`](/configuration/settings.html#node.npm_shim) for node on
platforms other than Windows, where mise adds no wrapper.
`node.npm_shim = false` is part of the options fingerprint. `mise lock` asks
mise-versions for lists of archives from the default download hosts only;
with [`node.mirror_url`](/configuration/settings.html#node.mirror_url) or
[`go.download_mirror`](/configuration/settings.html#go.download_mirror) set to
another URL, it downloads and unpacks the archives itself, and their URLs are
not sent. No digest is recorded while
[`node.corepack`](/configuration/settings.html#node.corepack) or a default
packages file adds files to the install.

Both are package managers whose packages live in the install, so they are
checked only when nothing else writes there:

- `node` is never checked, only recorded: the install is npm's global prefix,
  so `npm install --global` writes packages into it, and the reinstall that
  follows a mismatch would delete them. It is reported as not verified.
- `go` is checked only while `go install` writes elsewhere. By default mise
  sets `GOBIN` to the install's `bin`, unless `GOBIN` is already set to
  another directory. Set
  [`go.set_gobin = false`](/configuration/settings.html#go.set_gobin), or
  `GOBIN` outside the install, to check it. It is not checked while a
  `GOBIN`, `GOPATH`, `GOMODCACHE` or `GOCACHE` from the environment, `[env]`
  or `go env -w` leads into the install, through a version link such as
  `installs/go/1.23` too, or with the deprecated `go.set_gopath`, which puts
  `GOPATH` there.

What `go install` put in the install before you turned this on stays there:
commands in its `bin`, a module cache, or a `GOPATH` directory. mise lists
what the Go archive brought when it unpacks it, and anything else in the
install, wherever it is, is kept: when the installed files differ from
`mise.lock`, mise does not reinstall go, which would delete them.
`mise install`, and `mise install --dry-run`, fail and name them. Move them
out, or run `mise install --force go` to replace the install. A go that an
earlier mise installed has no such list, so a mismatch in it always needs
`--force`. There is no go to run while the new one is fetched, and a
`go install` writing into the install at that moment loses what it wrote. If
that `--force` fails, mise puts the old go back.

```toml
[settings]
experimental = true
verify_installs = true
go.set_gobin = false
```

A digest is only as trustworthy as the `mise.lock` it comes from: take the
lockfile from the commit being built, not from the cache.

Tools are checked when `mise install` reaches them, not when mise starts. A
[`preinstall` hook](/hooks.html#preinstall-postinstall-hook) runs before the
check, with the installed tools on its `PATH`, and other commands such as
`mise exec` or a shim do not check at all. In CI, run `mise install` before
anything uses the restored tools.

A mise version without this feature drops the digests when it rewrites
`mise.lock`, and a tool without a digest is reported as not verified rather
than failing the install. Have everyone who updates the lockfile use a mise
that records them, and run `mise lock` again if a commit removed them.

Return to [the lockfile guide](/dev-tools/mise-lock.html).
