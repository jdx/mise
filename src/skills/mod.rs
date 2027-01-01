//! Agent skills: the ones active tools ship, the ones `[skills]` declares and
//! the ones mise provides itself, and the links `mise skills sync` makes to
//! them.

mod builtin;
mod declared;
mod exclude;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use jdx_err::{Result, WrapErr};
use path_absolutize::Absolutize;

use crate::config::settings::{self, ActingSettings};
use crate::config::{ActingConfig, Config, Settings};
use crate::file;
use crate::lock_file::LockFile;
use crate::packslip::skills_of_toolset;
use crate::toolset::{ConfigScope, ResolveOptions, ToolSource, ToolsetBuilder};

pub use declared::{
    AddRequest, DeclaredBump, DeclaredFetch, DeclaredOutdated, DeclaredUpgrade, LockTargets,
    OutdatedSkill, SkillBump, SkillLocks, add_declared, bump_declared, check_declared,
    fetch_declared, lock_declared, outdated_declared, project_skill_names, upgrade_bumped,
    upgrade_declared,
};

/// A skill to link: a directory holding `SKILL.md`. For a tool's, `tool` and
/// `version` are the exact version that is active here; for one `[skills]`
/// declares, its source and commit, or for one linked where it is, the version
/// of its npm package or `local`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Skill {
    pub name: String,
    pub tool: String,
    pub version: String,
    pub path: PathBuf,
    /// Declared with a `path:` or `node_modules:` source, so `path` is wherever
    /// that leads and not under one of [`link_roots`], unless it is a copy with
    /// other frontmatter.
    #[serde(skip)]
    pub local: bool,
    /// The directories `[skills]` limits the skill to, under the same root as
    /// the directories synced. Empty links it into every one.
    #[serde(skip)]
    pub dirs: Vec<PathBuf>,
    /// The files `exclude` leaves out of a `[skills]` entry, relative to the
    /// skill's directory.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
}

/// A declared skill that mise does not hold. Without this, a skill that never
/// arrived is indistinguishable from one nobody declared, and both look like
/// an empty `mise skills ls`.
#[derive(Debug, PartialEq, Eq)]
pub struct MissingSkill {
    pub name: String,
    pub tool: String,
    /// Empty where there is none to name.
    pub version: String,
    /// Why it is not there.
    pub why: String,
    /// Declared by `[skills]` rather than shipped by a tool.
    pub from_config: bool,
    /// The only directories it goes in, as for a [`Skill`]. Empty for all.
    pub dirs: Vec<PathBuf>,
}

impl std::fmt::Display for MissingSkill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.from_config {
            write!(f, "skill {} from {}", self.name, self.tool)?;
            if !self.version.is_empty() {
                write!(f, "@{}", self.version)?;
            }
            return write!(f, " is not installed: {}", self.why);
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
    /// The skills `[skills]` declares of which it cannot be told whether they
    /// are there.
    pub unknown: Vec<UnknownSkills>,
    /// The skills of npm packages that are there but cannot be linked, such as
    /// one whose frontmatter cannot be changed.
    pub unusable: Vec<UnknownSkills>,
    /// Every directory a tool whose skills could not be read is installed in. A
    /// link into one may still be wanted.
    pub unread: Vec<PathBuf>,
}

/// Where a `[skills]` entry links from while what is there cannot be told, such
/// as in a package that is not installed now. The links mise made into it are
/// kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownSkills {
    /// The directory of a skill, or one that holds several.
    pub path: PathBuf,
    /// Whether this is where the store has copies, which it keeps in
    /// `<digest>/<name>` where the skill itself would be.
    pub copied: bool,
    /// The name of the one skill at `path`, or `None` where that holds several,
    /// each in the directory of its name.
    pub name: Option<String>,
    /// As [`Skill::dirs`].
    pub dirs: Vec<PathBuf>,
    /// The names `[skills]` gives to another entry, which comes before this one.
    pub outranked: BTreeSet<String>,
}

impl UnknownSkills {
    /// Whether the link called `name`, made to `target`, may be to one of these.
    fn may_hold(&self, name: &str, target: &str) -> bool {
        let mut target = Path::new(target);
        if self.copied {
            let copies = target.parent().and_then(Path::parent);
            let Some(copies) = copies.filter(|_| target.ends_with(name)) else {
                return false;
            };
            target = copies;
        }
        let would_link = match &self.name {
            Some(own) => own == name && target == self.path,
            None => target == self.path.join(name),
        };
        would_link && !self.outranked.contains(name)
    }
}

impl Skill {
    /// Whether `[skills]` declares it, which puts it before any tool's.
    fn is_declared(&self) -> bool {
        self.local || self.path.starts_with(declared::store_dir())
    }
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
        self.unread.append(&mut other.unread);
        self.unknown.append(&mut other.unknown);
        self.unusable.append(&mut other.unusable);
    }

    /// Add mise's own skills, each unless something already has its name:
    /// a skill the config declares or a tool ships is the one that was
    /// asked for.
    fn append_builtin(&mut self, builtin: Vec<Skill>) {
        for skill in builtin {
            let taken = self.found.iter().any(|found| found.name == skill.name)
                || self
                    .missing
                    .iter()
                    .any(|missing| missing.from_config && missing.name == skill.name);
            if !taken {
                self.found.push(skill);
            }
        }
    }
}

/// Where [`sync_skills`] records which links in a directory it made, so
/// only those are ever replaced or pruned. A link's target alone would not
/// tell a link mise made from one a person pointed into mise's installs.
pub(crate) const SYNC_STATE: &str = ".mise-skills.json";

/// The file in a directory that a sync of it holds on Windows.
const SYNC_LOCK: &str = ".mise-skills.lock";

/// Whether a sync keeps a file of this name beside the links it makes.
fn is_sync_file(name: &std::ffi::OsStr) -> bool {
    name == SYNC_STATE || name == SYNC_LOCK
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SyncState {
    /// Each link mise made, by name, with the target it was made with. A
    /// link at that name pointing anywhere else is somebody else's, even
    /// if it points into mise's installs.
    #[serde(default)]
    links: BTreeMap<String, String>,
    /// The names in `links` made for a [local](Skill::local) skill, whose
    /// targets may be outside [`link_roots`].
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    local: BTreeSet<String>,
    /// When the last sync that wanted each of `links`, or had a reason to keep it,
    /// [started](sync_start).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    wanted: BTreeMap<String, u64>,
    /// As [`last_prune`], for a sync that has another state directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pruned_at: Option<u64>,
}

/// The time, in microseconds since the epoch. Taken before the skills are listed,
/// it is the start of a sync for [`sync_skills`].
pub fn sync_start() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_micros() as u64)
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

/// What listing the declared skills does about a changed copy of an npm
/// package's skill that is not in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Copies {
    /// Make it, to link it.
    Make,
    /// Say that it is missing, as listing the skills to show them writes none.
    Find,
    /// Take it to be where it will be, to see whether there is a skill to link.
    Expect,
}

/// The skills of every tool active in the current directory, and mise's own.
pub async fn active_skills(config: &Arc<Config>, copies: Copies) -> Result<DeclaredSkills> {
    // Declared skills come first: where a tool ships one of the same name,
    // the config is what keeps it.
    let mut skills = declared::skills(config, SkillsScope::Active, copies)?;
    let ts = config.get_toolset().await?;
    skills.append(skills_of_toolset(config, ts, |_| true)?);
    skills.append_builtin(builtin::skills());
    Ok(skills)
}

