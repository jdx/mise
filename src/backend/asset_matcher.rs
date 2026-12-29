//! Unified asset matching for backend tool installation
//!
//! This module provides a high-level `AssetMatcher` that uses platform heuristics
//! to score and rank assets for finding the best download for the target platform.
//!
//! # Example
//!
//! ```ignore
//! use crate::backend::asset_matcher::AssetMatcher;
//!
//! // Auto-detect best asset for a target platform
//! let asset = AssetMatcher::new()
//!     .for_target(&target)
//!     .with_no_app(true) // optional: avoid .app bundles
//!     .pick_from(&assets)?;
//! ```

use jdx_err::{Result, bail};
use regex::Regex;
use std::sync::LazyLock;

use super::platform_target::PlatformTarget;
use super::platform_tokens::is_platform_or_version_token;
use super::static_helpers::{get_filename_from_url, is_weak_checksum_algorithm};
use crate::file::ExtractionFormat;

// ========== Platform Detection Types (from asset_detector) ==========

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AssetOs {
    Linux,
    Macos,
    Windows,
    Android,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AssetArch {
    X64,
    Arm64,
    X86,
    Arm,
    Riscv64,
    Loongarch64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AssetLibc {
    Gnu,
    Musl,
    Msvc,
}

impl AssetOs {
    pub(crate) fn matches_target(&self, target: &str) -> bool {
        match self {
            AssetOs::Linux => target == "linux",
            AssetOs::Macos => target == "macos" || target == "darwin",
            AssetOs::Windows => target == "windows",
            AssetOs::Android => target == "android",
        }
    }
}

impl AssetArch {
    pub(crate) fn matches_target(&self, target: &str) -> bool {
        match self {
            AssetArch::X64 => target == "x86_64" || target == "amd64" || target == "x64",
            AssetArch::Arm64 => target == "aarch64" || target == "arm64",
            AssetArch::X86 => target == "x86" || target == "i386" || target == "i686",
            AssetArch::Arm => target == "arm",
            AssetArch::Riscv64 => target == "riscv64" || target == "riscv64gc",
            AssetArch::Loongarch64 => target == "loongarch64" || target == "loong64",
        }
    }
}

impl AssetLibc {
    pub(crate) fn matches_target(&self, target: &str) -> bool {
        target.split('-').any(|part| match self {
            AssetLibc::Gnu => part == "gnu" || part == "glibc",
            AssetLibc::Musl => part == "musl",
            AssetLibc::Msvc => part == "msvc",
        })
    }
}

/// Detected platform information from a URL
#[derive(Debug, Clone)]
pub struct DetectedPlatform {
    pub os: AssetOs,
    pub arch: AssetArch,
    #[allow(unused)]
    pub libc: Option<AssetLibc>,
}

impl DetectedPlatform {
    /// Convert to mise's platform string format (e.g., "linux-x64", "macos-arm64")
    pub fn to_platform_string(&self) -> String {
        let os_str = match self.os {
            AssetOs::Linux => "linux",
            AssetOs::Macos => "macos",
            AssetOs::Windows => "windows",
            AssetOs::Android => "android",
        };

        let arch_str = match self.arch {
            AssetArch::X64 => "x64",
            AssetArch::Arm64 => "arm64",
            AssetArch::X86 => "x86",
            AssetArch::Arm => "arm",
            AssetArch::Riscv64 => "riscv64",
            AssetArch::Loongarch64 => "loongarch64",
        };

        format!("{os_str}-{arch_str}")
    }
}

// Platform detection patterns
static OS_PATTERNS: LazyLock<Vec<(AssetOs, Regex)>> = LazyLock::new(|| {
    vec![
        (
            AssetOs::Linux,
            Regex::new(r"(?i)(?:\b|_)(?:linux|manylinux(?:[0-9_]+)?|musllinux(?:[0-9_]+)?|ubuntu|debian|fedora|centos|rhel|alpine|arch)(?:\b|_|32|64|-)")
                .unwrap(),
        ),
        (
            AssetOs::Macos,
            Regex::new(r"(?i)(?:\b|_)(?:darwin|mac(?:osx?)?|osx)(?:\b|_)").unwrap(),
        ),
        (
            AssetOs::Windows,
            Regex::new(r"(?i)(?:\b|_)(?:mingw-w64|win(?:32|64|dows)?)(?:\b|_)").unwrap(),
        ),
        (
            AssetOs::Android,
            Regex::new(r"(?i)(?:\b|_)(?:android|linux|musllinux(?:[0-9_]+)?)(?:\b|_)").unwrap(),
        ),
    ]
});

static ARCH_PATTERNS: LazyLock<Vec<(AssetArch, Regex)>> = LazyLock::new(|| {
    vec![
        (
            AssetArch::X64,
            Regex::new(r"(?i)(?:\b|_)(?:x86[_-]64|x64|amd64)(?:\b|_)").unwrap(),
        ),
        (
            AssetArch::Arm64,
            Regex::new(r"(?i)(?:\b|_)(?:aarch_?64|arm_?64)(?:\b|_)").unwrap(),
        ),
        (
            AssetArch::X86,
            Regex::new(r"(?i)(?:\b|_)(?:x86|i386|i686)(?:\b|_)").unwrap(),
        ),
        (
            AssetArch::Arm,
            Regex::new(r"(?i)(?:\b|_)arm(?:v[0-7])?(?:\b|_)").unwrap(),
        ),
        (
            AssetArch::Riscv64,
            Regex::new(r"(?i)(?:\b|_)riscv_?64(?:gc)?(?:\b|_)").unwrap(),
        ),
        (
            AssetArch::Loongarch64,
            Regex::new(r"(?i)(?:\b|_)loong(?:arch)?_?64(?:\b|_)").unwrap(),
        ),
    ]
});

static BARE_ARM_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:\b|_)arm(?:\b|_)").unwrap());

static LIBC_PATTERNS: LazyLock<Vec<(AssetLibc, Regex)>> = LazyLock::new(|| {
    vec![
        (
            AssetLibc::Msvc,
            Regex::new(r"(?i)(?:\b|_)(?:msvc)(?:\b|_)").unwrap(),
        ),
        (
            AssetLibc::Gnu,
            Regex::new(r"(?i)(?:\b|_)(?:gnu(?:eabi(?:hf)?)?|glibc|manylinux(?:[0-9_]+)?)(?:\b|_)")
                .unwrap(),
        ),
        (
            AssetLibc::Musl,
            Regex::new(r"(?i)(?:\b|_)(?:musl(?:eabi(?:hf)?)?|musllinux(?:[0-9_]+)?)(?:\b|_)")
                .unwrap(),
        ),
    ]
});

/// `asset` with the tool's own name stripped from the front, when it starts with it as
/// a whole token, so platform tokens inside the tool name are not read as the asset's.
fn strip_tool_name<'a>(asset: &'a str, tool_name: Option<&str>) -> &'a str {
    let Some(tool_name) = tool_name.filter(|name| !name.is_empty()) else {
        return asset;
    };
    let Some(prefix) = asset.get(..tool_name.len()) else {
        return asset;
    };
    if !prefix.eq_ignore_ascii_case(tool_name) {
        return asset;
    }
    let rest = &asset[tool_name.len()..];
    // Only strip when the tool name is a complete leading token, i.e. it ends
    // at a separator or version boundary. Otherwise the prefix would cut
    // through a longer first token (e.g. tool name "win" inside
    // "windows-...") and corrupt detection. Mirrors the boundary handling in
    // asset_matches_preferred_name.
    match rest.chars().next() {
        None => rest,
        Some(c) if c == '-' || c == '_' || c == '.' || c.is_ascii_digit() => rest,
        _ => asset,
    }
}

/// The Linux libc an asset name declares, as `"gnu"` or `"musl"`, if it names one.
/// A libc token in the leading `tool_name` does not count.
pub(crate) fn linux_libc_named_by(asset: &str, tool_name: &str) -> Option<&'static str> {
    let asset = strip_tool_name(asset, Some(tool_name));
    LIBC_PATTERNS
        .iter()
        .find(|(_, pattern)| pattern.is_match(asset))
        .and_then(|(libc, _)| match libc {
            AssetLibc::Gnu => Some("gnu"),
            AssetLibc::Musl => Some("musl"),
            AssetLibc::Msvc => None,
        })
}

// ========== AssetPicker (from asset_detector) ==========

/// The libc qualifier to match a target's assets against when the tool's `libc` option is
/// `tool_libc`, and whether the option chose it (which makes the choice strict).
///
/// A libc the target platform names wins, as it does for aqua: a lockfile entry is keyed
/// by the platform, so `libc = "glibc"` must not put a gnu build under `linux-x64-musl`,
/// and a musl host (Alpine, or `libc = "musl"` in settings) stays musl. The option only
/// applies to Linux.
pub(crate) fn tool_target_libc(
    target: &PlatformTarget,
    tool_libc: Option<&str>,
) -> (Option<String>, bool) {
    let qualifier = target.qualifier().map(str::to_string);
    match (tool_libc, target.libc()) {
        (Some(libc), None) if target.os_name() == "linux" => (Some(libc.to_string()), true),
        (Some(libc), Some(platform)) if target.os_name() == "linux" => {
            (qualifier, platform == libc)
        }
        _ => (qualifier, false),
    }
}

/// Automatically detects the best asset for the current platform
pub(crate) struct AssetPicker {
    target_os: String,
    target_arch: String,
    target_libc: String,
    no_app: bool,
    preferred_name: Option<String>,
    /// Substring that an asset name must contain to remain a candidate.
    /// Applied as a pre-filter before platform scoring (ubi's `matching`).
    matching: Option<String>,
    /// Regex an asset name must match to remain a candidate (ubi's `matching_regex`),
    /// compiled once when the picker is built. `Some(Ok)` is a valid pattern;
    /// `Some(Err(msg))` records that the pattern was set but failed to compile (the
    /// string is a ready-to-surface error message). Caching the compile here makes
    /// regex validity a local property of the picker rather than something that
    /// depends on call ordering between binary and provenance selection.
    matching_regex: Option<Result<Regex, String>>,
    /// Refuse assets named for a libc other than `target_libc`, set when the tool's
    /// `libc` option chose it.
    strict_libc: bool,
}

impl AssetPicker {
    /// Create an AssetPicker with an explicit libc setting.
    /// When no explicit libc is provided, defaults to the platform's standard libc
    /// (msvc for Windows, gnu for Linux/other). The caller is responsible for passing
    /// the correct libc qualifier from PlatformTarget — this avoids polluting
    /// cross-platform lockfile entries with the current system's libc.
    pub(crate) fn with_libc(target_os: String, target_arch: String, libc: Option<String>) -> Self {
        let target_libc = libc.unwrap_or_else(|| {
            if target_os == "windows" {
                "msvc".to_string()
            } else {
                "gnu".to_string()
            }
        });

        Self {
            target_os,
            target_arch,
            target_libc,
            no_app: false,
            preferred_name: None,
            matching: None,
            matching_regex: None,
            strict_libc: false,
        }
    }

    /// Refuse assets named for a libc other than the target's, instead of only
    /// scoring them lower.
    pub(crate) fn with_strict_libc(mut self, strict_libc: bool) -> Self {
        self.strict_libc = strict_libc;
        self
    }

    /// Set whether to avoid .app bundles (prefer standalone CLI tools)
    pub(crate) fn with_no_app(mut self, no_app: bool) -> Self {
        self.no_app = no_app;
        self
    }

    /// Prefer assets whose platform-stripped name matches the primary tool.
    pub(crate) fn with_preferred_name(mut self, preferred_name: impl Into<String>) -> Self {
        let preferred_name = preferred_name.into();
        if !preferred_name.is_empty() {
            self.preferred_name = Some(preferred_name);
        }
        self
    }

    /// Narrow candidates to assets whose name contains `matching`, before
    /// platform autodetection runs. Ports ubi's `matching` to keep a portable,
    /// autodetecting config for repos that ship multiple binaries per platform.
    pub(crate) fn with_matching(mut self, matching: impl Into<String>) -> Self {
        let matching = matching.into();
        if !matching.is_empty() {
            self.matching = Some(matching);
        }
        self
    }

    /// Narrow candidates to assets whose name matches `matching_regex`, before
    /// platform autodetection runs. Ports ubi's `matching_regex`. Empty is a no-op.
    ///
    /// The pattern is compiled here, once, and the result is cached on the picker.
    /// An invalid pattern is retained as `Some(Err(msg))` rather than dropped, so
    /// it can be surfaced as a hard error on the binary path and fails closed on
    /// the provenance path — never silently degrading to "no filter".
    pub(crate) fn with_matching_regex(mut self, matching_regex: impl Into<String>) -> Self {
        let matching_regex = matching_regex.into();
        if !matching_regex.is_empty() {
            let compiled = Regex::new(&matching_regex)
                .map_err(|e| format!("invalid matching_regex \"{matching_regex}\": {e}"));
            self.matching_regex = Some(compiled);
        }
        self
    }

    /// The compile error message when `matching_regex` was set but failed to
    /// compile, else `None`. Single source of truth for "is the cached pattern
    /// invalid?" so the binary choke point ([`AssetMatcher::match_by_auto_detection`],
    /// which hard-errors) and the provenance guard ([`Self::pick_best_provenance`],
    /// which returns `None`) decide it the same way and can't drift apart.
    fn matching_regex_error(&self) -> Option<&str> {
        match &self.matching_regex {
            Some(Err(msg)) => Some(msg.as_str()),
            _ => None,
        }
    }

