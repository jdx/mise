//! Project-defined upgrades operate on copies. Only the declared files
//! participate in a PR, even if a package manager also creates a cache.
mod plugin;
mod protocol;
pub(in crate::cli) use plugin::try_upgrade_hook;

use mise_config::deps::DepsUpgradeDecl;
pub(super) use protocol::{Planned, Selection};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use jdx_err::{Result, WrapErr, bail};
use jiff::Timestamp;

use super::{Config, DepsCommand, DepsEngine, bump};
use crate::deps::DepsProviderConfig;

#[derive(Debug)]
pub(in crate::cli) struct Provider {
    root: PathBuf,
    pub files: Vec<PathBuf>,
    name: String,
    cutoff: Option<Timestamp>,
    action: Action,
    pub(super) selection: Selection,
    /// The changes a structured provider's apply made, once it has run;
    /// shared with the copy `refreshed` makes.
    applied: Applied,
}

/// See `Provider::applied`.
pub(super) type Applied = std::sync::Arc<std::sync::Mutex<Option<Vec<Planned>>>>;

#[derive(Debug)]
enum Action {
    Refresh(DepsCommand),
    Structured {
        plan: DepsCommand,
        apply: DepsCommand,
    },
}

/// The project's `[deps.<name>.upgrade]` providers as its config declares them.
fn definitions(
    config: &Config,
    root: &Path,
    only: Option<&str>,
) -> Result<BTreeMap<String, DepsProviderConfig>> {
    let mut definitions = BTreeMap::new();
    let mut disabled = BTreeSet::new();
    for file in config.config_files.values() {
        let Some(project) = file.project_root() else {
            if let Some(deps) = file.deps_config()? {
                disabled.extend(deps.disable);
            }
            continue;
        };
        if dunce::canonicalize(project)? != root {
            continue;
        }
        let Some(deps) = file.deps_config()? else {
            continue;
        };
        disabled.extend(deps.disable);
        for (name, decl) in deps.providers {
            // A higher-priority install-only definition also shadows
            // a lower-priority upgrade with the same provider ID.
            definitions.entry(name).or_insert(decl);
        }
    }
    definitions.retain(|name, decl| {
        decl.upgrade.is_some() && !disabled.contains(name) && only.is_none_or(|id| id == name)
    });
    Ok(definitions)
}

/// The providers the project's config has `mise deps upgrade` run, if it lists
/// them. The list of the closest config file replaces the others whole.
pub(super) fn listed(config: &Config, root: &Path) -> Result<Option<Vec<String>>> {
    for file in config.config_files.values() {
        let Some(project) = file.project_root() else {
            continue;
        };
        if dunce::canonicalize(project)? == root
            && let Some(deps) = file.deps_config()?
            && deps.upgrade_providers.is_some()
        {
            return Ok(deps.upgrade_providers);
        }
    }
    Ok(None)
}

/// Names of mise's own providers, which a project cannot override.
pub(super) fn is_built_in(name: &str) -> bool {
    mise_config::deps::UPGRADE_PROVIDERS.contains(&name)
}

fn warn_shadowed(name: &str) {
    warn!(
        "[deps.{name}.upgrade] is not used: {name} is one of mise's own providers now. Give yours another name to run it"
    );
}

/// Says so when the project has its own provider with the name of one of
/// mise's, which runs instead of it. That one does not need the project's
/// config, so config that cannot be read does not stop it.
pub(super) async fn warn_unused(name: &str) {
    let unused = async {
        let root = dunce::canonicalize(std::env::current_dir()?)?;
        let config = Config::get().await?;
        jdx_err::Ok(!definitions(&config, &root, Some(name))?.is_empty())
    };
    match unused.await {
        Ok(true) => warn_shadowed(name),
        Ok(false) => {}
        Err(err) => debug!("looking for [deps.{name}.upgrade]: {err:#}"),
    }
}