/// The skills of the active tools, leaving out the tools only the global
/// config asks for. Those belong in the home directory, so a project's skills
/// directory does not list them a second time. A tool a project file also
/// lists keeps whatever version is active, and so does one `MISE_*_VERSION`
/// selects.
pub async fn project_skills(config: &Arc<Config>, copies: Copies) -> Result<DeclaredSkills> {
    let mut skills = declared::skills(config, SkillsScope::Project, copies)?;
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
/// the command runs and whatever a project or `MISE_*_VERSION` asks for,
/// and mise's own, which no project selects. It is what belongs in the home
/// directory's skills.
pub async fn global_skills(config: &Arc<Config>) -> Result<DeclaredSkills> {
    let mut skills = declared::skills(config, SkillsScope::Global, Copies::Make)?;
    let ts = ToolsetBuilder::new()
        .with_scope(ConfigScope::GlobalOnly)
        .without_runtime_env()
        .build(config)
        .await?;
    skills.append(skills_of_toolset(config, &ts, |_| true)?);
    skills.append_builtin(builtin::skills());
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
    create_alias: AliasCreation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AliasCreation {
    Never,
    // Existing global skills can be shared before routing individual skills.
    BeforeSync,
    // Neither directory exists. Wait until sync has created one.
    AfterSync,
}

impl SkillsTarget {
    /// An explicit directory, with nothing to link beside it.
    pub fn at(dir: PathBuf) -> Self {
        Self {
            dir,
            alias: None,
            create_alias: AliasCreation::Never,
        }
    }

    /// Whether a skill that goes in `dirs` alone, or anywhere if there are
    /// none, goes in this target.
    fn takes(&self, dirs: &[PathBuf]) -> bool {
        dirs.is_empty() || dirs.iter().any(|dir| self.writes(dir))
    }

    /// Whether a sync of this target writes what `dir` names: its directory,
    /// or the alias it has yet to make to it. Until that alias exists nothing
    /// on disk says the two are one.
    fn writes(&self, dir: &Path) -> bool {
        same_dir(&self.dir, dir)
            || self.create_alias == AliasCreation::AfterSync
                && self.alias.as_deref().is_some_and(|alias| {
                    alias.symlink_metadata().is_err()
                        && !alias.parent().is_some_and(file::is_symlink_or_junction)
                        && same_dir(alias, dir)
                })
    }

    /// Whether syncing `self` and `other` writes one directory.
    fn meets(&self, other: &SkillsTarget) -> bool {
        self.writes(&other.dir) || other.writes(&self.dir)
    }

    /// Only route skills through an existing home directory's alias once it
    /// is actually in place. A failed attempt can be retried on the next sync.
    pub fn prepare_alias(&self) {
        if self.create_alias == AliasCreation::BeforeSync
            && let Err(err) = self.update_alias()
        {
            warn_once!("could not link .claude/skills: {err}");
        }
    }

    /// Make `.claude/skills` a symlink to the directory, for default global
    /// sync or a project where neither path existed. An existing path,
    /// even a dangling link, is somebody's and is left alone.
    pub fn link_alias(&self) -> Result<()> {
        if self.create_alias == AliasCreation::BeforeSync {
            return Ok(());
        }
        self.update_alias()
    }

    fn update_alias(&self) -> Result<()> {
        let Some(alias) = &self.alias else {
            return Ok(());
        };
        let Some(parent) = alias.parent() else {
            return Ok(());
        };
        // A `.claude` that is itself a link may be shared with other
        // projects: nothing here is ours to make, change or un-hide in it.
        if file::is_symlink_or_junction(parent) {
            if self.create_alias != AliasCreation::Never && self.dir.is_dir() {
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
            return exclude::reconcile_alias(parent, alias);
        }
        if self.create_alias == AliasCreation::Never {
            return Ok(());
        }
        if !self.dir.is_dir() {
            if self.create_alias == AliasCreation::BeforeSync {
                jdx_err::bail!(
                    "{} disappeared during sync; retry global sync",
                    file::display_path(&self.dir)
                );
            }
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
        exclude::create_alias(
            parent,
            alias,
            &target,
            self.create_alias == AliasCreation::AfterSync,
        )
    }
}

/// The directories under `root`, a project root, to link skills into: those of
/// the `skills.dirs` setting, or else the one of `skills.dir`. Absolute ones
/// are used as written. With neither set, an existing `.agents/skills` wins,
/// then an existing `.claude/skills`; with neither, `.agents/skills` is used
/// and `.claude/skills` is linked to it.
pub fn project_targets(root: &Path) -> Vec<SkillsTarget> {
    let skills = &Settings::get().skills;
    targets_in(
        root,
        skills.dirs.as_deref(),
        skills.dir.as_deref(),
        SkillsScope::Project,
    )
}

/// [`project_targets`] for the home directory, where `skills.global_dirs`
/// comes before the settings a project uses too.
pub fn global_targets() -> Vec<SkillsTarget> {
    let skills = &Settings::get().skills;
    let dirs = non_empty(skills.global_dirs.as_deref()).or(skills.dirs.as_deref());
    targets_in(
        &crate::dirs::HOME,
        dirs,
        skills.dir.as_deref(),
        SkillsScope::Global,
    )
}

/// An empty list is no choice of directories.
fn non_empty(dirs: Option<&[PathBuf]>) -> Option<&[PathBuf]> {
    dirs.filter(|dirs| !dirs.is_empty())
}

fn targets_in(
    root: &Path,
    dirs: Option<&[PathBuf]>,
    dir: Option<&Path>,
    scope: SkillsScope,
) -> Vec<SkillsTarget> {
    let at = |dir: &Path| SkillsTarget::at(root.join(file::replace_path(dir)));
    if let Some(dirs) = non_empty(dirs) {
        return dirs.iter().map(|dir| at(dir)).collect();
    }
    if let Some(dir) = dir {
        return vec![at(dir)];
    }
    vec![default_target(root, scope)]
}

fn default_target(root: &Path, scope: SkillsScope) -> SkillsTarget {
    let agents = root.join(".agents/skills");
    let claude = root.join(".claude/skills");
    if agents.is_dir() {
        return SkillsTarget {
            dir: agents,
            create_alias: if scope == SkillsScope::Global && claude.symlink_metadata().is_err() {
                AliasCreation::BeforeSync
            } else {
                AliasCreation::Never
            },
            alias: Some(claude),
        };
    }
    if claude.is_dir() {
        return SkillsTarget::at(claude);
    }
    SkillsTarget {
        dir: agents,
        alias: Some(claude),
        create_alias: AliasCreation::AfterSync,
    }
}

/// Whether a sync of one of `targets` writes the directory `target` does.
fn any_meets(targets: &[SkillsTarget], target: &SkillsTarget) -> bool {
    targets.iter().any(|other| other.meets(target))
}

/// The skills of `skills` that `target` takes: all but those whose `dirs`
/// name other directories. The first skill of a name is the one that name
/// stands for, so where it is left out, no later one takes its place.
pub fn skills_for(target: &SkillsTarget, skills: Vec<Skill>) -> Vec<Skill> {
    let mut named = BTreeSet::new();
    let mut left_out = BTreeSet::new();
    skills
        .into_iter()
        .filter(|skill| {
            if named.insert(skill.name.clone()) && !target.takes(&skill.dirs) {
                left_out.insert(skill.name.clone());
            }
            !left_out.contains(&skill.name)
        })
        .collect()
}

/// What of `unknown` may be linked into `target`, going by each one's `dirs`.
pub fn unknown_for(target: &SkillsTarget, unknown: Vec<UnknownSkills>) -> Vec<UnknownSkills> {
    unknown
        .into_iter()
        .filter(|at| target.takes(&at.dirs))
        .collect()
}

/// A directory to sync, and the tools whose skills belong in it.
pub struct PlannedSync {
    pub target: SkillsTarget,
    pub scope: SkillsScope,
}

/// The directories a sync of the project at `root` writes. Each takes the
/// project's own skills, except one the home directory's sync writes too,
/// which takes every active one: a second pass would undo or prune the first.
pub fn project_syncs(root: &Path) -> Vec<PlannedSync> {
    let home = global_targets();
    project_targets(root)
        .into_iter()
        .map(|target| PlannedSync {
            scope: if any_meets(&home, &target) {
                SkillsScope::Active
            } else {
                SkillsScope::Project
            },
            target,
        })
        .collect()
}

/// The directories under home that the automatic sync of the global skills
/// writes. One the project's sync writes too takes every active skill.
pub fn global_syncs(config: &Config) -> Vec<PlannedSync> {
    let project = config
        .project_root
        .as_deref()
        .map(project_targets)
        .unwrap_or_default();
    global_targets()
        .into_iter()
        .map(|target| PlannedSync {
            scope: if any_meets(&project, &target) {
                SkillsScope::Active
            } else {
                SkillsScope::Global
            },
            target,
        })
        .collect()
}

/// The skills `scope` links, to link them.
pub async fn scoped_skills(config: &Arc<Config>, scope: SkillsScope) -> Result<DeclaredSkills> {
    match scope {
        SkillsScope::Active => active_skills(config, Copies::Make).await,
        SkillsScope::Project => project_skills(config, Copies::Make).await,
        SkillsScope::Global => global_skills(config).await,
    }
}

/// Whether `skills.auto_sync` links a skill that depends on no tool or
/// `[skills]` entry: mise's own. An install with nothing to install has it to
/// link all the same.
pub fn auto_syncs_builtin() -> bool {
    let settings = Settings::get();
    settings.skills.auto_sync && settings.skills.builtin && settings.skills.builtin_sync
}

/// Bring mise's own skill, if it was written before, up to date with this
/// mise, so the links to it show this version's docs after an upgrade.
pub fn refresh_builtin() {
    builtin::refresh();
}

/// With `skills.auto_sync` on, link the active tools' skills into the
/// project after an install or a version change, and the global tools' skills
/// into the home directory. Nothing fails an install here: a problem is
/// reported and the tools stay installed. Outside a project root only the
/// global links are kept up to date.
pub async fn auto_sync_skills(config: &Arc<Config>) {
    // Installing or upgrading a global tool moves its skills too. A directory
    // both the project and the home directory use (a project rooted at home,
    // or an absolute `skills.dir`) is planned twice, each time with the tools
    // of both, and written once.
    auto_sync(config, own_syncs(config), None).await;
}

/// The directories [`auto_sync_skills`] writes for `config`.
fn own_syncs(config: &Config) -> Vec<PlannedSync> {
    let mut syncs = project_root_syncs(config);
    syncs.extend(global_syncs(config));
    syncs
}

/// [`auto_sync_skills`] in every project of the monorepo `config` is in, for an
/// install of all their tools. Each project gets the links it would get if mise
/// had run there, going by its own settings.
pub async fn auto_sync_monorepo_skills(config: &Arc<Config>) {
    auto_sync_monorepo(config, None).await;
}

/// [`auto_sync_skills`], or with `monorepo` [`auto_sync_monorepo_skills`], for the
/// [local](Skill::local) skills in `dirs` alone, once an install is over. The
/// install's own sync runs before the project's hooks and the runtime symlinks, so
/// it may have found a directory missing and left out, or pruned, its link. Links
/// of other skills are left as they are, with none pruned: a source may be gone
/// for now that the first sync still saw.
pub async fn auto_sync_local_skills(config: &Arc<Config>, dirs: &[PathBuf], monorepo: bool) {
    if dirs.is_empty() {
        return;
    }
    if monorepo {
        auto_sync_monorepo(config, Some(dirs)).await;
    } else {
        auto_sync(config, own_syncs(config), Some(dirs)).await;
    }
}

/// As [`auto_sync`], for the directories of every project. An install may sync
/// twice, so each problem is reported once.
async fn auto_sync_monorepo(config: &Arc<Config>, only: Option<&[PathBuf]>) {
    let dirs = match config.monorepo_project_dirs() {
        Ok(dirs) => dirs,
        Err(err) => {
            warn_once!("could not sync the skills of the monorepo: {err:#}");
            return;
        }
    };
    let mut plans = vec![];
    // the directories of projects whose skills are not known here
    let mut unknown = vec![];
    // no project's directories are unknown themselves, nor any project
    let mut readable = config
        .readable_monorepo_config_roots()
        .inspect_err(|err| warn_once!("not pruning skill links: {err:#}"))
        .is_ok();
    let mut roots = BTreeSet::new();
    for dir in dirs {
        let failed = |err| {
            warn_once!(
                "could not sync the skills of {}: {err:#}",
                file::display_path(&dir)
            );
        };
        let settings = match settings::of_project(&dir) {
            Ok(settings) => settings,
            Err(err) => {
                failed(err);
                readable = false;
                continue;
            }
        };
        let _acting = ActingSettings::new(&settings);
        if !settings.skills.auto_sync {
            unknown.extend(project_targets(&dir));
            unknown.extend(global_targets());
            continue;
        }
        match config.monorepo_project(&dir).await {
            // a directory with no config of its own is part of the project
            // above it
            Ok(project) if roots.insert(project.project_root.clone()) => {
                plans.extend(own_syncs(&project).into_iter().map(|sync| Plan {
                    config: project.clone(),
                    settings: settings.clone(),
                    sync,
                    acts: true,
                }));
            }
            Ok(_) => {}
            Err(err) => {
                failed(err);
                unknown.extend(project_targets(&dir));
                unknown.extend(global_targets());
            }
        }
    }
    if plans.is_empty() {
        // Nothing to link, or no project that wants it: only the hint is left.
        builtin::refresh();
        if !Settings::get().skills.auto_sync {
            hint_syncs(config, &own_syncs(config)).await;
        }
        return;
    }
    sync_plans(plans, only, |target| {
        readable && !any_meets(&unknown, target)
    })
    .await;
}

fn project_root_syncs(config: &Config) -> Vec<PlannedSync> {
    config
        .project_root
        .as_deref()
        .map(project_syncs)
        .unwrap_or_default()
}

/// Link what an upgrade of the declared skills moved: in the project for its
/// own, and under home for the global config's.
pub async fn sync_upgraded_skills(config: &Arc<Config>, upgrade: &DeclaredUpgrade) {
    match (upgrade.project_moved, upgrade.global_moved) {
        (true, true) => auto_sync_skills(config).await,
        (true, false) => auto_sync(config, project_root_syncs(config), None).await,
        (false, true) => auto_sync_global_skills(config).await,
        (false, false) => return,
    }
    if !Settings::get().skills.auto_sync {
        let home = global_syncs(config);
        // a directory both use takes both without a flag
        let shared = home.iter().any(|sync| sync.scope == SkillsScope::Active);
        let apart = home.iter().any(|sync| sync.scope == SkillsScope::Global);
        let mut commands = vec![];
        if upgrade.project_moved || upgrade.global_moved && shared {
            commands.push("`mise skills sync`");
        }
        if upgrade.global_moved && apart {
            // first, so that the plain sync has the last word where they meet
            let at = if shared { 0 } else { commands.len() };
            commands.insert(at, "`mise skills sync --global`");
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
/// go under the home directory.
pub async fn auto_sync_global_skills(config: &Arc<Config>) {
    auto_sync(config, global_syncs(config), None).await;
}

/// Whether two skills directories are the same one, through symlinks such as
/// a home directory reached by its physical path. Either may be yet to be
/// created: the answer is the same before and after a sync makes it.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || resolved(a, 0) == resolved(b, 0)
}

/// `path` with its links followed as far as it exists, and through those that
/// lead to what does not yet.
fn resolved(path: &Path, links: u8) -> PathBuf {
    // a leading `..` climbs from the current directory, so start from it
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            out.pop();
            continue;
        }
        out.push(part);
        if let Ok(real) = dunce::canonicalize(&out) {
            out = real;
        } else if links < MAX_LINKS
            && let Ok(target) = std::fs::read_link(&out)
        {
            out.pop();
            out = resolved(&out.join(target), links + 1);
        }
    }
    out
}

/// How many links are followed along one path, so a loop of them ends. More
/// than any supported system follows itself.
const MAX_LINKS: u8 = 64;

/// Sync the directories of `syncs`, with every skill of their scopes or `only`
/// the local skills in some directories.
async fn auto_sync(config: &Arc<Config>, syncs: Vec<PlannedSync>, only: Option<&[PathBuf]>) {
    let settings = Settings::get();
    if !settings.skills.auto_sync {
        // a link made earlier shows this mise's skill all the same
        builtin::refresh();
        hint_syncs(config, &syncs).await;
        return;
    }
    let plans = syncs
        .into_iter()
        .map(|sync| Plan {
            config: config.clone(),
            settings: settings.clone(),
            sync,
            acts: false,
        })
        .collect();
    sync_plans(plans, only, |_| true).await;
}

/// A directory to sync for one project.
struct Plan {
    config: Arc<Config>,
    /// The project's own, which decide the skills it has.
    settings: Arc<Settings>,
    sync: PlannedSync,
    /// Whether `config` and `settings` are to stand in for this run's own, which
    /// every thread sees. Only for an install of a whole monorepo: another one may
    /// be for a task that is injected while others run.
    acts: bool,
}

/// Sync each planned directory with the skills its config has for it. One that
/// several projects of a monorepo share, such as an absolute `skills.dir`, is
/// written once with the skills of all of them: a pass for each would prune the
/// links of the one before. It is pruned only if each of them has
/// `skills.prune` on, and `may_modify` accepts it: it may also belong to a
/// project whose skills are not among these.
async fn sync_plans(
    plans: Vec<Plan>,
    only: Option<&[PathBuf]>,
    may_modify: impl Fn(&SkillsTarget) -> bool,
) {
    // whatever is synced below, a link made earlier shows this mise's skill
    builtin::refresh();
    // An explicit destination in another project must stay independent.
    // Prepare the global alias before grouping plans, even when a project
    // rooted at home will do the actual sync.
    if let Some(target) = plans
        .iter()
        .map(|plan| &plan.sync.target)
        .find(|target| target.create_alias == AliasCreation::BeforeSync)
        && let Some(alias) = &target.alias
        && may_modify(&SkillsTarget::at(alias.clone()))
        && !plans
            .iter()
            .any(|plan| same_dir(&plan.sync.target.dir, alias))
    {
        target.prepare_alias();
    }
    let mut done: Vec<PathBuf> = vec![];
    for plan in &plans {
        let target = &plan.sync.target;
        // two plans can name one directory, perhaps through a link. After one
        // that failed, the other is still tried.
        if done.iter().any(|dir| same_dir(dir, &target.dir)) {
            continue;
        }
        if auto_sync_into(target, &sharing(&plans, plan), may_modify(target), only).await {
            done.push(target.dir.clone());
        }
    }
}

/// `plan` and the others that write the same directory with skills of their
/// own. The global skills come last: where a project selects another version of
/// a global tool, its directory takes that one.
fn sharing<'a>(plans: &'a [Plan], plan: &'a Plan) -> Vec<&'a Plan> {
    let mut sharing = vec![plan];
    for other in plans {
        let known = sharing.iter().any(|known| {
            known.sync.scope == other.sync.scope && Arc::ptr_eq(&known.config, &other.config)
        });
        if !known && other.sync.target.meets(&plan.sync.target) {
            sharing.push(other);
        }
    }
    sharing.sort_by_key(|plan| plan.sync.scope == SkillsScope::Global);
    sharing
}

/// Mention the skills that a sync of `syncs` would link, with `skills.auto_sync`
/// off.
async fn hint_syncs(config: &Arc<Config>, syncs: &[PlannedSync]) {
    if let Some(scope) = hint_scope(syncs) {
        hint_skills(config, scope).await;
    }
}

/// The widest skills a plain `mise skills sync` would link into the project:
/// every active one where any directory takes those.
fn hint_scope(syncs: &[PlannedSync]) -> Option<SkillsScope> {
    [SkillsScope::Active, SkillsScope::Project]
        .into_iter()
        .find(|scope| syncs.iter().any(|sync| sync.scope == *scope))
}

/// Sync `target`, the one directory all of `sharing` write, reporting problems,
/// and say whether it worked. An install may sync twice, so each problem is
/// reported once.
async fn auto_sync_into(
    target: &SkillsTarget,
    sharing: &[&Plan],
    may_prune: bool,
    only: Option<&[PathBuf]>,
) -> bool {
    let dir = &target.dir;
    let result = async {
        let start = sync_start();
        let mut found: Vec<Skill> = vec![];
        let mut own: Vec<Skill> = vec![];
        let mut unread: Vec<PathBuf> = vec![];
        let mut unknown: Vec<UnknownSkills> = vec![];
        // the names of declared skills that are missing: as within one
        // project, no skill that comes later is what the config asked for
        let mut reserved: Vec<String> = vec![];
        // the skills left out by `only` are wanted all the same
        let mut prune = may_prune && only.is_none();
        let mut failed = vec![];
        for plan in sharing {
            match planned_skills(plan, only.is_some()).await {
                Ok(mut skills) => {
                    // Projects of a monorepo inherit the same skill, and one
                    // may override a global one.
                    let global = plan.sync.scope == SkillsScope::Global;
                    // what the projects before this one have comes first
                    let taken = found.iter().map(|skill| &skill.name).chain(&reserved);
                    for at in &mut skills.unknown {
                        at.outranked.extend(taken.clone().cloned());
                    }
                    unknown.append(&mut skills.unknown);
                    for skill in skills.found {
                        if builtin::is_builtin(&skill) {
                            if plan.settings.skills.builtin_sync {
                                own.push(skill);
                            }
                        } else if reserved.contains(&skill.name) {
                            debug!("skill {} is declared by another project", skill.name);
                        } else if !found.iter().any(|other| {
                            other.name == skill.name && (global || other.path == skill.path)
                        }) {
                            found.push(skill);
                        }
                    }
                    reserved.extend(
                        skills
                            .missing
                            .into_iter()
                            .filter(|missing| {
                                missing.from_config && plan.sync.target.takes(&missing.dirs)
                            })
                            .map(|missing| missing.name),
                    );
                    unread.append(&mut skills.unread);
                    prune &= plan.settings.skills.prune;
                }
                Err(err) => {
                    // nor is it known what it declares
                    prune = false;
                    unread.extend(tool_roots());
                    failed.push(err);
                }
            }
        }
        // mise's own skill comes after those of every project
        for skill in own {
            if !reserved.contains(&skill.name)
                && !found.iter().any(|other| other.name == skill.name)
            {
                found.push(skill);
            }
        }
        if let Some(err) = failed.pop() {
            if found.is_empty() {
                return Err(err);
            }
            warn_once!(
                "could not list every skill for {}: {err:#}",
                file::display_path(dir)
            );
        }
        if let Some(dirs) = only {
            // The first skill of a name is the one to link, so where that is not
            // among these, no later one takes its place.
            let mut first = BTreeMap::new();
            found.retain(|skill| {
                let settled = skill.local
                    && dirs
                        .iter()
                        .any(|dir| declared::is_same_skill(dir, &skill.path));
                *first.entry(skill.name.clone()).or_insert(settled) && settled
            });
        }
        let keeps = only.is_none() && !(unknown.is_empty() && unread.is_empty());
        if found.is_empty() && !prune && !keeps {
            return Ok(SyncReport::default());
        }
        // Each project can contribute a different pending alias to this
        // shared directory. Recheck them after acquiring the sync lock.
        let takes = |skill: &Skill| {
            skill.dirs.is_empty()
                || sharing.iter().any(|plan| {
                    let other = &plan.sync.target;
                    other.takes(&skill.dirs) && target.meets(other)
                })
        };
        sync_into(
            (dir, takes),
            &found,
            &unknown,
            &unread,
            &link_roots(),
            prune,
            start,
        )
    }
    .await;
    match result {
        Ok(report) => {
            for plan in sharing {
                if let Err(err) = plan.sync.target.link_alias() {
                    warn_once!("could not link .claude/skills: {err}");
                }
            }
            for name in &report.linked {
                info!("linked skill {name} into {}", file::display_path(dir));
            }
            for name in &report.pruned {
                info!("removed skill link {name} from {}", file::display_path(dir));
            }
            for (name, why) in &report.skipped {
                warn_once!("skipped skill {name}: {why}");
            }
            true
        }
        Err(err) => {
            warn_once!(
                "could not sync skills into {}: {err:#}",
                file::display_path(dir)
            );
            false
        }
    }
}

/// The skills `plan` has for its directory. Any other link is stale, unless it is
/// to one that is `unknown` or `unread`. With `again`, as an earlier sync of this
/// install listed them, what that warned of is not repeated.
async fn planned_skills(plan: &Plan, again: bool) -> Result<DeclaredSkills> {
    let _acting = plan.acts.then(|| ActingSettings::new(&plan.settings));
    let Plan { config, sync, .. } = plan;
    let PlannedSync { target, scope } = sync;
    let listed = async {
        crate::backend::load_tools().await?;
        let _acting = match plan.acts {
            true => Some(ActingConfig::new(config).await?),
            false => None,
        };
        if again {
            // Kept in the config, for the listing to take. Where it cannot be
            // resolved, that is reported there.
            let quiet = ResolveOptions::without_lockfile_warnings();
            let _ = config.get_toolset_with_opts(&quiet).await;
        }
        scoped_skills(config, *scope).await
    };
    let mut skills = match listed.await {
        Ok(skills) => skills,
        // Declared skills depend on no tool, and neither does mise's own, so
        // they are linked even when the tools' cannot be listed.
        Err(err) => {
            let mut known = declared::skills(config, *scope, Copies::Make)?;
            if *scope != SkillsScope::Project {
                known.append_builtin(builtin::skills());
            }
            if known.found.is_empty() {
                return Err(err);
            }
            warn_once!("could not list the skills of the tools: {err:#}");
            known.unread = tool_roots();
            known
        }
    };
    // Reported, not warned: this runs after every install, and a skill
    // that is missing on purpose must not nag on each one. `mise skills
    // ls` is where someone asks the question, and it warns.
    for missing in &skills.missing {
        debug!("{missing}");
    }
    skills.found = skills_for(target, skills.found);
    skills.unknown = unknown_for(target, skills.unknown);
    Ok(skills)
}

/// A tool may ship an agent skill that nothing links anywhere until
/// `mise skills sync` runs, and with `skills.auto_sync` off nothing ever
/// says so. Mention it once, and only when there is a skill to link.
async fn hint_skills(config: &Arc<Config>, scope: SkillsScope) {
    if !crate::hint::hint_would_display("skills") {
        return;
    }
    let skills = match scope {
        SkillsScope::Active => active_skills(config, Copies::Expect).await,
        _ => project_skills(config, Copies::Expect).await,
    };
    let Ok(skills) = skills else {
        return;
    };
    // mise's own skill is always there, so it is no news after an install
    if skills.found.iter().all(builtin::is_builtin) {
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
    let mut roots = tool_roots();
    roots.extend([declared::store_dir(), builtin::store_dir()]);
    roots
}

/// Those of [`link_roots`] that hold what the tools ship.
fn tool_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        crate::dirs::INSTALLS.to_path_buf(),
        crate::dirs::INSTALL_STORE.to_path_buf(),
    ];
    roots.extend(shared_roots());
    roots
}

/// The shared directories a tool may be linked to in. The system installs
/// directory is one even while it does not exist: a link into it outlives it.
pub(crate) fn shared_roots() -> Vec<PathBuf> {
    let mut roots = crate::env::shared_install_dirs();
    let system = crate::dirs::system_installs_dir(&Settings::get()).to_path_buf();
    if !roots.contains(&system) {
        roots.push(system);
    }
    roots
}

/// What [`sync_skills`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub linked: Vec<String>,
    pub unchanged: Vec<String>,
    pub pruned: Vec<String>,
    /// Skills not linked, with why.
    pub skipped: Vec<(String, String)>,
    /// The places of skills `[skills]` declares that hold something else, which
    /// was left alone. A link of a person's own to the same skill is not one.
    pub occupied: Vec<PathBuf>,
}

/// Whether `link` reads as `target` records. A person's link that leads there
/// by another way is theirs, so what the target resolves to does not count.
/// Windows may report a junction's target with a verbatim prefix, and a
/// junction is made with its `.` and `..` already applied, so there those
/// differences in spelling are ignored.
fn points_at(link: &Path, target: &str) -> bool {
    let recorded = Path::new(target);
    std::fs::read_link(link).is_ok_and(|actual| {
        dunce::simplified(&actual) == dunce::simplified(recorded)
            || cfg!(windows) && same_normalized(&actual, recorded)
    })
}

/// Whether the target of `link` is inside one of `roots`, as written or once
/// the symlinks on the way to either are followed: the same install directory
/// can be spelled more than one way, such as `/tmp` for `/private/tmp`.
fn leads_into(link: &Path, roots: &[PathBuf]) -> bool {
    if roots
        .iter()
        .any(|root| file::is_symlink_target_within(link, root).unwrap_or(false))
    {
        return true;
    }
    let Ok(target) = std::fs::read_link(link) else {
        return false;
    };
    if !target.is_absolute() {
        return false;
    }
    // Each directory above the target is compared, rather than where the
    // target ends up: a skill's directory may itself be a symlink to somewhere
    // outside the installs, and the link to it is still one into them.
    let roots: Vec<PathBuf> = roots.iter().map(|root| resolve_existing(root)).collect();
    target
        .ancestors()
        .any(|at| roots.contains(&resolve_existing(at)))
}

/// `path` with the symlinks in as much of it as exists followed. What is left,
/// such as an install directory not made yet, is kept as written.
fn resolve_existing(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|at| {
            let real = dunce::canonicalize(at).ok()?;
            Some(real.join(path.strip_prefix(at).ok()?))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// Whether two absolute paths are the same once any verbatim prefix is dropped
/// and their `.` and `..` are applied. A relative one, which would be read
/// from the working directory, matches nothing: mise writes no such link.
fn same_normalized(a: &Path, b: &Path) -> bool {
    matches!((normalized(a), normalized(b)), (Some(a), Some(b)) if a == b)
}

fn normalized(path: &Path) -> Option<PathBuf> {
    // `dunce` keeps the prefix of a path too long to do without it
    let plain = path.to_str().and_then(without_verbatim_prefix);
    let path = plain.as_deref().map_or(path, Path::new);
    if !path.is_absolute() {
        return None;
    }
    Some(path.absolutize().ok()?.into_owned())
}

/// A Windows verbatim path to a drive or a network share, as it is otherwise
/// written; `None` for any other.
fn without_verbatim_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}"));
    }
    (rest.as_bytes().get(1) == Some(&b':')).then(|| rest.to_string())
}

/// Keep other syncs from writing `dir` until the result is dropped. The lock is
/// on the directory itself or in it, which every sync of it shares whatever its
/// settings. Where that fails, it is a file in the state directory: not in the
/// cache, which can be cleared while a lock is held. Without either, as where
/// the state cannot be written, a sync runs all the same.
fn lock_syncs(dir: &Path) -> Option<Box<dyn std::any::Any>> {
    match lock_dir(dir) {
        Ok(lock) => return Some(Box::new(lock)),
        Err(err) => debug!("could not lock {}: {err}", file::display_path(dir)),
    }
    let path = crate::dirs::STATE
        .join("skill-locks")
        .join(crate::hash::hash_to_str(&resolved(dir, 0)));
    match LockFile::at(&path)
        .with_callback(|path| debug!("waiting for lock on {}", file::display_path(path)))
        .lock()
    {
        Ok(lock) => Some(Box::new(lock)),
        Err(err) => {
            debug!("could not lock {}: {err:#}", file::display_path(&path));
            None
        }
    }
}

/// When the last sync that pruned `dir` started: a name without a link there is
/// one it did not want. Kept in the state directory, as neither `dir` nor its
/// [`SYNC_STATE`] need be there once nothing is linked. While something is, that
/// has the time too: only a prune that leaves no link goes unseen by a sync with
/// another state directory, rather than leave a file behind for it.
fn prune_record(dir: &Path) -> PathBuf {
    crate::dirs::STATE
        .join("skill-prunes")
        .join(crate::hash::hash_to_str(&resolved(dir, 0)))
}

fn last_prune(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(prune_record(dir))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Record a prune of `dir`, unless one that started later is. It only settles
/// which of two syncs at once comes first, so a failure does not matter much.
fn record_prune(dir: &Path, start: u64) {
    // Held from the read to the write, so that no other time written in between is
    // lost. Not the lock of `dir`, which need not be there.
    let _lock = LockFile::at(&prune_record(dir).with_file_name("lock"))
        .lock()
        .inspect_err(|err| debug!("could not lock the prune times: {err:#}"));
    if last_prune(dir).is_some_and(|at| is_later(at, start)) {
        return;
    }
    let path = prune_record(dir);
    let written = file::create_dir_all(path.parent().unwrap_or(&path))
        .and_then(|()| file::write_atomic_unsynced(&path, start.to_string()));
    if let Err(err) = written {
        debug!("could not write {}: {err:#}", file::display_path(&path));
    }
}

/// Whether `at`, the start of another sync, is after `start`. Of two that started
/// at once, either may count as the first: the one that writes last then has all
/// of its say. A time still to come is from a clock that was wrong, and says
/// nothing.
fn is_later(at: u64, start: u64) -> bool {
    at > start && at <= sync_start()
}

#[cfg(not(windows))]
fn lock_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    let handle = std::fs::File::open(dir)?;
    match handle.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            debug!("waiting for lock on {}", file::display_path(dir));
            handle.lock()?;
        }
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    Ok(handle)
}

