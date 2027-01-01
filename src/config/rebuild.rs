use super::config_file::{config_root::config_root, saved_configs};
use super::monorepo::{monorepo_lockfile_root_from_dir, monorepo_lockfile_sharing_dirs};
use super::settings::{Settings, SettingsExt};
use crate::args::BackendArg;
use crate::file::display_path;
use crate::toolset::{ToolSource, ToolVersion, Toolset};
use crate::{dirs, file, lockfile, runtime_symlinks, shims};
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::{Context, Result};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Config, ConfigMap, is_global_config};

#[async_backtrace::framed]
pub async fn rebuild_shims_and_runtime_symlinks(
    config: &Arc<Config>,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    let changed_install_paths = new_versions
        .iter()
        .map(ToolVersion::install_path)
        .collect::<Vec<_>>();
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        new_versions,
        &changed_install_paths,
        &runtime_symlinks::changed_by_install(new_versions),
        lockfile_update_mode,
    )
    .await?;
    let generated =
        generate_lockfiles_after_changes(config, new_versions, lockfile_update_mode).await;
    crate::toolset::remember_needs_of_loaded_configs(config).await;
    generated
}

/// The projects of a monorepo whose own lockfiles an install updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LockedProjects {
    /// The one that mise runs in.
    #[default]
    Current,
    /// Also those that ask for one of these tools, which were named on the command line.
    Using(BTreeSet<String>),
    /// All of them.
    All,
}

/// [`rebuild_shims_and_runtime_symlinks`] for a command pointed at a shared
/// install directory (`mise install --system`): runtime links in `targeted_dirs`
/// are repaired, with sudo if needed, even when nothing new was installed there.
pub async fn rebuild_shims_and_runtime_symlinks_targeting(
    config: &Arc<Config>,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    targeted_dirs: &[PathBuf],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
    projects: LockedProjects,
) -> Result<()> {
    let changed_install_paths = new_versions
        .iter()
        .map(ToolVersion::install_path)
        .collect::<Vec<_>>();
    let link_paths = [
        runtime_symlinks::changed_by_install(new_versions).as_slice(),
        targeted_dirs,
    ]
    .concat();
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        new_versions,
        &changed_install_paths,
        &link_paths,
        lockfile_update_mode,
    )
    .await?;
    let generated = generate_lockfiles(config, new_versions, lockfile_update_mode, projects).await;
    crate::toolset::remember_needs_of_loaded_configs(config).await;
    generated
}

/// [`rebuild_shims_and_runtime_symlinks`] for versions to lock that were mostly there
/// before. Only `changed_paths` were installed.
pub async fn rebuild_shims_and_runtime_symlinks_locking(
    config: &Arc<Config>,
    ts: &Toolset,
    versions: &[ToolVersion],
    changed_paths: &[PathBuf],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        versions,
        changed_paths,
        changed_paths,
        lockfile_update_mode,
    )
    .await?;
    let generated = generate_lockfiles_after_changes(config, versions, lockfile_update_mode).await;
    crate::toolset::remember_needs_of_loaded_configs(config).await;
    generated
}

/// Run complete lockfile generation once the shim farm reflects the change.
///
/// `rebuild_shims_and_runtime_symlinks_for_changes` skips the merge-mode
/// lockfile update under `lockfile_mode = "generate"`, so every caller that can
/// change what the lockfile should contain has to run generation itself.
/// Without this, a config-only removal leaves the dropped tool's entry — and the
/// dependency sidecar it references — behind until the next install regenerates.
///
/// Call this only when the configuration actually changed. Generation resolves
/// and rewrites, so running it for a command that turned out to be a no-op would
/// both rewrite an unrelated stale lockfile and let a resolution failure fail a
/// command that had nothing to do.
pub async fn generate_lockfiles_after_changes(
    config: &Arc<Config>,
    new_versions: &[ToolVersion],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    generate_lockfiles(
        config,
        new_versions,
        lockfile_update_mode,
        LockedProjects::Current,
    )
    .await
}

async fn generate_lockfiles(
    config: &Arc<Config>,
    new_versions: &[ToolVersion],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
    projects: LockedProjects,
) -> Result<()> {
    if Settings::get().generate_lockfiles()
        && Settings::get().lockfile_enabled()
        && (!Settings::get().locked
            || lockfile_update_mode == lockfile::LockfileUpdateMode::AllowLocked)
    {
        lockfile::generate::ensure_install_succeeded()?;
        Box::pin(crate::frontend::generate_lockfiles_after_install(
            config.clone(),
            new_versions,
            lockfile_update_mode,
            projects,
        ))
        .await?;
    } else if Settings::get().generate_lockfiles()
        && !Settings::get().lockfile_enabled()
        // The edit is saved by now, so a warning mise cannot work out must not fail it.
        && let Err(err) = warn_lockfiles_left_elsewhere(config).await
    {
        warn!("could not check for lockfiles left alone: {err:#}");
    }
    Ok(())
}

