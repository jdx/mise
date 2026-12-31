//! The skills `[skills]` declares: where mise keeps them, fetching them,
//! listing them beside the ones tools ship, and the commits `mise.lock` pins
//! them to.

use std::collections::HashSet;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, ensure, err};
use jiff::Timestamp;
use mise_config::skills::{self, Exclude, SkillDecl, group_dir};

mod add;
mod frontmatter;
mod git;
mod group;
mod node_modules;
mod patch;

pub(super) use node_modules::is_same_skill;

pub use add::{AddRequest, add_declared};

use super::{
    Copies, DeclaredSkills, MissingSkill, Obstacle, Skill, SkillsScope, UnknownSkills,
    source_obstacle,
};
use crate::args::BackendArg;
use crate::backend::github::resolve_release_tag;
use crate::config::config_file::config_root::{config_root, spelled_project};
use crate::config::config_file::{self, ConfigFile};
use crate::config::settings::SettingsExt;
use crate::config::{Config, ConfigMap, Settings, describe_include, is_global_config};
use crate::file::{self, display_path};
use crate::install_before::resolve_before_date_for_tool;
use crate::lock_file::LockFile;
use crate::lockfile::skills::{LockedSkill, change_skills, update_skills};
use crate::lockfile::{self, Lockfile};
use crate::toolset::ToolSource;
use crate::toolset::outdated_info::{check_semver_bump, is_outdated_version};
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::{ProgressIcon, SingleReport};
use crate::{dirs, github, hash, packslip};

/// The repository a remote skill comes from.
enum Origin {
    GitHub { api_url: String, repo: String },
    Git(git::GitRepo),
}

impl Origin {
    /// What a message calls it.
    fn repo(&self) -> &str {
        match self {
            Self::GitHub { repo, .. } => repo,
            Self::Git(repo) => &repo.url,
        }
    }

    /// The directory `path` of a skill, at `commit`.
    async fn list_dir(&self, commit: &str, path: &str) -> Result<github::RepoDir> {
        let dir = skills::dir_in_repo(path);
        match self {
            Self::GitHub { api_url, repo } => {
                github::list_repo_dir(api_url, repo, commit, dir).await
            }
            Self::Git(repo) => repo.list_dir(commit, dir).await,
        }
    }

    /// The path of every file at `commit`. A repository too large to list
    /// whole is an error.
    async fn list_files(&self, commit: &str) -> Result<Vec<String>> {
        match self {
            Self::GitHub { api_url, repo } => github::list_repo_files(api_url, repo, commit).await,
            Self::Git(repo) => repo.list_files(commit).await,
        }
    }
}

/// Where fetched skills are kept, as
/// `github.com/<owner>/<repo>/<commit>/<path>/<name>`, with the repository path
/// encoded as one directory. A skill with `exclude`, `patches` or `frontmatter`
/// changes is kept as it is linked in
/// `github.com/<owner>/<repo>/patched/<digest>/<name>` too, and one of an npm
/// package with `frontmatter` changes in
/// `node_modules/<project>/<package>/<path>/<digest>/<name>`.
pub(super) fn store_dir() -> PathBuf {
    dirs::DATA.join("skills")
}

/// What a skill linked where it is shows where a fetched one shows its commit.
const LOCAL_VERSION: &str = "local";

/// A file a skill is declared in: a config file, with the file of the `include`
/// that declares it there, if one does. An include ranks below its config file.
type Layer = (PathBuf, Option<PathBuf>);

/// One entry of `[skills]`, by the name it is linked under.
#[derive(Clone)]
struct Declaration {
    name: String,
    decl: SkillDecl,
    /// The config file that declares it, also through an `include`, which is part
    /// of that file: paths, scope and lockfile are the config file's.
    config: PathBuf,
    /// The file of the `include` that declares it, if one does.
    include: Option<PathBuf>,
    /// The lockfile it is pinned in, unless lockfiles are off.
    lockfile: Option<PathBuf>,
    /// The entry of that lockfile that answers this declaration.
    locked: Option<LockedSkill>,
    /// Whether locked mode reaches the scope of that config, which
    /// `locked_scopes` decides as it does for a tool.
    in_locked_scope: bool,
    /// Whether that config's root sets `tool_config.locked`.
    in_locked_root: bool,
    /// The group the skill belongs to, if it is not declared on its own.
    member: Option<group::Member>,
    /// The skills a group has just been listed with.
    settled: Option<group::Listed>,
    /// The skills found in the directory of an npm package that the entry
    /// declares every skill of, or why there are none.
    packaged: Option<std::result::Result<Vec<String>, Unusable>>,
    /// Where the npm package was found, once it has been looked for.
    package: OnceLock<std::result::Result<Option<PathBuf>, Unusable>>,
    /// Where it stood before this run rewrote or resolved anything.
    was: Option<Was>,
}

/// A commit, and for a group the skills it held there.
type Was = (Pin, Option<Vec<String>>);

/// The commit a skill stands at, and for one that follows releases the tag it
/// came from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pin {
    commit: String,
    tag: Option<String>,
}

impl Pin {
    fn of(commit: String) -> Self {
        Self { commit, tag: None }
    }

    /// Read what [`Pin::record`] wrote.
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines().map(str::trim);
        let commit = lines.next()?;
        github::is_full_commit_sha(commit).then(|| Self {
            commit: commit.to_string(),
            tag: lines.next().filter(|t| !t.is_empty()).map(str::to_string),
        })
    }

    fn record(&self) -> String {
        match &self.tag {
            Some(tag) => format!("{}\n{tag}", self.commit),
            None => self.commit.clone(),
        }
    }

    /// The name a person knows it by.
    fn label(&self) -> &str {
        self.tag.as_deref().unwrap_or_else(|| short(&self.commit))
    }

    fn same(&self, other: &Self) -> bool {
        self.commit.eq_ignore_ascii_case(&other.commit) && self.tag == other.tag
    }
}

/// A skill in the store.
struct Fetched {
    pin: Pin,
    /// The digest of the files fetched, which the lockfile records.
    checksum: String,
    /// The directory to link: the files fetched, or a copy of them without
    /// the entry's excluded files and with its patches and frontmatter changes
    /// applied.
    dir: PathBuf,
}

impl Declaration {
    fn new(config: &Config, path: &Path, name: String, decl: SkillDecl) -> Self {
        // a local skill is linked where it is, with nothing to pin
        let lockfile = (!decl.is_local() && Settings::get().lockfile_enabled())
            .then(|| {
                lockfile::lockfile_path_for_tool_source(
                    config,
                    &ToolSource::MiseToml(path.to_path_buf()),
                )
            })
            .flatten()
            .map(|(lockfile, _)| lockfile);
        let locked = lockfile.as_ref().and_then(|_| {
            lockfile::read_lockfile_for_config_path(config, path)
                .locked_skill(
                    &name,
                    &decl.source,
                    &decl.path_for(&name),
                    decl.git_ref.as_deref(),
                    decl.version.as_deref(),
                )
                .cloned()
        });
        Self {
            name,
            decl,
            config: path.to_path_buf(),
            include: None,
            lockfile,
            locked,
            in_locked_scope: config
                .invocation_locked_for(&ToolSource::MiseToml(path.to_path_buf()), true),
            in_locked_root: config.tool_config_locked(&ToolSource::MiseToml(path.to_path_buf())),
            member: None,
            settled: None,
            packaged: None,
            package: OnceLock::new(),
            was: None,
        }
    }

    fn layer(&self) -> Layer {
        (self.config.clone(), self.include.clone())
    }

    /// Whether `--bump` leaves the `version` alone, which it does for one that an
    /// `include` declares: other projects may share that file. Says so with the
    /// version it would have written.
    fn keeps_version(&self, new: &str) -> bool {
        let Some(include) = &self.include else {
            return false;
        };
        warn_once!(
            "not bumping skill {} to version {new}: {} declares it, so change its version there",
            self.name,
            describe_include(include, &self.config)
        );
        true
    }

    /// The directory a `path:` source names, relative to the config root of
    /// the file that declares it.
    fn local_dir(&self) -> Option<PathBuf> {
        let dir = file::replace_path(self.decl.local_dir()?);
        // drops the `.` segments, so the link names the directory plainly
        Some(config_root(&self.config).join(dir).components().collect())
    }

    /// The directories `dirs` names, under the root that `skills.dirs` (or
    /// `skills.global_dirs` for a global skill) is relative to. One that is
    /// not among those links nothing, which is reported.
    fn link_dirs(&self, config: &Config) -> Vec<PathBuf> {
        if self.decl.dirs.is_empty() {
            return vec![];
        }
        let global = is_global_config(&self.config);
        let root = if global {
            dirs::HOME.to_path_buf()
        } else {
            config
                .project_root
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default()
        };
        // `skills.global_dirs` replaces `skills.dirs` for the home directory
        let setting = if global
            && Settings::get()
                .skills
                .global_dirs
                .as_ref()
                .is_some_and(|dirs| !dirs.is_empty())
        {
            "skills.global_dirs"
        } else {
            "skills.dirs"
        };
        let targets = if global {
            super::global_targets()
        } else {
            super::project_targets(&root)
        };
        self.decl
            .dirs
            .iter()
            .map(|written| {
                let dir = root.join(file::replace_path(written));
                if !targets.iter().any(|target| target.writes(&dir)) {
                    warn_once!(
                        "skill {} lists {written} in `dirs`, which is not a directory mise links skills into; add it to `{setting}`",
                        self.name
                    );
                }
                dir
            })
            .collect()
    }

    /// Whether mise fetches the skill, which is what there is to lock and
    /// upgrade.
    fn is_remote(&self) -> bool {
        !self.decl.is_local()
    }

    /// The directory to link for a skill that is not [remote](Self::is_remote),
    /// or why there is none.
    fn local_skill(&self, copies: Copies) -> std::result::Result<PathBuf, Unusable> {
        let dir = match self.local_dir() {
            Some(dir) => dir,
            None => self.packaged_dir()?,
        };
        match local_problem(&dir) {
            None => self.package_as_linked(dir, copies),
            Some(problem) => Err(problem),
        }
    }

    /// Whether the skill is declared on its own, neither a group nor one of a
    /// group's skills, so that it takes its name from the project's groups.
    fn is_standalone(&self) -> bool {
        self.member.is_none() && !self.is_group() && !self.is_package_group()
    }

    /// Why safe mode keeps `mise lock` from fetching this skill, which it
    /// otherwise locks from project config: fetching one runs nothing, but git
    /// reaches a `git::` source with the operator's SSH agent and credential
    /// helpers, at a host the project chose, and a patch outside the project is
    /// the operator's file, not the project's.
    fn withheld(&self, config_files: &ConfigMap) -> Option<String> {
        if !Settings::safe_mode() || is_global_config(&self.config) || !self.is_remote() {
            return None;
        }
        if self.decl.git_url().is_some() {
            return Some("git would fetch its `git::` source with your credentials".into());
        }
        self.patch_files()
            .into_iter()
            .find(|patch| {
                crate::config::safe_mode_outside_project(patch, &self.config, config_files)
            })
            .map(|patch| {
                format!(
                    "its patch {} resolves outside the project",
                    display_path(&patch)
                )
            })
    }

    fn path(&self) -> String {
        self.decl.path_for(&self.name)
    }

    /// What the config asks for: its `version`, its `ref`, or the default
    /// branch.
    fn requested(&self) -> &str {
        self.decl
            .version
            .as_deref()
            .or(self.decl.git_ref.as_deref())
            .unwrap_or("HEAD")
    }

    /// Whether `entry`, locked for this name, answers the declaration.
    fn answered_by(&self, entry: &LockedSkill) -> bool {
        entry.answers(
            &self.decl.source,
            &self.path(),
            self.decl.git_ref.as_deref(),
            self.decl.version.as_deref(),
        )
    }

    /// Where the skill is fetched from.
    fn origin(&self) -> Result<Origin> {
        Ok(match self.decl.git_url() {
            Some(url) => Origin::Git(git::GitRepo {
                url: url.to_string(),
                dir: self.repo_dir().join("repo.git"),
            }),
            None => Origin::GitHub {
                api_url: self.api_url()?,
                repo: self.decl.repo().to_string(),
            },
        })
    }

    /// The REST API of the host the skill comes from. An Enterprise host has
    /// to be one the user listed, as a project's config names it and the
    /// user's token goes to it.
    fn api_url(&self) -> Result<String> {
        let Some(host) = self.decl.host() else {
            return Ok(github::API_URL.to_string());
        };
        enterprise_api_url(host, &Settings::get().github.enterprise_hosts).ok_or_else(|| {
            err!(
                "{host} is not a GitHub Enterprise host mise knows. Add it to \
                 `github.enterprise_hosts` in your global config, or set \
                 MISE_GITHUB_ENTERPRISE_HOSTS"
            )
        })
    }

    fn repo_dir(&self) -> PathBuf {
        if let Some(url) = self.decl.git_url() {
            // a URL is not a path on every platform
            return store_dir().join("git").join(hash::hash_sha256_to_str(url));
        }
        let host = self.decl.host().unwrap_or("github.com");
        store_dir()
            .join(host.to_ascii_lowercase())
            .join(self.decl.repo())
    }

    /// Where the commit a branch, tag or version resolved to is remembered, so that a
    /// fetched skill needs no network until its entry changes. Each entry of
    /// each config file remembers its own: what another resolved, perhaps under
    /// other settings, is not this one's choice.
    ///
    /// The config file is named the same way however it was found: the global
    /// config is found under `$HOME` from most directories, but under the real
    /// path of a linked home from inside it.
    fn resolution_file(&self) -> PathBuf {
        self.resolution_file_of(&config_key(&self.config))
    }

    fn resolution_file_of(&self, config: &Path) -> PathBuf {
        let key = format!(
            "{}\0{}\0{}\0{}",
            config.display(),
            self.name,
            match &self.decl.version {
                // no ref holds a `:`, so a version is never taken for one
                Some(version) => format!("version:{version}"),
                None => self.requested().to_string(),
            },
            self.path()
        );
        self.repo_dir()
            .join("refs")
            .join(hash::hash_sha256_to_str(&key))
    }

    /// The commit this entry stands for without a lockfile, if mise knows it
    /// without asking.
    fn resolved(&self) -> Option<Pin> {
        if let Some(member) = &self.member {
            return member.pin.clone();
        }
        if let Some(git_ref) = &self.decl.git_ref
            && github::is_full_commit_sha(git_ref)
        {
            return Some(Pin::of(git_ref.to_ascii_lowercase()));
        }
        let record = read_resolution(&self.resolution_file(), || {
            config_spellings(&self.config)
                .iter()
                .map(|config| self.resolution_file_of(config))
                .collect()
        })?;
        Pin::parse(&record)
    }

    /// The commit to use: the locked one, or else the resolved one.
    fn known(&self) -> Option<Pin> {
        if let Some(pin) = self
            .settled
            .as_ref()
            .map(|listed| &listed.pin)
            .or(self.member.as_ref().and_then(|m| m.pin.as_ref()))
        {
            return Some(pin.clone());
        }
        match &self.locked {
            Some(locked) => Some(Pin {
                commit: locked.commit.clone(),
                tag: locked.tag.clone(),
            }),
            None => self.resolved(),
        }
    }

    /// Where it stands now, to be kept in `was` by a run that is about to
    /// rewrite its `version` or resolve it again.
    fn standing(&self) -> Option<Was> {
        let pin = self.known()?;
        let names = match self.is_group() {
            true => self.members().map(|(_, names)| names),
            false => None,
        };
        Some((pin, names))
    }

    /// Where the skill stood before a run that moves it. A `ref` rewritten by
    /// hand has no entry or record of its own, so the name's entry for the same
    /// directory is read.
    fn previous(&self) -> Option<Pin> {
        let pin = |locked: &LockedSkill| Pin {
            commit: locked.commit.clone(),
            tag: locked.tag.clone(),
        };
        // an entry read after a rewrite may be another project's, for the new one
        if let Some((pin, _)) = &self.was {
            return Some(pin.clone());
        }
        if let Some(locked) = &self.locked {
            return Some(pin(locked));
        }
        let path = self.path();
        // A shared lockfile may hold the skill at several refs or versions, and
        // does not say whose each is. Only entries that agree are believed.
        let entries = self
            .lockfile
            .as_deref()
            .and_then(|lockfile| Lockfile::read(lockfile).ok())
            .map(|lockfile| {
                lockfile
                    .locked_skills()
                    .filter(|(name, entry)| {
                        *name == self.name && entry.source == self.decl.source && entry.path == path
                    })
                    .map(|(_, entry)| pin(entry))
                    .unique_by(|pin| pin.commit.clone())
                    .collect_vec()
            })
            .unwrap_or_default();
        match entries.as_slice() {
            // a member's own pin is where its group is going
            [] => self.resolved().filter(|_| self.member.is_none()),
            [entry] => Some(entry.clone()),
            // none of them is known to be this one, and neither is a record
            _ => None,
        }
    }

