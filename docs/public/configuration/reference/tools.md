# `tools` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

dev tools to use.

- `tools.<tool>` (`(string | table)[] | string | table`): a version of the tool, or a table with its version and options.
- `tools.<tool>.version` (`string`): version of the tool to install.
- `tools.<tool>.path` (`string`): path to a custom compiled version.
- `tools.<tool>.prefix` (`string`): version prefix to resolve.
- `tools.<tool>.ref` (`string`): version control reference to compile.
- `tools.<tool>.os` (`string | string[]`): operating system filters to install on.
- `tools.<tool>.minimum_release_age` (`string`): minimum time since a version's release before mise selects it, as a duration such as "7d" or an absolute date.
- `tools.<tool>.install_before` (`string`, deprecated): deprecated alias for minimum_release_age.
- `tools.<tool>.version_order` (`string`): ordering applied to remote versions: "source" keeps the backend's order, "semver" sorts semantic versions, "published_at" sorts by release date on github, gitlab and forgejo tools. Choices: `"source"`, `"semver"`, `"published_at"`.
- `tools.<tool>.bump` (`boolean | string | integer`): false keeps the tool out of `mise upgrade --bump` and `mise outdated --bump`, which then treat it like a plain upgrade, and out of the note about newer versions outside the configured ranges. Choices: `0`, `1`.
- `tools.<tool>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<tool>.exclude_bins` (`string | string[]`): command names of this tool that get no shim; under `mise activate` without `--shims` they stay on PATH.
- `tools.<tool>.shim` (`string`, experimental): "static" makes this tool's shims start its global version without running mise first, except in projects that declare the tool; only read from global config. Choices: `"static"`.
- `tools.<tool>.prerelease` (`boolean | string | integer`): include pre-release versions when listing versions and resolving latest. Choices: `0`, `1`.
- `tools.<tool>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64.
- `tools.<tool>.platforms.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<tool>.platform` (`table`): per-platform option overrides (alias of platforms).
- `tools.<tool>.platform.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<tool>.auto_update` (`boolean | string`): update this tool before it runs when its check is due; true, or a check interval such as "12h". Only honored in global config.
- `tools.<tool>.install_env` (`table`): environment variables during tool installation.
- `tools.<tool>.install_env.<key>` (`string | integer | boolean`): environment variable value; false removes the variable.
- `tools.<tool>.depends` (`string | string[]`): tools that must be installed before this tool.
- `tools.<tool>.lazy` (`boolean`): defer installation until one of the tool's bootstrap shims is invoked. Default: `false`.
- `tools.<tool>.lazy_bins` (`string | string[]`): bootstrap shim names for lazy tools without registry bin metadata.
- `tools.<tool>.preuninstall` (`string`): command to run before an installed version of the tool is removed.
- `tools.<tool>.postuninstall` (`string`): command to run after an installed version of the tool is removed.
- `tools.<tool>.postinstall` (`string | table`): command to run after tool installation, or on every install when requested.
- `tools.<tool>.postinstall.run` (`string`): command to run after the tool installs.
- `tools.<tool>.postinstall.when` (`string`): install runs the command only when mise installs the tool; always runs it on every mise install and mise use. Choices: `"install"`, `"always"`. Default: `"install"`.
- `tools.<github:…>` (`(string | table)[] | string | table`): a tool installed with the github backend.
- `tools.<github:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides.
- `tools.<github:…>.platforms.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<github:…>.platforms.<key>.asset_pattern` (`string`): glob (* and ?) matched against release asset names, tera templated; replaces autodetection.
- `tools.<github:…>.platforms.<key>.additional_asset_patterns` (`string | string[]`): extra archives from the same release extracted over the primary asset, in order.
- `tools.<github:…>.platforms.<key>.no_app` (`boolean | string | integer`): penalize macos .app bundle assets during autodetection. Choices: `0`, `1`.
- `tools.<github:…>.platforms.<key>.filter_bins` (`string | string[]`): only expose these binaries on PATH.
- `tools.<github:…>.platforms.<key>.checksum` (`string`): expected artifact digest as algo:hash (sha256, sha512, sha1, md5, blake3).
- `tools.<github:…>.platforms.<key>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<github:…>.platforms.<key>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<github:…>.platforms.<key>.bin` (`string`): executable name (or safe relative path) to install the downloaded binary as.
- `tools.<github:…>.platforms.<key>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<github:…>.platforms.<key>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<github:…>.platforms.<key>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<github:…>.platforms.<key>.format` (`string`): force the archive format instead of detecting it from the file name. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<github:…>.platforms.<key>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<github:…>.platforms.<key>.url` (`string`): direct download url for this platform, tera templated; skips release asset selection.
- `tools.<github:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<github:…>.platforms`.
- `tools.<github:…>.version_prefix` (`string`): release tag prefix stripped from versions and re-added when resolving tags.
- `tools.<github:…>.version_regex` (`string`): regex a release tag must match to be listed; versions are still derived from the tag as usual.
- `tools.<github:…>.asset_pattern` (`string`): glob (* and ?) matched against release asset names, tera templated; replaces autodetection.
- `tools.<github:…>.additional_asset_patterns` (`string | string[]`): extra archives from the same release extracted over the primary asset, in order.
- `tools.<github:…>.matching` (`string`): substring an asset name must contain, applied before platform autodetection.
- `tools.<github:…>.matching_regex` (`string`): regex an asset name must match, applied before platform autodetection.
- `tools.<github:…>.no_app` (`boolean | string | integer`): penalize macos .app bundle assets during autodetection. Choices: `0`, `1`.
- `tools.<github:…>.filter_bins` (`string | string[]`): only expose these binaries on PATH.
- `tools.<github:…>.format` (`string`): force the archive format instead of detecting it from the file name. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<github:…>.checksum` (`string`): expected artifact digest as algo:hash (sha256, sha512, sha1, md5, blake3).
- `tools.<github:…>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<github:…>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<github:…>.bin` (`string`): executable name (or safe relative path) to install the downloaded binary as.
- `tools.<github:…>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<github:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<github:…>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<github:…>.libc` (`string`): force strict glibc or musl asset selection on linux. Choices: `"glibc"`, `"gnu"`, `"musl"`.
- `tools.<github:…>.api_url` (`string`): api base url, for github enterprise or self-hosted instances.
- `tools.<github:…>.workflow` (`string`, experimental): file name of a github actions workflow: install the artifacts of its successful runs instead of releases.
- `tools.<github:…>.branch` (`string`, experimental): branch whose runs of workflow are versions; the repository's default branch when unset.
- `tools.<github:…>.artifact_version_regex` (`string`, experimental): regex reading a run's version from its artifact names (first capture group or whole match); without it a version is the run number and commit.
- `tools.<github:…>.github_attestations` (`boolean | string | integer`): verify github artifact attestations when available. Choices: `0`, `1`.
- `tools.<github:…>.attestations_since` (`string`): first version that must have a verified github artifact attestation, a complete semantic version.
- `tools.<github:…>.slsa_signer_identity` (`string`): expected fulcio certificate identity for slsa provenance, tera templated; requires slsa_signer_issuer: slsa provenance is verified only when both are set.
- `tools.<github:…>.slsa_signer_issuer` (`string`): expected oidc issuer for slsa provenance; requires slsa_signer_identity.
- `tools.<gitlab:…>` (`(string | table)[] | string | table`): a tool installed with the gitlab backend.
- `tools.<gitlab:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides. Same keys as `tools.<github:…>.platforms`.
- `tools.<gitlab:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<github:…>.platforms`.
- `tools.<gitlab:…>.version_prefix` (`string`): release tag prefix stripped from versions and re-added when resolving tags.
- `tools.<gitlab:…>.version_regex` (`string`): regex a release tag must match to be listed; versions are still derived from the tag as usual.
- `tools.<gitlab:…>.asset_pattern` (`string`): glob (* and ?) matched against release asset names, tera templated; replaces autodetection.
- `tools.<gitlab:…>.additional_asset_patterns` (`string | string[]`): extra archives from the same release extracted over the primary asset, in order.
- `tools.<gitlab:…>.matching` (`string`): substring an asset name must contain, applied before platform autodetection.
- `tools.<gitlab:…>.matching_regex` (`string`): regex an asset name must match, applied before platform autodetection.
- `tools.<gitlab:…>.no_app` (`boolean | string | integer`): penalize macos .app bundle assets during autodetection. Choices: `0`, `1`.
- `tools.<gitlab:…>.filter_bins` (`string | string[]`): only expose these binaries on PATH.
- `tools.<gitlab:…>.format` (`string`): force the archive format instead of detecting it from the file name. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<gitlab:…>.checksum` (`string`): expected artifact digest as algo:hash (sha256, sha512, sha1, md5, blake3).
- `tools.<gitlab:…>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<gitlab:…>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<gitlab:…>.bin` (`string`): executable name (or safe relative path) to install the downloaded binary as.
- `tools.<gitlab:…>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<gitlab:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<gitlab:…>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<gitlab:…>.libc` (`string`): force strict glibc or musl asset selection on linux. Choices: `"glibc"`, `"gnu"`, `"musl"`.
- `tools.<gitlab:…>.api_url` (`string`): api base url, for self-hosted gitlab instances.
- `tools.<forgejo:…>` (`(string | table)[] | string | table`): a tool installed with the forgejo backend.
- `tools.<forgejo:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides. Same keys as `tools.<github:…>.platforms`.
- `tools.<forgejo:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<github:…>.platforms`.
- `tools.<forgejo:…>.version_prefix` (`string`): release tag prefix stripped from versions and re-added when resolving tags.
- `tools.<forgejo:…>.version_regex` (`string`): regex a release tag must match to be listed; versions are still derived from the tag as usual.
- `tools.<forgejo:…>.asset_pattern` (`string`): glob (* and ?) matched against release asset names, tera templated; replaces autodetection.
- `tools.<forgejo:…>.additional_asset_patterns` (`string | string[]`): extra archives from the same release extracted over the primary asset, in order.
- `tools.<forgejo:…>.matching` (`string`): substring an asset name must contain, applied before platform autodetection.
- `tools.<forgejo:…>.matching_regex` (`string`): regex an asset name must match, applied before platform autodetection.
- `tools.<forgejo:…>.no_app` (`boolean | string | integer`): penalize macos .app bundle assets during autodetection. Choices: `0`, `1`.
- `tools.<forgejo:…>.filter_bins` (`string | string[]`): only expose these binaries on PATH.
- `tools.<forgejo:…>.format` (`string`): force the archive format instead of detecting it from the file name. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<forgejo:…>.checksum` (`string`): expected artifact digest as algo:hash (sha256, sha512, sha1, md5, blake3).
- `tools.<forgejo:…>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<forgejo:…>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<forgejo:…>.bin` (`string`): executable name (or safe relative path) to install the downloaded binary as.
- `tools.<forgejo:…>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<forgejo:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<forgejo:…>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<forgejo:…>.libc` (`string`): force strict glibc or musl asset selection on linux. Choices: `"glibc"`, `"gnu"`, `"musl"`.
- `tools.<forgejo:…>.api_url` (`string`): api base url, for self-hosted forgejo or gitea instances.
- `tools.<http:…>` (`(string | table)[] | string | table`): a tool installed with the http backend.
- `tools.<http:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides.
- `tools.<http:…>.platforms.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<http:…>.platforms.<key>.url` (`string`): download url, tera templated, http(s) or file://; required for each platform.
- `tools.<http:…>.platforms.<key>.headers` (`table`): request headers sent with the download, version_list_url and checksum_url requests; values are tera templated (e.g. Bearer {{ env.TOKEN }}).
- `tools.<http:…>.platforms.<key>.headers.<key>` (`string`): value of this request header; tera templated.
- `tools.<http:…>.platforms.<key>.headers_forward` (`table`): hosts each header in headers may follow a redirect to; exact hosts or *.suffix, and a header with no entry is never forwarded.
- `tools.<http:…>.platforms.<key>.headers_forward.<key>` (`string | string[]`): hosts this header may follow a redirect to: exact hosts or *.suffix.
- `tools.<http:…>.platforms.<key>.checksum` (`string`): expected artifact digest as algo:hash.
- `tools.<http:…>.platforms.<key>.checksum_url` (`string`): checksum file or manifest url, used by mise lock without downloading.
- `tools.<http:…>.platforms.<key>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<http:…>.platforms.<key>.format` (`string`): force the archive format instead of detecting it from the url. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<http:…>.platforms.<key>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<http:…>.platforms.<key>.bin` (`string`): name for a downloaded raw or compressed single binary (ignored for archives).
- `tools.<http:…>.platforms.<key>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<http:…>.platforms.<key>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<http:…>.platforms.<key>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<http:…>.platforms.<key>.filter_bins` (`string | string[]`): only expose these binaries on PATH.
- `tools.<http:…>.platforms.<key>.windows_script_interpreter` (`string`): windows only: write a .cmd launcher running the raw script with this interpreter.
- `tools.<http:…>.platforms.<key>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<http:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<http:…>.platforms`.
- `tools.<http:…>.url` (`string`): download url, tera templated, http(s) or file://; required for each platform.
- `tools.<http:…>.checksum` (`string`): expected artifact digest as algo:hash.
- `tools.<http:…>.checksum_url` (`string`): checksum file or manifest url, used by mise lock without downloading.
- `tools.<http:…>.checksum_expr` (`string`): expr-lang expression extracting algo:hash from the checksum_url manifest.
- `tools.<http:…>.headers` (`table`): request headers sent with the download, version_list_url and checksum_url requests; values are tera templated (e.g. Bearer {{ env.TOKEN }}).
- `tools.<http:…>.headers.<key>` (`string`): value of this request header; tera templated.
- `tools.<http:…>.headers_forward` (`table`): hosts each header in headers may follow a redirect to; exact hosts or *.suffix, and a header with no entry is never forwarded.
- `tools.<http:…>.headers_forward.<key>` (`string | string[]`): hosts this header may follow a redirect to: exact hosts or *.suffix.
- `tools.<http:…>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<http:…>.format` (`string`): force the archive format instead of detecting it from the url. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<http:…>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<http:…>.bin` (`string`): name for a downloaded raw or compressed single binary (ignored for archives).
- `tools.<http:…>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<http:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<http:…>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<http:…>.filter_bins` (`string | string[]`): only expose these binaries on PATH.
- `tools.<http:…>.shared_extraction` (`boolean | string | integer`): share extracted content between installs with identical artifacts. Choices: `0`, `1`.
- `tools.<http:…>.windows_script_interpreter` (`string`): windows only: write a .cmd launcher running the raw script with this interpreter.
- `tools.<http:…>.version_list_url` (`string`): url returning the version list (text, json or html).
- `tools.<http:…>.version_regex` (`string`): regex extracting versions from the list (first capture group or whole match).
- `tools.<http:…>.version_json_path` (`string`): jq-like path extracting versions from json, such as .[].version.
- `tools.<http:…>.version_expr` (`string`): expr-lang expression post-processing versions (variables: body, versions).
- `tools.<http:…>.version_date_url` (`string`): url holding release dates; defaults to the version_list_url body.
- `tools.<http:…>.version_date_next_expr` (`string`): expr-lang expression returning the url of the next page of version_date_url, or nil after the last (variables: body, url).
- `tools.<http:…>.version_date_expr` (`string`): expr-lang expression mapping each version to its release date, as a list of [version, date] pairs or a map of version to date (variables: body, bodies, versions).
- `tools.<s3:…>` (`(string | table)[] | string | table`): a tool installed with the s3 backend.
- `tools.<s3:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides.
- `tools.<s3:…>.platforms.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<s3:…>.platforms.<key>.url` (`string`): s3://bucket/key object url, tera templated; required for each platform.
- `tools.<s3:…>.platforms.<key>.checksum` (`string`): expected artifact digest as algo:hash.
- `tools.<s3:…>.platforms.<key>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<s3:…>.platforms.<key>.format` (`string`): force the archive format when the object key has no usable extension. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<s3:…>.platforms.<key>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<s3:…>.platforms.<key>.bin` (`string`): executable name (or safe relative path) to install the downloaded binary as.
- `tools.<s3:…>.platforms.<key>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<s3:…>.platforms.<key>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<s3:…>.platforms.<key>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<s3:…>.platforms.<key>.region` (`string`): aws region used for the s3 client.
- `tools.<s3:…>.platforms.<key>.endpoint` (`string`): custom s3-compatible endpoint url (minio and similar); enables path-style addressing.
- `tools.<s3:…>.platforms.<key>.version_list_url` (`string`): s3:// url of a manifest file listing versions.
- `tools.<s3:…>.platforms.<key>.version_prefix` (`string`): s3 key prefix to list objects under for version discovery.
- `tools.<s3:…>.platforms.<key>.version_regex` (`string`): regex extracting versions from the manifest or object keys.
- `tools.<s3:…>.platforms.<key>.version_json_path` (`string`): jq-like path extracting versions from json, such as .[].version.
- `tools.<s3:…>.platforms.<key>.version_expr` (`string`): expr-lang expression post-processing versions (variables: body, versions).
- `tools.<s3:…>.platforms.<key>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<s3:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<s3:…>.platforms`.
- `tools.<s3:…>.url` (`string`): s3://bucket/key object url, tera templated; required for each platform.
- `tools.<s3:…>.checksum` (`string`): expected artifact digest as algo:hash.
- `tools.<s3:…>.size` (`integer | string`): expected artifact size in bytes.
- `tools.<s3:…>.format` (`string`): force the archive format when the object key has no usable extension. Choices: `"tar.gz"`, `"tgz"`, `"gz"`, `"tar.xz"`, `"txz"`, `"xz"`, `"tar.bz2"`, `"tbz2"`, `"tbz"`, `"bz2"`, `"tar.zst"`, `"tzst"`, `"zst"`, `"tar"`, `"zip"`, `"vsix"`, `"7z"`, `"tar.br"`, `"tbr"`, `"br"`, `"tar.lz4"`, `"tlz4"`, `"lz4"`, `"tar.sz"`, `"tsz"`, `"sz"`, `"rar"`, `"msi"`, `"dmg"`, `"pkg"`, `"raw"`.
- `tools.<s3:…>.strip_components` (`integer | string`): leading directory components to strip on extract (auto 1 for single-root archives).
- `tools.<s3:…>.bin` (`string`): executable name (or safe relative path) to install the downloaded binary as.
- `tools.<s3:…>.rename_exe` (`string | table`): rename the extracted executable: a name, or a table of glob = new name.
- `tools.<s3:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<s3:…>.bin_path` (`string`): directory inside the install that contains binaries (tera templated).
- `tools.<s3:…>.region` (`string`): aws region used for the s3 client.
- `tools.<s3:…>.endpoint` (`string`): custom s3-compatible endpoint url (minio and similar); enables path-style addressing.
- `tools.<s3:…>.version_list_url` (`string`): s3:// url of a manifest file listing versions.
- `tools.<s3:…>.version_prefix` (`string`): s3 key prefix to list objects under for version discovery.
- `tools.<s3:…>.version_regex` (`string`): regex extracting versions from the manifest or object keys.
- `tools.<s3:…>.version_json_path` (`string`): jq-like path extracting versions from json, such as .[].version.
- `tools.<s3:…>.version_expr` (`string`): expr-lang expression post-processing versions (variables: body, versions).
- `tools.<aqua:…>` (`(string | table)[] | string | table`): a tool installed with the aqua backend.
- `tools.<aqua:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides. Same keys as `tools.<http:…>.platforms`.
- `tools.<aqua:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<http:…>.platforms`.
- `tools.<aqua:…>.symlink_bins` (`boolean | string | integer`): expose only the registry-declared binaries through a filtered bin directory. Choices: `0`, `1`.
- `tools.<aqua:…>.rename_exe` (`string | table`): expose a registry-declared executable under another name: a name, or a table of executable name or glob = new name.
- `tools.<aqua:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<aqua:…>.libc` (`string`): force strict glibc or musl asset selection on linux. Choices: `"glibc"`, `"gnu"`, `"musl"`.
- `tools.<aqua:…>.slsa_signer_identity` (`string`): expected fulcio certificate subject for slsa provenance; requires slsa_signer_issuer.
- `tools.<aqua:…>.slsa_signer_issuer` (`string`): expected oidc issuer for slsa provenance; requires slsa_signer_identity.
- `tools.<aqua:…>.vars` (`table`): values for aqua registry template variables.
- `tools.<aqua:…>.vars.<name>` (`string`): value of this aqua registry template variable.
- `tools.<cargo:…>` (`(string | table)[] | string | table`): a tool installed with the cargo backend.
- `tools.<cargo:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides.
- `tools.<cargo:…>.platforms.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<cargo:…>.platforms.<key>.bin` (`string`): binary to install when a crate has several (cargo install --bin).
- `tools.<cargo:…>.platforms.<key>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<cargo:…>.platform` (`table`): per-platform option overrides (alias of platforms).
- `tools.<cargo:…>.platform.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<cargo:…>.platform.<key>.bin` (`string`): binary to install when a crate has several (cargo install --bin).
- `tools.<cargo:…>.platform.<key>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<cargo:…>.features` (`string | string[]`): crate features to enable (cargo install --features); skips cargo-binstall.
- `tools.<cargo:…>.default-features` (`boolean | string | integer`): set to false to pass --no-default-features; skips cargo-binstall. Choices: `0`, `1`.
- `tools.<cargo:…>.bin` (`string`): binary to install when a crate has several (cargo install --bin).
- `tools.<cargo:…>.rename_exe` (`string | table`): rename the installed executable: a name, or a table of glob = new name.
- `tools.<cargo:…>.rename_exe.<key>` (`string`): new name for the executables matching this glob.
- `tools.<cargo:…>.crate` (`string`): crate to install when a git repository contains several.
- `tools.<cargo:…>.locked` (`boolean | string | integer`): pass --locked to cargo install (default true). Choices: `0`, `1`.
- `tools.<cargo:…>.registry` (`string`): name of a Cargo registry to install from, overriding cargo.registry_name; "crates-io" for crates.io.
- `tools.<nix:…>` (`(string | table)[] | string | table`, experimental): a tool installed from the Nix binary cache.
- `tools.<nix:…>.build` (`boolean | string`): build the tool on this machine if the Nix binary cache doesn't have it (default false).
- `tools.<npm:…>` (`(string | table)[] | string | table`): a tool installed with the npm backend.
- `tools.<npm:…>.with` (`string | string[]`): registry packages, such as plugins, installed beside the tool so that it can load them; they get no shims (embedded aube only).
- `tools.<npm:…>.allow_builds` (`boolean | string | string[]`): dependency packages whose build scripts are approved; true approves all.
- `tools.<npm:…>.trust_policy_excludes` (`string | string[]`): packages or version ranges exempt from aube's trustPolicy no-downgrade check.
- `tools.<npm:…>.allow_low_downloads` (`boolean | string`): approve the requested package past aube's reputation checks.
- `tools.<npm:…>.allow_exotic_deps` (`boolean | string | string[]`): dependencies allowed from non-registry sources (git, file, tarball url); true allows all.
- `tools.<npm:…>.aube_args` (`string`): extra arguments for aube add --global (only with npm.package_manager = aube_cli).
- `tools.<npm:…>.pnpm_args` (`string`): extra arguments for pnpm installs (shell-split).
- `tools.<npm:…>.bun_args` (`string`): extra arguments for bun installs (shell-split).
- `tools.<npm:…>.npm_args` (`string`): extra arguments for npm installs (shell-split).
- `tools.<npm:…>.node` (`string`): mise-managed Node version this tool's executables always run on (embedded aube only).
- `tools.<pypi:…>` (`(string | table)[] | string | table`): a tool installed with the pypi backend.
- `tools.<pypi:…>.extras` (`string | string[]`): python package extras to install.
- `tools.<pypi:…>.with` (`string | string[]`): additional python requirements installed into the tool environment (requires uv).
- `tools.<pypi:…>.expose` (`string | string[]`): extra requirements whose executables are exposed (requires uv 0.8.5+).
- `tools.<pypi:…>.dependency_prereleases` (`string`): uv prerelease policy for dependency resolution (requires uv). Choices: `"disallow"`, `"allow"`, `"if-necessary"`, `"explicit"`.
- `tools.<pypi:…>.allow_builds` (`boolean | string | string[]`): packages a locked dependency graph may build from source where no wheel fits; true allows all (requires uv and a dependency graph).
- `tools.<pypi:…>.indexes` (`table[]`): extra uv package indexes: an array of { name, url, explicit } tables (requires uv and a dependency graph).
- `tools.<pypi:…>.indexes[].name` (`string`): unique index name: ASCII letters, digits, dashes and underscores.
- `tools.<pypi:…>.indexes[].url` (`string`): index url, without credentials.
- `tools.<pypi:…>.indexes[].explicit` (`boolean`): only use this index for packages pinned to it in sources.
- `tools.<pypi:…>.indexes[].exclude-newer` (`false`): false skips the minimum_release_age cutoff for this index, which serves no upload times.
- `tools.<pypi:…>.sources` (`table`): pin packages to a named entry of indexes: a table of package = { index = "name" } (requires uv and a dependency graph).
- `tools.<pypi:…>.sources.<key>` (`table`): the index a package is installed from.
- `tools.<pypi:…>.sources.<key>.index` (`string`): name of an entry in indexes.
- `tools.<pypi:…>.python` (`string`): mise-managed CPython version for this tool (minor or exact patch).
- `tools.<pypi:…>.package_name` (`string`): distribution name for git sources, used to attach extras.
- `tools.<pypi:…>.pipx_args` (`string`): extra arguments for pipx install (shell-split).
- `tools.<pypi:…>.uvx` (`boolean | string | integer`): set to false to install with pipx instead of uv. Choices: `0`, `1`.
- `tools.<pypi:…>.uvx_args` (`string`): extra arguments for uv tool install (shell-split).
- `tools.<pypi:…>.registry_url` (`string`): url the tool is listed, locked and installed from, with a {} placeholder for the package name.
- `tools.<pypi:…>.registry_index` (`string`): how locking and installs use registry_url: default replaces PyPI, priority searches it before PyPI. Choices: `"default"`, `"priority"`.
- `tools.<pipx:…>` (`(string | table)[] | string | table`): a tool installed with the pypi backend. Same keys as `tools.<pypi:…>`.
- `tools.<gem:…>` (`(string | table)[] | string | table`): a tool installed with the gem backend.
- `tools.<gem:…>.source` (`string`): gem registry http(s) url used to resolve and install this gem.
- `tools.<go:…>` (`(string | table)[] | string | table`): a tool installed with the go backend.
- `tools.<go:…>.tags` (`string | string[]`): build tags passed to go install -tags.
- `tools.<conda:…>` (`(string | table)[] | string | table`): a tool installed with the conda backend.
- `tools.<conda:…>.channel` (`string`): conda channel to resolve the package from (default conda-forge).
- `tools.<spm:…>` (`(string | table)[] | string | table`): a tool installed with the spm backend.
- `tools.<spm:…>.platforms` (`table`): per-platform option overrides keyed by `<os>-<arch>`, such as linux-x64 or macos-arm64; or per-platform option overrides.
- `tools.<spm:…>.platforms.<key>` (`table`): options for this platform, overriding the same options set for the whole tool.
- `tools.<spm:…>.platforms.<key>.provider` (`string`): git host used for release info and assets. Choices: `"github"`, `"gitlab"`.
- `tools.<spm:…>.platforms.<key>.api_url` (`string`): provider api url, for self-hosted instances.
- `tools.<spm:…>.platforms.<key>.artifactbundle` (`boolean | string | integer`): true requires an artifactbundle, false forces a source build, unset tries the bundle first. Choices: `0`, `1`.
- `tools.<spm:…>.platforms.<key>.artifactbundle_asset` (`string`): specific *.artifactbundle.zip release asset to use.
- `tools.<spm:…>.platforms.<key>.skills` (`boolean | string | integer`): false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`. Choices: `0`, `1`.
- `tools.<spm:…>.platform` (`table`): per-platform option overrides (alias of platforms). Same keys as `tools.<spm:…>.platforms`.
- `tools.<spm:…>.provider` (`string`): git host used for release info and assets. Choices: `"github"`, `"gitlab"`.
- `tools.<spm:…>.api_url` (`string`): provider api url, for self-hosted instances.
- `tools.<spm:…>.artifactbundle` (`boolean | string | integer`): true requires an artifactbundle, false forces a source build, unset tries the bundle first. Choices: `0`, `1`.
- `tools.<spm:…>.artifactbundle_asset` (`string`): specific *.artifactbundle.zip release asset to use.
- `tools.<spm:…>.filter_bins` (`string | string[]`): executable products to install.
- `tools.<spm:…>.install_command` (`string`): command run in the checkout instead of swift build; incompatible with filter_bins.
- `tools.<packslip:…>` (`(string | table)[] | string | table`): a tool installed with the packslip backend.
- `tools.<packslip:…>.variant` (`string`): publisher-declared alternative build to select, such as fips.
- `tools.<packslip:…>.libc` (`string`): force strict glibc or musl artifact selection on linux. Choices: `"glibc"`, `"gnu"`, `"musl"`.
- `tools.<packslip:…>.pubkey` (`string`): minisign public key line or path to a .pub file pinning the signer.
- `tools.<packslip:…>.identity` (`string`): exact keyless signer certificate identity.
- `tools.<packslip:…>.identity_prefix` (`string`): keyless signer certificate identity prefix.
- `tools.<packslip:…>.workflow` (`string | string[]`): repository workflow file, or a list of them, that signs releases on a tag (or on the ref a name ends with, as in release.yml@refs/heads/main); github.com projects only, not valid with pubkey, identity, identity_prefix, or issuer.
- `tools.<packslip:…>.environment` (`string`): deployment environment the signing job must have run in, such as the GitHub environment that holds a release for approval; not valid with pubkey.
- `tools.<packslip:…>.list_identity_prefix` (`string`): separate identity prefix for the vendor release list; needs an issuer, not valid with pubkey.
- `tools.<packslip:…>.issuer` (`string`): oidc issuer for the keyless signer.
- `tools.<packslip:…>.allow_unlogged` (`boolean | string | integer`): accept key-signed bundles without transparency-log evidence. Choices: `0`, `1`.
- `tools.<packslip:…>.trusted_root` (`string`): absolute path (or ~/ path) to the Sigstore trusted_root.json of the private instance that signs this tool's releases, in place of Sigstore's public trust root.
- `tools.<packslip:…>.ignore_requirements` (`boolean | string | integer`): install despite confirmed host requirement failures. Choices: `0`, `1`.
- `tools.<packslip:…>.trust` (`string`): vendor exempts this tool from configured packslip stampers. Choices: `"vendor"`.
- `tools.<spinel:…>` (`(string | table)[] | string | table`, experimental): a tool installed with the spinel backend.
- `tools.<spinel:…>.entrypoint` (`string`): ruby file to compile, relative to the repository root (default main.rb).
- `tools.<spinel:…>.bin` (`string`): name of the executable written to bin/ (default: the repository name).
- `tools.<spinel:…>.tag_prefix` (`string`): text before the version in each git tag, such as v.
- `tools.<spinel:…>.source_ref` (`string`): full 40-character commit SHA to build instead of the tag.
- `tools.<spinel:…>.spinel` (`string`): spinel compiler to run (default: spinel on PATH).
- `tools.python` (`(string | table)[] | string | table`): the core python tool.
- `tools.python.patch_sysconfig` (`boolean | string | integer`): patch sysconfig paths of precompiled python after install (default true, unix only). Choices: `0`, `1`.
- `tools.python.virtualenv` (`string`, deprecated): virtualenv path to activate; use env._.python.venv instead.
- `tools.java` (`(string | table)[] | string | table`): the core java tool.
- `tools.java.release_type` (`string`): jdk metadata channel: ga (default) or ea for early access builds. Choices: `"ga"`, `"ea"`.
- `tools.rust` (`(string | table)[] | string | table`): the core rust tool.
- `tools.rust.profile` (`string`): rustup profile to install, such as minimal, default or complete.
- `tools.rust.components` (`string | string[]`): rustup components to install.
- `tools.rust.targets` (`string | string[]`): rustup targets to install, for cross-compilation.
- `tools.rust.mr_boxington` (`boolean | string | integer`): wrap cargo with mr boxington (mbx); needs mr-boxington in tools (default false). Choices: `0`, `1`.
- `tools.dotnet` (`(string | table)[] | string | table`): the core dotnet tool.
- `tools.dotnet.runtime` (`string`): install a shared runtime instead of the sdk; the version is the runtime version. Choices: `"dotnet"`, `"aspnetcore"`, `"windowsdesktop"`.
- `tools.dotnet-core` (`(string | table)[] | string | table`): the core dotnet tool.
- `tools.dotnet-core.runtime` (`string`): install a shared runtime instead of the sdk; the version is the runtime version. Choices: `"dotnet"`, `"aspnetcore"`, `"windowsdesktop"`.