/// The mise.toml files this command wrote whose tools no lockfile run over
/// `config` covers.
pub async fn saved_configs_elsewhere(config: &Arc<Config>) -> Result<Vec<PathBuf>> {
    fn loaded(config_files: &ConfigMap, path: &Path) -> bool {
        config_files
            .keys()
            .any(|loaded| lockfile::same_file_path(loaded, path))
    }
    let mut saved = saved_configs();
    saved.retain(|path| !is_global_config(path) && !loaded(&config.config_files, path));
    // A run in a monorepo also covers every config root.
    if !saved.is_empty() && config.monorepo_lockfile_root().is_some() {
        let union = config.monorepo_lockfile_union().await?;
        saved.retain(|path| !loaded(&union.config_files, path));
    }
    Ok(saved.into_iter().unique().collect())
}

/// The command that updates the lockfile of the config at `path`. It names the
/// environment of the file, which `-E` may have activated for this run only.
pub fn lock_command(path: &Path) -> String {
    let env = lockfile::extract_env_from_config_path(path)
        // Naming the environment of a file that loads without it would activate
        // that environment for the rest of the project.
        .filter(|_| {
            !super::discovery::is_conf_d_file(path) || crate::env::env_conf_d_in(&config_root(path))
        })
        .map(|env| format!(" -E {env}"))
        .unwrap_or_default();
    format!("mise -C {}{env} lock", display_path(config_root(path)))
}

/// Whether a tool of `view`, the config as seen from the directory of `path`,
/// would get another backend here than there. A short name resolves against the
/// config this command loaded, so a lockfile generated here would record the
/// wrong one. It is left alone, with a warning.
///
/// The config's own tools are compared by alias, which needs nothing resolved.
/// `tools` is everything being locked, such as task tools too, once resolved.
pub async fn leave_other_backends_lockfile(
    config: &Config,
    view: &Arc<Config>,
    path: &Path,
    lockfile_path: &Path,
    tools: &[(BackendArg, ToolVersion)],
) -> Result<bool> {
    let alias = |config: &Config, short: &str| {
        (
            config
                .all_aliases
                .get(short)
                .and_then(|alias| alias.backend.clone()),
            config.repo_urls.get(short).cloned(),
        )
    };
    let aliased_differently = |ba: &BackendArg| alias(config, &ba.short) != alias(view, &ba.short);
    let requests = view.get_tool_request_set().await?;
    // Only what this lockfile holds counts, not a global tool, say.
    let locked_here = |source: &ToolSource| {
        lockfile::lockfile_path_for_tool_source(view, source)
            .is_some_and(|(path, _)| lockfile::same_file_path(&path, lockfile_path))
    };
    let mut differs = requests.tools.iter().any(|(ba, requests)| {
        aliased_differently(ba) && requests.iter().any(|request| locked_here(request.source()))
    });
    if !differs && !tools.is_empty() {
        let lockfile = lockfile::Lockfile::read(lockfile_path)?;
        differs = tools.iter().any(|(ba, tv)| {
            aliased_differently(ba)
                // Such as a backend the registry has since moved the tool from.
                || lockfile
                    .locked_backend(&ba.short, Some(&tv.version))
                    .is_some_and(|locked| {
                        locked != tv.ba().stored_full()
                            && tv.ba().locked_backend_serves_registry_version(&locked)
                    })
        });
    }
    if differs {
        warn!(
            "not updating {}: its tools resolve to other backends here, run `{}`",
            display_path(lockfile_path),
            lock_command(path)
        );
    }
    Ok(differs)
}

/// Whether loading the configs of `dir` skips `file` as ignored.
fn loading_ignores(dir: &Path, file: &Path) -> bool {
    super::discovery::config_dir_is_ignored(dir, false)
        || super::discovery::config_path_is_ignored(file, false)
}

/// The project in `root` and, in a monorepo, the packages sharing its lockfile.
fn lockfile_start_dirs(root: &Path) -> Vec<PathBuf> {
    std::iter::once(root.to_path_buf())
        .chain(monorepo_lockfile_sharing_dirs(root))
        .collect()
}

