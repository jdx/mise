//! Agent skills: the ones active tools ship and the ones `[skills]` declares,
//! and the links `mise skills sync` makes to them.

mod declared;
mod exclude;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, WrapErr};

use crate::config::{Config, Settings};
use crate::file;
use crate::packslip::skills_of_toolset;
use crate::toolset::{ConfigScope, ToolSource, ToolsetBuilder};

pub use declared::{
    AddRequest, DeclaredFetch, DeclaredOutdated, DeclaredUpgrade, LockTargets, OutdatedSkill,
    SkillLocks, add_declared, check_declared, fetch_declared, lock_declared, outdated_declared,
    upgrade_declared,
};

/// A skill to link: a directory holding `SKILL.md`. For a tool's, `tool` and
/// `version` are the exact version that is active here; for one `[skills]`
/// declares, its source and commit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Skill {
    pub name: String,
    pub tool: String,
    pub version: String,
    pub path: PathBuf,
}

/// A declared skill that mise does not hold. Without this, a skill that never
/// arrived is indistinguishable from one nobody declared, and both look like
/// an empty `mise skills ls`.
#[derive(Debug, PartialEq, Eq)]
pub struct MissingSkill {
    pub name: String,
    pub tool: String,
    pub version: String,
    /// Why it is not there.
    pub why: String,
    /// Declared by `[skills]` rather than shipped by a tool.
    pub from_config: bool,
}

impl std::fmt::Display for MissingSkill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.from_config {
            return write!(
                f,
                "skill {} from {}@{} is not installed: {}",
                self.name, self.tool, self.version, self.why
            );
        }
        write!(
            f,
            "{}@{} declares a skill {} that is not installed: {}",
            self.tool, self.version, self.name, self.why
        )
    }
}

/// The declared skills that are there to link, and the ones that are not.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeclaredSkills {
    pub found: Vec<Skill>,
    pub missing: Vec<MissingSkill>,
}

impl DeclaredSkills {
    fn append(&mut self, mut other: DeclaredSkills) {
        // A skill `[skills]` declares keeps its name while it is missing:
        // another of that name is not what the config asked for.
        other.found.retain(|skill| {
            !self
                .missing
                .iter()
                .any(|missing| missing.from_config && missing.name == skill.name)
        });
        self.found.append(&mut other.found);
        self.missing.append(&mut other.missing);
    }
}

/// Where `sync_skills` records which links in a directory it made, so
/// only those are ever replaced or pruned. A link's target alone would not
/// tell a link mise made from one a person pointed into mise's installs.
pub(crate) const SYNC_STATE: &str = ".mise-skills.json";

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SyncState {
    /// Each link mise made, by name, with the target it was made with. A
    /// link at that name pointing anywhere else is somebody else's, even
    /// if it points into mise's installs.
    #[serde(default)]
    links: BTreeMap<String, String>,
}

/// A missing state file means nothing was linked yet. A malformed one is
/// an error, not an empty set: forgetting which links are mise's would
/// leave them as foreign, unreplaced and unpruned, for good.
fn read_sync_state(dir: &Path) -> Result<SyncState> {
    let path = dir.join(SYNC_STATE);
    if !path.is_file() {
        return Ok(SyncState::default());
    }
    let text = file::read_to_string(&path)?;
    serde_json::from_str(&text).wrap_err_with(|| {
        format!(
            "{} is not valid; it records which links in {} mise made. Fix or remove it, then run sync again",
            path.display(),
            dir.display()
        )
    })
}

fn write_sync_state(dir: &Path, state: &SyncState) -> Result<()> {
    let path = dir.join(SYNC_STATE);
    if state.links.is_empty() {
        if path.exists() {
            file::remove_file(&path)?;
        }
        return Ok(());
    }
    file::write_atomic(&path, serde_json::to_string_pretty(state)?)
}

/// The skills of every tool active in the current directory.
pub async fn active_skills(config: &Arc<Config>) -> Result<DeclaredSkills> {
    // Declared skills come first: where a tool ships one of the same name,
    // the config is what keeps it.
    let mut skills = declared::skills(config, SkillsScope::Active)?;
    let ts = config.get_toolset().await?;
    skills.append(skills_of_toolset(config, ts, |_| true)?);
    Ok(skills)
}