    fn skill_dir(&self, commit: &str) -> PathBuf {
        let path = match self.path().as_str() {
            // encoded, as a `.` would put the skill where `path = "<name>"` puts its directory
            skills::ROOT_PATH => "%2E".to_string(),
            path => urlencoding::encode(path).into_owned(),
        };
        self.repo_dir()
            .join(commit)
            .join(path)
            // an agent that follows the link finds the skill's own name
            .join(&self.name)
    }

    /// The skill at `pin` as fetched, before `exclude` and `patches`, if it is in the
    /// store and [finished](finished_digest).
    fn stored(&self, pin: &Pin) -> Option<Fetched> {
        let dir = self.skill_dir(&pin.commit);
        let checksum = finished_digest(&dir)?;
        Some(Fetched {
            pin: pin.clone(),
            checksum,
            dir,
        })
    }

    /// The patch files `patches` names, in order, relative to the config root
    /// of the file that declares the skill.
    fn patch_files(&self) -> Vec<PathBuf> {
        let root = config_root(&self.config);
        self.decl
            .patches
            .iter()
            .map(|patch| root.join(file::replace_path(patch)))
            .collect()
    }

    /// The contents of the patch files, in order.
    fn read_patches(&self) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        self.patch_files()
            .into_iter()
            .map(|path| {
                let patch = std::fs::read(&path)
                    .wrap_err_with(|| format!("could not read patch {}", display_path(&path)))?;
                Ok((path, patch))
            })
            .collect()
    }

    fn exclude(&self) -> Result<Exclude> {
        Ok(Exclude::new(&self.decl.exclude)?)
    }

    /// The files of the fetched skill in `from` that `exclude` keeps out of
    /// the copy in `linked`.
    fn excluded_paths(&self, from: &Path, linked: &Path) -> Vec<String> {
        if self.decl.exclude.is_empty() {
            return vec![];
        }
        let Ok(exclude) = self.exclude() else {
            return vec![];
        };
        walkdir::WalkDir::new(from)
            .sort_by_file_name()
            .into_iter()
            .flatten()
            .filter(|entry| entry.file_type().is_file())
            .filter_map(|entry| Some(slashed(entry.path().strip_prefix(from).ok()?)))
            // a patch may add a file back
            .filter(|name| {
                !is_left_behind(name) && exclude.is_excluded(name) && !linked.join(name).is_file()
            })
            .collect()
    }

    /// Warn about the globs of `exclude` that match no file of the fetched
    /// skill in `from`, as a typo would leave files in. A skill of a group
    /// need not hold what its siblings do.
    fn warn_unmatched(&self, from: &Path, pin: &Pin) {
        if self.member.is_some() || self.decl.exclude.is_empty() {
            return;
        }
        let Ok(exclude) = self.exclude() else {
            return;
        };
        let matched: HashSet<usize> = walkdir::WalkDir::new(from)
            .into_iter()
            .flatten()
            .filter(|entry| entry.file_type().is_file())
            .filter_map(|entry| Some(slashed(entry.path().strip_prefix(from).ok()?)))
            .filter(|name| !is_left_behind(name))
            .flat_map(|name| exclude.matching(&name))
            .collect();
        for (index, glob) in self.decl.exclude.iter().enumerate() {
            if !matched.contains(&index) {
                warn_once!(
                    "skill {}: exclude {glob:?} matches no file at {}",
                    self.name,
                    pin.label()
                );
            }
        }
    }

    /// Where the skill at `commit` is kept without the excluded files and with
    /// `patches` and the frontmatter changes applied. The digest covers what
    /// those files come from, so a changed glob, patch or key makes another
    /// copy and never alters one a project links.
    fn patched_dir(&self, commit: &str, patches: &[(PathBuf, Vec<u8>)]) -> PathBuf {
        let mut hasher = blake3::Hasher::new();
        let path = self.path();
        let frontmatter = frontmatter::digest_parts(&self.decl);
        let parts = [commit.as_bytes(), path.as_bytes()]
            .into_iter()
            .chain(patches.iter().map(|(_, patch)| patch.as_slice()))
            .chain(frontmatter.iter().map(String::as_bytes));
        for part in parts {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        if !self.decl.exclude.is_empty() {
            // no part is this long, so a glob is never read as a patch
            hasher.update(&u64::MAX.to_le_bytes());
            for glob in &self.decl.exclude {
                hasher.update(&(glob.len() as u64).to_le_bytes());
                hasher.update(glob.as_bytes());
            }
        }
        self.repo_dir()
            .join("patched")
            .join(hasher.finalize().to_hex().as_str())
            .join(&self.name)
    }

    /// `fetched` as the entry links it: the fetched files, or the copy its
    /// `exclude`, patches and frontmatter changes make, if that is in the store.
    fn as_linked(&self, fetched: Fetched) -> Option<Fetched> {
        if !self.decl.changes_files() {
            return Some(fetched);
        }
        let patches = self.read_patches().ok()?;
        let dir = self.patched_dir(&fetched.pin.commit, &patches);
        finished_digest(&dir)?;
        Some(Fetched { dir, ..fetched })
    }

    /// Leave the excluded files out of the fetched skill and apply the entry's
    /// patches and then its frontmatter changes, in a copy of its own, unless
    /// that copy is already in the store.
    fn alter(&self, fetched: Fetched, pr: &dyn SingleReport) -> Result<Fetched> {
        if !self.decl.changes_files() {
            return Ok(fetched);
        }
        self.warn_unmatched(&fetched.dir, &fetched.pin);
        let patches = self.read_patches()?;
        let dest = self.patched_dir(&fetched.pin.commit, &patches);
        let _lock = store_lock(&dest).lock()?;
        if finished_digest(&dest).is_none() {
            let patches_only = !self.decl.changes_frontmatter();
            pr.set_message(match (self.decl.patches.is_empty(), patches_only) {
                (true, true) => "leave out excluded files".into(),
                (false, true) => "apply patches".into(),
                _ => "apply changes".into(),
            });
            let exclude = self.exclude()?;
            let staging = packslip::staging_dir(&dest)?;
            let built = (|| {
                copy_skill(&fetched.dir, &staging, &exclude)?;
                for (path, patch) in &patches {
                    patch::apply(&staging, patch).wrap_err_with(|| {
                        format!(
                            "patch {} does not apply to skill {} at {}",
                            display_path(path),
                            self.name,
                            fetched.pin.label()
                        )
                    })?;
                }
                ensure!(
                    staging.join("SKILL.md").is_file(),
                    "the patches of skill {} leave it without SKILL.md",
                    self.name
                );
                frontmatter::apply(&staging, &self.decl).wrap_err_with(|| {
                    format!(
                        "could not change the frontmatter of skill {} at {}",
                        self.name,
                        fetched.pin.label()
                    )
                })?;
                Ok((tree_digest(&staging)?, sources_digest(&staging)?))
            })();
            put_in_store(&staging, &dest, built, &self.name)?;
        }
        Ok(Fetched {
            dir: dest,
            ..fetched
        })
    }

    /// Whether the store's copy of the skill, or of the skill with its patches
    /// and frontmatter changes applied, was changed after mise wrote it.
    fn edited(&self) -> bool {
        self.known().is_some_and(|pin| {
            is_edited(&self.skill_dir(&pin.commit))
                || self
                    .read_patches()
                    .is_ok_and(|patches| is_edited(&self.patched_dir(&pin.commit, &patches)))
        })
    }

    /// Whether locked mode is on for the skill, which keeps upgrades off it.
    fn held_by_locked_mode(&self) -> bool {
        Settings::get().locked && self.in_locked_scope
    }

    /// Locked mode, and a root that sets `tool_config.locked`, install and
    /// link nothing a lockfile does not name, which with lockfiles off is every
    /// skill they cover.
    fn needs_lock(&self) -> bool {
        self.is_remote()
            && (self.held_by_locked_mode() || self.in_locked_root)
            && self.locked.is_none()
    }

    /// The skill to link, if it is in the store and is what is locked.
    fn fetched(&self) -> Option<Fetched> {
        if self.needs_lock() {
            return None;
        }
        let fetched = self.stored(&self.known()?)?;
        let locked = self
            .locked
            .as_ref()
            .is_none_or(|locked| locked.checksum == fetched.checksum);
        locked.then(|| self.as_linked(fetched)).flatten()
    }

    fn why_missing(&self) -> String {
        if self.needs_lock() && !Settings::get().lockfile_enabled() {
            "locked mode requires lockfile to be enabled".into()
        } else if self.needs_lock() {
            "it is not in mise.lock; run `mise lock`".into()
        } else if let Err(err) = self.read_patches() {
            format!("{err:#}")
        } else if self.edited() {
            let next = if Settings::get().skills.fetch {
                "run `mise install` to fetch them again"
            } else {
                "skills.fetch is off, so mise does not fetch them again"
            };
            format!("its files were changed after mise fetched them; {next}")
        } else if !Settings::get().skills.fetch {
            "skills.fetch is off, so mise does not fetch it".into()
        } else if self.decl.changes_files()
            && self.known().is_some_and(|pin| self.stored(&pin).is_some())
        {
            let what = match (
                !self.decl.patches.is_empty(),
                self.decl.changes_frontmatter(),
            ) {
                (false, false) => "excluded files are not left out",
                (true, false) => "patches are not applied",
                (false, true) => "frontmatter changes are not applied",
                (true, true) => "patches and frontmatter changes are not applied",
            };
            format!("its {what} yet; run `mise install` to apply them")
        } else {
            "run `mise install` to fetch it".into()
        }
    }

    /// Whether the entry can move: it follows releases, or its `ref` is a name
    /// and not a commit.
    fn pins_a_name(&self) -> bool {
        !self
            .decl
            .git_ref
            .as_deref()
            .is_some_and(github::is_full_commit_sha)
    }

    /// The lockfile that commands other than `mise lock` keep this skill in:
    /// an existing one, or a project's that `lockfile = true` asks for.
    fn maintained_lockfile(&self, config: &Config) -> Option<&Path> {
        let path = self.lockfile.as_deref()?;
        let maintained = crate::lockfile::lockfile_exists(path)
            || config.lockfile_creation_enabled() && !is_global_config(&self.config);
        maintained.then_some(path)
    }

    /// The commit `ref` or `version` names now, held back by
    /// `minimum_release_age` as a tool's versions are: `cutoff` is the command
    /// line's, and `keep` what is in use, which a cutoff never moves back past
    /// while the ref still holds it or its release is still listed.
    async fn resolve(
        &self,
        cutoff: Option<Timestamp>,
        keep: Option<&Pin>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<Pin> {
        if let Some(pr) = pr {
            pr.set_message(format!("resolve {}", self.requested()));
        }
        let source = BackendArg::from(self.decl.source.as_str());
        let cutoff = resolve_before_date_for_tool(&source, cutoff, None)?;
        if let Some(url) = self.decl.git_url() {
            let repo = git::GitRepo {
                url: url.to_string(),
                dir: self.repo_dir().join("repo.git"),
            };
            let keep = keep.map(|pin| pin.commit.as_str());
            return Ok(Pin::of(match cutoff {
                Some(cutoff) => repo.resolve_before(self.requested(), cutoff, keep).await?,
                None => repo.resolve(self.requested()).await?,
            }));
        }
        let repo = self.decl.repo();
        let api_url = self.api_url()?;
        if let Some(version) = &self.decl.version {
            let in_use = keep.and_then(|pin| pin.tag.as_deref());
            let tag = resolve_release_tag(&api_url, repo, version, cutoff, in_use).await?;
            let tag_ref = format!("refs/tags/{tag}");
            let commit = github::resolve_commit_from(&api_url, repo, &tag_ref).await?;
            return Ok(Pin {
                commit,
                tag: Some(tag),
            });
        }
        let git_ref = self.requested();
        let keep = keep.map(|pin| pin.commit.as_str());
        let commit = match cutoff {
            Some(cutoff) => {
                github::resolve_commit_before_from(&api_url, repo, git_ref, cutoff, keep).await?
            }
            None => github::resolve_commit_from(&api_url, repo, git_ref).await?,
        };
        Ok(Pin::of(commit))
    }

    /// Whether an upgrade can move this skill. None of these does, the last
    /// for want of a lockfile its root needs.
    fn can_move(&self, config: &Config) -> bool {
        self.is_remote()
            // it moves with its group
            && self.member.is_none()
            && self.pins_a_name()
            && !self.held_by_locked_mode()
            && !(self.in_locked_root && self.maintained_lockfile(config).is_none())
    }

    /// The `version` a bump writes, from the newest release of the source.
    /// `None` for a skill that does not follow releases, or is up to date.
    async fn bumped_version(&self, cutoff: Option<Timestamp>) -> Result<Option<String>> {
        let Some(old) = self.decl.version.as_deref() else {
            return Ok(None);
        };
        if self.decl.git_url().is_some() {
            return Ok(None);
        }
        let source = BackendArg::from(self.decl.source.as_str());
        let cutoff = resolve_before_date_for_tool(&source, cutoff, None)?;
        let tag =
            resolve_release_tag(&self.api_url()?, self.decl.repo(), "latest", cutoff, None).await?;
        Ok(bump_release_version(old, &tag))
    }

    /// Remember what the entry resolved to, for when no lockfile says. Of two
    /// runs resolving at once the first to finish is kept, unless `replace`
    /// moves it.
    fn remember(&self, pin: &Pin, replace: bool) -> Result<()> {
        if !self.pins_a_name() {
            return Ok(());
        }
        write_resolution(&self.resolution_file(), &pin.record(), || {
            replace || self.resolved().is_none()
        })
    }

    /// What a lock entry records of the declaration. Patches and frontmatter
    /// changes are not part of it, so projects that change one skill
    /// differently share an entry.
    fn lock_key(&self) -> (&str, &str, String, Option<&str>, Option<&str>) {
        (
            &self.name,
            &self.decl.source,
            self.path(),
            self.decl.git_ref.as_deref(),
            self.decl.version.as_deref(),
        )
    }

    /// Whether this is a group of the directory `group` takes, the same way.
    fn same_directory_as(&self, group: &Declaration) -> bool {
        self.is_group()
            && self.decl.source == group.decl.source
            && self.path() == group.path()
            && self.decl.git_ref == group.decl.git_ref
            && self.decl.version == group.decl.version
    }

    /// What a group's lock entry records: its commit, and which skills that
    /// holds.
    fn group_lock_entry(&self, pin: &Pin, names: &[String]) -> LockedSkill {
        self.lock_entry(&Fetched {
            pin: pin.clone(),
            checksum: group::record_members(names),
            dir: PathBuf::new(),
        })
    }

    fn lock_entry(&self, fetched: &Fetched) -> LockedSkill {
        LockedSkill {
            source: self.decl.source.clone(),
            path: self.path(),
            git_ref: self.decl.git_ref.clone(),
            version: self.decl.version.clone(),
            tag: fetched.pin.tag.clone(),
            commit: fetched.pin.commit.clone(),
            checksum: fetched.checksum.clone(),
        }
    }
}

/// The files fetched are not the ones a lockfile names.
#[derive(Debug, thiserror::Error)]
#[error("the files at {commit} are {found}, and the lockfile says {expected}")]
struct Mismatch {
    commit: String,
    found: String,
    expected: String,
}

/// The REST API of `host`, if `listed` (`github.enterprise_hosts`) names it.
fn enterprise_api_url(host: &str, listed: &[String]) -> Option<String> {
    let host = host.to_ascii_lowercase();
    listed
        .iter()
        .any(|l| l.trim().trim_end_matches('.').eq_ignore_ascii_case(&host))
        .then(|| {
            // GitHub Enterprise Cloud with data residency has its API on a
            // host of its own, and a Server under a path
            if host.ends_with(".ghe.com") {
                format!("https://api.{host}")
            } else {
                format!("https://{host}{}", github::API_PATH)
            }
        })
}

fn digest_file(skill_dir: &Path) -> PathBuf {
    let name = skill_dir.file_name().unwrap_or_default().to_string_lossy();
    skill_dir.with_file_name(format!(".{name}.blake3"))
}

/// The digest recorded when the skill at `skill_dir` was fetched.
fn recorded_digest(skill_dir: &Path) -> Option<String> {
    let digest = file::read_to_string(digest_file(skill_dir)).ok()?;
    Some(digest.trim().to_string())
}

/// Where the digest of a fetched skill without its [caches](is_left_behind) is
/// recorded, for comparing one that has gained some. It does not end as
/// [`digest_file`] does, so it is never the digest of a skill of another name
/// kept beside this one.
fn sources_digest_file(skill_dir: &Path) -> PathBuf {
    let name = skill_dir.file_name().unwrap_or_default().to_string_lossy();
    skill_dir.with_file_name(format!(".{name}.blake3-sources"))
}

/// Whether the files under `dir` are still the ones `recorded` is the digest
/// of. A fetched skill holds no symlinks, so one that appeared is a change.
/// What running or browsing a skill leaves behind is not.
fn is_intact(dir: &Path, recorded: &str) -> bool {
    let has_symlink = walkdir::WalkDir::new(dir)
        .into_iter()
        .any(|entry| entry.map_or(true, |e| e.path_is_symlink()));
    if has_symlink {
        return false;
    }
    if tree_digest(dir).is_ok_and(|found| found == recorded) {
        return true;
    }
    // Compared without the caches on both sides, as a repository may ship some
    // of its own. A copy stored without that digest shipped none, or is
    // fetched again.
    let sources = file::read_to_string(sources_digest_file(dir));
    let sources = sources.as_deref().map_or(recorded, str::trim);
    sources_digest(dir).is_ok_and(|found| found == sources)
}

/// [`tree_digest`] without the [caches](is_left_behind).
fn sources_digest(dir: &Path) -> Result<String> {
    tree_digest_without(dir, is_left_behind)
}

/// Whether the file `name`, relative to a skill, is a cache that Python or
/// Finder writes.
fn is_left_behind(name: &str) -> bool {
    let mut parts = name.rsplit('/');
    let file = parts.next().unwrap_or_default();
    file == ".DS_Store" || parts.any(|dir| dir == "__pycache__")
}

/// Whether the skill fetched to `skill_dir` has been changed since.
fn is_edited(skill_dir: &Path) -> bool {
    skill_dir.is_dir()
        && recorded_digest(skill_dir).is_some_and(|recorded| !is_intact(skill_dir, &recorded))
}

/// Move a changed copy of a skill out of the way of a fresh one, returning
/// where it went. What was written into it is someone's work.
fn set_aside(skill_dir: &Path) -> Result<Option<PathBuf>> {
    if !is_edited(skill_dir) {
        return Ok(None);
    }
    let name = skill_dir.file_name().unwrap_or_default().to_string_lossy();
    let mut n = 1;
    let aside = loop {
        let aside = skill_dir.with_file_name(format!(".{name}.edited-{n}"));
        if !aside.exists() {
            break aside;
        }
        n += 1;
    };
    file::rename(skill_dir, &aside)?;
    Ok(Some(aside))
}

/// Make the files of a stored skill read-only, so that an edit through a
/// project's link fails instead of reaching every project that links it. The
/// directories stay writable, so removing the store needs nothing special.
/// This is a precaution that the digest does not depend on: where it cannot be
/// taken, a change is still found.
#[cfg(unix)]
fn write_protect(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    use walkdir::os::unix::MetadataExt;

    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let mode = metadata.mode();
        if mode & 0o222 == 0 {
            continue;
        }
        let permissions = std::fs::Permissions::from_mode(mode & !0o222);
        if let Err(err) = std::fs::set_permissions(entry.path(), permissions) {
            debug!(
                "could not make {} read-only: {err}",
                display_path(entry.path())
            );
        }
    }
}

