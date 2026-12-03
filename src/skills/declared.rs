//! The skills `[skills]` declares: where mise keeps them, fetching them, and
//! listing them beside the ones tools ship.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, bail, ensure};
use indexmap::IndexMap;
use mise_config::skills::SkillDecl;

use super::{DeclaredSkills, MissingSkill, Skill, SkillsScope};
use crate::config::{Config, Settings, is_global_config};
use crate::lock_file::LockFile;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::SingleReport;
use crate::{dirs, file, github, hash, packslip};

/// Where fetched skills are kept, as
/// `github.com/<owner>/<repo>/<commit>/<path>/<name>`, with the repository path
/// encoded as one directory.
pub(super) fn store_dir() -> PathBuf {
    dirs::DATA.join("skills")
}

/// One entry of `[skills]`, by the name it is linked under.
struct Declaration {
    name: String,
    decl: SkillDecl,
    /// The config file that declares it.
    config: PathBuf,
}

impl Declaration {
    fn repo_dir(&self) -> PathBuf {
        store_dir().join("github.com").join(self.decl.repo())
    }

    /// Where the commit a branch or tag resolved to is remembered, so that a
    /// fetched skill needs no network until its entry changes. Each entry of
    /// each config file remembers its own: what another resolved, perhaps under
    /// other settings, is not this one's choice.
    fn resolution_file(&self) -> PathBuf {
        let key = format!(
            "{}\0{}\0{}\0{}",
            self.config.display(),
            self.name,
            self.decl.git_ref.as_deref().unwrap_or("HEAD"),
            self.decl.path_for(&self.name)
        );
        self.repo_dir()
            .join("refs")
            .join(hash::hash_sha256_to_str(&key))
    }

    /// The commit this entry stands for, if mise knows it without asking.
    fn known_commit(&self) -> Option<String> {
        if let Some(git_ref) = &self.decl.git_ref
            && github::is_full_commit_sha(git_ref)
        {
            return Some(git_ref.to_ascii_lowercase());
        }
        let commit = file::read_to_string(self.resolution_file()).ok()?;
        let commit = commit.trim();
        github::is_full_commit_sha(commit).then(|| commit.to_string())
    }

    fn skill_dir(&self, commit: &str) -> PathBuf {
        let path = self.decl.path_for(&self.name);
        self.repo_dir()
            .join(commit)
            .join(urlencoding::encode(&path).as_ref())
            // an agent that follows the link finds the skill's own name
            .join(&self.name)
    }

    /// The commit and directory of the fetched skill. A finished one holds
    /// SKILL.md.
    fn fetched(&self) -> Option<(String, PathBuf)> {
        let commit = self.known_commit()?;
        let dir = self.skill_dir(&commit);
        dir.join("SKILL.md").is_file().then_some((commit, dir))
    }
}

/// The `[skills]` entries of the config files in `scope`. Where two files
/// declare a name, the one that ranks higher wins.
fn declarations(config: &Config, scope: SkillsScope) -> Result<Vec<Declaration>> {
    let mut entries: IndexMap<String, (&PathBuf, SkillDecl)> = IndexMap::new();
    for (path, cf) in &config.config_files {
        let global = is_global_config(path);
        if match scope {
            SkillsScope::Active => false,
            SkillsScope::Project => global,
            SkillsScope::Global => !global,
        } {
            continue;
        }
        for (name, decl) in cf.skills_config() {
            entries.entry(name).or_insert((path, decl));
        }
    }
    if entries.is_empty() {
        return Ok(vec![]);
    }
    let settings = Settings::get();
    if !settings.experimental_enabled(&mise_config::experimental::SKILLS) {
        warn_once!(
            "[skills] is experimental, so mise ignores it. Enable it with `mise settings experimental=true`"
        );
        return Ok(vec![]);
    }
    if settings.paranoid.config() {
        let unpinned = entries.iter().find(|(_, (_, decl))| {
            !decl
                .git_ref
                .as_deref()
                .is_some_and(github::is_full_commit_sha)
        });
        if let Some((name, _)) = unpinned {
            bail!(
                "paranoid mode binds trust to content, so skill {name} needs `ref` set to a full commit SHA"
            );
        }
    }
    Ok(entries
        .into_iter()
        .map(|(name, (config, decl))| Declaration {
            name,
            decl,
            config: config.clone(),
        })
        .collect())
}

