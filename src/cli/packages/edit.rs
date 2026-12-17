use super::{Options, selected};
use crate::cli::lock::snapshot_task_declarations;
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::{Config, ConfigPathOptions, resolve_target_config_path};
use crate::packages::{self, Scope, package_name};
use eyre::{Result, ensure, eyre};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum Action {
    Add,
    Remove,
    Upgrade,
}

pub(super) struct Document {
    path: PathBuf,
    include_root: Option<PathBuf>,
    before: Option<String>,
    after: String,
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

impl Document {
    pub(super) fn save(self) -> Result<()> {
        if let Some(root) = &self.include_root {
            check_include(root, &self.path)?;
        }
        ensure!(
            read(&self.path)? == self.before,
            "{} changed while resolving packages. Retry the command",
            self.path.display()
        );
        if self.before.as_deref() != Some(&self.after) {
            crate::cli::tasks::write_config(&self.path, &self.after)?;
        }
        Ok(())
    }
}

pub(super) struct Edit {
    pub(super) document: Option<Document>,
    pub(super) scopes: Vec<Scope>,
}

impl Edit {
    pub(super) async fn prepare(
        config: &Config,
        opts: &Options,
        action: Action,
        specs: &[String],
        inputs: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) -> Result<Self> {
        let task = super::resolve_task(config, opts.task.as_deref()).await?;
        let owner = match task.as_deref() {
            Some(task) => packages::task_config(config, task).await?,
            None => None,
        };
        let config = owner.as_deref().unwrap_or(config);
        for path in config.config_files.keys() {
            if !inputs.contains_key(path) {
                inputs.insert(path.clone(), crate::cli::lock::read_optional_file(path)?);
            }
        }
        snapshot_task_declarations(task.as_deref().into_iter(), inputs)?;
        if action == Action::Upgrade {
            if let Some(task) = task.as_deref() {
                ensure!(
                    !task.packages.is_empty(),
                    "task {} has no task-specific packages to upgrade",
                    task.name
                );
            }
            let scope = selected(config, task.as_deref())?
                .ok_or_else(|| eyre!("no native packages configured"))?;
            for name in specs {
                ensure!(
                    scope.roots.keys().any(|key| matches_name(key, name)),
                    "{name} is not a direct package of {}",
                    scope.id
                );
            }
            return Ok(Self {
                scopes: vec![scope],
                document: None,
            });
        }
        let (path, local_task) = if let Some(task) = task.as_deref() {
            let name = task.name.as_str();
            let local_name = if !task.global && config.monorepo_root().is_some() {
                name.strip_prefix("//")
                    .and_then(|name| name.split_once(':'))
                    .map_or(name, |(_, local_name)| local_name)
            } else {
                name
            };
            if task.is_toml_include() {
                return Self::included(config, task, local_name, action, specs);
            }
            ensure!(
                !task.is_file_task() && config.config_files.contains_key(&task.config_source),
                "only local TOML tasks can be edited"
            );
            (task.config_source.clone(), Some((name, local_name)))
        } else {
            (
                resolve_target_config_path(ConfigPathOptions {
                    prefer_toml: true,
                    read_only: opts.dry_run,
                    ..Default::default()
                })?,
                None,
            )
        };
        ensure!(
            path.extension().is_some_and(|ext| ext == "toml"),
            "native packages require a TOML config"
        );
        let before = read(&path)?;
        let mut doc: DocumentMut = before.as_deref().unwrap_or("").parse()?;
        update(&mut doc, local_task.map(|(_, name)| name), action, specs)?;
        let after = doc.to_string();
        // Let config and task template inheritance see the proposed TOML before
        // installing or writing it. Failed resolution leaves both files alone.
        let next = Arc::new(MiseToml::from_str(&after, &path)?);
        let proposed = config.with_package_edit(&path, next);
        let project = Scope::project(&proposed)?;
        let scopes = if let Some((name, local_name)) = local_task {
            // Normal task discovery may reload from disk, which still has the
            // previous declarations. Load directly from the edited config map.
            let root = proposed.config_files[&path].config_root();
            let tasks =
                crate::config::load_tasks_in_dir(&proposed, &root, &proposed.config_files).await?;
            let mut edited = tasks
                .into_iter()
                .find(|t| t.name == local_name && t.config_source == path)
                .ok_or_else(|| eyre!("task {name} is no longer defined"))?;
            let local = &edited.packages;
            if action == Action::Remove
                && let Some(project) = &project
            {
                for key in project.roots.keys() {
                    if specs.iter().any(|spec| matches_name(key, spec))
                        && !local.keys().any(|k| matches_name(k, key))
                    {
                        miseprintln!("{key} remains available from [packages]");
                    }
                }
            }
            let shared = proposed.shared_package_task(&edited).await?;
            edited.name = name.to_owned();
            task_scopes(&proposed, project, &edited, shared)?
        } else {
            // The proposed document exists only in memory. Document::save
            // checks its original bytes separately under the publication locks.
            let mut groups = packages::edit_scopes(&proposed, project, &path, |tasks| {
                snapshot_task_declarations(
                    tasks.values().filter(|task| task.config_source != path),
                    inputs,
                )
            })
            .await?;
            // Adding a child's first declaration shadows its inherited group.
            // Only removal can retire a lock, and only the edited file's own.
            if action == Action::Remove {
                Scope::retire_removed(config, &path, &mut groups)?;
            }
            groups
        };
        Ok(Self {
            scopes,
            document: Some(Document {
                path,
                include_root: None,
                before,
                after,
            }),
        })
    }
    // Included TOML is a top-level task map. Never load it as a mise
    // config, which would give task names like "env" a different meaning.
    fn included(
        config: &Config,
        task: &crate::task::Task,
        name: &str,
        action: Action,
        specs: &[String],
    ) -> Result<Self> {
        let root = task
            .package_include_root(config)
            .ok_or_else(|| eyre!("only standalone local TOML task includes can be edited"))?;
        let path = &task.config_source;
        check_include(root, path)?;
        let before = std::fs::read_to_string(path)?;
        let mut doc: DocumentMut = before.parse()?;
        let table = task_table(doc.as_item_mut(), name)?;
        update_packages(table, true, action, specs)?;
        let after = doc.to_string();
        let mut declarations = toml::from_str::<mise_config::task::TaskDecls>(&after)?.0;
        let mut proposed = task.clone();
        proposed.packages = declarations
            .shift_remove(name)
            .ok_or_else(|| eyre!("task {name} is no longer defined"))?
            .packages;
        let scopes = task_scopes(config, Scope::project(config)?, &proposed, None)?;
        Ok(Self {
            document: Some(Document {
                path: path.clone(),
                include_root: Some(root.to_owned()),
                before: Some(before),
                after,
            }),
            scopes,
        })
    }
}

fn task_scopes(
    config: &Config,
    project: Option<Scope>,
    edited: &crate::task::Task,
    mut shared: Option<crate::task::Task>,
) -> Result<Vec<Scope>> {
    if let Some(task) = &mut shared {
        task.name.clone_from(&edited.name);
    }
    let mut scopes = Vec::new();
    for task in std::iter::once(edited).chain(shared.as_ref()) {
        let roots = project.as_ref().filter(|_| !task.packages.is_empty());
        scopes.push(Scope::from_task(config, roots, task)?);
    }
    // The empty task group retires its old lock. The next run uses the
    // project group, which may never have been installed on its own.
    // Removal must not retire an unrelated unsupported project lock.
    if edited.packages.is_empty() {
        scopes.extend(project.filter(|s| s.unavailable_provider().is_none()));
    }
    Ok(scopes)
}

fn check_include(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| eyre!("task include is outside its project"))?;
    let meta = path.symlink_metadata()?;
    ensure!(
        path.extension().is_some_and(|ext| ext == "toml")
            && !crate::config::is_global_config_write(path)
            && meta.is_file()
            && relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            && root.canonicalize()?.join(relative) == path.canonicalize()?,
        "only regular TOML task includes inside the project can be edited"
    );
    #[cfg(unix)]
    ensure!(
        std::os::unix::fs::MetadataExt::nlink(&meta) == 1,
        "cannot edit a hard-linked task include"
    );
    Ok(())
}