    /// Apply the `matching` / `matching_regex` pre-filter to the candidate set.
    ///
    /// Returns the assets that pass the filter; when neither option is set this
    /// is the full list unchanged (so the no-matching path is byte-for-byte the
    /// previous behavior). The regex was compiled once when the picker was built,
    /// so this uses the cached result and never recompiles. An invalid pattern
    /// (`Some(Err)`) fails closed — it matches *nothing* rather than degrading to
    /// "no filter" — so a misconfiguration surfaces as "no asset found" instead
    /// of silently installing whatever plain autodetection would have picked. On
    /// the binary path that empty result is turned into a hard error upstream in
    /// [`AssetMatcher::match_by_auto_detection`].
    fn apply_matching_filter<'a>(&self, assets: &'a [String]) -> Vec<&'a String> {
        assets
            .iter()
            .filter(|asset| match &self.matching {
                Some(m) => asset.contains(m.as_str()),
                None => true,
            })
            .filter(|asset| match &self.matching_regex {
                Some(Ok(re)) => re.is_match(asset),
                // Invalid pattern: fail closed (matches nothing).
                Some(Err(_)) => false,
                None => true,
            })
            .collect()
    }

    /// Picks the best asset from available options.
    ///
    /// When multiple assets tie on score, prefers the shortest name. This handles
    /// the common case where a repo ships several binaries per platform (e.g.
    /// `tool-x64.tar.gz`, `tool-lsp-x64.tar.gz`, `tool-mcp-x64.tar.gz`) — the
    /// canonical binary's name is almost always the shortest.
    /// See: https://github.com/jdx/mise/discussions/9358
    pub(crate) fn pick_best_asset(&self, assets: &[String]) -> Option<String> {
        // Narrow by `matching`/`matching_regex` before scoring. When neither is
        // set, score the assets directly — no filtering, no intermediate clone —
        // so the no-matching path is allocation-identical to the pre-feature
        // behavior. Only when a filter is active do we materialize the narrowed
        // candidate set.
        let scored_assets = if self.matching.is_none() && self.matching_regex.is_none() {
            self.score_all_assets(assets)
        } else {
            let candidates: Vec<String> = self
                .apply_matching_filter(assets)
                .into_iter()
                .cloned()
                .collect();
            self.score_all_assets(&candidates)
        };
        scored_assets
            .into_iter()
            .filter(|(score, asset)| {
                *score > 0
                    && !self.has_arch_mismatch(asset)
                    && self.fits_strict_libc(asset)
                    && !is_non_executable_asset(asset)
                    && !is_metadata_asset(asset)
            })
            .min_by(|(score_a, name_a), (score_b, name_b)| {
                score_b
                    .cmp(score_a)
                    .then_with(|| name_a.len().cmp(&name_b.len()))
                    .then_with(|| name_a.cmp(name_b))
            })
            .map(|(_, asset)| asset)
    }

    /// Picks the best provenance file for the current platform from available assets.
    /// Returns the provenance file that best matches the target OS and architecture.
    pub(crate) fn pick_best_provenance(&self, assets: &[String]) -> Option<String> {
        // Filter to only provenance files
        let provenance_assets: Vec<&String> = assets
            .iter()
            .filter(|a| {
                let name = a.to_lowercase();
                name.contains(".intoto.jsonl")
                    || name.contains("provenance")
                    || name.ends_with(".attestation")
            })
            .collect();

        if provenance_assets.is_empty() {
            return None;
        }

        // Narrow by `matching`/`matching_regex` so a multi-binary release's
        // per-binary provenance files don't cross-verify (e.g. attaching oxfmt's
        // provenance to an oxlint install). Mirrors the pre-filter the binary
        // picker applies, keeping the provenance aligned with the selected tool.
        //
        // When neither filter is set, score the provenance files directly — no
        // intermediate clone — mirroring the binary picker's no-op short-circuit
        // (`pick_best_asset`). `owned_provenance` is function-scoped so the narrowed
        // `candidates` can borrow it past the `if`.
        let owned_provenance: Vec<String>;
        let candidates: Vec<&String> = if self.matching.is_none() && self.matching_regex.is_none() {
            provenance_assets
        } else {
            // A malformed `matching_regex` is a different case from a valid filter
            // that excludes everything (handled by the fallback below). We can't
            // trust a garbage pattern to narrow anything, so refuse to pick rather
            // than fall back to the full set and risk attaching the wrong binary's
            // provenance. Production never reaches here with a bad pattern: the
            // autodetection path validates it up front and hard-errors first; the
            // `asset_pattern` path suppresses `matching` entirely for provenance
            // (`matching_for_provenance`); and the install path that reuses a cached
            // lockfile URL — which skips binary selection — validates it explicitly
            // via [`validate_matching_regex`] before any verification runs. So a bad
            // pattern is never threaded into this picker. This guard purely backstops
            // a future caller that builds a provenance picker without any of those
            // protections.
            if self.matching_regex_error().is_some() {
                return None;
            }

            // Fall back to the full provenance set when the filter excludes
            // everything: a single shared provenance file (e.g. goreleaser's
            // `multiple.intoto.jsonl`) attests every artifact in the release but
            // doesn't carry the binary name, so it would be filtered out. Dropping
            // it would silently skip verification — a downgrade — so we keep it
            // instead and let cryptographic verification decide.
            owned_provenance = provenance_assets.into_iter().cloned().collect();
            let filtered = self.apply_matching_filter(&owned_provenance);
            if filtered.is_empty() {
                owned_provenance.iter().collect()
            } else {
                filtered
            }
        };

        // Score by platform match only (no format/build penalties). On Linux the libc counts
        // too, so a musl build gets the musl provenance; one that names no libc scores 0 and
        // still serves as the shared fallback.
        let mut scored: Vec<(i32, &String)> = candidates
            .into_iter()
            .map(|asset| {
                let mut score = self.score_os_match(asset) + self.score_arch_match(asset);
                if self.target_os == "linux" {
                    score += self.score_libc_match(asset);
                }
                (score, asset)
            })
            .collect();

        scored.sort_by_key(|item| std::cmp::Reverse(item.0));
        scored.first().map(|(_, asset)| (*asset).clone())
    }

    fn score_all_assets(&self, assets: &[String]) -> Vec<(i32, String)> {
        assets
            .iter()
            .map(|asset| (self.score_asset(asset), asset.clone()))
            .collect()
    }

    /// Scores a single asset based on platform compatibility
    pub(crate) fn score_asset(&self, asset: &str) -> i32 {
        let mut score = 0;
        score += self.score_os_match(asset);
        score += self.score_arch_match(asset);
        if self.target_os == "linux" || self.target_os == "windows" {
            score += self.score_libc_match(asset);
        }
        if self.target_os == "linux" || self.target_os == "android" {
            score += self.score_android_match(asset);
        }
        score += self.score_format_preferences(asset);
        score += self.score_preferred_name_match(asset);
        score += self.score_build_penalties(asset);
        score
    }

    /// Returns the part of the asset used for platform (OS/arch/libc) detection,
    /// with the tool's own name stripped from the front when it is known. This
    /// prevents OS/arch tokens that happen to appear in the tool name (e.g. the
    /// "arch" in "go-arch-lint", or the "win" in "win-tool") from being matched
    /// as the asset's platform. Falls back to the full asset when no preferred
    /// name is set or the asset does not start with it.
    fn platform_part<'a>(&self, asset: &'a str) -> &'a str {
        strip_tool_name(asset, self.preferred_name.as_deref())
    }

    fn score_os_match(&self, asset: &str) -> i32 {
        let asset = self.platform_part(asset);
        let mut asset_with_platform_mismatch = false;
        for (os, pattern) in OS_PATTERNS.iter() {
            if pattern.is_match(asset) {
                if os.matches_target(&self.target_os) {
                    return 100;
                } else {
                    asset_with_platform_mismatch = true;
                };
            }
        }
        if asset_with_platform_mismatch {
            return -100;
        }
        // Prefer .exe assets on Windows and penalize Windows-specific extensions elsewhere.
        // See: https://github.com/jdx/mise/discussions/7837
        let lower = asset.to_lowercase();
        if (lower.ends_with(".msi") || lower.ends_with(".exe")) && self.target_os != "windows" {
            return -100;
        }
        if lower.ends_with(".exe") {
            return 100;
        }
        0
    }

    fn score_arch_match(&self, asset: &str) -> i32 {
        let asset = self.platform_part(asset);
        for (arch, pattern) in ARCH_PATTERNS.iter() {
            if pattern.is_match(asset) {
                return if arch.matches_target(&self.target_arch) {
                    50
                } else if *arch == AssetArch::X86
                    && AssetArch::X64.matches_target(&self.target_arch)
                {
                    // Some projects use "x86" for their x86-64 artifacts. Keep
                    // this below a real x64/amd64 match so correctly named
                    // assets win when both are present.
                    5
                } else if *arch == AssetArch::Arm
                    && AssetArch::Arm64.matches_target(&self.target_arch)
                    && BARE_ARM_PATTERN.is_match(asset)
                {
                    // Modern projects often use bare "arm" for their 64-bit ARM
                    // artifacts. Keep this below a real arm64/aarch64 match, and
                    // do not apply it to explicitly 32-bit armv0-armv7 assets.
                    5
                } else {
                    // Architecture mismatch should be disqualifying - don't silently
                    // fall back to incompatible architectures (e.g., x86_64 when arm64
                    // is requested). See: https://github.com/jdx/mise/discussions/7628
                    -150
                };
            }
        }
        0
    }

    fn has_arch_mismatch(&self, asset: &str) -> bool {
        self.score_arch_match(asset) < 0
    }

    fn has_libc_mismatch(&self, asset: &str) -> bool {
        self.target_os == "linux" && self.score_libc_match(asset) < 0
    }

    /// Whether `asset` may be picked when the tool's `libc` option made the libc strict.
    fn fits_strict_libc(&self, asset: &str) -> bool {
        !self.strict_libc || !self.has_libc_mismatch(asset)
    }

    fn score_libc_match(&self, asset: &str) -> i32 {
        let asset = self.platform_part(asset);
        for (libc, pattern) in LIBC_PATTERNS.iter() {
            if pattern.is_match(asset) {
                return if libc.matches_target(&self.target_libc) {
                    25
                } else {
                    -10
                };
            }
        }
        0
    }

    /// Android binaries tend to work in the following order:
    /// - android: Pre-compiled targeting Bionic C lib and considering differences from Linux
    /// - musl: Statically compiled without linking issues, but tend to assume Linux standards
    /// - gnu: Assumes typical glibc which don't match Bionic C lib
    ///
    /// If target OS is not Android scoring is penalized as `linux-android` might tie with other
    /// scoring if arch segments are present
    fn score_android_match(&self, asset: &str) -> i32 {
        let asset = self.platform_part(asset);
        match (asset.contains("android"), self.target_os.as_str()) {
            (true, "android") => 20,
            (false, "android") => {
                for (libc, pattern) in LIBC_PATTERNS.iter() {
                    if pattern.is_match(asset) {
                        return if *libc == AssetLibc::Musl { 10 } else { -10 };
                    }
                }
                0
            }
            (true, _) => -200,
            (false, _) => 0,
        }
    }

    fn score_format_preferences(&self, asset: &str) -> i32 {
        let format = ExtractionFormat::from_file_name(asset);

        if format == ExtractionFormat::Zip {
            if self.target_os == "windows" {
                // Native Windows ZIP extraction is faster than tar. Keep this
                // strictly above every tar format score below.
                return 15;
            } else {
                return 5;
            }
        }

        // A `.dmg` or `.pkg` is only installed when named, so it earns no
        // preference.
        if format.is_archive() && !format.is_macos_package() {
            return match format {
                // Prefer zstd over xz over other tarballs: zstd decompresses
                // faster, which usually beats xz's slightly smaller download.
                // Stay below the Windows ZIP score so zip still wins there.
                ExtractionFormat::TarZst => 12,
                ExtractionFormat::TarXz => 11,
                _ => 10,
            };
        }

        // Platform-agnostic runtime archives (composer.phar, foo.jar, bar.pyz)
        // run on the language runtime, not the OS — give them the same score as
        // a regular archive so single-asset releases like composer's
        // `composer.phar` are picked instead of failing platform matching.
        // See: https://github.com/jdx/mise/discussions/9936
        //
        // `.whl` and `.gem` are intentionally NOT in this list: both have
        // platform-tagged variants whose tokens OS_PATTERNS doesn't reliably
        // catch (`manylinux2014_x86_64`, `mingw32`), so granting the bonus
        // could let a wrong-platform variant be picked. Those cases should
        // use an explicit `asset_pattern`.
        let lower = asset.to_lowercase();
        if lower.ends_with(".phar") || lower.ends_with(".jar") || lower.ends_with(".pyz") {
            return 10;
        }

        0
    }

    fn score_build_penalties(&self, asset: &str) -> i32 {
        let mut penalty = 0;
        let asset = asset.to_lowercase();
        if asset.contains("debug") || asset.contains("test") {
            penalty -= 20;
        }
        if asset.ends_with(".artifactbundle") || asset.contains(".artifactbundle.") {
            penalty -= 30;
        }
        // Penalize macOS .app bundles on non-macOS platforms
        if asset.contains(".app.") && self.target_os != "macos" {
            penalty -= 100;
        }
        // Penalize .app bundles if no_app option is set
        // .app bundles often contain Xcode extensions or GUI apps, not CLI tools
        if self.no_app && asset.contains(".app.") {
            penalty -= 50;
        }

        // Penalize .vsix files
        if asset.ends_with(".vsix") {
            penalty -= 100;
        }

        // Penalize metadata/checksum/signature files
        if is_metadata_asset(&asset) {
            penalty -= 100;
        }

        // Penalize common non-binary filenames
        if asset.contains("release-info") || asset.contains("changelog") {
            penalty -= 50;
        }

        penalty
    }

    fn score_preferred_name_match(&self, asset: &str) -> i32 {
        const PREFERRED_NAME_BONUS: i32 = 20;

        match &self.preferred_name {
            Some(preferred_name) if asset_matches_preferred_name(asset, preferred_name) => {
                PREFERRED_NAME_BONUS
            }
            _ => 0,
        }
    }
}

/// Release assets that are metadata (checksums, signatures, SBOMs, attestations,
/// manifests) rather than something installable as a tool.
pub(crate) fn is_metadata_asset(asset: &str) -> bool {
    let asset = asset.to_lowercase();
    [
        ".asc",
        ".sig",
        ".sign",
        ".sha256",
        ".sha256sum",
        ".sha256sums",
        ".sha512",
        ".sha512sum",
        ".sha512sums",
        ".sha1",
        ".sha1sum",
        ".sha1sums",
        ".md5",
        ".md5sum",
        ".md5sums",
        ".b3",
        ".blake3",
        ".checksum",
        ".checksums",
        ".minisig",
        ".json",
        ".jsonl",
        ".txt",
        ".xml",
        ".sbom",
        ".spdx",
        ".intoto",
        ".attestation",
        ".pem",
        ".cert",
        ".cer",
        ".crt",
        ".key",
        ".pub",
        ".manifest",
    ]
    .iter()
    .any(|suffix| asset.ends_with(suffix))
}

/// Extra text for the "no asset matched" error when `asset_pattern` looks like
/// a regular expression. `asset_pattern` is a glob, so a regex silently matches
/// nothing; point at `matching_regex`, which keeps platform autodetection. An
/// explicit `asset_pattern` overrides `matching_regex`, so say to replace it.
pub(crate) fn asset_pattern_hint(pattern: &str) -> &'static str {
    let looks_like_regex = pattern.starts_with('^')
        || pattern.ends_with('$')
        || pattern.contains('\\')
        || pattern.contains("(?")
        || pattern.contains('|');
    if looks_like_regex {
        " (asset_pattern is a glob, not a regular expression; to filter with a regex while keeping platform autodetection, remove asset_pattern and use matching_regex instead)"
    } else {
        ""
    }
}

/// Packages and installers, which seldom unpack into a runnable tool. Keep them
/// out of automatic selection while still allowing an explicit `asset_pattern`
/// or URL to select one.
fn is_non_executable_asset(asset: &str) -> bool {
    let asset = asset.to_lowercase();
    let is_package_or_installer = asset.split('.').any(|extension| {
        matches!(
            extension,
            "apk"
                | "appx"
                | "appxbundle"
                | "deb"
                | "dmg"
                | "mpkg"
                | "msi"
                | "msix"
                | "msixbundle"
                | "pkg"
                | "rpm"
        )
    });
    // Language-ecosystem packages: installing them needs pip or RubyGems, not
    // extraction, and their names carry platform tags (manylinux, mingw32)
    // that outscore a real native archive. Match the file extension only, so
    // a native archive such as `gem.linux-x64.tar.gz` stays selectable.
    let is_language_package = asset.ends_with(".whl") || asset.ends_with(".gem");
    let filename = asset.rsplit('/').next().unwrap_or(&asset);
    let is_generic_source_archive = extraction_suffix_len(filename)
        .map(|suffix_len| &filename[..filename.len() - suffix_len])
        .is_some_and(|stem| matches!(stem, "source" | "source-code" | "src"));
    is_package_or_installer || is_language_package || is_generic_source_archive
}

fn asset_matches_preferred_name(asset: &str, preferred_name: &str) -> bool {
    let asset = asset_name_stem(asset);
    let preferred_name = preferred_name
        .rsplit('/')
        .next()
        .unwrap_or(preferred_name)
        .to_lowercase();

    if asset == preferred_name {
        return true;
    }

    let Some(rest) = asset.strip_prefix(&preferred_name) else {
        return false;
    };

    if !rest.starts_with(['-', '_', '.']) {
        return false;
    }

    rest[1..]
        .split(['-', '_', '.'])
        .all(is_platform_or_version_token)
}

fn asset_name_stem(asset: &str) -> String {
    let mut name = asset.rsplit('/').next().unwrap_or(asset).to_lowercase();
    if let Some(suffix_len) = extraction_suffix_len(&name) {
        name.truncate(name.len() - suffix_len);
        return name;
    }
    // Runtime/installer suffixes are not ExtractionFormats but still need to
    // be stripped so preferred_name matching sees the same stem as archives.
    const EXTRA_SUFFIXES: [&str; 5] = [".phar", ".jar", ".pyz", ".exe", ".msi"];
    if let Some(suffix) = EXTRA_SUFFIXES.iter().find(|suffix| name.ends_with(*suffix)) {
        name.truncate(name.len() - suffix.len());
    }
    name
}

/// Length of an archive/compression suffix that can be removed when matching an
/// asset's preferred name.
///
/// Shorthand names like `.txz` / `.tzst` / `.tbz2` must be stripped as a whole
/// unit. Keeping a separate suffix table in sync with [`ExtractionFormat`]
/// omitted bzip shorthands, and a shorter `.bz2` match left a trailing `t` that
/// then failed [`asset_matches_preferred_name`].
fn extraction_suffix_len(name: &str) -> Option<usize> {
    let lowercase = name.to_lowercase();
    let format = ExtractionFormat::from_file_name(&lowercase);
    if let Some(idx) = lowercase.rfind(".tar.")
        && ExtractionFormat::from_ext(&lowercase[idx + 1..]) == Some(format)
        && is_asset_stem_format(format, &lowercase[idx + 1..])
    {
        return Some(lowercase.len() - idx);
    }
    if let Some((_, ext)) = lowercase.rsplit_once('.')
        && ExtractionFormat::from_ext(ext) == Some(format)
        && is_asset_stem_format(format, ext)
    {
        return Some(ext.len() + 1);
    }
    None
}

/// Keep preferred-name normalization scoped to the suffix families mise
/// already treated as executable assets, plus the missing bzip shorthands.
/// Other `ExtractionFormat` variants include unsupported archives (`rar`,
/// `tar.br`, ...) and semantically distinct packages (`vsix`); granting those
/// the preferred-name bonus can make them beat an installable asset.
fn is_asset_stem_format(format: ExtractionFormat, ext: &str) -> bool {
    match format {
        ExtractionFormat::TarGz
        | ExtractionFormat::Gz
        | ExtractionFormat::TarXz
        | ExtractionFormat::Xz
        | ExtractionFormat::TarBz2
        | ExtractionFormat::Bz2
        | ExtractionFormat::TarZst
        | ExtractionFormat::Zst
        | ExtractionFormat::Tar => true,
        // VSIX uses ZIP extraction too, but it is an extension package rather
        // than a preferred executable asset.
        ExtractionFormat::Zip if ext == "zip" => true,
        _ => false,
    }
}

/// Detects platform information from a URL
pub fn detect_platform_from_url(url: &str) -> Option<DetectedPlatform> {
    let mut detected_os = None;
    let mut detected_arch = None;
    let mut detected_libc = None;

    let filename = get_filename_from_url(url);

    for (os, pattern) in OS_PATTERNS.iter() {
        if pattern.is_match(&filename) {
            if filename.contains("android") && *os == AssetOs::Linux {
                continue;
            }
            detected_os = Some(*os);
            break;
        }
    }

    for (arch, pattern) in ARCH_PATTERNS.iter() {
        if pattern.is_match(&filename) {
            detected_arch = Some(*arch);
            break;
        }
    }

    if detected_os == Some(AssetOs::Linux) || detected_os == Some(AssetOs::Windows) {
        for (libc, pattern) in LIBC_PATTERNS.iter() {
            if pattern.is_match(&filename) {
                detected_libc = Some(*libc);
                break;
            }
        }
    }

    if let (Some(os), Some(arch)) = (detected_os, detected_arch) {
        Some(DetectedPlatform {
            os,
            arch,
            libc: detected_libc,
        })
    } else {
        None
    }
}

/// Common checksum file extensions
static CHECKSUM_EXTENSIONS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    vec![
        ".sha256",
        ".sha256sum",
        ".sha256sums",
        ".SHA256",
        ".SHA256SUM",
        ".SHA256SUMS",
        ".sha512",
        ".sha512sum",
        ".sha512sums",
        ".SHA512",
        ".SHA512SUM",
        ".SHA512SUMS",
        ".md5",
        ".md5sum",
        ".checksums",
        ".CHECKSUMS",
    ]
});

/// Common checksum filename patterns
static CHECKSUM_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?i)^sha256sums?\.txt$").unwrap(),
        Regex::new(r"(?i)^sha512sums?\.txt$").unwrap(),
        Regex::new(r"(?i)^checksums?\.txt$").unwrap(),
        Regex::new(r"(?i)^SHASUMS").unwrap(),
        Regex::new(r"(?i)checksums?\.sha256$").unwrap(),
    ]
});