## Examples

### `tools`

```toml
[tools]
node = "22"                       # the latest 22.x
python = ["3.13", "3.12"]         # both installed; the first is the default
terraform = "latest"
"npm:prettier" = "3"              # tools from any backend, not just the registry
"github:cli/cli" = "2"
```

### `tools.<tool>`

```toml
[tools]
go = "1.24"
python = ["3.13", "3.12"]         # the first version is the default

[tools.node]
version = "22"
postinstall = "corepack enable"

[tools.terraform]
version = "1.9"
os = ["linux", "macos"]
```

### `tools.<tool>.version`

```toml
[tools.node]
version = "22"                    # a prefix: the newest 22.x.y

[tools.python]
version = "latest"

[tools.ruby]
version = "ref:master"            # build a branch or tag from source
```

### `tools.<tool>.os`

```toml
# Only install on the systems that need it.
[tools.watchman]
version = "latest"
os = ["linux", "macos"]

[tools."aqua:microsoft/PowerShell"]
version = "latest"
os = "windows"
```

### `tools.<tool>.minimum_release_age`

```toml
# Skip versions that were released less than a week ago.
[tools.node]
version = "latest"
minimum_release_age = "7d"
```

### `tools.<tool>.platforms`

```toml
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platforms]
linux-x64 = { url = "https://example.com/my-cli-1.2.3-linux-amd64.tar.gz" }
macos-arm64 = { url = "https://example.com/my-cli-1.2.3-darwin-arm64.tar.gz" }
```

