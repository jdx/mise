//! Updates composer.lock, and the requirements in composer.json, with the
//! project's own Composer. It resolves copies of both files, without scripts,
//! plugins or an install, so nothing of the project's runs and a failed update
//! changes nothing.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use async_trait::async_trait;
use globset::{Glob, GlobSet, GlobSetBuilder};
use itertools::Itertools;
use jdx_err::{OptionExt, Result, WrapErr, bail, ensure};
use jiff::Timestamp;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::DepsUpgrade;
use super::planner::{Change, Plan, Planner, Takes, cutoff};
use super::tools::{self, Tools};
use crate::cli::upgrade_pr::links;

const MANIFEST: &str = "composer.json";
const LOCK: &str = "composer.lock";

/// The first Composer with `update --minimal-changes`.
const OLDEST: (u64, u64) = (2, 7);
/// The first Composer that can hold back young releases.
const COOLDOWN: (u64, u64) = (2, 11);

/// How often to resolve again without what turned out too new.
const ROUNDS: usize = 20;

pub(super) struct Composer;

#[async_trait(?Send)]
impl Planner for Composer {
    fn name(&self) -> &'static str {
        "composer"
    }

    fn title(&self) -> &'static str {
        "Update Composer dependencies"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: false,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(is_kept(root) && !Project::read(root)?.names().is_empty())
    }

    fn locks(&self, _root: &Path) -> Result<Vec<PathBuf>> {
        Ok(vec![LOCK.into()])
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts).await
    }

    async fn names(&self, root: &Path, _opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(Project::read(root)?.names())
    }
}

/// Whether the project has both files and shares them. A library often has Git
/// ignore its lockfile, and then a pull request cannot update it.
fn is_kept(root: &Path) -> bool {
    let walk = ignore::WalkBuilder::new(root)
        .hidden(false)
        .max_depth(Some(1))
        .build();
    let names = walk.filter_map(|entry| Some(entry.ok()?.file_name().to_owned()));
    let kept = names.filter(|name| name == MANIFEST || name == LOCK);
    if kept.count() == 2 {
        return true;
    }
    // Git keeps a file that was added before, or in spite of, the rule that
    // ignores it.
    let mut git = super::submodules::git(root);
    git.args(["ls-files", "--error-unmatch", "--", MANIFEST, LOCK]);
    let tracked = git.output();
    root.join(LOCK).is_file() && tracked.is_ok_and(|output| output.status.success())
}

/// A version as Composer orders them: up to four numbers, then a stability.
/// None stands for a branch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    numbers: [u64; 4],
    stability: Stability,
    step: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stability {
    Alpha,
    Beta,
    Rc,
    Stable,
    Patch,
}

fn version(text: &str) -> Option<Version> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^v?(\d+(?:\.\d+){0,3})(?:[._-]?(?:(stable|beta|b|rc|alpha|a|patch|pl|p)((?:[.-]?\d+)*))?)?(?:\+\S+)?$",
        )
        .unwrap()
    });
    let caps = VERSION.captures(text.trim())?;
    let mut numbers = [0; 4];
    for (number, part) in numbers.iter_mut().zip(caps[1].split('.')) {
        *number = part.parse().ok()?;
    }
    let stability = caps.get(2).map(|m| m.as_str().to_ascii_lowercase());
    let stability = match stability.as_deref() {
        Some("alpha" | "a") => Stability::Alpha,
        Some("beta" | "b") => Stability::Beta,
        Some("rc") => Stability::Rc,
        Some("patch" | "pl" | "p") => Stability::Patch,
        _ => Stability::Stable,
    };
    let step = caps.get(3).map_or("", |m| m.as_str());
    let step = step.split(['.', '-']).filter(|part| !part.is_empty());
    let step = step.map(|part| part.parse().ok());
    Some(Version {
        numbers,
        stability,
        step: step.collect::<Option<_>>()?,
    })
}

/// The first version of the series after the one `numbers` starts, where a
/// series shares the first `parts` of them.
fn next(numbers: [u64; 4], parts: usize) -> [u64; 4] {
    let mut next = [0; 4];
    next[..parts].copy_from_slice(&numbers[..parts]);
    next[parts - 1] = next[parts - 1].saturating_add(1);
    next
}

/// How many numbers `^` keeps of a version written with `written` of them.
fn caret_parts(numbers: [u64; 4], written: usize) -> usize {
    match numbers {
        [0, 0, ..] if written > 2 => 3,
        [0, ..] if written > 1 => 2,
        _ => 1,
    }
}

/// Whether Composer's `^` keeps a project on `old` from getting `new`.
fn breaking(old: &Version, new: &Version) -> bool {
    new.numbers >= next(old.numbers, caret_parts(old.numbers, 4))
}

/// A requirement with a single version in it, such as `^1.2`, `~1.2.3`, `1.2.*`
/// or `1.2.3`.
struct Single {
    op: String,
    v: String,
    numbers: [u64; 4],
    written: usize,
    any: String,
}

impl Single {
    fn parse(text: &str) -> Option<Self> {
        static SINGLE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^([\^~=]?\s*)(v?)(\d+(?:\.\d+){0,3})(\.[*xX])?$").unwrap()
        });
        let caps = SINGLE.captures(text.trim())?;
        let any = caps.get(4).map_or("", |m| m.as_str());
        // A range operator in front of a wildcard is not one version.
        if !any.is_empty() && !caps[1].is_empty() {
            return None;
        }
        Some(Self {
            op: caps[1].to_string(),
            v: caps[2].to_string(),
            numbers: version(&caps[3])?.numbers,
            written: caps[3].split('.').count(),
            any: any.to_string(),
        })
    }

    fn is_exact(&self) -> bool {
        self.any.is_empty() && !self.op.starts_with(['^', '~'])
    }

    fn allows(&self, version: &Version) -> bool {
        if self.is_exact() {
            return version.numbers == self.numbers && version.stability == Stability::Stable;
        }
        let parts = match self.op.chars().next() {
            Some('^') => caret_parts(self.numbers, self.written),
            Some('~') => (self.written - 1).max(1),
            _ => self.written,
        };
        version.numbers >= self.numbers && version.numbers < next(self.numbers, parts)
    }

    /// The requirement moved to the release `text`, in the same form.
    fn moved(&self, text: &str) -> Option<String> {
        let release = version(text)?;
        if release.stability != Stability::Stable {
            return None;
        }
        let number = match self.is_exact() {
            true => text.trim_start_matches(['v', 'V']).to_string(),
            false => release.numbers[..self.written].iter().join("."),
        };
        Some(format!("{}{}{number}{}", self.op, self.v, self.any))
    }
}