/// The directories discovery walks from each of `starts`: it and those above it,
/// up to but not including one of `ceilings`, which may be the start itself.
fn walked_dirs(starts: &[PathBuf], ceilings: &HashSet<PathBuf>) -> IndexSet<PathBuf> {
    starts
        .iter()
        .flat_map(|dir| file::all_dirs(dir, ceilings).unwrap_or_default())
        .collect()
}

/// Whether `path` belongs to an environment that is not active. Only a run with
/// it active sees everything its lockfile holds, so that lockfile is left alone,
/// with a warning when there is one to go stale.
///
/// The name alone does not say: a `conf.d` file loads whatever it is called
/// unless `env_conf_d` is on, and the project may set that differently. One that
/// loads anyway still shares its lockfile with the environment's own config,
/// whose tools a run without the environment would drop.
pub async fn leave_inactive_env_lockfile(path: &Path) -> Result<bool> {
    // What that project ignores and loads cannot be told then.
    super::miserc::check_in(&config_root(path))?;
    let Some(env) = lockfile::extract_env_from_config_path(path)
        .filter(|env| !crate::env::MISE_ENV_WITH_AUTO.contains(env))
    else {
        return Ok(leave_differently_loaded_lockfile(path).await);
    };
    let root = config_root(path);
    let conf_d = super::discovery::is_conf_d_file(path);
    let on_there = conf_d && crate::env::env_conf_d_in(&root);
    let loads_here = super::loads_from_own_root(path).await?;
    let monorepo_root = monorepo_lockfile_root_from_dir(&root);
    let (lockfile_path, _) = lockfile::lockfile_path_for_config(path, monorepo_root.as_deref());
    // In a monorepo that config may belong to the root or to another package.
    // What it has locked stays in the lockfile even where a ceiling hides it
    // here, so the project and its packages are searched whatever the ceilings.
    let shared_with_env = conf_d && {
        let starts = lockfile_start_dirs(&root);
        let mut searched = walked_dirs(&starts, &crate::env::MISE_CEILING_PATHS);
        searched.extend(starts);
        searched
            .into_iter()
            .flat_map(|dir| {
                let files = super::discovery::config_files_in_dir_for_any_env(&dir);
                files
                    .into_iter()
                    .filter(move |file| !loading_ignores(&dir, file))
            })
            .any(|file| {
                !super::discovery::is_conf_d_file(&file)
                    && lockfile::extract_env_from_config_path(&file).as_ref() == Some(&env)
                    && lockfile::same_file_path(
                        &lockfile::lockfile_path_for_config(&file, monorepo_root.as_deref()).0,
                        &lockfile_path,
                    )
            })
    };
    if loads_here && !on_there && !shared_with_env {
        return Ok(leave_differently_loaded_lockfile(path).await);
    }
    if lockfile::lockfile_exists(&lockfile_path) {
        let reason = if conf_d && !on_there && !shared_with_env {
            "`env_conf_d` is on here but not there".to_string()
        } else {
            format!("the {env} environment is not active")
        };
        // The environment's own config needs it named, whatever `path` does.
        let command = if shared_with_env {
            format!("mise -C {} -E {env} lock", display_path(&root))
        } else {
            lock_command(path)
        };
        warn!(
            "not updating {}: {reason}, run `{command}`",
            display_path(&lockfile_path)
        );
    }
    Ok(true)
}

/// The environment that has to be active for `file` to load, by its name. A `conf.d`
/// fragment loads whatever it is called while `env_conf_d` is off.
pub(crate) fn environment_by_name(file: &Path, env_conf_d: bool) -> Option<String> {
    if super::discovery::is_conf_d_file(file) {
        super::discovery::conf_d_file_environment(file)
            .filter(|_| env_conf_d)
            .map(|(env, _)| env.to_string())
    } else {
        lockfile::environment_in_name(file)
    }
}

/// Whether the name of `file` lets it load with the active environments.
fn loads_by_name(file: &Path, env_conf_d: bool) -> bool {
    environment_by_name(file, env_conf_d)
        .is_none_or(|env| crate::env::MISE_ENV_WITH_AUTO.contains(&env))
}