/// The skills of the active tools, leaving out the tools only the global
/// config asks for. Those belong in the home directory, so a project's skills
/// directory does not list them a second time. A tool a project file also
/// lists keeps whatever version is active, and so does one `MISE_*_VERSION`
/// selects.
pub async fn project_skills(config: &Arc<Config>) -> Result<DeclaredSkills> {
    let mut skills = declared::skills(config, SkillsScope::Project)?;
    let local = ToolsetBuilder::new()
        .with_scope(ConfigScope::LocalOnly)
        .without_runtime_env()
        .build_unresolved(config)?;
    let ts = config.get_toolset().await?;
    skills.append(skills_of_toolset(config, ts, |tv| {
        matches!(tv.request.source(), ToolSource::Environment(..))
            || local.versions.keys().any(|ba| ba.short == tv.ba().short)
    })?);
    Ok(skills)
}

/// The skills of the tools the global and system config select, wherever
/// the command runs and whatever a project or `MISE_*_VERSION` asks for. It
/// is what belongs in the home directory's skills.
pub async fn global_skills(config: &Arc<Config>) -> Result<DeclaredSkills> {
    let mut skills = declared::skills(config, SkillsScope::Global)?;
    let ts = ToolsetBuilder::new()
        .with_scope(ConfigScope::GlobalOnly)
        .without_runtime_env()
        .build(config)
        .await?;
    skills.append(skills_of_toolset(config, &ts, |_| true)?);
    Ok(skills)
}

/// Where skills are linked under `root`, a project root or the home
/// directory, and the symlink to create beside them once there is something
/// to link.
pub struct SkillsTarget {
    pub dir: PathBuf,
    /// The `.claude/skills` beside a default `.agents/skills`: where mise
    /// makes its link, and whether it may make one now.
    alias: Option<PathBuf>,
    create_alias: bool,
}

impl SkillsTarget {
    /// An explicit directory, with nothing to link beside it.
    pub fn at(dir: PathBuf) -> Self {
        Self {
            dir,
            alias: None,
            create_alias: false,
        }
    }

    /// Make `.claude/skills` a symlink to the directory, for a target mise
    /// chose because neither default existed. A path that is already there,
    /// even a dangling link, is somebody's and is left alone.
    pub fn link_alias(&self) -> Result<()> {
        let Some(alias) = &self.alias else {
            return Ok(());
        };
        let Some(parent) = alias.parent() else {
            return Ok(());
        };
        // A `.claude` that is itself a link may be shared with other
        // projects: nothing here is ours to make, change or un-hide in it.
        if file::is_symlink_or_junction(parent) {
            if self.create_alias && self.dir.is_dir() {
                warn!(
                    "{} is a link, so mise did not make {}; link it to {} to have Claude Code read these skills",
                    file::display_path(parent),
                    file::display_path(alias),
                    file::display_path(&self.dir)
                );
            }
            return Ok(());
        }
        if alias.symlink_metadata().is_ok() {
            // Somebody replaced the link with a real directory of their own
            // (or it never was ours): stop hiding it from git.
            if !file::is_symlink_or_junction(alias) {
                exclude::exclude_links(parent, [], SYNC_STATE)?;
            }
            return Ok(());
        }
        if !self.create_alias || !self.dir.is_dir() {
            return Ok(());
        }
        file::create_dir_all(parent)?;
        // Relative, so a project that moves keeps its link. A Windows
        // junction needs the absolute path.
        let target = if cfg!(windows) {
            self.dir.clone()
        } else {
            PathBuf::from("../.agents/skills")
        };
        file::make_symlink(&target, alias)?;
        exclude::exclude_links(parent, ["skills"], SYNC_STATE)
    }
}

/// The directory under `root` to link skills into: the `skills.dir`
/// setting, or that setting itself when it is absolute. Unset, an existing
/// `.agents/skills` wins, then an existing `.claude/skills`; with neither,
/// `.agents/skills` is used and `.claude/skills` is linked to it.
pub fn skills_target(root: &Path) -> SkillsTarget {
    if let Some(dir) = &Settings::get().skills.dir {
        return SkillsTarget::at(root.join(file::replace_path(dir)));
    }
    let agents = root.join(".agents/skills");
    let claude = root.join(".claude/skills");
    if agents.is_dir() {
        return SkillsTarget {
            dir: agents,
            alias: Some(claude),
            create_alias: false,
        };
    }
    if claude.is_dir() {
        return SkillsTarget::at(claude);
    }
    SkillsTarget {
        dir: agents,
        alias: Some(claude),
        create_alias: true,
    }
}