/// Windows refuses to remove read-only files in more places than mise can
/// look after, so there only the digest guards the store.
#[cfg(not(unix))]
fn write_protect(_dir: &Path) {}

/// A digest of the names and contents of the files under `dir`.
fn tree_digest(dir: &Path) -> Result<String> {
    tree_digest_without(dir, |_| false)
}

/// [`tree_digest`] of the files whose names `skip` does not accept.
fn tree_digest_without(dir: &Path, skip: fn(&str) -> bool) -> Result<String> {
    let mut files = vec![];
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry?;
        if entry.file_type().is_file() {
            let name = slashed(entry.path().strip_prefix(dir)?);
            if !skip(&name) {
                files.push((name, entry.into_path()));
            }
        }
    }
    digest_files(files)
}

/// A digest of `files`, each the name to record and where its contents are.
fn digest_files(mut files: Vec<(String, PathBuf)>) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    // by the names as recorded, which are the same on every platform
    files.sort();
    for (name, path) in files {
        let content = std::fs::read(path)?;
        // lengths first, so no two trees run together into one stream
        for part in [name.as_bytes(), &content] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    }
    Ok(format!("blake3:{}", hasher.finalize().to_hex()))
}

/// What a run reads `[skills]` for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// To fetch, link or list the skills, which safe mode keeps from project
    /// config.
    Use,
    /// To lock them, which safe mode allows (see [`Declaration::withheld`]).
    Lock,
}

/// The [`entries`] of `[skills]` this run may use.
fn collect(
    config: &Config,
    config_files: &ConfigMap,
    reading: Reading,
    by_project: bool,
    keep: impl Fn(&Path) -> bool,
) -> Result<Vec<Declaration>> {
    let declarations = entries(config, config_files, reading, by_project, true, keep)?;
    if Settings::get().paranoid.config() {
        let unpinned = declarations.iter().filter(|d| d.is_remote()).find(|d| {
            !d.decl
                .git_ref
                .as_deref()
                .is_some_and(github::is_full_commit_sha)
        });
        if let Some(Declaration { name, .. }) = unpinned {
            bail!(
                "paranoid mode binds trust to content, so skill {name} needs `ref` set to a full commit SHA"
            );
        }
    }
    Ok(declarations)
}

/// Every declaration that writes the lockfile at `path`. Global and project
/// ones are weighed apart, as each links its own skill of a name, even where
/// the global config's root is a project's.
fn writers_of(
    config: &Config,
    files: &ConfigMap,
    reading: Reading,
    path: &Path,
) -> Result<Vec<Declaration>> {
    let mut writers = entries(config, files, reading, true, false, |p| {
        !is_global_config(p) && writes(config, p, path)
    })?;
    writers.extend(entries(config, files, reading, true, false, |p| {
        is_global_config(p) && writes(config, p, path)
    })?);
    Ok(writers)
}

/// [`group::expand`] of [`writers_of`], keeping the two apart.
fn expand_writers(config: &Config, writers: Vec<Declaration>) -> Result<Vec<Declaration>> {
    let (global, project): (Vec<_>, Vec<_>) = writers
        .into_iter()
        .partition(|d| is_global_config(&d.config));
    let mut expanded = group::expand(config, project, true, false)?;
    expanded.extend(group::expand(config, global, true, false)?);
    Ok(expanded)
}

/// The `[skills]` entries of the files of `config_files` that `keep` accepts.
/// Where two files declare a name, the one that ranks higher wins; with
/// `by_project` each project of a monorepo has its own, as the lockfile they
/// share pins each.
fn entries(
    config: &Config,
    config_files: &ConfigMap,
    reading: Reading,
    by_project: bool,
    strict: bool,
    keep: impl Fn(&Path) -> bool,
) -> Result<Vec<Declaration>> {
    type Entry<'a> = (&'a PathBuf, Option<PathBuf>, SkillDecl);
    let mut entries: IndexMap<(String, Option<PathBuf>), Entry> = IndexMap::new();
    for (path, cf) in config_files {
        if !keep(path) {
            continue;
        }
        let project = by_project.then(|| config_root(path));
        let skills = match reading {
            Reading::Use => cf.skills_config(),
            Reading::Lock => cf.skills_to_lock(),
        };
        for (name, decl) in skills {
            let include = cf.skill_include(&name).map(Path::to_path_buf);
            entries
                .entry((name, project.clone()))
                .or_insert((path, include, decl));
        }
    }
    if entries.is_empty() {
        return Ok(vec![]);
    }
    if !Settings::get().experimental_enabled(&mise_config::experimental::SKILLS) {
        warn_once!(
            "[skills] is experimental, so mise ignores it. Enable it with `mise settings experimental=true`"
        );
        return Ok(vec![]);
    }
    let declarations = entries
        .into_iter()
        .map(|((name, _), (path, include, decl))| Declaration {
            include,
            ..Declaration::new(config, path, name, decl)
        })
        .collect();
    group::expand(config, declarations, by_project, strict)
}

/// The names in the `[skills]` of the project's own config, by the directory
/// the config that declares them is for, also when it is a fragment. It does not look at what they declare.
pub fn project_skill_names(config: &Config) -> BTreeMap<PathBuf, BTreeSet<String>> {
    let mut names: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    if !Settings::get().experimental_enabled(&mise_config::experimental::SKILLS) {
        return names;
    }
    for (path, cf) in &config.config_files {
        let skills = cf.skills_config();
        if !is_global_config(path) && !skills.is_empty() {
            let dir = match crate::config::is_conf_d_folder_file(path) {
                true => spelled_project(path),
                false => config_root(path),
            };
            // `.config/mise/mise.toml` is its own root, in the project's.
            let dir = match dir.ends_with(".config/mise") {
                true => dir.ancestors().nth(2).unwrap_or(&dir).to_path_buf(),
                false => dir,
            };
            let declared = names.entry(dir).or_default();
            declared.extend(skills.into_keys());
        }
    }
    names
}

fn declarations(config: &Config, scope: SkillsScope) -> Result<Vec<Declaration>> {
    collect(
        config,
        &config.config_files,
        Reading::Use,
        false,
        |path| match scope {
            SkillsScope::Active => true,
            SkillsScope::Project => !is_global_config(path),
            SkillsScope::Global => is_global_config(path),
        },
    )
}

/// Every declaration `scope` has a link for. A project and the global config
/// may declare one name, and each links its own. So does each project of a
/// monorepo, which `monorepo` asks for where `config` covers them all.
fn every_declaration(
    config: &Config,
    scope: SkillsScope,
    monorepo: bool,
) -> Result<Vec<Declaration>> {
    if scope == SkillsScope::Global {
        return declarations(config, scope);
    }
    let mut wanted = collect(
        config,
        &config.config_files,
        Reading::Use,
        monorepo,
        |path| !is_global_config(path),
    )?;
    if scope == SkillsScope::Active {
        wanted.extend(declarations(config, SkillsScope::Global)?);
    }
    Ok(wanted)
}