/// Whether a run in the project of `path` would load other configs for its
/// lockfile than this one does: the `.miserc.toml` files that set
/// `ignored_config_paths`, `ceiling_paths` and `env_conf_d` are read from where
/// a run starts, as are relative ceilings. Seen from here, a config would then be
/// missing or extra, so the lockfile is left alone, with a warning.
async fn leave_differently_loaded_lockfile(path: &Path) -> bool {
    let root = config_root(path);
    let monorepo_root = monorepo_lockfile_root_from_dir(&root);
    let lockfile_of =
        |file: &Path| lockfile::lockfile_path_for_config(file, monorepo_root.as_deref()).0;
    let lockfile_path = lockfile_of(path);
    let idiomatic = super::filenames::load_idiomatic_filenames()
        .await
        .into_keys()
        .collect_vec();
    let starts = lockfile_start_dirs(&root);
    let dirs_here = walked_dirs(&starts, &crate::env::MISE_CEILING_PATHS);
    let dirs_there = walked_dirs(&starts, &crate::env::ceiling_paths_in(&root));
    let conf_d_here = crate::env::env_conf_d();
    let conf_d_there = crate::env::env_conf_d_in(&root);
    let ignored = super::config_file::ignored_here_and_in(&root);
    let differs = dirs_here
        .union(&dirs_there)
        .flat_map(|dir| {
            let files = super::discovery::project_config_files(dir, &idiomatic);
            files.into_iter().map(move |file| (dir, file))
        })
        .filter(|(dir, file)| {
            // A config above the project loads there whatever it locks, and may be
            // what says which lockfile is shared.
            let above = **dir != root && root.starts_with(dir);
            !is_global_config(file)
                && (above || lockfile::same_file_path(&lockfile_of(file), &lockfile_path))
        })
        .find_map(|(dir, file)| {
            let (ignored_here, ignored_there) = ignored(dir, &file);
            // Ignored for another reason than the setting, it loads in neither run.
            if !ignored_here && loading_ignores(dir, &file) {
                return None;
            }
            let (walked_here, walked_there) = (dirs_here.contains(dir), dirs_there.contains(dir));
            let here = walked_here && !ignored_here && loads_by_name(&file, conf_d_here);
            let there = walked_there && !ignored_there && loads_by_name(&file, conf_d_there);
            (here != there).then(|| {
                let reason = if walked_here != walked_there {
                    "`ceiling_paths` stops at another directory there".to_string()
                } else if ignored_here != ignored_there {
                    let (ignoring, loading) = if ignored_here {
                        ("here", "there")
                    } else {
                        ("there", "here")
                    };
                    format!(
                        "{} is ignored {ignoring} but not {loading}",
                        display_path(&file)
                    )
                } else {
                    "`env_conf_d` is set differently there".to_string()
                };
                (file, reason)
            })
        });
    let Some((file, reason)) = differs else {
        return false;
    };
    // Without the config that declares a monorepo, `lockfile_path` misses its root's.
    let stale = [lockfile_path.clone(), lockfile_of(&file)]
        .into_iter()
        .find(|lockfile| lockfile::lockfile_exists(lockfile));
    if let Some(lockfile_path) = stale {
        warn!(
            "not updating {}: {reason}, run `mise lock` in {}",
            display_path(&lockfile_path),
            display_path(&root)
        );
    }
    true
}

/// `lockfile = false` here turns off reading lockfiles for the whole run, so
/// generating another project's would drop what it has locked. Say which ones
/// were left alone, unless that project turns lockfiles off too.
async fn warn_lockfiles_left_elsewhere(config: &Arc<Config>) -> Result<()> {
    for path in saved_configs_elsewhere(config).await? {
        let view = match leave_inactive_env_lockfile(&path).await {
            Ok(true) => continue,
            Ok(false) => config.seen_from_config(&path).await,
            Err(err) => Err(err),
        };
        let view = match view {
            Ok(Some(view)) => view,
            Ok(None) => continue,
            Err(err) => {
                let monorepo_root = monorepo_lockfile_root_from_dir(&config_root(&path));
                let (lockfile_path, _) =
                    lockfile::lockfile_path_for_config(&path, monorepo_root.as_deref());
                if lockfile::lockfile_exists(&lockfile_path) {
                    warn!(
                        "not updating {}: lockfiles are disabled here, and its project \
                         could not be read: {err:#}, run `{}`",
                        display_path(&lockfile_path),
                        lock_command(&path)
                    );
                }
                continue;
            }
        };
        let (lockfile_path, _) =
            lockfile::lockfile_path_for_config(&path, view.monorepo_lockfile_root().as_deref());
        let wanted = match view.lockfile_setting() {
            Some(enabled) => enabled,
            None => lockfile::lockfile_exists(&lockfile_path),
        };
        if wanted {
            warn!(
                "not updating {}: lockfiles are disabled here, run `{}`",
                display_path(&lockfile_path),
                lock_command(&path)
            );
        }
    }
    Ok(())
}