### `tools.<tool>.platforms.<key>`

```toml
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platforms.linux-x64]
url = "https://example.com/my-cli-1.2.3-linux-amd64.tar.gz"
```

### `tools.<tool>.platform`

```toml
# `platform` is another name for `platforms`
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platform]
linux-x64 = { url = "https://example.com/my-cli-1.2.3-linux-amd64.tar.gz" }
macos-arm64 = { url = "https://example.com/my-cli-1.2.3-darwin-arm64.tar.gz" }
```

### `tools.<tool>.platform.<key>`

```toml
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platform.macos-arm64]
url = "https://example.com/my-cli-1.2.3-darwin-arm64.tar.gz"
```

### `tools.<tool>.auto_update`

```toml
# In global config: update the tool before it runs, checking at most every 12 hours
[tools.node]
version = "22"
auto_update = "12h"
```

### `tools.<tool>.install_env`

```toml
[tools.ruby]
version = "3.4"
install_env = { RUBY_CONFIGURE_OPTS = "--disable-install-doc" }

[tools.python]
version = "3.13"
install_env = { PYTHON_CONFIGURE_OPTS = "--enable-shared" }
```

### `tools.<tool>.depends`

```toml
# Install node first, then the CLI that is installed with npm.
[tools]
node = "22"

[tools."npm:typescript"]
version = "5"
depends = ["node"]
```

