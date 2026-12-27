---
description: "Produce a CycloneDX inventory for a project and check which tools and artifacts it includes."
---

# Inventory project tools

Produce a CycloneDX inventory for a project and check which tools and artifacts it includes.

## Software bill of materials

[`mise sbom`](/cli/sbom.html) prints a [CycloneDX](https://cyclonedx.org/) 1.6
JSON document of the tools a project uses, for a security or compliance process
that asks for one:

```sh
mise lock
```

```sh
mise sbom --no-global > mise.cdx.json
```

It covers the same tools as [`mise audit`](/cli/audit.html), which checks them
for known vulnerabilities, and takes the same `--monorepo` and `--no-global`
flags. Installed versions that no config asks for are left out; check those with
`mise audit --inactive`. Without `--no-global` it also lists the tools of your
global config. A tool whose [`os`](/dev-tools/#tool-options) excludes the
machine you run it on is left out, with a warning.

Each tool version is one component. The same version from two sources, such as
two registries set with tool options, is two, and `mise:option:*` properties say
which:

| Field                | Content                                                                                  |
| -------------------- | ---------------------------------------------------------------------------------------- |
| `name`, `version`    | The name in your config and the version it resolves to                                   |
| `purl`               | The [package URL](https://github.com/package-url/purl-spec), when the tool has one       |
| `externalReferences` | A `distribution` for each locked artifact (URL, hash, platform) and the `vcs` repository |
| `properties`         | `mise:backend`, `mise:requested`, `mise:source`, `mise:locked`, provenance and signer    |

For example, the jq entry of a project that asks for `"github:jqlang/jq" = "1.7"`
and has locked Linux, shortened:

```json
{
  "type": "application",
  "bom-ref": "pkg:github/jqlang/jq@jq-1.7",
  "name": "github:jqlang/jq",
  "version": "1.7",
  "purl": "pkg:github/jqlang/jq@jq-1.7",
  "externalReferences": [
    { "type": "vcs", "url": "https://github.com/jqlang/jq" },
    {
      "type": "distribution",
      "url": "https://github.com/jqlang/jq/releases/download/jq-1.7/jq-linux-amd64",
      "comment": "linux-x64",
      "hashes": [{ "alg": "SHA-256", "content": "5942c9b0…" }]
    }
  ],
  "properties": [{ "name": "mise:source", "value": "mise.toml" }]
}
```

### Platforms

The document lists the artifacts of every platform in
[`mise.lock`](/dev-tools/mise-lock.html), not only the current one, so it
describes what the project can install wherever it is generated. Run
[`mise lock`](/cli/lock.html) first: a tool without a lockfile entry is listed
with no artifacts and `mise:locked` set to `false`.

### Versions that do not resolve

When mise cannot tell which version a request means, the tool is listed without
one and the command exits with status 1. That is so for a rolling channel that
cannot be looked up, and for an asdf or vfox plugin that is not installed,
unless `mise.lock` records the version or that version is installed.

### Package URLs

- `npm:`, `pipx:`, `cargo:`, `gem:`, and `dotnet:` tools get the URL of their
  registry package; `go:` tools get their module (ending before `/cmd/`).
- Tools released from GitHub (`github:`, `aqua:`, `packslip:`) and core Node,
  Python, Deno, Bun, and Erlang get their repository and release tag; core Go is
  `pkg:golang/stdlib`. The release tag comes from `mise.lock` or the tool's
  version list; when neither is available (such as offline with nothing locked),
  the URL has no version.
- GitLab releases use `pkg:generic` with a `vcs_url`. Other tools, and packages
  from a private registry, have no `purl` and are still listed.

### Limits

The document lists what mise installs, not what is inside it: dependencies of an
npm or Python package or of a conda environment are not listed, and neither are
licenses. Its dependency completeness is marked `unknown`. Download URLs have
logins and credential parameters removed (for a forge on a custom API, the URL
is the API one mise downloads from), and config paths are given relative to the
repository, or to `~`.

Compare [the risks and default protections](/security.html#what-mise-protects-against).
