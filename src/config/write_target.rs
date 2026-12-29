use super::settings::Settings;
use crate::file::display_path;
use crate::{dirs, env, file, lockfile};
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::{Result, bail};
use path_absolutize::Absolutize;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;

use super::discovery::{
    config_file_from_dir, config_file_in_dir, first_config_file, load_config_paths,
    nearest_local_config_file,
};
use super::filenames::TOML_CONFIG_FILENAMES;
use super::global_config::{
    config_files_with_incoming, config_set_contains, global_write_candidates, is_override_config,
    system_config_files,
};
use super::warnings::{
    home_tool_versions_path, use_toml_adds_home_tool_versions, warn_use_toml_disabled,
};
use super::{config_file, settings};

/// the preferred global config file to write to, or the path where it should be created.
/// Uses first_config_file() to pick the lowest-precedence non-local TOML (i.e., config.toml
/// rather than config.local.toml) so that `mise use -g` writes to config.toml.
/// See: https://github.com/jdx/mise/discussions/8236
pub fn global_config_path() -> PathBuf {
    let files = global_write_candidates();
    let path = first_config_file(&files)
        .cloned()
        .or_else(|| env::MISE_GLOBAL_CONFIG_FILE.clone())
        .unwrap_or_else(|| dirs::CONFIG.join("config.toml"));
    // Without MISE_USE_TOML=0 this would be a TOML file in the config directory.
    if use_toml_adds_home_tool_versions() && path == home_tool_versions_path() {
        warn_use_toml_disabled();
    }
    path
}

/// The shared global config file: where declarations meant for every
/// machine go. `MISE_GLOBAL_CONFIG_FILE`, else the global TOML file that
/// already exists (`mise.toml` when that is what the user keeps), else
/// `config.toml`. An explicitly selected global file is honored even when
/// it is `.local.toml`; implicit selection prefers a shared file.
pub fn global_shared_config_path() -> PathBuf {
    let local = |path: &PathBuf| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".local.toml"))
    };
    // an explicit global file is the one mise loads: declarations go there
    // (writing TOML into a file that is not TOML fails, rather than landing
    // in a file that is never read)
    if let Some(path) = env::MISE_GLOBAL_CONFIG_FILE.clone() {
        return path;
    }
    let files = global_write_candidates();
    first_config_file(&files)
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml") && !local(path))
        .cloned()
        .unwrap_or_else(|| dirs::CONFIG.join("config.toml"))
}

/// The preferred system config file to write to, or the path where it should be created.
pub fn system_config_path() -> PathBuf {
    let files = system_config_files();
    first_config_file(&files)
        .cloned()
        .or_else(|| env::MISE_SYSTEM_CONFIG_FILE.clone())
        .unwrap_or_else(|| dirs::SYSTEM_CONFIG.join("config.toml"))
}

/// the top-most mise.toml (local or global)
pub fn top_toml_config() -> Option<PathBuf> {
    load_config_paths(&TOML_CONFIG_FILENAMES, false)
        .iter()
        .filter(|p| !is_override_config(p))
        .find(|p| p.to_string_lossy().ends_with(".toml"))
        .map(|p| p.to_path_buf())
}

pub static ALL_TOML_CONFIG_FILES: Lazy<IndexSet<PathBuf>> = Lazy::new(|| {
    load_config_paths(&TOML_CONFIG_FILENAMES, false)
        .into_iter()
        .collect()
});

/// The lowest-precedence TOML config in the nearest local config directory, or
/// the path where it should be written.
pub fn local_toml_config_path() -> PathBuf {
    static CWD: Lazy<PathBuf> = Lazy::new(|| PathBuf::from("."));
    local_toml_config_path_from_dir(dirs::CWD.as_ref().unwrap_or(&CWD))
}

/// The lowest-precedence TOML config in the nearest directory that has one.
///
/// This matches the write-target rule from the docs: choose the highest-precedence
/// directory first, then the lowest-precedence file inside that directory.
pub(crate) fn local_toml_config_path_from_dir(cwd: &Path) -> PathBuf {
    nearest_local_config_file(cwd, &TOML_CONFIG_FILENAMES)
        .unwrap_or_else(|| cwd.join(&*env::MISE_DEFAULT_CONFIG_FILENAME))
}

/// A global configuration section with an optional configured default write target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalWriteSection {
    Tools,
    Packages,
    Dotfiles,
}

impl GlobalWriteSection {
    fn configured_path(self) -> Option<PathBuf> {
        let targets = &Settings::get().write_targets;
        match self {
            Self::Tools => targets.tools.clone(),
            Self::Packages => targets.packages.clone(),
            Self::Dotfiles => targets.dotfiles.clone(),
        }
    }