### `tools.<tool>.lazy`

```toml
# Installed the first time its shim runs, not by `mise install`
[tools.terraform]
version = "1.9"
lazy = true
```

### `tools.<tool>.preuninstall`

```toml
[tools.node]
version = "22"
preuninstall = 'echo "removing node $MISE_TOOL_VERSION"'
```

### `tools.<tool>.postuninstall`

```toml
[tools.node]
version = "22"
postinstall = 'node --version > ~/.node-"$MISE_TOOL_VERSION"'
postuninstall = 'rm -f ~/.node-"$MISE_TOOL_VERSION"'
```

### `tools.<tool>.postinstall`

```toml
[tools.node]
version = "22"
postinstall = "corepack enable"

[tools.python]
version = "3.13"
postinstall = { run = "python -m pip install --upgrade pip", when = "always" }
```

### `tools.<github:…>`

```toml
[tools]
"github:cli/cli" = "2"            # a release of any GitHub repository

[tools."github:BurntSushi/ripgrep"]
version = "14"
asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz"
bin = "rg"
```

### `tools.<github:…>.platforms`

```toml
[tools."github:BurntSushi/ripgrep"]
version = "14"

[tools."github:BurntSushi/ripgrep".platforms]
linux-x64 = { asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz" }
macos-arm64 = { asset_pattern = "ripgrep-*-aarch64-apple-darwin.tar.gz" }
```