/// The declared skills in `scope`: the fetched ones, and the ones still to be
/// fetched.
pub(super) fn skills(
    config: &Config,
    scope: SkillsScope,
    copies: Copies,
) -> Result<DeclaredSkills> {
    let mut skills = DeclaredSkills::default();
    let declarations = declarations(config, scope)?;
    // The names that come before any group's, and then those of the groups so
    // far, with the file that gives each.
    let mut names: BTreeMap<String, Layer> = declarations
        .iter()
        .filter(|d| d.is_standalone())
        .map(|d| (d.name.clone(), d.layer()))
        .collect();
    for declaration in declarations {
        let dirs = declaration.link_dirs(config);
        // whether no entry before this one has the name
        let mut first = declaration.is_standalone();
        if declaration.member.is_some() {
            match names.get(&declaration.name) {
                None => {
                    names.insert(declaration.name.clone(), declaration.layer());
                    first = true;
                }
                // One that does keeps it, whether or not its skill can be
                // linked. Where it can and is of the same file, both are listed,
                // for a sync to say so.
                Some(giver) => {
                    if *giver != declaration.layer()
                        || !skills.found.iter().any(|s| s.name == declaration.name)
                    {
                        continue;
                    }
                }
            }
        }
        if !declaration.is_remote() {
            // as below, an entry whose skills are known is only them
            if declaration.package_members().is_some() {
                continue;
            }
            // a package that is not installed has no version to name
            let version = match declaration.decl.node_package() {
                Some(_) => declaration.package_version(),
                None => Some(LOCAL_VERSION.to_string()),
            };
            match declaration.local_skill(copies) {
                Ok(path) => skills.found.push(Skill {
                    name: declaration.name,
                    tool: declaration.decl.source,
                    version: version.unwrap_or_else(|| LOCAL_VERSION.to_string()),
                    path,
                    local: true,
                    dirs,
                    excluded: vec![],
                }),
                Err(problem) => {
                    let mut outranked: BTreeSet<String> = names.keys().cloned().collect();
                    if first {
                        outranked.remove(&declaration.name);
                    }
                    let name = (!declaration.is_package_group()).then(|| declaration.name.clone());
                    let of_entry = match problem.unknown {
                        true => &mut skills.unknown,
                        false => &mut skills.unusable,
                    };
                    let paths = declaration.package_paths().into_iter();
                    of_entry.extend(paths.map(|(path, copied)| UnknownSkills {
                        path,
                        copied,
                        name: name.clone(),
                        dirs: dirs.clone(),
                        outranked: outranked.clone(),
                    }));
                    skills.missing.push(MissingSkill {
                        name: declaration.name,
                        tool: declaration.decl.source,
                        version: version.unwrap_or_default(),
                        why: problem.why,
                        from_config: true,
                        dirs,
                    });
                }
            }
            continue;
        }
        // a group whose skills are known is only them
        if declaration.is_group() && declaration.members().is_some() {
            continue;
        }
        match declaration.fetched() {
            Some(fetched) => skills.found.push(Skill {
                excluded: declaration
                    .excluded_paths(&declaration.skill_dir(&fetched.pin.commit), &fetched.dir),
                name: declaration.name,
                tool: declaration.decl.source,
                version: fetched.pin.label().to_string(),
                path: fetched.dir,
                local: false,
                dirs,
            }),
            None => {
                let why = declaration.why_missing();
                let version = declaration.requested().to_string();
                skills.missing.push(MissingSkill {
                    name: declaration.name,
                    tool: declaration.decl.source,
                    version,
                    why,
                    from_config: true,
                    dirs,
                });
            }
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
    /// The skills that could not be fetched, each already reported.
    pub failed: Vec<String>,
}

impl DeclaredFetch {
    /// Look at the local skills `config` declares once the tools are installed
    /// and their runtime symlinks rebuilt, since a hook may write one, perhaps
    /// into the install that such a link leads to. Each that cannot be linked is
    /// reported. One of a `path:` source fails the install as a skill that cannot
    /// be fetched does. One of a `node_modules:` source does not: what is in there
    /// is up to the package manager, which often runs after mise has installed it.
    ///
    /// Returns the directories of the ones that can be linked.
    pub fn settle_local(&mut self, config: &Config, monorepo: bool) -> Result<Vec<PathBuf>> {
        let mut usable = vec![];
        for declaration in every_declaration(config, SkillsScope::Active, monorepo)? {
            if declaration.is_remote() || declaration.package_members().is_some() {
                continue;
            }
            let why = match declaration.local_skill(Copies::Make) {
                Ok(dir) => {
                    usable.push(dir);
                    continue;
                }
                Err(problem) => problem.why,
            };
            let problem = format!(
                "could not use skill {} from {}: {why}",
                declaration.name, declaration.decl.source
            );
            if declaration.decl.node_package().is_none() {
                warn!("{problem}");
                self.failed.push(declaration.name);
            } else if matches!(declaration.package_dir(), Ok(None)) {
                debug!("{problem}");
            } else {
                warn!("{problem}");
            }
        }
        Ok(usable)
    }
}

/// Fetch the declared skills that mise does not hold yet, and record in
/// existing lockfiles the ones they do not name. A skill that cannot be fetched
/// is reported and listed in [`DeclaredFetch::failed`] so the others are still
/// fetched; one that is not what a lockfile says is an error. With `monorepo`,
/// `config` covers every project of one. The local skills are only judged by
/// [`DeclaredFetch::settle_local`], after the tools are installed.
pub async fn fetch_declared(
    config: &Arc<Config>,
    cutoff: Option<Timestamp>,
    monorepo: bool,
    dry_run: bool,
) -> Result<DeclaredFetch> {
    let mut declarations = every_declaration(config, SkillsScope::Active, monorepo)?;
    let mut outcome = DeclaredFetch {
        declared: !declarations.is_empty(),
        ..Default::default()
    };
    if !Settings::get().skills.fetch {
        return Ok(outcome);
    }
    ensure_locked(&declarations)?;
    if !dry_run {
        let (settled, failed) =
            group::settle(config, declarations, false, cutoff, monorepo).await?;
        declarations = settled;
        outcome.failed.extend(failed);
        // the skills of a group listed just now need lock entries too
        ensure_locked(&declarations)?;
    }
    let mut mismatched = vec![];
    // the groups with a skill that could not be fetched
    let mut incomplete: Vec<(String, PathBuf)> = vec![];
    for declaration in declarations.iter().filter(|d| d.is_remote()) {
        if declaration.is_group() {
            if dry_run && declaration.members().is_none() {
                info!(
                    "would fetch skills {} from {}",
                    declaration.name, declaration.decl.source
                );
                outcome.pending = true;
            }
            continue;
        }
        if let Some(fetched) = declaration.fetched() {
            // one that an older mise stored is still writable
            if !dry_run {
                write_protect(&fetched.dir);
                declaration
                    .warn_unmatched(&declaration.skill_dir(&fetched.pin.commit), &fetched.pin);
            }
            continue;
        }
        let name = &declaration.name;
        if dry_run {
            info!("would fetch skill {name} from {}", declaration.decl.source);
            outcome.pending = true;
            continue;
        }
        let expected = declaration.locked.as_ref().map(|l| l.checksum.as_str());
        let pr = MultiProgressReport::get().add(&format!("skill {name}"));
        match fetch(
            declaration,
            declaration.known(),
            cutoff,
            expected,
            pr.as_ref(),
        )
        .await
        {
            Ok(fetched) => {
                pr.finish_with_message(format!("fetched {}", fetched.pin.label()));
            }
            Err(err) if err.downcast_ref::<Mismatch>().is_some() => {
                pr.finish_with_icon("does not match mise.lock".into(), ProgressIcon::Error);
                mismatched.push(format!("{name}: {err:#}"));
            }
            Err(err) => {
                pr.finish_with_icon("not fetched".into(), ProgressIcon::Error);
                outcome.failed.push(name.clone());
                if let Some(member) = &declaration.member {
                    incomplete.push((member.group.clone(), declaration.config.clone()));
                }
                warn!(
                    "could not fetch skill {name} from {}: {err:#}",
                    declaration.decl.source
                );
            }
        }
    }
    if !mismatched.is_empty() {
        bail!(
            "skills do not match their lockfile:\n{}",
            mismatched.join("\n")
        );
    }
    if !dry_run {
        // as for one skill, a branch whose files cannot be had is asked again
        declarations.retain(|d| {
            let group = match &d.member {
                Some(member) => &member.group,
                None => &d.name,
            };
            !incomplete.contains(&(group.clone(), d.config.clone()))
        });
        for declaration in &declarations {
            if declaration.locked.is_none()
                && let Some(listed) = &declaration.settled
            {
                declaration.remember(&listed.pin, false)?;
            }
        }
        record(config, &declarations);
    }
    Ok(outcome)
}

/// Refuse to fetch a skill that needs a lock entry and has none.
fn ensure_locked(declarations: &[Declaration]) -> Result<()> {
    if let Some(unlocked) = declarations.iter().find(|d| d.needs_lock()) {
        if !Settings::get().lockfile_enabled() {
            bail!(
                "locked mode requires lockfile to be enabled\n\
                hint: Remove `lockfile = false` or set `lockfile = true`, or disable locked mode"
            );
        }
        let policy = if unlocked.held_by_locked_mode() {
            "locked"
        } else {
            "tool_config.locked"
        };
        bail!(
            "skill {} is not in the lockfile, and `{policy}` is on. Run `mise lock`{} to add it",
            unlocked.name,
            if is_global_config(&unlocked.config) {
                " --global"
            } else {
                ""
            }
        );
    }
    Ok(())
}

/// Why a local skill cannot be linked.
#[derive(Clone, Debug)]
struct Unusable {
    why: String,
    /// Whether the skill may be there all the same: its package is not
    /// installed now, or something could not be read.
    unknown: bool,
}

impl Unusable {
    fn absent(why: String) -> Self {
        Self {
            why,
            unknown: false,
        }
    }

    fn unknown(why: String) -> Self {
        Self { why, unknown: true }
    }

    fn unreadable(path: &Path, err: &std::io::Error) -> Self {
        Self::unknown(format!("could not read {}: {err}", display_path(path)))
    }
}

/// Whether nothing is at a path, as opposed to something that cannot be read.
fn is_absent(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(err.kind(), NotFound | NotADirectory)
}

/// Why the directory of a local skill cannot be linked, if it cannot.
fn local_problem(dir: &Path) -> Option<Unusable> {
    match source_obstacle(dir) {
        Some(Obstacle::MiseLink(link)) => {
            return Some(Unusable::absent(format!(
                "{} goes through {}, a link mise made; name the directory it leads to",
                display_path(dir),
                display_path(&link)
            )));
        }
        Some(Obstacle::TooManyLinks) => {
            return Some(Unusable::unknown(format!(
                "{} goes through too many links; name the directory they lead to",
                display_path(dir)
            )));
        }
        None => {}
    }
    let skill_md = dir.join("SKILL.md");
    match std::fs::metadata(&skill_md) {
        Ok(found) if found.is_file() => None,
        Err(err) if !is_absent(&err) => Some(Unusable::unreadable(&skill_md, &err)),
        _ => Some(Unusable::absent(format!(
            "{} holds no SKILL.md",
            display_path(dir)
        ))),
    }
}

/// Add the fetched skills that have no lock entry to the lockfiles an install
/// maintains: existing ones, and a project's when `lockfile = true` asks for
/// it.
fn record(config: &Config, declarations: &[Declaration]) {
    if Settings::get().locked {
        return;
    }
    let mut additions: IndexMap<&Path, Vec<(&Declaration, LockedSkill)>> = IndexMap::new();
    for declaration in declarations {
        let Some(path) = declaration.maintained_lockfile(config) else {
            continue;
        };
        if declaration.locked.is_some() || declaration.in_locked_root {
            continue;
        }
        let entry = if declaration.is_group() {
            declaration
                .members()
                .map(|(pin, names)| declaration.group_lock_entry(&pin, &names))
        } else {
            declaration
                .fetched()
                .map(|fetched| declaration.lock_entry(&fetched))
        };
        if let Some(entry) = entry {
            additions
                .entry(path)
                .or_default()
                .push((declaration, entry));
        }
    }
    for (path, entries) in additions {
        let shared = is_shared(config, path);
        let replaces = Settings::get().lockfile_auto_prune && !shared;
        // checked and written together, so that no other run comes between
        let written = update_skills(path, |lockfile| {
            record_entries(lockfile, path, entries, shared, replaces)
        });
        if let Err(err) = written {
            warn!("could not lock skills in {}: {err:#}", display_path(path));
        }
    }
}

/// Put the entries an install adds into `lockfile`. Groups go first, as their
/// skills follow them.
fn record_entries(
    lockfile: &mut Lockfile,
    path: &Path,
    entries: Vec<(&Declaration, LockedSkill)>,
    shared: bool,
    replaces: bool,
) {
    let (groups, skills): (Vec<_>, Vec<_>) = entries.into_iter().partition(|(d, _)| d.is_group());
    // the groups whose entry is not this run's, whose skills stay out too
    let mut kept_out: Vec<(&str, &Path)> = vec![];
    for (group, entry) in groups {
        let pinned = lockfile.locked_skill(
            &group.name,
            &entry.source,
            &entry.path,
            entry.git_ref.as_deref(),
            entry.version.as_deref(),
        );
        if let Some(pinned) = pinned {
            if !pinned.commit.eq_ignore_ascii_case(&entry.commit) {
                kept_out.push((&group.name, &group.config));
            }
            continue;
        }
        // a skill of the group that something else of a shared lockfile holds
        // at another commit, which stays as it is
        let held = skills.iter().find(|(skill, entry)| {
            shared
                && skill.config == group.config
                && skill.member.as_ref().is_some_and(|m| m.group == group.name)
                && lockfile
                    .locked_skill(
                        &skill.name,
                        &entry.source,
                        &entry.path,
                        entry.git_ref.as_deref(),
                        entry.version.as_deref(),
                    )
                    .is_some_and(|other| !other.commit.eq_ignore_ascii_case(&entry.commit))
        });
        if let Some((skill, _)) = held {
            warn!(
                "skill {} is locked at another commit than skills {} would give it, which {} cannot hold; run `mise skills upgrade {}` where it is declared",
                skill.name,
                group.name,
                display_path(path),
                skill.name
            );
            kept_out.push((&group.name, &group.config));
            continue;
        }
        let other = shared
            .then(|| group::pinned_elsewhere(lockfile, &group.name, &entry))
            .flatten();
        if let Some(other) = other {
            warn!(
                "skills {} and {other} take the same directory at different commits, which {} cannot hold; give them one label",
                group.name,
                display_path(path)
            );
            kept_out.push((&group.name, &group.config));
            continue;
        }
        put_entries(lockfile, vec![(&group.name, entry)], true, replaces);
    }
    for (skill, entry) in skills {
        let member_of = skill.member.as_ref().map(|m| m.group.as_str());
        if member_of.is_some_and(|group| kept_out.contains(&(group, &skill.config))) {
            continue;
        }
        // A skill of a group follows the group, whatever it was locked to
        // before, unless other projects may hold that.
        let keep_pins = shared || member_of.is_none();
        put_entries(lockfile, vec![(&skill.name, entry)], keep_pins, replaces);
    }
}

/// Put `entries` into the lockfile at `path`, dropping what their names were
/// locked to before. With `keep_pins`, a declaration that another run pinned
/// since it was read keeps that pin.
fn write_entries(
    config: &Config,
    path: &Path,
    entries: Vec<(&str, LockedSkill)>,
    keep_pins: bool,
) -> Result<bool> {
    let replaces = Settings::get().lockfile_auto_prune && !is_shared(config, path);
    update_skills(path, |lockfile| {
        put_entries(lockfile, entries, keep_pins, replaces)
    })
}

/// [`write_entries`] on a lockfile in memory. With `replaces`, what else a name
/// was locked to is dropped.
fn put_entries(
    lockfile: &mut Lockfile,
    entries: Vec<(&str, LockedSkill)>,
    keep_pins: bool,
    replaces: bool,
) {
    for (name, entry) in entries {
        let pinned = lockfile
            .locked_skill(
                name,
                &entry.source,
                &entry.path,
                entry.git_ref.as_deref(),
                entry.version.as_deref(),
            )
            .is_some();
        if keep_pins && pinned {
            continue;
        }
        // what the name was locked to before. A group's label and one of its
        // skills may share a name, and neither replaces the other.
        if replaces {
            let group = group_dir(&entry.path).is_some();
            lockfile.retain_skills(|n, e| n != name || group_dir(&e.path).is_some() != group);
        }
        lockfile.lock_skill(name, entry);
    }
}

/// What [`upgrade_declared`] did, or would do.
#[derive(Debug, Default)]
pub struct DeclaredUpgrade {
    /// How many skills `[skills]` declares in the scope.
    pub declared: usize,
    /// The skills that moved to another commit, or would.
    pub upgraded: usize,
    /// The skills that could not be moved, each already reported.
    pub failed: Vec<String>,
    /// The same skills with the config file that declares each, as a name may
    /// be declared in several.
    pub failed_in: Vec<(PathBuf, String)>,
    /// Whether one of a project's moved, or would.
    pub project_moved: bool,
    /// Whether one of the global config's moved, or would.
    pub global_moved: bool,
}

/// A skill that an upgrade would move.
pub struct OutdatedSkill {
    pub name: String,
    /// The config file that declares it.
    pub config: PathBuf,
    /// Its `version`, its `ref`, or `HEAD`.
    pub requested: String,
    /// The tag or short commit in use, if mise knows one.
    pub current: Option<String>,
    /// The tag or short commit an upgrade would move to.
    pub latest: String,
    /// With `bump`, the `version` an upgrade would write over `requested`.
    pub bump: Option<String>,
}

/// What [`outdated_declared`] found.
#[derive(Default)]
pub struct DeclaredOutdated {
    pub outdated: Vec<OutdatedSkill>,
    /// The skills that could not be checked, each already reported.
    pub unchecked: Vec<String>,
}

/// The declared skills in `scope` that [`upgrade_declared`] would move,
/// changing nothing. With `bump`, a skill that follows releases is held to the
/// newest release overall, as a tool is, and lists the `version` that writes.
pub async fn outdated_declared(
    config: &Arc<Config>,
    scope: SkillsScope,
    bump: bool,
) -> Result<DeclaredOutdated> {
    let mut found = DeclaredOutdated::default();
    let settings = Settings::get();
    if !settings.skills.fetch || settings.offline() {
        return Ok(found);
    }
    for mut declaration in every_declaration(config, scope, false)? {
        if !declaration.can_move(config) {
            continue;
        }
        let current = declaration.known();
        let requested = declaration.requested().to_string();
        let mut bumped = None;
        if bump {
            match declaration.bumped_version(None).await {
                Ok(Some(version)) if declaration.keeps_version(&version) => {}
                Ok(Some(version)) => {
                    declaration.decl.version = Some(version.clone());
                    bumped = Some(version);
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        "could not check skill {} from {}: {err:#}",
                        declaration.name, declaration.decl.source
                    );
                    found.unchecked.push(declaration.name);
                    continue;
                }
            }
        }
        match declaration.resolve(None, current.as_ref(), None).await {
            Ok(latest) => {
                if current.as_ref().is_some_and(|c| c.same(&latest)) {
                    continue;
                }
                found.outdated.push(OutdatedSkill {
                    requested,
                    current: current.map(|pin| pin.label().to_string()),
                    latest: latest.label().to_string(),
                    bump: bumped,
                    name: declaration.name,
                    config: declaration.config,
                });
            }
            Err(err) => {
                warn!(
                    "could not check skill {} from {}: {err:#}",
                    declaration.name, declaration.decl.source
                );
                found.unchecked.push(declaration.name);
            }
        }
    }
    Ok(found)
}

/// A `version` that `--bump` rewrites.
#[derive(Debug, Clone)]
pub struct SkillBump {
    pub name: String,
    /// The config file that declares it.
    pub config: PathBuf,
    pub old: String,
    pub new: String,
    /// The `source` the release was looked up in.
    pub source: String,
    /// Where the skill stood under `old`.
    was: Option<Was>,
}

/// What [`bump_declared`] found.
#[derive(Debug, Default)]
pub struct DeclaredBump {
    pub bumps: Vec<SkillBump>,
    /// The skills that could not be checked, each already reported.
    pub unchecked: Vec<String>,
    /// The skills edited since they were checked, which a bump leaves alone.
    skipped: Vec<(PathBuf, String)>,
}

/// Move the `version` of the declared skills in `scope`, or the ones in
/// `names`, to the newest release, keeping its precision as a tool's bump does,
/// and write it to the config file. `cutoff` holds back new releases. With
/// `dry_run` nothing is written. The skills themselves move with
/// [`upgrade_declared`], once the config is read again.
pub async fn bump_declared(
    config: &Arc<Config>,
    scope: SkillsScope,
    names: &[String],
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<DeclaredBump> {
    let mut found = DeclaredBump::default();
    let settings = Settings::get();
    let declarations = every_declaration(config, scope, false)?;
    // a group's skills are not known until it is listed, which the upgrade
    // does, and which then refuses a name nothing declares
    if !declarations.iter().any(Declaration::is_group)
        && let Some(unknown) = names
            .iter()
            .find(|name| !declarations.iter().any(|d| &d.name == *name))
    {
        bail!("no skill {unknown} is declared in [skills]");
    }
    if !settings.skills.fetch || settings.offline() {
        return Ok(found);
    }
    for declaration in declarations {
        if !(names.is_empty() || names.contains(&declaration.name))
            || declaration.decl.version.is_none()
            || !declaration.can_move(config)
        {
            continue;
        }
        match declaration.bumped_version(cutoff).await {
            Ok(Some(new)) if declaration.keeps_version(&new) => {}
            Ok(Some(new)) => found.bumps.push(SkillBump {
                was: declaration.standing(),
                old: declaration.requested().to_string(),
                source: declaration.decl.source.clone(),
                name: declaration.name,
                config: declaration.config,
                new,
            }),
            Ok(None) => {}
            Err(err) => {
                warn!(
                    "could not check skill {} from {}: {err:#}",
                    declaration.name, declaration.decl.source
                );
                found.unchecked.push(declaration.name);
            }
        }
    }
    if dry_run {
        for bump in &found.bumps {
            miseprintln!(
                "Would bump skill {} version {} -> {}",
                bump.name,
                bump.old,
                bump.new
            );
        }
        return Ok(found);
    }
    let mut written: Vec<SkillBump> = vec![];
    for bump in std::mem::take(&mut found.bumps) {
        match write_bump(&bump).await {
            Ok(true) => {
                info!(
                    "bumped skill {} version {} -> {}",
                    bump.name, bump.old, bump.new
                );
                written.push(bump);
            }
            // edited since it was checked, so that edit stands
            Ok(false) => found.skipped.push((bump.config, bump.name)),
            Err(err) => {
                // what was written stays only if the whole run succeeds
                put_back(written.iter()).await;
                return Err(err);
            }
        }
    }
    found.bumps = written;
    Ok(found)
}

/// With `bump`, move the `version` of the skills in `scope`, or the ones in
/// `names`, to the newest release, then upgrade them as [`upgrade_declared`]
/// does, reading the config again once it is written. A skill that cannot be
/// moved to its new release has its old `version` put back, and a release that
/// could not be looked up counts as a failure. A dry run counts a bump as a
/// skill that would move, and leaves the skill out of the upgrade it prints.
pub async fn upgrade_bumped(
    config: &mut Arc<Config>,
    scope: SkillsScope,
    names: &[String],
    cutoff: Option<Timestamp>,
    dry_run: bool,
    bump: bool,
) -> Result<DeclaredUpgrade> {
    let bumped = if bump {
        bump_declared(config, scope, names, cutoff, dry_run).await?
    } else {
        DeclaredBump::default()
    };
    if (!bumped.bumps.is_empty() || !bumped.skipped.is_empty()) && !dry_run {
        match Config::reset().await {
            Ok(reset) => *config = reset,
            Err(err) => {
                put_back(bumped.bumps.iter()).await;
                return Err(err);
            }
        }
    }
    // a skill edited meanwhile is left out of this run; the next one sees the edit
    let mut skip = bumped.skipped.clone();
    if dry_run {
        skip.extend(
            bumped
                .bumps
                .iter()
                .map(|b| (b.config.clone(), b.name.clone())),
        );
    }
    let mut upgrade =
        match upgrade_declared_except(config, scope, names, &skip, &bumped.bumps, cutoff, dry_run)
            .await
        {
            Ok(upgrade) => upgrade,
            Err(err) => {
                if !dry_run {
                    put_back(bumped.bumps.iter()).await;
                }
                return Err(err);
            }
        };
    if dry_run {
        upgrade.upgraded += bumped.bumps.len();
        upgrade.declared = upgrade.declared.max(bumped.bumps.len());
        for b in &bumped.bumps {
            if is_global_config(&b.config) {
                upgrade.global_moved = true;
            } else {
                upgrade.project_moved = true;
            }
        }
    } else {
        // a skill that is not at its new release stays as it was
        let failed = bumped.bumps.iter().filter(|b| {
            upgrade
                .failed_in
                .contains(&(b.config.clone(), b.name.clone()))
        });
        let reverted = put_back(failed).await;
        if reverted {
            *config = Config::reset().await?;
        }
    }
    for name in bumped.unchecked {
        if !upgrade.failed.contains(&name) {
            upgrade.failed.push(name);
        }
    }
    Ok(upgrade)
}

/// Write back the `version` each of `bumps` replaced, where it is still the one
/// the bump wrote. Returns whether any went back.
async fn put_back<'a>(bumps: impl Iterator<Item = &'a SkillBump>) -> bool {
    let mut reverted = false;
    for b in bumps {
        let back = SkillBump {
            old: b.new.clone(),
            new: b.old.clone(),
            ..b.clone()
        };
        match write_bump(&back).await {
            Ok(true) => reverted = true,
            Ok(false) => {}
            Err(err) => warn!(
                "could not put back version {} of skill {}: {err:#}",
                b.old, b.name
            ),
        }
    }
    reverted
}

/// Write `bump` if the entry still has the version it replaces, returning
/// whether it did; one edited since is left as it is, with a warning.
async fn write_bump(bump: &SkillBump) -> Result<bool> {
    // Read under the lock, as another run may be writing the file.
    let (_lock, _) = config_file::lock_and_parse_or_init(&bump.config).await?;
    let mut cf = crate::config::config_file::mise_toml::MiseToml::from_file(&bump.config)?;
    // only the change this run decided on: the file may have been edited since
    let skills = cf.skills_to_lock();
    let current = skills.get(&bump.name);
    if current.and_then(|decl| decl.version.as_deref()) != Some(bump.old.as_str())
        || current.is_some_and(|decl| decl.source != bump.source)
    {
        warn!(
            "skill {} in {} no longer has version {} from {}, so it is left as it is",
            bump.name,
            display_path(&bump.config),
            bump.old,
            bump.source
        );
        return Ok(false);
    }
    if !cf.set_skill_version(&bump.name, &bump.new)? {
        bail!(
            "skill {} is not declared in {}",
            bump.name,
            display_path(&bump.config)
        );
    }
    cf.save()?;
    Ok(true)
}

/// The `version` that keeps the precision of `old` and reaches `tag`, if that
/// is a newer release. A `v` in front stays as written.
fn bump_release_version(old: &str, tag: &str) -> Option<String> {
    let bare = |s: &str| {
        s.strip_prefix('v')
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            .map(str::to_string)
    };
    let (old_bare, tag_bare) = (bare(old), bare(tag));
    let old_version = old_bare.as_deref().unwrap_or(old);
    let new_version = tag_bare.as_deref().unwrap_or(tag);
    // never moves back to an older release, and a tag with another prefix,
    // such as `cli@2.0.0`, is not one `version` can write
    if !old_version.starts_with(|c: char| c.is_ascii_digit())
        || !new_version.starts_with(|c: char| c.is_ascii_digit())
        || !is_outdated_version(old_version, new_version)
    {
        return None;
    }
    let bumped = check_semver_bump(old_version, new_version)?;
    let bumped = if old_bare.is_some() {
        format!("v{bumped}")
    } else {
        bumped
    };
    (bumped != old).then_some(bumped)
}

/// Move the declared skills in `scope`, or the ones in `names`, to the commit
/// their `ref` or `version` names now, in the store and in their lockfiles.
pub async fn upgrade_declared(
    config: &Arc<Config>,
    scope: SkillsScope,
    names: &[String],
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<DeclaredUpgrade> {
    upgrade_declared_except(config, scope, names, &[], &[], cutoff, dry_run).await
}

/// [`upgrade_declared`] that leaves the skills in `skip` alone.
async fn upgrade_declared_except(
    config: &Arc<Config>,
    scope: SkillsScope,
    names: &[String],
    skip: &[(PathBuf, String)],
    bumped: &[SkillBump],
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<DeclaredUpgrade> {
    let mut declarations = every_declaration(config, scope, false)?;
    for declaration in &mut declarations {
        declaration.was = bumped
            .iter()
            .find(|b| b.name == declaration.name && b.config == declaration.config)
            .and_then(|b| b.was.clone());
    }
    // Naming only skills declared on their own concerns no group.
    let own_only = !names.is_empty()
        && names.iter().all(|name| {
            declarations
                .iter()
                .any(|d| &d.name == name && d.member.is_none() && !d.is_group())
        });
    if Settings::get().skills.fetch && !own_only {
        // so that its skills can be named, and weighed against other groups
        declarations = group::list_unknown(config, declarations).await?;
    }
    // a group's skills depend on what else is declared
    let mut all = declarations.clone();
    if let Some(unknown) = names
        .iter()
        .find(|name| !declarations.iter().any(|d| &d.name == *name))
    {
        bail!("no skill {unknown} is declared in [skills]");
    }
    if !names.is_empty() {
        // naming a skill of a group moves the group
        let groups = declarations
            .iter()
            .filter(|d| names.contains(&d.name))
            .filter_map(|d| Some((d.member.as_ref()?.group.clone(), d.config.clone())))
            .collect_vec();
        declarations.retain(|d| {
            names.contains(&d.name) || groups.contains(&(d.name.clone(), d.config.clone()))
        });
    }
    declarations
        .retain(|d| d.member.is_none() && !skip.contains(&(d.config.clone(), d.name.clone())));
    let mut outcome = DeclaredUpgrade {
        declared: declarations.len(),
        ..Default::default()
    };
    if declarations.is_empty() {
        return Ok(outcome);
    }
    let settings = Settings::get();
    declarations.retain(Declaration::is_remote);
    if !settings.skills.fetch && !declarations.is_empty() {
        warn!("skills.fetch is off, so declared skills are not upgraded");
        return Ok(outcome);
    }
    // a skill that shares a lock entry with a group moves after it
    declarations.sort_by_key(|d| !d.is_group());
    let mut held = vec![];
    // the groups that moved, or would
    let mut moved: Vec<&str> = vec![];
    let mut results: Vec<(&Declaration, Result<bool>)> = vec![];
    // Groups go one at a time, as they share state and decide what moves
    // after them. The skills on their own then move concurrently.
    let (groups, singles): (Vec<_>, Vec<_>) = declarations.iter().partition(|d| d.is_group());
    for declaration in groups {
        // nothing to move to
        if !declaration.pins_a_name() {
            continue;
        }
        if declaration.held_by_locked_mode() {
            held.push(declaration.name.as_str());
            continue;
        }
        let upgraded = upgrade_group(config, &mut all, declaration, cutoff, dry_run).await;
        if matches!(upgraded, Ok(true)) {
            moved.push(&declaration.name);
        }
        results.push((declaration, upgraded));
    }
    let mut pending = vec![];
    for declaration in singles {
        if !declaration.pins_a_name() {
            continue;
        }
        if declaration.held_by_locked_mode() {
            held.push(declaration.name.as_str());
            continue;
        }
        pending.push(declaration);
    }
    if dry_run {
        // A dry run prints as it goes, so it keeps its order.
        for declaration in pending {
            let upgraded = upgrade(config, declaration, &moved, cutoff, dry_run).await;
            results.push((declaration, upgraded));
        }
    } else {
        // Fetches hold blocking store locks across awaits, so each upgrade gets
        // a task of its own: polled together on one task, a waiter for a lock
        // would stop its holder from ever finishing. Leaving a runtime worker
        // free keeps all of them from waiting at once.
        let workers = tokio::runtime::Handle::current().metrics().num_workers();
        let jobs = settings.jobs.min(workers.saturating_sub(1)).max(1);
        let gate = Arc::new(tokio::sync::Semaphore::new(jobs));
        let moved_owned: Vec<String> = moved.iter().map(|m| m.to_string()).collect();
        // Skills of one source share its repository and store locks, and can
        // take them in opposite orders, so they go one after another.
        let mut buckets: IndexMap<String, Vec<usize>> = IndexMap::new();
        for (i, declaration) in pending.iter().enumerate() {
            buckets
                .entry(declaration.decl.source.to_string())
                .or_default()
                .push(i);
        }
        let handles = buckets
            .into_values()
            .map(|indexes| {
                let (gate, config, moved) = (gate.clone(), config.clone(), moved_owned.clone());
                let owned = indexes
                    .iter()
                    .map(|&i| (i, pending[i].clone()))
                    .collect_vec();
                tokio::spawn(async move {
                    let _permit = gate.acquire_owned().await;
                    let moved = moved.iter().map(String::as_str).collect_vec();
                    let mut done = vec![];
                    for (i, declaration) in owned {
                        done.push((
                            i,
                            upgrade(&config, &declaration, &moved, cutoff, false).await,
                        ));
                    }
                    done
                })
            })
            .collect_vec();
        let mut done: Vec<Option<Result<bool>>> = pending.iter().map(|_| None).collect();
        for handle in handles {
            match handle.await {
                Ok(finished) => {
                    for (i, upgraded) in finished {
                        done[i] = Some(upgraded);
                    }
                }
                Err(err) => warn!("a skill upgrade task failed: {err}"),
            }
        }
        for (declaration, upgraded) in pending.into_iter().zip(done) {
            results.push((
                declaration,
                upgraded.unwrap_or_else(|| Err(err!("upgrade task failed"))),
            ));
        }
    }
    for (declaration, upgraded) in results {
        let name = &declaration.name;
        match upgraded {
            Ok(true) => {
                outcome.upgraded += 1;
                if is_global_config(&declaration.config) {
                    outcome.global_moved = true;
                } else {
                    outcome.project_moved = true;
                }
            }
            Ok(false) => {}
            Err(err) => {
                warn!(
                    "could not upgrade skill {name} from {}: {err:#}",
                    declaration.decl.source
                );
                outcome.failed.push(name.clone());
                outcome
                    .failed_in
                    .push((declaration.config.clone(), name.clone()));
            }
        }
    }
    if !held.is_empty() {
        warn!(
            "`locked` is on, so these skills stay at their locked commits: {}",
            held.join(", ")
        );
    }
    Ok(outcome)
}

/// Move one skill, returning whether it moved, or would. `moved` are the
/// groups this run has already moved, or would.
async fn upgrade(
    config: &Arc<Config>,
    declaration: &Declaration,
    moved: &[&str],
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<bool> {
    let name = &declaration.name;
    let current = declaration.known();
    let pin = declaration.resolve(cutoff, current.as_ref(), None).await?;
    if current.as_ref().is_some_and(|c| c.same(&pin)) {
        // a rewritten `version` can name a commit that is already known
        if !dry_run {
            warn_bumped(declaration, &pin).await;
        }
        return Ok(false);
    }
    let change = change(current.as_ref(), &pin);
    check_lockable(config, declaration)?;
    // read before the lockfile moves
    let previous = declaration.previous();
    let lockfile = declaration.maintained_lockfile(config);
    // Other projects of a shared lockfile may take this skill from a group,
    // which would stay at its commit and lose the entry.
    let shared = lockfile.is_some_and(|path| is_shared(config, path));
    let entry = declaration.lock_entry(&Fetched {
        pin: pin.clone(),
        checksum: String::new(),
        dir: PathBuf::new(),
    });
    let refuse = |label: &str| {
        err!(
            "it shares its lock entry with skills {label}; run `mise skills upgrade {label}` where that is declared"
        )
    };
    if let Some(path) = lockfile.filter(|path| shared && crate::lockfile::lockfile_exists(path))
        && let Some(label) = group::holding(&Lockfile::read(path)?, name, &entry)
        // a dry run has not saved where a group would move to
        && !(dry_run && moved.contains(&label.as_str()))
    {
        return Err(refuse(&label));
    }
    if dry_run {
        miseprintln!("Would upgrade skill {name} {change}");
        return Ok(true);
    }
    let pr = MultiProgressReport::get().add(&format!("skill {name}"));
    let fetched = fetch(declaration, Some(pin), None, None, pr.as_ref())
        .await
        .inspect_err(|_| pr.finish_with_icon("not upgraded".into(), ProgressIcon::Error))?;
    // Other projects may share the entry. Each needs its own copy at the new
    // commit, and its changes must apply before the entry moves.
    if let Some(path) = lockfile.filter(|_| shared) {
        check_shared_changes(config, declaration, path, &fetched.pin, cutoff, pr.as_ref())
            .await
            .inspect_err(|_| pr.finish_with_icon("not upgraded".into(), ProgressIcon::Error))?;
    }
    // written even where `tool_config.locked` keeps installs from doing so
    if let Some(path) = lockfile {
        let entry = declaration.lock_entry(&fetched);
        let prune = Settings::get().lockfile_auto_prune && !shared;
        // asked again under the lock, as an install may have added a group
        let mut holder = None;
        update_skills(path, |lockfile| {
            holder = shared
                .then(|| group::holding(lockfile, name, &entry))
                .flatten();
            if holder.is_none() {
                put_entries(lockfile, vec![(name, entry)], false, prune);
            }
        })?;
        if let Some(label) = holder {
            pr.finish_with_icon("not upgraded".into(), ProgressIcon::Error);
            return Err(refuse(&label));
        }
    }
    declaration.remember(&fetched.pin, true)?;
    warn_drift(declaration, previous.as_ref(), &fetched.pin, pr.as_ref()).await;
    pr.finish_with_message(format!("upgraded {change}"));
    Ok(true)
}

/// Give the directory entries of `writers` that nothing has listed what they
/// need for the precedence of an install to say whether one takes
/// `declaration`'s skill, with changes, at `pin`. Returns whether one might.
///
/// One that names the skill's directory holds it at `pin`, so it needs no
/// lookup. Those ranked above it in its project are listed, and one that
/// cannot be is taken not to hold the skill, so that it stops no upgrade.
async fn settle_unlisted(
    config: &Config,
    writers: &mut [Declaration],
    declaration: &Declaration,
    pin: &Pin,
    cutoff: Option<Timestamp>,
) -> bool {
    let takes_it = |d: &Declaration| {
        d.is_group()
            && d.members().is_none()
            && d.member(config, &declaration.name, pin)
                .is_some_and(|m| m.lock_key() == declaration.lock_key())
    };
    // Where the lowest ranked one with changes stands in each project: an
    // entry nothing has listed, or the skill of one already listed, which
    // follows its entry.
    let scope = |d: &Declaration| (is_global_config(&d.config), config_root(&d.config));
    let mut lowest: IndexMap<(bool, PathBuf), usize> = IndexMap::new();
    for (i, d) in writers.iter().enumerate() {
        let listed = d.member.is_some() && d.lock_key() == declaration.lock_key();
        if d.decl.changes_files() && (listed || takes_it(d)) {
            lowest.insert(scope(d), i);
        }
    }
    for (i, group) in writers.iter_mut().enumerate() {
        let above = lowest.get(&scope(group)).is_some_and(|lowest| i <= *lowest);
        if !above || !group.is_group() || group.members().is_some() {
            continue;
        }
        let listed = if takes_it(group) {
            Ok(group::Listed {
                pin: pin.clone(),
                names: vec![declaration.name.clone()],
            })
        } else {
            async {
                let pin = match group.known() {
                    Some(pin) => pin,
                    None => group.resolve(cutoff, None, None).await?,
                };
                let names = group
                    .list_members(&pin.commit, group.locked.is_some())
                    .await?;
                Ok::<_, jdx_err::Report>(group::Listed { pin, names })
            }
            .await
        };
        match listed {
            Ok(listed) => group.settled = Some(listed),
            Err(err) => debug!("could not list skills {}: {err:#}", group.name),
        }
    }
    !lowest.is_empty()
}

/// Apply, at `pin`, the changes of every other project that shares
/// `declaration`'s entry in the lockfile at `path`. A project that cannot be
/// found or read is an error, as its copy could not be made. None are looked
/// for without `[monorepo].config_roots` to name the projects.
async fn check_shared_changes(
    config: &Arc<Config>,
    declaration: &Declaration,
    path: &Path,
    pin: &Pin,
    cutoff: Option<Timestamp>,
    pr: &dyn SingleReport,
) -> Result<()> {
    if !config.readable_monorepo_config_roots()? {
        return Ok(());
    }
    let files = config.monorepo_lockfile_union().await?.config_files;
    let mut writers = writers_of(config, &files, Reading::Use, path)?;
    if settle_unlisted(config, &mut writers, declaration, pin, cutoff).await {
        writers = expand_writers(config, writers)?;
    }
    let alike = writers.iter().filter(|d| {
        d.config != declaration.config
            && !d.is_group()
            && d.decl.changes_files()
            && d.lock_key() == declaration.lock_key()
    });
    for other in alike.unique_by(|d| &d.config) {
        let files = other
            .stored(pin)
            .ok_or_else(|| err!("skill {} is not in the store", other.name))?;
        other.alter(files, pr)?;
        warn_drift(other, other.previous().as_ref(), pin, pr).await;
    }
    Ok(())
}

fn change(current: Option<&Pin>, pin: &Pin) -> String {
    format!("{}..{}", current.map_or("none", Pin::label), pin.label())
}

/// Moved without an entry, a skill that needs one could be neither linked nor
/// installed.
fn check_lockable(config: &Config, declaration: &Declaration) -> Result<()> {
    // moved without an entry, the skill could be neither linked nor installed
    if declaration.in_locked_root
        && let Some(path) = declaration.maintained_lockfile(config)
        && crate::lockfile::lockfile_exists(path)
        && !Lockfile::read(path)?.can_record_skills()
    {
        bail!(
            "`tool_config.locked` needs a lock entry, which {} has no room for. \
             Run `mise lock --upgrade` first",
            display_path(path)
        );
    }
    if declaration.in_locked_root && declaration.maintained_lockfile(config).is_none() {
        if !Settings::get().lockfile_enabled() {
            bail!("`tool_config.locked` requires lockfile to be enabled");
        }
        let flag = if is_global_config(&declaration.config) {
            " --global"
        } else {
            ""
        };
        bail!(
            "`tool_config.locked` needs a lock entry, and there is no lockfile to keep one in. \
             Run `mise lock{flag}` first"
        );
    }
    Ok(())
}

/// Move the skills of a group, returning whether it moved, or would. Nothing
/// moves unless every skill of the new commit can be fetched.
async fn upgrade_group(
    config: &Arc<Config>,
    all: &mut [Declaration],
    group: &Declaration,
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<bool> {
    let label = &group.name;
    let current = group.known();
    let pin = group.resolve(cutoff, current.as_ref(), None).await?;
    if current.as_ref().is_some_and(|c| c.same(&pin)) {
        if !dry_run && group.was.is_some() {
            for member in group::expand_scopes(config, all.to_vec(), false)?
                .iter()
                .filter(|d| {
                    d.config == group.config
                        && d.member.as_ref().is_some_and(|m| m.group == group.name)
                })
            {
                warn_bumped(member, &pin).await;
            }
        }
        return Ok(false);
    }
    let change = change(current.as_ref(), &pin);
    check_lockable(config, group)?;
    let before = match group.members() {
        Some((_, names)) => Some(names),
        None => match &current {
            Some(current) => Some(
                group
                    .list_members(&current.commit, group.locked.is_some())
                    .await?,
            ),
            None => None,
        },
    };
    let held = group.locked.is_some() || before.is_some();
    let names = group.list_members(&pin.commit, held).await?;
    // as at install: only a group that held skills may come to hold none
    ensure!(
        !names.is_empty() || held,
        "{} in {} holds no directory with a SKILL.md",
        group.group_dir().unwrap_or_default(),
        group.decl.repo()
    );
    let (added, removed) = match &before {
        Some(before) => (
            group::without(&names, before),
            group::without(before, &names),
        ),
        None => Default::default(),
    };
    let mut differs = String::new();
    for (what, names) in [("added", &added), ("removed", &removed)] {
        if !names.is_empty() {
            differs.push_str(&format!("; {what}: {names}"));
        }
    }
    let listed = group::Listed {
        pin: pin.clone(),
        names: names.clone(),
    };
    let is_this = |d: &Declaration| d.name == group.name && d.config == group.config;
    // What the group would give at the new commit, decided as an install
    // would: a skill declared on its own keeps its name, and one that two
    // groups now hold stops the upgrade before anything is saved.
    let mut proposed = all.to_vec();
    for declaration in proposed.iter_mut().filter(|d| is_this(d)) {
        declaration.settled = Some(listed.clone());
    }
    let proposed = group::expand_scopes(config, proposed, false)?;
    let group_entry = group.group_lock_entry(&pin, &names);
    let lockfile = group.maintained_lockfile(config);
    // What every project of a shared lockfile declares, as `mise lock` sees
    // it, with this directory at the new commit. A project the move would
    // leave with two of one name stops it. That takes `config_roots`, without
    // which the other projects cannot be found and the upgrade is refused.
    let mut writers = vec![];
    if let Some(path) = lockfile.filter(|path| is_shared(config, path)) {
        // a project that discovery passes over would not get its copy
        config.readable_monorepo_config_roots()?;
        let files = config.monorepo_lockfile_union().await?.config_files;
        writers = writers_of(config, &files, Reading::Use, path)?;
        // groups already moved in this run stand where `all` has them, which in
        // a dry run the lockfile does not
        for other in writers.iter_mut().filter(|d| d.is_group()) {
            let earlier = all
                .iter()
                .find(|d| d.name == other.name && d.config == other.config && d.is_group())
                .and_then(|d| d.settled.clone());
            if earlier.is_some() {
                other.settled = earlier;
            }
        }
        let moving: HashSet<PathBuf> = writers
            .iter()
            .filter(|d| d.same_directory_as(group))
            .map(|d| d.config.clone())
            .collect();
        for other in writers.iter_mut() {
            if other.same_directory_as(group) {
                other.settled = Some(listed.clone());
            } else if other.is_group()
                && moving.contains(&other.config)
                && other.members().is_none()
            {
                // not installed yet, and still to be weighed against this one
                let pin = match other.known() {
                    Some(pin) => pin,
                    None => other.resolve(cutoff, None, None).await?,
                };
                let names = other
                    .list_members(&pin.commit, other.locked.is_some())
                    .await?;
                other.settled = Some(group::Listed { pin, names });
            }
        }
        writers = group::expand_scopes(config, writers, true)?;
    }
    if dry_run {
        miseprintln!("Would upgrade skills {label} {change}{differs}");
        // later groups are weighed against where this one would be
        for declaration in all.iter_mut().filter(|d| is_this(d)) {
            declaration.settled = Some(listed.clone());
        }
        return Ok(true);
    }
    let pr = MultiProgressReport::get().add(&format!("skills {label}"));
    // the group's skills, and those of another repository's group that now take
    // the place of one it dropped
    let effective = group::expand_scopes(config, all.to_vec(), false)?;
    let needed = proposed.iter().filter(|d| d.is_remote()).filter(|d| {
        d.member.as_ref().is_some_and(|member| {
            (d.config == group.config && member.group == *label)
                || !effective.iter().any(|e| {
                    e.name == d.name
                        && e.config == d.config
                        && e.member.as_ref().is_some_and(|m| m.group == member.group)
                })
        })
    });
    // Another project may use a skill of a shared lockfile that this one
    // declares over, so those move too.
    let given = needed.clone().map(|d| &d.name).collect_vec();
    let hidden = names
        .iter()
        .filter(|name| !given.contains(name))
        .filter_map(|name| group.member(config, name, &pin))
        .filter(|member| {
            writers
                .iter()
                .any(|d| !d.is_group() && d.lock_key() == member.lock_key())
        })
        .collect_vec();
    let mut entries = vec![];
    // those of a file that pins in another lockfile
    let mut elsewhere = vec![];
    // compared once everything has moved
    let mut altered = vec![];
    for member in needed.chain(&hidden) {
        // Those declared on their own or taken from the directory share the
        // entry, in whichever project. Each needs its own copy at the new
        // commit, and its changes must apply before anything moves. One that
        // another lockfile pins, as a global one may be, stays put.
        let pinned_in = member.maintained_lockfile(config);
        let alike = proposed.iter().chain(&writers).filter(|d| {
            !d.is_group()
                && d.lock_key() == member.lock_key()
                && (d.config == member.config
                    || pinned_in
                        .zip(d.lockfile.as_deref())
                        .is_some_and(|(a, b)| lockfile::same_file_path(a, b)))
        });
        let alike = alike.unique_by(|d| &d.config).collect_vec();
        let previous = alike
            .iter()
            .map(|own| {
                let known = before.as_ref().is_some_and(|b| b.contains(&own.name));
                // A skill new to the group has no commit of its own to compare.
                // One declared on its own, or already locked, does.
                let previous = own
                    .previous()
                    .filter(|_| {
                        own.member.is_none() || own.locked.is_some() || own.was.is_some() || known
                    })
                    .or_else(|| current.clone().filter(|_| known));
                ((*own).clone(), previous)
            })
            .collect_vec();
        let expected = member.locked.as_ref().map(|l| l.checksum.as_str());
        let fetched = fetch(member, member.known(), None, expected, pr.as_ref())
            .await
            .inspect_err(|_| pr.finish_with_icon("not upgraded".into(), ProgressIcon::Error))?;
        altered.extend(
            previous
                .into_iter()
                .map(|(own, previous)| (own, previous, fetched.pin.clone())),
        );
        for own in &alike {
            let built = own
                .stored(&fetched.pin)
                .ok_or_else(|| err!("skill {} is not in the store", own.name))
                .and_then(|files| own.alter(files, pr.as_ref()));
            built
                .inspect_err(|_| pr.finish_with_icon("not upgraded".into(), ProgressIcon::Error))?;
        }
        let entry = (member.name.as_str(), member.lock_entry(&fetched));
        match member.maintained_lockfile(config) {
            Some(path) if lockfile != Some(path) => elsewhere.push((path, entry)),
            _ => entries.push(entry),
        }
    }
    group.keep_members(&pin.commit, &names)?;
    for (path, entry) in elsewhere {
        write_entries(config, path, vec![entry], false)?;
    }
    if let Some(path) = lockfile {
        entries.push((label.as_str(), group_entry.clone()));
        let shared = is_shared(config, path);
        let auto_prune = Settings::get().lockfile_auto_prune;
        // the skills the repository no longer holds
        let gone = before
            .iter()
            .flatten()
            .filter(|name| auto_prune && !names.contains(name))
            .filter_map(|name| group.member(config, name, &pin))
            .collect_vec();
        // one update, so that no other run comes between the two
        update_skills(path, |lockfile| {
            lockfile.retain_skills(|name, entry| {
                let answers = |d: &Declaration| d.name == name && d.answered_by(entry);
                // a skill declared on its own, or another group's, may need the
                // same entry
                !gone.iter().any(answers)
                    || proposed
                        .iter()
                        .chain(&writers)
                        .filter(|d| !d.is_group())
                        .any(answers)
            });
            put_entries(lockfile, entries, false, auto_prune && !shared);
            // Other projects' labels for the same directory share the entries
            // of its skills, so they move with them.
            if shared {
                for other in group::same_directory(lockfile, label, &group_entry) {
                    lockfile.lock_skill(&other, group_entry.clone());
                }
            }
        })?;
    }
    // remembered once the lockfile has it, so that a failed save is tried again
    group.remember(&pin, true)?;
    // only once it is saved are later groups weighed against it
    for declaration in all.iter_mut().filter(|d| is_this(d)) {
        declaration.settled = Some(listed.clone());
    }
    for (member, previous, new) in &altered {
        warn_drift(member, previous.as_ref(), new, pr.as_ref()).await;
    }
    pr.finish_with_message(format!("upgraded {change}{differs}"));
    Ok(true)
}

/// Whether the subprojects of a monorepo all write the lockfile at `path`, so
/// that one of them cannot speak for the others' entries.
fn is_shared(config: &Config, path: &Path) -> bool {
    let (Some(root), Some(name)) = (config.monorepo_lockfile_root(), path.file_name()) else {
        return false;
    };
    let shared = crate::config::monorepo_lockfile_dir(&root).join(name);
    lockfile::same_file_path(&shared, path)
}

/// Which lockfiles `mise lock` works on, with the config files writing each.
pub type LockTargets = IndexMap<PathBuf, Vec<PathBuf>>;

/// What `mise lock` does for `[skills]` in one of its targets.
struct Target {
    lockfile: PathBuf,
    /// The skills this run locks.
    declarations: Vec<Declaration>,
    /// Every declaration that writes the lockfile, which for a monorepo's may
    /// be more than the run locks.
    writers: Vec<Declaration>,
    /// The declarations of this run that safe mode does not let it fetch (see
    /// [`Declaration::withheld`]), whose entries stay as they are.
    withheld: Vec<Declaration>,
}

impl Target {
    /// Whether `entry`, locked for `name`, still has a declaration to answer.
    fn wants(&self, name: &str, entry: &LockedSkill) -> bool {
        self.current()
            .filter(|d| d.name == name)
            .any(|d| d.answered_by(entry))
            // the skills of a group that has not been listed are not known
            || self.current().any(|d| {
                d.is_group()
                    && d.members().is_none()
                    && d.decl.source == entry.source
                    && d.group_dir().is_some_and(|dir| {
                        // only a directory's own children can be its skills
                        let parent = entry.path.rsplit_once('/').map(|(parent, _)| parent);
                        entry.path != skills::ROOT_PATH
                            && parent.unwrap_or(skills::ROOT_PATH) == dir
                    })
            })
    }

    /// The declarations as they stand: of this run for the files it selects,
    /// which may have moved their groups on, and of the other writers.
    fn current(&self) -> impl Iterator<Item = &Declaration> {
        let own = || self.declarations.iter().chain(&self.withheld);
        let selected: HashSet<&PathBuf> = own().map(|d| &d.config).collect();
        own().chain(
            self.writers
                .iter()
                .filter(move |d| !selected.contains(&d.config)),
        )
    }

    /// Refuse two groups that would need one lock entry for two commits.
    fn check_group_pins(&self) -> Result<()> {
        let groups = self
            .current()
            .filter(|d| d.is_group())
            .filter_map(|d| Some((d, d.known()?)))
            .collect_vec();
        for [(a, a_pin), (b, b_pin)] in groups.iter().array_combinations() {
            let same_entries = a.name != b.name
                && a.decl.source == b.decl.source
                && a.path() == b.path()
                && a.decl.git_ref == b.decl.git_ref
                && a.decl.version == b.decl.version;
            ensure!(
                !same_entries || a_pin.commit.eq_ignore_ascii_case(&b_pin.commit),
                "skills {} and {} take the same directory at different commits, which {} cannot hold; give them one label",
                a.name,
                b.name,
                display_path(&self.lockfile)
            );
        }
        Ok(())
    }

    /// Refuse a skill of a group that would need the lock entry of one
    /// declared on its own in another project at a different commit.
    fn check_member_pins(&self) -> Result<()> {
        for member in self.declarations.iter().filter(|d| d.member.is_some()) {
            let Some(pin) = member.known() else {
                continue;
            };
            let apart = self
                .current()
                .filter(|d| {
                    d.member.is_none() && !d.is_group() && d.lock_key() == member.lock_key()
                })
                .filter_map(Declaration::known)
                .any(|own| !own.commit.eq_ignore_ascii_case(&pin.commit));
            ensure!(
                !apart,
                "skill {} is declared on its own and in a directory at different commits, which {} cannot hold; run `mise lock --bump` to move both",
                member.name,
                display_path(&self.lockfile)
            );
        }
        Ok(())
    }

    /// Set apart the declarations safe mode keeps this run from fetching (see
    /// [`Declaration::withheld`]), saying so for each with `doing`.
    fn withhold(&mut self, config_files: &ConfigMap, doing: &str) {
        let (withheld, declarations) = std::mem::take(&mut self.declarations)
            .into_iter()
            .partition(|d| d.withheld(config_files).is_some());
        self.declarations = declarations;
        self.withheld = withheld;
        for declaration in self.withheld.iter().unique_by(|d| d.lock_key()) {
            let why = declaration.withheld(config_files).unwrap_or_default();
            warn!(
                "not {doing} skill {} in {}: safe mode (MISE_SAFE=1) is on and {why}",
                declaration.name,
                display_path(&self.lockfile)
            );
        }
    }

    /// A skill of this run whose lock entry a withheld declaration of another
    /// project shares, with why that one is withheld. The entry would be
    /// written without that project's copy made, and a group's entry and its
    /// skills' stand at one commit, so no entry of the lockfile is safe to move.
    fn shares_withheld(&self, config_files: &ConfigMap) -> Option<(&str, String)> {
        self.declarations.iter().find_map(|declaration| {
            self.withheld
                .iter()
                .filter(|d| d.lock_key() == declaration.lock_key())
                .chain(self.altered_alike(declaration))
                .find_map(|d| d.withheld(config_files))
                .map(|why| (declaration.name.as_str(), why))
        })
    }

    /// Whether listing `group` may find a skill whose entry a withheld
    /// declaration, of this run or of another project, shares: one of the
    /// same repository, `ref` and `version`, in the group's directory under
    /// the name the group would give it, unless the group's project declares
    /// that name on its own, which takes it from the project's groups.
    fn may_share_withheld(
        &self,
        group: &Declaration,
        config_files: &ConfigMap,
        by_project: bool,
    ) -> bool {
        let Some(dir) = group.group_dir() else {
            return false;
        };
        let project = |path: &Path| by_project.then(|| config_root(path));
        let writers = self
            .writers
            .iter()
            .filter(|d| d.withheld(config_files).is_some());
        self.withheld.iter().chain(writers).any(|d| {
            let path = d.path();
            // only a directory's own children can be its skills
            let (parent, name) = path.rsplit_once('/').unwrap_or((skills::ROOT_PATH, &path));
            let own = self.current().any(|o| {
                o.is_standalone() && o.name == name && project(&o.config) == project(&group.config)
            });
            !own && d.decl.source == group.decl.source
                && d.decl.git_ref == group.decl.git_ref
                && d.decl.version == group.decl.version
                && path != skills::ROOT_PATH
                && parent == dir
                && d.name == name
        })
    }

    /// Whether `mise lock` leaves this lockfile's skills as they are, as one
    /// of them [shares a withheld entry](Self::shares_withheld).
    fn leaves_shared(&self, config_files: &ConfigMap) -> bool {
        let Some((name, why)) = self.shares_withheld(config_files) else {
            return false;
        };
        warn!(
            "not locking skills in {}: safe mode (MISE_SAFE=1) is on and skill {name} shares its entry with a skill held back because {why}; its entries stay as they are",
            display_path(&self.lockfile)
        );
        true
    }

    /// The declarations to lock, the same one in two projects only once.
    fn distinct(&self) -> impl Iterator<Item = &Declaration> {
        self.declarations
            .iter()
            .filter(|d| d.is_remote())
            .unique_by(|d| d.lock_key())
    }

    /// The other declarations that `declaration`'s lock entry answers too
    /// and that link a copy of their own of what it pins: of this run, and of
    /// every other project that writes the lockfile. Each project has its own
    /// `exclude`, and reads its patches from its own config root, so the same
    /// names in two projects may make different copies.
    fn altered_alike<'a>(
        &'a self,
        declaration: &'a Declaration,
    ) -> impl Iterator<Item = &'a Declaration> {
        self.declarations
            .iter()
            .chain(&self.writers)
            .filter(move |d| {
                d.config != declaration.config
                    && d.is_remote()
                    && d.decl.changes_files()
                    && d.lock_key() == declaration.lock_key()
            })
            .unique_by(|d| &d.config)
    }

    fn stale(&self) -> Result<BTreeSet<String>> {
        Ok(Lockfile::read(&self.lockfile)?
            .locked_skills()
            .filter(|(name, entry)| !self.wants(name, entry))
            .map(|(name, _)| name.to_string())
            .collect())
    }
}

fn targets(
    config: &Config,
    config_files: &ConfigMap,
    lockfiles: &LockTargets,
) -> Result<Vec<Target>> {
    // Safe mode does not hide project declarations from a lock, as it does from
    // an install (see `Declaration::withheld`). A missing `experimental` hides
    // them all, which must not read as their removal.
    let settings = Settings::get();
    if !settings.lockfile_enabled() {
        return Ok(vec![]);
    }
    let mut targets = vec![];
    for (lockfile, config_paths) in lockfiles {
        let shared = is_shared(config, lockfile);
        let declarations = collect(config, config_files, Reading::Lock, shared, |path| {
            config_paths.iter().any(|p| p == path)
        })?;
        // only read to tell which pins are still wanted, never fetched, so
        // what a run may not use does not fail it
        let writers = if shared {
            writers_of(config, config_files, Reading::Lock, lockfile)?
        } else {
            vec![]
        };
        if declarations.is_empty()
            && !settings.experimental_enabled(&mise_config::experimental::SKILLS)
        {
            continue;
        }
        targets.push(Target {
            lockfile: lockfile.clone(),
            declarations,
            writers,
            withheld: vec![],
        });
    }
    Ok(targets)
}

/// Whether the config file at `path` pins its skills in `lockfile`.
fn writes(config: &Config, path: &Path, lockfile: &Path) -> bool {
    lockfile::lockfile_path_for_tool_source(config, &ToolSource::MiseToml(path.to_path_buf()))
        .is_some_and(|(own, _)| lockfile::same_file_path(&own, lockfile))
}

/// What `mise lock` will write for `[skills]`, with every skill it needs
/// already fetched.
#[derive(Default)]
pub struct SkillLocks {
    declares: bool,
    writes: Vec<SkillWrite>,
}

/// Put `record` in the resolution file at `path`, if it is still `wanted` once
/// no other run is writing it.
fn write_resolution(path: &Path, record: &str, wanted: impl FnOnce() -> bool) -> Result<()> {
    let _lock = store_lock(path).lock()?;
    if wanted() {
        file::write_atomic(path, record)?;
    }
    Ok(())
}

struct SkillWrite {
    target: Target,
    /// The entries to write, by skill name.
    fetched: Vec<(String, LockedSkill)>,
    /// What `--bump` moved, to be remembered once it is locked.
    bumped: Vec<(PathBuf, String)>,
    prune: bool,
    /// The caller publishes the entries, with the rest of the lockfile.
    staged: bool,
}

impl SkillWrite {
    fn apply(&self, lockfile: &mut Lockfile) {
        if self.prune {
            lockfile.retain_skills(|name, entry| self.target.wants(name, entry));
        }
        for (name, entry) in &self.fetched {
            lockfile.lock_skill(name, entry.clone());
        }
    }
}

impl SkillLocks {
    /// Whether there is a skill to lock at all.
    pub fn declares(&self) -> bool {
        self.declares
    }

    /// The lockfiles with entries to write.
    pub fn lockfiles(&self) -> Vec<PathBuf> {
        self.writes
            .iter()
            .map(|write| write.target.lockfile.clone())
            .collect()
    }

    /// Make the changes for the lockfile at `path` to `lockfile`, a copy the
    /// caller publishes, so that [`Self::write`] leaves that file alone.
    /// Returns whether its skills changed.
    pub fn stage(&mut self, path: &Path, lockfile: &mut Lockfile) -> bool {
        let mut changed = false;
        for write in self.writes.iter_mut().filter(|w| w.target.lockfile == path) {
            changed |= change_skills(lockfile, path, |lockfile| write.apply(lockfile));
            write.staged = true;
        }
        changed
    }

    /// Write what was not [staged](Self::stage), and remember what was bumped.
    /// Call it once the staged lockfiles are published.
    pub fn write(self) -> Result<()> {
        for write in self.writes {
            if !write.staged {
                update_skills(&write.target.lockfile, |lockfile| write.apply(lockfile))?;
            }
            for (resolution, record) in &write.bumped {
                write_resolution(resolution, record, || true)?;
            }
        }
        Ok(())
    }
}

/// Fetch what locking the declared skills of each target takes: the ones with
/// no entry, or all of them with `bump`. Nothing is written until
/// [`SkillLocks::write`], so a skill that cannot be fetched leaves every
/// lockfile as it was. With `partial_checkout`, some projects of a monorepo are
/// not there to declare their skills, so nothing is pruned from its lockfiles.
pub async fn lock_declared(
    config: &Arc<Config>,
    config_files: &ConfigMap,
    lockfiles: &LockTargets,
    partial_checkout: bool,
    bump: bool,
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<SkillLocks> {
    let prune = Settings::get().lockfile_auto_prune;
    let mut locks = SkillLocks::default();
    for mut target in targets(config, config_files, lockfiles)? {
        locks.declares |= target.distinct().next().is_some();
        target.withhold(config_files, "locking");
        if target.leaves_shared(config_files) {
            continue;
        }
        if !dry_run && Settings::get().skills.fetch {
            let shared = is_shared(config, &target.lockfile);
            // a project's own declaration of a name takes it from its groups,
            // withheld or not, so listing them sees the withheld ones too
            let (own, withheld): (Vec<_>, Vec<_>) = std::mem::take(&mut target.withheld)
                .into_iter()
                .partition(Declaration::is_standalone);
            target.withheld = withheld;
            let mut given = std::mem::take(&mut target.declarations);
            given.extend(own);
            for declaration in given.iter_mut().filter(|d| d.is_group()) {
                declaration.was = declaration.standing();
            }
            let (declarations, failed) = group::settle(config, given, bump, cutoff, shared).await?;
            ensure!(
                failed.is_empty(),
                "could not lock skills {}",
                failed.join(", ")
            );
            let (own, declarations): (Vec<_>, Vec<_>) = declarations
                .into_iter()
                .partition(|d| d.is_standalone() && d.withheld(config_files).is_some());
            target.declarations = declarations;
            target.withheld.extend(own);
            // listing a group can add skills that share such an entry
            if target.leaves_shared(config_files) {
                continue;
            }
            if shared {
                target.check_group_pins()?;
                if !bump {
                    target.check_member_pins()?;
                }
            }
        }
        // what a withheld skill's old entries answer is not known, as its
        // declaration may have changed since, so nothing is pruned beside one.
        // Nor is it known what an include that safe mode skipped declares.
        let prune = prune
            && target.withheld.is_empty()
            && crate::config::safe_mode_skipped_source().is_none()
            && !(partial_checkout && is_shared(config, &target.lockfile));
        let stale = if prune {
            target.stale()?
        } else {
            BTreeSet::new()
        };
        let mut fetched = vec![];
        let mut bumped = vec![];
        for declaration in target.distinct() {
            // a group's own entry changes with the commit it is listed at
            let current = declaration.locked.as_ref().is_some_and(|locked| {
                !declaration.is_group()
                    || declaration
                        .known()
                        .is_some_and(|pin| pin.commit.eq_ignore_ascii_case(&locked.commit))
            });
            if current && !bump {
                continue;
            }
            let name = &declaration.name;
            if !Settings::get().skills.fetch {
                warn!("skills.fetch is off, so skill {name} is not locked");
                continue;
            }
            if dry_run {
                info!(
                    "would lock skill {name} in {}",
                    display_path(&target.lockfile)
                );
                continue;
            }
            if declaration.is_group() {
                let Some((pin, names)) = declaration.members() else {
                    bail!("could not lock skills {name}: they have not been listed");
                };
                if declaration.pins_a_name() {
                    bumped.push((declaration.resolution_file(), pin.record()));
                }
                fetched.push((name.clone(), declaration.group_lock_entry(&pin, &names)));
                continue;
            }
            let pr = MultiProgressReport::get().add(&format!("skill {name}"));
            // read before the fetch records where the skill now stands
            let previous = std::iter::once(declaration)
                .chain(target.altered_alike(declaration))
                .map(|d| (d, d.previous()))
                .collect_vec();
            let skill = async {
                let pin = if declaration.member.is_some() {
                    declaration.known()
                } else if bump {
                    let current = declaration.known();
                    let pin = declaration
                        .resolve(cutoff, current.as_ref(), Some(pr.as_ref()))
                        .await?;
                    Some(pin)
                } else {
                    declaration.resolved()
                };
                let skill = fetch(declaration, pin, cutoff, None, pr.as_ref()).await?;
                // the entry pins every project that shares it, so each one's
                // copy is made at that commit, and its patches must apply,
                // before it is written
                for other in target.altered_alike(declaration) {
                    let fetched = other.stored(&skill.pin).ok_or_else(|| {
                        err!("skill {name} at {} is not in the store", skill.pin.label())
                    })?;
                    other.alter(fetched, pr.as_ref())?;
                }
                for (changed, previous) in &previous {
                    warn_drift(changed, previous.as_ref(), &skill.pin, pr.as_ref()).await;
                }
                Ok::<_, jdx_err::Report>(skill)
            }
            .await
            .inspect_err(|_| pr.finish_with_icon("not locked".into(), ProgressIcon::Error))
            .wrap_err_with(|| format!("could not lock skill {name}"))?;
            pr.finish_with_message(format!("locked {}", skill.pin.label()));
            if bump && declaration.member.is_none() && declaration.pins_a_name() {
                bumped.push((declaration.resolution_file(), skill.pin.record()));
            }
            fetched.push((name.clone(), declaration.lock_entry(&skill)));
        }
        if dry_run {
            for name in &stale {
                info!(
                    "would remove skill {name} from {}",
                    display_path(&target.lockfile)
                );
            }
            continue;
        }
        if fetched.is_empty() && stale.is_empty() {
            continue;
        }
        locks.writes.push(SkillWrite {
            target,
            fetched,
            bumped,
            prune,
            staged: false,
        });
    }
    Ok(locks)
}

/// What `mise lock --check` finds wrong with the locked skills.
pub fn check_declared(
    config: &Arc<Config>,
    config_files: &ConfigMap,
    lockfiles: &LockTargets,
    partial_checkout: bool,
) -> Result<Vec<String>> {
    let mut problems = vec![];
    for mut target in targets(config, config_files, lockfiles)? {
        // as `mise lock` leaves them, which it cannot be asked to change
        target.withhold(config_files, "checking");
        if let Some((name, why)) = target.shares_withheld(config_files) {
            warn!(
                "not checking skills in {}: safe mode (MISE_SAFE=1) is on and skill {name} shares its entry with a skill held back because {why}",
                display_path(&target.lockfile)
            );
            continue;
        }
        // listing a group may find a skill that shares a withheld entry, and
        // a lock in safe mode then leaves every skill of the lockfile as it is
        let shared = is_shared(config, &target.lockfile);
        // every group, as two projects may declare the same one, and only one
        // of them may declare a name of it on its own
        if let Some(group) = target.declarations.iter().find(|d| {
            d.is_group()
                && d.members().is_none()
                && target.may_share_withheld(d, config_files, shared)
        }) {
            warn!(
                "not checking skills in {}: safe mode (MISE_SAFE=1) is on and skills {} may share an entry with a skill held back",
                display_path(&target.lockfile),
                group.name
            );
            continue;
        }
        let lockfile = display_path(&target.lockfile);
        for declaration in target.distinct() {
            // only what a locked install there would refuse, as for tools
            let enforced = declaration.in_locked_scope
                || lockfile::locked_by_tool_config(
                    config_files,
                    std::slice::from_ref(&declaration.config),
                );
            if enforced && declaration.locked.is_none() {
                problems.push(format!(
                    "skill {} is not locked in {lockfile}",
                    declaration.name
                ));
            }
        }
        // as `mise lock` leaves them, which it cannot be asked to change
        if Settings::get().lockfile_auto_prune
            && target.withheld.is_empty()
            && crate::config::safe_mode_skipped_source().is_none()
            && !(partial_checkout && shared)
        {
            for name in target.stale()? {
                problems.push(format!(
                    "{lockfile} locks skill {name}, which is no longer declared that way"
                ));
            }
        }
    }
    Ok(problems)
}

/// Put the skill at `pin`, or at what its entry names now, into the store.
/// A copy already there is kept unless `expected` says it is not the one
/// wanted.
async fn fetch(
    declaration: &Declaration,
    pin: Option<Pin>,
    cutoff: Option<Timestamp>,
    expected: Option<&str>,
    pr: &dyn SingleReport,
) -> Result<Fetched> {
    let resolves = pin.is_none();
    let pin = match pin {
        Some(pin) => pin,
        None => declaration.resolve(cutoff, None, Some(pr)).await?,
    };
    let fetched = fetch_upstream(declaration, &pin, expected, pr).await?;
    let fetched = declaration.alter(fetched, pr)?;
    // Remembered only once the skill is there, so a branch that did not hold
    // it yet is asked again. A lockfile's commit says nothing about where the
    // branch is, so it is not remembered.
    if resolves {
        declaration.remember(&pin, false)?;
    }
    Ok(fetched)
}

/// Put the files upstream has at `pin` into the store, without the entry's
/// changes.
async fn fetch_upstream(
    declaration: &Declaration,
    pin: &Pin,
    expected: Option<&str>,
    pr: &dyn SingleReport,
) -> Result<Fetched> {
    let repo = declaration.decl.repo();
    let path = declaration.path();
    let commit = pin.commit.clone();
    let dest = declaration.skill_dir(&commit);
    let fetched = {
        let _lock = store_lock(&dest).lock()?;
        let kept = declaration
            .stored(pin)
            .filter(|f| expected.is_none_or(|e| e == f.checksum));
        match kept {
            Some(fetched) => fetched,
            None => {
                // Built beside its final place and moved there whole, so a
                // half-fetched skill never passes for a finished one.
                let staging = packslip::staging_dir(&dest)?;
                let built = async {
                    let dir = skills::dir_in_repo(&path);
                    match declaration.origin()? {
                        Origin::GitHub { api_url, .. } => {
                            let source = packslip::RepoCommit {
                                api_url: &api_url,
                                repo,
                                commit: &commit,
                            };
                            // A checksum the lockfile already had is what
                            // files that are not from GitHub are held to.
                            let locked = |dir: &Path| {
                                let found = tree_digest(dir)?;
                                ensure!(
                                    expected == Some(found.as_str()),
                                    "its files are {found}, not the ones locked"
                                );
                                Ok(())
                            };
                            let check: Option<packslip::SkillCheck> = expected
                                .is_some()
                                .then_some(&locked as packslip::SkillCheck);
                            packslip::fetch_skill_dir(source, dir, &staging, pr, check).await?;
                        }
                        Origin::Git(git) => git.fetch_dir(&commit, dir, &staging, pr).await?,
                    }
                    ensure!(
                        staging.join("SKILL.md").is_file(),
                        "{} at {commit} holds no SKILL.md",
                        match dir {
                            "" => format!("the root of {repo}"),
                            _ => format!("{path} in {repo}"),
                        }
                    );
                    let checksum = tree_digest(&staging)?;
                    let sources = sources_digest(&staging)?;
                    // checked here, so that refused files never reach a
                    // directory a link may name
                    if let Some(expected) = expected.filter(|e| *e != checksum) {
                        return Err(Mismatch {
                            commit: commit.clone(),
                            found: checksum,
                            expected: expected.to_string(),
                        }
                        .into());
                    }
                    Ok((checksum, sources))
                }
                .await;
                let checksum = put_in_store(&staging, &dest, built, &declaration.name)?;
                Fetched {
                    pin: pin.clone(),
                    checksum,
                    dir: dest.clone(),
                }
            }
        }
    };
    Ok(fetched)
}

/// [`warn_drift`] for a skill that a bump moved to a commit that was already
/// known, so that nothing is left to upgrade.
async fn warn_bumped(declaration: &Declaration, pin: &Pin) {
    let Some((was, _)) = declaration.was.as_ref().filter(|(was, _)| !was.same(pin)) else {
        return;
    };
    let pr = MultiProgressReport::get().add(&format!("skill {}", declaration.name));
    warn_drift(declaration, Some(was), pin, pr.as_ref()).await;
    pr.finish();
}

/// Warn when upstream changed, between `old` and `new`, a key that the entry's
/// frontmatter changes override. The copy it links would not show that, so this
/// is the one notice. `new` must be in the store. It stops nothing: an old
/// commit that cannot be fetched only leaves the two uncompared.
async fn warn_drift(
    declaration: &Declaration,
    old: Option<&Pin>,
    new: &Pin,
    pr: &dyn SingleReport,
) {
    let Some(old) = old.filter(|old| !old.commit.eq_ignore_ascii_case(&new.commit)) else {
        return;
    };
    if !declaration.decl.changes_frontmatter() {
        return;
    }
    let name = &declaration.name;
    let found = async {
        // Putting a fresh copy in its place would change what other projects'
        // links point to, which a comparison has no business doing.
        ensure!(
            declaration.stored(old).is_some() || !declaration.skill_dir(&old.commit).exists(),
            "the stored copy of {} was changed",
            old.label()
        );
        let before = fetch_upstream(declaration, old, None, pr).await?;
        let after = declaration
            .stored(new)
            .ok_or_else(|| err!("{} is not in the store", new.label()))?;
        let before = file::read_to_string(before.dir.join("SKILL.md"))?;
        let after = file::read_to_string(after.dir.join("SKILL.md"))?;
        frontmatter::drift(&before, &after, &declaration.decl)
    }
    .await;
    let found = match found {
        Ok(found) => found,
        Err(err) => {
            warn!(
                "could not check what upstream changed in the frontmatter of skill {name}: {err:#}"
            );
            return;
        }
    };
    let not_set = || "(not set)".to_string();
    for drift in found {
        warn!(
            "skill {name}: upstream changed `{}`, which `{}` in {} overrides ({} -> {})\n  was: {}\n  now: {}",
            drift.key,
            drift.setting,
            display_path(&declaration.config),
            old.label(),
            new.label(),
            drift.old.unwrap_or_else(not_set),
            drift.new.unwrap_or_else(not_set),
        );
    }
}

/// Move the skill built in `staging` to `dest` in the store, with the digests
/// `built` holds of its files and of them without caches, and return the
/// first. A changed copy at `dest` is set aside.
fn put_in_store(
    staging: &Path,
    dest: &Path,
    built: Result<(String, String)>,
    name: &str,
) -> Result<String> {
    let (built, checksum, sources) = match built {
        Ok((checksum, sources)) => (Ok(()), checksum, sources),
        Err(err) => (Err(err), String::new(), String::new()),
    };
    // Written before anything moves, so that failing to leaves a changed copy
    // where it is. What is built there is always the same, so it is as true
    // of the copy being replaced.
    if built.is_ok() {
        file::write_atomic(sources_digest_file(dest), &sources)?;
    }
    if built.is_ok()
        && let Some(aside) = set_aside(dest)?
    {
        warn!(
            "skill {name} was changed after mise fetched it; moved the changed files to {}",
            display_path(&aside)
        );
    }
    // The digest is gone while the files are swapped, so an interrupted run
    // leaves none that speaks for other files.
    let digest = digest_file(dest);
    if built.is_ok() && digest.exists() {
        file::remove_file(&digest)?;
    }
    packslip::into_place(staging, dest, built)?;
    file::write_atomic(digest, &checksum)?;
    write_protect(dest);
    Ok(checksum)
}

/// The digest of the finished skill at `dir`: one that holds SKILL.md and has
/// the digest of what was written recorded beside it, where nothing an agent
/// writes into the skill changes it. Every project links the same copy, so one
/// whose files no longer have that digest is not the skill.
fn finished_digest(dir: &Path) -> Option<String> {
    if !dir.join("SKILL.md").is_file() {
        return None;
    }
    let checksum = recorded_digest(dir)?;
    is_intact(dir, &checksum).then_some(checksum)
}

/// A path under a skill with `/` between its parts, on every platform.
fn slashed(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .join("/")
}

/// Copy the skill at `from` to `to`, leaving out the caches it gained and what
/// `exclude` matches, with files that can be written, so that patches can
/// change them.
fn copy_skill(from: &Path, to: &Path, exclude: &Exclude) -> Result<()> {
    file::create_dir_all(to)?;
    for entry in walkdir::WalkDir::new(from).min_depth(1) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(from)?;
        let name = slashed(rel);
        // a directory is made with its first file, so none is left empty
        if !entry.file_type().is_file() || is_left_behind(&name) {
            continue;
        }
        if exclude.is_excluded(&name) {
            continue;
        }
        copy_file(entry.path(), &to.join(rel))?;
    }
    Ok(())
}

/// Copy one file of a skill, making its directory, so that it can be written.
fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        file::create_dir_all(parent)?;
    }
    file::copy(from, to)?;
    make_writable(to)
}

#[cfg(unix)]
fn make_writable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::metadata(path)?.permissions().mode();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200))?;
    Ok(())
}