/// A package composer.lock holds.
#[derive(Clone, Debug, Deserialize)]
struct Locked {
    name: String,
    version: String,
    #[serde(default)]
    source: Option<Origin>,
    #[serde(default)]
    dist: Option<Origin>,
    #[serde(default)]
    require: Value,
    #[serde(default)]
    time: Option<String>,
    /// When the repository got it, which its author does not write.
    #[serde(default, rename = "published-time")]
    published: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Origin {
    r#type: String,
    url: String,
    reference: Option<String>,
}

impl Locked {
    /// The commit a branch is at, or the one a version was tagged on.
    fn reference(&self) -> Option<&str> {
        let origins = [&self.source, &self.dist];
        let mut references = origins
            .into_iter()
            .flatten()
            .filter_map(|origin| origin.reference.as_deref());
        references.next()
    }

    fn is_same(&self, other: &Self) -> bool {
        self.version == other.version && self.reference() == other.reference()
    }

    fn is_local(&self) -> bool {
        self.dist.as_ref().is_some_and(|dist| dist.r#type == "path")
    }

    /// Whether it is a branch, by the rule Composer has.
    fn is_branch(&self) -> bool {
        let version = self.version.to_ascii_lowercase();
        let version = version.split('#').next().unwrap_or_default();
        version.starts_with("dev-") || version.ends_with("-dev")
    }

    /// When it came out. For a branch there is only what its newest commit says,
    /// which can be long before it got there.
    fn date(&self) -> Option<Timestamp> {
        if self.is_branch() {
            return None;
        }
        let date = self.published.as_ref().or(self.time.as_ref())?;
        date.parse().ok()
    }

    fn requires(&self, name: &str) -> bool {
        let required = self.require.as_object();
        required.is_some_and(|all| all.keys().any(|key| key.eq_ignore_ascii_case(name)))
    }

    /// The page of its release on GitHub, where it is developed there.
    fn release(&self) -> Option<String> {
        let url = &self.source.as_ref()?.url;
        let repo = url.strip_prefix("https://github.com/")?;
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        version(&self.version)?;
        links::page(links::Source::GitHub, repo, &self.version)
    }
}

/// The packages in the text of a composer.lock, by lowercase name.
fn locked(text: &str) -> Result<BTreeMap<String, Locked>> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        packages: Vec<Locked>,
        #[serde(default, rename = "packages-dev")]
        dev: Option<Vec<Locked>>,
    }
    let lock: Lock = serde_json::from_str(text).wrap_err_with(|| format!("reading {LOCK}"))?;
    let packages = lock
        .packages
        .into_iter()
        .chain(lock.dev.unwrap_or_default());
    Ok(packages.map(|p| (p.name.to_ascii_lowercase(), p)).collect())
}

/// A requirement in composer.json, and where it is there, quotes included.
#[derive(Debug, Clone)]
struct Required {
    name: String,
    text: String,
    span: Range<usize>,
}

/// The packages composer.json requires, without PHP and its extensions.
fn required(text: &str) -> Result<Vec<Required>> {
    let doc: BTreeMap<String, &RawValue> =
        serde_json::from_str(text).wrap_err_with(|| format!("reading {MANIFEST}"))?;
    let mut required = vec![];
    for section in ["require", "require-dev"] {
        let Some(section) = doc.get(section) else {
            continue;
        };
        // PHP writes an empty table as [].
        let Ok(section) = serde_json::from_str::<BTreeMap<String, &RawValue>>(section.get()) else {
            continue;
        };
        for (name, raw) in section {
            let Ok(requirement) = serde_json::from_str::<String>(raw.get()) else {
                continue;
            };
            if !name.contains('/') {
                continue;
            }
            // RawValue borrows the original JSON including its quotes.
            let start = raw.get().as_ptr() as usize - text.as_ptr() as usize;
            required.push(Required {
                name: name.to_ascii_lowercase(),
                text: requirement,
                span: start..start + raw.get().len(),
            });
        }
    }
    Ok(required)
}

struct Project {
    manifest: String,
    lock: String,
    required: Vec<Required>,
    locked: BTreeMap<String, Locked>,
}

impl Project {
    fn read(root: &Path) -> Result<Self> {
        let read = |name: &str| {
            let path = root.join(name);
            let kind = path.symlink_metadata().map(|meta| meta.file_type());
            match kind {
                Ok(kind) if kind.is_file() => Ok(std::fs::read_to_string(&path)?),
                Ok(_) => bail!("{name} must be a regular file, not a symlink or directory"),
                Err(_) => bail!(
                    "composer needs {MANIFEST} and {LOCK} in {}; run `composer update` once to lock the project",
                    root.display()
                ),
            }
        };
        let (manifest, lock) = (read(MANIFEST)?, read(LOCK)?);
        Ok(Self {
            required: required(&manifest)?,
            locked: locked(&lock)?,
            manifest,
            lock,
        })
    }

    fn names(&self) -> BTreeSet<String> {
        self.locked.keys().cloned().collect()
    }

    /// What `extra.symfony.require` says, for a project whose packages Symfony's
    /// Composer plugin holds to it. mise runs no plugins.
    fn symfony(&self) -> Option<Symfony> {
        let doc: Value = serde_json::from_str(&self.manifest).unwrap_or_default();
        let limit = doc["extra"]["symfony"]["require"].as_str()?;
        let first = |part: &str| {
            let mut numbers = part.split(|c: char| !c.is_ascii_digit());
            numbers.find_map(|n| n.parse().ok())
        };
        let has_plugin = self.locked.contains_key("symfony/flex");
        has_plugin.then(|| Symfony {
            limit: limit.to_string(),
            single: Single::parse(limit),
            major: limit.split('|').filter_map(first).max().unwrap_or_default(),
        })
    }