/// With `skills.auto_sync` on, link the active tools' skills into the
/// project after an install or a version change, and the global tools' skills
/// into the home directory. Nothing fails an install here: a problem is
/// reported and the tools stay installed. Outside a project root only the
/// global links are kept up to date.
pub async fn auto_sync_skills(config: &Arc<Config>) {
    // Installing or upgrading a global tool moves its skills too. Where the
    // project and the home directory share one skills directory (a project
    // rooted at home, or an absolute `skills.dir`), one pass writes there with
    // the tools of both, and a second would undo or prune it.
    auto_sync_project_skills(config).await;
    if !project_shares_home_dir(config) {
        auto_sync_global_skills(config).await;
    }
}

/// The project's part of [`auto_sync_skills`].
async fn auto_sync_project_skills(config: &Arc<Config>) {
    if let Some(root) = &config.project_root {
        let scope = if project_shares_home_dir(config) {
            SkillsScope::Active
        } else {
            SkillsScope::Project
        };
        auto_sync_skills_into(config, root, scope).await;
    }
}

/// Link what an upgrade of the declared skills moved: in the project for its
/// own, and under home for the global config's.
pub async fn sync_upgraded_skills(config: &Arc<Config>, upgrade: &DeclaredUpgrade) {
    match (upgrade.project_moved, upgrade.global_moved) {
        (true, true) => auto_sync_skills(config).await,
        (true, false) => auto_sync_project_skills(config).await,
        (false, true) => auto_sync_global_skills(config).await,
        (false, false) => return,
    }
    if !Settings::get().skills.auto_sync {
        // one directory for both takes both without a flag
        let shared = project_shares_home_dir(config);
        let mut commands = vec![];
        if upgrade.project_moved || shared {
            commands.push("`mise skills sync`");
        }
        if upgrade.global_moved && !shared {
            commands.push("`mise skills sync --global`");
        }
        info!("run {} to link the upgraded skills", commands.join(" and "));
    }
}

/// Link the skills just added to a config file, `global` or a project's, or
/// say how to.
pub async fn sync_added_skills(config: &Arc<Config>, global: bool) {
    if !Settings::get().skills.auto_sync {
        let flag = if global { " --global" } else { "" };
        info!("run `mise skills sync{flag}` to link them");
    } else if global {
        auto_sync_global_skills(config).await;
    } else {
        auto_sync_skills(config).await;
    }
}

/// Which tools a sync links the skills of.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SkillsScope {
    /// Every tool active in the directory, global ones included.
    Active,
    /// Only the tools a project config file selects.
    Project,
    /// Only the tools the global config selects.
    Global,
}

/// [`auto_sync_skills`] for a global change such as `mise use -g`: the links
/// go under the home directory, as `mise skills sync --global` writes them.
pub async fn auto_sync_global_skills(config: &Arc<Config>) {
    // A project whose directory is the home one has links for its own tools
    // there too, which a global-only pass would replace or prune.
    let scope = if project_shares_home_dir(config) {
        SkillsScope::Active
    } else {
        SkillsScope::Global
    };
    auto_sync_skills_into(config, &crate::dirs::HOME, scope).await;
}

fn project_shares_home_dir(config: &Config) -> bool {
    config.project_root.as_ref().is_some_and(|root| {
        same_dir(
            &skills_target(root).dir,
            &skills_target(&crate::dirs::HOME).dir,
        )
    })
}

/// Whether two skills directories are the same one, through symlinks such as
/// a home directory reached by its physical path.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

