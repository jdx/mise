use crate::config::config_file::ConfigFile;
use crate::file::display_path;
use crate::tera::contains_template_syntax;
use crate::{dirs, env, file};
use indexmap::IndexMap;
use path_absolutize::Absolutize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::definitions::{
    CascadedTaskConfig, TaskConfigEntries, cascade_through_root, cascaded_task_config_for_dir_with,
};
use super::include_glob::expand_bounded_task_include;
use super::includes::{
    TASK_DIR_ENTRY_LIMIT, TaskIncludeFile, is_remote_task_include, select_task_include_toml_files,
    task_include_selects_script, user_global_task_includes,
};
use super::{resolve_task_include_plan, root_cascaded_task_config};
use crate::config::discovery::{all_dirs, is_conf_d_folder_file, load_config_paths};
use crate::config::filenames::{DEFAULT_CONFIG_FILENAMES, has_own_config_filename};
use crate::config::global_config::{
    global_config_files, is_global_config, override_config_files, system_config_files,
};
use crate::config::monorepo::{
    dir_is_in_enclosing_monorepo, enclosing_monorepo_roots, find_monorepo_config,
};
use crate::config::{ConfigMap, config_file, configs_at_root};

/// Whether `path` is the script a task of the trusted configs runs, judged from what the configs
/// declare as written, with neither the config nor its tasks loaded. A task's script is judged as
/// a script whatever its name, so `mise trust` approves a dot-named one, such as `.deploy`, as the
/// run and completion judge it, not as the config its name would make it.
///
/// Loading the config renders its `[vars]` and `[env]`, and loading its tasks renders their
/// descriptions, sources and directories. A template can run a command (`exec()`), and approving
/// one file must not run what a trusted config says. So the config files are only parsed, and
/// this compares only what needs no rendering: a task's literal `file` in a config or in a TOML
/// task file, and the scripts of the task includes. The task roots are those discovery loads, and
/// each root's includes and files are chosen by the code discovery uses
/// ([`resolve_task_include_plan`] and `includes::select_task_include_files`), from the literal
/// entries: a templated include is left out, and a root with a templated exclude counts for
/// nothing. A TOML task file counts only if discovery would load it without asking for trust. A
/// script left out is judged by its name, as before; so is one that only a task template's `file`
/// names.
pub async fn is_declared_task_script(path: &Path) -> bool {
    let Ok(path) = path.absolutize().map(|path| path.into_owned()) else {
        return false;
    };
    let mut config_files = ConfigMap::new();
    for cf_path in load_config_paths(&DEFAULT_CONFIG_FILENAMES, false) {
        if !config_file::is_trusted(&cf_path) {
            continue;
        }
        match config_file::parse(&cf_path).await {
            Ok(cf) => {
                config_files.insert(cf_path, cf);
            }
            Err(err) => debug!("reading {} for its tasks: {err:#}", display_path(&cf_path)),
        }
    }
    let names_script = |cf: &Arc<dyn ConfigFile>| {
        let root = cf.config_root();
        cf.tasks()
            .iter()
            .filter_map(|task| task.file.as_deref())
            .any(|file| task_file_names_script(file, &root, &path))
    };
    config_files.values().any(names_script)
        || declared_task_roots(&config_files)
            .iter()
            .any(|root| task_root_declares_script(root, &config_files, &path))
}

/// A task root as [`load_task_sources_from_configs`] receives it.
struct DeclaredTaskRoot<'a> {
    dir: PathBuf,
    configs: Vec<&'a Arc<dyn ConfigFile>>,
    cascaded_task_config: Option<CascadedTaskConfig>,
    default_includes: Option<Vec<String>>,
}

