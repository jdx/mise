--- LuaCATS type definitions for mise vfox plugins
--- These annotations provide IDE support via lua-language-server.
--- See https://luals.github.io/wiki/annotations/

------------------------------------------------------------------------
-- Globals
------------------------------------------------------------------------

---@class Runtime
---@field osType string Operating system type (e.g. "linux", "darwin", "windows")
---@field archType string Architecture type (e.g. "amd64", "arm64")
---@field envType string|nil libc environment type ("gnu" on glibc Linux, "musl" on musl Linux, nil on other platforms)
---@field version string Runtime version
---@field pluginDirPath string Path to the plugin directory
---@field cacheDirPath string|nil Persistent cache directory owned by the plugin, under mise's cache directory
RUNTIME = {}

--- @deprecated Use RUNTIME.osType instead
---@type string
OS_TYPE = ""

--- @deprecated Use RUNTIME.archType instead
---@type string
ARCH_TYPE = ""

------------------------------------------------------------------------
-- PLUGIN table & hook method signatures
------------------------------------------------------------------------

---@class AvailableVersion
---@field version string Version string
---@field note? string Optional note about the version
---@field rolling? boolean If true, this is a rolling release (e.g. "nightly")
---@field checksum? string Checksum for detecting changes in rolling releases
---@field created_at? string RFC 3339 release date, e.g. "2026-01-31T12:00:00Z"

---@class AvailableCtx
---@field args string[] Command-line arguments

---@class PreInstallResult
---@field version string Version string
---@field url? string Download URL
---@field note? string Optional note
---@field sha256? string SHA-256 checksum
---@field md5? string MD5 checksum
---@field sha1? string SHA-1 checksum
---@field sha512? string SHA-512 checksum
---@field attestation? PreInstallAttestation Optional attestation parameters

---@class PreInstallAttestation
---@field github_owner? string GitHub repository owner
---@field github_repo? string GitHub repository name
---@field github_signer_workflow? string GitHub Actions signer workflow
---@field cosign_sig_or_bundle_path? string Path to cosign signature or bundle
---@field cosign_public_key_path? string Path to cosign public key
---@field cosign_certificate_identity? string Exact signer identity (certificate SAN) for keyless cosign
---@field cosign_certificate_identity_regexp? string Signer identity pattern for keyless cosign
---@field cosign_certificate_oidc_issuer? string Exact OIDC issuer for keyless cosign
---@field slsa_provenance_path? string Path to SLSA provenance
---@field slsa_min_level? integer Minimum SLSA level

---@class PreInstallCtx
---@field args string[] Command-line arguments
---@field version string Requested version

---@class PostInstallCtx
---@field rootPath string Installation root path
---@field runtimeVersion string Runtime version
---@field sdkInfo table<string, SdkInfo> SDK info for installed versions
---@field options table Tool options from mise.toml

---@class SdkInfo
---@field path string Installation path
---@field version string Installed version
---@field note? string Optional note

---@class EnvKey
---@field key string Environment variable name
---@field value string Environment variable value

---@class EnvKeysCtx
---@field version string Installed version
---@field path string Installation path
---@field sdkInfo table<string, SdkInfo> SDK info for installed versions
---@field main SdkInfo Main SDK info
---@field options table Plugin options from mise.toml

---@class ParseLegacyFileCtx
---@field args string[] Command-line arguments
---@field filename string Basename of the legacy file
---@field filepath string Full path to the legacy file
---@field getInstalledVersions fun(): string[] Returns list of installed versions

---@class ParseLegacyFileResult
---@field version? string Parsed version string

---@class MiseEnvCtx
---@field options table Plugin options from mise.toml

---@class MiseEnvResult
---@field env? EnvKey[] Environment variables to set
---@field cacheable? boolean Whether the result can be cached (default false)
---@field watch_files? string[] Files to watch for cache invalidation
---@field redact? boolean Whether env vars should be redacted in output (default false)

---@class MisePathCtx
---@field options table Plugin options from mise.toml

---@class MiseInstallSatisfiedCtx
---@field version string Installed version
---@field path string Installation path
---@field options table Tool options from mise.toml

---@class MiseInstallSatisfiedResult
---@field satisfied boolean Whether the install matches the request
---@field reason? string Why it does not, shown in debug output

---@class BackendListVersionsCtx
---@field tool string Tool name

---@class BackendVersion
---@field version string Version string
---@field created_at? string RFC 3339 release date, e.g. "2026-01-31T12:00:00Z"

---@class BackendListVersionsResult
---@field versions (string|BackendVersion)[] Available versions, as strings or tables

---@class BackendInstallCtx
---@field tool string Tool name
---@field version string Version to install
---@field install_path string Path where the tool should be installed
---@field download_path string Path where the tool artifact should be downloaded

---@class BackendInstallResult

