//! What rustup has installed, read from the files it keeps, so that the usual
//! "is everything there?" check does not have to start rustup.
//!
//! This is only used to confirm that everything requested is installed. When it
//! cannot read or recognize something it returns nothing, and when something
//! looks missing the caller asks rustup, which stays the authority.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// rustup's `settings.toml` version for the directory layout read here.
const SETTINGS_VERSION: &str = "12";
/// The `rust-installer-version` of the `components` list read here.
const INSTALLER_VERSION: &str = "3";
/// The line of a channel manifest rustup can read.
const MANIFEST_VERSION: &str = "manifest-version = \"2\"";
/// The `config_version` of `multirust-config.toml` read here.
const CONFIG_VERSION: &str = "1";

#[derive(Deserialize)]
struct RustupSettings {
    version: String,
    profile: Option<String>,
    /// `default_host_triple` before rustup 1.29.1.
    #[serde(alias = "default_host_triple")]
    default_host_tuple: Option<String>,
    default_toolchain: Option<String>,
}

/// A toolchain's `multirust-config.toml`, rustup's record of what it installed.
/// rustup rejects one without these fields.
#[derive(Deserialize)]
struct ToolchainConfig {
    config_version: String,
    components: Vec<ConfiguredComponent>,
}

#[derive(Deserialize)]
struct ConfiguredComponent {
    pkg: String,
    target: String,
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
/// `1.99.0`. `host` is the triple this mise was built for.
pub(super) fn read(rustup_home: &Path, name: &str, host: &str) -> Option<Toolchain> {
    let settings = fs::read_to_string(rustup_home.join("settings.toml")).ok()?;
    let settings: RustupSettings = toml::from_str(&settings).ok()?;
    if settings.version != SETTINGS_VERSION {
        return None;
    }
    let dir = toolchain_dir(&rustup_home.join("toolchains"), name, &settings, host)?;
    let rustlib = dir.join("lib").join("rustlib");
    let installer = fs::read_to_string(rustlib.join("rust-installer-version")).ok()?;
    // A partly installed, damaged or locally built toolchain has no usable
    // channel manifest, and rustup refuses to list its components.
    if installer.trim() != INSTALLER_VERSION || !has_supported_manifest(&rustlib) {
        return None;
    }
    // rustup only lists what its own record names, whatever files are there.
    let configured = configured_components(&rustlib)?;
    let installed = fs::read_to_string(rustlib.join("components")).ok()?;
    let mut components = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for line in installed
        .lines()
        .map(str::trim)
        .filter(|line| configured.contains(*line))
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

/// Only the head of the manifest is read, since the whole is about a megabyte.
fn has_supported_manifest(rustlib: &Path) -> bool {
    let Ok(manifest) = fs::File::open(rustlib.join("multirust-channel-manifest.toml")) else {
        return false;
    };
    BufReader::new(manifest)
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.starts_with('['))
        .any(|line| line.trim() == MANIFEST_VERSION)
}

/// Named as in the `components` list.
fn configured_components(rustlib: &Path) -> Option<BTreeSet<String>> {
    let config = fs::read_to_string(rustlib.join("multirust-config.toml")).ok()?;
    let config: ToolchainConfig = toml::from_str(&config).ok()?;
    if config.config_version != CONFIG_VERSION {
        return None;
    }
    let names = config.components.into_iter().map(|component| {
        // `*` marks a component that is not for any one target, such as `rust-src`.
        match component.target.as_str() {
            "*" => component.pkg,
            target => format!("{}-{target}", component.pkg),
        }
    });
    Some(names.collect())
}

fn toolchain_dir(
    toolchains: &Path,
    name: &str,
    settings: &RustupSettings,
    host: &str,
) -> Option<PathBuf> {
    let configured = settings.default_host_tuple.as_deref();
    let carries = |name: &str, host: &str| {
        name.strip_suffix(host)
            .is_some_and(|channel| channel.ends_with('-'))
    };
    // A name that already carries its host, such as `stable-<triple>`.
    let dir = if carries(name, host) || configured.is_some_and(|host| carries(name, host)) {
        toolchains.join(name)
    } else if let Some(configured) = configured {
        toolchains.join(format!("{name}-{configured}"))
    } else {
        // rustup picks its own host, which need not be the one mise was built
        // for. Take the two to agree only if the default toolchain and every
        // other installed one are for that host.
        if !carries(settings.default_toolchain.as_deref()?, host) {
            return None;
        }
        for entry in fs::read_dir(toolchains).ok()? {
            let entry = entry.ok()?;
            // Linked toolchains are symlinks, under names that say nothing.
            if entry.file_type().ok()?.is_dir() && !carries(entry.file_name().to_str()?, host) {
                return None;
            }
        }
        toolchains.join(format!("{name}-{host}"))
    };
    // `rustup toolchain link` makes a symlink, and rustup does not manage the
    // components of what it points to.
    (dir.is_dir() && !dir.is_symlink()).then_some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "x86_64-unknown-linux-gnu";

    /// Settings as rustup writes them when no host was chosen explicitly.
    const SETTINGS: &str =
        "version = \"12\"\ndefault_toolchain = \"stable-x86_64-unknown-linux-gnu\"\n";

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
        fs::write(
            rustlib.join("multirust-channel-manifest.toml"),
            format!("{MANIFEST_VERSION}\ndate = \"2026-01-01\"\n\n[pkg.rustc]\n"),
        )
        .unwrap();
        fs::write(rustlib.join("components"), components.join("\n")).unwrap();
        // A whole name as `pkg` spells the same component as `pkg` and `target`.
        let mut config: String = components
            .iter()
            .map(|component| format!("[[components]]\npkg = \"{component}\"\ntarget = \"*\"\n"))
            .collect();
        if config.is_empty() {
            config = "components = []\n".to_string();
        }
        write_config(
            home,
            toolchain,
            &format!("config_version = \"1\"\n{config}"),
        );
    }

