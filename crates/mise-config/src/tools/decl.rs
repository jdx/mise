//! The declaration types behind the schema for `[tools]` options.
//!
//! Which options a tool takes depends on its backend, which only its key names, so the schema
//! picks a backend's option set with `patternProperties` on the key (`^github:`, `^npm:`, ...), as
//! `schema.rs` lays out. None of that is visible to a derive on
//! [`ToolSpecList`](super::ToolSpecList), whose options are raw until mise checks them: these
//! types describe what each backend's option reader accepts, and nothing parses into them. The doc
//! comments are the descriptions in `schema/mise.json`; notes for Rust readers go in plain
//! comments.

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};

use crate::bootstrap::OneOrManyStrings;
use crate::schema::refs;

#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum IntegerOrString {
    Integer(i64),
    String(String),
}

// A name for the executable, or a table of glob = new name.
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum RenameExe {
    Name(String),
    Globs(std::collections::BTreeMap<String, RenameExeTarget>),
}

/// new name for the executables matching this glob
#[derive(JsonSchema)]
pub struct RenameExeTarget(pub String);

/// value of this request header; tera templated
#[derive(JsonSchema)]
pub struct HttpHeaderValue(pub String);

/// hosts this header may follow a redirect to: exact hosts or *.suffix
#[derive(JsonSchema)]
pub struct HttpHeaderForwardHosts(pub OneOrManyStrings);

/// a uv package index
#[derive(JsonSchema)]
pub struct PypiIndex {
    /// unique index name: ASCII letters, digits, dashes and underscores
    pub name: String,
    /// index url, without credentials
    pub url: String,
    /// only use this index for packages pinned to it in sources
    #[serde(default)]
    pub explicit: Option<bool>,
    /// false skips the minimum_release_age cutoff for this index, which serves no upload times
    #[serde(default, rename = "exclude-newer")]
    #[schemars(extend("const" = false))]
    pub exclude_newer: Option<bool>,
}

/// the index a package is installed from
#[derive(JsonSchema)]
pub struct PypiSource {
    /// name of an entry in indexes
    pub index: String,
}

/// value of this aqua registry template variable
#[derive(JsonSchema)]
pub struct AquaVarValue(pub String);

#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum BoolOrStrings {
    Bool(bool),
    One(String),
    Many(Vec<String>),
}

#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum WorkflowRefs {
    One(String),
    Many(#[schemars(length(min = 1))] Vec<String>),
}

#[derive(JsonSchema)]
#[schemars(extend("oneOf" = [{"required": ["version"]}, {"required": ["path"]}, {"required": ["prefix"]}, {"required": ["ref"]}]))]
pub struct ToolOptions {
    /// version of the tool to install
    pub version: Option<String>,
    /// path to a custom compiled version
    pub path: Option<String>,
    /// version prefix to resolve
    pub prefix: Option<String>,
    /// version control reference to compile
    #[serde(rename = "ref")]
    pub ref_: Option<String>,
    #[serde(default)]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Option<Vec<String>>,
    /// minimum time since a version's release before mise selects it, as a duration such as "7d" or an absolute date
    pub minimum_release_age: Option<String>,
    /// deprecated alias for minimum_release_age
    #[schemars(extend("deprecated" = true))]
    pub install_before: Option<String>,
    /// ordering applied to remote versions: "source" keeps the backend's order, "semver" sorts semantic versions, "published_at" sorts by release date on github, gitlab and forgejo tools
    #[serde(default)]
    #[schemars(schema_with = "tool_options_version_order")]
    pub version_order: Option<toml::Value>,
    /// false keeps the tool out of `mise upgrade --bump` and `mise outdated --bump`, which then treat it like a plain upgrade, and out of the note about newer versions outside the configured ranges
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub bump: Option<bool>,
    /// false leaves the agent skills this tool ships out of `mise skills sync` and `mise skills ls`
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub skills: Option<bool>,
    /// command names of this tool that get no shim; under `mise activate` without `--shims` they stay on PATH
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_command_names")]
    pub exclude_bins: Option<OneOrManyStrings>,
    /// "static" makes this tool's shims start its global version without running mise first, except in projects that declare the tool; only read from global config
    #[serde(default)]
    #[schemars(schema_with = "tool_options_shim")]
    #[schemars(transform = crate::experimental::STATIC_SHIMS.labels())]
    pub shim: Option<String>,
    /// include pre-release versions when listing versions and resolving latest
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub prerelease: Option<bool>,
    /// per-platform option overrides keyed by <os>-<arch>, such as linux-x64 or macos-arm64
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_platforms")]
    pub platforms: Option<std::collections::BTreeMap<String, toml::Value>>,
    /// per-platform option overrides (alias of platforms)
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_platforms")]
    pub platform: Option<std::collections::BTreeMap<String, toml::Value>>,
}

