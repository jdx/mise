---
description: "Choose how long to wait before accepting a newly published release and check which requests the policy covers."
---

# Delay new releases

Choose how long to wait before accepting a newly published release and check which requests the policy covers.

## Minimum release age

mise skips versions published more recently than a cutoff when it picks a
version for a request such as `node@24` or `latest`. The default cutoff is 24
hours. The delay gives the community time to notice a compromised release; it
does not make an older release trustworthy.

```toml
[settings]
minimum_release_age = "7d" # raise the default 24h delay to 7 days
```

[`minimum_release_age`](/configuration/settings.html#minimum_release_age)
accepts relative durations (`7d`, `6mo`, `1y`) and dates (`2024-06-01`,
`2024-06-01T12:00:00Z`). Set `0s` to turn the delay off.

### What each backend can hold back {#which-backends-have-a-default}

Without a configured value, mise applies the 24-hour default to every backend.
Use [`minimum_release_age_excludes`](/configuration/settings.html#minimum_release_age_excludes)
to leave a tool or backend out.

A backend can filter only versions it knows a release date for:

| Capability                                       | Backends                                                                                                                        |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| Filter the tool's own versions                   | Backends that report release dates, such as `aqua:`, `cargo:`, `github:`, `gitlab:`, `go:`, `npm:`, `pypi:` and most core tools |
| Filter dependencies resolved during installation | `conda:`, `npm:` and `pypi:` (`pipx:` is an alias)                                                                              |

Versions without a release date are not filtered. When mise installs one it
warns that the cutoff could not be checked, so you know that version was not held
back. Switch to a backend that reports dates, or exclude the tool to silence the
warning. No `nix:` tool has a release date, so mise warns once for all of them, and
only if you set a minimum release age yourself. Exclude `nix:*` to silence that.

How release dates are sourced per backend:

- Node.js lists releases under the day their first file was built, which for a
  security release can be days before publication. For a release listed within
  30 days before the cutoff, mise compares the cutoff against the `Last-Modified`
  header of its `SHASUMS256.txt` on
  [`node.mirror_url`](/configuration/settings.html#node.mirror_url). If the
  header cannot be read (with a warning at install) or is more than 30 days
  after the listed date (such as a re-uploaded mirror), mise falls back to the
  listed date.
- Git-tag versions (such as an `aqua:` package with `github_tag`) use the
  committer date of the tagged commit. Whoever pushes the tag sets that date, so
  a new tag on a backdated commit passes the cutoff at once; review a version
  first, then pin it or record it in [`mise.lock`](/dev-tools/mise-lock.html).
  An `aqua:` package downloading from GitHub releases uses the release's publish
  date even when listing versions from tags.
- A branch of a [declared skill](/dev-tools/skills.html#upgrading-declared-skills)
  is held back by committer dates the same way. Review a skill's changes before
  committing the new commit in `mise.lock`.
- `conda:` solves the environment without packages released after the cutoff, so
  a new build of an older tool or dependency version is held back too (see
  [the exception for exact versions](/security/release-age.html#what-the-cutoff-applies-to)). Release
  dates come from the channel index time, or the builder's build time when
  unindexed; packages with neither are kept.
- Backends other than `conda:`, `npm:`, and `pypi:` hold back the tool's own
  version, not dependencies its installer or compiler fetches. See the
  [npm](/dev-tools/backends/npm.html) and [PyPI](/dev-tools/backends/pypi.html)
  backend pages for how they pass the cutoff to their package managers.

### What the cutoff applies to

The cutoff applies when mise has to choose a version, for a prefix such as
`node@24` or for `latest`. These are not filtered:

- An exact version such as `node@24.0.0`. For `conda:`, an exact version names
  no build and no dependency, so its solve still leaves out packages released
  after the cutoff where older ones do. A version that has an older build is
  installed from it. A version with none is installed from its newer builds. If
  those cannot be solved with older dependencies, newer ones are allowed, and
  mise then drops each one it can without bringing in another.
- A version recorded in [`mise.lock`](/dev-tools/mise-lock.html), so a reviewed
  selection stays reproducible while the release is inside the window. `npm:`
  and `pypi:` still apply the cutoff to transitive dependencies that the lockfile
  does not record. Installing a platform recorded in the lockfile does not solve
  again, but `conda:` does solve for `mise lock` and for a platform the lockfile
  lacks. A `latest` or prefix request gets no exception there, so that solve can
  fail if the platform only has builds of the recorded version inside the cutoff.
- An installed version that matches the request. The cutoff limits which new
  versions mise downloads; it does not deactivate one you have. `mise lock` with
  a configured cutoff, rather than the default, re-checks installed matches.

Two release tags can spell one version, such as `2.0.0` and `v2.0.0`. For
`github:`, `gitlab:` and `forgejo:` tools, a version the cutoff chose is
installed from a release of it that is older than the cutoff. If the only
release mise finds for it is newer, the install fails instead.

For `packslip:` tools, mise compares the cutoff with the release's verified
transparency-log time; see
[packslip verification](/dev-tools/packslip-verification.html#minimum-release-age).
The installer script and `mise self-update` apply their own delay to mise
releases; see [Installer options](/installing-mise.html#installer-options) and
[Updating mise](/installing-mise.html#updating).

### Per-tool cutoffs and exclusions

Set `minimum_release_age` as a tool option to override the global value for one
tool:

```toml
[settings]
minimum_release_age = "7d"

[tools.trivy]
version = "latest"
minimum_release_age = "1d" # security scanner updates are time-sensitive
```

The `--minimum-release-age` flag on commands such as `mise install`, `mise use`,
`mise upgrade` and `mise lock` overrides both. The order is: the flag, then the
tool option, then the setting or the built-in default.

To take one newer release before it passes the cutoff, run the command with
`0s` for just that tool, for example `mise upgrade --minimum-release-age 0s gh`.
The flag applies to that command only. A version you install this way is not
downgraded by a later `mise upgrade` that resolves to an older release.

To exempt tools from the setting and the default, list them in
[`minimum_release_age_excludes`](/configuration/settings.html#minimum_release_age_excludes):

```toml
[settings]
minimum_release_age = "7d"
minimum_release_age_excludes = ["trivy", "npm:*"]
```

An entry can be a backend wildcard (`npm:*`), a tool short name (`trivy`) or a
full backend ID (`npm:prettier`). A tool option or the flag still applies to an
excluded tool. Exclusions from several config files are merged, so a project can
add to the global list without repeating it.

Compare [the risks and default protections](/security.html#what-mise-protects-against).