    /// The constraints that keep the packages of Symfony to that version.
    fn with_symfony(&self) -> Vec<String> {
        let Some(symfony) = self.symfony() else {
            return vec![];
        };
        let locked = self.locked.iter();
        let held = locked.filter(|(name, locked)| symfony.holds(name, &locked.version));
        held.map(|(name, locked)| symfony.with(name, Some(locked)))
            .collect()
    }

    /// The constraints for packages of Symfony that `resolved` adds or moves to a
    /// version that is not allowed.
    fn with_new_symfony(&self, resolved: &BTreeMap<String, Locked>) -> Vec<String> {
        let Some(symfony) = self.symfony() else {
            return vec![];
        };
        let new = resolved.iter().filter(|(name, locked)| {
            let old = self.locked.get(*name);
            old.is_none_or(|old| !old.is_same(locked))
                && symfony.holds(name, &locked.version)
                && !symfony.allows(&locked.version)
        });
        new.map(|(name, _)| symfony.with(name, self.locked.get(name)))
            .collect()
    }
}

/// The version that the packages of Symfony are held to.
struct Symfony {
    limit: String,
    /// None for a limit in several parts, which only Composer can read.
    single: Option<Single>,
    /// The highest first number of its parts.
    major: u64,
}

impl Symfony {
    fn allows(&self, text: &str) -> bool {
        let single = self.single.as_ref().zip(version(text));
        single.is_some_and(|(single, version)| single.allows(&version))
    }

    /// Whether the package is one it is for. Symfony has others with numbers of
    /// their own, which are far below those of the versions it has now.
    fn holds(&self, name: &str, text: &str) -> bool {
        let Some(version) = version(text).filter(|_| is_symfony(name)) else {
            return false;
        };
        version.numbers[0] >= 5 || self.major < 5 && self.allows(text)
    }

    /// The constraint for a package that is at `locked` now. As with the plugin, it
    /// can always stay there: composer.json can require one that is not allowed.
    fn with(&self, name: &str, locked: Option<&Locked>) -> String {
        match locked.filter(|locked| !self.allows(&locked.version)) {
            Some(locked) => format!("{name}:{} || {}", self.limit, locked.version),
            None => format!("{name}:{}", self.limit),
        }
    }
}

/// Whether `name` can be a package that Symfony holds to one version. The two that
/// are left out have numbers as high, and are not on its list.
fn is_symfony(name: &str) -> bool {
    name.starts_with("symfony/") && !matches!(name, "symfony/phpunit-bridge" | "symfony/models-dev")
}

/// A requirement `--bump` raises.
#[derive(Debug, Clone)]
struct Raise {
    from: Required,
    to: String,
    breaking: bool,
}

/// The files as Composer leaves them.
struct Resolved {
    manifest: String,
    lock: String,
    locked: BTreeMap<String, Locked>,
}

struct Update<'a> {
    root: &'a Path,
    opts: &'a DepsUpgrade,
    project: Project,
    tools: Tools,
    excluded: GlobSet,
    exempt: GlobSet,
    deadline: Option<Timestamp>,
    /// A Composer home that lists the packages of `exempt`.
    home: Option<(tempfile::TempDir, String)>,
}

/// Why an update that Composer could look for does not exist.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Conflict(String);

/// Whether `err` says that no versions fit together, and not that Composer
/// could not tell, such as when a repository does not answer.
fn is_conflict(err: &jdx_err::Report) -> bool {
    /// About a `--with` that leaves nothing of a requirement, found before
    /// Composer looks for versions.
    const APART: &str = "must be a subset of the constraint in your composer.json";
    let failed = err.downcast_ref::<tools::Failed>();
    // 2 is what Composer calls ERROR_DEPENDENCY_RESOLUTION_FAILED.
    let conflict = failed.is_some_and(|f| f.status.code() == Some(2) || f.said.contains(APART));
    conflict || err.is::<Conflict>()
}

fn globs(names: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for name in names {
        set.add(Glob::new(&name.to_ascii_lowercase())?);
    }
    Ok(set.build()?)
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let project = Project::read(root)?;
    if opts.pr && !is_kept(root) {
        bail!("Git ignores {LOCK}, so a pull request cannot update it");
    }
    for name in &opts.package {
        if !project.locked.contains_key(&name.to_ascii_lowercase()) {
            bail!("{LOCK} has no package {name}");
        }
    }
    let mut update = Update {
        root,
        opts,
        tools: Tools::load(opts.pr).await?,
        excluded: globs(&opts.exclude_package)?,
        exempt: globs(&opts.age_exclude)?,
        deadline: cutoff(opts)?.filter(|cutoff| *cutoff < crate::duration::process_now()),
        home: None,
        project,
    };
    if update.selected().is_empty() {
        return Ok(Plan::default());
    }
    update.check_version()?;
    if update.deadline.is_some() && !opts.age_exclude.is_empty() {
        update.home = Some(update.exempting_home()?);
    }
    update.plan()
}