    fn setting_name(self) -> &'static str {
        match self {
            Self::Tools => "settings.write_targets.tools",
            Self::Packages => "settings.write_targets.packages",
            Self::Dotfiles => "settings.write_targets.dotfiles",
        }
    }
}

/// Options for resolving target config file path
#[derive(Debug, Default)]
pub struct ConfigPathOptions {
    pub global: bool,
    pub path: Option<PathBuf>,
    pub env: Option<String>,
    pub cwd: Option<PathBuf>,
    pub prefer_toml: bool,
    pub prevent_home_local: bool,
    /// Write to the global override file (`--override`). `env` then selects
    /// `config.{env}.override.toml` instead of the base override file.
    pub override_file: bool,
    /// The section whose configured global default may be used.
    pub global_write_section: Option<GlobalWriteSection>,
    /// Global config files that already declare the entries being updated.
    ///
    /// The caller deliberately supplies only global files and only when no
    /// explicit `--path` or environment selector was requested. Keeping the
    /// policy here makes every section use the same precedence rules.
    pub existing_global_paths: IndexSet<PathBuf>,
    /// Whether the requested global write also contains a new declaration.
    ///
    /// A command cannot safely write an existing declaration and a new one to
    /// different files in one atomic config edit. Callers set this only for
    /// section-aware global writes, after checking the requested entries.
    pub has_new_global_entries: bool,
    /// The caller only reads the file, so a `..` that goes up from a link in `path` is not
    /// refused: that check guards writes, and is made for every caller that leaves this unset.
    pub read_only: bool,
}

fn configured_global_write_path(section: GlobalWriteSection) -> Result<Option<PathBuf>> {
    let Some(path) = section.configured_path() else {
        return Ok(None);
    };
    let path = file::replace_path(&path);
    if !path.is_absolute() {
        bail!(
            "{} must resolve to an absolute path",
            section.setting_name()
        );
    }
    if path.is_dir() {
        bail!(
            "{} must name a config file, not a directory: {}",
            section.setting_name(),
            display_path(&path)
        );
    }
    if !is_loadable_global_write_path(&path) {
        bail!(
            "{} must name a global config file that mise loads (such as config.toml or conf.d/*.toml): {}",
            section.setting_name(),
            display_path(&path)
        );
    }
    Ok(Some(path))
}

fn is_loadable_global_write_path(path: &Path) -> bool {
    if let Some(global_config_file) = &*env::MISE_GLOBAL_CONFIG_FILE {
        return lockfile::same_file_path(global_config_file, path);
    }
    let incoming = BTreeSet::from([path.to_path_buf()]);
    config_set_contains(&config_files_with_incoming(&dirs::CONFIG, &incoming), path)
}

/// Unified config file path resolution for both `mise use` and `mise set`
///
/// This function centralizes the logic for determining which config file to target
/// based on various options, ensuring consistent behavior between commands.
pub fn resolve_target_config_path(opts: ConfigPathOptions) -> Result<PathBuf> {
    let cwd = match opts.cwd {
        Some(ref path) => path.clone(),
        None => env::current_dir()?,
    };

    if opts.override_file {
        return override_config_path(opts.env.as_deref());
    }

    // If path is provided, handle it (file or directory) - explicit paths take precedence.
    // Absolutized once here so every arm returns an absolute path: a relative one would still
    // resolve correctly against the cwd for reads, but it silently disables the monorepo lockfile
    // redirection in `lockfile::lockfile_path_for_config`, which compares against an absolute root.
    if let Some(ref path) = opts.path {
        // Absolutizing drops a `..` by name, so one that goes up from a link is refused first:
        // the system resolves it beside where the link leads, a different file from the one
        // the absolute path names. A caller that only reads gets the file the system opens.
        let path = if opts.read_only {
            config_file::absolutize_as_opened(path)?
        } else {
            config_file::refuse_parent_dir_out_of_link("write", path)?;
            path.absolutize()?.to_path_buf()
        };
        if path.is_file() {
            return Ok(path);
        } else if path.is_dir() {
            let resolved = config_file_in_dir(&path);
            if opts.prefer_toml && !resolved.to_string_lossy().ends_with(".toml") {
                // For TOML-only commands, ensure we get a TOML file in the specified directory
                return Ok(path.join(&*env::MISE_DEFAULT_CONFIG_FILENAME));
            }
            return Ok(resolved);
        } else {
            // Path doesn't exist yet, return it as-is
            return Ok(path);
        }
    }

    // If global flag is set and no explicit path provided, update an existing
    // declaration in place before considering an opt-in section default.
    if opts.global {
        return resolve_global_write_path(&opts);
    }

    // If env-specific config is requested
    if let Some(ref env_name) = opts.env {
        let dotfile_path = cwd.join(format!(".mise.{}.toml", env_name));
        if dotfile_path.exists() {
            return Ok(dotfile_path);
        } else {
            return Ok(cwd.join(format!("mise.{}.toml", env_name)));
        }
    }

    // If we're in HOME directory and prevent_home_local is true, use global config
    if opts.prevent_home_local && env::in_home_dir() {
        return resolve_global_write_path(&opts);
    }

    // Default: determine based on current directory
    if opts.prefer_toml {
        // For TOML-only commands, choose the nearest config directory and write
        // to its lowest-precedence TOML file.
        Ok(local_toml_config_path_from_dir(&cwd))
    } else {
        // For mise use, use existing config_file_from_dir logic which respects ASDF compat
        Ok(config_file_from_dir(&cwd))
    }
}