/// Only Unix stores skills read-only, as [`write_protect`] says.
#[cfg(not(unix))]
fn make_writable(_path: &Path) -> Result<()> {
    Ok(())
}

/// The lock on `path` in the store, kept beside it: runs that share the data
/// directory need not share a cache directory.
fn store_lock(path: &Path) -> LockFile {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    LockFile::at(&path.with_file_name(format!(".{name}.lock")))
}

/// `config` with the links in its directory resolved, so that a file found
/// through a linked home or config directory has one name. The file keeps its
/// own name: one linked from a dotfiles checkout is named where it is listed.
fn config_key(config: &Path) -> PathBuf {
    let (Some(dir), Some(name)) = (config.parent(), config.file_name()) else {
        return config.to_path_buf();
    };
    match dunce::canonicalize(dir) {
        Ok(dir) => dir.join(name),
        Err(_) => config.to_path_buf(),
    }
}

/// The names an older mise gave `config`: as found now, and as global,
/// override or system config discovery lists it, the way it is found from
/// another directory. A config found from the current directory is named
/// through its real path already.
fn config_spellings(config: &Path) -> Vec<PathBuf> {
    crate::remove_by!("2027.12.0", "skill-resolution-config-as-found");
    std::iter::once(config.to_path_buf())
        .chain(crate::config::discovered_global_spelling(config))
        .unique()
        .collect()
}