/// Windows locks no directory, so this holds a file in it that no one else can
/// open, and that Windows removes when the handle goes, even with the process.
#[cfg(windows)]
fn lock_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let path = dir.join(SYNC_LOCK);
    let mut denied = 0;
    loop {
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(&path);
        match opened {
            Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {}
            // also what a file that is just being removed gives
            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) && denied < 50 => {
                denied += 1;
            }
            opened => return opened,
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Link each skill into `dir` under its name. Only links mise made, which
/// it records in [`SYNC_STATE`] beside them and which point into one of
/// `roots` (see [`link_roots`]), are ever
/// replaced or, with `prune`, removed; anything else at a skill's name is
/// left alone. A link mise made to what may be one of `unknown` is kept, and
/// gives way only to a skill that [outranks](UnknownSkills::outranked) it. One
/// into a directory in `unread`, whose skills are not known, is kept too, and
/// gives way only to a skill `[skills]` declares, which comes before any tool's.
///
/// One sync at a time writes `dir`: two that each read the record before the
/// other wrote it would leave a link no record holds. Syncs that overlap leave
/// what they would one after another, in the order they [started](sync_start) to
/// list their skills, whichever writes first: one that started after `start`
/// knew more, so a link it wanted is neither replaced nor removed, and with
/// pruning on, one it did not want is not made.
pub fn sync_skills(
    target: &SkillsTarget,
    skills: &[Skill],
    unknown: &[UnknownSkills],
    unread: &[PathBuf],
    roots: &[PathBuf],
    prune: bool,
    start: u64,
) -> Result<SyncReport> {
    let takes = |skill: &Skill| target.alias.is_none() || target.takes(&skill.dirs);
    sync_into(
        (&target.dir, takes),
        skills,
        unknown,
        unread,
        roots,
        prune,
        start,
    )
}

fn sync_into(
    (dir, takes): (&Path, impl Fn(&Skill) -> bool),
    skills: &[Skill],
    unknown: &[UnknownSkills],
    unread: &[PathBuf],
    roots: &[PathBuf],
    prune: bool,
    start: u64,
) -> Result<SyncReport> {
    if prune {
        // Before looking for `dir`: a sync that makes it after that reads this,
        // and what one made before is pruned below.
        record_prune(dir, start);
    }
    if !skills.is_empty() {
        file::create_dir_all(dir)?;
    } else if !dir.is_dir() {
        // no link to remove either, and nothing that every sync could lock
        return Ok(SyncReport::default());
    }
    let _lock = lock_syncs(dir);
    let mut report = SyncReport::default();
    let recorded = read_sync_state(dir)?;
    let before = &recorded.links;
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
    // pointing exactly where mise pointed it, and that is inside installs or
    // recorded as made for a local skill.
    let ours = |name: &str, link: &Path| {
        before.get(name).is_some_and(|target| {
            file::is_symlink_or_junction(link)
                && points_at(link, target)
                && (recorded.local.contains(name) || leads_into(link, roots))
        })
    };
    // wanted or pruned by a sync that started after this one
    let newer = |name: &str| {
        before.contains_key(name)
            && recorded
                .wanted
                .get(name)
                .is_some_and(|at| is_later(*at, start))
    };
    let pruned_since = |at: Option<u64>| at.is_some_and(|at| is_later(at, start));
    let pruned = pruned_since(last_prune(dir)) || pruned_since(recorded.pruned_at);
    let is_unknown = |name: &str| {
        before
            .get(name)
            .is_some_and(|target| unknown.iter().any(|at| at.may_hold(name, target)))
    };
    let is_unread = |link: &Path| !unread.is_empty() && leads_into(link, unread);
    // The record is written before a link is made and after one is
    // removed, so a sync cut short never leaves a link mise made that it
    // would not recognise as its own next time.
    let mut current = recorded.clone();
    let persist = |state: &SyncState| {
        let SyncState { links, .. } = state;
        let mut state = state.clone();
        state.local.retain(|name| links.contains_key(name));
        state.wanted.retain(|name, _| links.contains_key(name));
        write_sync_state(dir, &state)
    };
    // Whether a link stays or is replaced below, one that started earlier is to
    // leave the outcome alone.
    for name in before.keys() {
        let link = dir.join(name);
        if (wanted.contains_key(name.as_str()) || is_unknown(name) || is_unread(&link))
            && ours(name, &link)
            && !newer(name)
        {
            current.wanted.insert(name.clone(), start);
        }
    }
    if prune && !pruned_since(recorded.pruned_at) {
        current.pruned_at = Some(start);
    }
    for (name, skill) in &wanted {
        // The Claude link may have changed while we waited for the sync
        // lock. Keep the name wanted so pruning cannot delete it either.
        if !takes(skill) {
            report.skipped.push((
                name.to_string(),
                "skill destination changed during sync; retry sync".into(),
            ));
            continue;
        }
        let link = dir.join(name);
        // A `path:` source that already is what is at its name here, such as
        // one kept in `.agents/skills` and linked into other directories, has
        // nothing to link. Replacing a link there would point it at itself.
        if skill.local && is_in_place(&link, &skill.path) {
            continue;
        }
        if ours(name, &link) && is_unknown(name) {
            report.skipped.push((
                name.to_string(),
                format!(
                    "keeping the link to {}, which `[skills]` declares and is not available now",
                    before[*name]
                ),
            ));
            continue;
        }
        // Already right, and mise's: a link a person made to the same place
        // is still theirs and is not adopted.
        let right = || {
            if skill.local {
                // as written: the record has to keep matching the link
                points_at(&link, &skill.path.display().to_string())
            } else {
                file::is_symlink_to(&link, &skill.path)
            }
        };
        if ours(name, &link) && (right() || newer(name)) {
            report.unchanged.push(name.to_string());
            continue;
        }
        if !before.contains_key(*name) && pruned {
            debug!("skill {name} is not wanted by a sync that started later and pruned");
            continue;
        }
        if ours(name, &link) && !skill.is_declared() && is_unread(&link) {
            report.skipped.push((
                name.to_string(),
                format!(
                    "keeping the link to {}: the skills of the tool it leads into could not be read",
                    before[*name]
                ),
            ));
            continue;
        }
        if link.exists() || file::is_symlink_or_junction(&link) {
            if !ours(name, &link) {
                // A link into mise's installs may well be one mise made and
                // has no record of, so say how to hand it back.
                let why = if file::is_symlink_or_junction(&link) && leads_into(&link, roots) {
                    format!(
                        "{} links into mise's installs, but {SYNC_STATE} does not record it as a link mise made; remove it to let mise link it again",
                        link.display()
                    )
                } else {
                    format!("{} exists and is not a link mise made", link.display())
                };
                report.skipped.push((name.to_string(), why));
                if skill.is_declared()
                    && !same_file::is_same_file(&link, &skill.path).unwrap_or(false)
                {
                    report.occupied.push(link);
                }
                continue;
            }
            file::remove_all(&link)?;
        }
        current
            .links
            .insert(name.to_string(), skill.path.display().to_string());
        if skill.local {
            current.local.insert(name.to_string());
        } else {
            current.local.remove(*name);
        }
        current.wanted.insert(name.to_string(), start);
        persist(&current)?;
        file::make_symlink(&skill.path, &link)?;
        report.linked.push(name.to_string());
    }
    if prune && dir.is_dir() {
        for entry in file::ls(dir)? {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !wanted.contains_key(name)
                && ours(name, &entry)
                && !is_unknown(name)
                && !is_unread(&entry)
                && !newer(name)
            {
                file::remove_all(&entry)?;
                current.links.remove(name);
                persist(&current)?;
                report.pruned.push(name.to_string());
            }
        }
    }
    // A link stays recorded as long as it reads as mise made it, whether or
    // not this run recognised it: one run that sees the installs somewhere
    // else must not make mise forget its links. An unchanged one keeps the
    // target it was made with, however the source is spelled now.
    let links = current.links.len();
    current.links.retain(|name, target| {
        let link = dir.join(name);
        report.linked.contains(name)
            || file::is_symlink_or_junction(&link) && points_at(&link, target)
    });
    if current.links.len() != links {
        persist(&current)?;
    } else if current != recorded
        && let Err(err) = persist(&current)
    {
        // every link is as it should be, so a directory that cannot be written
        // is no reason to fail
        debug!("could not record the sync of the skill links: {err:#}");
    }
    if dir.is_dir()
        && let Err(err) =
            exclude::exclude_links(dir, current.links.keys().map(String::as_str), SYNC_STATE)
    {
        warn!("could not keep the skill links out of git: {err:#}");
    }
    Ok(report)
}

/// Whether `path` names the entry `link`, however its directory is spelled.
fn is_slot(path: &Path, link: &Path) -> bool {
    path.file_name() == link.file_name()
        && path
            .parent()
            .zip(link.parent())
            .is_some_and(|(a, b)| same_dir(a, b))
}

/// Whether the skill at `source` is itself what `link` names.
fn is_in_place(link: &Path, source: &Path) -> bool {
    is_slot(source, link)
        || !file::is_symlink_or_junction(link)
            && same_file::is_same_file(link, source).unwrap_or(false)
}

/// What keeps a `path:` source from being used, found on the way to it.
#[derive(Debug, PartialEq, Eq)]
enum Obstacle {
    /// A link mise made, in whichever directory it is. A sync moves and prunes
    /// those, from wherever it runs, and a source resting on one could be left
    /// dangling or leading to itself.
    MiseLink(PathBuf),
    /// More links than are followed, so what lies beyond them is unknown.
    TooManyLinks,
}

/// The first [`Obstacle`] that looking `path` up meets.
fn source_obstacle(path: &Path) -> Option<Obstacle> {
    obstacle_after(path, 0)
}

fn obstacle_after(path: &Path, links: u8) -> Option<Obstacle> {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut at = PathBuf::new();
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        if part == Component::ParentDir {
            at.pop();
            continue;
        }
        at.push(part);
        if let Ok(target) = std::fs::read_link(&at) {
            if is_recorded(&at) {
                return Some(Obstacle::MiseLink(at));
            }
            if links >= MAX_LINKS {
                return Some(Obstacle::TooManyLinks);
            }
            at.pop();
            return obstacle_after(&at.join(target).join(parts.as_path()), links + 1);
        }
    }
    None
}