/// The global override file `--override` writes to, or the path where it should be created.
/// The override tier is never a default write target; only this explicit request selects it.
pub fn override_config_path(environment: Option<&str>) -> Result<PathBuf> {
    if env::MISE_GLOBAL_CONFIG_FILE.is_some() {
        bail!(
            "--override is unavailable because MISE_GLOBAL_CONFIG_FILE is set, which makes it the only global config and disables config.override.toml"
        );
    }
    Ok(match environment {
        Some(environment) => dirs::CONFIG.join(format!("config.{environment}.override.toml")),
        None => dirs::CONFIG.join("config.override.toml"),
    })
}

fn resolve_global_write_path(opts: &ConfigPathOptions) -> Result<PathBuf> {
    if let Some(section) = opts.global_write_section {
        if opts.existing_global_paths.len() > 1 {
            let paths = opts
                .existing_global_paths
                .iter()
                .map(|path| display_path(path).to_string())
                .join(", ");
            bail!(
                "requested entries are declared in multiple global config files ({paths}); use --path to choose one"
            );
        }
        if let Some(path) = opts.existing_global_paths.first() {
            if opts.has_new_global_entries {
                let new_entry_path =
                    configured_global_write_path(section)?.unwrap_or_else(global_config_path);
                if !crate::lockfile::same_file_path(path, &new_entry_path) {
                    bail!(
                        "requested entries include existing declarations in {} and new declarations for {}; run separate commands or use --path",
                        display_path(path),
                        display_path(&new_entry_path),
                    );
                }
            }
            return Ok(path.clone());
        }
        return global_section_write_path(section, global_config_path);
    }
    Ok(global_config_path())
}

/// The global file where a new `section` entry goes: the section's `write_targets`
/// file when it is set, otherwise `default`. Warns when a non-global config set the
/// target, since that file is ignored.
pub fn global_section_write_path(
    section: GlobalWriteSection,
    default: impl FnOnce() -> PathBuf,
) -> Result<PathBuf> {
    let path = configured_global_write_path(section)?.unwrap_or_else(default);
    let key = section.setting_name().trim_start_matches("settings.");
    if let Some(ignored) = settings::ignored_write_target(key) {
        warn!(
            "{key} in {} is ignored because it only applies from global config; writing to {}",
            display_path(&ignored),
            display_path(&path)
        );
    }
    Ok(path)
}

#[cfg(test)]
mod write_target_tests {
    use super::*;
    use crate::config::global_config::is_active_env_config_file;

    fn set(paths: &[&str]) -> IndexSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn env_config_files_are_not_global_write_targets() {
        let envs = vec!["work".to_string()];
        for f in [
            "config.work.toml",
            "config.work.local.toml",
            "mise.work.toml",
        ] {
            assert!(is_active_env_config_file(Path::new(f), &envs), "{f}");
        }
        for f in [
            "config.toml",
            "config.local.toml",
            "config.other.toml",
            "work.toml",
        ] {
            assert!(!is_active_env_config_file(Path::new(f), &envs), "{f}");
        }
    }

    #[test]
    fn a_drop_in_never_wins_over_tool_versions() {
        // `global_config_files` lists conf.d entries first and appends `~/.tool-versions`
        // after them, so a fallback that does not skip drop-ins hands one back — and
        // `global_config_path`, refusing it, creates a `config.toml` rather than writing to
        // the `.tool-versions` sitting right there. That ordering is what makes this
        // reachable, and nothing else in the file says so.
        let files = set(&[
            "/home/u/.config/mise/conf.d/10-drop-in.toml",
            "/home/u/.tool-versions",
        ]);
        assert_eq!(
            first_config_file(&files),
            Some(&PathBuf::from("/home/u/.tool-versions"))
        );
    }