async fn auto_sync_skills_into(config: &Arc<Config>, root: &Path, scope: SkillsScope) {
    let settings = Settings::get();
    if !settings.skills.auto_sync {
        if scope != SkillsScope::Global {
            hint_skills(config, scope).await;
        }
        return;
    }
    let target = skills_target(root);
    let dir = target.dir.clone();
    let result = async {
        let collected = match scope {
            SkillsScope::Global => global_skills(config).await,
            SkillsScope::Project => project_skills(config).await,
            SkillsScope::Active => active_skills(config).await,
        };
        let (skills, prune) = match collected {
            Ok(skills) => (skills, settings.skills.prune),
            // Declared skills depend on no tool, so they are linked even when
            // the tools' cannot be listed. Nothing is pruned then.
            Err(err) => {
                let declared = declared::skills(config, scope)?;
                if declared.found.is_empty() {
                    return Err(err);
                }
                warn!("could not list the skills of the tools: {err:#}");
                (declared, false)
            }
        };
        // Reported, not warned: this runs after every install, and a skill
        // that is missing on purpose must not nag on each one. `mise skills
        // ls` is where someone asks the question, and it warns.
        for missing in &skills.missing {
            debug!("{missing}");
        }
        if skills.found.is_empty() && !prune {
            return Ok(SyncReport::default());
        }
        sync_skills(&dir, &skills.found, &link_roots(), prune)
    }
    .await;
    match result {
        Ok(report) => {
            if let Err(err) = target.link_alias() {
                warn!("could not link .claude/skills: {err}");
            }
            for name in &report.linked {
                info!("linked skill {name} into {}", file::display_path(&dir));
            }
            for name in &report.pruned {
                info!(
                    "removed skill link {name} from {}",
                    file::display_path(&dir)
                );
            }
            for (name, why) in &report.skipped {
                warn!("skipped skill {name}: {why}");
            }
        }
        Err(err) => warn!(
            "could not sync skills into {}: {err}",
            file::display_path(&dir)
        ),
    }
}

/// A tool may ship an agent skill that nothing links anywhere until
/// `mise skills sync` runs, and with `skills.auto_sync` off nothing ever
/// says so. Mention it once, and only when there is a skill to link.
async fn hint_skills(config: &Arc<Config>, scope: SkillsScope) {
    if !crate::hint::hint_would_display("skills") {
        return;
    }
    let skills = match scope {
        SkillsScope::Active => active_skills(config).await,
        _ => project_skills(config).await,
    };
    let Ok(skills) = skills else {
        return;
    };
    if skills.found.is_empty() {
        return;
    }
    hint!(
        "skills",
        "agent skills are available; link them into this project with",
        "mise skills sync"
    );
}

/// The directories whose contents mise links to as skills. A link into
/// anywhere else is never taken for one of mise's.
pub fn link_roots() -> Vec<PathBuf> {
    vec![
        crate::dirs::INSTALLS.to_path_buf(),
        crate::dirs::INSTALL_STORE.to_path_buf(),
        declared::store_dir(),
    ]
}

/// What [`sync_skills`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub linked: Vec<String>,
    pub unchanged: Vec<String>,
    pub pruned: Vec<String>,
    /// Skills not linked, with why.
    pub skipped: Vec<(String, String)>,
}