### `tools.<github:…>.platforms.<key>`

```toml
[tools."github:BurntSushi/ripgrep"]
version = "14"

[tools."github:BurntSushi/ripgrep".platforms.macos-arm64]
asset_pattern = "ripgrep-*-aarch64-apple-darwin.tar.gz"
```

### `tools.<github:…>.platform`

```toml
[tools."github:owner/tool"]
version = "1.2.3"

[tools."github:owner/tool".platform.linux-x64]
asset_pattern = "tool-*-linux-amd64.tar.gz"

[tools."github:owner/tool".platform.macos-arm64]
asset_pattern = "tool-*-darwin-arm64.tar.gz"
```

### `tools.<github:…>.version_prefix`

```toml
# Tags look like "v1.2.3" or "release-1.2.3".
[tools."github:owner/tool"]
version = "1.2.3"
version_prefix = "release-"
```

### `tools.<github:…>.asset_pattern`

```toml
[tools."github:BurntSushi/ripgrep"]
version = "14"
asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz"
```

### `tools.<github:…>.checksum`

```toml
[tools."github:owner/tool"]
version = "1.2.3"
checksum = "sha256:3b7a5e1f0c7d4a8e9f2b6c1d0e5a4f8b7c3d2e1a0f9b8c7d6e5f4a3b2c1d0e9f"
```