/// Each of the project's providers by name, with its files and whether it plans
/// its updates. One that is set up wrong is in it too: its own group reports what is wrong and leaves the others to run.
pub(super) async fn found(
    config: &std::sync::Arc<Config>,
    root: &Path,
) -> Result<Vec<(String, Vec<PathBuf>, bool)>> {
    let root = dunce::canonicalize(root)?;
    let definitions = definitions(config, &root, None)?;
    let mut found = vec![];
    if definitions.is_empty() {
        return Ok(found);
    }
    let (env, removed) = render_env(config).await?;
    for (name, provider) in definitions {
        match discover(config, &root, Some(&name), None).await {
            Ok(providers) => found.extend(providers.into_iter().map(|provider| {
                let plans = provider.refresh().is_none();
                (provider.name, provider.files, plans)
            })),
            // No group can report this: the one of its name is mise's own.
            Err(err) if is_built_in(&name) => {
                warn!("[deps.{name}.upgrade] is left out: {err:#}");
            }
            Err(err) => {
                debug!("reading [deps.{name}.upgrade]: {err:#}");
                // Its files can be fine where its command is not.
                let mut provider = provider;
                match &mut provider.upgrade {
                    Some(DepsUpgradeDecl::Run { run, .. }) => run.clear(),
                    Some(DepsUpgradeDecl::Plugin { plugin, .. }) => plugin.clear(),
                    Some(DepsUpgradeDecl::Scripts { plan, apply, .. }) => {
                        plan.clear();
                        apply.clear();
                    }
                    None => {}
                }
                let rendered = provider.rendered_upgrade(&env, &removed).ok().flatten();
                let Some(upgrade) = rendered.or(provider.upgrade) else {
                    continue;
                };
                let plans = !matches!(upgrade, DepsUpgradeDecl::Run { .. });
                let (DepsUpgradeDecl::Run { files, .. }
                | DepsUpgradeDecl::Plugin { files, .. }
                | DepsUpgradeDecl::Scripts { files, .. }) = upgrade;
                let files = files.iter().map(|file| root.join(file)).collect();
                found.push((name, files, plans));
            }
        }
    }
    Ok(found)
}

/// What templates in a provider can read, and the names left out of it.
async fn render_env(
    config: &std::sync::Arc<Config>,
) -> Result<(BTreeMap<String, String>, BTreeSet<String>)> {
    let tools = super::ToolsetBuilder::new().build(config).await?;
    let (env, mut removed) = tools.env_with_path_and_removals(config).await?;
    // Discovery can precede PR preparation. Never expand a GitHub
    // credential into a command (including its printed dry run).
    removed.extend(super::publishing_token_vars());
    Ok((env, removed))
}

pub(super) async fn discover(
    config: &std::sync::Arc<Config>,
    cwd: &Path,
    only: Option<&str>,
    cutoff: Option<Timestamp>,
) -> Result<Vec<Provider>> {
    let root = dunce::canonicalize(cwd)?;
    let mut definitions = definitions(config, &root, only)?;
    if only.is_none() {
        // The project's other providers still run.
        definitions.retain(|name, _| {
            let shadowed = is_built_in(name);
            if shadowed {
                warn_shadowed(name);
            }
            !shadowed
        });
    }
    let mut providers = Vec::new();
    if definitions.is_empty() {
        return Ok(providers);
    }
    let (env, removed) = render_env(config).await?;
    for (name, provider) in definitions {
        let Some(decl) = provider.rendered_upgrade(&env, &removed)? else {
            continue;
        };
        if is_built_in(&name) {
            bail!("cannot override the built-in {name} upgrade provider");
        }
        let command = |script: &str| DepsCommand::upgrade(script, &root);
        let (paths, action) = match decl {
            DepsUpgradeDecl::Run { files, run } => {
                if cutoff.is_some() {
                    bail!("{name} upgrade.run cannot enforce --minimum-release-age");
                }
                (files, Action::Refresh(command(&run)?))
            }
            DepsUpgradeDecl::Plugin { files, plugin } => (
                files,
                Action::Structured {
                    plan: plugin::command(&plugin, "plan", &root)?,
                    apply: plugin::command(&plugin, "apply", &root)?,
                },
            ),
            DepsUpgradeDecl::Scripts { files, plan, apply } => (
                files,
                Action::Structured {
                    plan: command(&plan)?,
                    apply: command(&apply)?,
                },
            ),
        };
        if paths.is_empty() {
            bail!("deps.{name}.upgrade.files must list at least one project file");
        }
        let mut files = Vec::new();
        for file in paths {
            let relative = Path::new(&file);
            if !relative.components().all(|part| match part {
                Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
                _ => false,
            }) {
                bail!("expected a project-relative upgrade file: {file}");
            }
            let path = root.join(relative);
            check_file(&root, &path)?;
            // Use the actual spelling for snapshots on case-insensitive filesystems.
            let path = dunce::canonicalize(path)?;
            path.strip_prefix(&root)?;
            if !files.contains(&path) {
                files.push(path);
            }
        }
        providers.push(Provider {
            root: root.clone(),
            files,
            name,
            cutoff,
            action,
            selection: Selection::default(),
            applied: Applied::default(),
        });
    }
    Ok(providers)
}

