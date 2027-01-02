//! Bottle tag selection.
//!
//! On macOS, Homebrew builds bottles per OS version (`arm64_sequoia`, ...). A
//! bottle built for an older macOS runs on a newer one, so we pick the newest
//! tag that is <= the host version — the same logic brew uses — falling back
//! to the version-independent `all` tag. Linux bottles have a single
//! per-architecture tag (`x86_64_linux`, `arm64_linux`).

use std::sync::LazyLock as Lazy;

use mise_util::cmd::cmd;

/// macOS major version -> bottle tag suffix, newest first. The `SYMBOLS` tables
/// of the Ruby shims hold the same releases.
const MACOS_VERSIONS: &[(u32, &str)] = &[
    (27, "golden_gate"),
    (26, "tahoe"),
    (15, "sequoia"),
    (14, "sonoma"),
    (13, "ventura"),
    (12, "monterey"),
    (11, "big_sur"),
];

static MACOS_VERSION: Lazy<Option<String>> = Lazy::new(|| {
    let version = cmd("sw_vers", ["-productVersion"]).read().ok()?;
    Some(version.trim().to_string()).filter(|version| !version.is_empty())
});

/// The version of macOS this Mac runs, such as `26.7.3`
pub(super) fn macos_version() -> Option<&'static str> {
    MACOS_VERSION.as_deref()
}

static MACOS_MAJOR: Lazy<u32> = Lazy::new(|| {
    let major = macos_version().and_then(|version| version.split('.').next()?.parse().ok());
    if major.is_none() {
        // without the OS version every versioned tag is filtered out and the
        // downstream "no bottle for this machine" error would be misleading
        warn!(
            "brew: cannot determine the macOS version from `sw_vers` — only version-independent ('all') bottles will match"
        );
    }
    major.unwrap_or(0)
});

/// Bottle tags acceptable on this machine, in preference order
pub(super) fn candidates() -> Vec<String> {
    let mut tags: Vec<String> = if cfg!(target_os = "macos") {
        macos_bottle_tags(*MACOS_MAJOR)
    } else if cfg!(target_arch = "aarch64") {
        vec!["arm64_linux".to_string()]
    } else {
        vec!["x86_64_linux".to_string()]
    };
    tags.push("all".to_string());
    tags
}

/// Tags of the bottles that run on this macOS release, newest first. A release
/// mise does not know yet gets those of every release before it.
fn macos_bottle_tags(host_major: u32) -> Vec<String> {
    MACOS_VERSIONS
        .iter()
        .filter(|(major, _)| *major <= host_major)
        .map(|(_, name)| format!("arm64_{name}"))
        .collect()
}

/// The host's tag for cask `variations`, or `None` on a macOS release mise
/// does not know yet. Unlike bottles, a cask variation must match exactly: the
/// top level describes the newest release, so the nearest older tag would
/// select an older build. brew-cask also runs on Intel Macs, which bottles do
/// not support, so the architecture comes from the host rather than assuming
/// arm64.
pub(super) fn cask_variation_tag() -> Option<String> {
    if cfg!(target_os = "macos") {
        macos_variation_tag(*MACOS_MAJOR, std::env::consts::ARCH)
    } else {
        candidates().into_iter().next()
    }
}

/// Homebrew spells Intel macOS tags as the bare release name (`sequoia`) and
/// every other one as `<arch>_<release>` (`arm64_sequoia`)
fn macos_variation_tag(major: u32, arch: &str) -> Option<String> {
    let (_, name) = MACOS_VERSIONS.iter().find(|(known, _)| *known == major)?;
    Some(if arch == "x86_64" {
        name.to_string()
    } else {
        format!("arm64_{name}")
    })
}

/// The host's exact preferred tag (for `variations` lookups)
pub(super) fn host_tag() -> String {
    candidates()
        .into_iter()
        .next()
        .unwrap_or_else(|| "all".to_string())
}

/// Ruby code that, put before a shim that looks at the host itself, makes it see
/// this macOS release on any machine.
#[cfg(all(test, unix))]
pub(super) fn fake_macos_host(version: &str) -> String {
    format!(
        r#"require "rbconfig"
RbConfig::CONFIG["host_os"] = "darwin"
module Kernel
  def `(command)
    raise "unexpected command: #{{command}}" unless command == "sw_vers -productVersion"
    "{version}\n"
  end
end
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cask_variation_tag_matches_only_a_known_macos_release() {
        assert_eq!(
            macos_variation_tag(15, "aarch64").as_deref(),
            Some("arm64_sequoia")
        );
        assert_eq!(
            macos_variation_tag(26, "aarch64").as_deref(),
            Some("arm64_tahoe")
        );
        assert_eq!(
            macos_variation_tag(27, "aarch64").as_deref(),
            Some("arm64_golden_gate")
        );
        assert_eq!(
            macos_variation_tag(15, "x86_64").as_deref(),
            Some("sequoia")
        );
        // a release newer than MACOS_VERSIONS must not borrow an older variation
        assert_eq!(macos_variation_tag(28, "aarch64"), None);
        // `sw_vers` failed
        assert_eq!(macos_variation_tag(0, "x86_64"), None);
    }

    #[test]
    fn bottle_tags_start_at_the_host_release_and_fall_back_to_older_ones() {
        let golden_gate = macos_bottle_tags(27);
        assert_eq!(
            golden_gate,
            [
                "arm64_golden_gate",
                "arm64_tahoe",
                "arm64_sequoia",
                "arm64_sonoma",
                "arm64_ventura",
                "arm64_monterey",
                "arm64_big_sur",
            ]
        );
        // a bottle for a newer release does not run on an older one
        assert_eq!(macos_bottle_tags(26), golden_gate[1..]);
        // a release newer than MACOS_VERSIONS still gets the newest bottles
        assert_eq!(macos_bottle_tags(28), golden_gate);
        // `sw_vers` failed
        assert!(macos_bottle_tags(0).is_empty());
    }

    #[test]
    fn ruby_shims_know_every_macos_release() {
        for (file, shim) in [
            ("shim.rb", include_str!("shim.rb")),
            ("cask_shim.rb", include_str!("cask_shim.rb")),
            (
                "tap_formula_metadata.rb",
                include_str!("tap_formula_metadata.rb"),
            ),
            ("tap_cask_metadata.rb", include_str!("tap_cask_metadata.rb")),
        ] {
            for (major, name) in MACOS_VERSIONS {
                let entry = format!("{name}: \"{major}\"");
                assert!(shim.contains(&entry), "{file} has no `{entry}`");
            }
        }
        // the other shims define their `on_<release>` methods from the table
        for (_, name) in MACOS_VERSIONS {
            let method = format!("def on_{name}(");
            assert!(
                include_str!("cask_shim.rb").contains(&method),
                "cask_shim.rb has no `{method}`"
            );
        }
    }
}
