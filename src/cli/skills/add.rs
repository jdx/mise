use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, bail};
use itertools::Itertools;

use crate::config::config_file::config_root::{config_root, nested_root_project};
use crate::config::settings::SettingsExt;
use crate::config::{
    Config, ConfigPathOptions, Settings, global_config_path, is_global_config, is_override_config,
    is_system_config, resolve_target_config_path,
};
use crate::env;
use crate::file::{self, display_path};
use crate::install_before::resolve_cli_minimum_release_age;
use crate::skills::AddRequest;

/// Add skills from a GitHub repository to mise.toml
///
/// Takes the URL of a skill's directory (or of its SKILL.md) as the browser
/// shows it, or a repository followed by the directories in it. A repository
/// alone is the skill whose SKILL.md is at its root. Each skill is fetched,
/// written to `[skills]` under its directory's name (the repository's for the
/// root), and recorded in `mise.lock` as `mise install` would. Nothing is
/// written if one of them cannot be fetched. An entry that already has the name is replaced.
/// With `--all`, every skill in a directory of the repository is added instead,
/// and entries that are already there are kept. With no directory named, that
/// is `skills`, or the whole repository if `skills` holds none.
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
        "mise skills add --all github:anthropics/skills",
        help = "Add every skill in a repository's `skills` directory"
    ),
    example(
        "mise skills add --all --dry-run github:arktypeio/arktype",
        help = "Show the skills a repository holds, wherever it keeps them"
    ),
    example(
        "mise skills add -g https://github.com/org/repo/tree/v1.2.0/skills/foo",
        help = "Add a skill to the global config"
    ),
    verbatim_doc_comment
)]
pub(super) struct SkillsAdd {
    /// A GitHub URL, or a repository as `github:owner/repo`
    ///
    /// For a host in the `github.enterprise_hosts` setting, its URL or
    /// `github:host/owner/repo`. For any other git repository,
    /// `git::<url>`, optionally followed by `//directory` and `?ref=name`
    #[usage(value_name = "SOURCE")]
    source: String,

    /// Directories of the repository that each hold a SKILL.md; `.` for the root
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

    /// Add every skill in the directories named, or in `skills` when none is named
    ///
    /// Only their direct children that hold a SKILL.md are added. If none is
    /// named and `skills` holds no skill, the whole repository is searched,
    /// except directories whose name starts with a `.`. A skill that is
    /// already declared is left as it is, so running it again adds what the
    /// repository has gained.
    #[usage(long, conflicts = ["name"])]
    all: bool,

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
            all: self.all,
        };
        let names = request.names()?;
        let path = self.config_path(&config, &names)?;
        let config = if self.path.is_some() && !is_global_config(&path) {
            enter_project_of(&path, config).await?
        } else {
            config
        };
        let names = crate::skills::add_declared(
            &config,
            &path,
            request,
            resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())?,
            self.dry_run,
        )
        .await?;
        if self.dry_run || names.is_empty() {
            return Ok(());
        }
        // a directory the write has just made is a project now
        if self.path.is_some() && !is_global_config(&path) {
            enter_project_of(&path, Config::get().await?).await?;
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

/// Run the rest as from the project of the config file at `path`, which
/// `--path` may put elsewhere: its settings and the files beside it decide
/// whether the skill may be added, where it is locked and where it is linked.
pub(super) async fn enter_project_of(path: &Path, config: Arc<Config>) -> Result<Arc<Config>> {
    // `.config/mise/mise.toml` and a conf.d folder are roots of their own, and
    // still part of the project around them
    let root = nested_root_project(path).unwrap_or_else(|| config_root(path));
    // a directory still to be made takes what it will inherit
    let Some(root) = root.ancestors().find(|dir| dir.is_dir()) else {
        return Ok(config);
    };
    if file::same_file(root, &env::current_dir()?) {
        return Ok(config);
    }
    let root = root.to_path_buf();
    // as `--cd` does, over one the command line or `MISE_CD` gave
    Settings::override_with(|settings| settings.cd = Some(root))?;
    Config::reset().await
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