/// The declared skills in `scope`: the fetched ones, and the ones still to be
/// fetched.
pub(super) fn skills(config: &Config, scope: SkillsScope) -> Result<DeclaredSkills> {
    let mut skills = DeclaredSkills::default();
    for declaration in declarations(config, scope)? {
        match declaration.fetched() {
            Some((commit, path)) => skills.found.push(Skill {
                name: declaration.name,
                tool: declaration.decl.source,
                version: short(&commit).to_string(),
                path,
            }),
            None => skills.missing.push(MissingSkill {
                name: declaration.name,
                tool: declaration.decl.source,
                version: declaration.decl.git_ref.unwrap_or_else(|| "HEAD".into()),
                why: if Settings::get().skills.fetch {
                    "run `mise install` to fetch it".into()
                } else {
                    "skills.fetch is off, so mise does not fetch it".into()
                },
                from_config: true,
            }),
        }
    }
    Ok(skills)
}

/// What [`fetch_declared`] found.
#[derive(Debug, Default)]
pub struct DeclaredFetch {
    /// Some config file declares a skill.
    pub declared: bool,
    /// A dry run found a skill it would fetch.
    pub pending: bool,
}

/// Fetch the declared skills that mise does not hold yet. One that cannot be
/// fetched is reported and left for the next run.
pub async fn fetch_declared(config: &Arc<Config>, dry_run: bool) -> Result<DeclaredFetch> {
    // A project and the global config may declare one name, and each links its own.
    let mut wanted = declarations(config, SkillsScope::Project)?;
    wanted.extend(declarations(config, SkillsScope::Global)?);
    let declarations = wanted;
    let mut outcome = DeclaredFetch {
        declared: !declarations.is_empty(),
        pending: false,
    };
    if !Settings::get().skills.fetch {
        return Ok(outcome);
    }
    for declaration in declarations {
        if declaration.fetched().is_some() {
            continue;
        }
        let name = &declaration.name;
        if dry_run {
            info!("would fetch skill {name} from {}", declaration.decl.source);
            outcome.pending = true;
            continue;
        }
        let pr = MultiProgressReport::get().add(&format!("skill {name}"));
        match fetch(&declaration, pr.as_ref()).await {
            Ok(commit) => pr.finish_with_message(format!("fetched {}", short(&commit))),
            Err(err) => {
                pr.finish_with_message("not fetched".into());
                warn!(
                    "could not fetch skill {name} from {}: {err:#}",
                    declaration.decl.source
                );
            }
        }
    }
    Ok(outcome)
}

/// Fetch one skill into the store, returning its commit.
async fn fetch(declaration: &Declaration, pr: &dyn SingleReport) -> Result<String> {
    let repo = declaration.decl.repo();
    let path = declaration.decl.path_for(&declaration.name);
    let commit = match declaration.known_commit() {
        Some(commit) => commit,
        None => {
            let git_ref = declaration.decl.git_ref.as_deref().unwrap_or("HEAD");
            pr.set_message(format!("resolve {git_ref}"));
            github::resolve_commit(repo, git_ref).await?
        }
    };
    let dest = declaration.skill_dir(&commit);
    {
        let _lock = store_lock(&dest).lock()?;
        if !dest.join("SKILL.md").is_file() {
            // Built beside its final place and moved there whole, so a
            // half-fetched skill never passes for a finished one.
            let staging = packslip::staging_dir(&dest)?;
            let built = async {
                packslip::fetch_repo_dir(repo, &commit, &path, &staging, pr).await?;
                ensure!(
                    staging.join("SKILL.md").is_file(),
                    "{path} in {repo} at {commit} holds no SKILL.md"
                );
                Ok(())
            }
            .await;
            packslip::into_place(&staging, &dest, built)?;
        }
    }
    // Remembered only once the skill is there, so a branch that did not hold
    // it yet is asked again.
    let resolution = declaration.resolution_file();
    if let Some(parent) = resolution.parent() {
        file::create_dir_all(parent)?;
    }
    // Of two runs resolving at once, the first to finish is the one kept.
    let _lock = store_lock(&resolution).lock()?;
    if declaration.known_commit().is_none() {
        file::write_atomic(&resolution, &commit)?;
    }
    Ok(commit)
}

/// The lock on `path` in the store, kept beside it: runs that share the data
/// directory need not share a cache directory.
fn store_lock(path: &Path) -> LockFile {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    LockFile::at(&path.with_file_name(format!(".{name}.lock")))
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_is_locked_beside_what_it_guards() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join("refs");
        let _held = store_lock(&refs.join("0123")).lock().unwrap();
        let beside = refs.join(".0123.lock");
        assert!(LockFile::at(&beside).try_lock().unwrap().is_none());
    }
}
