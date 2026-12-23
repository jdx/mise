//! What rustup has installed, read from the files it keeps, so that the usual
//! "is everything there?" check does not have to start rustup.
//!
//! This is only used to confirm that everything requested is installed. When it
//! cannot read or recognize something it returns nothing, and when something
//! looks missing the caller asks rustup, which stays the authority.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::rustup_component_suffix_is_host_triple;

/// rustup's `settings.toml` version for the directory layout read here.
const SETTINGS_VERSION: &str = "12";
/// The `rust-installer-version` of the `components` list read here.
const INSTALLER_VERSION: &str = "3";

#[derive(Deserialize)]
struct RustupSettings {
    version: String,
    profile: Option<String>,
    default_host_triple: Option<String>,
}

pub(super) struct Toolchain {
    /// rustup's configured profile.
    pub(super) profile: String,
    /// Named as `rustup component list --installed` prints them.
    pub(super) components: BTreeSet<String>,
    /// Named as `rustup target list --installed` prints them.
    pub(super) targets: BTreeSet<String>,
}

/// Reads the toolchain rustup would select for `name`, such as `stable` or
/// `1.99.0`. `host` is the triple rustup is assumed to install when its
/// settings do not name one.
pub(super) fn read(rustup_home: &Path, name: &str, host: &str) -> Option<Toolchain> {
    let settings = fs::read_to_string(rustup_home.join("settings.toml")).ok()?;
    let settings: RustupSettings = toml::from_str(&settings).ok()?;
    if settings.version != SETTINGS_VERSION {
        return None;
    }
    let dir = toolchain_dir(
        &rustup_home.join("toolchains"),
        name,
        settings.default_host_triple.as_deref(),
        host,
    )?;
    let rustlib = dir.join("lib").join("rustlib");
    let installer = fs::read_to_string(rustlib.join("rust-installer-version")).ok()?;
    // A linked or partly installed toolchain has no channel manifest, and
    // rustup refuses to list its components.
    if installer.trim() != INSTALLER_VERSION
        || !rustlib.join("multirust-channel-manifest.toml").is_file()
    {
        return None;
    }
    let installed = fs::read_to_string(rustlib.join("components")).ok()?;
    let mut components = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for line in installed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(target) = line.strip_prefix("rust-std-") {
            targets.insert(target.to_string());
        }
        // rustup lists a component such as `clippy-preview` as `clippy`.
        components.insert(line.replacen("-preview", "", 1));
    }
    Some(Toolchain {
        profile: settings.profile.unwrap_or_else(|| "default".to_string()),
        components,
        targets,
    })
}

fn toolchain_dir(
    toolchains: &Path,
    name: &str,
    configured_host: Option<&str>,
    host: &str,
) -> Option<PathBuf> {
    // A name that already carries its host, such as `stable-<triple>`.
    let exact = toolchains.join(name);
    if exact.is_dir() {
        return Some(exact);
    }
    let dir = toolchains.join(format!("{name}-{}", configured_host.unwrap_or(host)));
    // Without a configured host, a second toolchain of this name for another
    // host leaves it unclear which one rustup would pick.
    if configured_host.is_none() {
        for entry in fs::read_dir(toolchains).ok()? {
            let other = entry.ok()?.file_name();
            let other_host = other
                .to_str()
                .and_then(|other| other.strip_prefix(name)?.strip_prefix('-'));
            if other_host
                .is_some_and(|other| other != host && rustup_component_suffix_is_host_triple(other))
            {
                return None;
            }
        }
    }
    dir.is_dir().then_some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "x86_64-unknown-linux-gnu";

    fn rustup_home(settings: &str, toolchain: &str, components: &[&str]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("settings.toml"), settings).unwrap();
        add_toolchain(home.path(), toolchain, components);
        home
    }

    fn add_toolchain(home: &Path, toolchain: &str, components: &[&str]) {
        let rustlib = home.join("toolchains").join(toolchain).join("lib/rustlib");
        fs::create_dir_all(&rustlib).unwrap();
        fs::write(rustlib.join("rust-installer-version"), "3").unwrap();
        fs::write(rustlib.join("multirust-channel-manifest.toml"), "").unwrap();
        fs::write(rustlib.join("components"), components.join("\n")).unwrap();
    }

    #[test]
    fn reads_components_and_targets_as_rustup_names_them() {
        let home = rustup_home(
            "version = \"12\"\nprofile = \"minimal\"\n",
            &format!("stable-{HOST}"),
            &[
                "clippy-preview-x86_64-unknown-linux-gnu",
                "rust-src",
                "rust-std-x86_64-unknown-linux-gnu",
                "rust-std-wasm32-unknown-unknown",
            ],
        );
        let toolchain = read(home.path(), "stable", HOST).unwrap();
        assert_eq!(toolchain.profile, "minimal");
        assert!(
            toolchain
                .components
                .contains("clippy-x86_64-unknown-linux-gnu")
        );
        assert!(toolchain.components.contains("rust-src"));
        assert_eq!(
            toolchain.targets,
            BTreeSet::from(["wasm32-unknown-unknown".into(), HOST.into()])
        );
        // A host-qualified request names its directory itself.
        assert!(read(home.path(), &format!("stable-{HOST}"), HOST).is_some());
        assert!(read(home.path(), "beta", HOST).is_none());
    }

    #[test]
    fn defaults_to_the_default_profile_and_the_configured_host() {
        let home = rustup_home(
            "version = \"12\"\ndefault_host_triple = \"aarch64-apple-darwin\"\n",
            "1.99.0-aarch64-apple-darwin",
            &["rust-src"],
        );
        add_toolchain(home.path(), &format!("1.99.0-{HOST}"), &[]);
        let toolchain = read(home.path(), "1.99.0", HOST).unwrap();
        assert_eq!(toolchain.profile, "default");
        assert!(toolchain.components.contains("rust-src"));
    }

    #[test]
    fn leaves_anything_unclear_to_rustup() {
        let name = format!("stable-{HOST}");
        let newer_layout = rustup_home("version = \"13\"\n", &name, &[]);
        assert!(read(newer_layout.path(), "stable", HOST).is_none());

        // The only toolchain is for a host rustup may not select.
        let other_host = rustup_home("version = \"12\"\n", "stable-aarch64-apple-darwin", &[]);
        assert!(read(other_host.path(), "stable", HOST).is_none());

        let two_hosts = rustup_home("version = \"12\"\n", &name, &[]);
        add_toolchain(two_hosts.path(), "stable-x86_64-unknown-linux-musl", &[]);
        assert!(read(two_hosts.path(), "stable", HOST).is_none());

        let partial = rustup_home("version = \"12\"\n", &name, &[]);
        fs::remove_file(
            partial
                .path()
                .join("toolchains")
                .join(&name)
                .join("lib/rustlib/multirust-channel-manifest.toml"),
        )
        .unwrap();
        assert!(read(partial.path(), "stable", HOST).is_none());
    }
}