/// Signatures, certificates, keys and attestation bundles: files that sit next
/// to a checksum list (`checksums.txt.sig`, `SHASUMS.txt.asc`) and match its
/// name, but never hold a digest.
fn is_signature_file(name: &str) -> bool {
    let name = name.to_lowercase();
    [
        ".asc",
        ".gpg",
        ".p7s",
        ".sig",
        ".sign",
        ".minisig",
        ".pem",
        ".cert",
        ".cer",
        ".crt",
        ".key",
        ".pub",
        ".sigstore",
        ".sigstore.json",
        ".bundle",
        ".intoto.jsonl",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

/// An archive, installer or program by its name, so never a checksum list
fn is_package_file(name: &str) -> bool {
    let name = name.to_lowercase();
    extraction_suffix_len(&name).is_some()
        || [
            ".exe",
            ".msi",
            ".dmg",
            ".pkg",
            ".deb",
            ".rpm",
            ".apk",
            ".appimage",
            ".jar",
            ".phar",
            ".pyz",
            ".whl",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// Validate a `matching_regex` option string, returning a hard error that names
/// the pattern if it fails to compile (an empty/`None` value is a no-op).
///
/// Binary selection already surfaces an invalid pattern via
/// [`AssetMatcher::match_by_auto_detection`], but the github backend's install
/// path can reuse a cached lockfile URL and skip binary selection entirely
/// (`install_version_`). That branch must still reject a bad pattern up front —
/// otherwise the invalid regex reaches [`AssetPicker::pick_best_provenance`],
/// which returns `None` and is read downstream as "no provenance", silently
/// skipping SLSA verification. This reuses the picker's cached-compile and error
/// message so every path decides "is the pattern valid?" identically.
pub(crate) fn validate_matching_regex(matching_regex: Option<&str>) -> Result<()> {
    let picker = AssetPicker::with_libc(String::new(), String::new(), None)
        .with_matching_regex(matching_regex.unwrap_or_default());
    if let Some(msg) = picker.matching_regex_error() {
        return Err(jdx_err::err!("{msg}"));
    }
    Ok(())
}

/// Represents a matched asset with metadata
#[derive(Debug, Clone)]
pub(crate) struct MatchedAsset {
    /// The asset name/filename
    pub name: String,
}

/// Builder for matching assets
#[derive(Debug, Default)]
pub(crate) struct AssetMatcher {
    /// Target OS (e.g., "linux", "macos", "windows")
    target_os: Option<String>,
    /// Target architecture (e.g., "x86_64", "aarch64")
    target_arch: Option<String>,
    /// Target libc variant (e.g., "gnu", "musl")
    target_libc: Option<String>,
    /// Whether to avoid .app bundles
    no_app: bool,
    /// Preferred primary executable/tool name for asset selection
    preferred_name: Option<String>,
    /// Substring an asset name must contain (ubi's `matching`)
    matching: Option<String>,
    /// Regex an asset name must match (ubi's `matching_regex`)
    matching_regex: Option<String>,
    /// Whether the tool's `libc` option chose `target_libc`
    strict_libc: bool,
}

impl AssetMatcher {
    /// Create a new AssetMatcher with default settings
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Configure for a specific target platform
    pub(crate) fn for_target(mut self, target: &PlatformTarget) -> Self {
        self.target_os = Some(target.os_name().to_string());
        self.target_arch = Some(target.arch_name().to_string());
        self.target_libc = target.qualifier().map(|s| s.to_string());
        self
    }

    /// Configure for a target platform, with the tool's `libc` option applied (see
    /// [`tool_target_libc`]).
    pub(crate) fn for_tool_target(
        mut self,
        target: &PlatformTarget,
        tool_libc: Option<&str>,
    ) -> Self {
        self = self.for_target(target);
        (self.target_libc, self.strict_libc) = tool_target_libc(target, tool_libc);
        self
    }

    /// Set whether to avoid .app bundles (prefer standalone CLI tools)
    pub(crate) fn with_no_app(mut self, no_app: bool) -> Self {
        self.no_app = no_app;
        self
    }

    /// Prefer assets whose platform-stripped name matches the primary tool.
    pub(crate) fn with_preferred_name(mut self, preferred_name: impl Into<String>) -> Self {
        let preferred_name = preferred_name.into();
        if !preferred_name.is_empty() {
            self.preferred_name = Some(preferred_name);
        }
        self
    }

    /// Narrow candidates to assets whose name contains `matching` before
    /// platform autodetection (ubi's `matching`). Empty is a no-op. Mirrors
    /// [`Self::with_preferred_name`]'s signature so the optional string fields
    /// are configured the same way.
    pub(crate) fn with_matching(mut self, matching: impl Into<String>) -> Self {
        let matching = matching.into();
        if !matching.is_empty() {
            self.matching = Some(matching);
        }
        self
    }

    /// Narrow candidates to assets matching `matching_regex` before platform
    /// autodetection (ubi's `matching_regex`). Empty is a no-op.
    ///
    /// This stores the *unparsed* pattern by design: the compile-once cache lives
    /// on [`AssetPicker`] (built in [`Self::create_picker`]), so validity is a
    /// local property of the picker rather than of this builder.
    pub(crate) fn with_matching_regex(mut self, matching_regex: impl Into<String>) -> Self {
        let matching_regex = matching_regex.into();
        if !matching_regex.is_empty() {
            self.matching_regex = Some(matching_regex);
        }
        self
    }

    /// Pick the best matching asset from a list of names
    pub(crate) fn pick_from(&self, assets: &[String]) -> Result<MatchedAsset> {
        self.match_by_auto_detection(assets)
    }

    /// Every release file that can hold `asset_name`'s checksum, most specific
    /// first: `<asset>.sha256` and the like, the common list names, then any
    /// other file named like a checksum list. A list may be one of several
    /// (`checksums-darwin.txt`, `checksums-linux.txt`) or sit next to its own
    /// signature (`checksums.txt.sig`), so a caller tries each in turn instead
    /// of stopping at the first name that matches. Signatures, certificates and
    /// keys are left out: they never hold a digest.
    pub(crate) fn checksum_files_for(&self, asset_name: &str, assets: &[String]) -> Vec<String> {
        let base_name = extraction_suffix_len(asset_name)
            .map(|suffix_len| &asset_name[..asset_name.len() - suffix_len])
            .unwrap_or(asset_name);
        let mut found: Vec<String> = Vec::new();
        let mut add = |name: &String| {
            if !is_signature_file(name) && !found.contains(name) {
                found.push(name.clone());
            }
        };

        for ext in CHECKSUM_EXTENSIONS.iter() {
            for checksum_name in [format!("{asset_name}{ext}"), format!("{base_name}{ext}")] {
                assets
                    .iter()
                    .filter(|a| **a == checksum_name)
                    .for_each(&mut add);
            }
        }
        for pattern in CHECKSUM_PATTERNS.iter() {
            assets
                .iter()
                .filter(|a| pattern.is_match(a))
                .for_each(&mut add);
        }
        for global in [
            "checksums.txt",
            "SHA256SUMS",
            "SHASUMS256.txt",
            "sha256sums.txt",
        ] {
            assets
                .iter()
                .filter(|a| a.eq_ignore_ascii_case(global))
                .for_each(&mut add);
        }
        // The asset itself, or another archive or program, can have
        // "checksum" in its name (`checksum-tool-linux.tar.gz`); only a file
        // that is not one is taken for a list.
        assets
            .iter()
            .filter(|a| {
                *a != asset_name && a.to_lowercase().contains("checksum") && !is_package_file(a)
            })
            .for_each(&mut add);
        found
    }

    // ========== Internal Methods ==========

    fn create_picker(&self) -> Option<AssetPicker> {
        let os = self.target_os.as_ref()?;
        let arch = self.target_arch.as_ref()?;
        Some(
            AssetPicker::with_libc(os.clone(), arch.clone(), self.target_libc.clone())
                .with_no_app(self.no_app)
                .with_strict_libc(self.strict_libc)
                .with_preferred_name(self.preferred_name.clone().unwrap_or_default())
                .with_matching(self.matching.clone().unwrap_or_default())
                .with_matching_regex(self.matching_regex.clone().unwrap_or_default()),
        )
    }

    fn match_by_auto_detection(&self, assets: &[String]) -> Result<MatchedAsset> {
        let picker = self
            .create_picker()
            .ok_or_else(|| jdx_err::err!("Target OS and arch must be set for auto-detection"))?;

        // Reject an invalid `matching_regex` as a hard error that names it, rather
        // than letting it silently drop to plain autodetection and install the
        // wrong asset. The picker compiled the pattern once when it was built and
        // cached the result, so this just surfaces that error. This is the single
        // Result-returning choke point all binary-asset selection funnels through.
        if let Some(msg) = picker.matching_regex_error() {
            return Err(jdx_err::err!("{msg}"));
        }

        let best = picker.pick_best_asset(assets).ok_or_else(|| {
            let os = self.target_os.as_deref().unwrap_or("unknown");
            let arch = self.target_arch.as_deref().unwrap_or("unknown");
            // When a matching filter is set, surface it — otherwise an empty
            // filter result reads as "no asset for this platform", hiding that
            // the user's own `matching`/`matching_regex` excluded everything.
            // Report every active filter so a user who set both isn't told only
            // half of what narrowed the candidate set.
            let mut active_filters = Vec::new();
            if let Some(m) = &self.matching {
                active_filters.push(format!("matching=\"{m}\""));
            }
            if let Some(re) = &self.matching_regex {
                active_filters.push(format!("matching_regex=\"{re}\""));
            }
            let filter_note = if active_filters.is_empty() {
                String::new()
            } else {
                format!("\nNote: filtered by {}", active_filters.join(", "))
            };
            let libc_note = match (&self.target_libc, self.strict_libc) {
                (Some(libc), true) => format!("-{libc} (set by the tool's `libc` option)"),
                _ => String::new(),
            };
            let message = format!(
                "No matching asset found for platform {}-{}{}{}\nAvailable assets:\n{}",
                os,
                arch,
                libc_note,
                filter_note,
                assets.join("\n")
            );
            if active_filters.is_empty() {
                jdx_err::Report::new(crate::errors::Error::UnsupportedTarget(message))
            } else {
                jdx_err::err!(message)
            }
        })?;

        Ok(MatchedAsset { name: best })
    }
}

// ========== Checksum Fetching Helpers ==========

/// Represents an asset with its download URL
#[derive(Debug, Clone)]
pub(crate) struct Asset {
    /// The asset filename
    pub name: String,
    /// The download URL for the asset
    pub url: String,
    /// The forge API endpoint that serves the asset, or empty when there is none.
    /// A private repository serves the file only from here, with a token.
    pub url_api: String,
}

impl Asset {
    pub(crate) fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
            url_api: String::new(),
        }
    }

    pub(crate) fn with_api_url(mut self, url_api: impl Into<String>) -> Self {
        self.url_api = url_api.into();
        self
    }
}

/// A release asset whose checksum files mise could not download or read,
/// with none of the others listing it
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct UnverifiableAsset(String);

/// Result of a checksum lookup
#[derive(Debug, Clone)]
pub(crate) struct ChecksumResult {
    /// Algorithm used (sha256, sha512, md5, blake3)
    pub algorithm: String,
    /// The hash value
    pub hash: String,
    /// Which checksum file this came from
    pub source_file: String,
}

impl ChecksumResult {
    /// Format as "algorithm:hash" string for verification
    pub(crate) fn to_string_formatted(&self) -> String {
        format!("{}:{}", self.algorithm, self.hash)
    }
}

/// Where a [`ChecksumFetcher`] downloads checksum files from. The caller decides
/// which URL to request and which credentials to send, since a private repository
/// serves its release files only from an authenticated API endpoint.
pub(crate) trait ChecksumSource {
    async fn fetch_text(&self, file: &Asset) -> Result<String>;
}

/// Checksum file fetcher that finds and parses checksums from release assets
pub(crate) struct ChecksumFetcher<'a> {
    assets: &'a [Asset],
}

impl<'a> ChecksumFetcher<'a> {
    /// Create a new checksum fetcher with the given assets
    pub(crate) fn new(assets: &'a [Asset]) -> Self {
        Self { assets }
    }

    /// Find and fetch the checksum for a specific asset
    ///
    /// Each file [`AssetMatcher::checksum_files_for`] names is fetched and
    /// searched for the asset in turn, until one holds its checksum. `source`
    /// downloads each checksum file's text.
    ///
    /// Returns None if every checksum file was read and none mentions the
    /// asset. A file that could not be downloaded may be the one that holds
    /// its checksum, and a file that names the asset with a hash mise cannot
    /// read does hold it, so when no other file gives the checksum, the lookup
    /// fails instead of letting the asset install unverified.
    pub(crate) async fn fetch_checksum_for(
        &self,
        asset_name: &str,
        source: &impl ChecksumSource,
    ) -> Result<Option<ChecksumResult>> {
        let asset_names: Vec<String> = self.assets.iter().map(|a| a.name.clone()).collect();
        let mut unreadable: Vec<String> = Vec::new();
        // An md5 or sha1 hash is used only when no list gives a stronger one,
        // so a `.md5` file next to a `SHA256SUMS` does not decide the pin.
        let mut weak: Option<ChecksumResult> = None;
        for checksum_filename in AssetMatcher::new().checksum_files_for(asset_name, &asset_names) {
            let Some(checksum_asset) = self.assets.iter().find(|a| a.name == checksum_filename)
            else {
                continue;
            };
            let is_sidecar = is_checksum_file_of(&checksum_filename, asset_name, &asset_names);
            match self
                .fetch_and_parse_checksum(checksum_asset, asset_name, is_sidecar, source)
                .await
            {
                Ok(Some(result)) if is_weak_checksum_algorithm(&result.algorithm) => {
                    weak.get_or_insert(result);
                }
                Ok(Some(result)) => return Ok(Some(result)),
                Ok(None) => {}
                Err(e) => {
                    debug!("cannot use checksum file {}: {e:#}", checksum_asset.url);
                    unreadable.push(format!("{checksum_filename}: {e:#}"));
                }
            }
        }
        if weak.is_some() || unreadable.is_empty() {
            return Ok(weak);
        }
        // Its own type, not the download's error: a 404 from the checksum file
        // must not read as a missing release, which would move on to another
        // tag of the version.
        Err(UnverifiableAsset(format!(
            "cannot verify {asset_name}: the release publishes checksum files mise could not \
             download or read, and no other checksum file lists it:\n  {}\n\
             For a download error, check the network and the forge token, then retry. To \
             install anyway, pin the asset with the tool's `checksum` option.",
            unreadable.join("\n  ")
        ))
        .into())
    }

    /// Fetch a checksum file and parse it for the target asset
    async fn fetch_and_parse_checksum(
        &self,
        checksum_asset: &Asset,
        target_asset: &str,
        is_sidecar: bool,
        source: &impl ChecksumSource,
    ) -> Result<Option<ChecksumResult>> {
        let content = source.fetch_text(checksum_asset).await?;

        // Detect algorithm from filename
        let algorithm = detect_checksum_algorithm(&checksum_asset.name);

        parse_checksum_content(
            &content,
            target_asset,
            &algorithm,
            &checksum_asset.name,
            is_sidecar,
        )
    }
}

/// Detect the checksum algorithm from the filename
pub(crate) fn detect_checksum_algorithm(filename: &str) -> String {
    let lower = filename.to_lowercase();
    if lower.contains("sha512") || lower.ends_with(".sha512") || lower.ends_with(".sha512sum") {
        "sha512".to_string()
    } else if lower.contains("md5") || lower.ends_with(".md5") || lower.ends_with(".md5sum") {
        "md5".to_string()
    } else if lower.contains("blake3") || lower.ends_with(".b3") {
        "blake3".to_string()
    } else {
        // Default to sha256 (most common)
        "sha256".to_string()
    }
}

/// Whether `checksum_filename` is the checksum file of `asset_name` alone, as
/// opposed to a list for several assets: `tool.tar.gz.sha256`, or
/// `tool.sha256` when no other release file `assets` lists is named `tool`
/// before its archive suffix. When several are (`tool.tar.gz`, `tool.zip`),
/// `tool.sha256` is read as a list that has to name the file.
fn is_checksum_file_of(checksum_filename: &str, asset_name: &str, assets: &[String]) -> bool {
    let is_sidecar_of = |name: &str| {
        checksum_filename
            .strip_prefix(name)
            .is_some_and(|ext| CHECKSUM_EXTENSIONS.contains(&ext))
    };
    if is_sidecar_of(asset_name) {
        return true;
    }
    let stem = |name: &str| -> String {
        let suffix_len = extraction_suffix_len(name).unwrap_or(0);
        name[..name.len() - suffix_len].to_string()
    };
    let base_name = stem(asset_name);
    base_name != asset_name
        && is_sidecar_of(&base_name)
        && assets
            .iter()
            .all(|a| a == asset_name || stem(a) != base_name)
}

/// Parse checksum content and extract the hash for a specific file
///
/// Returns `Ok(None)` when the content does not mention `target_file`: a
/// release may list only some of its assets. A list that names the file but
/// gives no hash mise can use for it, or a checksum file of the asset alone
/// (`is_sidecar`) that holds no usable hash, is an error, so that a spelling
/// or algorithm mise does not read never turns the check off. A checksum file
/// of the asset alone whose lines name no file mise can match is read for its
/// one standalone hash ([`lone_hash`]) before that error.
fn parse_checksum_content(
    content: &str,
    target_file: &str,
    algorithm: &str,
    source_file: &str,
    is_sidecar: bool,
) -> Result<Option<ChecksumResult>> {
    let trimmed = content.trim();
    let found = |hash: &str, algorithm: &str| {
        Ok(Some(ChecksumResult {
            algorithm: algorithm.to_string(),
            hash: hash.to_string(),
            source_file: source_file.to_string(),
        }))
    };
    // The text comes from the network and can be large, so it is read line by
    // line and only what can become the answer is kept: no per-line or
    // per-word copies.
    let mut parsed_lines = 0usize;
    let mut first_name = "";
    let mut exact = Mentions::default();
    let mut by_path = Mentions::default();
    for line in trimmed.lines().filter_map(parse_checksum_line) {
        parsed_lines += 1;
        if parsed_lines == 1 {
            first_name = line.name;
        }
        let line_algorithm = match line.algorithm {
            LineAlgorithm::Unstated => Some(algorithm_by_length(line.hash, algorithm)),
            LineAlgorithm::Stated(stated) => Some(stated),
            LineAlgorithm::Unknown => None,
        };
        // An exact name wins. A list written from another directory names the
        // file by path ("./file", "dist/file", "C:\my dir\file"); release
        // assets have no directories, so the last component is the asset name.
        if line.name == target_file {
            exact.add(line.hash, line_algorithm);
        } else if line
            .name
            .rsplit_once(['/', '\\'])
            .is_some_and(|(_, name)| name == target_file)
        {
            by_path.add(line.hash, line_algorithm);
        }
    }

    if parsed_lines == 0 {
        // A checksum file of one asset holding only the hash ("<hash>")
        if let Some(first_word) = trimmed.split_whitespace().next() {
            let algorithm = algorithm_by_length(first_word, algorithm);
            if is_valid_hash(first_word, algorithm) {
                return found(first_word, algorithm);
            }
        }
        if is_sidecar {
            if let Some((hash, algorithm)) = lone_hash(trimmed, algorithm) {
                return found(&hash, algorithm);
            }
            bail!("holds no checksum mise can read");
        }
        return Ok(None);
    }

    // `sha256sum < file` names the file "-". Alone in a checksum file that is
    // a bare hash, taken as the target's like the case above.
    if parsed_lines == 1 && first_name == "-" {
        let mut stdin = Mentions::default();
        let line = trimmed.lines().find_map(parse_checksum_line);
        if let Some(line) = line {
            stdin.add(line.hash, Some(algorithm_by_length(line.hash, algorithm)));
        }
        exact = stdin;
    }
    let mentions = if exact.mentioned { exact } else { by_path };
    if !mentions.mentioned {
        if is_sidecar {
            if let Some((hash, algorithm)) = lone_hash(trimmed, algorithm) {
                return found(&hash, algorithm);
            }
            bail!("does not list {target_file}");
        }
        return Ok(None);
    }

    // A list can hold a line per algorithm for each file (`rhash --bsd`): md5
    // or sha1 only when there is no other, and among the rest the one the
    // checksum file's name suggests.
    let Some(&(chosen, hash, conflict)) = mentions
        .usable
        .iter()
        .min_by_key(|(algo, ..)| (is_weak_checksum_algorithm(algo), *algo != algorithm))
    else {
        bail!("lists {target_file}, but with no sha256, sha512, blake3, sha1 or md5 hash");
    };
    // Entries of that name that disagree on the hash (`linux/tool`,
    // `darwin/tool`) name different files; mise does not guess between them.
    if conflict {
        bail!("lists {target_file} more than once with different hashes");
    }
    found(hash, chosen)
}

/// The entries of a checksum list that name one file
#[derive(Default)]
struct Mentions<'a> {
    /// Whether any line names the file, usable or not
    mentioned: bool,
    /// One `(algorithm, hash, conflict)` per algorithm with a usable hash:
    /// the first hash seen, and whether another line gave a different one
    usable: Vec<(&'a str, &'a str, bool)>,
}

impl<'a> Mentions<'a> {
    fn add(&mut self, hash: &'a str, algorithm: Option<&'a str>) {
        self.mentioned = true;
        let Some(algorithm) = algorithm.filter(|algorithm| is_valid_hash(hash, algorithm)) else {
            return;
        };
        match self.usable.iter_mut().find(|(algo, ..)| *algo == algorithm) {
            Some((_, first, conflict)) => *conflict |= !first.eq_ignore_ascii_case(hash),
            None => self.usable.push((algorithm, hash, false)),
        }
    }
}

/// Which algorithm one line of a checksum list says its hash is
enum LineAlgorithm {
    /// `<hash>  <file>`: the line does not say
    Unstated,
    /// `SHA256 (<file>) = <hash>`
    Stated(&'static str),
    /// `<TAG> (<file>) = <hash>` with a tag mise does not verify
    Unknown,
}

/// One line of a checksum list
struct ChecksumLine<'a> {
    name: &'a str,
    hash: &'a str,
    algorithm: LineAlgorithm,
}

/// Split one line of a checksum list into the file it names, its hash and,
/// if the line states one, the algorithm. Understands the coreutils format
/// (`<hash>  <file>`, `<hash> *<file>`) and the BSD one written by
/// `sha256sum --tag`, BSD `sha256`, `rhash --bsd` and `openssl dgst`
/// (`SHA256 (<file>) = <hash>`, `SHA2-256(<file>)= <hash>`).
fn parse_checksum_line(line: &str) -> Option<ChecksumLine<'_>> {
    if let Some((tagged, hash)) = line.rsplit_once('=')
        && let Some((tag, name)) = tagged
            .trim_end()
            .strip_suffix(')')
            .and_then(|tagged| tagged.split_once('('))
        && !tag.trim().is_empty()
        && !tag.trim().contains(char::is_whitespace)
    {
        const TAGS: [(&str, &str); 7] = [
            ("sha256", "sha256"),
            ("sha2-256", "sha256"),
            ("sha512", "sha512"),
            ("sha2-512", "sha512"),
            ("sha1", "sha1"),
            ("md5", "md5"),
            ("blake3", "blake3"),
        ];
        let tag = tag.trim();
        let algorithm = TAGS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(tag))
            .map_or(LineAlgorithm::Unknown, |(_, algorithm)| {
                LineAlgorithm::Stated(algorithm)
            });
        return Some(ChecksumLine {
            name,
            hash: hash.trim(),
            algorithm,
        });
    }

    // The file name is the rest of the line after the hash and the
    // whitespace and binary-mode marker (`*`) that follow it, so a name or a
    // directory with spaces in it is read whole. The separator is not counted
    // to the byte (one space, two, a tab), and spaces around the line are
    // dropped: a release asset's name never starts or ends with a space or
    // `*`. A rest that starts with `:` after a key that is not a hex digest
    // is the value of a `Key : value` line, such as PowerShell `Format-List`
    // output, and names no file; after a digest it is a path that starts with
    // `:`.
    let (hash, name) = line.trim().split_once(char::is_whitespace)?;
    let name = name.trim_start();
    let name = name.strip_prefix('*').unwrap_or(name);
    if name.is_empty() || (name.starts_with(':') && !hash.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    Some(ChecksumLine {
        name,
        hash,
        algorithm: LineAlgorithm::Unstated,
    })
}

