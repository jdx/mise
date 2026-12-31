use std::path::PathBuf;
use std::sync::Arc;

use indexmap::IndexMap;
use jdx_err::{Result, bail};

use crate::config::config_file::{self, ConfigFile, mise_toml::MiseToml};
use crate::config::settings::SettingsExt;
use crate::config::{
    Config, ConfigPathOptions, Settings, apply_includes, describe_include,
    is_global_config_by_name, is_system_config, resolve_target_config_path,
};
use crate::file::{display_path, same_file};

use super::add::enter_project_of;

/// Remove skills from mise.toml
///
/// Deletes each named entry from `[skills]`. With `skills.auto_sync` and
/// `skills.prune`, the links mise made for it go too. In safe mode (`MISE_SAFE=1`) they are always left, since a sync there cannot see the project's skills; outside it, run `mise skills sync --prune --global` first if a global skill was removed, then `mise skills sync --prune`, the latter from the project of the config `--path` named. Run both with the same `MISE_ENV` as the removed skill's file, or links of skills declared only in another environment are pruned. A `--global` prune also removes the links of any project that shares a skill directory with the global ones; run `mise skills sync` in each such project to restore them. Without `--path`, `--global` or `--env`, mise edits
/// the first loaded config that declares the skill. A skill that an `include` declares is an error, as mise does not edit included files. Skills that tools ship are
/// not declared in `[skills]`; they go away with the tool.
///
/// The skill's entry in `mise.lock` is dropped the next time `mise lock`
/// runs, unless the `lockfile_auto_prune` setting is off. Links are removed by `mise skills sync --prune`, or by the
/// `skills.prune` setting.
///
/// See https://mise.jdx.dev/dev-tools/skills.html#removing-skills
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "rm",
    example("mise skills remove pdf", help = "Remove the skill declared as `pdf`"),
    example("mise skills remove -g pdf", help = "Remove it from the global config"),
    verbatim_doc_comment,
    effect = "write"
)]
pub(super) struct SkillsRemove {
    /// Skills to remove, by their names in `[skills]`
    #[usage(value_name = "NAME", required = true)]
    names: Vec<String>,

    /// Edit the global config file
    #[usage(long, short, conflicts = ["path", "env"])]
    global: bool,

    /// Edit this config file, or the config file in this directory
    #[usage(long, short, conflicts = ["env"], value_hint = usage_rs::ValueHint::FilePath)]
    path: Option<PathBuf>,

    /// Edit the config file of this environment, `mise.<ENV>.toml`
    #[usage(long, short)]
    env: Option<String>,
}