    #[test]
    fn nothing_but_drop_ins_means_no_write_target() {
        // Every caller turns `None` into a config of its own, which is the wanted outcome:
        // creating `config.toml` beats editing somebody's drop-in.
        let files = set(&["/home/u/.config/mise/conf.d/10-drop-in.toml"]);
        assert_eq!(first_config_file(&files), None);
    }

    #[test]
    fn a_real_config_still_wins() {
        let files = set(&[
            "/home/u/.config/mise/conf.d/10-drop-in.toml",
            "/home/u/.config/mise/config.toml",
            "/home/u/.tool-versions",
        ]);
        assert_eq!(
            first_config_file(&files),
            Some(&PathBuf::from("/home/u/.config/mise/config.toml"))
        );
    }

    #[test]
    fn tool_versions_stays_deprioritised() {
        // Control for the change above: `.tool-versions` is skipped *while choosing* and only
        // returned when nothing else qualifies. Excluding drop-ins outright must not turn that
        // preference into an exclusion as well.
        let files = set(&["/proj/.tool-versions", "/proj/mise.toml"]);
        assert_eq!(
            first_config_file(&files),
            Some(&PathBuf::from("/proj/mise.toml"))
        );

        let only = set(&["/proj/.tool-versions"]);
        assert_eq!(
            first_config_file(&only),
            Some(&PathBuf::from("/proj/.tool-versions"))
        );
    }

    #[test]
    fn global_section_updates_its_single_existing_file() {
        let existing = PathBuf::from("/home/u/.config/mise/conf.d/10-tools.toml");
        let resolved = resolve_target_config_path(ConfigPathOptions {
            global: true,
            global_write_section: Some(GlobalWriteSection::Tools),
            existing_global_paths: IndexSet::from_iter([existing.clone()]),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(resolved, existing);
    }

    #[test]
    fn global_section_requires_an_explicit_path_for_ambiguous_existing_entries() {
        let err = resolve_target_config_path(ConfigPathOptions {
            global: true,
            global_write_section: Some(GlobalWriteSection::Packages),
            existing_global_paths: IndexSet::from_iter([
                PathBuf::from("/home/u/.config/mise/conf.d/10-packages.toml"),
                PathBuf::from("/home/u/.config/mise/conf.d/20-packages.toml"),
            ]),
            ..Default::default()
        })
        .unwrap_err();

        assert!(err.to_string().contains("use --path to choose one"));
    }

    #[test]
    fn global_section_requires_separate_commands_for_existing_and_new_entries_with_different_targets()
     {
        let err = resolve_target_config_path(ConfigPathOptions {
            global: true,
            global_write_section: Some(GlobalWriteSection::Tools),
            existing_global_paths: IndexSet::from_iter([PathBuf::from(
                "/home/u/.config/mise/conf.d/legacy-tools.toml",
            )]),
            has_new_global_entries: true,
            ..Default::default()
        })
        .unwrap_err();

        assert!(err.to_string().contains("run separate commands"));
    }

    #[test]
    fn explicit_global_path_wins_over_section_defaults_and_existing_entries() {
        let explicit = PathBuf::from("/tmp/explicit-tools.toml");
        let resolved = resolve_target_config_path(ConfigPathOptions {
            global: true,
            path: Some(explicit.clone()),
            global_write_section: Some(GlobalWriteSection::Tools),
            existing_global_paths: IndexSet::from_iter([PathBuf::from(
                "/home/u/.config/mise/conf.d/10-tools.toml",
            )]),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(resolved, explicit.absolutize().unwrap().to_path_buf());
    }

    #[test]
    fn global_section_targets_must_be_discoverable() {
        let temp = tempfile::tempdir().unwrap();
        let config_root = temp.path().join("mise");
        let fragment = config_root.join("conf.d/10-tools.toml");

        let incoming = BTreeSet::from([fragment.clone()]);
        let discovered = config_files_with_incoming(&config_root, &incoming);
        assert!(config_set_contains(&discovered, &fragment));

        let ignored = config_root.join("tools.toml");
        let incoming = BTreeSet::from([ignored.clone()]);
        let discovered = config_files_with_incoming(&config_root, &incoming);
        assert!(!config_set_contains(&discovered, &ignored));
    }
}