/// The one hash a checksum file of a single asset holds when its lines are in
/// no list format, such as `certutil -hashfile` or PowerShell `Get-FileHash`
/// output: the only distinct run of hex digits in `text` whose length is a
/// digest's. A run counts only when whitespace, the start or end of the text,
/// or one of `:`, `=`, `"`, `'` and `,` surrounds it, so a hex-looking piece
/// of a file name or path (`tool-<hex>.zip`, `C:\<hex>\`) never counts. None
/// when there is no such run, or more than one distinct one. The hash is
/// returned in lower case.
fn lone_hash<'a>(text: &str, guess: &'a str) -> Option<(String, &'a str)> {
    let separates = |c: Option<char>| {
        c.is_none_or(|c| c.is_whitespace() || matches!(c, ':' | '=' | '"' | '\'' | ','))
    };
    let mut lone: Option<&str> = None;
    let mut offset = 0;
    while let Some(found) = text[offset..].find(|c: char| c.is_ascii_hexdigit()) {
        let start = offset + found;
        // Hex digits are ASCII, so every run starts and ends on a char boundary.
        let end = text[start..]
            .find(|c: char| !c.is_ascii_hexdigit())
            .map_or(text.len(), |len| start + len);
        let run = &text[start..end];
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if matches!(run.len(), 32 | 40 | 64 | 128) && separates(before) && separates(after) {
            match lone {
                Some(seen) if !seen.eq_ignore_ascii_case(run) => return None,
                _ => lone = Some(run),
            }
        }
        offset = end;
    }
    let hash = lone?.to_ascii_lowercase();
    let algorithm = algorithm_by_length(&hash, guess);
    is_valid_hash(&hash, algorithm).then_some((hash, algorithm))
}

/// The guessed algorithm if the digest fits it, else the one its length names
fn algorithm_by_length<'a>(hash: &str, guess: &'a str) -> &'a str {
    [guess, "sha256", "sha512", "sha1", "md5"]
        .into_iter()
        .find(|algorithm| is_valid_hash(hash, algorithm))
        .unwrap_or(guess)
}