impl SkillsRemove {
    pub(super) async fn run(self) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::SKILLS.what)?;
        let config = Config::get().await?;
        let explicit = self.global || self.path.is_some() || self.env.is_some();
        let target = if explicit {
            Some(resolve_target_config_path(ConfigPathOptions {
                global: self.global,
                path: self.path.clone(),
                env: self.env.clone(),
                prefer_toml: true,
                prevent_home_local: true,
                ..Default::default()
            })?)
        } else {
            None
        };
        // the file to edit, for each file the names that go from it
        let mut plan: IndexMap<PathBuf, Vec<&str>> = IndexMap::new();
        let mut missing = vec![];
        // those an `include` declares, whose file mise does not write
        let mut included = vec![];
        for name in &self.names {
            let include_in = |path: &PathBuf, cf: &Arc<dyn ConfigFile>| {
                cf.skill_include(name)
                    .map(|include| format!("{name} in {}", describe_include(include, path)))
            };
            let path = match &target {
                Some(path) => {
                    if !path.exists() {
                        None
                    } else {
                        let cf: Arc<dyn ConfigFile> = Arc::new(MiseToml::from_file(path)?);
                        if cf.skills_to_lock().contains_key(name) {
                            Some(path.clone())
                        } else {
                            let loaded = config
                                .config_files
                                .iter()
                                .find(|(loaded, _)| same_file(loaded, path));
                            let cf = match loaded {
                                Some((_, loaded)) => loaded.clone(),
                                // one of another project or environment
                                None => {
                                    let root = cf.config_root();
                                    Box::pin(apply_includes(cf, Some(&root))).await?
                                }
                            };
                            if let Some(include) = include_in(path, &cf) {
                                included.push(include);
                                continue;
                            }
                            None
                        }
                    }
                }
                // files are listed from the one that wins down
                None => {
                    let declaring = config.config_files.iter().find(|(path, cf)| {
                        !is_system_config(path) && cf.skills_to_lock().contains_key(name)
                    });
                    if let Some(include) = declaring.and_then(|(path, cf)| include_in(path, cf)) {
                        included.push(include);
                        continue;
                    }
                    declaring.map(|(path, _)| path.clone())
                }
            };
            match path {
                Some(path) => plan.entry(path).or_default().push(name),
                None => missing.push(name.as_str()),
            }
        }
        if !missing.is_empty() {
            bail!(
                "not declared in [skills]{}: {}",
                target
                    .as_ref()
                    .map(|path| format!(" of {}", display_path(path)))
                    .unwrap_or_default(),
                missing.join(", ")
            );
        }
        if !included.is_empty() {
            bail!(
                "mise does not edit included files, so remove these skills there: {}",
                included.join("; ")
            );
        }
        // `--path` may name another project, whose settings then apply
        let mut config = config;
        if let Some(path) = plan
            .keys()
            .next()
            .filter(|p| self.path.is_some() && !is_global_config_by_name(p))
        {
            config = enter_project_of(path, config).await?;
        }
        // A file outside the loaded config, such as `mise.staging.toml` without
        // that environment, hides its other skills from a sync, which would
        // prune their links, so no automatic prune then.
        let loaded = plan
            .keys()
            .all(|p| config.config_files.keys().any(|k| same_file(k, p)));
        let (mut global, mut project) = (false, false);
        for (path, names) in &plan {
            config_file::ensure_writable_as_toml(path).await?;
            // Re-read under the lock, so a concurrent edit is kept.
            let (_lock, _) = config_file::lock_and_parse_or_init(path).await?;
            let mut cf = MiseToml::from_file(path)?;
            for name in names {
                cf.remove_skill(name)?;
            }
            cf.save()?;
            info!(
                "{}: removed skills {}",
                display_path(path),
                names.join(", ")
            );
            if is_global_config_by_name(path) {
                global = true;
            } else {
                project = true;
            }
        }
        let config = Config::reset().await?;
        let settings = Settings::get();
        // a sync acts on the project it runs in
        // `--global` first: it also visits a directory the project shares, and
        // leaves out the project's links there, which the plain sync after it
        // restores. Which directories are shared depends on settings that safe
        // mode hides, so the order is fixed, not guessed.
        let mut commands = vec![];
        if global {
            commands.push("`mise skills sync --prune --global`");
        }
        commands.push("`mise skills sync --prune`");
        let commands = commands.join(" and ");
        let mut notes = String::new();
        if self.path.is_some() && project {
            notes.push_str(", the plain one from the project of that config");
        }
        if !loaded {
            notes.push_str(", with the environment that loads the edited file in `MISE_ENV`");
        }
        if Settings::safe_mode() {
            // a sync cannot see the project's skills here, so it would prune
            // the links of skills that are still declared
            info!(
                "safe mode is on, so their links are left; outside it, run {commands}{notes} to remove them"
            );
            return Ok(());
        }
        if settings.skills.auto_sync && settings.skills.prune && loaded {
            if global {
                crate::skills::auto_sync_global_skills(&config).await;
            }
            // after the global one, which can leave out a shared directory's
            // project links
            crate::skills::auto_sync_skills(&config).await;
        } else {
            info!("run {commands}{notes} to remove their links");
        }
        Ok(())
    }
}