/// The links in `dir` that an earlier sync made for skills of `unusable`, which
/// cannot be linked now. A sync leaves them, so agents go on using the skills as
/// they were, until one prunes: those a prune would keep, as they are of `found`,
/// `unknown` or `unread`, are not among these.
pub fn left_links(
    dir: &Path,
    unusable: &[UnknownSkills],
    found: &[Skill],
    unknown: &[UnknownSkills],
    unread: &[PathBuf],
) -> Vec<PathBuf> {
    let Ok(state) = read_sync_state(dir) else {
        return vec![];
    };
    let is_unusable = |name: &str, target: &str| {
        unusable.iter().any(|at| match &at.name {
            // whatever the entry named before
            Some(own) => own == name,
            None => at.may_hold(name, target),
        })
    };
    state
        .links
        .iter()
        .filter(|(name, target)| {
            is_unusable(name, target)
                && !found.iter().any(|skill| skill.name == **name)
                && !unknown.iter().any(|at| at.may_hold(name, target))
        })
        .map(|(name, target)| (dir.join(name), target))
        .filter(|(link, target)| {
            // one that leads nowhere is of no use to an agent
            link.exists()
                && file::is_symlink_or_junction(link)
                && points_at(link, target)
                && (unread.is_empty() || !leads_into(link, unread))
        })
        .map(|(link, _)| link)
        .collect()
}