---@class BackendExecEnvCtx
---@field tool string Tool name
---@field version string Installed version
---@field install_path string Installation path

---@class BackendExecEnvResult
---@field env_vars EnvKey[] Environment variables to set
---@field cacheable? boolean false runs the hook every time instead of caching its result (default true)
---@field watch_files? string[] Files whose changes, including appearing or going away, rerun the hook

---@class BackendUninstallCtx
---@field tool string Tool name
---@field version string Installed version
---@field install_path string Installation path, still present when the hook runs
---@field download_path string Download path
---@field options table<string, any> Tool options from the current config

---@class PackageRequest
---@field name string Package name, without the manager prefix
---@field version? string Requested pin, or nil for "latest"

---@class PackageInstalledCtx
---@field packages PackageRequest[] Every request in this run

---@class InstalledPackage
---@field name string The request's name
---@field state "installed"|"missing"
---@field version? string Installed version, for an installed package

---@class PackageInstalledResult
---@field packages InstalledPackage[] One entry for every request

---@class PackageActionCtx
---@field packages PackageRequest[] Packages to install or upgrade
---@field dry_run boolean Print what would happen and change nothing
---@field update boolean Refresh the manager's metadata first

---@class PackageUninstallCtx
---@field packages PackageRequest[] Packages to remove; version is the installed version

---@class PackageOutdatedCtx
---@field packages PackageRequest[] The installed packages to look up

---@class AvailablePackage
---@field name string The request's name
---@field available_version? string Version an upgrade would install, spelled as PackageInstalled reports it; nil when unknown

---@class PackageOutdatedResult
---@field packages AvailablePackage[] Packages with a known answer, including ones that are up to date

---@class ServiceName
---@field name string The part of the config key after the first colon

---@class ServiceStatusCtx
---@field services ServiceName[]

---@class ServiceReport
---@field name string
---@field state "running"|"stopped"|"unknown"
---@field needs_restart? boolean It runs, but has to restart, such as after an upgrade
---@field reason? string Why it has to restart, or why its state is unknown

---@class ServiceStatusResult
---@field services ServiceReport[]

---@class ServiceActionCtx
---@field service ServiceName

---@class Plugin
---@field name string Plugin name
---@field Available? fun(self: Plugin, ctx: AvailableCtx): AvailableVersion[]
---@field PreInstall? fun(self: Plugin, ctx: PreInstallCtx): PreInstallResult
---@field PostInstall? fun(self: Plugin, ctx: PostInstallCtx)
---@field EnvKeys? fun(self: Plugin, ctx: EnvKeysCtx): EnvKey[]
---@field ParseLegacyFile? fun(self: Plugin, ctx: ParseLegacyFileCtx): ParseLegacyFileResult
---@field MiseEnv? fun(self: Plugin, ctx: MiseEnvCtx): MiseEnvResult|EnvKey[]
---@field MisePath? fun(self: Plugin, ctx: MisePathCtx): string[]
---@field MiseInstallSatisfied? fun(self: Plugin, ctx: MiseInstallSatisfiedCtx): MiseInstallSatisfiedResult|boolean|nil
---@field BackendListVersions? fun(self: Plugin, ctx: BackendListVersionsCtx): BackendListVersionsResult
---@field BackendInstall? fun(self: Plugin, ctx: BackendInstallCtx): BackendInstallResult
---@field BackendExecEnv? fun(self: Plugin, ctx: BackendExecEnvCtx): BackendExecEnvResult
---@field BackendUninstall? fun(self: Plugin, ctx: BackendUninstallCtx)
---@field PackageInstalled? fun(self: Plugin, ctx: PackageInstalledCtx): PackageInstalledResult
---@field PackageInstall? fun(self: Plugin, ctx: PackageActionCtx)
---@field PackageUpgrade? fun(self: Plugin, ctx: PackageActionCtx)
---@field PackageUninstall? fun(self: Plugin, ctx: PackageUninstallCtx)
---@field PackageOutdated? fun(self: Plugin, ctx: PackageOutdatedCtx): PackageOutdatedResult Must only read
---@field ServiceStatus? fun(self: Plugin, ctx: ServiceStatusCtx): ServiceStatusResult Must only read
---@field ServiceStart? fun(self: Plugin, ctx: ServiceActionCtx)
---@field ServiceStop? fun(self: Plugin, ctx: ServiceActionCtx)
PLUGIN = {}

------------------------------------------------------------------------
-- Built-in modules (available via require)
------------------------------------------------------------------------

-- http module --------------------------------------------------------

---@class HttpRequestOpts
---@field url string Request URL
---@field headers? table<string, string> HTTP headers

---@class HttpResponse
---@field status_code integer HTTP status code
---@field headers table<string, string> Response headers
---@field body string Response body (only for get, not head)