/// Reconcile runtime links and shim farms after versions have been removed.
/// Removed versions determine which physical farm changed, but are not passed
/// to lockfile update logic as newly installed versions.
pub async fn rebuild_shims_and_runtime_symlinks_after_removal(
    config: &Arc<Config>,
    ts: &Toolset,
    removed_install_paths: &[PathBuf],
) -> Result<()> {
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        &[],
        removed_install_paths,
        removed_install_paths,
        lockfile::LockfileUpdateMode::Normal,
    )
    .await
}

/// Reconcile a shim farm after a configuration-only change, where there is no
/// installed or removed tool path from which to infer ownership.
pub async fn rebuild_shims_and_runtime_symlinks_for_scope(
    config: &Arc<Config>,
    ts: &Toolset,
    scope: shims::ShimScope,
) -> Result<()> {
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let changed_install_paths = match scope {
        shims::ShimScope::User => vec![dirs::INSTALLS.to_path_buf()],
        shims::ShimScope::System => vec![system_installs],
        shims::ShimScope::Both => vec![dirs::INSTALLS.to_path_buf(), system_installs],
    };
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        &[],
        &changed_install_paths,
        &changed_install_paths,
        lockfile::LockfileUpdateMode::Normal,
    )
    .await
}

/// Rebuild runtime symlinks and shims, and leave lockfiles alone. `ts` may have been
/// resolved offline, when a tool that is not installed has no version to lock.
pub async fn rebuild_links_and_shims(
    config: &Arc<Config>,
    ts: &Toolset,
    changed_install_paths: &[PathBuf],
    link_paths: &[PathBuf],
) -> Result<()> {
    crate::tool_uninstall_hooks::refresh(config, ts);
    measure!("rebuilding runtime symlinks", {
        runtime_symlinks::rebuild_for_toolset(config, ts, link_paths)
            .await
            .wrap_err("failed to rebuild runtime symlinks")?;
    });
    measure!("rebuilding shims", {
        let system_installs = Settings::get().system_installs_dir().to_path_buf();
        let installs_collocated = file::storage_paths_eq(&system_installs, &dirs::INSTALLS);
        let system_changed = installs_collocated
            || changed_install_paths
                .iter()
                .any(|path| path.starts_with(&system_installs));
        let user_changed = installs_collocated
            || changed_install_paths.is_empty()
            || changed_install_paths
                .iter()
                .any(|path| !path.starts_with(&system_installs));
        if user_changed {
            shims::reshim_for(config, ts, false, shims::ShimScope::User)
                .await
                .wrap_err("failed to rebuild user shims")?;
        }
        if system_changed {
            shims::reshim_for(config, ts, false, shims::ShimScope::System)
                .await
                .wrap_err("failed to rebuild system shims")?;
        }
    });
    Ok(())
}

async fn rebuild_shims_and_runtime_symlinks_for_changes(
    config: &Arc<Config>,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    changed_install_paths: &[PathBuf],
    link_paths: &[PathBuf],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    rebuild_links_and_shims(config, ts, changed_install_paths, link_paths).await?;
    if Settings::get().generate_lockfiles() {
        return Ok(());
    }
    lockfile::migrate_tool_lockfiles(config)?;
    // Snapshot the lockfiles' platform keys BEFORE update_lockfiles writes
    // current-platform entries — auto-lock uses this to tell a curated lockfile
    // (existing entries are authoritative) from a fresh one (expand to common).
    let pre_install_platforms = if new_versions.is_empty() {
        Default::default()
    } else {
        lockfile::snapshot_pre_install_platforms(config, ts, new_versions)
    };
    let tool_config_locked =
        lockfile::tool_config_locked_lockfiles(config, lockfile_update_mode).await;
    let has_deferred_provenance = measure!("updating lockfiles", {
        lockfile::update_lockfiles(
            config,
            ts,
            new_versions,
            lockfile_update_mode,
            &tool_config_locked,
        )
        .await
        .wrap_err("failed to update lockfiles")?
    });
    if !new_versions.is_empty() || has_deferred_provenance {
        measure!("auto-locking platforms", {
            lockfile::auto_lock_new_versions(
                config,
                ts,
                new_versions,
                &pre_install_platforms,
                lockfile_update_mode,
                &tool_config_locked,
            )
            .await
            .wrap_err("failed to auto-lock platforms")?;
        });
    }

    Ok(())
}