/// Whether the state beside `link` records it as one mise made. A state that
/// cannot be read records nothing here; syncing that directory reports it.
fn is_recorded(link: &Path) -> bool {
    let (Some(dir), Some(name)) = (link.parent(), link.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    read_sync_state(dir).is_ok_and(|state| {
        state
            .links
            .get(name)
            .is_some_and(|target| points_at(link, target))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_skills(
        dir: &Path,
        skills: &[Skill],
        roots: &[PathBuf],
        prune: bool,
    ) -> Result<SyncReport> {
        sync_with_unknown(dir, skills, &[], roots, prune)
    }

    fn sync_with_unknown(
        dir: &Path,
        skills: &[Skill],
        unknown: &[UnknownSkills],
        roots: &[PathBuf],
        prune: bool,
    ) -> Result<SyncReport> {
        super::sync_skills(
            &SkillsTarget::at(dir.to_owned()),
            skills,
            unknown,
            &[],
            roots,
            prune,
            sync_start(),
        )
    }

    #[test]
    fn a_claude_only_skill_requires_the_alias_at_write_time() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".agents/skills");
        let claude = home.path().join(".claude/skills");
        std::fs::create_dir_all(&agents).unwrap();
        let target = default_target(home.path(), SkillsScope::Global);
        target.prepare_alias();
        let skill = Skill {
            name: "review".into(),
            tool: "path:review".into(),
            version: "local".into(),
            path: home.path().join("review"),
            local: true,
            dirs: vec![claude.clone()],
            excluded: vec![],
        };
        let selected = skills_for(&target, vec![skill]);
        assert_eq!(selected.len(), 1);
        file::remove_symlink_or_junction(&claude).unwrap();
        std::fs::create_dir(&claude).unwrap();
        let report =
            super::sync_skills(&target, &selected, &[], &[], &[], true, sync_start()).unwrap();
        assert_eq!(report.skipped.len(), 1);
        assert!(agents.join("review").symlink_metadata().is_err());
    }

    #[test]
    fn a_left_link_is_one_that_a_prune_removes() {
        let dir = tempfile::tempdir().unwrap();
        let skills = dir.path().join("node_modules/kit/skills");
        let target = dir.path().join("target");
        let skill = |name: &str| Skill {
            name: name.into(),
            tool: "node_modules:kit".into(),
            version: "1".into(),
            path: skills.join(name),
            local: true,
            dirs: vec![],
            excluded: vec![],
        };
        for name in ["a", "b"] {
            std::fs::create_dir_all(skills.join(name)).unwrap();
        }
        sync_skills(&target, &[skill("a"), skill("b")], &[], false).unwrap();
        let entry = |path: PathBuf, name: Option<&str>| UnknownSkills {
            path,
            copied: false,
            name: name.map(String::from),
            dirs: vec![],
            outranked: Default::default(),
        };
        let one = [entry(skills.join("a"), Some("a"))];
        let group = [entry(skills.clone(), None)];
        let both = [target.join("a"), target.join("b")];

        assert_eq!(left_links(&target, &one, &[], &[], &[]), both[..1]);
        // each skill of a group has a link of its own name
        assert_eq!(left_links(&target, &group, &[], &[], &[]), both);
        // another entry or a tool has the name now
        assert_eq!(
            left_links(&target, &group, &[skill("a")], &[], &[]),
            both[1..]
        );
        // a prune keeps what may still be there
        let none: [PathBuf; 0] = [];
        assert_eq!(left_links(&target, &group, &[], &group, &[]), none);
        let unread = [dir.path().join("node_modules")];
        assert_eq!(left_links(&target, &group, &[], &[], &unread), none);
        assert_eq!(left_links(&target, &[], &[], &[], &[]), none);

        // a link that somebody changed is not mise's
        file::remove_all(target.join("a")).unwrap();
        file::make_symlink(&skills.join("b"), &target.join("a")).unwrap();
        assert_eq!(left_links(&target, &one, &[], &[], &[]), none);
    }

    /// The names mise has a link of in `dir`.
    fn links_in(dir: &Path) -> Vec<String> {
        read_sync_state(dir).unwrap().links.into_keys().collect()
    }

    #[test]
    fn a_link_to_a_skill_that_may_be_there_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let shipped = installs.join("tool/1/skills/web");
        let unknown = dir.path().join("node_modules/kit/skills");
        for p in [&shipped, &unknown.join("web"), &unknown.join("gone")] {
            std::fs::create_dir_all(p).unwrap();
        }
        let skill = |name: &str, path: &Path, local: bool| Skill {
            name: name.into(),
            tool: "tool".into(),
            version: "1".into(),
            path: path.to_path_buf(),
            local,
            dirs: vec![],
            excluded: vec![],
        };
        let target = dir.path().join("skills");
        let roots = [installs];
        let packaged = ["web", "gone"].map(|name| skill(name, &unknown.join(name), true));
        sync_skills(&target, &packaged, &roots, false).unwrap();
        std::fs::remove_dir_all(dir.path().join("node_modules")).unwrap();

        let tools = [skill("web", &shipped, false)];
        let held = |outranked: &[&str]| UnknownSkills {
            path: unknown.clone(),
            copied: false,
            name: None,
            dirs: vec![],
            outranked: outranked.iter().map(|name| name.to_string()).collect(),
        };
        let report = sync_with_unknown(&target, &tools, &[held(&[])], &roots, true).unwrap();
        assert_eq!(report.skipped.len(), 1);
        assert!(report.linked.is_empty() && report.pruned.is_empty());
        assert!(points_at(
            &target.join("web"),
            &unknown.join("web").display().to_string()
        ));

        // another skill `[skills]` declares has the name only if it comes first,
        // and once nothing may be there any more, so has a tool's
        let own = dir.path().join("own/web");
        std::fs::create_dir_all(&own).unwrap();
        let declared = [skill("web", &own, true)];
        let report = sync_with_unknown(&target, &declared, &[held(&[])], &roots, true).unwrap();
        assert_eq!(report.skipped.len(), 1);
        let report =
            sync_with_unknown(&target, &declared, &[held(&["web"])], &roots, true).unwrap();
        assert_eq!(report.linked, ["web"]);
        assert!(report.pruned.is_empty());
        let report = sync_skills(&target, &tools, &roots, true).unwrap();
        assert_eq!(report.linked, ["web"]);
        assert_eq!(report.pruned, ["gone"]);
    }

    #[test]
    fn a_link_into_a_tool_that_cannot_be_read_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let skill = |name: &str, path: PathBuf, local: bool| {
            std::fs::create_dir_all(&path).unwrap();
            Skill {
                name: name.into(),
                tool: "tool".into(),
                version: "1".into(),
                path,
                local,
                dirs: vec![],
                excluded: vec![],
            }
        };
        let target = dir.path().join("skills");
        let roots = [installs.clone()];
        let mut linked = ["a", "b", "c"]
            .map(|name| skill(name, installs.join("broken/1").join(name), false))
            .to_vec();
        linked.push(skill("gone", installs.join("sound/1/gone"), false));
        sync_skills(&target, &linked, &roots, true).unwrap();

        let other = skill("a", installs.join("sound/1/a"), false);
        let declared = skill("b", dir.path().join("own/b"), true);
        let skills = [other.clone(), declared];
        let unread = [installs.join("broken")];
        let report = super::sync_skills(
            &SkillsTarget::at(target.clone()),
            &skills,
            &[],
            &unread,
            &roots,
            true,
            sync_start(),
        )
        .unwrap();
        assert_eq!(report.linked, ["b"]);
        assert_eq!(report.pruned, ["gone"]);
        assert_eq!(report.skipped.len(), 1);
        assert!(file::is_symlink_to(&target.join("a"), &linked[0].path));
        assert!(file::is_symlink_to(&target.join("c"), &linked[2].path));

        // readable again, and it ships none of them
        let report = sync_skills(&target, &skills, &roots, true).unwrap();
        assert_eq!(report.linked, ["a"]);
        assert_eq!(report.pruned, ["c"]);
        assert!(file::is_symlink_to(&target.join("a"), &other.path));
    }

    #[test]
    fn only_what_an_unavailable_entry_would_link_may_be_there() {
        let at = |name: Option<&str>| UnknownSkills {
            path: PathBuf::from("/p/node_modules/kit"),
            copied: false,
            name: name.map(str::to_string),
            dirs: vec![],
            outranked: BTreeSet::new(),
        };
        let several = at(None);
        assert!(several.may_hold("web", "/p/node_modules/kit/web"));
        assert!(!several.may_hold("web", "/p/node_modules/kit/skills/web"));
        assert!(!several.may_hold("other", "/p/node_modules/kit/web"));
        let one = at(Some("web"));
        assert!(one.may_hold("web", "/p/node_modules/kit"));
        assert!(!one.may_hold("other", "/p/node_modules/kit"));
        assert!(!one.may_hold("web", "/p/node_modules/kit/web"));
        // a copy is in a directory of its own there
        let copied = |at: UnknownSkills| UnknownSkills { copied: true, ..at };
        let several = copied(several);
        assert!(several.may_hold("web", "/p/node_modules/kit/web/1f/web"));
        assert!(!several.may_hold("web", "/p/node_modules/kit/web"));
        assert!(!several.may_hold("web", "/p/node_modules/kit/1f/web"));
        assert!(!several.may_hold("other", "/p/node_modules/kit/web/1f/web"));
        let one = copied(one);
        assert!(one.may_hold("web", "/p/node_modules/kit/1f/web"));
        assert!(!one.may_hold("web", "/p/node_modules/kit"));
        assert!(!one.may_hold("web", "/p/node_modules/kit/1f/other"));
    }

    #[test]
    fn a_missing_declared_skill_keeps_its_name() {
        let skill = |name: &str| Skill {
            name: name.into(),
            tool: "tool".into(),
            version: "1".into(),
            path: PathBuf::from(name),
            local: false,
            excluded: vec![],
            dirs: vec![],
        };
        let mut skills = DeclaredSkills {
            found: vec![],
            missing: vec![MissingSkill {
                name: "web".into(),
                tool: "github:o/r".into(),
                version: "main".into(),
                why: "not fetched".into(),
                from_config: true,
                dirs: vec![],
            }],
            unread: vec![],
            unknown: vec![],
            unusable: vec![],
        };
        skills.append(DeclaredSkills {
            found: vec![skill("web"), skill("other")],
            missing: vec![],
            unread: vec![],
            unknown: vec![],
            unusable: vec![],
        });
        assert_eq!(skills.found, vec![skill("other")]);
    }

    #[test]
    fn syncs_that_overlap_end_as_if_run_in_the_order_they_started() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let target = dir.path().join("project/skills");
        let roots = std::slice::from_ref(&installs);
        let skill = |name: &str, version: &str| {
            let path = installs.join(version).join(name);
            std::fs::create_dir_all(&path).unwrap();
            Skill {
                name: name.into(),
                tool: "tool".into(),
                version: version.into(),
                path,
                local: false,
                dirs: vec![],
                excluded: vec![],
            }
        };
        let sync = |skills: &[Skill], start: u64| {
            super::sync_skills(
                &SkillsTarget::at(target.clone()),
                skills,
                &[],
                &[],
                roots,
                true,
                start,
            )
            .unwrap()
        };
        let older = [skill("a", "1"), skill("old", "1"), skill("both", "1")];
        let newer = [skill("a", "2"), skill("new", "2"), skill("both", "1")];
        let is_newer = || {
            for skill in &newer {
                assert!(file::is_symlink_to(&target.join(&skill.name), &skill.path));
            }
            assert!(!target.join("old").is_symlink());
        };
        let now = sync_start();

        // the one that started first writes first
        sync(&older, now - 20);
        let report = sync(&newer, now - 10);
        assert_eq!(report.pruned, ["old"]);
        is_newer();
        // and last: it neither makes what was pruned nor takes anything back
        let report = sync(&older, now - 20);
        assert_eq!((report.linked, report.pruned), (vec![], vec![]));
        is_newer();
        // one that starts later still does both
        let report = sync(&older, now - 5);
        assert_eq!(report.linked, ["a", "old"]);
        assert_eq!(report.pruned, ["new"]);

        // one that starts later and does not want what is not there yet
        sync(&older[..1], now - 3);
        let report = sync(&newer, now - 4);
        assert_eq!((report.linked, report.pruned), (vec![], vec![]));
        assert_eq!(links_in(&target), ["a"]);
        // nor for a sync with another state directory, which has the record there
        std::fs::remove_file(prune_record(&target)).unwrap();
        let report = sync(&newer, now - 4);
        assert_eq!((report.linked, report.pruned), (vec![], vec![]));
        // nor when it leaves no link, and no record beside them
        sync(&[], now - 3);
        assert!(!target.join(SYNC_STATE).exists());
        assert_eq!(sync(&newer, now - 4).linked, Vec::<String>::new());
        // or finds no directory at all
        std::fs::remove_dir_all(&target).unwrap();
        sync(&[], now - 3);
        assert!(!target.exists());
        assert_eq!(sync(&newer, now - 4).linked, Vec::<String>::new());
        // of two that start at once, the one that writes last has all of its say
        sync(&older, now - 2);
        sync(&newer, now - 2);
        is_newer();

        // a time still to come, as after a clock was set back, holds nothing up
        let mut state = read_sync_state(&target).unwrap();
        let ahead = now + 60 * 60 * 1_000_000;
        std::fs::write(prune_record(&target), ahead.to_string()).unwrap();
        for at in state.wanted.values_mut() {
            *at = ahead;
        }
        write_sync_state(&target, &state).unwrap();
        sync(&older, sync_start());
        assert_eq!(links_in(&target), ["a", "both", "old"]);
        sync(&newer, sync_start());
        is_newer();
    }

    #[test]
    fn the_latest_of_several_prunes_at_once_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let now = sync_start();
        for round in 0..20 {
            let target = dir.path().join(round.to_string());
            let ready = std::sync::Barrier::new(8);
            std::thread::scope(|threads| {
                for age in 0..8 {
                    let (target, ready) = (&target, &ready);
                    threads.spawn(move || {
                        ready.wait();
                        record_prune(target, now - age);
                    });
                }
            });
            assert_eq!(last_prune(&target), Some(now));
        }
    }

    #[test]
    fn a_link_kept_by_a_sync_that_started_later_stays() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let target = dir.path().join("project/skills");
        let roots = std::slice::from_ref(&installs);
        let skill = |name: &str, version: &str| {
            let path = installs.join(version).join(name);
            std::fs::create_dir_all(&path).unwrap();
            Skill {
                name: name.into(),
                tool: "tool".into(),
                version: version.into(),
                path,
                local: false,
                dirs: vec![],
                excluded: vec![],
            }
        };
        let linked = [
            skill("unread", "1"),
            skill("unlisted", "1"),
            skill("gone", "2"),
        ];
        let now = sync_start();
        super::sync_skills(
            &SkillsTarget::at(target.clone()),
            &linked,
            &[],
            &[],
            roots,
            true,
            now - 30,
        )
        .unwrap();
        // It cannot tell what install 1 ships, nor what is at `gone`.
        let unknown = [UnknownSkills {
            path: linked[2].path.clone(),
            copied: false,
            name: Some("gone".into()),
            dirs: vec![],
            outranked: Default::default(),
        }];
        let wanted = [skill("unread", "3")];
        let unread = [installs.join("1")];
        super::sync_skills(
            &SkillsTarget::at(target.clone()),
            &wanted,
            &unknown,
            &unread,
            roots,
            true,
            now - 10,
        )
        .unwrap();
        // One that started before it neither replaces nor prunes what it kept.
        let older = [skill("unread", "0")];
        let report = super::sync_skills(
            &SkillsTarget::at(target.clone()),
            &older,
            &[],
            &[],
            roots,
            true,
            now - 20,
        )
        .unwrap();
        assert_eq!((report.linked, report.pruned), (vec![], vec![]));
        for skill in &linked {
            assert!(file::is_symlink_to(&target.join(&skill.name), &skill.path));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_itself_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock_syncs(dir.path()).unwrap();
        let other = std::fs::File::open(dir.path()).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        other.try_lock().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_lock_is_in_the_directory_while_it_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SYNC_LOCK);
        let lock = lock_syncs(dir.path()).unwrap();
        assert!(std::fs::File::open(&path).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn a_sync_with_nothing_to_link_makes_no_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("skills");
        let report = sync_skills(&target, &[], &[], true).unwrap();
        assert_eq!(report, SyncReport::default());
        assert!(!target.exists());
    }

    #[test]
    fn syncs_at_the_same_time_record_every_link() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        for round in 0..5 {
            let target = dir.path().join(format!("project{round}/skills"));
            std::thread::scope(|scope| {
                for n in 0..4 {
                    let (target, installs) = (&target, &installs);
                    scope.spawn(move || {
                        let name = format!("s{n}");
                        let path = installs.join(&name);
                        std::fs::create_dir_all(&path).unwrap();
                        let skill = Skill {
                            name,
                            tool: "tool".into(),
                            version: "1".into(),
                            path,
                            local: false,
                            dirs: vec![],
                            excluded: vec![],
                        };
                        sync_skills(target, &[skill], std::slice::from_ref(installs), false)
                            .unwrap();
                    });
                }
            });
            let recorded = read_sync_state(&target).unwrap().links;
            assert_eq!(
                recorded.keys().collect::<Vec<_>>(),
                ["s0", "s1", "s2", "s3"]
            );
        }
    }

    #[test]
    fn a_name_left_out_of_a_directory_is_not_taken_by_another() {
        let skill = |name: &str, tool: &str, dirs: &[&str]| Skill {
            name: name.into(),
            tool: tool.into(),
            version: "1".into(),
            path: PathBuf::from(tool),
            local: false,
            dirs: dirs.iter().map(PathBuf::from).collect(),
            excluded: vec![],
        };
        let skills = vec![
            skill("web", "declared", &["claude"]),
            skill("web", "tool", &[]),
            skill("other", "tool", &[]),
        ];
        let tools = |dir: &str| {
            skills_for(&SkillsTarget::at(PathBuf::from(dir)), skills.clone())
                .into_iter()
                .map(|s| (s.name, s.tool))
                .collect::<Vec<_>>()
        };
        let pair = |name: &str, tool: &str| (name.to_string(), tool.to_string());
        assert_eq!(tools("agents"), [pair("other", "tool")]);
        assert_eq!(
            tools("claude"),
            [
                pair("web", "declared"),
                pair("web", "tool"),
                pair("other", "tool")
            ]
        );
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
            local: false,
            dirs: vec![],
            excluded: vec![],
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
        assert!(
            report.occupied.is_empty(),
            "`[skills]` declares none of them"
        );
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

    #[test]
    fn the_hint_covers_a_shared_directory_listed_later() {
        let sync = |scope| PlannedSync {
            target: SkillsTarget::at(PathBuf::from("skills")),
            scope,
        };
        let scope = |scopes: &[SkillsScope]| {
            hint_scope(&scopes.iter().copied().map(sync).collect::<Vec<_>>())
        };
        use SkillsScope::{Active, Global, Project};
        assert!(scope(&[Project, Active]) == Some(Active));
        assert!(scope(&[Project, Global]) == Some(Project));
        assert!(scope(&[Global]).is_none());
    }

    #[test]
    fn a_directory_is_the_same_before_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a")).unwrap();
        assert!(same_dir(&root.join("a/../shared"), &root.join("shared")));
        assert!(!same_dir(&root.join("a/shared"), &root.join("shared")));
        // a relative path that climbs starts from the current directory
        let cwd = std::env::current_dir().unwrap();
        assert!(!same_dir(Path::new("../src"), &cwd.join("src")));
        assert!(same_dir(Path::new("src"), &cwd.join("src")));
        // through a link to a parent, and a link to the directory itself
        file::make_symlink(root, &root.join("alias")).unwrap();
        assert!(same_dir(&root.join("alias/shared"), &root.join("shared")));
        #[cfg(unix)]
        {
            file::make_symlink(Path::new("shared"), &root.join("dangling")).unwrap();
            assert!(same_dir(&root.join("dangling"), &root.join("shared")));
        }
    }

    #[test]
    fn a_source_through_a_link_mise_made_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        // The lookup follows every link on the way, so a temporary directory
        // reached through one (macOS's /var is /private/var) would come back
        // spelled differently from the paths built here.
        let dir = dunce::canonicalize(tmp.path()).unwrap();
        let roots = [dir.join("installs")];
        let fetched = roots[0].join("web");
        std::fs::create_dir_all(fetched.join("sub")).unwrap();
        let target = dir.join("skills");
        let skill = Skill {
            name: "web".into(),
            tool: "tool".into(),
            version: "1".into(),
            path: fetched.clone(),
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        sync_skills(&target, &[skill], &roots, false).unwrap();
        let web = target.join("web");
        assert_eq!(source_obstacle(&web), Some(Obstacle::MiseLink(web.clone())));
        assert_eq!(
            source_obstacle(&web.join("sub")),
            Some(Obstacle::MiseLink(web.clone()))
        );
        // by way of a link that is not mise's
        let alias = dir.join("alias");
        file::make_symlink(&web.join("sub"), &alias).unwrap();
        assert!(matches!(
            source_obstacle(&alias),
            Some(Obstacle::MiseLink(link)) if same_dir(&link, &web)
        ));
        // the directory itself, and a link a person made, are theirs to name
        assert_eq!(source_obstacle(&fetched.join("sub")), None);
        let own = target.join("own");
        file::make_symlink(&fetched, &own).unwrap();
        assert_eq!(source_obstacle(&own), None);
        // a chain too long to see to its end is not taken on trust
        let mut chain = web.clone();
        for n in 0..=MAX_LINKS {
            let next = dir.join(format!("chain{n}"));
            file::make_symlink(&chain, &next).unwrap();
            chain = next;
        }
        assert_eq!(source_obstacle(&chain), Some(Obstacle::TooManyLinks));
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_keeps_the_path_it_was_given() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("real/web")).unwrap();
        file::make_symlink(&root.join("real"), &root.join("via")).unwrap();
        // through another junction, in another case than on disk
        let target = root.join("via/WEB");
        file::make_symlink(&target, &root.join("own")).unwrap();
        assert!(points_at(&root.join("own"), &target.display().to_string()));
        assert!(!points_at(
            &root.join("own"),
            &root.join("real/web").display().to_string()
        ));
    }

    #[test]
    fn verbatim_prefixes_are_dropped() {
        let plain = |path| without_verbatim_prefix(path);
        assert_eq!(
            plain(r"\\?\C:\skills\web").as_deref(),
            Some(r"C:\skills\web")
        );
        assert_eq!(
            plain(r"\\?\UNC\host\share\web").as_deref(),
            Some(r"\\host\share\web")
        );
        assert_eq!(plain(r"\\?\Volume{1}\web"), None);
        assert_eq!(plain(r"C:\skills\web"), None);
    }

    #[test]
    fn only_absolute_paths_match_once_normalized() {
        let cwd = std::env::current_dir().unwrap();
        let skill = cwd.join("skill");
        assert!(same_normalized(&cwd.join("other/../skill"), &skill));
        assert!(!same_normalized(Path::new("skill"), &skill));
        assert!(!same_normalized(Path::new("skill"), Path::new("skill")));
    }

    #[cfg(unix)]
    #[test]
    fn a_persons_alias_of_an_installed_skill_is_theirs() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let installed = installs.join("tool/1/skill");
        std::fs::create_dir_all(&installed).unwrap();
        // another way to the same directory, itself inside the installs
        let latest = installs.join("tool/latest");
        file::make_symlink(Path::new("1"), &latest).unwrap();
        let roots = [installs];
        let skill = Skill {
            name: "t".into(),
            tool: "tool".into(),
            version: "1".into(),
            path: installed.clone(),
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        let target = dir.path().join("skills");
        sync_skills(&target, &[skill], &roots, false).unwrap();
        file::remove_all(target.join("t")).unwrap();
        file::make_symlink(&latest.join("skill"), &target.join("t")).unwrap();
        let report = sync_skills(&target, &[], &roots, true).unwrap();
        assert_eq!(report.pruned, Vec::<String>::new());
        assert!(file::is_symlink_to(&target.join("t"), &installed));
    }

    #[test]
    fn a_local_skill_is_linked_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().join("installs")];
        let agents = dir.path().join("project/.agents/skills");
        let source = agents.join("kept");
        let moved = dir.path().join("project/skills/moved");
        for p in [&source, &moved] {
            std::fs::create_dir_all(p).unwrap();
        }
        let skill = |name: &str, path: &Path| Skill {
            name: name.into(),
            tool: "path:x".into(),
            version: "local".into(),
            path: path.to_path_buf(),
            local: true,
            dirs: vec![],
            excluded: vec![],
        };
        let skills = [skill("kept", &source), skill("moved", &moved)];
        let claude = dir.path().join("project/.claude/skills");

        // Where one is kept there is nothing to link, and nothing to record.
        let report = sync_skills(&agents, &skills, &roots, true).unwrap();
        assert_eq!(report.linked, ["moved"]);
        assert_eq!(report.skipped, vec![]);
        assert!(source.is_dir() && !file::is_symlink_or_junction(&source));
        let state = read_sync_state(&agents).unwrap();
        assert_eq!(state.links.keys().collect::<Vec<_>>(), ["moved"]);

        // Elsewhere both are links mise made, though outside the roots.
        let report = sync_skills(&claude, &skills, &roots, false).unwrap();
        assert_eq!(report.linked, ["kept", "moved"]);
        let report = sync_skills(&claude, &skills, &roots, false).unwrap();
        assert_eq!(report.unchanged, ["kept", "moved"]);
        let report = sync_skills(&claude, &skills[..1], &roots, true).unwrap();
        assert_eq!(report.pruned, ["moved"]);
        assert!(moved.is_dir(), "only the link goes");

        // A person's link that leads to a local source by another way is
        // theirs: neither replaced nor pruned.
        let alias = dir.path().join("alias");
        file::make_symlink(&source, &alias).unwrap();
        file::remove_all(claude.join("kept")).unwrap();
        file::make_symlink(&alias, &claude.join("kept")).unwrap();
        let report = sync_skills(&claude, &skills[..1], &roots, true).unwrap();
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        let report = sync_skills(&claude, &[], &roots, true).unwrap();
        assert_eq!(report.pruned, Vec::<String>::new());
        assert!(file::is_symlink_to(&claude.join("kept"), &source));
        file::remove_all(claude.join("kept")).unwrap();
        let report = sync_skills(&claude, &skills[..1], &roots, false).unwrap();
        assert_eq!(report.linked, ["kept"]);
        // A source spelled another way moves the link, and it stays mise's.
        let report = sync_skills(&claude, &[skill("kept", &alias)], &roots, false).unwrap();
        assert_eq!(report.linked, ["kept"]);

        // A source that moved takes its link along, and one that is gone
        // can still be pruned.
        let report = sync_skills(&claude, &[skill("kept", &moved)], &roots, false).unwrap();
        assert_eq!(report.linked, ["kept"]);
        file::remove_all(&moved).unwrap();
        let report = sync_skills(&claude, &[], &roots, true).unwrap();
        assert_eq!(report.pruned, ["kept"]);
        assert!(!claude.join(SYNC_STATE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_mise_s_however_the_installs_are_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let v1 = installs.join("tool/1/skills/t");
        let v2 = installs.join("tool/2/skills/t");
        for p in [&v1, &v2] {
            std::fs::create_dir_all(p).unwrap();
        }
        let alias = dir.path().join("alias");
        file::make_symlink(&installs, &alias).unwrap();
        let skill = |path: PathBuf| Skill {
            name: "t".into(),
            tool: "tool".into(),
            version: "1".into(),
            path,
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        let target = dir.path().join("skills");
        let roots = [installs];
        let aliased = [alias.clone()];
        sync_skills(&target, &[skill(v1.clone())], &roots, true).unwrap();

        // The same directory by another name: still mise's, and the record
        // still says what the link does.
        let report = sync_skills(
            &target,
            &[skill(alias.join("tool/1/skills/t"))],
            &aliased,
            true,
        )
        .unwrap();
        assert_eq!(report.unchanged, ["t"]);
        assert_eq!(report.skipped, vec![]);
        let state = read_sync_state(&target).unwrap();
        assert_eq!(state.links["t"], v1.display().to_string());

        // A run that looks for the installs somewhere else skips the link
        // without forgetting it.
        let elsewhere = [dir.path().join("elsewhere")];
        let report = sync_skills(&target, &[skill(v2.clone())], &elsewhere, true).unwrap();
        assert_eq!(report.skipped.len(), 1);
        let report = sync_skills(&target, &[skill(v2.clone())], &aliased, true).unwrap();
        assert_eq!(report.linked, ["t"]);
        assert!(file::is_symlink_to(&target.join("t"), &v2));

        // A version since uninstalled can still be pruned by another name.
        file::remove_all(&v2).unwrap();
        let report = sync_skills(&target, &[], &aliased, true).unwrap();
        assert_eq!(report.pruned, ["t"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_directory_that_is_a_symlink_is_still_in_the_installs() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(installs.join("tool/1/skills")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        file::make_symlink(&outside, &installs.join("tool/1/skills/t")).unwrap();
        let alias = dir.path().join("alias");
        file::make_symlink(&installs, &alias).unwrap();
        let skill = Skill {
            name: "t".into(),
            tool: "tool".into(),
            version: "1".into(),
            path: installs.join("tool/1/skills/t"),
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        let target = dir.path().join("skills");
        sync_skills(&target, &[skill], std::slice::from_ref(&installs), true).unwrap();

        let report = sync_skills(&target, &[], &[alias], true).unwrap();
        assert_eq!(report.pruned, ["t"]);
        assert!(outside.is_dir(), "only the link goes");
    }

    #[cfg(unix)]
    #[test]
    fn links_into_removed_installs_are_pruned_by_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("data/installs");
        let source = installs.join("tool/1/skills/t");
        std::fs::create_dir_all(&source).unwrap();
        let alias = dir.path().join("alias");
        file::make_symlink(&dir.path().join("data"), &alias).unwrap();
        let skill = Skill {
            name: "t".into(),
            tool: "tool".into(),
            version: "1".into(),
            path: source,
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        let target = dir.path().join("skills");
        sync_skills(&target, &[skill], std::slice::from_ref(&installs), true).unwrap();
        file::remove_all(&installs).unwrap();

        let report = sync_skills(&target, &[], &[alias.join("installs")], true).unwrap();
        assert_eq!(report.pruned, ["t"]);
    }

    #[test]
    fn an_unrecorded_link_into_installs_says_how_to_hand_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let installs = dir.path().join("installs");
        let source = installs.join("tool/1/skills/t");
        std::fs::create_dir_all(&source).unwrap();
        let skill = Skill {
            name: "t".into(),
            tool: "tool".into(),
            version: "1".into(),
            path: source,
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        let target = dir.path().join("skills");
        let roots = [installs];
        sync_skills(&target, std::slice::from_ref(&skill), &roots, true).unwrap();
        file::remove_file(target.join(SYNC_STATE)).unwrap();
        let report = sync_skills(&target, &[skill], &roots, true).unwrap();
        assert!(
            report.skipped[0].1.contains("remove it to let mise link"),
            "{:?}",
            report.skipped
        );
    }
}