fn check_file(root: &Path, path: &Path) -> Result<()> {
    for dir in path.ancestors().skip(1).take_while(|dir| *dir != root) {
        if !dir.symlink_metadata()?.is_dir() {
            bail!(
                "expected a regular upgrade file without symlinks: {}",
                path.display()
            );
        }
    }
    if !path
        .symlink_metadata()
        .wrap_err_with(|| format!("checking {}", path.display()))?
        .is_file()
    {
        bail!(
            "expected a regular upgrade file without symlinks: {}",
            path.display()
        );
    }
    Ok(())
}

impl Provider {
    // Discovery fixes the PR file set. Render commands again against the
    // upgraded tools, since --prune may have removed their old locations.
    pub(super) async fn refreshed(&self, config: &std::sync::Arc<Config>) -> Result<Self> {
        let next = discover(config, &self.root, Some(&self.name), self.cutoff)
            .await?
            .pop()
            .ok_or_else(|| jdx_err::err!("upgrade provider {} disappeared", self.name))?;
        if self.files != next.files {
            bail!("upgrade inputs changed for {}", self.name);
        }
        Ok(Self {
            selection: self.selection.clone(),
            applied: self.applied.clone(),
            ..next
        })
    }

    // A custom JavaScript manager can explicitly own the same manifest
    // and lockfile that automatic npm discovery would otherwise update.
    pub(super) fn owns_javascript_project(&self, lock: &super::ProjectLock) -> bool {
        matches!(self.name.as_str(), "yarn" | "pnpm" | "bun" | "aube")
            && [&lock.manifest, &lock.lockfile]
                .into_iter()
                .all(|path| dunce::canonicalize(path).is_ok_and(|path| self.files.contains(&path)))
    }

    pub(in crate::cli) fn name(&self) -> &str {
        &self.name
    }

    /// The changes this structured provider's apply made, or None before
    /// it ran.
    pub(in crate::cli) fn applied(&self) -> Option<Vec<Planned>> {
        self.applied.lock().ok()?.clone()
    }

    pub(super) fn record_applied(&self, changes: Vec<Planned>) {
        if let Ok(mut applied) = self.applied.lock() {
            *applied = Some(changes);
        }
    }

    pub(super) fn refresh(&self) -> Option<&DepsCommand> {
        match &self.action {
            Action::Refresh(cmd) => Some(cmd),
            Action::Structured { .. } => None,
        }
    }

    /// What a structured provider would change for its selection, planned
    /// from the project's files without writing them. None for a provider
    /// with a `run` command, which only refreshes.
    pub(super) fn planned(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<Option<Vec<Planned>>> {
        let Action::Structured { plan, .. } = &self.action else {
            return Ok(None);
        };
        for path in &self.files {
            check_file(&self.root, path)?;
        }
        let mut env = env.clone();
        env.insert(
            "MISE_DEPS_ROOT".into(),
            self.root
                .to_str()
                .ok_or_else(|| jdx_err::err!("project path is not UTF-8"))?
                .into(),
        );
        // The planner gets its own copy of the files, as it does for a run.
        let runner = protocol::Runner {
            work: &self.root,
            env: &env,
            remove,
        };
        runner.changes(self, plan).map(Some)
    }

    pub(super) fn run(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
        dry_run: bool,
    ) -> Result<()> {
        let temp = super::private_tempdir()?;
        let work = dunce::canonicalize(temp.path())?;
        let mut edits = BTreeMap::new();
        for path in &self.files {
            check_file(&self.root, path)?;
            let before = std::fs::read_to_string(path)
                .wrap_err_with(|| format!("reading {}", path.display()))?;
            let copy = work.join(path.strip_prefix(&self.root)?);
            std::fs::create_dir_all(copy.parent().expect("project file"))?;
            std::fs::write(&copy, &before)?;
            std::fs::set_permissions(&copy, path.metadata()?.permissions())?;
            edits.insert(path.clone(), (before, String::new()));
        }
        let mut env = env.clone();
        env.insert(
            "MISE_DEPS_ROOT".into(),
            self.root
                .to_str()
                .ok_or_else(|| jdx_err::err!("project path is not UTF-8"))?
                .into(),
        );
        match &self.action {
            Action::Refresh(command) => {
                let mut cmd = command.clone();
                cmd.cwd = Some(work.clone());
                DepsEngine::execute_command(&cmd, &env, remove, None, None, None)?;
            }
            Action::Structured { plan, apply } => {
                let runner = protocol::Runner {
                    work: &work,
                    env: &env,
                    remove,
                };
                if !runner.run(self, plan, apply, dry_run)? {
                    return Ok(());
                }
            }
        }
        for (path, (_, after)) in &mut edits {
            let copy = work.join(path.strip_prefix(&self.root)?);
            check_file(&work, &copy)?;
            *after = std::fs::read_to_string(copy)?;
        }
        bump::commit(&edits)
    }
}