impl Update<'_> {
    /// The packages to update, by lowercase name.
    fn selected(&self) -> BTreeSet<String> {
        let named = |name: &String| {
            let mut packages = self.opts.package.iter();
            self.opts.package.is_empty() || packages.any(|p| p.eq_ignore_ascii_case(name))
        };
        let names = self.project.locked.keys();
        names
            .filter(|name| named(name) && !self.excluded.is_match(name.as_str()))
            .cloned()
            .collect()
    }

    fn command(&self, manifest: &Path) -> Result<Command> {
        let mut cmd = self.tools.command("composer", self.root).wrap_err(
            "Composer is not installed; add it with `mise use composer`, and PHP to run it",
        )?;
        for key in [
            "COMPOSER_NO_DEV",
            "COMPOSER_MINIMAL_CHANGES",
            "COMPOSER_PREFER_LOWEST",
            "COMPOSER_WITH_DEPENDENCIES",
            "COMPOSER_WITH_ALL_DEPENDENCIES",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("COMPOSER", manifest).args([
            "--no-interaction",
            "--no-ansi",
            "--no-plugins",
            "--no-scripts",
        ]);
        if let Some(deadline) = self.deadline {
            let now = crate::duration::process_now();
            let seconds = crate::duration::elapsed_seconds_ceil(deadline, now);
            cmd.env("COMPOSER_POLICY", "1")
                .env("COMPOSER_POLICY_COOLDOWN_BLOCK", "1")
                .env("COMPOSER_POLICY_COOLDOWN_PERIOD", seconds.to_string())
                .env_remove("COMPOSER_NO_BLOCKING")
                .env_remove("COMPOSER_NO_SECURITY_BLOCKING");
        } else if self.opts.minimum_release_age.is_some() {
            cmd.env("COMPOSER_POLICY_COOLDOWN_PERIOD", "0");
        }
        if let Some((home, cache)) = &self.home {
            cmd.env("COMPOSER_HOME", home.path())
                .env("COMPOSER_CACHE_DIR", cache);
        }
        Ok(cmd)
    }

    fn check_version(&self) -> Result<()> {
        let mut cmd = self.command(&self.root.join(MANIFEST))?;
        let output = tools::run(cmd.arg("--version"), "composer --version")?;
        let text = String::from_utf8_lossy(&output.stdout);
        let found = release(&text).ok_or_else(|| {
            jdx_err::err!("cannot read the version of Composer in {:?}", text.trim())
        })?;
        let needs = |(major, minor): (u64, u64), what: &str| {
            ensure!(
                found >= (major, minor),
                "{what} needs Composer {major}.{minor} or newer, and this is {}.{}",
                found.0,
                found.1
            );
            Ok(())
        };
        needs(OLDEST, "updating composer.lock")?;
        if self.deadline.is_some() {
            needs(COOLDOWN, "a minimum release age for composer")?;
        }
        Ok(())
    }

    /// A copy of the user's Composer home that exempts the packages
    /// `--age-exclude` names. composer.json is not the place for it: its policy
    /// is part of the hash the lock has.
    fn exempting_home(&self) -> Result<(tempfile::TempDir, String)> {
        let ask = |key: &str| -> Result<String> {
            let mut cmd = self.command(&self.root.join(MANIFEST))?;
            let output = tools::run(cmd.args(["config", "--global", key]), "composer config")?;
            Ok(String::from_utf8(output.stdout)?.trim().to_string())
        };
        let (home, cache) = (PathBuf::from(ask("home")?), ask("cache-dir")?);
        let dir = super::private_tempdir()?;
        let read = |name: &str| -> Result<Option<String>> {
            let path = home.join(name);
            Ok(path
                .exists()
                .then(|| std::fs::read_to_string(&path))
                .transpose()?)
        };
        if let Some(auth) = read("auth.json")? {
            std::fs::write(dir.path().join("auth.json"), auth)?;
        }
        let config = read("config.json")?.unwrap_or_else(|| "{}".into());
        let mut config: Value =
            serde_json::from_str(&config).wrap_err("reading Composer's own config.json")?;
        exempt(&mut config, &self.opts.age_exclude);
        std::fs::write(
            dir.path().join("config.json"),
            serde_json::to_string(&config)?,
        )?;
        Ok((dir, cache))
    }

    /// Resolves copies of the files with `raises`, updating `names`. With
    /// `others`, the packages those need change too, but no more than they must,
    /// and not the ones in `held`.
    fn attempt(
        &self,
        raises: &[Raise],
        names: &BTreeSet<String>,
        held: &BTreeSet<String>,
        others: bool,
    ) -> Result<Resolved> {
        let mut with = self.project.with_symfony();
        loop {
            let resolved = self.attempt_with(raises, names, held, others, &with)?;
            let mut more = self.project.with_new_symfony(&resolved.locked);
            more.retain(|constraint| !with.contains(constraint));
            if more.is_empty() {
                return Ok(resolved);
            }
            with.extend(more);
        }
    }

    fn attempt_with(
        &self,
        raises: &[Raise],
        names: &BTreeSet<String>,
        held: &BTreeSet<String>,
        others: bool,
        with: &[String],
    ) -> Result<Resolved> {
        let dir = super::private_tempdir()?;
        let (manifest, lock) = (dir.path().join(MANIFEST), dir.path().join(LOCK));
        let raised = with_raises(&self.project.manifest, raises)?;
        std::fs::write(&manifest, without_own_bump(&raised)?)?;
        std::fs::write(&lock, &self.project.lock)?;
        // Composer looks for the project's logins next to composer.json.
        let auth = self.root.join("auth.json");
        if auth.is_file() {
            std::fs::copy(auth, dir.path().join("auth.json"))?;
        }
        let mut cmd = self.command(&manifest)?;
        cmd.args(["update", "--no-install", "--no-progress", "--no-audit"]);
        let mut with = with.to_vec();
        if others {
            cmd.args(["--with-all-dependencies", "--minimal-changes"]);
            let kept = self.project.locked.iter();
            let kept = kept.filter(|(name, locked)| {
                (held.contains(*name) || self.excluded.is_match(name.as_str()))
                    && version(&locked.version).is_some()
            });
            with.extend(kept.map(|(name, locked)| format!("{name}:{}", locked.version)));
        }
        cmd.args(with.iter().map(|with| format!("--with={with}")));
        tools::run(cmd.arg("--").args(names), "composer update")?;
        let lock = std::fs::read_to_string(lock)?;
        Ok(Resolved {
            locked: locked(&lock)?,
            manifest: raised,
            lock,
        })
    }

    fn resolve(&self, raises: &[Raise], held: &BTreeSet<String>) -> Result<Resolved> {
        let names: BTreeSet<_> = self.selected().difference(held).cloned().collect();
        if names.is_empty() {
            return Ok(Resolved {
                manifest: self.project.manifest.clone(),
                lock: self.project.lock.clone(),
                locked: self.project.locked.clone(),
            });
        }
        let all = names.len() == self.project.locked.len();
        match self.attempt(raises, &names, held, false) {
            // The new version can need newer ones of packages that were not
            // asked for.
            Err(err) if !raises.is_empty() && !all && is_conflict(&err) => {
                debug!("trying with the packages those need: {err:#}");
                let resolved = self.attempt(raises, &names, held, true)?;
                // A branch cannot be asked for by its commit.
                let late = self
                    .moved(&resolved)
                    .find(|(name, ..)| held.contains(*name));
                if let Some((name, ..)) = late {
                    bail!(Conflict(format!("it needs another version of {name}")));
                }
                // Those with a breaking update of their own get it on their own.
                let surprise = self.moved(&resolved).find(|(name, old, new)| {
                    !names.contains(*name) && self.is_breaking(name, old, new)
                });
                if let Some((name, ..)) = surprise
                    && !raises.iter().any(|raise| raise.breaking)
                {
                    bail!(Conflict(format!("it needs a breaking update of {name}")));
                }
                Ok(resolved)
            }
            result => result,
        }
    }

    /// The packages that are at another version or commit.
    fn moved<'b>(
        &'b self,
        resolved: &'b Resolved,
    ) -> impl Iterator<Item = (&'b String, &'b Locked, &'b Locked)> {
        resolved.locked.iter().filter_map(|(name, new)| {
            let old = self.project.locked.get(name)?;
            (!old.is_same(new)).then_some((name, old, new))
        })
    }

    /// Whether an update can break the project. One of a package that only other
    /// packages require comes with theirs, and is no update to decide on.
    fn is_breaking(&self, name: &str, old: &Locked, new: &Locked) -> bool {
        let versions = version(&old.version).zip(version(&new.version));
        self.project.required.iter().any(|r| r.name == name)
            && versions.is_some_and(|(old, new)| breaking(&old, &new))
    }

    /// Whether a release is too new to take, or has no date to tell.
    fn is_young(&self, name: &str, locked: &Locked) -> bool {
        self.deadline.is_some_and(|deadline| {
            !locked.is_local()
                && !self.exempt.is_match(name)
                && locked.date().is_none_or(|date| date > deadline)
        })
    }

    /// The packages to leave alone, for what `resolved` has that the release age
    /// does not allow. Composer checks that too, but not for branches, releases
    /// without a date, and packages the project has it ignore. It also takes a
    /// young release back that the project has already, which stays.
    fn too_new(&self, resolved: &Resolved) -> Result<BTreeSet<String>> {
        if self.deadline.is_none() {
            return Ok(BTreeSet::new());
        }
        let mut late = BTreeSet::new();
        for (name, new) in &resolved.locked {
            let old = self.project.locked.get(name);
            if old.is_some_and(|old| old.is_same(new)) {
                continue;
            }
            let back = old.is_some_and(|old| {
                let versions = version(&old.version).zip(version(&new.version));
                versions.is_some_and(|(old, new)| new < old) && self.is_young(name, old)
            });
            if !back && !self.is_young(name, new) {
                continue;
            }
            if old.is_some() {
                late.insert(name.clone());
                continue;
            }
            // A package the update adds goes with what brings it, which can be
            // others that it adds.
            let mut bringing = BTreeSet::from([name]);
            loop {
                let known = bringing.len();
                let users = resolved.locked.iter().filter(|(user, locked)| {
                    let is_added = !self.project.locked.contains_key(*user);
                    is_added && bringing.iter().any(|name| locked.requires(name))
                });
                let users = users.map(|(user, _)| user).collect_vec();
                bringing.extend(users);
                if bringing.len() == known {
                    break;
                }
            }
            let users = self
                .moved(resolved)
                .filter(|(.., new)| bringing.iter().any(|name| new.requires(name)));
            let users = users.map(|(user, ..)| user.clone()).collect_vec();
            ensure!(
                !users.is_empty(),
                "the update adds {name} {}, which is newer than the minimum release age allows",
                new.version
            );
            late.extend(users);
        }
        Ok(late)
    }

    /// The requirements that keep out a newer release, with the ones that wait
    /// for the release age.
    fn raises(&self, selected: &BTreeSet<String>) -> Result<(Vec<Raise>, BTreeSet<String>)> {
        #[derive(Deserialize)]
        struct Shown {
            #[serde(default)]
            locked: Vec<Latest>,
        }
        #[derive(Deserialize)]
        struct Latest {
            name: String,
            #[serde(default)]
            latest: String,
            #[serde(default, rename = "latest-status")]
            status: String,
        }
        let mut cmd = self.command(&self.root.join(MANIFEST))?;
        cmd.args(["show", "--locked", "--latest", "--direct", "--format=json"]);
        let output = tools::run(&mut cmd, "composer show")?;
        let shown: Shown = serde_json::from_slice(&output.stdout)
            .wrap_err("reading what composer show printed")?;
        let latest: BTreeMap<_, _> = shown
            .locked
            .into_iter()
            .map(|latest| (latest.name.to_ascii_lowercase(), latest))
            .collect();
        let (mut raises, mut waiting) = (vec![], BTreeSet::new());
        for required in &self.project.required {
            let name = &required.name;
            let (Some(latest), Some(locked), Some(single)) = (
                latest.get(name).filter(|_| selected.contains(name)),
                self.project.locked.get(name),
                Single::parse(&required.text),
            ) else {
                continue;
            };
            let (Some(old), Some(new)) = (version(&locked.version), version(&latest.latest)) else {
                continue;
            };
            if new <= old || single.allows(&new) {
                continue;
            }
            if latest.status == "cooldown" {
                waiting.insert(name.clone());
                continue;
            }
            if let Some(to) = single.moved(&latest.latest) {
                raises.push(Raise {
                    from: required.clone(),
                    to,
                    breaking: breaking(&old, &new),
                });
            }
        }
        Ok((raises, waiting))
    }

    /// The ones of `raises` that other packages leave room for. Often a single one
    /// is in the way of the rest, which can need each other. Otherwise, each is
    /// added to the ones before it.
    fn fitting(&self, raises: Vec<Raise>, held: &BTreeSet<String>) -> Result<Vec<Raise>> {
        let keeping = |raise: &Raise, err: jdx_err::Report| {
            let Required { name, text, .. } = &raise.from;
            warn!("keeping {name} {text}: other packages do not allow a newer one");
            debug!("{err:#}");
        };
        if raises.len() > 2 {
            for at in 0..raises.len() {
                let mut rest = raises.clone();
                let one = rest.remove(at);
                match self.resolve(&rest, held) {
                    Ok(_) => {
                        keeping(&one, jdx_err::err!("the others fit without it"));
                        return Ok(rest);
                    }
                    Err(err) if !is_conflict(&err) => return Err(err),
                    Err(_) => {}
                }
            }
        }
        let mut fitting: Vec<Raise> = vec![];
        let mut kept = vec![];
        for raise in raises {
            let mut next = fitting.clone();
            next.push(raise);
            match self.resolve(&next, held) {
                Ok(_) => fitting = next,
                Err(err) if !is_conflict(&err) => return Err(err),
                Err(err) => kept.extend(next.pop().map(|raise| (raise, err))),
            }
        }
        if fitting.is_empty() {
            // What fails without them too is not about them.
            self.resolve(&[], held)?;
        }
        for (raise, err) in kept {
            keeping(&raise, err);
        }
        Ok(fitting)
    }

    fn plan(&self) -> Result<Plan> {
        let selected = self.selected();
        // A young release the project has already stays.
        let young = selected.iter().filter(|name| {
            let locked = &self.project.locked[*name];
            locked.date().is_some() && self.is_young(name, locked)
        });
        let mut held: BTreeSet<String> = young.cloned().collect();
        let (mut raises, mut waiting) = match self.opts.bump {
            true => self.raises(&selected)?,
            false => Default::default(),
        };
        let mut checked = false;
        let mut rounds = 0;
        let resolved = loop {
            raises.retain(|raise| !held.contains(&raise.from.name));
            let resolved = match self.resolve(&raises, &held) {
                Err(err) if !raises.is_empty() && !checked && is_conflict(&err) => {
                    debug!("not every requirement can be raised at once: {err:#}");
                    raises = self.fitting(raises, &held)?;
                    checked = true;
                    continue;
                }
                resolved => resolved?,
            };
            let late = self.too_new(&resolved)?;
            if late.is_empty() {
                break resolved;
            }
            rounds += 1;
            let known = held.len();
            waiting.extend(late.iter().cloned());
            held.extend(late);
            // Leaving out a package can let others move that could not before.
            checked = false;
            ensure!(
                held.len() > known && rounds < ROUNDS,
                "Composer found no update that keeps to the minimum release age"
            );
        };
        let (before, after) = (&self.project.locked, &resolved.locked);
        for name in before.keys().chain(after.keys()) {
            if !self.excluded.is_match(name.as_str()) {
                continue;
            }
            match (before.get(name), after.get(name)) {
                (Some(old), Some(new)) => ensure!(
                    old.is_same(new),
                    "the update needs another version of {name}, which is excluded"
                ),
                (None, _) => bail!("the update adds {name}, which is excluded"),
                (_, None) => bail!("the update removes {name}, which is excluded"),
            }
        }
        let raised: BTreeMap<_, _> = raises.iter().map(|r| (&r.from.name, r)).collect();
        let mut plan = Plan::default();
        for (name, old, new) in self.moved(&resolved) {
            let mut change = Change {
                path: LOCK.into(),
                name: name.clone(),
                from: old.version.clone(),
                to: new.version.clone(),
                breaking: self.is_breaking(name, old, new),
                deferred: false,
                shown: None,
                release: new.release(),
            };
            if let Some(raise) = raised.get(name) {
                change.path = MANIFEST.into();
                change.from = raise.from.text.clone();
                change.to = raise.to.clone();
            } else if old.version == new.version {
                // A branch: the commit is what moved.
                let at = |locked: &Locked, length: usize| {
                    let commit = locked.reference().unwrap_or_default();
                    let commit = commit.get(..length).unwrap_or(commit);
                    format!("{}#{commit}", locked.version)
                };
                change.from = at(old, usize::MAX);
                change.to = at(new, usize::MAX);
                change.shown = Some((at(old, 7), at(new, 7)));
            }
            plan.changes.push(change);
        }
        // Composer refreshes other metadata too, which is no update by itself.
        let moves = !plan.changes.is_empty();
        for (path, before, after) in [
            (MANIFEST, &self.project.manifest, resolved.manifest),
            (LOCK, &self.project.lock, resolved.lock),
        ] {
            let after = if moves { after } else { before.clone() };
            plan.edit(self.root, Path::new(path), before.clone(), after);
        }
        for name in waiting {
            if plan.changes.iter().any(|change| change.name == name) {
                continue;
            }
            let from = self.project.locked[&name].version.clone();
            plan.changes.push(Change {
                path: LOCK.into(),
                name,
                to: from.clone(),
                from,
                breaking: false,
                deferred: true,
                shown: None,
                release: None,
            });
        }
        Ok(plan)
    }
}