pub(super) fn matches_name(key: &str, requested: &str) -> bool {
    // Only the Conda provider owns an unqualified native requirement.
    let conda = |name: &str| !name.contains(':') || name.starts_with("conda:");
    if conda(key) && conda(requested) {
        package_name(key).eq_ignore_ascii_case(package_name(requested))
    } else {
        key == requested
    }
}

fn task_table<'a>(tasks: &'a mut Item, name: &str) -> Result<&'a mut dyn TableLike> {
    let inline = tasks.is_inline_table();
    let tasks = tasks
        .as_table_like_mut()
        .ok_or_else(|| eyre!("tasks must be a TOML table"))?;
    let inline = inline || tasks.is_dotted();
    let (mut key, item) = tasks
        .get_key_value_mut(name)
        .ok_or_else(|| eyre!("task {name} is no longer defined"))?;
    // A string or array task is shorthand for a task with only `run`.
    if let Some(run) = item.as_value().filter(|run| run.is_str() || run.is_array()) {
        let mut run = run.clone();
        if inline {
            let mut table = InlineTable::new();
            *table.decor_mut() = run.decor().clone();
            run.decor_mut().clear();
            table.insert("run", run);
            *item = Item::Value(Value::InlineTable(table));
        } else {
            let mut table = Table::new();
            // Move the assignment's leading comment above the new header.
            if let Some(prefix) = key.leaf_decor().prefix() {
                table.decor_mut().set_prefix(prefix.clone());
            }
            key.leaf_decor_mut().clear();
            table.insert("run", Item::Value(run));
            *item = Item::Table(table);
        }
    }
    item.as_table_like_mut()
        .ok_or_else(|| eyre!("task {name} must be a TOML table to edit its packages"))
}