/// The record at `path`, or else what an older mise remembered in one of
/// `older`, under a config path spelled another way. That is copied to
/// `path`, unless another run is writing there: `remember` asks for this
/// while it holds the lock on `path`. The copy need not reach the disk, as
/// the record it copies is still there to read.
fn read_resolution(path: &Path, older: impl FnOnce() -> Vec<PathBuf>) -> Option<String> {
    if let Ok(record) = file::read_to_string(path) {
        return Some(record);
    }
    crate::remove_by!("2027.12.0", "skill-resolution-config-as-found");
    let (found, record) = older()
        .into_iter()
        .filter(|found| found != path)
        .find_map(|found| Some((found.clone(), file::read_to_string(&found).ok()?)))?;
    if let Ok(Some(_lock)) = store_lock(path).try_lock()
        && !path.exists()
        && let Err(err) = file::write_atomic_unsynced(path, &record)
    {
        debug!("could not copy {}: {err:#}", display_path(&found));
    }
    Some(record)
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bump_keeps_the_precision_of_a_version() {
        assert_eq!(
            bump_release_version("2.12", "v2.17.0").as_deref(),
            Some("2.17")
        );
        assert_eq!(bump_release_version("2", "v3.1.0").as_deref(), Some("3"));
        assert_eq!(
            bump_release_version("2.12.1", "2.17.0").as_deref(),
            Some("2.17.0")
        );
        assert_eq!(
            bump_release_version("v2.12", "v2.17.0").as_deref(),
            Some("v2.17")
        );
        // already on the line, never older, and no version to bump
        assert_eq!(bump_release_version("2", "v2.17.0"), None);
        assert_eq!(bump_release_version("3.1", "v2.17.0"), None);
        assert_eq!(bump_release_version("latest", "v2.17.0"), None);
        assert_eq!(bump_release_version("2.12", "cli@2.17.0"), None);
    }

    #[test]
    fn a_pin_reads_what_it_recorded() {
        let commit = "0fcd81954543cce79e4777fda01ad3d32872efcf".to_string();
        for tag in [None, Some("v2.0.0".to_string())] {
            let pin = Pin {
                commit: commit.clone(),
                tag,
            };
            assert_eq!(Pin::parse(&pin.record()), Some(pin));
        }
        assert_eq!(Pin::parse("not a commit\nv2.0.0"), None);
    }

    #[test]
    fn only_a_listed_enterprise_host_has_an_api() {
        let listed = ["GHE.example.com.".to_string(), "corp.ghe.com".to_string()];
        let api_url = |host| enterprise_api_url(host, &listed);
        assert_eq!(
            api_url("ghe.example.com").as_deref(),
            Some("https://ghe.example.com/api/v3")
        );
        assert_eq!(
            api_url("corp.ghe.com").as_deref(),
            Some("https://api.corp.ghe.com")
        );
        assert_eq!(api_url("other.example.com"), None);
    }

    #[test]
    fn a_tree_digest_covers_names_and_contents() {
        let digest = |files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            for (name, content) in files {
                let path = dir.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
            tree_digest(dir.path()).unwrap()
        };
        let base = digest(&[("SKILL.md", "a"), ("refs/x.md", "b")]);
        assert_eq!(base, digest(&[("refs/x.md", "b"), ("SKILL.md", "a")]));
        assert_ne!(base, digest(&[("SKILL.md", "a"), ("refs/x.md", "c")]));
        assert_ne!(base, digest(&[("SKILL.md", "a"), ("refs/y.md", "b")]));
        assert_ne!(base, digest(&[("SKILL.md", "a")]));
    }

    #[test]
    fn a_changed_skill_is_set_aside() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pdf");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("SKILL.md"), "a").unwrap();
        std::fs::write(digest_file(&dir), tree_digest(&dir).unwrap()).unwrap();
        assert!(!is_edited(&dir));

        std::fs::create_dir_all(dir.join("scripts/__pycache__")).unwrap();
        std::fs::write(dir.join("scripts/__pycache__/x.pyc"), "x").unwrap();
        std::fs::write(dir.join(".DS_Store"), "x").unwrap();
        assert!(!is_edited(&dir));
        assert_eq!(set_aside(&dir).unwrap(), None);

        std::fs::write(dir.join("SKILL.md"), "b").unwrap();
        assert!(is_edited(&dir));
        let first = set_aside(&dir).unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(first.join("SKILL.md")).unwrap(),
            "b"
        );
        assert!(!dir.exists());

        // a second change does not overwrite the first one kept
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "c").unwrap();
        let second = set_aside(&dir).unwrap().unwrap();
        assert_ne!(first, second);
        assert!(first.join("SKILL.md").is_file());
    }

    #[test]
    fn no_two_names_share_a_digest_file() {
        // names that may be kept side by side, as skills of one directory
        let names = ["foo", "foo.sources", "foo.blake3", "foo.blake3-sources"];
        let files: Vec<_> = names
            .iter()
            .map(|name| Path::new("store").join(name))
            .flat_map(|dir| [digest_file(&dir), sources_digest_file(&dir)])
            .collect();
        assert_eq!(files.iter().unique().count(), files.len(), "{files:?}");
    }

    #[test]
    fn new_caches_beside_shipped_ones_are_not_a_change() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pdf");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "a").unwrap();
        std::fs::write(dir.join(".DS_Store"), "shipped").unwrap();
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        std::fs::write(dir.join("__pycache__/shipped.pyc"), "x").unwrap();
        let recorded = tree_digest(&dir).unwrap();
        std::fs::write(digest_file(&dir), &recorded).unwrap();
        std::fs::write(sources_digest_file(&dir), sources_digest(&dir).unwrap()).unwrap();

        std::fs::write(dir.join("__pycache__/new.pyc"), "x").unwrap();
        assert!(!is_edited(&dir));
        std::fs::write(dir.join("SKILL.md"), "b").unwrap();
        assert!(is_edited(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_added_to_a_skill_is_a_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("SKILL.md"), "a").unwrap();
        let recorded = tree_digest(dir.path()).unwrap();
        assert!(is_intact(dir.path(), &recorded));
        std::os::unix::fs::symlink("SKILL.md", dir.path().join("other.md")).unwrap();
        assert!(!is_intact(dir.path(), &recorded));
    }

    #[cfg(unix)]
    #[test]
    fn a_config_has_one_name_through_a_linked_home() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("var/home/me/.config/mise");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("config.toml"), "").unwrap();
        std::os::unix::fs::symlink("var/home", root.path().join("home")).unwrap();
        let linked = root.path().join("home/me/.config/mise/config.toml");
        let real = real.canonicalize().unwrap().join("config.toml");
        assert_eq!(config_key(&linked), real);
        assert_eq!(config_key(&real), real);
        // a config file linked from a dotfiles checkout keeps its own name
        std::fs::rename(&real, root.path().join("config.toml")).unwrap();
        std::os::unix::fs::symlink(root.path().join("config.toml"), &real).unwrap();
        assert_eq!(config_key(&linked), real);
    }

    #[test]
    fn a_record_under_an_older_name_is_read_and_copied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new");
        let older = dir.path().join("old");
        std::fs::write(&older, "old").unwrap();
        let read = || read_resolution(&path, || vec![path.clone(), older.clone()]);
        assert_eq!(read().as_deref(), Some("old"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        // the record under the new name wins once there is one
        std::fs::write(&path, "new").unwrap();
        assert_eq!(read().as_deref(), Some("new"));
        assert_eq!(std::fs::read_to_string(&older).unwrap(), "old");
        std::fs::remove_file(&older).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read(), None);
    }

    #[test]
    fn a_record_is_not_copied_while_another_run_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new");
        let older = dir.path().join("old");
        std::fs::write(&older, "old").unwrap();
        let _held = store_lock(&path).lock().unwrap();
        assert_eq!(
            read_resolution(&path, || vec![older.clone()]).as_deref(),
            Some("old")
        );
        assert!(!path.exists());
    }

    #[test]
    fn the_store_is_locked_beside_what_it_guards() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join("refs");
        let _held = store_lock(&refs.join("0123")).lock().unwrap();
        let beside = refs.join(".0123.lock");
        assert!(LockFile::at(&beside).try_lock().unwrap().is_none());
    }
}