#[derive(JsonSchema)]
pub struct ToolForgeOptions {
    /// release tag prefix stripped from versions and re-added when resolving tags
    pub version_prefix: Option<String>,
    /// regex a release tag must match to be listed; versions are still derived from the tag as usual
    pub version_regex: Option<String>,
    /// glob (* and ?) matched against release asset names, tera templated; replaces autodetection
    pub asset_pattern: Option<String>,
    /// extra archives from the same release extracted over the primary asset, in order
    pub additional_asset_patterns: Option<OneOrManyStrings>,
    /// substring an asset name must contain, applied before platform autodetection
    pub matching: Option<String>,
    /// regex an asset name must match, applied before platform autodetection
    pub matching_regex: Option<String>,
    /// penalize macos .app bundle assets during autodetection
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub no_app: Option<bool>,
    /// only expose these binaries on PATH
    pub filter_bins: Option<OneOrManyStrings>,
    /// force the archive format instead of detecting it from the file name
    #[schemars(extend("enum" = ["tar.gz", "tgz", "gz", "tar.xz", "txz", "xz", "tar.bz2", "tbz2", "tbz", "bz2", "tar.zst", "tzst", "zst", "tar", "zip", "vsix", "7z", "tar.br", "tbr", "br", "tar.lz4", "tlz4", "lz4", "tar.sz", "tsz", "sz", "rar", "msi", "dmg", "pkg", "raw"]))]
    pub format: Option<String>,
    /// expected artifact digest as algo:hash (sha256, sha512, sha1, md5, blake3)
    pub checksum: Option<String>,
    /// expected artifact size in bytes
    pub size: Option<IntegerOrString>,
    /// leading directory components to strip on extract (auto 1 for single-root archives)
    pub strip_components: Option<IntegerOrString>,
    /// executable name (or safe relative path) to install the downloaded binary as
    pub bin: Option<String>,
    /// rename the extracted executable: a name, or a table of glob = new name
    pub rename_exe: Option<RenameExe>,
    /// directory inside the install that contains binaries (tera templated)
    pub bin_path: Option<String>,
    /// force strict glibc or musl asset selection on linux
    #[schemars(extend("enum" = ["glibc", "gnu", "musl"]))]
    pub libc: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolGithubOptions {
    /// api base url, for github enterprise or self-hosted instances
    pub api_url: Option<String>,
    /// file name of a github actions workflow: install the artifacts of its successful runs instead of releases
    #[schemars(transform = crate::experimental::GITHUB_WORKFLOW_ARTIFACTS.labels())]
    pub workflow: Option<String>,
    /// branch whose runs of workflow are versions; the repository's default branch when unset
    #[schemars(transform = crate::experimental::GITHUB_WORKFLOW_ARTIFACTS.labels())]
    pub branch: Option<String>,
    /// regex reading a run's version from its artifact names (first capture group or whole match); without it a version is the run number and commit
    #[schemars(transform = crate::experimental::GITHUB_WORKFLOW_ARTIFACTS.labels())]
    pub artifact_version_regex: Option<String>,
    /// verify github artifact attestations when available
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub github_attestations: Option<bool>,
    /// first version that must have a verified github artifact attestation, a complete semantic version
    pub attestations_since: Option<String>,
    /// expected fulcio certificate identity for slsa provenance, tera templated; requires slsa_signer_issuer: slsa provenance is verified only when both are set
    pub slsa_signer_identity: Option<String>,
    /// expected oidc issuer for slsa provenance; requires slsa_signer_identity
    pub slsa_signer_issuer: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolGitlabOptions {
    /// api base url, for self-hosted gitlab instances
    pub api_url: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolForgejoOptions {
    /// api base url, for self-hosted forgejo or gitea instances
    pub api_url: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolHttpOptions {
    /// download url, tera templated, http(s) or file://; required for each platform
    pub url: Option<String>,
    /// expected artifact digest as algo:hash
    pub checksum: Option<String>,
    /// checksum file or manifest url, used by mise lock without downloading
    pub checksum_url: Option<String>,
    /// expr-lang expression extracting algo:hash from the checksum_url manifest
    pub checksum_expr: Option<String>,
    /// request headers sent with the download, version_list_url and checksum_url requests; values are tera templated (e.g. Bearer {{ env.TOKEN }})
    pub headers: Option<std::collections::BTreeMap<String, HttpHeaderValue>>,
    /// hosts each header in headers may follow a redirect to; exact hosts or *.suffix, and a header with no entry is never forwarded
    pub headers_forward: Option<std::collections::BTreeMap<String, HttpHeaderForwardHosts>>,
    /// expected artifact size in bytes
    pub size: Option<IntegerOrString>,
    /// force the archive format instead of detecting it from the url
    #[schemars(extend("enum" = ["tar.gz", "tgz", "gz", "tar.xz", "txz", "xz", "tar.bz2", "tbz2", "tbz", "bz2", "tar.zst", "tzst", "zst", "tar", "zip", "vsix", "7z", "tar.br", "tbr", "br", "tar.lz4", "tlz4", "lz4", "tar.sz", "tsz", "sz", "rar", "msi", "dmg", "pkg", "raw"]))]
    pub format: Option<String>,
    /// leading directory components to strip on extract (auto 1 for single-root archives)
    pub strip_components: Option<IntegerOrString>,
    /// name for a downloaded raw or compressed single binary (ignored for archives)
    pub bin: Option<String>,
    /// rename the extracted executable: a name, or a table of glob = new name
    pub rename_exe: Option<RenameExe>,
    /// directory inside the install that contains binaries (tera templated)
    pub bin_path: Option<String>,
    /// only expose these binaries on PATH
    pub filter_bins: Option<OneOrManyStrings>,
    /// share extracted content between installs with identical artifacts
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub shared_extraction: Option<bool>,
    /// windows only: write a .cmd launcher running the raw script with this interpreter
    pub windows_script_interpreter: Option<String>,
    /// url returning the version list (text, json or html)
    pub version_list_url: Option<String>,
    /// regex extracting versions from the list (first capture group or whole match)
    pub version_regex: Option<String>,
    /// jq-like path extracting versions from json, such as .[].version
    pub version_json_path: Option<String>,
    /// expr-lang expression post-processing versions (variables: body, versions)
    pub version_expr: Option<String>,
    /// url holding release dates; defaults to the version_list_url body
    pub version_date_url: Option<String>,
    /// expr-lang expression returning the url of the next page of version_date_url, or nil after the last (variables: body, url)
    pub version_date_next_expr: Option<String>,
    /// expr-lang expression mapping each version to its release date, as a list of [version, date] pairs or a map of version to date (variables: body, bodies, versions)
    pub version_date_expr: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolS3Options {
    /// s3://bucket/key object url, tera templated; required for each platform
    pub url: Option<String>,
    /// expected artifact digest as algo:hash
    pub checksum: Option<String>,
    /// expected artifact size in bytes
    pub size: Option<IntegerOrString>,
    /// force the archive format when the object key has no usable extension
    #[schemars(extend("enum" = ["tar.gz", "tgz", "gz", "tar.xz", "txz", "xz", "tar.bz2", "tbz2", "tbz", "bz2", "tar.zst", "tzst", "zst", "tar", "zip", "vsix", "7z", "tar.br", "tbr", "br", "tar.lz4", "tlz4", "lz4", "tar.sz", "tsz", "sz", "rar", "msi", "dmg", "pkg", "raw"]))]
    pub format: Option<String>,
    /// leading directory components to strip on extract (auto 1 for single-root archives)
    pub strip_components: Option<IntegerOrString>,
    /// executable name (or safe relative path) to install the downloaded binary as
    pub bin: Option<String>,
    /// rename the extracted executable: a name, or a table of glob = new name
    pub rename_exe: Option<RenameExe>,
    /// directory inside the install that contains binaries (tera templated)
    pub bin_path: Option<String>,
    /// aws region used for the s3 client
    pub region: Option<String>,
    /// custom s3-compatible endpoint url (minio and similar); enables path-style addressing
    pub endpoint: Option<String>,
    /// s3:// url of a manifest file listing versions
    pub version_list_url: Option<String>,
    /// s3 key prefix to list objects under for version discovery
    pub version_prefix: Option<String>,
    /// regex extracting versions from the manifest or object keys
    pub version_regex: Option<String>,
    /// jq-like path extracting versions from json, such as .[].version
    pub version_json_path: Option<String>,
    /// expr-lang expression post-processing versions (variables: body, versions)
    pub version_expr: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolAquaOptions {
    /// expose only the registry-declared binaries through a filtered bin directory
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub symlink_bins: Option<bool>,
    /// expose a registry-declared executable under another name: a name, or a table of executable name or glob = new name
    pub rename_exe: Option<RenameExe>,
    /// force strict glibc or musl asset selection on linux
    #[schemars(extend("enum" = ["glibc", "gnu", "musl"]))]
    pub libc: Option<String>,
    /// expected fulcio certificate subject for slsa provenance; requires slsa_signer_issuer
    pub slsa_signer_identity: Option<String>,
    /// expected oidc issuer for slsa provenance; requires slsa_signer_identity
    pub slsa_signer_issuer: Option<String>,
    /// values for aqua registry template variables
    pub vars: Option<std::collections::BTreeMap<String, AquaVarValue>>,
}

#[derive(JsonSchema)]
pub struct ToolCargoOptions {
    /// crate features to enable (cargo install --features); skips cargo-binstall
    pub features: Option<OneOrManyStrings>,
    /// set to false to pass --no-default-features; skips cargo-binstall
    #[serde(rename = "default-features")]
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub default_features_: Option<bool>,
    /// binary to install when a crate has several (cargo install --bin)
    pub bin: Option<String>,
    /// rename the installed executable: a name, or a table of glob = new name
    pub rename_exe: Option<RenameExe>,
    /// crate to install when a git repository contains several
    #[serde(rename = "crate")]
    pub crate_: Option<String>,
    /// pass --locked to cargo install (default true)
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub locked: Option<bool>,
    /// name of a Cargo registry to install from, overriding cargo.registry_name; "crates-io" for crates.io
    pub registry: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolNpmOptions {
    /// registry packages, such as plugins, installed beside the tool so that it can load them; they get no shims (embedded aube only)
    pub with: Option<OneOrManyStrings>,
    /// dependency packages whose build scripts are approved; true approves all
    pub allow_builds: Option<BoolOrStrings>,
    /// packages or version ranges exempt from aube's trustPolicy no-downgrade check
    pub trust_policy_excludes: Option<OneOrManyStrings>,
    /// approve the requested package past aube's reputation checks
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool_text")]
    pub allow_low_downloads: Option<bool>,
    /// dependencies allowed from non-registry sources (git, file, tarball url); true allows all
    pub allow_exotic_deps: Option<BoolOrStrings>,
    /// extra arguments for aube add --global (only with npm.package_manager = aube_cli)
    pub aube_args: Option<String>,
    /// extra arguments for pnpm installs (shell-split)
    pub pnpm_args: Option<String>,
    /// extra arguments for bun installs (shell-split)
    pub bun_args: Option<String>,
    /// extra arguments for npm installs (shell-split)
    pub npm_args: Option<String>,
    /// mise-managed Node version this tool's executables always run on (embedded aube only)
    pub node: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolPypiOptions {
    /// python package extras to install
    pub extras: Option<OneOrManyStrings>,
    /// additional python requirements installed into the tool environment (requires uv)
    pub with: Option<OneOrManyStrings>,
    /// extra requirements whose executables are exposed (requires uv 0.8.5+)
    pub expose: Option<OneOrManyStrings>,
    /// uv prerelease policy for dependency resolution (requires uv)
    #[schemars(extend("enum" = ["disallow", "allow", "if-necessary", "explicit"]))]
    pub dependency_prereleases: Option<String>,
    /// packages a locked dependency graph may build from source where no wheel fits; true allows all (requires uv and a dependency graph)
    pub allow_builds: Option<BoolOrStrings>,
    /// extra uv package indexes: an array of { name, url, explicit } tables (requires uv and a dependency graph)
    pub indexes: Option<Vec<PypiIndex>>,
    /// pin packages to a named entry of indexes: a table of package = { index = "name" } (requires uv and a dependency graph)
    pub sources: Option<std::collections::BTreeMap<String, PypiSource>>,
    /// mise-managed CPython version for this tool (minor or exact patch)
    pub python: Option<String>,
    /// distribution name for git sources, used to attach extras
    pub package_name: Option<String>,
    /// extra arguments for pipx install (shell-split)
    pub pipx_args: Option<String>,
    /// set to false to install with pipx instead of uv
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub uvx: Option<bool>,
    /// extra arguments for uv tool install (shell-split)
    pub uvx_args: Option<String>,
    /// url the tool is listed, locked and installed from, with a {} placeholder for the package name
    pub registry_url: Option<String>,
    /// how locking and installs use registry_url: default replaces PyPI, priority searches it before PyPI
    #[schemars(extend("enum" = ["default", "priority"]))]
    pub registry_index: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolGemOptions {
    /// gem registry http(s) url used to resolve and install this gem
    pub source: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolNixOptions {
    /// build the tool on this machine if the Nix binary cache doesn't have it (default false)
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool_text")]
    pub build: Option<bool>,
}

#[derive(JsonSchema)]
pub struct ToolGoOptions {
    /// build tags passed to go install -tags
    pub tags: Option<OneOrManyStrings>,
}

#[derive(JsonSchema)]
pub struct ToolCondaOptions {
    /// conda channel to resolve the package from (default conda-forge)
    pub channel: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolSpmOptions {
    /// git host used for release info and assets
    #[schemars(extend("enum" = ["github", "gitlab"]))]
    pub provider: Option<String>,
    /// provider api url, for self-hosted instances
    pub api_url: Option<String>,
    /// true requires an artifactbundle, false forces a source build, unset tries the bundle first
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub artifactbundle: Option<bool>,
    /// specific *.artifactbundle.zip release asset to use
    pub artifactbundle_asset: Option<String>,
    /// executable products to install
    pub filter_bins: Option<OneOrManyStrings>,
    /// command run in the checkout instead of swift build; incompatible with filter_bins
    pub install_command: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolPackslipOptions {
    /// publisher-declared alternative build to select, such as fips
    pub variant: Option<String>,
    /// force strict glibc or musl artifact selection on linux
    #[schemars(extend("enum" = ["glibc", "gnu", "musl"]))]
    pub libc: Option<String>,
    /// minisign public key line or path to a .pub file pinning the signer
    pub pubkey: Option<String>,
    /// exact keyless signer certificate identity
    pub identity: Option<String>,
    /// keyless signer certificate identity prefix
    pub identity_prefix: Option<String>,
    /// repository workflow file, or a list of them, that signs releases on a tag (or on the ref a name ends with, as in release.yml@refs/heads/main); github.com projects only, not valid with pubkey, identity, identity_prefix, or issuer
    pub workflow: Option<WorkflowRefs>,
    /// deployment environment the signing job must have run in, such as the GitHub environment that holds a release for approval; not valid with pubkey
    pub environment: Option<String>,
    /// separate identity prefix for the vendor release list; needs an issuer, not valid with pubkey
    pub list_identity_prefix: Option<String>,
    /// oidc issuer for the keyless signer
    pub issuer: Option<String>,
    /// accept key-signed bundles without transparency-log evidence
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub allow_unlogged: Option<bool>,
    /// absolute path (or ~/ path) to the Sigstore trusted_root.json of the private instance that signs this tool's releases, in place of Sigstore's public trust root
    pub trusted_root: Option<String>,
    /// install despite confirmed host requirement failures
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub ignore_requirements: Option<bool>,
    /// vendor exempts this tool from configured packslip stampers
    #[schemars(extend("enum" = ["vendor"]))]
    pub trust: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolSpinelOptions {
    /// ruby file to compile, relative to the repository root (default main.rb)
    pub entrypoint: Option<String>,
    /// name of the executable written to bin/ (default: the repository name)
    pub bin: Option<String>,
    /// text before the version in each git tag, such as v
    pub tag_prefix: Option<String>,
    /// full 40-character commit SHA to build instead of the tag
    #[schemars(regex(pattern = r"^[0-9a-fA-F]{40}$"))]
    pub source_ref: Option<String>,
    /// spinel compiler to run (default: spinel on PATH)
    pub spinel: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolCorePythonOptions {
    /// patch sysconfig paths of precompiled python after install (default true, unix only)
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub patch_sysconfig: Option<bool>,
    /// virtualenv path to activate; use env._.python.venv instead
    #[schemars(extend("deprecated" = true))]
    pub virtualenv: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolCoreJavaOptions {
    /// jdk metadata channel: ga (default) or ea for early access builds
    #[schemars(extend("enum" = ["ga", "ea"]))]
    pub release_type: Option<String>,
}

#[derive(JsonSchema)]
pub struct ToolCoreRustOptions {
    /// rustup profile to install, such as minimal, default or complete
    pub profile: Option<String>,
    /// rustup components to install
    pub components: Option<OneOrManyStrings>,
    /// rustup targets to install, for cross-compilation
    pub targets: Option<OneOrManyStrings>,
    /// wrap cargo with mr boxington (mbx); needs mr-boxington in tools (default false)
    #[serde(default)]
    #[schemars(schema_with = "refs::tool_bool")]
    pub mr_boxington: Option<bool>,
}

#[derive(JsonSchema)]
pub struct ToolCoreDotnetOptions {
    /// install a shared runtime instead of the sdk; the version is the runtime version
    #[schemars(extend("enum" = ["dotnet", "aspnetcore", "windowsdesktop"]))]
    pub runtime: Option<String>,
}

fn tool_options_shim(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"enum": ["static"]})
}

fn tool_options_version_order(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "enum": [
            "source",
            "semver",
            "published_at"
        ]
    })
}