/// The task roots that task discovery loads for the current directory, read with
/// [`TaskConfigEntries::Literal`]. This mirrors the walk of `load_local_tasks_with_context` over
/// the directories from here up, `load_global_tasks` and `load_override_tasks` over the global
/// configs, and the split of each into conf.d folder roots by
/// [`load_tasks_from_configs_and_folders`]. Monorepo projects below the current one, which load
/// only for `--all` or a path, are left out.
fn declared_task_roots(config_files: &ConfigMap) -> Vec<DeclaredTaskRoot<'_>> {
    let mut roots = vec![];
    let local_config_files = config_files
        .iter()
        .filter(|(_, cf)| !is_global_config(cf.get_path()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<ConfigMap>();
    let monorepo_root = find_monorepo_config(config_files).map(|config| config.root);
    let enclosing_roots = monorepo_root
        .as_deref()
        .map(|root| enclosing_monorepo_roots(config_files, root))
        .unwrap_or_default();
    for dir in all_dirs().unwrap_or_default() {
        if mise_util::testing::in_tests() && !dir.starts_with(*dirs::HOME) {
            continue;
        }
        if let Some(monorepo_root) = &monorepo_root
            && dir_is_in_enclosing_monorepo(&dir, monorepo_root, &enclosing_roots)
        {
            continue;
        }
        // The same configs, borrowed from `config_files`.
        let configs = configs_at_root(&dir, &local_config_files)
            .into_iter()
            .filter_map(|cf| config_files.values().find(|loaded| Arc::ptr_eq(loaded, cf)))
            .collect();
        let Ok(cascaded_task_config) = cascaded_task_config_for_dir_with(
            &dir,
            &local_config_files,
            TaskConfigEntries::Literal,
        ) else {
            // A templated exclude cascading from a parent fails the read, and the root is left
            // out on purpose: resolving the exclude would render a template while approving, and
            // ignoring it could approve a script through a file discovery excludes. A script
            // only that root names is then approved as a config, as before this scan.
            continue;
        };
        push_declared_task_roots(&mut roots, &dir, configs, cascaded_task_config, None);
    }
    // The global tasks, then the override tasks, each with configs seen once.
    let tiers = [
        (
            vec![
                (true, global_config_files()),
                (false, system_config_files()),
            ],
            false,
        ),
        (vec![(false, override_config_files())], true),
    ];
    for (scopes, no_default_includes) in tiers {
        let mut seen_configs = BTreeSet::new();
        for (user_scope, config_paths) in scopes {
            let configs = config_paths
                .iter()
                .rev()
                .filter_map(|path| {
                    let path = file::desymlink_path(path);
                    config_files
                        .iter()
                        .find(|(loaded, _)| file::desymlink_path(loaded) == path)
                        .map(|(_, cf)| cf)
                })
                .filter(|cf| seen_configs.insert(file::desymlink_path(cf.get_path())))
                .collect::<Vec<_>>();
            let default_includes = if user_scope {
                Some(user_global_task_includes(!configs.is_empty()))
            } else if configs.is_empty() {
                continue;
            } else {
                no_default_includes.then(Vec::new)
            };
            push_declared_task_roots(
                &mut roots,
                &env::MISE_GLOBAL_CONFIG_ROOT,
                configs,
                None,
                default_includes,
            );
        }
    }
    roots
}

/// `dir` and the conf.d folder roots among `configs`, as
/// [`load_tasks_from_configs_and_folders`] splits them.
fn push_declared_task_roots<'a>(
    roots: &mut Vec<DeclaredTaskRoot<'a>>,
    dir: &Path,
    configs: Vec<&'a Arc<dyn ConfigFile>>,
    cascaded_task_config: Option<CascadedTaskConfig>,
    default_includes: Option<Vec<String>>,
) {
    let mut by_root: IndexMap<PathBuf, Vec<&'a Arc<dyn ConfigFile>>> = IndexMap::new();
    by_root.insert(dir.to_path_buf(), vec![]);
    for cf in configs {
        let root = if is_conf_d_folder_file(cf.get_path()) {
            cf.config_root()
        } else {
            dir.to_path_buf()
        };
        by_root.entry(root).or_default().push(cf);
    }
    let mut folder_cascaded_task_config = cascaded_task_config.clone();
    // A templated exclude at `dir` fails here, and in `dir`'s own include plan too.
    if cascade_through_root(
        &mut folder_cascaded_task_config,
        dir,
        &by_root[dir],
        TaskConfigEntries::Literal,
    )
    .is_err()
    {
        return;
    }
    if let Some(tc) = &mut folder_cascaded_task_config {
        tc.task_config.includes = None;
    }
    let mut cascaded_task_config = Some(cascaded_task_config);
    let mut default_includes = Some(default_includes);
    for (root, configs) in by_root {
        roots.push(DeclaredTaskRoot {
            dir: root,
            configs,
            cascaded_task_config: cascaded_task_config
                .take()
                .unwrap_or_else(|| folder_cascaded_task_config.clone()),
            default_includes: default_includes.take().flatten(),
        });
    }
}

