---
description: "Check how a backend verifies a download and identify which upstream keys or digests you rely on."
---

# Verify downloads

Check how a backend verifies a download and identify which upstream keys or digests you rely on.

## Download verification

<a id="software-verification"></a>

What mise checks depends on the backend and on what the upstream project
publishes. A checksum shows that the bytes match an expected digest. A signature
or provenance check also ties the artifact to a signer or a build. The expected
checksum, key or identity has to come from a source you trust.

To see which checks apply to a tool, run [`mise tool`](/cli/tool.html) and read
the `Security` line:

```sh
mise tool jq
# Security: checksum (sha256), github_attestations
```

| Backend or tool             | Checks                                                                                                                                                                                                                            | Settings and options                                                                                                                                                                                                                                                                                                                                            |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `aqua:`                     | Checksums, Cosign and Minisign signatures, SLSA provenance and GitHub artifact attestations, as the aqua registry declares them for the tool                                                                                      | [`aqua.cosign`](/configuration/settings.html#aqua.cosign), [`aqua.minisign`](/configuration/settings.html#aqua.minisign), [`aqua.slsa`](/configuration/settings.html#aqua.slsa), [`aqua.github_attestations`](/configuration/settings.html#aqua.github_attestations)                                                                                            |
| `github:`                   | GitHub artifact attestations when a github.com release publishes them; SLSA provenance when the tool names its signer                                                                                                             | [`github.github_attestations`](/configuration/settings.html#github.github_attestations), [`github.slsa`](/configuration/settings.html#github.slsa), and the [`github_attestations`](/dev-tools/backends/github.html#github-attestations) and [`slsa_signer_identity`](/dev-tools/backends/github.html#slsa-signer-identity-and-slsa-signer-issuer) tool options |
| `packslip:`                 | A signed release manifest, artifact digests and a pinned signer; see [verification and policy](/dev-tools/packslip-verification.html)                                                                                             | [Tool options](/dev-tools/backends/packslip.html#tool-options)                                                                                                                                                                                                                                                                                                  |
| Node.js                     | Checksums from `SHASUMS256.txt` and its OpenPGP signature, which must be present except on unofficial-builds                                                                                                                      | [`node.verify`](/configuration/settings.html#node.verify), [`node.gpg_verify`](/configuration/settings.html#node.gpg_verify)                                                                                                                                                                                                                                    |
| `npm:`                      | Sigstore provenance of the tool's own package, when it publishes one; only with the embedded aube package manager, and not for an unlocked install from a downloaded archive ([details](/dev-tools/backends/npm.html#provenance)) | [`npm.provenance`](/configuration/settings.html#npm.provenance)                                                                                                                                                                                                                                                                                                 |
| Go, Deno and Bun            | The SHA-256 checksum published with each release                                                                                                                                                                                  | [`go.skip_checksum`](/configuration/settings.html#go.skip_checksum), for Go                                                                                                                                                                                                                                                                                     |
| Swift on Linux              | OpenPGP signatures                                                                                                                                                                                                                | [`swift.gpg_verify`](/configuration/settings.html#swift.gpg_verify)                                                                                                                                                                                                                                                                                             |
| Zig                         | Minisign signatures, always                                                                                                                                                                                                       | None                                                                                                                                                                                                                                                                                                                                                            |
| Precompiled Ruby and Python | GitHub artifact attestations                                                                                                                                                                                                      | [`ruby.github_attestations`](/configuration/settings.html#ruby.github_attestations), [`python.github_attestations`](/configuration/settings.html#python.github_attestations)                                                                                                                                                                                    |

These checks are on by default. Setting the global
[`github_attestations`](/configuration/settings.html#github_attestations) or
[`slsa`](/configuration/settings.html#slsa) setting to `false` turns that check
off for the `aqua:` and `github:` backends. For precompiled Python and Ruby,
`github_attestations` is only the default, and an explicit
`python.github_attestations` or `ruby.github_attestations` overrides it.

mise verifies OpenPGP, Cosign, Minisign, SLSA and attestations itself, so it
needs no `gpg`, `cosign` or `gh` executable. If a check fails, read the
underlying error before you turn a setting off; see
[checksum errors](/errors.html#checksum-mismatch).

A [lockfile](/dev-tools/mise-lock.html#provenance-and-security) records checksums
and the provenance mise verified, and later installs reuse that result instead
of checking again. Set
[`locked_verify_provenance`](/configuration/settings.html#locked_verify_provenance)
or turn on [paranoid mode](/paranoid.html) to re-verify on every install.
Neither re-checks a tool that is already installed. The `npm:` provenance check
is not reused from the lockfile: where the table above says it applies, it runs
each time mise installs the tool. The lockfile records the repository the
provenance names, and a later install of that version must show the same
repository; see [npm provenance](/dev-tools/backends/npm.html#provenance).

mise checks its own releases too: `mise self-update` verifies each release's
signature before it replaces the binary. See
[self-update verification](/dev-tools/packslip-verification.html#self-update)
for the checks and [Updating mise](/installing-mise.html#updating) for the
commands.

Compare [the risks and default protections](/security.html#what-mise-protects-against).