    fn write_config(home: &Path, toolchain: &str, config: &str) {
        let rustlib = home.join("toolchains").join(toolchain).join("lib/rustlib");
        fs::write(rustlib.join("multirust-config.toml"), config).unwrap();
    }

    #[test]
    fn reads_components_and_targets_as_rustup_names_them() {
        let home = rustup_home(
            &format!("{SETTINGS}profile = \"minimal\"\n"),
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
        for key in ["default_host_tuple", "default_host_triple"] {
            let home = rustup_home(
                &format!("version = \"12\"\n{key} = \"aarch64-apple-darwin\"\n"),
                "1.99.0-aarch64-apple-darwin",
                &["rust-src"],
            );
            add_toolchain(home.path(), &format!("1.99.0-{HOST}"), &[]);
            let toolchain = read(home.path(), "1.99.0", HOST).unwrap();
            assert_eq!(toolchain.profile, "default");
            assert!(toolchain.components.contains("rust-src"));
        }
    }

    #[test]
    fn counts_only_what_rustup_records_as_installed() {
        let name = format!("stable-{HOST}");
        let home = rustup_home(
            SETTINGS,
            &name,
            &[
                &format!("rustc-{HOST}"),
                "rust-src",
                &format!("cargo-{HOST}"),
            ],
        );
        write_config(
            home.path(),
            &name,
            &format!(
                "config_version = \"1\"\n\
                 [[components]]\npkg = \"rustc\"\ntarget = \"{HOST}\"\n\
                 [[components]]\npkg = \"rust-src\"\ntarget = \"*\"\n"
            ),
        );
        let toolchain = read(home.path(), "stable", HOST).unwrap();
        assert_eq!(
            toolchain.components,
            BTreeSet::from([format!("rustc-{HOST}"), "rust-src".into()])
        );

        write_config(
            home.path(),
            &name,
            "config_version = \"2\"\ncomponents = []\n",
        );
        assert!(read(home.path(), "stable", HOST).is_none());
        fs::remove_file(
            home.path()
                .join("toolchains")
                .join(&name)
                .join("lib/rustlib/multirust-config.toml"),
        )
        .unwrap();
        assert!(read(home.path(), "stable", HOST).is_none());
    }

    #[test]
    fn leaves_anything_unclear_to_rustup() {
        let name = format!("stable-{HOST}");
        // What each case below spoils is otherwise readable.
        let intact = rustup_home(SETTINGS, &name, &[]);
        assert!(read(intact.path(), "stable", HOST).is_some());

        let newer_layout = rustup_home("version = \"13\"\n", &name, &[]);
        assert!(read(newer_layout.path(), "stable", HOST).is_none());

        // The only toolchain is for a host rustup may not select.
        let other_host = rustup_home(SETTINGS, "stable-aarch64-apple-darwin", &[]);
        assert!(read(other_host.path(), "stable", HOST).is_none());

        // rustup's host is not the one mise was built for, or is not shown.
        for settings in [
            "version = \"12\"\n",
            "version = \"12\"\ndefault_toolchain = \"stable-x86_64-unknown-linux-musl\"\n",
            "version = \"12\"\ndefault_toolchain = \"mine\"\n",
        ] {
            let unknown_host = rustup_home(settings, &name, &[]);
            assert!(read(unknown_host.path(), "stable", HOST).is_none());
        }

        // Another host's toolchain, of this name or not, leaves it unclear.
        for other in [
            "stable-x86_64-unknown-linux-musl",
            "beta-aarch64-unknown-linux-gnu",
        ] {
            let two_hosts = rustup_home(SETTINGS, &name, &[]);
            add_toolchain(two_hosts.path(), other, &[]);
            assert!(read(two_hosts.path(), "stable", HOST).is_none());
        }

        let partial = rustup_home(SETTINGS, &name, &[]);
        fs::remove_file(
            partial
                .path()
                .join("toolchains")
                .join(&name)
                .join("lib/rustlib/multirust-channel-manifest.toml"),
        )
        .unwrap();
        assert!(read(partial.path(), "stable", HOST).is_none());

        for manifest in ["", "manifest-version = \"3\"\n"] {
            let damaged = rustup_home(SETTINGS, &name, &[]);
            let rustlib = damaged.path().join("toolchains").join(&name);
            fs::write(
                rustlib.join("lib/rustlib/multirust-channel-manifest.toml"),
                manifest,
            )
            .unwrap();
            assert!(read(damaged.path(), "stable", HOST).is_none());
        }

        for config in [
            "config_version = \"1\"\n",
            "config_version = \"1\"\n[[components]]\npkg = \"rust-src\"\n",
        ] {
            let damaged = rustup_home(SETTINGS, &name, &["rust-src"]);
            write_config(damaged.path(), &name, config);
            assert!(read(damaged.path(), "stable", HOST).is_none());
        }

        // A custom name is not looked up as a directory of its own.
        let custom = rustup_home(SETTINGS, "mine", &[]);
        assert!(read(custom.path(), "mine", HOST).is_none());
    }

    #[test]
    fn ignores_stray_files_among_the_toolchains() {
        let home = rustup_home(SETTINGS, &format!("stable-{HOST}"), &[]);
        fs::write(home.path().join("toolchains/.DS_Store"), "").unwrap();
        assert!(read(home.path(), "stable", HOST).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn leaves_linked_toolchains_to_rustup() {
        let home = rustup_home(SETTINGS, "dist", &[]);
        let toolchains = home.path().join("toolchains");
        let linked = format!("mine-{HOST}");
        std::os::unix::fs::symlink(toolchains.join("dist"), toolchains.join(&linked)).unwrap();
        assert!(read(home.path(), &linked, HOST).is_none());
    }
}
