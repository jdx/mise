use std::path::PathBuf;

use indexmap::{IndexMap, IndexSet};
use jdx_err::Result;

use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{self, ConfigFile};
use crate::config::{ConfigPathOptions, GlobalWriteSection, resolve_target_config_path};
use crate::env;
use crate::file::display_path;
use crate::system;
use crate::system::driver::{self, Action, DriverOpts};
use crate::system::history::OperationScope;
use crate::system::packages::PackageRequest;

/// Add packages to `[bootstrap.packages]` and install them
///
/// Like `mise use` for tools: writes a `"manager:package" = "version"` entry to
/// the local mise.toml (or the global config with `-g`), then installs anything
/// missing. If the manager is not available on this machine, such as `apt:` on
/// macOS, the entry is written without installing.
///
/// Pin a version with `@`, as in `apt:curl@8.5.0-2`; without `@`, or with
/// `@latest`, the entry is `"latest"`. Homebrew puts versions in formula and
/// cask names (`brew:postgresql@17`, `brew-cask:temurin@17`), so there `@` is
/// part of the name. mas takes numeric App Store IDs and nix takes attribute
/// paths or flake references, so neither accepts `@version`. aur, flatpak,
/// flatpak-user, pacman, and snap accept `@version` but cannot install a pin,
/// so installing skips those entries with a warning.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "u",
    verbatim_doc_comment,
    example(
        "mise bootstrap packages use apt:curl winget:BurntSushi.ripgrep.MSVC",
        help = "Declare apt and winget packages; each machine installs the ones it can"
    ),
    example(
        "mise bootstrap packages use brew:jq brew-cask:firefox",
        help = "On macOS, add a formula and a cask"
    ),
    example(
        "mise bootstrap packages use -g brew:postgresql@17",
        help = "Add a versioned Homebrew formula to the global config"
    ),
    example(
        "mise bootstrap packages use apt:curl@8.5.0-2",
        help = "Pin an apt package to a version"
    )
)]
pub(crate) struct SystemUse {
    /// Packages in `manager:package[@version]` form
    #[usage(value_name = "PACKAGE", required = true)]
    packages: Vec<String>,

    /// Write to the config file for this environment (mise.<ENV>.toml)
    #[usage(long, short, value_name = "ENV", conflicts = ["global", "path"])]
    env: Option<String>,

    /// Write to the global config (~/.config/mise/config.toml) instead of the
    /// local one
    ///
    /// New entries go to the `write_targets.packages` file when that setting is
    /// set.
    #[usage(long, short)]
    global: bool,

    /// Show what would change without writing config or installing
    #[usage(long, short = 'n')]
    pub(crate) dry_run: bool,

    /// Write to this config file or directory
    #[usage(
        long,
        short,
        visible_alias = "file",
        value_name = "PATH",
        conflicts = "global"
    )]
    path: Option<PathBuf>,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Write the package declarations without checking or installing packages
    #[usage(long)]
    no_install: bool,
}

impl SystemUse {
    pub(crate) async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap packages use", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let mut by_mgr: IndexMap<String, Vec<PackageRequest>> = IndexMap::new();
        let mut entries: Vec<(String, String)> = vec![];
        for spec in &self.packages {
            let (mgr, request) = system::parse_use_spec(spec)?;
            // `brew_cask:` and `brew-cask:` in one command are the same manager
            let mgr = by_mgr
                .keys()
                .find(|known| system::is_same_manager(known, &mgr))
                .cloned()
                .unwrap_or(mgr);
            let key = format!("{mgr}:{}", request.name);
            let version = request.version.clone().unwrap_or_else(|| "latest".into());
            // the same package twice: the last version wins, in the config
            // entry and the install request alike
            match entries.iter_mut().find(|(k, _)| k == &key) {
                Some(entry) => entry.1 = version,
                None => entries.push((key, version)),
            }
            let requests = by_mgr.entry(mgr).or_default();
            match requests.iter_mut().find(|r| r.name == request.name) {
                Some(r) => *r = request,
                None => requests.push(request),
            }
        }
        // resolve managers before touching the config file so a typo'd
        // manager doesn't get written
        let mut mgrs = system::packages_from_requests(by_mgr, &config)?;
        system::attach_package_sources(&config, &mut mgrs);