fn update(
    doc: &mut DocumentMut,
    task: Option<&str>,
    action: Action,
    specs: &[String],
) -> Result<()> {
    let parent: &mut dyn TableLike = if let Some(task) = task {
        let tasks = doc
            .get_mut("tasks")
            .ok_or_else(|| eyre!("task {task} is no longer defined"))?;
        task_table(tasks, task)?
    } else {
        doc.as_table_mut()
    };
    update_packages(parent, task.is_some(), action, specs)
}

fn update_packages(
    parent: &mut dyn TableLike,
    task: bool,
    action: Action,
    specs: &[String],
) -> Result<()> {
    if !parent.contains_key("packages") {
        let table = if parent.is_dotted() || task {
            Item::Value(Value::InlineTable(InlineTable::new()))
        } else {
            Item::Table(Table::new())
        };
        parent.insert("packages", table);
    }
    let table = parent
        .get_mut("packages")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| eyre!("packages must be a TOML table"))?;
    for spec in specs {
        if action == Action::Remove {
            let key = table
                .iter()
                .find(|(key, _)| matches_name(key, spec))
                .map(|(key, _)| key.to_owned())
                .ok_or_else(|| eyre!("{spec} is not declared in this scope"))?;
            table.remove(&key);
        } else {
            let (name, version) = packages::parse_spec(spec)?;
            let previous = table
                .iter()
                .find(|(key, _)| package_name(key).eq_ignore_ascii_case(package_name(&name)))
                .map(|(key, _)| key.to_owned());
            let name = previous
                .as_ref()
                .filter(|old| old.eq_ignore_ascii_case(&name) && matches_name(old, &name))
                .cloned()
                .unwrap_or(name);
            if let Some(old) = previous
                && name != old
            {
                ensure!(
                    name.contains(':'),
                    "use {old} to change this provider-qualified package"
                );
                table.remove(&old);
            }
            if let Some(item) = table.get_mut(&name).and_then(Item::as_value_mut) {
                if item.as_str() != Some(&version) {
                    let decor = item.decor().clone();
                    *item = Value::from(version);
                    *item.decor_mut() = decor;
                }
            } else {
                table.insert(&name, toml_edit::value(version));
            }
        }
    }
    if table.is_empty() {
        parent.remove("packages");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(input: &str, task: Option<&str>, action: Action, specs: &[&str]) -> Result<String> {
        let mut doc = input.parse()?;
        let specs = specs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        update(&mut doc, task, action, &specs)?;
        Ok(doc.to_string())
    }

    #[test]
    fn preserves_comments_and_opaque_constraints() -> Result<()> {
        let input = "[packages]\n# linked by the extension\nopenssl = \"1\" # keep\n";
        let next = edit(input, None, Action::Add, &["openssl@>=3,<4"])?;
        assert_eq!(next, input.replace("\"1\"", "\">=3,<4\""));
        assert_eq!(edit(&next, None, Action::Add, &["openssl@>=3,<4"])?, next);
        Ok(())
    }

    #[test]
    fn task_edits_preserve_parent_and_siblings() -> Result<()> {
        let input = "[packages]\nsqlite = \"*\"\n[tasks.test]\nrun = 'true'\n";
        let next = edit(input, Some("test"), Action::Add, &["conda:sqlite@3"])?;
        assert!(next.contains("\"conda:sqlite\" = \"3\""));
        assert_eq!(
            edit(&next, Some("test"), Action::Remove, &["sqlite"])?,
            input
        );
        assert!(edit(input, Some("test"), Action::Remove, &["sqlite"]).is_err());
        Ok(())
    }

    #[test]
    fn shorthand_tasks_keep_run_and_comments() -> Result<()> {
        let input = "[tasks] # shortcuts\n# one script\n'one' = 'echo one' # on the run line\n\
                     # several scripts\nmany = [\n  'echo first', # first step\n  'echo second',\n] # after the array\n\
                     other = 'echo other' # untouched\n";
        let next = edit(input, Some("one"), Action::Add, &["sqlite"])?;
        let next = edit(&next, Some("many"), Action::Add, &["sqlite"])?;
        assert!(next.contains("[tasks] # shortcuts\nother = 'echo other' # untouched\n"));
        assert!(next.contains("# one script\n[tasks.'one']\nrun = 'echo one' # on the run line\n"));
        assert!(next.contains(
            "# several scripts\n[tasks.many]\nrun = [\n  'echo first', # first step\n  'echo second',\n] # after the array\n"
        ));
        let parsed: toml::Table = toml::from_str(&next)?;
        assert_eq!(
            parsed["tasks"]["one"]["packages"]["sqlite"].as_str(),
            Some("*")
        );
        assert_eq!(
            parsed["tasks"]["many"]["packages"]["sqlite"].as_str(),
            Some("*")
        );
        assert!(edit(input, Some("one"), Action::Remove, &["sqlite"]).is_err());
        Ok(())
    }

    #[test]
    fn shorthand_tasks_in_inline_and_dotted_tables_keep_their_shape() -> Result<()> {
        for input in [
            "tasks = { test = ['echo first', 'echo second'], other = 'echo other' } # tasks\n",
            "# tasks\ntasks.test = ['echo first', 'echo second'] # keep\ntasks.other = 'echo other'\n",
        ] {
            let next = edit(input, Some("test"), Action::Add, &["sqlite"])?;
            let original: toml::Table = toml::from_str(input)?;
            let edited: toml::Table = toml::from_str(&next)?;
            assert_eq!(edited["tasks"]["test"]["run"], original["tasks"]["test"]);
            assert_eq!(edited["tasks"]["other"], original["tasks"]["other"]);
            assert_eq!(
                edited["tasks"]["test"]["packages"]["sqlite"].as_str(),
                Some("*")
            );
            assert!(next.contains("# tasks"));
            assert_eq!(next.contains("# keep"), input.contains("# keep"));
        }
        Ok(())
    }

    #[test]
    fn cannot_silently_drop_an_explicit_provider() {
        assert!(
            edit(
                "[packages]\n'conda:zlib' = '*'\n",
                None,
                Action::Add,
                &["zlib@1"]
            )
            .is_err()
        );
    }
}
