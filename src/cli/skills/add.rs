use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use itertools::Itertools;

use crate::config::{
    Config, ConfigPathOptions, global_config_path, is_global_config, is_override_config,
    is_system_config, resolve_target_config_path,
};
use crate::file::{self, display_path};
use crate::install_before::resolve_cli_minimum_release_age;
use crate::skills::AddRequest;

/// Add skills from a GitHub repository to mise.toml
///
/// Takes the URL of a skill's directory (or of its SKILL.md) as the browser
/// shows it, or a repository followed by the directories in it. Each skill is
/// fetched, written to `[skills]` under its directory's name, and recorded in
/// `mise.lock` as `mise install` would. Nothing is written if one of them
/// cannot be fetched. An entry that already has the name is replaced.
///
/// See https://mise.jdx.dev/dev-tools/packslip-resources.html#adding-skills
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise skills add https://github.com/anthropics/skills/tree/main/skills/pdf",
        help = "Add the skill a URL points to"
    ),
    example(
        "mise skills add github:jdx/hk skills/hk-configure skills/hk-debug",
        help = "Add several skills of one repository"
    ),
    example(
        "mise skills add -g https://github.com/org/repo/tree/v1.2.0/skills/foo",
        help = "Add a skill to the global config"
    ),
    verbatim_doc_comment
)]
pub(super) struct SkillsAdd {
    /// A GitHub URL, or a repository as `github:owner/repo`
    #[usage(value_name = "SOURCE")]
    source: String,

    /// Directories of the repository that each hold a SKILL.md
    #[usage(value_name = "PATH")]
    paths: Vec<String>,

    /// Write to the global config file
    #[usage(long, short, conflicts = ["path", "env"])]
    global: bool,

    /// Write to this config file, or to the config file in this directory
    #[usage(long, short, conflicts = ["env"], value_hint = usage_rs::ValueHint::FilePath)]
    path: Option<PathBuf>,

    /// Write to the config file of this environment, `mise.<ENV>.toml`
    #[usage(long, short)]
    env: Option<String>,

    /// The branch, tag or commit to write as `ref`
    ///
    /// Without it, a URL gives its own and `github:owner/repo` follows the
    /// default branch. With a URL whose branch name holds a `/`, it says where
    /// the name ends.
    #[usage(long = "ref", value_name = "REF")]
    git_ref: Option<String>,

    /// The name to add the skill under, over its directory's
    #[usage(long, value_name = "NAME")]
    name: Option<String>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Only fetch commits made before this date or older than this duration
    ///
    /// Overrides the `minimum_release_age` setting. Supports absolute dates such
    /// as "2024-06-01" and relative durations such as "90d".
    #[usage(long)]
    minimum_release_age: Option<String>,
}

impl SkillsAdd {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let request = AddRequest {
            source: &self.source,
            paths: &self.paths,
            git_ref: self.git_ref.as_deref(),
            name: self.name.as_deref(),
        };
        let names = request.names()?;
        let path = self.config_path(&config, &names)?;
        crate::skills::add_declared(
            &config,
            &path,
            request,
            resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())?,
            self.dry_run,
        )
        .await?;
        if self.dry_run {
            return Ok(());
        }
        info!("{}: added skills {}", display_path(&path), names.join(", "));
        let config = Config::get().await?;
        warn_if_hidden(&config, &path, &names);
        crate::skills::sync_added_skills(&config, is_global_config(&path)).await;
        Ok(())
    }

    fn config_path(&self, config: &Config, names: &[String]) -> Result<PathBuf> {
        let path = resolve_target_config_path(ConfigPathOptions {
            global: self.global,
            path: self.path.clone(),
            env: self.env.clone(),
            prefer_toml: true,
            prevent_home_local: true, // When in HOME, use global config
            ..Default::default()
        })?;
        // A global entry that is already there is replaced where it is, as one
        // in another global file would keep winning over, or hide behind, it.
        if self.path.is_none()
            && self.env.is_none()
            && file::same_file(&path, &global_config_path())
        {
            return declaring_global_config(config, names, path);
        }
        Ok(path)
    }
}

/// The global config file that declares one of `names`, or else `default`.
fn declaring_global_config(config: &Config, names: &[String], default: PathBuf) -> Result<PathBuf> {
    let declaring = config
        .config_files
        .iter()
        .filter(|(path, _)| {
            is_global_config(path) && !is_system_config(path) && !is_override_config(path)
        })
        .filter(|(_, cf)| {
            let skills = cf.skills_config();
            names.iter().any(|name| skills.contains_key(name))
        })
        .map(|(path, _)| path)
        .collect_vec();
    match declaring.as_slice() {
        [] => Ok(default),
        [path] => Ok(path.to_path_buf()),
        paths => bail!(
            "these skills are declared in several global config files ({}); use --path to choose one",
            paths.iter().map(display_path).join(", ")
        ),
    }
}

/// Say so where another config file's entry is the one in effect.
fn warn_if_hidden(config: &Config, written: &Path, names: &[String]) {
    for name in names {
        // files are listed from the one that wins down, and a project's and
        // the global config's each link their own
        let winner = config.config_files.iter().find(|(path, cf)| {
            is_global_config(path) == is_global_config(written)
                && cf.skills_config().contains_key(name)
        });
        if let Some((path, _)) = winner
            && !file::same_file(path, written)
        {
            warn!(
                "skill {name} is also declared in {}, which overrides {}",
                display_path(path),
                display_path(written)
            );
        }
    }
}