/// Whether the includes of the task root `root` select `path` as a script, or a TOML task file
/// whose task names it as its `file`.
fn task_root_declares_script(
    root: &DeclaredTaskRoot,
    config_files: &ConfigMap,
    path: &Path,
) -> bool {
    let cascaded_task_config =
        root_cascaded_task_config(&root.configs, root.cascaded_task_config.as_ref());
    let Ok(plan) = resolve_task_include_plan(
        &root.dir,
        &root.configs,
        cascaded_task_config,
        root.default_includes.clone(),
        config_files,
        TaskConfigEntries::Literal,
    ) else {
        return false;
    };
    plan.includes
        .iter()
        .filter(|include| !is_remote_task_include(include))
        .flat_map(|include| {
            expand_bounded_task_include(
                &plan.resolve_dir,
                include,
                &plan.excludes,
                plan.bounds.as_deref(),
            )
        })
        .any(|include| {
            task_include_declares_script(
                &include,
                &root.dir,
                path,
                &plan.excludes,
                plan.bounds.as_deref(),
                plan.require_local_task_include_trust,
                TASK_DIR_ENTRY_LIMIT,
            )
        })
}

/// Whether the include path `include` of the task root at `root_dir` selects `path` as a
/// script, or holds a TOML task file whose task names it as its `file`. The include's directory
/// is walked as discovery walks it, with the same `limit`, for its TOML files; a walk that fails
/// there, past the limit or on a folder it cannot list, makes discovery load nothing from the
/// include, so nothing in it counts, not even `path`.
fn task_include_declares_script(
    include: &Path,
    root_dir: &Path,
    path: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
    require_trust: bool,
    limit: usize,
) -> bool {
    let Ok(toml_files) =
        select_task_include_toml_files(include, excludes, bounds, require_trust, limit)
    else {
        return false;
    };
    // A file with a config's name is never taken for a script here.
    (!has_own_config_filename(path) && task_include_selects_script(include, path, excludes, bounds))
        || toml_files
            .iter()
            .any(|toml_file| task_toml_names_script(toml_file, root_dir, path))
}

/// Whether a task's `file`, as written, names `path`, an absolute path. Relative to `root`, the
/// config root the task runs from. A templated `file` names nothing here: it is not rendered.
fn task_file_names_script(file: &Path, root: &Path, path: &Path) -> bool {
    let file_str = file.to_string_lossy();
    if contains_template_syntax(&file_str) {
        return false;
    }
    let file = file::replace_path(file_str.as_ref());
    let file = if file.is_absolute() {
        file
    } else {
        root.join(file)
    };
    file.absolutize().is_ok_and(|file| file == path)
}

/// Whether a task in `toml_file`, a TOML task file that task discovery would load with
/// `config_root` `root`, has a literal `file` naming `path`. The file counts only as discovery
/// would load it: within the config size limit and, where discovery checks trust, trusted as the
/// content read. Nothing prompts; a file that would need a prompt does not count. The tasks are
/// parsed, not rendered.
fn task_toml_names_script(toml_file: &TaskIncludeFile, root: &Path, path: &Path) -> bool {
    let Ok(needs_trust) = toml_file.needs_trust() else {
        return false;
    };
    let toml_file = &toml_file.path;
    let Ok(raw) = file::read_config_to_string(toml_file) else {
        return false;
    };
    if needs_trust
        && (config_file::refuse_config_through_parent_dir_out_of_link(toml_file).is_err()
            || !config_file::is_path_trusted_for_content(toml_file, &raw))
    {
        return false;
    }
    toml::from_str::<config_file::mise_toml::Tasks>(&raw).is_ok_and(|tasks| {
        tasks
            .0
            .values()
            .filter_map(|task| task.file.as_deref())
            .any(|file| task_file_names_script(file, root, path))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use jdx_err::Result;
    use std::fs;
    use tempfile::TempDir;

    /// `mise trust` counts a task directory's script only where discovery would load the
    /// directory: a walk past the entry limit, or one that cannot list a folder, loads nothing, so
    /// the script does not count.
    #[test]
    fn test_task_include_declares_script_only_where_the_walk_completes() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new()?;
        let root = tmp.path().canonicalize()?;
        let tasks = root.join("mise-tasks");
        fs::create_dir_all(tasks.join("locked"))?;
        let script = tasks.join("deploy");
        fs::write(&script, "#!/bin/sh\n")?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        for n in 0..5 {
            fs::write(tasks.join(format!("other{n}")), "")?;
        }
        let declares = |limit: usize| {
            task_include_declares_script(&tasks, &root, &script, &[], None, false, limit)
        };
        assert!(declares(1_000));
        assert!(!declares(3));

        let locked = tasks.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
        // root can list any folder, so only check where the folder is really unreadable
        let unreadable = fs::read_dir(&locked).is_err();
        let declared = declares(1_000);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
        if unreadable {
            assert!(!declared);
        }
        Ok(())
    }
}