### `tools.<github:…>.strip_components`

```toml
# Skip the top-level directory inside the archive.
[tools."github:owner/tool"]
version = "1.2.3"
strip_components = 1
```

### `tools.<github:…>.bin`

```toml
# The executable has a different name than the repository.
[tools."github:BurntSushi/ripgrep"]
version = "14"
bin = "rg"
```

### `tools.<github:…>.rename_exe`

```toml
[tools."github:owner/tool"]
version = "1.2.3"
rename_exe = "tool-linux-amd64"
```

### `tools.<gitlab:…>`

```toml
[tools."gitlab:gitlab-org/cli"]
version = "1"
asset_pattern = "glab_*_linux_amd64.tar.gz"
```

### `tools.<gitlab:…>.platforms`

```toml
[tools."gitlab:group/tool"]
version = "1.2.3"

[tools."gitlab:group/tool".platforms.linux-x64]
asset_pattern = "tool-*-linux-amd64.tar.gz"

[tools."gitlab:group/tool".platforms.macos-arm64]
asset_pattern = "tool-*-darwin-arm64.tar.gz"
```

### `tools.<gitlab:…>.platform`

```toml
[tools."gitlab:group/tool"]
version = "1.2.3"

[tools."gitlab:group/tool".platform.linux-x64]
asset_pattern = "tool-*-linux-amd64.tar.gz"

[tools."gitlab:group/tool".platform.macos-arm64]
asset_pattern = "tool-*-darwin-arm64.tar.gz"
```