/// Check if a string looks like a valid hash for the given algorithm
fn is_valid_hash(s: &str, algorithm: &str) -> bool {
    let expected_len = match algorithm {
        "sha256" => 64,
        "sha512" => 128,
        "sha1" => 40,
        "md5" => 32,
        "blake3" => 64,
        _ => return s.len() >= 32, // At least 128 bits
    };
    s.len() == expected_len && s.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_asset_picker_riscv64_not_shadowed_by_s390x() {
        // Regression: uv/prek ship riscv64gc, s390x, and powerpc64 linux assets.
        // s390x/powerpc64 match no arch regex, so before riscv64 was known they tied
        // with the riscv asset at the same score and the shortest-name tiebreak
        // picked the s390x asset on a riscv64 host. riscv64 must win on riscv64 host.
        let assets = vec![
            "uv-aarch64-unknown-linux-gnu.tar.gz".to_string(),
            "uv-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "uv-s390x-unknown-linux-gnu.tar.gz".to_string(),
            "uv-powerpc64-unknown-linux-gnu.tar.gz".to_string(),
            "uv-powerpc64le-unknown-linux-gnu.tar.gz".to_string(),
            "uv-riscv64gc-unknown-linux-gnu.tar.gz".to_string(),
            "uv-riscv64gc-unknown-linux-musl.tar.gz".to_string(),
        ];
        let picked = AssetPicker::with_libc("linux".to_string(), "riscv64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "uv-riscv64gc-unknown-linux-gnu.tar.gz");
    }

    fn test_assets() -> Vec<String> {
        vec![
            "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
            "tool-1.0.0-linux-aarch64.tar.gz".to_string(),
            "tool-1.0.0-darwin-x86_64.tar.gz".to_string(),
            "tool-1.0.0-darwin-arm64.tar.gz".to_string(),
            "tool-1.0.0-windows-x86_64.zip".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz.sha256".to_string(),
            "checksums.txt".to_string(),
        ]
    }

    #[test]
    fn test_find_checksum() {
        let matcher = AssetMatcher::new();
        let checksum = matcher.checksum_files_for("tool-1.0.0-linux-x86_64.tar.gz", &test_assets());
        assert_eq!(
            checksum,
            ["tool-1.0.0-linux-x86_64.tar.gz.sha256", "checksums.txt"]
        );
    }

    #[test]
    fn test_find_checksum_global() {
        let matcher = AssetMatcher::new();
        let assets = vec!["tool-1.0.0.tar.gz".to_string(), "checksums.txt".to_string()];
        let checksum = matcher.checksum_files_for("tool-1.0.0.tar.gz", &assets);
        assert_eq!(checksum, ["checksums.txt"]);
    }

    #[test]
    fn test_checksum_files_list_every_list_and_skip_signatures() {
        let assets = [
            "tool-linux.tar.gz",
            "checksums.txt.sig",
            "checksums-darwin.txt",
            "checksums-linux.txt",
            "SHASUMS.txt.asc",
            "SHASUMS.txt",
            "checksums.txt.pem",
            "SHASUMS256.txt.gpg",
            "checksums.txt.p7s",
        ]
        .map(String::from);
        assert_eq!(
            AssetMatcher::new().checksum_files_for("tool-linux.tar.gz", &assets),
            ["SHASUMS.txt", "checksums-darwin.txt", "checksums-linux.txt"]
        );
    }

    #[test]
    fn test_archives_named_like_a_checksum_list_are_not_read_as_one() {
        let assets = [
            "checksum-tool-linux.tar.gz",
            "checksum-tool-darwin.zip",
            "checksum-tool-windows.exe",
            "checksum-tool-linux.tar.gz.sha256",
            "checksum-tool_1.0_checksums",
        ]
        .map(String::from);
        assert_eq!(
            AssetMatcher::new().checksum_files_for("checksum-tool-linux.tar.gz", &assets),
            [
                "checksum-tool-linux.tar.gz.sha256",
                "checksum-tool_1.0_checksums"
            ]
        );
    }

    #[test]
    fn test_find_stem_checksum_for_shorthand_archives() {
        let matcher = AssetMatcher::new();
        for suffix in ["tar.zst", "txz", "tzst", "tbz2", "tbz", "TXZ"] {
            let asset = format!("tool.{suffix}");
            let assets = vec![asset.clone(), "tool.sha256".to_string()];
            assert_eq!(
                matcher.checksum_files_for(&asset, &assets),
                ["tool.sha256"],
                "failed to match checksum for {asset}"
            );
        }
    }

    // ========== Checksum Helper Tests ==========

    #[test]
    fn test_detect_checksum_algorithm() {
        assert_eq!(detect_checksum_algorithm("SHA256SUMS"), "sha256");
        assert_eq!(detect_checksum_algorithm("file.sha256"), "sha256");
        assert_eq!(detect_checksum_algorithm("sha256sums.txt"), "sha256");
        assert_eq!(detect_checksum_algorithm("SHA512SUMS"), "sha512");
        assert_eq!(detect_checksum_algorithm("file.sha512"), "sha512");
        assert_eq!(detect_checksum_algorithm("file.md5"), "md5");
        assert_eq!(detect_checksum_algorithm("MD5SUMS"), "md5");
        assert_eq!(detect_checksum_algorithm("checksums.b3"), "blake3");
        assert_eq!(detect_checksum_algorithm("checksums.txt"), "sha256"); // default
    }

    #[test]
    fn test_is_valid_hash() {
        // SHA256 (64 chars)
        assert!(is_valid_hash(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "sha256"
        ));
        assert!(!is_valid_hash("e3b0c44298fc1c149afbf4c8996fb924", "sha256")); // too short

        // SHA512 (128 chars)
        assert!(is_valid_hash(
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
            "sha512"
        ));

        // MD5 (32 chars)
        assert!(is_valid_hash("d41d8cd98f00b204e9800998ecf8427e", "md5"));
        assert!(!is_valid_hash("d41d8cd98f00b204", "md5")); // too short

        // Invalid characters
        assert!(!is_valid_hash(
            "g3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "sha256"
        ));
    }

    #[test]
    fn test_parse_checksum_content_shasums_format() {
        let content = r#"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  tool-1.0.0-linux-x64.tar.gz
abc123def456abc123def456abc123def456abc123def456abc123def456abcd  tool-1.0.0-darwin-arm64.tar.gz"#;

        let result = parse_checksum_content(
            content,
            "tool-1.0.0-linux-x64.tar.gz",
            "sha256",
            "SHA256SUMS",
            false,
        )
        .unwrap();

        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.algorithm, "sha256");
        assert_eq!(
            r.hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(r.source_file, "SHA256SUMS");
    }

    #[test]
    fn test_parse_checksum_content_single_file() {
        let content = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        let result = parse_checksum_content(
            content,
            "tool-1.0.0-linux-x64.tar.gz",
            "sha256",
            "tool-1.0.0-linux-x64.tar.gz.sha256",
            true,
        )
        .unwrap();

        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.algorithm, "sha256");
        assert_eq!(
            r.hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn test_parse_checksum_content_with_filename_suffix() {
        // Checksum file with format: "<hash>  filename" should match the filename
        let content =
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  tool.tar.gz";

        // Should return the hash when target matches the filename
        let result =
            parse_checksum_content(content, "tool.tar.gz", "sha256", "tool.sha256", false).unwrap();
        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(
            r.hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        // Should return None when target doesn't match the filename
        let result =
            parse_checksum_content(content, "other-file.tar.gz", "sha256", "tool.sha256", false)
                .unwrap();
        assert!(
            result.is_none(),
            "Should not return hash for wrong target file"
        );
    }

    #[test]
    fn test_checksum_result_format() {
        let result = ChecksumResult {
            algorithm: "sha256".to_string(),
            hash: "abc123".to_string(),
            source_file: "checksums.txt".to_string(),
        };

        assert_eq!(result.to_string_formatted(), "sha256:abc123");
    }

    #[test]
    fn test_asset_creation() {
        let asset = Asset::new("file.tar.gz", "https://example.com/file.tar.gz");
        assert_eq!(asset.name, "file.tar.gz");
        assert_eq!(asset.url, "https://example.com/file.tar.gz");
    }

    // ========== Platform Detection Tests ==========

    #[test]
    fn test_asset_picker_functionality() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
            "tool-1.0.0-darwin-x86_64.tar.gz".to_string(),
            "tool-1.0.0-windows-x86_64.zip".to_string(),
        ];

        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "tool-1.0.0-linux-x86_64.tar.gz");
    }

    #[test]
    fn test_asset_picker_functionality_mixed() {
        // mixed archive/binary formats like in babs/multiping
        let assets = vec![
            "tool-1.0.0-linux-x86_64.xz".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
            "tool-1.0.0-darwin-x86_64.xz".to_string(),
            "tool-1.0.0-darwin-aarch64.xz".to_string(),
            "tool-1.0.0-mingw-w64-x86_64.zip".to_string(),
        ];

        let picked = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-linux-x86_64.tar.gz");

        let picked = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-darwin-aarch64.xz");

        let picked = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-mingw-w64-x86_64.zip");
    }

    #[test]
    fn test_asset_picker_tool_name_with_distro_alias() {
        // Regression for #10208: a tool whose name contains a Linux distro alias
        // (e.g. "go-arch-lint" -> "arch") must not have every asset classified as
        // Linux. The tool name is stripped before platform detection, so the alias
        // in the name does not shadow each asset's real OS token.
        let assets = vec![
            "go-arch-lint_1.15.0_darwin_amd64.tar.gz".to_string(),
            "go-arch-lint_1.15.0_darwin_arm64.tar.gz".to_string(),
            "go-arch-lint_1.15.0_linux_amd64.tar.gz".to_string(),
            "go-arch-lint_1.15.0_linux_arm64.tar.gz".to_string(),
            "go-arch-lint_1.15.0_windows_amd64.zip".to_string(),
        ];

        let picked = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_preferred_name("go-arch-lint")
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "go-arch-lint_1.15.0_darwin_arm64.tar.gz");

        let picked = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("go-arch-lint")
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "go-arch-lint_1.15.0_windows_amd64.zip");

        let picked = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("go-arch-lint")
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "go-arch-lint_1.15.0_linux_amd64.tar.gz");
    }

    #[test]
    fn test_asset_picker_tool_name_with_os_token_keeps_distro_asset() {
        // Reverse guard: a tool whose name contains an OS token (e.g. "win" in
        // "win-tool") must not cause its Linux distro-alias asset to be detected as
        // that OS. Stripping the tool name before platform detection avoids moving
        // the #10208 problem onto another name/alias combination.
        let assets = vec![
            "win-tool-ubuntu-x64.tar.gz".to_string(),
            "win-tool-macos-x64.tar.gz".to_string(),
            "win-tool-windows-x64.zip".to_string(),
        ];

        let picked = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("win-tool")
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "win-tool-ubuntu-x64.tar.gz");

        let picked = AssetPicker::with_libc("macos".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("win-tool")
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "win-tool-macos-x64.tar.gz");

        // Complete the round-trip: the Windows target still resolves its asset.
        let picked = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("win-tool")
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "win-tool-windows-x64.zip");
    }

    #[test]
    fn test_platform_part_only_strips_at_token_boundary() {
        // A tool name that is a prefix of an OS token (e.g. "win" inside "windows")
        // must NOT be stripped mid-token, or the OS evidence is lost. With the
        // boundary guard the full token is kept and the OS still scores as a match
        // (without it, "windows-x64.zip" would be cut to "dows-x64.zip" -> OS 0).
        let picker = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("win");
        assert_eq!(picker.score_os_match("windows-x64.zip"), 100);

        // The boundary cases that should still strip: separators, a version digit,
        // and end-of-string.
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("tool");
        assert_eq!(
            picker.platform_part("tool-linux-x64.tar.gz"),
            "-linux-x64.tar.gz"
        );
        assert_eq!(
            picker.platform_part("tool_linux_x64.tar.gz"),
            "_linux_x64.tar.gz"
        );
        assert_eq!(picker.platform_part("tool.linux.x64"), ".linux.x64");
        assert_eq!(picker.platform_part("tool1.2.3-linux"), "1.2.3-linux");
        assert_eq!(picker.platform_part("tool"), "");
        // No boundary -> not stripped.
        assert_eq!(
            picker.platform_part("toolkit-linux-x64"),
            "toolkit-linux-x64"
        );
    }

    #[test]
    fn test_asset_picker_functionality_rust_triplets_with_android() {
        // rust triplet platforms contain linux as segment in filname for Android binaries
        let assets = vec![
            "tool-1.0.0-aarch64-apple-darwin.zip".to_string(),
            "tool-1.0.0-aarch64-linux-android.zip".to_string(),
            "tool-1.0.0-aarch64-pc-windows-gnu.zip".to_string(),
            "tool-1.0.0-aarch64-pc-windows-msvc.zip".to_string(),
            "tool-1.0.0-aarch64-unknown-linux-gnu.zip".to_string(),
            "tool-1.0.0-aarch64-unknown-linux-musl.zip".to_string(),
        ];

        let picked = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-aarch64-unknown-linux-gnu.zip");

        let picked = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-aarch64-apple-darwin.zip");

        let picked = AssetPicker::with_libc("windows".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-aarch64-pc-windows-msvc.zip");

        let picked = AssetPicker::with_libc("android".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-aarch64-linux-android.zip");
    }

    #[test]
    fn test_asset_picker_functionality_goreleaser_with_android() {
        let assets = vec![
            "tool-1.0.0-android-arm64".to_string(),
            "tool-1.0.0-linux-amd64".to_string(),
            "tool-1.0.0-linux-arm64".to_string(),
            "tool-1.0.0-osx-amd64".to_string(),
            "tool-1.0.0-osx-arm64".to_string(),
            "tool-1.0.0-windows-amd64.exe".to_string(),
            "tool-1.0.0-windows-arm64.exe".to_string(),
        ];

        let picked = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-linux-arm64");

        let picked = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-osx-arm64");

        let picked = AssetPicker::with_libc("windows".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-windows-arm64.exe");

        let picked = AssetPicker::with_libc("android".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-android-arm64");
    }

    #[test]
    fn test_asset_picker_functionality_android_fallback_to_linux_musl() {
        // rust triplet platforms contain linux as segment in filname for Android binaries
        let assets = vec![
            "tool-1.0.0-aarch64-apple-darwin.zip".to_string(),
            "tool-1.0.0-aarch64-pc-windows-gnu.zip".to_string(),
            "tool-1.0.0-aarch64-pc-windows-msvc.zip".to_string(),
            "tool-1.0.0-aarch64-unknown-linux-gnu.zip".to_string(),
            "tool-1.0.0-aarch64-unknown-linux-musl.zip".to_string(),
        ];
        let picked = AssetPicker::with_libc("android".to_string(), "aarch64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "tool-1.0.0-aarch64-unknown-linux-musl.zip");
    }

    #[test]
    fn test_asset_scoring() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);

        let score_linux = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz");
        let score_windows = picker.score_asset("tool-1.0.0-windows-x86_64.zip");
        let score_linux_arm = picker.score_asset("tool-1.0.0-linux-arm64.tar.gz");
        let score_android = picker.score_asset("tool-1.0.0-x86_64-linux-android.tar.gz");

        assert!(
            score_linux > score_windows,
            "Linux should score higher than Windows"
        );
        assert!(
            score_linux > score_linux_arm,
            "x86_64 should score higher than arm64"
        );
        assert!(
            score_linux > score_android,
            "Linux should score higher than Android"
        );
        // Architecture mismatch should result in negative score
        assert!(
            score_linux_arm < 0,
            "Architecture mismatch should be negative, got {}",
            score_linux_arm
        );
        // Platform mismatch should result in negative score
        assert!(
            score_android < 0,
            "Platform mismatch should be negative, got {}",
            score_android
        );
    }

    #[test]
    fn test_archive_preference() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-x86_64".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
        ];

        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "tool-1.0.0-linux-x86_64.tar.gz");
    }

    #[test]
    fn test_archive_format_preference_order() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let tar_zst = "tool-1.0.0-linux-x86_64.tar.zst";
        let tar_xz = "tool-1.0.0-linux-x86_64.tar.xz";
        let tar_gz = "tool-1.0.0-linux-x86_64.tar.gz";

        let picked = picker
            .pick_best_asset(&[tar_gz.to_string(), tar_xz.to_string(), tar_zst.to_string()])
            .unwrap();
        assert_eq!(picked, tar_zst);

        let picked = picker
            .pick_best_asset(&[tar_gz.to_string(), tar_xz.to_string()])
            .unwrap();
        assert_eq!(picked, tar_xz);

        let tzst = "tool-1.0.0-linux-x86_64.tzst";
        let txz = "tool-1.0.0-linux-x86_64.txz";
        let tgz = "tool-1.0.0-linux-x86_64.tgz";
        let picked = picker
            .pick_best_asset(&[tgz.to_string(), txz.to_string(), tzst.to_string()])
            .unwrap();
        assert_eq!(picked, tzst);
        let picked = picker
            .pick_best_asset(&[tgz.to_string(), txz.to_string()])
            .unwrap();
        assert_eq!(picked, txz);
    }

    #[test]
    fn test_shorthand_txz_preferred_over_tgz_with_preferred_name() {
        // #12156 changed both txz stem handling and xz format scoring. Preserve
        // coverage for their combined effect with the Elide-style names that
        // originally exposed the issue.
        let assets = vec![
            "elide.linux-amd64.tgz".to_string(),
            "elide.linux-amd64.txz".to_string(),
            "elide.linux-amd64.zip".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("elide");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "elide.linux-amd64.txz");
    }

    #[test]
    fn test_tbz2_receives_preferred_name_bonus() {
        let assets = vec![
            "other.linux-amd64.tar.zst".to_string(),
            "elide.linux-amd64.tbz2".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("elide");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "elide.linux-amd64.tbz2");
    }

    #[test]
    fn test_asset_name_stem_strips_shorthand_archive_suffixes() {
        let stem = "tool-1.0.0-linux-x86_64";
        for suffix in [
            "tar.gz", "tgz", "gz", "tar.xz", "txz", "xz", "tar.bz2", "tbz2", "tbz", "bz2",
            "tar.zst", "tzst", "zst", "tar", "zip",
        ] {
            assert_eq!(
                asset_name_stem(&format!("{stem}.{suffix}")),
                stem,
                "failed to strip .{suffix}"
            );
        }
        assert_eq!(
            asset_name_stem("elide.linux-amd64.txz"),
            "elide.linux-amd64"
        );

        for suffix in ["rar", "tbr", "tlz4", "tsz", "vsix"] {
            let asset = format!("{stem}.{suffix}");
            assert_eq!(asset_name_stem(&asset), asset);
        }
    }

    #[test]
    fn test_platform_detection_from_url() {
        // Test Node.js URL
        let url = "https://nodejs.org/dist/v22.17.1/node-v22.17.1-darwin-arm64.tar.gz";
        let platform = detect_platform_from_url(url).unwrap();
        assert_eq!(platform.os, AssetOs::Macos);
        assert_eq!(platform.arch, AssetArch::Arm64);
        assert_eq!(platform.to_platform_string(), "macos-arm64");

        // Test Linux x64 URL
        let url = "https://github.com/BurntSushi/ripgrep/releases/download/14.0.3/ripgrep-14.0.3-x86_64-unknown-linux-musl.tar.gz";
        let platform = detect_platform_from_url(url).unwrap();
        assert_eq!(platform.os, AssetOs::Linux);
        assert_eq!(platform.arch, AssetArch::X64);
        assert_eq!(platform.libc, Some(AssetLibc::Musl));
        assert_eq!(platform.to_platform_string(), "linux-x64");

        // Test Windows URL
        let url =
            "https://github.com/cli/cli/releases/download/v2.96.0/gh_2.96.0_windows_amd64.zip";
        let platform = detect_platform_from_url(url).unwrap();
        assert_eq!(platform.os, AssetOs::Windows);
        assert_eq!(platform.arch, AssetArch::X64);
        assert_eq!(platform.to_platform_string(), "windows-x64");

        // Test Android URL
        //
        let url = "https://github.com/ajeetdsouza/zoxide/releases/download/v0.9.9/zoxide-0.9.9-aarch64-linux-android.tar.gz";
        let platform = detect_platform_from_url(url).unwrap();
        assert_eq!(platform.os, AssetOs::Android);
        assert_eq!(platform.arch, AssetArch::Arm64);
        assert_eq!(platform.to_platform_string(), "android-arm64");

        // Test URL without platform info
        let url = "https://example.com/generic-tool.tar.gz";
        let platform = detect_platform_from_url(url);
        assert!(platform.is_none());
    }

    #[test]
    fn test_platform_string_conversion() {
        let platform = DetectedPlatform {
            os: AssetOs::Linux,
            arch: AssetArch::X64,
            libc: Some(AssetLibc::Gnu),
        };
        assert_eq!(platform.to_platform_string(), "linux-x64");

        let platform = DetectedPlatform {
            os: AssetOs::Macos,
            arch: AssetArch::Arm64,
            libc: None,
        };
        assert_eq!(platform.to_platform_string(), "macos-arm64");

        let platform = DetectedPlatform {
            os: AssetOs::Windows,
            arch: AssetArch::X86,
            libc: None,
        };
        assert_eq!(platform.to_platform_string(), "windows-x86");

        let platform = DetectedPlatform {
            os: AssetOs::Android,
            arch: AssetArch::Arm64,
            libc: None,
        };
        assert_eq!(platform.to_platform_string(), "android-arm64");
    }

    #[test]
    fn test_windows_msvc_preference() {
        let qsv_assets = vec![
            "qsv-8.1.1-x86_64-pc-windows-gnu.zip".to_string(),
            "qsv-8.1.1-x86_64-pc-windows-msvc.zip".to_string(),
        ];

        let picker = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None);
        let picked = picker.pick_best_asset(&qsv_assets).unwrap();
        assert_eq!(picked, "qsv-8.1.1-x86_64-pc-windows-msvc.zip");
    }

    #[test]
    fn test_shortest_name_tiebreak_picks_canonical_binary() {
        // Repos like agent-sh/agnix ship multiple binaries per platform
        // (agnix, agnix-lsp, agnix-mcp). All score identically — the tiebreak
        // should prefer the shortest name, which is the canonical tool.
        // See: https://github.com/jdx/mise/discussions/9358
        let assets = vec![
            "agnix-lsp-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "agnix-mcp-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "agnix-x86_64-unknown-linux-gnu.tar.gz".to_string(),
        ];

        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "agnix-x86_64-unknown-linux-gnu.tar.gz");

        // Should be order-independent: shuffle and confirm the same winner.
        let assets_reordered = vec![
            "agnix-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "agnix-lsp-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "agnix-mcp-x86_64-unknown-linux-gnu.tar.gz".to_string(),
        ];
        let picked = picker.pick_best_asset(&assets_reordered).unwrap();
        assert_eq!(picked, "agnix-x86_64-unknown-linux-gnu.tar.gz");
    }

    #[test]
    fn test_shortest_name_tiebreak_picks_plain_bun() {
        // bun ships baseline/profile variants alongside the canonical build.
        // All tar.gz, all matching platform — shortest should win.
        let assets = vec![
            "bun-linux-x64-baseline-profile.zip".to_string(),
            "bun-linux-x64-baseline.zip".to_string(),
            "bun-linux-x64-profile.zip".to_string(),
            "bun-linux-x64.zip".to_string(),
        ];

        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "bun-linux-x64.zip");
    }

    #[test]
    fn test_preferred_name_picks_primary_binary_over_related_archive() {
        // opengrep ships both a primary CLI binary and an opengrep-core archive
        // for the same platform. Prefer the asset whose platform-stripped name
        // matches the repo/tool name.
        let assets = vec![
            "opengrep-core_osx_aarch64.tar.gz".to_string(),
            "opengrep_osx_arm64".to_string(),
        ];

        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_preferred_name("opengrep");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "opengrep_osx_arm64");
    }

    /// Multi-binary release set used by the `matching` tests below.
    ///
    /// `oxc-project/oxc` ships both `oxlint` and `oxfmt` as separate per-platform
    /// assets in a single release. Neither is named after the repo (`oxc`).
    fn oxc_assets() -> Vec<String> {
        vec![
            "oxlint-aarch64-apple-darwin.tar.gz".to_string(),
            "oxfmt-aarch64-apple-darwin.tar.gz".to_string(),
            "oxlint-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "oxfmt-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "oxlint-i686-pc-windows-msvc.zip".to_string(),
            "oxfmt-i686-pc-windows-msvc.zip".to_string(),
        ]
    }

    #[test]
    fn test_multi_binary_release_without_matching_is_ambiguous() {
        // Demonstrates the gap that `matching` closes, using ONLY existing APIs
        // (runs against current `main` with no new production code), and guards
        // the unchanged no-matching path — `matching` must stay purely additive.
        //
        // `oxc-project/oxc` ships `oxlint` and `oxfmt` as separate per-platform
        // assets. Neither is named after the repo, so no existing signal can
        // portably select `oxlint`:
        let assets = vec![
            "oxlint-aarch64-apple-darwin.tar.gz".to_string(),
            "oxfmt-aarch64-apple-darwin.tar.gz".to_string(),
        ];

        // 1. Plain autodetection falls back to the #9358 shortest-name tiebreak
        //    and picks `oxfmt` (5 chars) over `oxlint` (6) — the wrong binary.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None);
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxfmt-aarch64-apple-darwin.tar.gz"
        );

        // 2. The #10008 repo-name preference can't rescue it either: the github
        //    backend passes preferred_name = the repo's last path segment
        //    (`oxc`), but neither asset starts with `oxc`, so there is no boost
        //    and `oxfmt` still wins. This is exactly the missing signal that
        //    `matching` supplies (see the `matching` tests below).
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_preferred_name("oxc");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxfmt-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn test_matching_narrows_multi_binary_release_to_named_binary() {
        // `matching=oxlint` supplies the signal autodetection lacks, while
        // keeping platform autodetection (ubi's `matching`, ported to github).
        let assets = oxc_assets();

        // macOS arm64 -> the darwin oxlint asset.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxlint-aarch64-apple-darwin.tar.gz"
        );

        // The SAME config is portable: linux x64 -> the linux oxlint asset.
        // (`asset_pattern` can't do this — it discards platform autodetection.)
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxlint-x86_64-unknown-linux-gnu.tar.gz"
        );
    }

    #[test]
    fn test_matching_selects_the_other_binary_from_the_same_release() {
        // Complements the oxlint test above: the SAME oxc release also ships
        // oxfmt, and `matching=oxfmt` selects it independently. This is what lets
        // a `tool_alias` config install both oxlint and oxfmt from one repo, each
        // picked portably (see e2e/backend/test_github_tool_alias_matching).
        let assets = oxc_assets();

        // macOS arm64 -> the darwin oxfmt asset.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxfmt");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxfmt-aarch64-apple-darwin.tar.gz"
        );

        // Portable across platforms: linux x64 -> the linux oxfmt asset.
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("oxfmt");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxfmt-x86_64-unknown-linux-gnu.tar.gz"
        );
    }

    #[test]
    fn test_matching_regex_narrows_multi_binary_release() {
        let assets = oxc_assets();
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching_regex("^oxlint-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxlint-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn test_matching_still_respects_platform_autodetection() {
        // `matching` NARROWS — it does not override platform autodetection the
        // way `asset_pattern` does. With `matching=oxlint` on a macOS target but
        // only a *windows* oxlint asset surviving the filter, the result is
        // None (no asset for this OS/arch) — NOT the wrong-OS asset.
        let assets = vec![
            "oxlint-i686-pc-windows-msvc.zip".to_string(),
            "oxfmt-aarch64-apple-darwin.tar.gz".to_string(),
        ];
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    #[test]
    fn test_matching_filtering_out_all_assets_returns_none() {
        // If `matching` excludes every asset there is nothing to install;
        // callers turn this None into an error naming the matching filter.
        let assets = vec!["oxfmt-aarch64-apple-darwin.tar.gz".to_string()];
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    #[test]
    fn test_asset_matcher_with_matching_threads_through_to_picker() {
        // Covers the high-level builder path the github backend actually uses:
        // AssetMatcher::new().for_target(..).with_matching(..).pick_from(..).
        use crate::platform::Platform;

        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let assets = oxc_assets();

        // matching threads through AssetMatcher -> AssetPicker; the linux oxlint
        // asset is chosen (autodetection still picks the OS/arch).
        let picked = AssetMatcher::new()
            .for_target(&target)
            .with_matching("oxlint")
            .pick_from(&assets)
            .unwrap()
            .name;
        assert_eq!(picked, "oxlint-x86_64-unknown-linux-gnu.tar.gz");

        // Empty matching is a no-op (the github backend passes
        // opts.matching().unwrap_or_default(), so an unset option arrives here
        // as ""); the same set is ambiguous and the shortest-name tiebreak picks
        // oxfmt, proving the no-matching path is unchanged.
        let picked = AssetMatcher::new()
            .for_target(&target)
            .with_matching("")
            .pick_from(&assets)
            .unwrap()
            .name;
        assert_eq!(picked, "oxfmt-x86_64-unknown-linux-gnu.tar.gz");
    }

    #[test]
    fn test_asset_matcher_empty_matching_regex_is_noop() {
        // Twin of the empty-`matching` no-op above, for `matching_regex`. The
        // github backend passes opts.matching_regex().unwrap_or_default(), so an
        // unset option arrives as "" and must be a no-op (not a filter that
        // excludes everything). The set is then ambiguous and the shortest-name
        // tiebreak picks oxfmt — identical to the no-filter path.
        use crate::platform::Platform;

        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let assets = oxc_assets();

        let picked = AssetMatcher::new()
            .for_target(&target)
            .with_matching_regex("")
            .pick_from(&assets)
            .unwrap()
            .name;
        assert_eq!(picked, "oxfmt-x86_64-unknown-linux-gnu.tar.gz");
    }

    #[test]
    fn test_matching_does_not_fall_back_to_sibling_when_named_binary_missing_for_platform() {
        // The decisive safety property: when `matching` names a binary that is
        // NOT published for this platform, the result is None — it must NOT fall
        // back to a *sibling* binary that IS published here. Here oxlint ships for
        // linux and windows but not macOS, while oxfmt ships for macOS; a macOS
        // target with matching=oxlint must yield None, never the macOS oxfmt.
        let assets = vec![
            "oxlint-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "oxlint-i686-pc-windows-msvc.zip".to_string(),
            "oxfmt-aarch64-apple-darwin.tar.gz".to_string(),
        ];
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    #[test]
    fn test_matching_on_windows_target() {
        // The matching tests above target macOS/linux; cover a Windows target too
        // (matching is platform-string-driven, so this guards the windows arm).
        // The oxc fixture ships i686-pc-windows-msvc assets for both binaries;
        // matching=oxlint selects the windows oxlint asset, not oxfmt.
        let assets = oxc_assets();
        let picker = AssetPicker::with_libc("windows".to_string(), "x86".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxlint-i686-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn test_invalid_matching_regex_is_a_hard_error() {
        // A syntactically invalid `matching_regex` must be a HARD ERROR that
        // names the bad pattern — not silently ignored. Silently ignoring it
        // would fall back to plain autodetection and install the WRONG binary
        // (here: oxfmt instead of the intended oxlint) with no signal to the
        // user. This matches ubi, which rejects an invalid pattern up front.
        use crate::platform::Platform;

        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let assets = oxc_assets();

        // `oxlint(` is invalid (unclosed group). Same bad pattern the e2e uses.
        let err = AssetMatcher::new()
            .for_target(&target)
            .with_matching_regex("oxlint(")
            .pick_from(&assets)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("matching_regex") && msg.contains("oxlint("),
            "error must name the option and the bad pattern, got: {msg}"
        );
    }

    #[test]
    fn test_validate_matching_regex_rejects_bad_pattern_without_a_picker() {
        // The github install path can reuse a cached lockfile URL and skip binary
        // selection — the path that normally hard-errors on a bad pattern. That
        // branch instead calls `validate_matching_regex` up front so an invalid
        // pattern still fails closed (rather than reaching the provenance picker,
        // returning `None`, and silently skipping SLSA verification). This guards
        // that the standalone validator names the option + the bad pattern, and
        // that valid/empty/None patterns are a no-op.
        let err = validate_matching_regex(Some("oxlint(")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("matching_regex") && msg.contains("oxlint("),
            "error must name the option and the bad pattern, got: {msg}"
        );

        assert!(validate_matching_regex(Some("^oxlint")).is_ok());
        assert!(validate_matching_regex(Some("")).is_ok());
        assert!(validate_matching_regex(None).is_ok());
    }

    #[test]
    fn test_matching_is_a_literal_substring_not_a_regex() {
        // `matching` is a plain substring test (str::contains), so regex
        // metacharacters in the value are LITERAL. `matching="a.c"` selects only
        // the asset whose name literally contains "a.c"; the `.` is a dot, not a
        // wildcard. The decoy "abc-..." matches `a.c` *as a regex* and is the
        // shorter name (so the shortest-name tiebreak would prefer it), so if
        // `matching` were ever treated as a regex this assertion would pick the
        // wrong asset. Use `matching_regex` when you want pattern semantics.
        let assets = vec![
            "mytool-a.c-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "abc-x86_64-unknown-linux-gnu.tar.gz".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("a.c");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "mytool-a.c-x86_64-unknown-linux-gnu.tar.gz"
        );
    }

    #[test]
    fn test_matching_and_matching_regex_combine_as_and() {
        // matching and matching_regex set TOGETHER on the same picker are ANDed:
        // an asset must satisfy both to survive the pre-filter. This is the only
        // test that chains both on one picker — the other multi-filter tests use
        // separate pickers, so they'd still pass if the two filters were ever
        // accidentally ORed in apply_matching_filter.
        let assets = oxc_assets();

        // matching="ox" admits both oxlint and oxfmt; the regex narrows to
        // oxlint. The survivor is the intersection: the darwin oxlint asset.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("ox")
            .with_matching_regex("^oxlint-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxlint-aarch64-apple-darwin.tar.gz"
        );

        // Contradictory filters (substring wants oxfmt, regex wants oxlint)
        // intersect to nothing -> None, not a fall-back to either filter alone.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxfmt")
            .with_matching_regex("^oxlint-");
        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    #[test]
    fn test_matching_substring_leaks_into_longer_sibling_name() {
        // `matching` uses substring `contains`, so a value that is a prefix of
        // another binary's name admits BOTH — it does not uniquely select. This
        // documents that footgun and shows the `matching_regex` escape hatch.
        let assets = vec![
            "tool-a-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "tool-ab-x86_64-unknown-linux-gnu.tar.gz".to_string(),
        ];

        // "tool-a" is a substring of BOTH names, so both survive the pre-filter
        // and the shortest-name tiebreak decides. A user who actually wanted the
        // longer-named sibling would silently get the wrong one.
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("tool-a");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "tool-a-x86_64-unknown-linux-gnu.tar.gz"
        );

        // An anchored `matching_regex` disambiguates: only tool-ab matches.
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching_regex("^tool-ab-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "tool-ab-x86_64-unknown-linux-gnu.tar.gz"
        );
    }

    #[test]
    fn test_direct_picker_invalid_regex_fails_closed() {
        // The picker caches the compiled matching_regex. A direct AssetPicker
        // built with a bad pattern must fail CLOSED: an invalid regex matches
        // nothing (-> None), never degrading to "no filter" and silently
        // installing the autodetected asset. (The AssetMatcher path turns this
        // into the hard error covered by test_invalid_matching_regex_is_a_hard_error;
        // the provenance path returns None via
        // test_pick_best_provenance_invalid_regex_returns_none_not_fallback.)
        let assets = oxc_assets();
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching_regex("oxlint(");
        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    /// Real release set for bazelbuild/buildtools v7.1.2 — three bare binaries
    /// per platform, the unit-level counterpart of `e2e/cli/test_upgrade`'s
    /// `github:bazelbuild/buildtools[matching=buildifier,...]`.
    fn bazel_buildtools_assets() -> Vec<String> {
        vec![
            "buildifier-darwin-amd64".to_string(),
            "buildifier-darwin-arm64".to_string(),
            "buildifier-linux-amd64".to_string(),
            "buildifier-linux-arm64".to_string(),
            "buildifier-windows-amd64.exe".to_string(),
            "buildozer-darwin-amd64".to_string(),
            "buildozer-darwin-arm64".to_string(),
            "buildozer-linux-amd64".to_string(),
            "buildozer-linux-arm64".to_string(),
            "buildozer-windows-amd64.exe".to_string(),
            "unused_deps-darwin-amd64".to_string(),
            "unused_deps-darwin-arm64".to_string(),
            "unused_deps-linux-amd64".to_string(),
            "unused_deps-linux-arm64".to_string(),
            "unused_deps-windows-amd64.exe".to_string(),
        ]
    }

    #[test]
    fn test_matching_selects_buildifier_from_bazel_buildtools() {
        // Mirrors the ubi e2e: `matching=buildifier` selects buildifier from a
        // multi-binary release, while platform autodetection still chooses the
        // correct OS/arch — so one config is portable across platforms.
        let assets = bazel_buildtools_assets();

        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("buildifier");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "buildifier-darwin-arm64"
        );

        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("buildifier");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "buildifier-linux-amd64"
        );

        // matching_regex works the same way.
        let picker = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None)
            .with_matching_regex("^buildifier-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "buildifier-linux-arm64"
        );
    }

    #[test]
    fn test_bazel_buildtools_without_matching_picks_shortest_not_buildifier() {
        // Documents why `matching` is needed for this repo: with three binaries
        // per platform and none named after the repo (`buildtools`), the #9358
        // shortest-name tiebreak picks `buildozer` (shorter than `buildifier`),
        // so a user wanting buildifier has no portable signal without `matching`.
        let assets = bazel_buildtools_assets();
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "buildozer-linux-amd64"
        );
    }

    /// Real release set for grpc-ecosystem/grpc-gateway v2.27.3 — two binaries
    /// per platform that SHARE the `protoc-gen-` prefix. This is the shape behind
    /// the wrong-artifact bug ubi hit (ubi #137 / mise discussion #6611), where
    /// `--matching protoc-gen-openapiv2` selected the wrong binary because ubi
    /// applied `matching` *after* arch filtering. Ported here as a regression
    /// guard for the github backend's pre-filter ordering.
    fn grpc_gateway_assets() -> Vec<String> {
        vec![
            "protoc-gen-grpc-gateway-v2.27.3-darwin-arm64".to_string(),
            "protoc-gen-grpc-gateway-v2.27.3-darwin-x86_64".to_string(),
            "protoc-gen-grpc-gateway-v2.27.3-linux-arm64".to_string(),
            "protoc-gen-grpc-gateway-v2.27.3-linux-x86_64".to_string(),
            "protoc-gen-grpc-gateway-v2.27.3-windows-x86_64.exe".to_string(),
            "protoc-gen-openapiv2-v2.27.3-darwin-arm64".to_string(),
            "protoc-gen-openapiv2-v2.27.3-darwin-x86_64".to_string(),
            "protoc-gen-openapiv2-v2.27.3-linux-arm64".to_string(),
            "protoc-gen-openapiv2-v2.27.3-linux-x86_64".to_string(),
            "protoc-gen-openapiv2-v2.27.3-windows-x86_64.exe".to_string(),
        ]
    }

    #[test]
    fn test_matching_overrides_shortest_name_tiebreak_for_shared_prefix() {
        // Regression for the wrong-artifact class of bug (ubi #137 / mise #6611).
        // grpc-gateway ships protoc-gen-grpc-gateway and protoc-gen-openapiv2,
        // sharing the `protoc-gen-` prefix. The decisive case: `matching` must be
        // able to select protoc-gen-grpc-gateway — the LONGER name, which the
        // #9358 shortest-name tiebreak would never pick on its own. This proves
        // the pre-filter genuinely overrides autodetection's tiebreak rather than
        // coinciding with it (the distinct-prefix oxc/bazel fixtures can't show
        // this, since there the wanted binary is also the shorter one).
        let assets = grpc_gateway_assets();

        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("protoc-gen-grpc-gateway");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "protoc-gen-grpc-gateway-v2.27.3-darwin-arm64"
        );

        // The same config selects protoc-gen-openapiv2 portably across platforms.
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("protoc-gen-openapiv2");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "protoc-gen-openapiv2-v2.27.3-linux-x86_64"
        );

        // `contains` is substring, but the prefix is shared safely: the openapiv2
        // matching string does NOT appear in the grpc-gateway asset name, so the
        // filter is unambiguous despite the common `protoc-gen-` prefix.
        let picker = AssetPicker::with_libc("macos".to_string(), "x86_64".to_string(), None)
            .with_matching_regex("^protoc-gen-grpc-gateway-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "protoc-gen-grpc-gateway-v2.27.3-darwin-x86_64"
        );
    }

    #[test]
    fn test_grpc_gateway_without_matching_falls_to_tiebreak() {
        // Documents why `matching` is required for this repo: without it, both
        // binaries score equally for the platform and the shortest-name tiebreak
        // decides — so a user wanting the longer-named protoc-gen-grpc-gateway has
        // no portable signal. (ubi picked grpc-gateway here via a different
        // tiebreak; the point is identical — without `matching` the choice isn't
        // the user's to make.)
        let assets = grpc_gateway_assets();
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None);
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "protoc-gen-openapiv2-v2.27.3-darwin-arm64"
        );
    }

    #[test]
    fn test_matching_is_case_sensitive_with_regex_escape_hatch() {
        // Characterization for ubi #83 (open: "match executable names
        // case-insensitively"). The github backend's `matching` is case-SENSITIVE
        // (ubi parity — it uses substring `contains`). Lock that in, and document
        // that `matching_regex` with the `(?i)` inline flag is the escape hatch
        // for users who need case-insensitive selection.
        let assets = vec![
            "OxLint-aarch64-apple-darwin.tar.gz".to_string(),
            "oxfmt-aarch64-apple-darwin.tar.gz".to_string(),
        ];

        // Wrong case excludes the intended asset -> None (case-sensitive).
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(picker.pick_best_asset(&assets), None);

        // `(?i)` makes the regex case-insensitive and selects it.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching_regex("(?i)^oxlint-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "OxLint-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn test_matching_and_case_insensitive_regex_each_apply_independently() {
        // When both options are set they AND, and each keeps its own case rule:
        // `matching` stays case-SENSITIVE even when `matching_regex` opts into
        // case-insensitivity via `(?i)`. So a case-insensitive regex does NOT
        // loosen the substring test — an asset must satisfy both as written.
        let assets = vec![
            "OxLint-aarch64-apple-darwin.tar.gz".to_string(),
            "oxlint-aarch64-apple-darwin.tar.gz".to_string(),
        ];

        // `(?i)^oxlint-` matches both casings, but case-sensitive `matching=oxlint`
        // still excludes the capitalized one -> only the lowercase asset survives.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint")
            .with_matching_regex("(?i)^oxlint-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "oxlint-aarch64-apple-darwin.tar.gz"
        );

        // Flip the `matching` case: case-sensitive `matching=OxLint` selects the
        // capitalized asset even though the regex matches both, proving the
        // substring test keeps its own (sensitive) case rule inside the AND.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("OxLint")
            .with_matching_regex("(?i)^oxlint-");
        assert_eq!(
            picker.pick_best_asset(&assets).unwrap(),
            "OxLint-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn test_manylinux_and_musllinux_assets_are_linux_with_libc() {
        let assets = vec![
            "opengrep-core_linux_aarch64.tar.gz".to_string(),
            "opengrep_manylinux_aarch64".to_string(),
            "opengrep_musllinux_aarch64".to_string(),
        ];

        let picker = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None)
            .with_preferred_name("opengrep");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "opengrep_manylinux_aarch64");

        let picker = AssetPicker::with_libc(
            "linux".to_string(),
            "aarch64".to_string(),
            Some("musl".to_string()),
        )
        .with_preferred_name("opengrep");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "opengrep_musllinux_aarch64");
    }

    #[test]
    fn test_x86_asset_is_x64_fallback() {
        let assets = vec![
            "opengrep-core_linux_x86.tar.gz".to_string(),
            "opengrep_manylinux_x86".to_string(),
            "opengrep_manylinux_x86.sig".to_string(),
            "opengrep_musllinux_x86".to_string(),
        ];

        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("opengrep");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "opengrep_manylinux_x86");

        let exact_assets = vec![
            "opengrep_manylinux_x86".to_string(),
            "opengrep_manylinux_x86_64".to_string(),
        ];
        let picked = picker.pick_best_asset(&exact_assets).unwrap();
        assert_eq!(picked, "opengrep_manylinux_x86_64");

        let arm_picker = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None);
        assert_eq!(arm_picker.pick_best_asset(&exact_assets), None);
    }

    #[test]
    fn test_preferred_name_handles_tar_and_split_platform_tokens() {
        let assets = vec!["tool-mingw-w64-x86_64.tar".to_string()];

        let picker = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("tool");
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "tool-mingw-w64-x86_64.tar");
    }

    #[test]
    fn test_platform_agnostic_phar_picked() {
        // composer ships a single platform-agnostic `composer.phar` (plus a
        // signature). `.phar` is a PHP runtime archive — it runs on any OS
        // PHP supports, so we should pick it without requiring platform tokens.
        // See: https://github.com/jdx/mise/discussions/9936
        let assets = vec!["composer.phar".to_string(), "composer.phar.asc".to_string()];

        for os in ["linux", "macos", "windows"] {
            let picker = AssetPicker::with_libc(os.to_string(), "x86_64".to_string(), None);
            let picked = picker.pick_best_asset(&assets).unwrap();
            assert_eq!(picked, "composer.phar", "should pick .phar on {os}");
        }
    }

    #[test]
    fn test_platform_agnostic_jar_picked() {
        // JVM tools commonly ship a single platform-agnostic `.jar`.
        let assets = vec!["tool.jar".to_string(), "tool.jar.sha256".to_string()];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "tool.jar");
    }

    #[test]
    fn test_platform_tagged_extensions_excluded_from_bonus() {
        // Regression guard: .whl and .gem are intentionally excluded from the
        // platform-agnostic format-score bonus that .phar/.jar/.pyz get.
        // Both have platform-tagged variants (`manylinux2014_x86_64.whl`,
        // `x86_64-mingw32.gem`) whose tokens OS_PATTERNS doesn't reliably
        // catch — granting the bonus would help wrong-platform variants
        // win against the right one.
        //
        // Concretely: `.whl` and `.gem` with no other tokens should score 0
        // (filtered out), while `.jar` with no other tokens scores 10.
        let picker = AssetPicker::with_libc("macos".to_string(), "x86_64".to_string(), None);
        assert!(picker.pick_best_asset(&["tool.whl".to_string()]).is_none());
        assert!(picker.pick_best_asset(&["tool.gem".to_string()]).is_none());
        assert_eq!(
            picker.pick_best_asset(&["tool.jar".to_string()]).as_deref(),
            Some("tool.jar")
        );
    }

    #[test]
    fn test_unsupported_package_assets_not_picked() {
        // Regression test for https://github.com/jdx/mise/discussions/10987.
        // The github backend cannot extract .deb/.rpm packages, so treating one
        // as a raw executable produces a successful but unusable installation.
        let assets = vec![
            "quickhook-1.6.2-linux-amd64.deb".to_string(),
            "quickhook-1.6.2-linux-amd64.rpm".to_string(),
            "quickhook-1.6.2-linux-amd64.deb.sha256".to_string(),
            "quickhook-1.6.2-linux-arm64.deb".to_string(),
            "quickhook-1.6.2-linux-arm64.rpm".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("quickhook");

        assert_eq!(picker.pick_best_asset(&assets), None);
        assert_eq!(picker.with_matching(".deb").pick_best_asset(&assets), None);
    }

    #[test]
    fn test_source_archive_not_picked_when_platform_has_no_binary() {
        // Regression test for https://github.com/jdx/mise/discussions/12996.
        // Pixi publishes this generic source archive alongside binaries for
        // other architectures. Extracting it does not build an ARM executable.
        let assets = vec![
            "pixi-aarch64-unknown-linux-musl.tar.gz".to_string(),
            "pixi-riscv64gc-unknown-linux-gnu.tar.gz".to_string(),
            "pixi-x86_64-unknown-linux-musl.tar.gz".to_string(),
            "source.tar.gz".to_string(),
            "source.tar.gz.sha256".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "arm".to_string(), None)
            .with_preferred_name("pixi");

        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    #[test]
    fn test_package_and_installer_assets_not_picked() {
        let cases = [
            (
                "linux",
                "x86_64",
                vec!["tool-linux-amd64.apk", "tool-linux-amd64.apk.sha256"],
            ),
            (
                "macos",
                "aarch64",
                vec![
                    "tool-macos-arm64.dmg",
                    "tool-macos-arm64.pkg",
                    "tool-macos-arm64.mpkg",
                ],
            ),
            (
                "windows",
                "x86_64",
                vec![
                    "tool-windows-x86_64.msi",
                    "tool-windows-x86_64.MSI.SHA256",
                    "tool-windows-x86_64.msix",
                    "tool-windows-x86_64.msixbundle",
                    "tool-windows-x86_64.appx",
                    "tool-windows-x86_64.appxbundle",
                ],
            ),
        ];

        for (os, arch, assets) in cases {
            let assets = assets.into_iter().map(str::to_string).collect::<Vec<_>>();
            let picker = AssetPicker::with_libc(os.to_string(), arch.to_string(), None);
            assert_eq!(picker.pick_best_asset(&assets), None, "failed for {os}");
        }
    }

    #[test]
    fn test_platform_specific_still_wins_over_phar() {
        // If a release ships both platform-specific binaries and a .phar,
        // platform-specific should still win (it scores higher: 100+50+10 vs 10).
        let assets = vec![
            "tool.phar".to_string(),
            "tool-linux-x86_64.tar.gz".to_string(),
            "tool-darwin-x86_64.tar.gz".to_string(),
        ];

        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "tool-linux-x86_64.tar.gz");
    }

    #[test]
    fn test_exe_on_non_windows_not_picked() {
        // Regression guard: a Windows .exe with no other platform tokens
        // should NOT be auto-picked on Linux just because it's the only
        // non-metadata asset. This is the failure mode that scuttled
        // https://github.com/jdx/mise/pull/8756 — preserve it.
        let assets = vec!["foo.exe".to_string()];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        assert!(picker.pick_best_asset(&assets).is_none());
    }

    #[test]
    fn test_exe_on_windows_preferred_over_extensionless_asset() {
        let assets = vec!["k3sup".to_string(), "k3sup.exe".to_string()];
        let picker = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .with_preferred_name("k3sup");
        assert_eq!(picker.pick_best_asset(&assets).unwrap(), "k3sup.exe");
    }

    #[test]
    fn test_for_target_with_libc_qualifier() {
        use crate::backend::platform_target::PlatformTarget;
        use crate::platform::Platform;

        let assets = vec![
            "tool-1.0.0-linux-x86_64-gnu.tar.gz".to_string(),
            "tool-1.0.0-linux-x86_64-musl.tar.gz".to_string(),
        ];

        // Test with musl qualifier
        let platform = Platform::parse("linux-x64-musl").unwrap();
        let target = PlatformTarget::new(platform);
        let result = AssetMatcher::new()
            .for_target(&target)
            .pick_from(&assets)
            .unwrap();
        assert_eq!(result.name, "tool-1.0.0-linux-x86_64-musl.tar.gz");

        // Test with gnu qualifier
        let platform = Platform::parse("linux-x64-gnu").unwrap();
        let target = PlatformTarget::new(platform);
        let result = AssetMatcher::new()
            .for_target(&target)
            .pick_from(&assets)
            .unwrap();
        assert_eq!(result.name, "tool-1.0.0-linux-x86_64-gnu.tar.gz");

        // Compound qualifier still carries the libc preference.
        let platform = Platform::parse("linux-x64-musl-baseline").unwrap();
        let target = PlatformTarget::new(platform);
        let result = AssetMatcher::new()
            .for_target(&target)
            .pick_from(&assets)
            .unwrap();
        assert_eq!(result.name, "tool-1.0.0-linux-x86_64-musl.tar.gz");
    }

    #[test]
    fn test_parse_checksum_content_returns_none_for_missing_file() {
        // SHASUMS file that doesn't contain the target file
        let content = r#"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  tool-linux.tar.gz
abc123def456abc123def456abc123def456abc123def456abc123def456abcd  tool-darwin.tar.gz"#;

        // Request checksum for a file that's not in the SHASUMS
        let result = parse_checksum_content(
            content,
            "tool-windows.tar.gz", // Not in the file
            "sha256",
            "SHA256SUMS",
            false,
        )
        .unwrap();

        // Should return None, not the first hash
        assert!(
            result.is_none(),
            "Should return None when target file is not in SHASUMS"
        );
    }
    #[test]
    fn test_zip_scoring() {
        // Test Windows preference for .zip
        let picker_win = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None);
        let score_win_zip = picker_win.score_asset("tool-1.0.0-windows-x86_64.zip");
        let score_win_tar = picker_win.score_asset("tool-1.0.0-windows-x86_64.tar.gz");

        assert!(
            score_win_zip > score_win_tar,
            "Windows should prefer .zip (zip: {}, tar: {})",
            score_win_zip,
            score_win_tar
        );

        // Test Linux penalty for .zip
        let picker_linux = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let score_linux_zip = picker_linux.score_asset("tool-1.0.0-linux-x86_64.zip");
        let score_linux_tar = picker_linux.score_asset("tool-1.0.0-linux-x86_64.tar.gz");

        assert!(
            score_linux_tar > score_linux_zip,
            "Linux should prefer .tar.gz over .zip (zip: {}, tar: {})",
            score_linux_zip,
            score_linux_tar
        );

        // Windows ZIP must strictly outrank tar.zst / tar.xz, not merely tie
        // and win on the shortest-name fallback.
        let zip = "tool-1.0.0-windows-x86_64.zip";
        let tar_zst = "tool-1.0.0-windows-x86_64.tar.zst";
        let tar_xz = "tool-1.0.0-windows-x86_64.tar.xz";
        assert!(
            picker_win.score_asset(zip) > picker_win.score_asset(tar_zst),
            "Windows zip score ({}) should beat tar.zst ({})",
            picker_win.score_asset(zip),
            picker_win.score_asset(tar_zst)
        );
        assert!(
            picker_win.score_asset(zip) > picker_win.score_asset(tar_xz),
            "Windows zip score ({}) should beat tar.xz ({})",
            picker_win.score_asset(zip),
            picker_win.score_asset(tar_xz)
        );
        let picked = picker_win
            .pick_best_asset(&[tar_zst.to_string(), tar_xz.to_string(), zip.to_string()])
            .unwrap();
        assert_eq!(picked, zip);
    }

    #[test]
    fn test_artifactbundle_penalty() {
        // Test that .artifactbundle files are penalized (they have different internal structure)
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None);

        // Test .artifactbundle.zip (like sourcery-2.2.7.artifactbundle.zip)
        let assets = vec![
            "sourcery-2.2.7-macos-arm64.zip".to_string(),
            "sourcery-2.2.7.artifactbundle.zip".to_string(),
        ];
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(
            picked, "sourcery-2.2.7-macos-arm64.zip",
            ".artifactbundle.zip should be penalized"
        );

        // Test plain .artifactbundle
        let assets = vec![
            "tool-1.0.0-darwin-arm64.tar.gz".to_string(),
            "tool-1.0.0.artifactbundle".to_string(),
        ];
        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(
            picked, "tool-1.0.0-darwin-arm64.tar.gz",
            ".artifactbundle should be penalized"
        );

        // Verify penalty scores
        let score_regular = picker.score_asset("sourcery-2.2.7-macos-arm64.zip");
        let score_bundle_zip = picker.score_asset("sourcery-2.2.7.artifactbundle.zip");
        let score_bundle = picker.score_asset("tool.artifactbundle");

        assert!(
            score_regular > score_bundle_zip,
            "Regular zip should score higher than .artifactbundle.zip (regular: {}, bundle: {})",
            score_regular,
            score_bundle_zip
        );
        assert!(
            score_bundle < 0 || score_bundle < score_regular - 20,
            ".artifactbundle should have penalty applied"
        );
    }

    #[test]
    fn test_arch_mismatch_rejected() {
        // Regression test for https://github.com/jdx/mise/discussions/7628
        // When the requested architecture is not available, we should NOT silently
        // fall back to a different architecture (e.g., x86_64 when arm64 is requested)
        let picker = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
            "tool-1.0.0-darwin-arm64.tar.gz".to_string(),
            "tool-1.0.0-windows-x86_64.zip".to_string(),
        ];

        // Should return None because linux-arm64 is not available
        let picked = picker.pick_best_asset(&assets);
        assert!(
            picked.is_none(),
            "Should not fall back to x86_64 when arm64 is requested but unavailable"
        );

        // Verify the score is negative for arch mismatch
        let score = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz");
        assert!(
            score < 0,
            "Architecture mismatch should result in negative score, got {}",
            score
        );
    }

    #[test]
    fn test_arm_is_arm64_fallback() {
        let assets = vec![
            "elm-0.19.2-linux-arm.gz".to_string(),
            "elm-0.19.2-mac-arm.gz".to_string(),
            "elm-0.19.2-windows.exe".to_string(),
        ];

        let macos_picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None);
        assert_eq!(
            macos_picker.pick_best_asset(&assets).as_deref(),
            Some("elm-0.19.2-mac-arm.gz")
        );

        let linux_picker = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None);
        assert_eq!(
            linux_picker.pick_best_asset(&assets).as_deref(),
            Some("elm-0.19.2-linux-arm.gz")
        );

        let explicit_assets = vec![
            "tool-linux-arm.gz".to_string(),
            "tool-linux-arm64.gz".to_string(),
        ];
        assert_eq!(
            linux_picker.pick_best_asset(&explicit_assets).as_deref(),
            Some("tool-linux-arm64.gz")
        );

        assert!(
            linux_picker
                .pick_best_asset(&["tool-linux-armv7.gz".to_string()])
                .is_none()
        );
    }

    #[test]
    fn test_arch_mismatch_rejected_after_positive_bonuses() {
        let picker = AssetPicker::with_libc("linux".to_string(), "aarch64".to_string(), None)
            .with_preferred_name("cargo-msrv");
        let assets = vec![
            "cargo-msrv-aarch64-apple-darwin-v0.19.3.tgz".to_string(),
            "cargo-msrv-x86_64-apple-darwin-v0.19.3.tgz".to_string(),
            "cargo-msrv-x86_64-pc-windows-msvc-v0.19.3.zip".to_string(),
            "cargo-msrv-x86_64-unknown-linux-gnu-v0.19.3.tgz".to_string(),
            "cargo-msrv-x86_64-unknown-linux-musl-v0.19.3.tgz".to_string(),
        ];

        let score = picker.score_asset("cargo-msrv-x86_64-unknown-linux-gnu-v0.19.3.tgz");
        assert!(
            score > 0,
            "regression setup should cover wrong-arch assets rescued by bonuses, got {score}"
        );
        assert_eq!(picker.pick_best_asset(&assets), None);
    }

    #[test]
    fn test_metadata_penalty() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz.asc".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz.cert".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz.cer".to_string(),
            "tool-1.0.0-linux-x86_64.tar.gz.sha256".to_string(),
            "release-notes.txt".to_string(),
        ];

        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "tool-1.0.0-linux-x86_64.tar.gz");

        // Ensure penalties are applied
        let score_tar = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz");
        let score_asc = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz.asc");
        let score_cert = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz.cert");
        let score_cer = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz.cer");
        let score_sha = picker.score_asset("tool-1.0.0-linux-x86_64.tar.gz.sha256");
        let score_txt = picker.score_asset("release-notes.txt");

        assert!(
            score_tar > score_asc,
            "Tarball should score higher than signature"
        );
        assert!(
            score_tar > score_cert,
            "Tarball should score higher than certificate"
        );
        assert!(
            score_tar > score_cer,
            "Tarball should score higher than certificate"
        );
        assert!(
            score_tar > score_sha,
            "Tarball should score higher than checksum"
        );
        assert!(
            score_tar > score_txt,
            "Tarball should score higher than text file"
        );

        // Metadata should have negative score contribution from penalties
        assert!(score_asc < 0 || score_asc < score_tar - 50);
    }

    // ========== Provenance Picker Tests ==========

    #[test]
    fn test_pick_best_provenance_selects_matching_platform() {
        // Regression test for https://github.com/jdx/mise/discussions/7462
        // When multiple provenance files exist, select the one matching the target platform
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "buildx-v0.30.1.linux-amd64".to_string(),
            "buildx-v0.30.1.darwin-amd64.provenance.json".to_string(),
            "buildx-v0.30.1.linux-amd64.provenance.json".to_string(),
            "buildx-v0.30.1.windows-amd64.provenance.json".to_string(),
        ];

        let picked = picker.pick_best_provenance(&assets).unwrap();
        assert_eq!(
            picked, "buildx-v0.30.1.linux-amd64.provenance.json",
            "Should select Linux provenance for Linux target"
        );
    }

    #[test]
    fn test_pick_best_provenance_darwin() {
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-amd64.provenance.json".to_string(),
            "tool-1.0.0-darwin-arm64.provenance.json".to_string(),
            "tool-1.0.0-darwin-amd64.provenance.json".to_string(),
        ];

        let picked = picker.pick_best_provenance(&assets).unwrap();
        assert_eq!(
            picked, "tool-1.0.0-darwin-arm64.provenance.json",
            "Should select darwin-arm64 provenance for macOS arm64 target"
        );
    }

    #[test]
    fn test_pick_best_provenance_windows() {
        let picker = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "buildkit-v0.26.3.darwin-amd64.provenance.json".to_string(),
            "buildkit-v0.26.3.linux-amd64.provenance.json".to_string(),
            "buildkit-v0.26.3.windows-amd64.provenance.json".to_string(),
            "buildkit-v0.26.3.windows-amd64.tar.gz".to_string(),
        ];

        let picked = picker.pick_best_provenance(&assets).unwrap();
        assert_eq!(
            picked, "buildkit-v0.26.3.windows-amd64.provenance.json",
            "Should select Windows provenance for Windows target"
        );
    }

    #[test]
    fn test_metadata_assets_are_never_selected() {
        for name in [
            "tool-linux-x64.tar.gz.sbom.json",
            "tool-linux-x64.intoto.jsonl",
            "tool-linux-x64.tar.gz.sha256",
            "tool-linux-x64.tar.gz.SHA256SUM",
            "tool-linux-x64.tar.gz.sha256sum",
            "tool-linux-x64.tar.gz.sha512sum",
            "tool-linux-x64.tar.gz.sha1sum",
            "tool-linux-x64.tar.gz.md5sum",
            "tool-linux-x64.tar.gz.b3",
            "tool-linux-x64.tar.gz.blake3",
            "tool-linux-x64.checksums",
            "tool-linux-x64.tar.gz.minisig",
        ] {
            assert!(is_metadata_asset(name), "{name}");
        }
        assert!(!is_metadata_asset("tool-linux-x64.tar.gz"));

        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec!["tool-linux-x64.intoto.jsonl".to_string()];
        assert_eq!(picker.pick_best_asset(&assets), None);

        // A platform-tagged metadata file never wins, even when it is the only
        // candidate carrying the platform tokens.
        let assets = vec![
            "tool-linux-x64.tar.gz.sbom.json".to_string(),
            "tool-linux-x64.tar.gz".to_string(),
            "tool-linux-x64.tar.gz.sha256".to_string(),
        ];
        assert_eq!(
            picker.pick_best_asset(&assets).as_deref(),
            Some("tool-linux-x64.tar.gz")
        );
        let only_metadata = vec![
            "tool-linux-x64.tar.gz.sbom.json".to_string(),
            "tool-linux-x64.tar.gz.sha256".to_string(),
        ];
        assert_eq!(picker.pick_best_asset(&only_metadata), None);
    }

    #[test]
    fn test_pick_best_provenance_intoto() {
        // Test with .intoto.jsonl format (SLSA provenance)
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-linux-amd64.tar.gz".to_string(),
            "tool-darwin-amd64.intoto.jsonl".to_string(),
            "tool-linux-amd64.intoto.jsonl".to_string(),
        ];

        let picked = picker.pick_best_provenance(&assets).unwrap();
        assert_eq!(
            picked, "tool-linux-amd64.intoto.jsonl",
            "Should select Linux .intoto.jsonl for Linux target"
        );
    }

    #[test]
    fn test_pick_best_provenance_none_available() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-amd64.tar.gz".to_string(),
            "tool-1.0.0-linux-amd64.sha256".to_string(),
        ];

        let picked = picker.pick_best_provenance(&assets);
        assert!(
            picked.is_none(),
            "Should return None when no provenance files exist"
        );
    }

    #[test]
    fn test_pick_best_provenance_single_provenance() {
        // When only one provenance exists, return it even if platform doesn't match
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-1.0.0-linux-amd64.tar.gz".to_string(),
            "tool-1.0.0.provenance.json".to_string(), // No platform info
        ];

        let picked = picker.pick_best_provenance(&assets).unwrap();
        assert_eq!(
            picked, "tool-1.0.0.provenance.json",
            "Should return the only provenance file available"
        );
    }

    #[test]
    fn test_pick_best_provenance_respects_matching() {
        // A multi-binary release that ships a SEPARATE provenance file per binary
        // per platform. Both darwin provenance files score identically on
        // platform, and pick_best_provenance breaks ties by stable input order
        // (no shortest-name tiebreak), so the FIRST one wins — here oxfmt. For an
        // oxlint install that attaches oxfmt's provenance, verifying the wrong
        // digest. `matching` must narrow provenance the same way it narrows the
        // binary so the provenance follows the selected tool.
        let assets = vec![
            // oxfmt deliberately first so the unfiltered pick is the WRONG one.
            "oxfmt-aarch64-apple-darwin.intoto.jsonl".to_string(),
            "oxlint-aarch64-apple-darwin.intoto.jsonl".to_string(),
        ];

        // Without matching: positional tiebreak picks oxfmt's provenance.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None);
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "oxfmt-aarch64-apple-darwin.intoto.jsonl"
        );

        // matching=oxlint selects oxlint's provenance despite oxfmt being first.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "oxlint-aarch64-apple-darwin.intoto.jsonl"
        );

        // matching=oxfmt selects oxfmt's, independently — proves it narrows to the
        // named binary rather than just preferring a fixed one.
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxfmt");
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "oxfmt-aarch64-apple-darwin.intoto.jsonl"
        );
    }

    #[test]
    fn test_pick_best_provenance_respects_matching_regex() {
        // Same as above but driven by matching_regex, since both options thread
        // into the picker and both must narrow provenance.
        let assets = vec![
            "oxfmt-x86_64-unknown-linux-gnu.intoto.jsonl".to_string(),
            "oxlint-x86_64-unknown-linux-gnu.intoto.jsonl".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching_regex("^oxlint-");
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "oxlint-x86_64-unknown-linux-gnu.intoto.jsonl"
        );
    }

    #[test]
    fn test_pick_best_provenance_matching_keeps_platform_autodetection() {
        // matching narrows to the binary; platform autodetection still chooses the
        // right OS/arch among that binary's per-platform provenance files. So a
        // portable `matching=oxlint` config picks the linux oxlint provenance on a
        // linux target — not oxlint's darwin provenance, and not oxfmt's anything.
        let assets = vec![
            "oxlint-aarch64-apple-darwin.intoto.jsonl".to_string(),
            "oxlint-x86_64-unknown-linux-gnu.intoto.jsonl".to_string(),
            "oxfmt-x86_64-unknown-linux-gnu.intoto.jsonl".to_string(),
        ];
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "oxlint-x86_64-unknown-linux-gnu.intoto.jsonl"
        );
    }

    #[test]
    fn test_pick_best_provenance_matching_falls_back_to_shared_file() {
        // goreleaser-style: ONE provenance file attests every artifact in the
        // release (its subject digest list covers oxlint too). Its name doesn't
        // contain the binary name, so the matching filter would exclude it — but
        // with no per-binary provenance to fall back to, dropping it would lose
        // verification entirely. The shared file must still be returned.
        let assets = vec![
            "oxlint-aarch64-apple-darwin.tar.gz".to_string(),
            "oxfmt-aarch64-apple-darwin.tar.gz".to_string(),
            "multiple.intoto.jsonl".to_string(),
        ];
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("oxlint");
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "multiple.intoto.jsonl"
        );
    }

    #[test]
    fn test_pick_best_provenance_matching_excludes_all_real_provenance_falls_back() {
        // Per-binary provenance exists but matching excludes ALL of it (e.g. a
        // typo'd or over-narrow filter). Rather than report "no provenance" and
        // silently skip verification — a downgrade — fall back to the full
        // provenance set so verification still runs (and fails loudly if the
        // digest doesn't match), mirroring how the binary path errors rather than
        // silently degrading.
        let assets = vec![
            "oxfmt-aarch64-apple-darwin.intoto.jsonl".to_string(),
            "oxlint-aarch64-apple-darwin.intoto.jsonl".to_string(),
        ];
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching("does-not-exist");
        // Falls back to platform scoring over all provenance (positional tiebreak).
        assert_eq!(
            picker.pick_best_provenance(&assets).unwrap(),
            "oxfmt-aarch64-apple-darwin.intoto.jsonl"
        );
    }

    #[test]
    fn test_pick_best_provenance_invalid_regex_returns_none_not_fallback() {
        // Defense-in-depth: an INVALID matching_regex must NOT fall back to the
        // full provenance set (which could attach the wrong binary's provenance).
        // This is deliberately DIFFERENT from a VALID but over-narrow filter (see
        // test_pick_best_provenance_matching_excludes_all_real_provenance_falls_back),
        // which DOES fall back so verification still runs and fails loudly. A
        // malformed pattern can't be trusted to narrow anything, so we refuse to
        // pick rather than guess at a provenance file.
        //
        // In production this is unreachable — binary selection validates the regex
        // up front and hard-errors first (test_invalid_matching_regex_is_a_hard_error)
        // — so this guards against a future refactor that reaches a provenance
        // picker without first resolving (and validating) the binary. The compiled
        // regex is cached on the picker, so validity is a local property of the
        // picker rather than something that depends on call ordering.
        let assets = vec![
            "oxfmt-aarch64-apple-darwin.intoto.jsonl".to_string(),
            "oxlint-aarch64-apple-darwin.intoto.jsonl".to_string(),
        ];
        let picker = AssetPicker::with_libc("macos".to_string(), "aarch64".to_string(), None)
            .with_matching_regex("oxlint("); // invalid: unclosed group
        assert_eq!(picker.pick_best_provenance(&assets), None);
    }

    #[test]
    fn test_vsix_vs_gz() {
        let picker = AssetPicker::with_libc("macos".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "rust-analyzer-x86_64-apple-darwin.gz".to_string(),
            "rust-analyzer-x86_64-apple-darwin.vsix".to_string(),
        ];

        let picked = picker.pick_best_asset(&assets).unwrap();
        assert_eq!(picked, "rust-analyzer-x86_64-apple-darwin.gz");
    }

    #[test]
    fn test_python_wheels_and_gems_are_not_auto_selected() {
        // Wheels carry `manylinux`/`win_amd64` tags that score as a libc/OS
        // match, which used to outrank the native archive.
        let assets: Vec<String> = [
            "rshellcheck-1.0.0-py3-none-manylinux_2_17_x86_64.whl",
            "rshellcheck-1.0.0-py3-none-win_amd64.whl",
            "rshellcheck-1.0.0-x86_64-unknown-linux-musl.tar.gz",
            "rshellcheck-1.0.0-x86_64-pc-windows-msvc.zip",
        ]
        .map(String::from)
        .into();

        let picked = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "rshellcheck-1.0.0-x86_64-unknown-linux-musl.tar.gz");

        let picked = AssetPicker::with_libc("windows".to_string(), "x86_64".to_string(), None)
            .pick_best_asset(&assets)
            .unwrap();
        assert_eq!(picked, "rshellcheck-1.0.0-x86_64-pc-windows-msvc.zip");

        // Only the file extension marks a package; `gem` as a name part does not.
        let native = vec!["gem.linux-x64.tar.gz".to_string()];
        assert_eq!(
            AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
                .pick_best_asset(&native),
            Some("gem.linux-x64.tar.gz".to_string())
        );

        let only_gem = vec!["tool-1.0.0-x86_64-linux.gem".to_string()];
        assert_eq!(
            AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None)
                .pick_best_asset(&only_gem),
            None
        );
    }

    #[test]
    fn test_asset_pattern_hint_flags_regex_lookalikes() {
        assert!(asset_pattern_hint(r"^tool-[0-9].*\.(tar\.gz|zip)$").contains("matching_regex"));
        assert!(asset_pattern_hint(r"tool-(?:a|b)").contains("matching_regex"));
        assert_eq!(asset_pattern_hint("tool-*-linux-{x64,x86_64}.tar.gz"), "");
        assert_eq!(asset_pattern_hint("tool-[0-9]*.zip"), "");
        // `.*` is a valid glob suffix, not a regex signal.
        assert_eq!(asset_pattern_hint("tool-linux-x64.*"), "");
    }

    #[test]
    fn test_tool_libc_option_chooses_the_linux_asset() {
        let target =
            |key: &str| PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
        assert_eq!(
            tool_target_libc(&target("linux-x64"), Some("musl")),
            (Some("musl".to_string()), true)
        );
        assert_eq!(tool_target_libc(&target("linux-x64"), None), (None, false));
        // A musl platform stays musl, and the option is Linux-only.
        assert_eq!(
            tool_target_libc(&target("linux-x64-musl"), Some("gnu")),
            (Some("musl".to_string()), false)
        );
        assert_eq!(
            tool_target_libc(&target("linux-x64-musl"), Some("musl")),
            (Some("musl".to_string()), true)
        );
        assert_eq!(
            tool_target_libc(&target("macos-arm64"), Some("musl")),
            (None, false)
        );

        let both = vec![
            "fnox-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            "fnox-x86_64-unknown-linux-musl.tar.gz".to_string(),
            "fnox-aarch64-apple-darwin.tar.gz".to_string(),
        ];
        let pick = |tool_libc: Option<&str>, assets: &[String]| {
            AssetMatcher::new()
                .for_tool_target(&target("linux-x64"), tool_libc)
                .pick_from(assets)
                .map(|m| m.name)
        };
        assert_eq!(
            pick(None, &both).unwrap(),
            "fnox-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            pick(Some("musl"), &both).unwrap(),
            "fnox-x86_64-unknown-linux-musl.tar.gz"
        );
        // A release with only the other libc's build is refused, not installed.
        let gnu_only = vec!["fnox-x86_64-unknown-linux-gnu.tar.gz".to_string()];
        let err = pick(Some("musl"), &gnu_only).unwrap_err();
        assert!(err.to_string().contains("`libc` option"), "{err}");
        // An asset that names no libc still fits.
        let plain = vec!["fnox-linux-x86_64.tar.gz".to_string()];
        assert_eq!(
            pick(Some("gnu"), &plain).unwrap(),
            "fnox-linux-x86_64.tar.gz"
        );
    }

    #[test]
    fn test_libc_named_by_skips_the_tool_name() {
        assert_eq!(
            linux_libc_named_by("gnu-tool-linux-x64-musl.tar.gz", "gnu-tool"),
            Some("musl")
        );
        assert_eq!(
            linux_libc_named_by("gnu-tool-linux-x64.tar.gz", "gnu-tool"),
            None
        );
        assert_eq!(
            linux_libc_named_by("musl-tool-linux-x64-gnu.tar.gz", "MUSL-tool"),
            Some("gnu")
        );
        // A name that only starts with the tool name inside a longer token is not stripped.
        assert_eq!(linux_libc_named_by("gnutls-linux-x64.tar.gz", "gnu"), None);
        assert_eq!(
            linux_libc_named_by("tool-linux-x64-musl.tar.gz", ""),
            Some("musl")
        );
    }

    #[test]
    fn test_tool_libc_option_reads_arm_eabi_suffixes() {
        let strict = |libc: &str, asset: &str| {
            AssetPicker::with_libc("linux".into(), "arm".into(), Some(libc.into()))
                .with_strict_libc(true)
                .pick_best_asset(&[asset.to_string()])
        };
        for gnu in [
            "tool-armv7-unknown-linux-gnueabihf.tar.gz",
            "tool-arm-unknown-linux-gnueabi.tar.gz",
        ] {
            assert_eq!(strict("musl", gnu), None, "{gnu}");
            assert_eq!(strict("gnu", gnu).as_deref(), Some(gnu));
        }
        for musl in [
            "tool-armv7-unknown-linux-musleabihf.tar.gz",
            "tool-arm-unknown-linux-musleabi.tar.gz",
        ] {
            assert_eq!(strict("gnu", musl), None, "{musl}");
            assert_eq!(strict("musl", musl).as_deref(), Some(musl));
        }
    }

    #[test]
    fn test_tool_libc_option_ranks_provenance_by_libc() {
        let gnu = "tool-x86_64-unknown-linux-gnu.intoto.jsonl".to_string();
        let musl = "tool-x86_64-unknown-linux-musl.intoto.jsonl".to_string();
        let picker =
            |libc: &str| AssetPicker::with_libc("linux".into(), "x86_64".into(), Some(libc.into()));
        for assets in [
            vec![gnu.clone(), musl.clone()],
            vec![musl.clone(), gnu.clone()],
        ] {
            assert_eq!(
                picker("musl").pick_best_provenance(&assets),
                Some(musl.clone())
            );
            assert_eq!(
                picker("gnu").pick_best_provenance(&assets),
                Some(gnu.clone())
            );
        }
        // A shared provenance file that names no libc is still picked.
        let shared = vec!["multiple.intoto.jsonl".to_string()];
        assert_eq!(
            picker("musl").pick_best_provenance(&shared),
            Some("multiple.intoto.jsonl".to_string())
        );
    }

    // ========== ChecksumFetcher Tests ==========

    const LINUX_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const DARWIN_SHA256: &str = "abc123def456abc123def456abc123def456abc123def456abc123def456abcd";

    /// Serves release files from memory: `Ok` text, or `Err` for a file whose
    /// download fails. Fetching a file it does not list fails the test.
    struct FilesSource(Vec<(&'static str, std::result::Result<String, &'static str>)>);

    impl ChecksumSource for FilesSource {
        async fn fetch_text(&self, file: &Asset) -> Result<String> {
            match self.0.iter().find(|(name, _)| *name == file.name) {
                Some((_, Ok(text))) => Ok(text.clone()),
                Some((_, Err(e))) => Err(jdx_err::err!("{e}")),
                None => panic!("fetched {}, which no test file lists", file.name),
            }
        }
    }

    fn release_files(names: &[&str]) -> Vec<Asset> {
        names
            .iter()
            .map(|name| Asset {
                name: name.to_string(),
                url: format!("https://example.com/download/{name}"),
                url_api: String::new(),
            })
            .collect()
    }

    fn list(entries: &[(&str, &str)]) -> String {
        entries
            .iter()
            .map(|(hash, name)| format!("{hash}  {name}\n"))
            .collect()
    }

    #[tokio::test]
    async fn test_checksum_list_after_its_signature_is_used() {
        let assets = release_files(&[
            "tool-linux.tar.gz",
            "tool_1.0.0_checksums.txt.sig",
            "tool_1.0.0_checksums.txt",
        ]);
        let source = FilesSource(vec![
            (
                "tool_1.0.0_checksums.txt.sig",
                Ok("-----BEGIN PGP SIGNATURE-----".into()),
            ),
            (
                "tool_1.0.0_checksums.txt",
                Ok(list(&[(LINUX_SHA256, "tool-linux.tar.gz")])),
            ),
        ]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("the list holds the asset's checksum");
        assert_eq!(result.hash, LINUX_SHA256);
        assert_eq!(result.source_file, "tool_1.0.0_checksums.txt");
    }

    #[tokio::test]
    async fn test_every_checksum_list_is_searched_for_the_asset() {
        let assets = release_files(&[
            "tool-linux.tar.gz",
            "SHASUMS.txt.asc",
            "checksum-signing.pub",
            "checksums-darwin.txt",
            "checksums-linux.txt",
        ]);
        let source = FilesSource(vec![
            (
                "checksums-darwin.txt",
                Ok(list(&[(DARWIN_SHA256, "tool-darwin.tar.gz")])),
            ),
            (
                "checksums-linux.txt",
                Ok(list(&[(LINUX_SHA256, "tool-linux.tar.gz")])),
            ),
        ]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("the linux list holds the asset's checksum");
        assert_eq!(result.hash, LINUX_SHA256);
        assert_eq!(result.source_file, "checksums-linux.txt");
    }

    #[tokio::test]
    async fn test_md5_file_is_used_only_when_no_list_gives_a_stronger_hash() {
        const LINUX_MD5: &str = "3cc4e5e035a7858cab1da34de1a6ab30";
        let assets = release_files(&["tool-linux.tar.gz", "tool-linux.tar.gz.md5", "SHA256SUMS"]);
        let md5_file = || {
            (
                "tool-linux.tar.gz.md5",
                Ok(format!("{LINUX_MD5}  tool-linux.tar.gz\n")),
            )
        };
        let source = FilesSource(vec![
            md5_file(),
            (
                "SHA256SUMS",
                Ok(list(&[(LINUX_SHA256, "tool-linux.tar.gz")])),
            ),
        ]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("SHA256SUMS lists the asset");
        assert_eq!(
            result.to_string_formatted(),
            format!("sha256:{LINUX_SHA256}")
        );

        // A release whose only checksum is md5 is still checked against it.
        let assets = release_files(&["tool-linux.tar.gz", "tool-linux.tar.gz.md5"]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &FilesSource(vec![md5_file()]))
            .await
            .unwrap()
            .expect("the md5 file lists the asset");
        assert_eq!(result.to_string_formatted(), format!("md5:{LINUX_MD5}"));
    }

    #[tokio::test]
    async fn test_checksum_lists_that_do_not_name_the_asset_find_nothing() {
        let assets = release_files(&["tool-windows.zip", "checksums.txt"]);
        let source = FilesSource(vec![(
            "checksums.txt",
            Ok(list(&[(LINUX_SHA256, "tool-linux.tar.gz")])),
        )]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-windows.zip", &source)
            .await
            .unwrap();
        assert!(result.is_none(), "{result:?}");
    }

    #[tokio::test]
    async fn test_checksum_file_that_cannot_be_downloaded_fails_the_lookup() {
        let assets = release_files(&["tool-linux.tar.gz", "checksums.txt"]);
        let source = FilesSource(vec![("checksums.txt", Err("HTTP status 503"))]);
        let err = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("cannot verify tool-linux.tar.gz"), "{err}");
        assert!(err.contains("checksums.txt: HTTP status 503"), "{err}");
    }

    #[tokio::test]
    async fn test_unreadable_checksum_file_is_not_needed_when_another_lists_the_asset() {
        let assets = release_files(&[
            "tool-linux.tar.gz",
            "checksums-darwin.txt",
            "checksums-linux.txt",
        ]);
        let source = FilesSource(vec![
            ("checksums-darwin.txt", Err("HTTP status 503")),
            (
                "checksums-linux.txt",
                Ok(list(&[(LINUX_SHA256, "tool-linux.tar.gz")])),
            ),
        ]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("the linux list holds the asset's checksum");
        assert_eq!(result.hash, LINUX_SHA256);
    }

    /// Counts the bytes each thread allocates, so a test can tell how much
    /// memory one call took without other tests' allocations mixing in.
    struct CountingAllocator;

    thread_local! {
        static ALLOCATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    // SAFETY: every call is passed to the system allocator unchanged.
    unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let _ = ALLOCATED.try_with(|n| n.set(n.get() + layout.size()));
            // SAFETY: the caller's contract is the system allocator's.
            unsafe { std::alloc::System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            // SAFETY: the caller's contract is the system allocator's.
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(
            &self,
            ptr: *mut u8,
            layout: std::alloc::Layout,
            new_size: usize,
        ) -> *mut u8 {
            let _ = ALLOCATED.try_with(|n| n.set(n.get() + new_size));
            // SAFETY: the caller's contract is the system allocator's.
            unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static COUNTING_ALLOCATOR: CountingAllocator = CountingAllocator;

    /// Bytes allocated on this thread while `f` runs
    fn bytes_allocated_by<T>(f: impl FnOnce() -> T) -> usize {
        let before = ALLOCATED.with(|n| n.get());
        std::hint::black_box(f());
        ALLOCATED.with(|n| n.get()) - before
    }

    #[test]
    fn test_checksum_list_parsing_does_not_copy_the_list() {
        // One long line of words, many short lines, and many lines naming the
        // asset: none may cost memory in proportion to the list's size.
        let words = "a ".repeat(2 << 20);
        let lines = "a a\n".repeat(1 << 20);
        let entries = list(&[(LINUX_SHA256, "tool-linux.tar.gz")]).repeat(1 << 16);
        for (what, content) in [
            ("one long line", &words),
            ("many lines", &lines),
            ("many entries", &entries),
        ] {
            let allocated = bytes_allocated_by(|| parse_for_linux(content, "checksums.txt"));
            assert!(
                allocated < 64 << 10,
                "{what}: parsing a {} byte list allocated {allocated} bytes",
                content.len()
            );
        }
    }

    #[test]
    fn test_tagged_checksum_list_parsing_does_not_allocate_per_line() {
        let entries = format!("SHA256 (tool-darwin.tar.gz) = {DARWIN_SHA256}\n").repeat(1 << 16)
            + &format!("sha256 (tool-linux.tar.gz) = {LINUX_SHA256}\n");
        let mut result = None;
        let allocated = bytes_allocated_by(|| {
            result = Some(parse_for_linux(&entries, "checksums.txt"));
        });
        assert!(
            allocated < 64 << 10,
            "parsing a {} byte list allocated {allocated} bytes",
            entries.len()
        );
        let result = result.unwrap().unwrap().unwrap();
        assert_eq!(
            (result.algorithm.as_str(), result.hash.as_str()),
            ("sha256", LINUX_SHA256)
        );
    }

    #[test]
    fn test_strong_hash_wins_over_weak_one_whatever_the_list_is_named() {
        let md5 = "d41d8cd98f00b204e9800998ecf8427e";
        for source_file in ["checksums-md5.txt", "MD5SUMS", "checksums.txt"] {
            let content = format!(
                "MD5 (tool-linux.tar.gz) = {md5}\nSHA256 (tool-linux.tar.gz) = {LINUX_SHA256}\n"
            );
            let result = parse_for_linux(&content, source_file).unwrap().unwrap();
            assert_eq!(
                (result.algorithm.as_str(), result.hash.as_str()),
                ("sha256", LINUX_SHA256),
                "{source_file}"
            );
        }
    }

    #[test]
    fn test_coreutils_line_names_its_file() {
        let asset = "tool linux.zip";
        // (list, whether it gives the asset's hash)
        for (content, listed) in [
            (
                format!("{DARWIN_SHA256}  tool\n{LINUX_SHA256}  tool linux.zip\n"),
                true,
            ),
            (
                format!("{DARWIN_SHA256} *tool\n{LINUX_SHA256} *tool linux.zip \r\n"),
                true,
            ),
            (format!("{LINUX_SHA256}\ttool linux.zip\n"), true),
            (format!("{LINUX_SHA256}  ./tool linux.zip\n"), true),
            (format!("{LINUX_SHA256}  dist/tool linux.zip\n"), true),
            (
                format!("{LINUX_SHA256}  build output/tool linux.zip\n"),
                true,
            ),
            (
                format!("{LINUX_SHA256}  C:\\my builds\\tool linux.zip\n"),
                true,
            ),
            (format!("{LINUX_SHA256}  tool linux.zip.sig\n"), false),
            (format!("{LINUX_SHA256}  tool\n"), false),
            // `Key : value` lines of PowerShell `Format-List` output name no file
            (
                format!("Hash : {LINUX_SHA256}\nPath : C:\\my builds\\tool linux.zip\n"),
                false,
            ),
            // after a digest, a rest that starts with `:` is a path
            (format!("{LINUX_SHA256}  :dist/tool linux.zip\n"), true),
        ] {
            let result = parse_checksum_content(&content, asset, "sha256", "SHA256SUMS", false)
                .unwrap_or_else(|e| panic!("{content:?}: {e:#}"));
            assert_eq!(
                result.map(|r| r.hash),
                listed.then(|| LINUX_SHA256.to_string()),
                "{content:?}"
            );
        }
        let content = format!("{LINUX_SHA256}  tool linux.zip\n");
        assert!(
            parse_checksum_content(&content, "tool", "sha256", "SHA256SUMS", false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_checksum_file_named_after_the_stem_is_the_assets_own() {
        let assets = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        for (asset, sidecar, files, own) in [
            (
                "tool.tar.gz",
                "tool.tar.gz.sha256",
                &["tool.tar.gz"][..],
                true,
            ),
            (
                "tool.tar.gz",
                "tool.sha256",
                &["tool.tar.gz", "tool.sha256"][..],
                true,
            ),
            (
                "tool.tar.gz",
                "tool.sha256",
                &["tool.tar.gz", "tool.zip", "tool.sha256"][..],
                false,
            ),
            (
                "tool.tar.gz",
                "tool.sha256",
                &["tool.tar.gz", "tool"][..],
                false,
            ),
            ("tool", "tool.sha256", &["tool", "tool.tar.gz"][..], true),
            ("tool.tar.gz", "SHA256SUMS", &["tool.tar.gz"][..], false),
        ] {
            assert_eq!(
                is_checksum_file_of(sidecar, asset, &assets(files)),
                own,
                "{sidecar} for {asset} among {files:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_empty_checksum_file_named_after_the_stem_fails_the_lookup() {
        let assets = release_files(&["tool.tar.gz", "tool.sha256"]);
        let source = FilesSource(vec![("tool.sha256", Ok(String::new()))]);
        let err = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool.tar.gz", &source)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("cannot verify tool.tar.gz"),
            "{err}"
        );
    }

    const LINUX_SHA512: &str = "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e";

    /// Parse `content` as checksum file `source_file` for `tool-linux.tar.gz`
    fn parse_for_linux(content: &str, source_file: &str) -> Result<Option<ChecksumResult>> {
        let asset = "tool-linux.tar.gz";
        parse_checksum_content(
            content,
            asset,
            &detect_checksum_algorithm(source_file),
            source_file,
            is_checksum_file_of(source_file, asset, &[asset.to_string()]),
        )
    }

    #[test]
    fn test_checksum_entries_are_read_however_the_list_names_the_file() {
        for (source_file, content, algorithm, hash) in [
            (
                "checksums.txt",
                format!(
                    "{LINUX_SHA256}  ./tool-linux.tar.gz\n{DARWIN_SHA256}  ./tool-darwin.tar.gz"
                ),
                "sha256",
                LINUX_SHA256,
            ),
            (
                "checksums.txt",
                format!("{LINUX_SHA256}  dist/tool-linux.tar.gz"),
                "sha256",
                LINUX_SHA256,
            ),
            (
                "checksums.txt",
                format!("{LINUX_SHA256} *tool-linux.tar.gz"),
                "sha256",
                LINUX_SHA256,
            ),
            (
                "checksums.txt",
                format!("SHA256 (tool-linux.tar.gz) = {LINUX_SHA256}"),
                "sha256",
                LINUX_SHA256,
            ),
            (
                "checksums.txt",
                format!("SHA2-256(tool-linux.tar.gz)= {LINUX_SHA256}"),
                "sha256",
                LINUX_SHA256,
            ),
            (
                "checksums.txt",
                format!("{LINUX_SHA512}  tool-linux.tar.gz"),
                "sha512",
                LINUX_SHA512,
            ),
            (
                "SHASUMS512.txt",
                format!("{LINUX_SHA512}  tool-linux.tar.gz"),
                "sha512",
                LINUX_SHA512,
            ),
            (
                "checksums.txt",
                format!(
                    "MD5 (tool-linux.tar.gz) = d41d8cd98f00b204e9800998ecf8427e\n\
                     SHA256 (tool-linux.tar.gz) = {LINUX_SHA256}"
                ),
                "sha256",
                LINUX_SHA256,
            ),
            (
                "tool-linux.tar.gz.sha256",
                format!("{LINUX_SHA256}  -"),
                "sha256",
                LINUX_SHA256,
            ),
        ] {
            let result = parse_for_linux(&content, source_file)
                .unwrap_or_else(|e| panic!("{source_file} {content:?}: {e:#}"))
                .unwrap_or_else(|| panic!("{source_file} {content:?}: no checksum"));
            assert_eq!(
                (result.algorithm.as_str(), result.hash.as_str()),
                (algorithm, hash),
                "{source_file} {content:?}"
            );
        }
    }

    #[test]
    fn test_sidecar_hash_length_overrides_the_guess_from_the_tool_name() {
        // "md5" in the tool's name does not make the SHA-256 in its sidecar MD5
        let result = parse_checksum_content(
            LINUX_SHA256,
            "md5deep-linux.tar.gz",
            &detect_checksum_algorithm("md5deep-linux.tar.gz.sha256"),
            "md5deep-linux.tar.gz.sha256",
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.algorithm, "sha256");
        assert_eq!(result.hash, LINUX_SHA256);
    }

    #[test]
    fn test_checksum_entry_for_the_asset_without_a_usable_hash_is_an_error() {
        for (source_file, content) in [
            (
                "checksums.txt",
                format!("SHA3-256 (tool-linux.tar.gz) = {LINUX_SHA256}"),
            ),
            ("checksums.txt", "deadbeef  tool-linux.tar.gz".to_string()),
            (
                "checksums.txt",
                format!(
                    "{LINUX_SHA256}  linux/tool-linux.tar.gz\n{DARWIN_SHA256}  darwin/tool-linux.tar.gz"
                ),
            ),
            ("tool-linux.tar.gz.sha256", "not a hash".to_string()),
        ] {
            let result = parse_for_linux(&content, source_file);
            assert!(result.is_err(), "{source_file} {content:?}: {result:?}");
        }
    }

    /// `certutil -hashfile <file> SHA256` output, as ripgrep publishes it
    const CERTUTIL_SIDECAR: &str = "SHA256 hash of ripgrep-14.1.1-x86_64-pc-windows-msvc.zip:\r\n\
        d0f534024c42afd6cb4d38907c25cd2b249b79bbe6cc1dbee8e3e37c2b6e25a1\r\n\
        CertUtil: -hashfile command completed successfully.\r\n";
    /// PowerShell `Get-FileHash <file> | Format-List` output, as deno publishes it
    const GET_FILE_HASH_SIDECAR: &str = "\r\nAlgorithm : SHA256\r\n\
        Hash      : 06E13003A1E66CF8BC8DAA68DFA4E22A735F0E339CC99E3DFF585FAC32B06999\r\n\
        Path      : C:\\a\\deno\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip\r\n\r\n";

    #[test]
    fn test_sidecar_written_by_windows_hash_tools_gives_its_one_hash() {
        assert_eq!(CERTUTIL_SIDECAR.len(), 178);
        assert_eq!(GET_FILE_HASH_SIDECAR.len(), 177);
        for (asset, extension, content, hash) in [
            (
                "ripgrep-14.1.1-x86_64-pc-windows-msvc.zip",
                ".sha256",
                CERTUTIL_SIDECAR,
                "d0f534024c42afd6cb4d38907c25cd2b249b79bbe6cc1dbee8e3e37c2b6e25a1",
            ),
            (
                "deno-x86_64-pc-windows-msvc.zip",
                ".sha256sum",
                GET_FILE_HASH_SIDECAR,
                "06e13003a1e66cf8bc8daa68dfa4e22a735f0e339cc99e3dff585fac32b06999",
            ),
        ] {
            let sidecar = format!("{asset}{extension}");
            let result = parse_checksum_content(
                content,
                asset,
                &detect_checksum_algorithm(&sidecar),
                &sidecar,
                is_checksum_file_of(&sidecar, asset, &[asset.to_string()]),
            )
            .unwrap_or_else(|e| panic!("{asset}: {e:#}"))
            .unwrap_or_else(|| panic!("{asset}: no checksum"));
            assert_eq!(
                (result.algorithm.as_str(), result.hash.as_str()),
                ("sha256", hash)
            );
        }
        // The algorithm comes from the length of the hash, not the file name
        let content = format!("Algorithm : SHA512\r\nHash      : {LINUX_SHA512}\r\n");
        let result = parse_for_linux(&content, "tool-linux.tar.gz.sha256")
            .unwrap()
            .unwrap();
        assert_eq!(
            (result.algorithm.as_str(), result.hash.as_str()),
            ("sha512", LINUX_SHA512)
        );
        // A one-line sidecar naming another file (an asset renamed on upload)
        // gives its hash; the download check catches a file it does not match.
        let content = format!("{LINUX_SHA256}  tool-darwin.tar.gz");
        let result = parse_for_linux(&content, "tool-linux.tar.gz.sha256")
            .unwrap()
            .unwrap();
        assert_eq!(result.hash, LINUX_SHA256);
        // A list of several assets is never read this way
        let result = parse_for_linux(GET_FILE_HASH_SIDECAR, "checksums.txt").unwrap();
        assert!(result.is_none(), "{result:?}");
    }

    #[test]
    fn test_sidecar_without_exactly_one_standalone_hash_is_an_error() {
        let upper = LINUX_SHA256.to_ascii_uppercase();
        for content in [
            // two different hashes
            format!("Hash : {LINUX_SHA256}\r\nHash : {DARWIN_SHA256}\r\n"),
            // no hash at all
            "CertUtil: -hashfile command completed successfully.\r\n".to_string(),
            // a digest-length piece of a longer hex run
            format!("Hash : {LINUX_SHA256}00\r\n"),
            format!("Hash : 0{LINUX_SHA512}\r\n"),
            // a digest-length piece of a file name or path
            format!("Path : C:\\out\\tool-{LINUX_SHA256}.zip\r\n"),
            format!("Path : C:\\{LINUX_SHA256}\\tool.zip\r\n"),
        ] {
            let result = parse_for_linux(&content, "tool-linux.tar.gz.sha256");
            assert!(result.is_err(), "{content:?}: {result:?}");
        }
        // The same hash twice, in either case, is one hash
        let content = format!("Hash : {LINUX_SHA256}\r\nHash : {upper}\r\n");
        let result = parse_for_linux(&content, "tool-linux.tar.gz.sha256")
            .unwrap()
            .unwrap();
        assert_eq!(result.hash, LINUX_SHA256);
    }

    #[test]
    fn test_checksum_list_that_names_other_files_only_has_no_checksum() {
        // An entry for the signature does not mention the archive itself
        for content in [
            format!("{LINUX_SHA256}  tool-linux.tar.gz.sig"),
            format!("{LINUX_SHA256}  tool-darwin.tar.gz"),
            format!("SHA1 (tool-darwin.tar.gz) = {}", &LINUX_SHA256[..40]),
        ] {
            let result = parse_for_linux(&content, "checksums.txt").unwrap();
            assert!(result.is_none(), "{content:?}: {result:?}");
        }
    }

    #[tokio::test]
    async fn test_checksum_list_naming_the_asset_without_a_usable_hash_fails_the_lookup() {
        let assets = release_files(&["tool-linux.tar.gz", "checksums.txt"]);
        let source = FilesSource(vec![(
            "checksums.txt",
            Ok(format!("SHA3-256 (tool-linux.tar.gz) = {LINUX_SHA256}\n")),
        )]);
        let err = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("cannot verify tool-linux.tar.gz"), "{err}");
        assert!(
            err.contains("checksums.txt: lists tool-linux.tar.gz"),
            "{err}"
        );

        // Another list holding a usable hash is enough
        let assets = release_files(&["tool-linux.tar.gz", "checksums.txt", "SHA256SUMS"]);
        let source = FilesSource(vec![
            (
                "checksums.txt",
                Ok(format!("SHA3-256 (tool-linux.tar.gz) = {LINUX_SHA256}\n")),
            ),
            (
                "SHA256SUMS",
                Ok(list(&[(LINUX_SHA256, "tool-linux.tar.gz")])),
            ),
        ]);
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("SHA256SUMS holds the asset's checksum");
        assert_eq!(result.source_file, "SHA256SUMS");
    }
}