/// Link each skill into `dir` under its name. Only links mise made, which
/// it records in [`SYNC_STATE`] beside them and which point into one of
/// `roots` (see [`link_roots`]), are ever
/// replaced or, with `prune`, removed; anything else at a skill's name is
/// left alone.
pub fn sync_skills(
    dir: &Path,
    skills: &[Skill],
    roots: &[PathBuf],
    prune: bool,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    let before = read_sync_state(dir)?.links;
    let mut wanted: BTreeMap<&str, &Skill> = BTreeMap::new();
    for skill in skills {
        match wanted.get(skill.name.as_str()) {
            Some(first) => report.skipped.push((
                skill.name.clone(),
                format!(
                    "{} also provides a skill called {}; keeping that one",
                    first.tool, skill.name
                ),
            )),
            None => {
                wanted.insert(&skill.name, skill);
            }
        }
    }
    // Mise's own link: recorded under this name, still a link, still
    // pointing exactly where mise pointed it, and that is inside installs.
    // Where a link points, as recorded. Windows reports a junction's target
    // with a verbatim prefix, so both sides are simplified; a target that
    // still exists is also matched by identity.
    let points_at = |link: &Path, target: &str| {
        std::fs::read_link(link).is_ok_and(|t| {
            dunce::simplified(&t) == dunce::simplified(Path::new(target))
                || same_file::is_same_file(link, target).unwrap_or(false)
        })
    };
    let ours = |name: &str, link: &Path| {
        before.get(name).is_some_and(|target| {
            file::is_symlink_or_junction(link)
                && points_at(link, target)
                && roots
                    .iter()
                    .any(|dir| file::is_symlink_target_within(link, dir).unwrap_or(false))
        })
    };
    // The record is written before a link is made and after one is
    // removed, so a sync cut short never leaves a link mise made that it
    // would not recognise as its own next time.
    let mut current = before.clone();
    let persist = |links: &BTreeMap<String, String>| {
        write_sync_state(
            dir,
            &SyncState {
                links: links.clone(),
            },
        )
    };
    if !wanted.is_empty() {
        file::create_dir_all(dir)?;
    }
    for (name, skill) in &wanted {
        let link = dir.join(name);
        // Already right, and mise's: a link a person made to the same place
        // is still theirs and is not adopted.
        if ours(name, &link) && file::is_symlink_to(&link, &skill.path) {
            report.unchanged.push(name.to_string());
            continue;
        }
        if link.exists() || file::is_symlink_or_junction(&link) {
            if !ours(name, &link) {
                report.skipped.push((
                    name.to_string(),
                    format!("{} exists and is not a link mise made", link.display()),
                ));
                continue;
            }
            file::remove_all(&link)?;
        }
        current.insert(name.to_string(), skill.path.display().to_string());
        persist(&current)?;
        file::make_symlink(&skill.path, &link)?;
        report.linked.push(name.to_string());
    }
    let mut made: BTreeMap<String, String> = report
        .linked
        .iter()
        .chain(&report.unchanged)
        .filter_map(|name| {
            wanted
                .get(name.as_str())
                .map(|skill| (name.clone(), skill.path.display().to_string()))
        })
        .collect();
    if prune && dir.is_dir() {
        for entry in file::ls(dir)? {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !wanted.contains_key(name) && ours(name, &entry) {
                file::remove_all(&entry)?;
                current.remove(name);
                persist(&current)?;
                report.pruned.push(name.to_string());
            }
        }
    } else {
        // Without pruning, links made earlier stay mise's as long as they
        // still are what mise made.
        made.extend(
            before
                .iter()
                .filter(|(name, target)| {
                    let link = dir.join(name);
                    file::is_symlink_or_junction(&link) && points_at(&link, target)
                })
                .map(|(name, target)| (name.clone(), target.clone())),
        );
    }
    if made != current {
        persist(&made)?;
    }
    if dir.is_dir()
        && let Err(err) = exclude::exclude_links(dir, made.keys().map(String::as_str), SYNC_STATE)
    {
        warn!("could not keep the skill links out of git: {err:#}");
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_declared_skill_keeps_its_name() {
        let skill = |name: &str| Skill {
            name: name.into(),
            tool: "tool".into(),
            version: "1".into(),
            path: PathBuf::from(name),
        };
        let mut skills = DeclaredSkills {
            found: vec![],
            missing: vec![MissingSkill {
                name: "web".into(),
                tool: "github:o/r".into(),
                version: "main".into(),
                why: "not fetched".into(),
                from_config: true,
            }],
        };
        skills.append(DeclaredSkills {
            found: vec![skill("web"), skill("other")],
            missing: vec![],
        });
        assert_eq!(skills.found, vec![skill("other")]);
    }

    #[test]
    fn sync_links_only_what_mise_made() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let v1 = installs.join("tool/1/skills/t");
        let v2 = installs.join("tool/2/skills/t");
        let other = installs.join("other/1/skills/o");
        for p in [&v1, &v2, &other] {
            std::fs::create_dir_all(p).unwrap();
        }
        let skill = |name: &str, tool: &str, version: &str, path: &Path| Skill {
            name: name.into(),
            tool: tool.into(),
            version: version.into(),
            path: path.to_path_buf(),
        };
        let target = dir.path().join("project/.claude/skills");

        let report = sync_skills(
            &target,
            &[skill("t", "tool", "1", &v1)],
            std::slice::from_ref(&installs),
            false,
        )
        .unwrap();
        assert_eq!(report.linked, ["t"]);
        assert!(file::is_symlink_to(&target.join("t"), &v1));

        // Same again: nothing to do. A version switch: the link follows.
        let report = sync_skills(
            &target,
            &[skill("t", "tool", "1", &v1)],
            std::slice::from_ref(&installs),
            false,
        )
        .unwrap();
        assert_eq!(report.unchanged, ["t"]);
        let report = sync_skills(
            &target,
            &[skill("t", "tool", "2", &v2)],
            std::slice::from_ref(&installs),
            false,
        )
        .unwrap();
        assert_eq!(report.linked, ["t"]);
        assert!(file::is_symlink_to(&target.join("t"), &v2));

        // A real directory, or a link mise did not make, is left alone.
        std::fs::create_dir_all(target.join("mine")).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        file::make_symlink(&elsewhere, &target.join("theirs")).unwrap();
        let report = sync_skills(
            &target,
            &[
                skill("mine", "tool", "2", &v2),
                skill("theirs", "tool", "2", &v2),
                skill("o", "other", "1", &other),
                skill("o", "tool", "2", &v2),
            ],
            std::slice::from_ref(&installs),
            true,
        )
        .unwrap();
        assert_eq!(report.linked, ["o"]);
        assert_eq!(report.skipped.len(), 3, "{:?}", report.skipped);
        assert!(target.join("mine").is_dir());
        assert!(file::is_symlink_to(&target.join("theirs"), &elsewhere));
        assert_eq!(
            report.pruned,
            ["t"],
            "no longer active, and a link mise made"
        );
        assert!(!target.join("t").is_symlink());
        let state: serde_json::Value =
            serde_json::from_str(&file::read_to_string(target.join(SYNC_STATE)).unwrap()).unwrap();
        assert_eq!(
            state["links"],
            serde_json::json!({ "o": other.display().to_string() })
        );

        // A person who removes mise's link and makes their own at the same
        // name, even into the installs directory, keeps it: the target is
        // not the one mise recorded.
        file::remove_all(target.join("o")).unwrap();
        file::make_symlink(&v1, &target.join("o")).unwrap();
        let report = sync_skills(
            &target,
            &[skill("o", "other", "1", &other)],
            std::slice::from_ref(&installs),
            true,
        )
        .unwrap();
        assert!(file::is_symlink_to(&target.join("o"), &v1), "left alone");
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        assert_eq!(report.pruned, Vec::<String>::new());
        let state: serde_json::Value = serde_json::from_str(
            &file::read_to_string(target.join(SYNC_STATE)).unwrap_or("{}".into()),
        )
        .unwrap();
        assert!(
            state["links"].get("o").is_none(),
            "no longer mise's: {state}"
        );
        file::remove_all(target.join("o")).unwrap();
        let report = sync_skills(
            &target,
            &[skill("o", "other", "1", &other)],
            std::slice::from_ref(&installs),
            false,
        )
        .unwrap();
        assert_eq!(report.linked, ["o"]);

        // A link a person pointed into mise's installs is not mise's to touch,
        // even though its target says otherwise.
        file::make_symlink(&v1, &target.join("handmade")).unwrap();
        let report = sync_skills(
            &target,
            &[
                skill("handmade", "tool", "2", &v2),
                skill("o", "other", "1", &other),
            ],
            std::slice::from_ref(&installs),
            true,
        )
        .unwrap();
        assert!(
            file::is_symlink_to(&target.join("handmade"), &v1),
            "left alone"
        );
        assert_eq!(report.pruned, Vec::<String>::new());
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);

        // Even a person's link that already points at the wanted skill is
        // not adopted: it is skipped, not recorded as mise's.
        file::make_symlink(&other, &target.join("same")).unwrap();
        let report = sync_skills(
            &target,
            &[skill("same", "other", "1", &other)],
            std::slice::from_ref(&installs),
            false,
        )
        .unwrap();
        assert_eq!(report.unchanged, Vec::<String>::new());
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        let state: serde_json::Value =
            serde_json::from_str(&file::read_to_string(target.join(SYNC_STATE)).unwrap()).unwrap();
        assert!(state["links"].get("same").is_none(), "{state}");

        // A malformed state file is an error, never an empty set.
        file::write(target.join(SYNC_STATE), "{not json").unwrap();
        let err = sync_skills(
            &target,
            &[skill("o", "other", "1", &other)],
            std::slice::from_ref(&installs),
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("is not valid"), "{err}");

        // Nothing to link creates nothing.
        let empty = dir.path().join("empty");
        let report = sync_skills(&empty, &[], std::slice::from_ref(&installs), false).unwrap();
        assert_eq!(report, SyncReport::default());
        assert!(!empty.exists());
    }
}
