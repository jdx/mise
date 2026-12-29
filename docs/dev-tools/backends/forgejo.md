---
description: "Install prebuilt tools from Forgejo release assets on Codeberg or another Forgejo server."
---

# forgejo backend

The `forgejo` backend installs a tool from the release assets of a Forgejo
repository. It uses [Codeberg](https://codeberg.org) unless you set `api_url`
for another Forgejo or Gitea server. It shares its implementation with the
[github backend](/dev-tools/backends/github.html) and accepts the same
[tool options](/dev-tools/backends/github.html#tool-options), except the
GitHub-only attestation and SLSA options.

## Usage

For a repository on Codeberg (the default host), leave out `api_url`. Replace
`owner/repo` with a Codeberg repository that publishes release assets:

```sh
mise use forgejo:owner/repo
```

```toml [mise.toml]
[tools]
"forgejo:owner/repo" = "latest"
```

For another Forgejo or Gitea server, set `api_url` to its `/api/v1` base URL.
Forgejo Runner publishes Linux binaries on `code.forgejo.org`, so on Linux you
can install it in the current project and run it:

```sh
mise use 'forgejo:forgejo/runner[api_url=https://code.forgejo.org/api/v1,bin=forgejo-runner]'
mise exec -- forgejo-runner --version
```

Quote the argument so the shell does not expand the brackets. This adds the
following entry to `mise.toml`. Add `-g` to `mise use` for a global tool.

```toml
[tools]
"forgejo:forgejo/runner" = { version = "latest", api_url = "https://code.forgejo.org/api/v1", bin = "forgejo-runner" }
```

This installs the runner executable; registering it with a server and running
it as a service are separate steps.

## Differences from the github backend

| Behavior                                         | github                                                       | forgejo                                                                                |
| ------------------------------------------------ | ------------------------------------------------------------ | -------------------------------------------------------------------------------------- |
| Default `api_url`                                | `https://api.github.com`                                     | `https://codeberg.org/api/v1`                                                          |
| Checksums found automatically                    | The digest GitHub reports, or a checksum file in the release | A checksum file in the release                                                         |
| GitHub artifact attestations and SLSA provenance | Checked                                                      | Not available; pin artifacts with `checksum` or [mise.lock](/dev-tools/mise-lock.html) |

Everything else works as on GitHub. Version listing reads the same number of
releases, and [`prerelease`](/dev-tools/backends/github.html#prerelease) uses
Forgejo's prerelease flag: `latest` resolves to the release Forgejo marks as
latest unless `prerelease = true` is set.

mise saves each download under the file name in the asset's download URL, the
same name `mise.lock` and a later locked install use. An archive whose URL name
has no archive extension needs
[`format`](/dev-tools/backends/github.html#format), or mise copies it as a raw
executable. A raw binary installs under that name with platform suffixes
removed, so `app_linux_amd64` becomes `app`; set
[`bin`](/dev-tools/backends/github.html#bin) or
[`rename_exe`](/dev-tools/backends/github.html#rename-exe) to choose another
command name.

## Authentication

::: warning Deprecated
Sending a token to a server with plain `http` is deprecated, and stops in
2027.12.21. Use https, or
[name the server in `FORGEJO_SERVER_URL`](/dev-tools/github-tokens.html#plain-http).
:::

Public repositories need no token. For a private repository, another server or
rate limits, set `MISE_FORGEJO_TOKEN` or another token source; see
[GitHub, GitLab, and Forgejo tokens](/dev-tools/github-tokens.html). Run
`mise token forgejo` to see which token mise uses.

## Other Forgejo servers

Set `api_url` to the server's API and provide a token for that host, for example
with `MISE_FORGEJO_ENTERPRISE_TOKEN`; see
[self-managed hosts](/dev-tools/github-tokens.html#github-enterprise). mise
downloads release assets through that server.

### `api_url` {#api-url}

The base URL of the Forgejo API. It defaults to `https://codeberg.org/api/v1`.

```toml
[tools]
"forgejo:user/repo" = { version = "latest", api_url = "https://forgejo.mycompany.com/api/v1" }
```

## Tool options

The `forgejo` backend accepts the
[github backend's tool options](/dev-tools/backends/github.html#tool-options)
for selecting assets, choosing versions, extracting files and verifying
downloads, with the differences listed above. It rejects the GitHub-only
options `github_attestations`, `slsa_signer_identity` and `slsa_signer_issuer`:
the install fails with ``option `github_attestations` is not used by the
forgejo backend``.

## Settings

The [`forgejo` settings](/configuration/settings.html#forgejo) choose the token
mise sends; see
[GitHub, GitLab, and Forgejo tokens](/dev-tools/github-tokens.html).

## Troubleshooting

| Symptom                                                  | Cause and fix                                                                                                                                                                                                                                                                                                          |
| -------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `404` or HTML response from a self-hosted instance       | `api_url` must point to the server's `/api/v1` base URL (such as `https://forgejo.mycompany.com/api/v1`), not the repository's web URL.                                                                                                                                                                                |
| Private repository returns `401` or `404`                | mise looks up tokens by the host in `api_url` and sends them only to that origin. `MISE_FORGEJO_ENTERPRISE_TOKEN` applies only to hosts other than `codeberg.org`. Check `mise token forgejo <host>`.                                                                                                                  |
| Downloaded binary has the wrong name or is not extracted | mise copies extensionless downloads as raw binaries and strips platform suffixes. Set [`format`](/dev-tools/backends/github.html#format) for an archive without an extension, or [`bin`](/dev-tools/backends/github.html#bin) / [`rename_exe`](/dev-tools/backends/github.html#rename-exe) to choose the command name. |
| Installing from a Gitea server                           | Gitea exposes the same `/api/v1` release API as Forgejo. Set `api_url = "https://<gitea-host>/api/v1"` and configure a Forgejo token for that host.                                                                                                                                                                    |