        let (existing_global_paths, has_new_global_entries) =
            self.global_write_paths(&config, &entries)?;
        let path = resolve_target_config_path(ConfigPathOptions {
            global: self.global,
            path: self.path.clone(),
            env: self.env.clone(),
            cwd: None,
            prefer_toml: true,        // [bootstrap] only exists in mise.toml
            prevent_home_local: true, // in $HOME, write the global config
            override_file: false,
            global_write_section: Some(GlobalWriteSection::Packages),
            existing_global_paths,
            has_new_global_entries,
            read_only: self.dry_run,
        })?;
        // Read the file being written, loaded or not (`--path`, `--env`):
        // its own entry is what keeps snap and winget options.
        let declared = system::declared_packages_in_file(&path)?;
        system::attach_entry_options(&declared, &mut mgrs)?;
        // update an entry of the file under the spelling that it has there
        for (key, _) in &mut entries {
            if !declared.contains_key(key)
                && let Some(existing) = declared
                    .keys()
                    .find(|existing| system::is_same_package(existing, key))
            {
                key.clone_from(existing);
            }
        }
        let check_repeated = |owners: IndexMap<String, String>| -> Result<()> {
            for (key, _) in &entries {
                if let Some((_, block)) = owners.iter().find(|(name, _)| {
                    *name == key
                        || (!declared.contains_key(key) && system::is_same_package(name, key))
                }) {
                    jdx_err::bail!(
                        "{key} is generated by [bootstrap.repeat.{block}] in {}; edit the repeat block instead",
                        display_path(&path)
                    );
                }
            }
            Ok(())
        };
        if self.dry_run {
            // Never load or render an untrusted target just to preview a write.
            if path.exists() && config_file::is_path_trusted(&path) {
                let cf = MiseToml::from_file(&path)?;
                check_repeated(
                    system::bootstrap_host::package_blocks_for_edit(&config, &cf).await?,
                )?;
            }
            for (key, version) in &entries {
                miseprintln!("{}: \"{key}\" = \"{version}\"", display_path(&path));
            }
        } else {
            let _lock = config_file::lock_for_edit(&path)?;
            let mut cf = if path.exists() {
                MiseToml::from_file(&path)?
            } else {
                MiseToml::init(&path)
            };
            check_repeated(system::bootstrap_host::package_blocks_for_edit(&config, &cf).await?)?;
            for (key, version) in &entries {
                cf.update_bootstrap_package(key, version)?;
            }
            cf.save()?;
            info!(
                "{}: added {}",
                display_path(&path),
                entries
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        if self.no_install {
            return Ok(());
        }

        // the options a later apply would read, from the config as now written
        #[cfg(unix)]
        {
            let (config, unwritten) = if self.dry_run {
                let change = system::UnwrittenPackages {
                    path: &path,
                    declared: &declared,
                    written: &entries,
                };
                (config, Some(change))
            } else {
                (crate::config::Config::reset().await?, None)
            };
            system::attach_formula_options(&config, unwritten, &mut mgrs);
        }

        // unlike `mise bootstrap packages apply apt:x`, an unavailable manager is not
        // an error here: writing apt: entries from a mac into a shared repo
        // config is the point of a declarative file. Say so (except in
        // dry-run, where nothing was written), then install best-effort for
        // this machine.
        if !self.dry_run {
            for mp in &mgrs {
                if !mp.disabled
                    && let Some(reason) = mp.manager.unavailable_reason_async().await
                {
                    info!(
                        "{}: {} — added to config without installing",
                        mp.manager.name(),
                        reason
                    );
                }
            }
        }
        let opts = DriverOpts {
            manager: None,
            explicit: true,
            allow_unavailable_manager: true,
            dry_run: self.dry_run,
            update: false,
            yes: self.yes,
            install_previewed: false,
        };
        driver::run(mgrs, Action::Install, &opts).await
    }

    fn global_write_paths(
        &self,
        config: &crate::config::Config,
        entries: &[(String, String)],
    ) -> Result<(IndexSet<PathBuf>, bool)> {
        if !(self.global || env::in_home_dir()) || self.path.is_some() || self.env.is_some() {
            return Ok((Default::default(), false));
        }
        let requested = entries
            .iter()
            .map(|(spec, _)| spec.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let mut paths = IndexSet::new();
        let mut existing = std::collections::BTreeSet::new();
        let files = system::bootstrap_host::view_map_of(config, &config.config_files);
        for (path, cf) in &files {
            if !crate::config::is_global_config(path)
                || crate::config::is_system_config(path)
                || crate::config::is_override_config(path)
            {
                continue;
            }
            if let Some(bootstrap) = cf.bootstrap_config() {
                for spec in bootstrap.packages.keys() {
                    for requested in &requested {
                        if system::is_same_package(spec, requested) {
                            paths.insert(path.clone());
                            existing.insert(requested.clone());
                        }
                    }
                }
            }
        }
        Ok((paths, existing.len() != requested.len()))
    }
}