---@class http
---@field get fun(opts: HttpRequestOpts): HttpResponse Send a GET request
---@field head fun(opts: HttpRequestOpts): HttpResponse Send a HEAD request (no body)
---@field download_file fun(opts: HttpRequestOpts, path: string) Download a file to disk
local http = {}

-- json module --------------------------------------------------------

---@class json
---@field encode fun(value: any): string Encode a value as JSON
---@field decode fun(str: string): any Decode a JSON string
local json = {}

-- file module --------------------------------------------------------

---@class FileStat
---@field size integer File size in bytes
---@field is_file boolean Whether this is a regular file
---@field is_dir boolean Whether this is a directory
---@field is_symlink boolean Whether this is a symlink
---@field modified integer|nil Last modification time (Unix seconds since epoch, nil if unavailable)
---@field accessed integer|nil Last access time (Unix seconds since epoch, nil if unavailable)
---@field created integer|nil Creation time (Unix seconds since epoch, nil if unavailable)
---@field mode string|nil Octal permission mode string (Unix only, e.g. "755", nil on Windows)

---@class file
---@field read fun(path: string): string Read file contents
---@field exists fun(path: string): boolean Check if a file exists
---@field symlink fun(src: string, dst: string) Create a symbolic link
---@field join_path fun(...: string): string Join path components
---@field stat fun(path: string): FileStat|nil Get file metadata or nil if not found
---@field list fun(path: string): string[] List immediate directory entries in sorted order
---@field glob fun(pattern: string): string[] List paths matching a glob pattern in sorted order
---@field move fun(src: string, dst: string) Move a file or directory
local file = {}

-- cmd module ---------------------------------------------------------

---@class CmdExecOpts
---@field cwd? string Working directory
---@field env? table<string, string> Environment variables
---@field timeout? integer Timeout in milliseconds

---@class cmd
---@field exec fun(command: string, opts?: CmdExecOpts): string Execute a shell command
local cmd = {}

-- env module ---------------------------------------------------------

---@class env
---@field setenv fun(key: string, val: string) Set an environment variable
---@field getenv fun(key: string): string? Get an environment variable
local env = {}

-- mise.cache module -------------------------------------------------

---@class mise.cache
---@field watch_files fun(paths: string[]) Rerun EnvKeys or BackendExecEnv when one of these files changes, appears or goes away
---@field disable fun() Run EnvKeys or BackendExecEnv every time instead of caching the result
local mise_cache = {}

-- archiver module ----------------------------------------------------

---@class ArchiverDecompressOpts
---@field strip_components? integer Flatten top-level directories while retaining root files (0 or 1)

---@class archiver
---@field decompress fun(archive: string, dest: string, opts?: ArchiverDecompressOpts) Decompress an archive (.zip, .tar.gz, .tar.xz, .tar.bz2)
local archiver = {}

-- semver module ------------------------------------------------------

---@class semver
---@field compare fun(v1: string, v2: string): integer Compare two version strings (-1, 0, 1)
---@field parse fun(version: string): integer[] Parse a version string into numeric parts
---@field sort fun(versions: string[]): string[] Sort version strings in ascending order
---@field sort_by fun(arr: table[], field: string): table[] Sort tables by a version field
local semver = {}

-- strings module -----------------------------------------------------

---@class strings
---@field split fun(s: string, sep: string): string[] Split a string by separator
---@field has_prefix fun(s: string, prefix: string): boolean Check if string starts with prefix
---@field has_suffix fun(s: string, suffix: string): boolean Check if string ends with suffix
---@field trim fun(s: string, suffix: string): string Trim suffix from end of string
---@field trim_space fun(s: string): string Trim whitespace from both ends
---@field contains fun(s: string, substr: string): boolean Check if string contains substring
---@field join fun(arr: any[], sep: string): string Join array elements with separator
local strings = {}

-- html module --------------------------------------------------------

---@class HtmlNode
---@field find fun(self: HtmlNode, selector: string): HtmlNode Find descendant nodes matching a CSS selector
---@field first fun(self: HtmlNode): HtmlNode Get the first node
---@field eq fun(self: HtmlNode, idx: integer): HtmlNode Get node at zero-based index
---@field each fun(self: HtmlNode, fn: fun(idx: integer, node: HtmlNode)) Iterate over nodes
---@field text fun(self: HtmlNode): string Get the text content
---@field attr fun(self: HtmlNode, key: string): string Get an attribute value

---@class html
---@field parse fun(html_str: string): HtmlNode Parse an HTML string into a node tree
local html = {}

-- log module ---------------------------------------------------------

---@class log
---@field trace fun(...: any) Log at trace level
---@field debug fun(...: any) Log at debug level
---@field info fun(...: any) Log at info level
---@field warn fun(...: any) Log at warn level
---@field error fun(...: any) Log at error level
local log = {}

return nil