/// `manifest` with Composer's `bump-after-update` off: what is raised is up to
/// `--bump`. The setting is not part of the hash that the lock has.
fn without_own_bump(manifest: &str) -> Result<String> {
    const OFF: &str = r#""bump-after-update":false"#;
    let doc: BTreeMap<String, &RawValue> = serde_json::from_str(manifest)?;
    let at = |raw: &RawValue| raw.get().as_ptr() as usize - manifest.as_ptr() as usize;
    let mut text = manifest.to_string();
    let config = doc.get("config");
    let entries =
        config.map(|config| serde_json::from_str::<BTreeMap<String, &RawValue>>(config.get()));
    match (config, entries) {
        (Some(config), Some(Ok(entries))) => match entries.get("bump-after-update") {
            Some(own) => text.replace_range(at(own)..at(own) + own.get().len(), "false"),
            None => {
                let comma = if entries.is_empty() { "" } else { "," };
                text.insert_str(at(config) + 1, &format!("{OFF}{comma}"));
            }
        },
        // PHP writes an empty table as [].
        (Some(config), _) => {
            text.replace_range(
                at(config)..at(config) + config.get().len(),
                &format!("{{{OFF}}}"),
            );
        }
        (None, _) => {
            let start = manifest
                .find('{')
                .wrap_err("composer.json is not a table")?;
            let comma = if doc.is_empty() { "" } else { "," };
            text.insert_str(start + 1, &format!(r#""config":{{{OFF}}}{comma}"#));
        }
    }
    Ok(text)
}

/// The major and minor version in what `composer --version` prints.
fn release(text: &str) -> Option<(u64, u64)> {
    static RELEASE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Composer (?:version )?(\d+)\.(\d+)").unwrap());
    let caps = RELEASE.captures(text)?;
    Some((caps[1].parse().ok()?, caps[2].parse().ok()?))
}

/// Adds `names` to the packages the cooldown policy in `config` ignores.
fn exempt(config: &mut Value, names: &[String]) {
    // PHP writes an empty table as [].
    fn table<'a>(value: &'a mut Value, key: &str) -> &'a mut Value {
        if !value.is_object() {
            *value = serde_json::json!({});
        }
        &mut value[key]
    }
    const REASON: &str = "exempt from the release age of mise";
    let policy = table(table(config, "config"), "policy");
    let ignore = table(table(policy, "cooldown"), "ignore");
    // It is a list of names, or a table of them with what to ignore.
    if let Value::Array(names) = &ignore {
        let names = names.iter().filter_map(Value::as_str);
        *ignore = names
            .map(|name| (name.to_string(), Value::from(REASON)))
            .collect();
    }
    for name in names {
        *table(ignore, name) = Value::from(REASON);
    }
}