### `tools.<forgejo:…>`

```toml
[tools."forgejo:forgejo/runner"]
version = "latest"
api_url = "https://code.forgejo.org/api/v1"
bin = "forgejo-runner"
```

### `tools.<forgejo:…>.platforms`

```toml
[tools."forgejo:owner/tool"]
version = "1.2.3"

[tools."forgejo:owner/tool".platforms.linux-x64]
asset_pattern = "tool-*-linux-amd64.tar.gz"

[tools."forgejo:owner/tool".platforms.macos-arm64]
asset_pattern = "tool-*-darwin-arm64.tar.gz"
```

### `tools.<forgejo:…>.platform`

```toml
[tools."forgejo:owner/tool"]
version = "1.2.3"

[tools."forgejo:owner/tool".platform.linux-x64]
asset_pattern = "tool-*-linux-amd64.tar.gz"

[tools."forgejo:owner/tool".platform.macos-arm64]
asset_pattern = "tool-*-darwin-arm64.tar.gz"
```

### `tools.<http:…>`

```toml
[tools."http:my-cli"]
version = "1.2.3"
url = "https://example.com/my-cli-{{ version }}-linux-amd64.tar.gz"
checksum = "sha256:3b7a5e1f0c7d4a8e9f2b6c1d0e5a4f8b7c3d2e1a0f9b8c7d6e5f4a3b2c1d0e9f"
bin_path = "bin"
```

### `tools.<http:…>.platforms`

```toml
[tools."http:my-tool"]
version = "1.2.3"

[tools."http:my-tool".platforms.linux-x64]
url = "https://example.com/tool-1.2.3-linux-amd64.tar.gz"

[tools."http:my-tool".platforms.macos-arm64]
url = "https://example.com/tool-1.2.3-darwin-arm64.tar.gz"
```

### `tools.<http:…>.platforms.<key>`

```toml
[tools."http:my-tool"]
version = "1.2.3"

[tools."http:my-tool".platforms.linux-x64]
url = "https://example.com/tool-1.2.3-linux-amd64.tar.gz"
```

### `tools.<http:…>.platform`

```toml
[tools."http:my-tool"]
version = "1.2.3"

[tools."http:my-tool".platform.linux-x64]
url = "https://example.com/tool-1.2.3-linux-amd64.tar.gz"

[tools."http:my-tool".platform.macos-arm64]
url = "https://example.com/tool-1.2.3-darwin-arm64.tar.gz"
```

### `tools.<http:…>.url`

```toml
[tools."http:my-cli"]
version = "1.2.3"
url = "https://example.com/my-cli-{{ version }}-linux-amd64.tar.gz"
```

### `tools.<http:…>.headers`

```toml
[tools."http:internal-cli"]
version = "1.2.3"
url = "https://artifacts.example.com/internal-cli-{{ version }}.tar.gz"
headers = { Authorization = "Bearer {{ env.ARTIFACTS_TOKEN }}" }
```

### `tools.<s3:…>`

```toml
[tools."s3:my-tool"]
version = "1.0.0"
url = "s3://my-bucket/tools/my-tool-v{{ version }}.tar.gz"
region = "us-east-1"
```

### `tools.<s3:…>.platforms`

