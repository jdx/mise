//! Project-defined upgrades operate on copies. Only the declared files
//! participate in a PR, even if a package manager also creates a cache.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use eyre::{Result, WrapErr, bail};
use jiff::Timestamp;

use super::{Config, DepsCommand, DepsEngine, bump};

#[derive(Debug)]
pub(in crate::cli) struct Provider {
    root: PathBuf,
    pub files: Vec<PathBuf>,
    name: String,
    cutoff: Option<Timestamp>,
    pub(super) command: DepsCommand,
}

pub(super) async fn discover(
    config: &std::sync::Arc<Config>,
    cwd: &Path,
    only: Option<&str>,
    cutoff: Option<Timestamp>,
) -> Result<Vec<Provider>> {
    let root = dunce::canonicalize(cwd)?;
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
    let mut providers = Vec::new();
    if definitions.is_empty() {
        return Ok(providers);
    }
    let tools = super::ToolsetBuilder::new().build(config).await?;
    let (env, mut removed) = tools.env_with_path_and_removals(config).await?;
    // Discovery can precede PR preparation. Never expand a GitHub
    // credential into a command (including its printed dry run).
    removed.extend(super::github_token_vars());
    for (name, provider) in definitions {
        let Some(decl) = provider.rendered_upgrade(&env, &removed)? else {
            continue;
        };
        if matches!(name.as_str(), "cargo" | "npm" | "uv") {
            bail!("cannot override the built-in {name} upgrade provider");
        }
        if cutoff.is_some() {
            bail!("{name} upgrade.run cannot enforce --minimum-release-age");
        }
        if decl.files.is_empty() {
            bail!("deps.{name}.upgrade.files must list at least one project file");
        }
        let mut files = Vec::new();
        for file in decl.files {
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
            command: DepsCommand::upgrade(&decl.run, &root)?,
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
            .ok_or_else(|| eyre::eyre!("upgrade provider {} disappeared", self.name))?;
        if self.files != next.files {
            bail!("upgrade inputs changed for {}", self.name);
        }
        Ok(next)
    }

    // A custom JavaScript manager can explicitly own the same manifest
    // and lockfile that automatic npm discovery would otherwise update.
    pub(super) fn owns_javascript_project(&self, lock: &super::ProjectLock) -> bool {
        matches!(self.name.as_str(), "yarn" | "pnpm" | "bun" | "aube")
            && [&lock.manifest, &lock.lockfile]
                .into_iter()
                .all(|path| dunce::canonicalize(path).is_ok_and(|path| self.files.contains(&path)))
    }

    pub(super) fn run(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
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
        let mut cmd = self.command.clone();
        cmd.cwd = Some(work.clone());
        cmd.env.insert(
            "MISE_DEPS_ROOT".into(),
            self.root
                .to_str()
                .ok_or_else(|| eyre::eyre!("project path is not UTF-8"))?
                .into(),
        );
        DepsEngine::execute_command(&cmd, env, remove, None, None, None)?;
        for (path, (_, after)) in &mut edits {
            let copy = work.join(path.strip_prefix(&self.root)?);
            check_file(&work, &copy)?;
            *after = std::fs::read_to_string(copy)?;
        }
        bump::commit(&edits)
    }
}