/// `manifest` with the requirements `raises` has.
fn with_raises(manifest: &str, raises: &[Raise]) -> Result<String> {
    let mut text = manifest.to_string();
    let mut raises = raises.iter().collect_vec();
    raises.sort_by_key(|raise| std::cmp::Reverse(raise.from.span.start));
    for raise in raises {
        text.replace_range(raise.from.span.clone(), &serde_json::to_string(&raise.to)?);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        version(text).unwrap_or_else(|| panic!("{text}"))
    }

    #[test]
    fn versions_order_as_composer_has_them() {
        let ordered = [
            "0.9",
            "1.0.0-alpha1",
            "1.0.0-beta.2",
            "1.0.0-beta.10",
            "1.0.0RC1",
            "v1.0",
            "1.0.0-patch1",
            "1.0.0.1",
            "1.10",
            "20240101",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{pair:?}");
        }
        assert_eq!(v("1.0"), v("v1.0.0.0"));
        for branch in ["dev-main", "1.x-dev", "1.0.0-dev", ""] {
            assert_eq!(version(branch), None, "{branch}");
        }
    }

    #[test]
    fn a_branch_has_no_date() {
        let locked = |version: &str| -> Locked {
            let time = "2020-01-01T00:00:00+00:00";
            serde_json::from_value(
                serde_json::json!({"name": "a/b", "version": version, "time": time}),
            )
            .unwrap()
        };
        for branch in ["dev-main", "1.x-dev", "dev-Main#abc"] {
            assert_eq!(locked(branch).date(), None, "{branch}");
        }
        for release in ["1.0.0", "v1.0.0-beta1"] {
            assert!(locked(release).date().is_some(), "{release}");
        }
    }

    #[test]
    fn breaking_is_what_a_caret_keeps_out() {
        for (old, new, expected) in [
            ("1.2.0", "1.9.0", false),
            ("1.2.0", "2.0.0", true),
            ("0.2.1", "0.2.9", false),
            ("0.2.1", "0.3.0", true),
            ("0.0.1", "0.0.2", true),
        ] {
            assert_eq!(breaking(&v(old), &v(new)), expected, "{old} {new}");
        }
    }

    #[test]
    fn requirements_keep_their_form() {
        for (from, release, to) in [
            ("^1.2", "v2.3.4", Some("^2.3")),
            ("^1.2.0", "2.3.4", Some("^2.3.4")),
            ("~1.2.0", "1.3.4", Some("~1.3.4")),
            ("1.2.*", "2.0.1", Some("2.0.*")),
            ("1.2.3", "v2.0.1", Some("2.0.1")),
            ("v1.2.3", "2.0.1", Some("v2.0.1")),
            ("^1", "2.0.1", Some("^2")),
            ("^1.2", "2.0.0-RC1", None),
        ] {
            let single = Single::parse(from).unwrap();
            assert_eq!(single.moved(release).as_deref(), to, "{from} {release}");
        }
        for other in [
            "^1.0 || ^2.0",
            ">=1.0",
            "*",
            "dev-main",
            "^1.0@dev",
            "1.0 - 2.0",
        ] {
            assert!(Single::parse(other).is_none(), "{other}");
        }
    }

    #[test]
    fn requirements_allow_what_composer_does() {
        for (requirement, allowed, refused) in [
            ("^1.2", "1.9.9", "2.0.0"),
            ("^0.3", "0.3.9", "0.4.0"),
            ("^0.0.3", "0.0.3.1", "0.0.4"),
            ("^0", "0.9", "1.0"),
            ("~1", "1.9", "2.0"),
            ("~1.2", "1.9", "2.0"),
            ("~1.2.3", "1.2.9", "1.3.0"),
            ("1.2.*", "1.2.9", "1.3.0"),
            ("1.2", "1.2.0", "1.2.1"),
        ] {
            let single = Single::parse(requirement).unwrap();
            assert!(single.allows(&v(allowed)), "{requirement} {allowed}");
            assert!(!single.allows(&v(refused)), "{requirement} {refused}");
        }
    }

    #[test]
    fn raising_a_requirement_leaves_the_rest_of_the_file() {
        let text = "{\n  \"require\": {\"php\": \">=8.2\", \"Acme\\/Log\": \"^1.0\"},\n\t\"require-dev\": {\"acme/test\" :\"1.*\"}, \"extra\": [] }\n";
        let all = required(text).unwrap();
        let names = all.iter().map(|r| r.name.as_str()).collect_vec();
        assert_eq!(names, ["acme/log", "acme/test"]);
        let raise = |from: &Required, to: &str| Raise {
            from: from.clone(),
            to: to.into(),
            breaking: true,
        };
        let raises = [raise(&all[0], "^2.0"), raise(&all[1], "2.*")];
        assert_eq!(
            with_raises(text, &raises).unwrap(),
            text.replace("^1.0", "^2.0").replace("1.*", "2.*")
        );
        assert!(required(r#"{"require": []}"#).unwrap().is_empty());
    }

    #[test]
    fn exempt_packages_join_the_ones_composer_ignores() {
        let names = ["acme/log".to_string()];
        for (config, others) in [
            ("{}", vec![]),
            (r#"{"config": {"policy": false}}"#, vec![]),
            (
                r#"{"config": {"policy": {"cooldown": {"ignore": ["a/b"]}}}}"#,
                vec!["a/b"],
            ),
            (
                r#"{"config": {"policy": {"cooldown": {"ignore": {"a/*": null}}}}}"#,
                vec!["a/*"],
            ),
        ] {
            let mut config: Value = serde_json::from_str(config).unwrap();
            exempt(&mut config, &names);
            let ignore = config["config"]["policy"]["cooldown"]["ignore"].clone();
            let found = ignore.as_object().unwrap().keys().cloned().collect_vec();
            let expected = others
                .into_iter()
                .chain(["acme/log"])
                .sorted()
                .collect_vec();
            assert_eq!(found.into_iter().sorted().collect_vec(), expected);
        }
    }

    #[test]
    fn symfony_packages_keep_to_the_version_the_project_names() {
        let package = |name: &str, version: &str| {
            let text = format!(r#"{{"name": "{name}", "version": "{version}"}}"#);
            let locked: Locked = serde_json::from_str(&text).unwrap();
            (name.to_string(), locked)
        };
        let mut project = Project {
            manifest: r#"{"extra": {"symfony": {"require": "7.3.*"}}}"#.into(),
            lock: String::new(),
            required: vec![],
            locked: BTreeMap::from([
                package("symfony/console", "v7.3.1"),
                package("symfony/flex", "v2.8.0"),
                package("symfony/polyfill-php84", "v1.32.0"),
                package("acme/log", "7.3.0"),
            ]),
        };
        assert_eq!(project.with_symfony(), ["symfony/console:7.3.*"]);
        let resolved = BTreeMap::from([
            package("symfony/console", "v7.3.2"),
            package("symfony/string", "v7.4.0"),
            package("symfony/service-contracts", "v3.6.0"),
            package("symfony/phpunit-bridge", "v8.2.1"),
            package("symfony/process", "v7.3.2"),
        ]);
        assert_eq!(
            project.with_new_symfony(&resolved),
            ["symfony/string:7.3.*"]
        );
        // One that is not there yet moves to it or stays.
        project
            .locked
            .extend([package("symfony/console", "v7.2.0")]);
        let with = ["symfony/console:7.3.* || v7.2.0"];
        assert_eq!(project.with_symfony(), with);
        let moved = BTreeMap::from([package("symfony/console", "v7.4.0")]);
        assert_eq!(project.with_new_symfony(&moved), with);
        // Composer reads a limit that mise does not.
        project.manifest = project.manifest.replace("7.3.*", "^6.4 || ^7.0");
        assert_eq!(
            project.with_symfony(),
            ["symfony/console:^6.4 || ^7.0 || v7.2.0"]
        );
        // Its first part can be older than the versions that belong together.
        project.manifest = project.manifest.replace("^6.4 || ^7.0", "^4.4 || ^5.0");
        let with = ["symfony/string:^4.4 || ^5.0"];
        let moved = BTreeMap::from([package("symfony/string", "v6.0.0")]);
        assert_eq!(project.with_new_symfony(&moved), with);
        project.manifest = project.manifest.replace("^4.4 || ^5.0", "4.4.*");
        let moved = BTreeMap::from([
            package("symfony/string", "v5.0.0"),
            package("symfony/service-contracts", "v3.6.0"),
        ]);
        assert_eq!(project.with_new_symfony(&moved), ["symfony/string:4.4.*"]);
    }

    #[test]
    fn composer_does_not_raise_requirements_itself() {
        const OFF: &str = r#""bump-after-update":false"#;
        for (text, expected) in [
            ("{}", format!(r#"{{"config":{{{OFF}}}}}"#)),
            (r#"{"a": 1}"#, format!(r#"{{"config":{{{OFF}}},"a": 1}}"#)),
            (r#"{"config": []}"#, format!(r#"{{"config": {{{OFF}}}}}"#)),
            (r#"{"config": {}}"#, format!(r#"{{"config": {{{OFF}}}}}"#)),
            (
                r#"{"config": {"b": 1}}"#,
                format!(r#"{{"config": {{{OFF},"b": 1}}}}"#),
            ),
            (
                r#"{"config": {"bump-after-update": "dev", "b": 1}}"#,
                r#"{"config": {"bump-after-update": false, "b": 1}}"#.to_string(),
            ),
        ] {
            assert_eq!(without_own_bump(text).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn a_composer_version_is_read() {
        for (text, expected) in [
            ("Composer version 2.11.4 2026-12-09 17:16:59", Some((2, 11))),
            ("Composer 2.7.0", Some((2, 7))),
            ("PHP version 8.4", None),
        ] {
            assert_eq!(release(text), expected);
        }
    }
}