```toml
[tools."s3:my-tool"]
version = "1.2.3"

[tools."s3:my-tool".platforms.linux-x64]
url = "s3://my-bucket/tools/tool-1.2.3-linux-amd64.tar.gz"

[tools."s3:my-tool".platforms.macos-arm64]
url = "s3://my-bucket/tools/tool-1.2.3-darwin-arm64.tar.gz"
```

### `tools.<s3:…>.platforms.<key>`

```toml
[tools."s3:my-tool"]
version = "1.2.3"

[tools."s3:my-tool".platforms.linux-x64]
url = "s3://my-bucket/tools/tool-1.2.3-linux-amd64.tar.gz"
```

### `tools.<s3:…>.platform`

```toml
[tools."s3:my-tool"]
version = "1.2.3"

[tools."s3:my-tool".platform.linux-x64]
url = "s3://my-bucket/tools/tool-1.2.3-linux-amd64.tar.gz"

[tools."s3:my-tool".platform.macos-arm64]
url = "s3://my-bucket/tools/tool-1.2.3-darwin-arm64.tar.gz"
```

### `tools.<aqua:…>`

```toml
[tools]
"aqua:BurntSushi/ripgrep" = "latest"

[tools."aqua:cli/cli"]
version = "2"
symlink_bins = true
```

### `tools.<cargo:…>`

```toml
[tools]
"cargo:ripgrep" = "latest"

[tools."cargo:cargo-edit"]
version = "latest"
features = ["vendored-libgit2"]
locked = true
```

### `tools.<cargo:…>.platforms`

```toml
[tools."cargo:cargo-edit"]
version = "1.2.3"

[tools."cargo:cargo-edit".platforms.linux-x64]
bin = "cargo-add"

[tools."cargo:cargo-edit".platforms.macos-arm64]
bin = "cargo-add"
```

### `tools.<cargo:…>.platforms.<key>`

```toml
[tools."cargo:cargo-edit"]
version = "1.2.3"

[tools."cargo:cargo-edit".platforms.linux-x64]
bin = "cargo-add"
```

### `tools.<cargo:…>.platform`

```toml
[tools."cargo:cargo-edit"]
version = "1.2.3"

[tools."cargo:cargo-edit".platform.linux-x64]
bin = "cargo-add"

[tools."cargo:cargo-edit".platform.macos-arm64]
bin = "cargo-add"
```

### `tools.<cargo:…>.platform.<key>`

```toml
[tools."cargo:cargo-edit"]
version = "1.2.3"

[tools."cargo:cargo-edit".platform.linux-x64]
bin = "cargo-add"
```

### `tools.<cargo:…>.features`

```toml
[tools."cargo:cargo-edit"]
version = "latest"
features = ["vendored-libgit2"]
```

### `tools.<nix:…>`

```toml
[tools]
"nix:ripgrep" = "latest"

[tools."nix:pulumi-bin"]
version = "latest"
build = true
```

### `tools.<nix:…>.build`

```toml
[tools."nix:pulumi-bin"]
version = "latest"
build = true
```

### `tools.<npm:…>`

```toml
[tools]
"npm:prettier" = "3"

[tools."npm:typescript"]
version = "5"
```

### `tools.<pypi:…>`

```toml
[tools]
"pipx:black" = "latest"

[tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
```

### `tools.<pypi:…>.extras`

```toml
[tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
```

### `tools.<pipx:…>`

```toml
[tools]
"pipx:black" = "latest"

[tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
```

### `tools.<gem:…>`

```toml
[tools]
"gem:rubocop" = "latest"

[tools."gem:rails"]
version = "7"
```

### `tools.<go:…>`

```toml
[tools]
"go:golang.org/x/tools/gopls" = "latest"

[tools."go:github.com/golangci/golangci-lint/cmd/golangci-lint"]
version = "latest"
tags = ["osusergo"]
```

### `tools.<conda:…>`

```toml
[tools."conda:ffmpeg"]
version = "latest"
channel = "conda-forge"
```

### `tools.<spm:…>`

```toml
[tools]
"spm:nicklockwood/SwiftFormat" = "latest"

[tools."spm:patricklorran/ios-settings"]
version = "latest"
provider = "gitlab"
```

### `tools.<spm:…>.platforms`

```toml
[tools."spm:owner/tool"]
version = "1.2.3"
filter_bins = ["tool"]

[tools."spm:owner/tool".platforms.linux-x64]
artifactbundle = false

[tools."spm:owner/tool".platforms.macos-arm64]
artifactbundle = true
```

### `tools.<spm:…>.platforms.<key>`

```toml
[tools."spm:owner/tool"]
version = "1.2.3"
filter_bins = ["tool"]

[tools."spm:owner/tool".platforms.linux-x64]
artifactbundle = false
```

### `tools.<spm:…>.platform`

```toml
[tools."spm:owner/tool"]
version = "1.2.3"
filter_bins = ["tool"]

[tools."spm:owner/tool".platform.linux-x64]
artifactbundle = false

[tools."spm:owner/tool".platform.macos-arm64]
artifactbundle = true
```

### `tools.<packslip:…>`

```toml
[tools]
"packslip:github.com/jdx/hk" = "latest"

[tools."packslip:github.com/example/tool"]
version = "latest"
variant = "fips"
```

### `tools.<spinel:…>`

```toml
[settings]
experimental = true

[tools."spinel:tobi/try"]
version = "1.10.1"
entrypoint = "try.rb"
bin = "try"
tag_prefix = "v"
```

### `tools.python`

```toml
[tools.python]
version = "3.13"
patch_sysconfig = true
```

### `tools.java`

```toml
[tools.java]
version = "temurin-21"
release_type = "ga"
```

### `tools.rust`

```toml
[tools.rust]
version = "stable"
profile = "minimal"
components = ["clippy", "rustfmt"]
targets = ["wasm32-unknown-unknown"]
```

### `tools.rust.components`

```toml
[tools.rust]
version = "stable"
components = ["clippy", "rustfmt", "rust-analyzer"]
```

### `tools.rust.targets`

```toml
[tools.rust]
version = "stable"
targets = ["wasm32-unknown-unknown", "aarch64-unknown-linux-gnu"]
```

### `tools.dotnet`

```toml
[tools.dotnet]
version = "9"
runtime = "aspnetcore"
```

### `tools.dotnet-core`

```toml
[tools.dotnet-core]
version = "9"
runtime = "aspnetcore"
```
