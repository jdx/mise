//! Updates the providers and modules a Terraform or OpenTofu project takes from
//! a registry: the version constraints in `*.tf` files, and the versions and
//! hashes in `.terraform.lock.hcl`. mise edits the files itself, so neither
//! tool is run, and no backend, state or credential is touched.
mod config;
mod constraint;
mod registry;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use jiff::Timestamp;
use semver::Version;

use self::config::{Address, Config, Constraint, Literal, Locked, REGISTRIES, Source};
use self::constraint::Part;
use self::registry::{Kind, Package, Registry};
use super::DepsUpgrade;
use super::ci::walk;
use super::planner::{Change, Plan, Planner, Takes, cutoff};

const LOCK: &str = ".terraform.lock.hcl";

pub(super) struct Terraform;

#[async_trait(?Send)]
impl Planner for Terraform {
    fn name(&self) -> &'static str {
        "terraform"
    }

    fn title(&self) -> &'static str {
        "Update Terraform providers and modules"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: true,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(!Project::read(root, &[])?.names().is_empty())
    }

    fn locks(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let paths = paths(root).map_ok(|(path, _)| path);
        paths
            .filter_ok(|path| path.file_name().is_some_and(|name| name == LOCK))
            .collect()
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        // The project and its registries choose the hosts, so none of them gets
        // a netrc login.
        mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(plan(root, opts))).await
    }

    fn has_bump_only(&self) -> bool {
        true
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        let project = Project::read(root, &opts.exclude_path)?;
        Ok(match opts.bump {
            true => project.names(),
            false => project.locked_names(),
        })
    }
}

struct File<T> {
    text: String,
    says: T,
}

/// The files and symlinks of the project at `root`, relative to it, with whether
/// each is a symlink.
fn paths(root: &Path) -> impl Iterator<Item = Result<(PathBuf, bool)>> + '_ {
    walk(root).filter_map(move |entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return Some(Err(err.into())),
        };
        let kind = entry.file_type()?;
        let path = entry.path().strip_prefix(root).expect("walked below root");
        // Terraform's own copies of modules and providers, which some projects
        // commit.
        let own = path.iter().any(|part| part == ".terraform");
        ((kind.is_file() || kind.is_symlink()) && !own)
            .then(|| Ok((path.to_owned(), kind.is_symlink())))
    })
}

/// A version constraint on a module, and the file it is in. An override file can
/// give one to calls that take the module from different places, and no version
/// then has to suit them all.
struct Module<'a> {
    path: &'a Path,
    /// Each with its registry. One without a host is in that of each tool that
    /// reads the file.
    addresses: BTreeSet<Address>,
    literal: &'a Literal,
}

/// What the files of one directory say together, once the ones that override
/// others have.
#[derive(Default)]
struct Settled<'a> {
    /// Whether there are any files.
    any: bool,
    providers: Vec<(&'a Path, &'a Constraint)>,
    calls: Vec<Called<'a>>,
}

struct Called<'a> {
    name: &'a str,
    source: Option<&'a Source>,
    version: Option<(&'a Path, &'a Literal)>,
}

/// The project's files, by path relative to it.
struct Project {
    configs: BTreeMap<PathBuf, File<Config>>,
    locks: BTreeMap<PathBuf, File<Vec<Locked>>>,
    /// Symlinks to one of `configs`, with which one.
    links: BTreeMap<PathBuf, PathBuf>,
    /// The files with configuration that is not read, or not all of it: a
    /// `*.tf.json` file, an excluded one, or a symlink to something that is not
    /// in `configs`.
    unread: BTreeSet<PathBuf>,
    /// The lock files that are left out. They still say which versions some of
    /// the constraints have to accept. None for one that cannot be read.
    kept: BTreeMap<PathBuf, Option<Vec<Locked>>>,
    /// The lock files that Git ignores. They are nobody else's, so they do not
    /// change and hold nothing back.
    ignored: BTreeMap<PathBuf, Option<Vec<Locked>>>,
    /// Whether each of `locks` is OpenTofu's, or None when it can be either's.
    tools: BTreeMap<PathBuf, Option<bool>>,
    /// The registry an address without a host means.
    default_host: &'static str,
}

/// The file in the project at `root` that the symlink at `path` leads to.
fn target(root: &Path, path: &Path) -> Result<Option<PathBuf>> {
    let real = dunce::canonicalize(root)?;
    let target = dunce::canonicalize(root.join(path)).ok();
    Ok(target.and_then(|path| Some(path.strip_prefix(&real).ok()?.to_owned())))
}

/// The lock file at `path` that is left out, or None when it cannot be read.
fn kept(path: &Path) -> Option<Vec<Locked>> {
    let text = std::fs::read_to_string(path).ok()?;
    Locked::read_all(&text).ok()
}

impl Project {
    fn read(root: &Path, exclude: &[PathBuf]) -> Result<Self> {
        let mut project = Self {
            configs: BTreeMap::new(),
            locks: BTreeMap::new(),
            links: BTreeMap::new(),
            unread: BTreeSet::new(),
            kept: BTreeMap::new(),
            ignored: BTreeMap::new(),
            tools: BTreeMap::new(),
            default_host: REGISTRIES[0],
        };
        let mut opentofu = false;
        let mut links = vec![];
        let mut seen = BTreeSet::new();
        let mut broken = vec![];
        for path in paths(root) {
            let (path, is_link) = path?;
            let excluded = is_excluded(&path, exclude);
            let name = path.file_name().and_then(|name| name.to_str());
            let is_lock = name == Some(LOCK);
            if is_json(&path) || excluded && is_config(&path) {
                project.unread.insert(path.clone());
            }
            if is_json(&path) || is_config(&path) {
                seen.insert(path.clone());
            }
            if excluded {
                if is_lock {
                    let locked = kept(&root.join(&path));
                    project.kept.insert(path, locked);
                }
                continue;
            }
            let tofu = path
                .extension()
                .is_some_and(|extension| extension == "tofu");
            opentofu |= tofu && is_config(&path) || name == Some(".opentofu-version");
            if is_hidden(&path) && has_config(&path) && !is_link {
                let text = std::fs::read_to_string(root.join(&path)).ok();
                let says = text.as_ref().and_then(|text| Config::read(text).ok());
                if let (Some(text), Some(says)) = (text, says) {
                    project.configs.insert(path, File { text, says });
                }
                continue;
            }
            if !is_lock && !is_config(&path) {
                continue;
            }
            if is_link {
                if is_lock {
                    bail!("refusing to follow symlink {}", path.display());
                }
                links.push(path);
                continue;
            }
            let mut read = || -> Result<()> {
                let text = std::fs::read_to_string(root.join(&path))?;
                if is_lock {
                    let says = Locked::read_all(&text)?;
                    project.locks.insert(path.clone(), File { text, says });
                } else {
                    let says = match Config::read(&text) {
                        Ok(says) => says,
                        Err(err) => {
                            project.unread.insert(path.clone());
                            broken.push((path.clone(), err));
                            return Ok(());
                        }
                    };
                    if says.partial {
                        project.unread.insert(path.clone());
                    }
                    project.configs.insert(path.clone(), File { text, says });
                }
                Ok(())
            };
            read().wrap_err_with(|| format!("reading {}", path.display()))?;
        }
        // A symlink counts where it is, as the file in the project it leads to.
        for path in links {
            let target = target(root, &path)?;
            match target.filter(|path| project.configs.contains_key(path)) {
                Some(target) => {
                    if project.configs[&target].says.partial {
                        project.unread.insert(path.clone());
                    }
                    project.links.insert(path, target);
                }
                None => {
                    project.unread.insert(path);
                }
            }
        }
        // A hidden file counts only as what a symlink leads to.
        let targets: BTreeSet<&PathBuf> = project.links.values().collect();
        let counts = |path: &PathBuf| !is_hidden(path) || targets.contains(path);
        project.configs.retain(|path, _| counts(path));
        // Git ignoring a file does not keep Terraform from reading it.
        let files = project.configs.keys().chain(project.links.keys());
        let dirs: BTreeSet<&Path> = files
            .chain(project.locks.keys())
            .map(|p| parent(p))
            .collect();
        for dir in dirs {
            for entry in std::fs::read_dir(root.join(dir))? {
                let entry = entry?;
                let path = dir.join(entry.file_name());
                if (is_json(&path) || is_config(&path))
                    && !seen.contains(&path)
                    && !entry.file_type()?.is_dir()
                {
                    project.unread.insert(path.clone());
                }
                let is_lock = entry.file_name() == LOCK;
                let known = project.locks.contains_key(&path) || project.kept.contains_key(&path);
                if is_lock && !known {
                    let locked = kept(&root.join(&path));
                    let files = match is_excluded(&path, exclude) {
                        true => &mut project.kept,
                        false => &mut project.ignored,
                    };
                    files.insert(path, locked);
                }
            }
        }
        let tools = project
            .locks
            .keys()
            .map(|path| (path.clone(), project.tool(path)));
        project.tools = tools.collect();
        // What only the other tool loads does not have to be in order.
        let tools = project.known_tools();
        for (path, err) in broken {
            if tools.iter().any(|tool| project.loads(&path, *tool)) {
                return Err(err.wrap_err(format!("reading {}", path.display())));
            }
        }
        let locked = project.locks.values().flat_map(|lock| &lock.says);
        let hosts: BTreeSet<&str> = locked.map(|locked| locked.host.as_str()).collect();
        if !hosts.contains(REGISTRIES[0]) && (hosts.contains(REGISTRIES[1]) || opentofu) {
            project.default_host = REGISTRIES[1];
        }
        Ok(project)
    }

    /// Whether the lock file at `path` is OpenTofu's. Each tool has its own
    /// registry for the providers that the configuration gives none for, and the
    /// lock has them from there. None when that leaves both.
    fn tool(&self, path: &Path) -> Option<bool> {
        let dir = parent(path);
        let fits = |opentofu: &bool| {
            let own = REGISTRIES[usize::from(*opentofu)];
            let (known, _) = self.constraints(dir, Some(*opentofu));
            let mut locked = self.locks[path].says.iter();
            self.settled(dir, *opentofu).any
                && locked.all(|locked| {
                    let name = locked.address.name();
                    let asked = known.iter().filter(|(_, c)| c.address.name() == name);
                    let mut hosts = asked.map(|(_, c)| c.address.host.as_deref().unwrap_or(own));
                    let first = hosts.next();
                    first.is_none_or(|first| first == locked.host)
                        || hosts.any(|host| host == locked.host)
                })
        };
        let tools = [false, true].into_iter().filter(fits).collect_vec();
        match tools[..] {
            [tool] => Some(tool),
            _ => None,
        }
    }

    /// Whether Terraform, or OpenTofu, loads the configuration file at `path`.
    fn loads(&self, path: &Path, opentofu: bool) -> bool {
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.unwrap_or_default();
        let (stem, json) = match name.strip_suffix(".json") {
            Some(stem) => (stem, ".json"),
            None => (name, ""),
        };
        let Some(stem) = stem.strip_suffix(".tf") else {
            return opentofu;
        };
        // OpenTofu takes `x.tofu` instead of `x.tf`.
        let other = path.with_file_name(format!("{stem}.tofu{json}"));
        let exists = self.configs.contains_key(&other)
            || self.links.contains_key(&other)
            || self.unread.contains(&other);
        !opentofu || !exists
    }

    /// Whether Terraform, or OpenTofu, loads a file from `dir` that mise has not
    /// read all of.
    fn is_unread(&self, dir: &Path, opentofu: bool) -> bool {
        let mut files = self.unread.iter().filter(|path| parent(path) == dir);
        files.any(|path| self.loads(path, opentofu))
    }

    /// The configuration that Terraform, or OpenTofu, loads from `dir`, with the
    /// file each is in: first the files that override nothing, then the ones
    /// that do, in the order they apply.
    fn loaded(&self, dir: &Path, opentofu: bool) -> Vec<(bool, &Path, &Config)> {
        let files = self.configs.keys().filter(|path| is_config(path));
        let files = files.map(|path| (path, path)).chain(&self.links);
        let files = files.filter(|(name, _)| parent(name) == dir && self.loads(name, opentofu));
        let files = files.map(|(name, path)| {
            let stem = name.file_stem().and_then(|stem| stem.to_str());
            let overrides =
                stem.is_some_and(|stem| stem == "override" || stem.ends_with("_override"));
            (overrides, name.as_path(), path.as_path())
        });
        let files = files.sorted_by_key(|(overrides, name, _)| (*overrides, *name));
        files
            .map(|(overrides, _, path)| (overrides, path, &self.configs[path].says))
            .collect()
    }

    /// What the files in `dir` say to Terraform, or OpenTofu.
    fn settled(&self, dir: &Path, opentofu: bool) -> Settled<'_> {
        let mut settled = Settled {
            any: self.is_unread(dir, opentofu),
            ..Default::default()
        };
        for (overrides, path, config) in self.loaded(dir, opentofu) {
            settled.any = true;
            if overrides {
                let providers = &mut settled.providers;
                providers.retain(|(_, c)| !config.requires.contains(&c.name));
            }
            let providers = config.providers.iter();
            settled.providers.extend(providers.map(|c| (path, c)));
            for call in &config.calls {
                let version = call.version.as_ref().map(|version| (path, version));
                let mut calls = settled.calls.iter_mut();
                let base = calls.find(|base| overrides && base.name == call.name);
                let Some(base) = base else {
                    settled.calls.push(Called {
                        name: &call.name,
                        source: call.source.as_ref(),
                        version,
                    });
                    continue;
                };
                // Each part of a call is overridden by itself.
                if call.source.is_some() {
                    base.source = call.source.as_ref();
                }
                if call.versioned {
                    base.version = version;
                }
            }
        }
        settled
    }

    /// The tools that the lock files are for, or both when they leave that open.
    fn known_tools(&self) -> BTreeSet<bool> {
        let known: Option<BTreeSet<bool>> = self.tools.values().copied().collect();
        let known = known.filter(|known| !known.is_empty());
        known.unwrap_or_else(|| [false, true].into())
    }

    /// Each directory with configuration, with every tool that can be the one to
    /// load it, and the registry which that one has an address without a host
    /// from.
    fn readers(&self) -> Vec<(&Path, bool, &'static str)> {
        let either = [false, true];
        let known = self.known_tools().into_iter();
        let known: BTreeMap<bool, bool> = known.map(|tool| (tool, false)).collect();
        // A directory is for the tools of the lock files whose modules lead to it.
        // With each, whether a lock file is surely its own.
        let mut tools: BTreeMap<PathBuf, BTreeMap<bool, bool>> = BTreeMap::new();
        for (path, tool) in &self.tools {
            for opentofu in either
                .into_iter()
                .filter(|t| tool.is_none_or(|tool| tool == *t))
            {
                for (dir, _) in self.reached(parent(path), opentofu).0 {
                    let here = tools.entry(dir).or_default();
                    *here.entry(opentofu).or_default() |= tool.is_some();
                }
            }
        }
        let files = self.configs.keys().chain(self.links.keys());
        let dirs: BTreeSet<&Path> = files.map(|path| parent(path)).collect();
        // One without a lock file that has nothing for those tools is for the
        // other, and so are the modules it calls.
        let is_for = |dir: &Path, tool: bool| self.settled(dir, tool).any;
        let other = either.into_iter().find(|tool| !known.contains_key(tool));
        let is_others = |dir: &&&Path| {
            let mut known = known.keys();
            !tools.contains_key(**dir) && !known.any(|tool| is_for(dir, *tool))
        };
        let roots = dirs.iter().filter(is_others).collect_vec();
        for (dir, other) in roots.into_iter().cartesian_product(other) {
            for (dir, _) in self.reached(dir, other).0 {
                tools.entry(dir).or_default().insert(other, true);
            }
        }
        let mut readers = vec![];
        for dir in dirs {
            let tools = tools.get(dir).unwrap_or(&known);
            let sure = |tool: bool| tools.get(&tool) == Some(&true);
            for opentofu in tools.keys() {
                // One that may not even read this has no say in the registry.
                let own = match (sure(*opentofu), sure(!*opentofu)) {
                    (true, _) => REGISTRIES[usize::from(*opentofu)],
                    (false, true) => REGISTRIES[usize::from(!*opentofu)],
                    // Terraform has nothing to load here.
                    (false, false) if !self.settled(dir, false).any => REGISTRIES[1],
                    (false, false) => self.default_host,
                };
                readers.push((dir, *opentofu, own));
            }
        }
        readers
    }

    /// The provider that each constraint is on, in the registry of each tool that
    /// can be the one to load it.
    fn provider_addresses(&self) -> BTreeMap<(&Path, usize), BTreeSet<Address>> {
        let mut addresses: BTreeMap<_, BTreeSet<Address>> = BTreeMap::new();
        for (dir, opentofu, own) in self.readers() {
            for constraint in self.settled(dir, opentofu).providers {
                let here = addresses.entry(place(&constraint)).or_default();
                here.insert(constraint.1.address.in_registry(own));
            }
        }
        addresses
    }

    /// Every constraint on a provider and on a module that one of the project's
    /// tools uses. Another file can override one, or take the place of its own.
    fn asked(&self) -> (Vec<(&Path, &Constraint)>, Vec<Module<'_>>) {
        let mut providers = vec![];
        let mut modules: BTreeMap<(&Path, usize), Module<'_>> = BTreeMap::new();
        for (dir, opentofu, own) in self.readers() {
            let settled = self.settled(dir, opentofu);
            providers.extend(settled.providers);
            for call in settled.calls {
                if let (Some(Source::Registry(address)), Some((path, literal))) =
                    (call.source, call.version)
                {
                    let module = modules.entry((path, literal.span.start));
                    let module = module.or_insert_with(|| Module {
                        path,
                        addresses: BTreeSet::new(),
                        literal,
                    });
                    module.addresses.insert(address.in_registry(own));
                }
            }
        }
        // A file can count in several directories, and for both tools.
        providers.sort_by_key(place);
        providers.dedup_by_key(|provider| place(provider));
        (providers, modules.into_values().collect())
    }

    /// The names of the providers that lock files have, which are all that
    /// changes without `--bump`.
    fn locked_names(&self) -> BTreeSet<String> {
        let locked = self.locks.values().flat_map(|file| &file.says);
        locked.map(|locked| locked.address.name()).collect()
    }

    fn names(&self) -> BTreeSet<String> {
        let (providers, modules) = self.asked();
        let locked = self.locks.values().flat_map(|file| &file.says);
        let addresses = providers.iter().map(|(_, constraint)| &constraint.address);
        let addresses = addresses.chain(modules.iter().flat_map(|m| &m.addresses));
        let addresses = addresses.chain(locked.map(|locked| &locked.address));
        addresses.map(Address::name).collect()
    }

    /// The constraints on providers that the module in `dir` and the local
    /// modules it calls have, with the file each is in, as Terraform or OpenTofu
    /// reads them. The lock file in `dir` is for all of them. Also whether that
    /// is every constraint there is, which it is not when one of them calls a
    /// module that is elsewhere. When either tool can be the one, it has the
    /// constraints of both.
    fn constraints(&self, dir: &Path, tool: Option<bool>) -> (Vec<(&Path, &Constraint)>, bool) {
        let Some(opentofu) = tool else {
            let (mut found, complete) = self.constraints(dir, Some(false));
            let (others, also) = self.constraints(dir, Some(true));
            let places = |found: &[_]| found.iter().map(place).collect::<BTreeSet<_>>();
            let same = places(&found) == places(&others);
            found.extend(others);
            let found = found.into_iter().unique_by(place).collect();
            return (found, complete && also && same);
        };
        let (dirs, complete) = self.reached(dir, opentofu);
        let found = dirs.into_iter().flat_map(|(_, here)| here.providers);
        (found.collect(), complete)
    }

    /// Whether `constraints` lacks one that a file in the project can have,
    /// because it is left out or cannot be read.
    fn is_partial(&self, dir: &Path, tool: Option<bool>) -> bool {
        let mut tools = tool
            .map_or(vec![false, true], |tool| vec![tool])
            .into_iter();
        tools.any(|tool| {
            let mut dirs = self.reached(dir, tool).0.into_iter();
            dirs.any(|(dir, _)| self.is_unread(&dir, tool))
        })
    }

    /// The directory `dir` and the ones of the local modules it calls, with what
    /// their files say. Also whether that is everything it uses.
    fn reached(&self, dir: &Path, opentofu: bool) -> (Vec<(PathBuf, Settled<'_>)>, bool) {
        let (mut found, mut seen) = (vec![], BTreeSet::new());
        let mut complete = true;
        let mut left = vec![dir.to_owned()];
        while let Some(dir) = left.pop() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            let here = self.settled(&dir, opentofu);
            complete &= here.any && !self.is_unread(&dir, opentofu);
            for call in &here.calls {
                let below = match call.source {
                    Some(Source::Local(call)) => config::below(&dir, call),
                    _ => None,
                };
                match below {
                    Some(dir) => left.push(dir),
                    None => complete = false,
                }
            }
            found.push((dir, here));
        }
        (found, complete)
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

/// Which constraint of the project it is.
fn place<'a>((path, constraint): &(&'a Path, &'a Constraint)) -> (&'a Path, usize) {
    (path, constraint.literal.span.start)
}

/// Whether both tools ignore the file for its name. They read `_x.tf`.
fn is_hidden(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default();
    name.as_encoded_bytes().starts_with(b".")
}

/// Configuration in JSON, which mise does not read.
fn is_json(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    !is_hidden(path)
        && name.is_some_and(|name| name.ends_with(".tf.json") || name.ends_with(".tofu.json"))
}

/// Whether the file has configuration, which a tool can still ignore.
fn has_config(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "tf" || e == "tofu")
}

fn is_config(path: &Path) -> bool {
    !is_hidden(path) && has_config(path)
}

fn is_excluded(path: &Path, exclude: &[PathBuf]) -> bool {
    let mut exclude = exclude.iter().map(|p| p.strip_prefix(".").unwrap_or(p));
    exclude.any(|exclude| path.starts_with(exclude))
}

/// What is looked for, and how new it may be.
struct Search<'a> {
    registry: &'a Registry,
    package: Package,
    cutoff: Option<Timestamp>,
}

enum Found {
    /// There is nothing newer.
    Current,
    /// There is, but none of it is old enough.
    Wait,
    Move(Version),
}

impl Search<'_> {
    /// The newest release after `current` that `fits`. A prerelease is not one:
    /// Terraform only takes those that a constraint names.
    async fn newest(
        &self,
        current: Option<&Version>,
        fits: impl Fn(&Version) -> bool,
    ) -> Result<Found> {
        let releases = self.registry.releases(&self.package).await?;
        let newer = releases
            .into_iter()
            .map(|release| release.version)
            .filter(|version| version.pre.is_empty())
            .filter(|version| current.is_none_or(|current| version > current) && fits(version));
        let mut found = Found::Current;
        for version in newer {
            if self.is_old_enough(&version).await? {
                return Ok(Found::Move(version));
            }
            found = Found::Wait;
        }
        Ok(found)
    }

    async fn is_old_enough(&self, version: &Version) -> Result<bool> {
        let Some(cutoff) = self.cutoff else {
            return Ok(true);
        };
        let date = self.registry.published(&self.package, version).await?;
        if date.is_none() {
            debug!(
                "{} does not say when {} {version} was published",
                self.package.host, self.package.path
            );
        }
        Ok(date.is_some_and(|date| date <= cutoff))
    }
}

/// The newest release that `fits` and that every one of `searches`, for one
/// provider in different registries, can move to.
async fn newest_in_all(searches: &[Search<'_>], fits: impl Fn(&Version) -> bool) -> Result<Found> {
    let Some((first, others)) = searches.split_first() else {
        return Ok(Found::Current);
    };
    let mut listed: Vec<BTreeSet<Version>> = vec![];
    for other in others {
        let releases = other.registry.releases(&other.package).await?;
        listed.push(releases.into_iter().map(|r| r.version).collect());
    }
    let mut below: Option<Version> = None;
    'next: loop {
        let fits = |version: &Version| {
            below.as_ref().is_none_or(|below| version < below)
                && listed.iter().all(|versions| versions.contains(version))
                && fits(version)
        };
        let version = match first.newest(None, fits).await? {
            Found::Move(version) => version,
            // Another registry has newer ones, which are not old enough.
            Found::Current if below.is_some() => return Ok(Found::Wait),
            found => return Ok(found),
        };
        for other in others {
            if !other.is_old_enough(&version).await? {
                below = Some(version);
                continue 'next;
            }
        }
        return Ok(Found::Move(version));
    }
}

type Edits = BTreeMap<PathBuf, Vec<(std::ops::Range<usize>, String)>>;

/// The parts of the constraints `raised` replaces, where it does.
fn parts(
    path: &Path,
    constraint: &Constraint,
    raised: &BTreeMap<(PathBuf, usize), String>,
) -> Result<Vec<Part>> {
    let key = (path.to_owned(), constraint.literal.span.start);
    let text = raised.get(&key).unwrap_or(&constraint.literal.text);
    constraint::parse(text).wrap_err_with(|| format!("reading {}", path.display()))
}

/// Whether the user named the package `name`. Case makes no difference in an
/// address.
fn lists(names: &[String], name: &str) -> bool {
    names.iter().any(|listed| listed.eq_ignore_ascii_case(name))
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let project = Project::read(root, &opts.exclude_path)?;
    let names = project.names();
    // --exclude-path can leave --all nothing here.
    if names.is_empty() && opts.all {
        return Ok(Plan::default());
    }
    if names.is_empty() {
        bail!(
            "terraform found no {LOCK} and no version of a provider or module in {}",
            root.display()
        );
    }
    for name in &opts.package {
        if !names.iter().any(|known| known.eq_ignore_ascii_case(name)) {
            bail!("no {LOCK} or *.tf file has a version of {name}");
        }
    }
    let selected = |name: &String| {
        (opts.package.is_empty() || lists(&opts.package, name))
            && !lists(&opts.exclude_package, name)
    };
    let (providers, modules) = project.asked();
    let mut updates = Updates {
        project: &project,
        providers,
        modules,
        opts,
        cutoff: cutoff(opts)?,
        registry: Registry::default(),
        edits: Edits::new(),
        changes: vec![],
    };
    for Module {
        path, addresses, ..
    } in updates.modules.iter().filter(|_| opts.bump)
    {
        let sources = addresses.iter().map(Address::name).unique().collect_vec();
        if sources.len() < 2 {
            continue;
        }
        if sources.iter().any(selected) {
            warn!(
                "{}: the version that {} share stays as it is, since it is for more than one module source",
                path.display(),
                sources.join(" and ")
            );
        }
    }
    for name in names.iter().filter(|name| selected(name)) {
        let update = async {
            updates.providers(name).await?;
            updates.modules(name).await?;
            updates.together(name);
            Ok::<_, jdx_err::Report>(())
        };
        update
            .await
            .wrap_err_with(|| format!("looking for updates of {name}"))?;
    }
    let Updates {
        mut edits, changes, ..
    } = updates;
    let mut plan = Plan::default();
    for (path, target) in &project.links {
        plan.link(root, path, target);
    }
    let texts = project
        .configs
        .iter()
        .map(|(path, file)| (path, &file.text));
    let locks = project.locks.iter().map(|(path, file)| (path, &file.text));
    for (path, text) in texts.chain(locks) {
        // A file without an edit still decided which versions fit.
        let edits = edits.remove(path).unwrap_or_default();
        plan.edit(root, path, text.clone(), config::apply(text, edits));
    }
    plan.changes = changes;
    plan.changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(plan)
}

struct Updates<'a> {
    project: &'a Project,
    providers: Vec<(&'a Path, &'a Constraint)>,
    modules: Vec<Module<'a>>,
    opts: &'a DepsUpgrade,
    cutoff: Option<Timestamp>,
    registry: Registry,
    edits: Edits,
    changes: Vec<Change>,
}

impl Updates<'_> {
    fn search(&self, kind: Kind, address: &Address) -> Search<'_> {
        let exempt = lists(&self.opts.age_exclude, &address.name());
        Search {
            registry: &self.registry,
            package: Package::new(kind, address, self.project.default_host),
            cutoff: self.cutoff.filter(|_| !exempt),
        }
    }

    /// Moves the provider `name` in every file. All of its constraints are
    /// raised to one version, because a module can be used by several others.
    async fn providers(&mut self, name: &str) -> Result<()> {
        let project = self.project;
        let is_it = |address: &Address| address.name() == name;
        let asked = self.providers.iter().copied();
        let asked = asked.filter(|(_, c)| is_it(&c.address)).collect_vec();
        let locks = project.locks.iter().flat_map(|(path, file)| {
            let locked = file
                .says
                .iter()
                .map(move |locked| (path, &file.says, locked));
            locked.filter(|(.., locked)| is_it(&locked.address))
        });
        // Each lock, with the constraints it has for the provider in files
        // here, and the ones it has from modules that are elsewhere.
        let locks = locks
            .map(|(path, all, locked)| {
                let tool = project.tools[path];
                let (known, complete) = project.constraints(parent(path), tool);
                let known = known.into_iter().filter(|(_, c)| is_it(&c.address));
                let mut known = known.collect_vec();
                // The two public registries can each have it in one lock, with
                // constraints of its own.
                if all.iter().filter(|other| is_it(&other.address)).count() > 1 {
                    // Without a registry it is on the tool's, or on either.
                    known.retain(|(_, c)| match &c.address.host {
                        Some(host) => *host == locked.host,
                        None => tool.is_none_or(|t| REGISTRIES[usize::from(t)] == locked.host),
                    });
                }
                let here = known
                    .iter()
                    .map(|(path, c)| parts(path, c, &BTreeMap::new()));
                let here: Vec<Part> = here.flatten_ok().collect::<Result<_>>()?;
                let all = match &locked.constraints {
                    Some(all) => constraint::parse(&all.text)
                        .wrap_err_with(|| format!("reading {}", path.display()))?,
                    None => vec![],
                };
                // Without a module that is elsewhere, they are what the files
                // here said before someone changed them.
                let mut elsewhere = constraint::without(&all, &here);
                let stale = complete && !elsewhere.is_empty();
                if stale {
                    elsewhere.clear();
                }
                // Such a file can repeat what another one says, which would only
                // be raised in the other.
                let held = match project.is_partial(parent(path), tool) {
                    true => all,
                    false => vec![],
                };
                Ok((path, locked, known, held, elsewhere, stale))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut raised = BTreeMap::new();
        if self.opts.bump
            && let Some((_, first)) = asked.first()
        {
            let elsewhere = locks.iter().flat_map(|(.., elsewhere, _)| elsewhere);
            let mut elsewhere: Vec<Part> = elsewhere.cloned().collect();
            for (path, _, _, held, ..) in &locks {
                if !held.is_empty() {
                    info!(
                        "{}: --bump keeps the constraints on {name}, since a file that is left out or cannot be read can have them too",
                        path.display()
                    );
                    elsewhere.extend(held.iter().cloned());
                }
            }
            let all = asked.iter().map(|(path, c)| parts(path, c, &raised));
            let all = all.collect::<Result<Vec<_>>>()?;
            // Raising what a lock file that stays is for would leave its version
            // outside the constraint.
            let kept = project.kept.iter();
            let kept = kept.filter(|(_, locked)| {
                let locked = locked.as_ref();
                locked.is_none_or(|locked| locked.iter().any(|l| is_it(&l.address)))
            });
            let kept = kept.flat_map(|(path, _)| project.constraints(parent(path), None).0);
            let kept: BTreeSet<_> = kept.map(|constraint| place(&constraint)).collect();
            for (asked, parts) in asked.iter().zip(&all) {
                if kept.contains(&place(asked)) {
                    elsewhere.extend(parts.iter().cloned());
                }
            }
            let sources = project.provider_addresses();
            let sources = asked.iter().filter_map(|asked| sources.get(&place(asked)));
            let addresses = locks.iter().map(|(_, l, ..)| &l.address);
            let addresses = addresses.chain(sources.flatten()).collect_vec();
            let address = *addresses.first().unwrap_or(&&first.address);
            let addresses = addresses.iter().copied();
            let searches = addresses.map(|address| self.search(Kind::Provider, address));
            let searches = searches.unique_by(|search| search.package.clone());
            let searches = searches.collect_vec();
            let fits = |version: &Version| {
                constraint::accepts(&elsewhere, version)
                    && all.iter().all(|parts| constraint::reaches(parts, version))
            };
            let found = newest_in_all(&searches, fits).await?;
            let current = locks.iter().map(|(_, locked, ..)| &locked.version).min();
            if let Found::Move(target) = found {
                for ((path, asked), parts) in asked.iter().zip(&all) {
                    if constraint::accepts(parts, &target) {
                        continue;
                    }
                    let literal = &asked.literal;
                    let text = constraint::raise(&literal.text, &target)?;
                    let from = current.or(constraint::base(parts));
                    self.changes.push(Change {
                        path: path.to_path_buf(),
                        name: name.to_owned(),
                        from: literal.text.clone(),
                        to: text.clone(),
                        breaking: from.is_none_or(|from| constraint::is_breaking(from, &target)),
                        deferred: false,
                        undated: false,
                        shown: None,
                        release: search_page(self.project, Kind::Provider, address, &target),
                    });
                    let edits = self.edits.entry(path.to_path_buf()).or_default();
                    edits.push((literal.span.clone(), text.clone()));
                    raised.insert((path.to_path_buf(), literal.span.start), text);
                }
                for (path, locked) in &project.ignored {
                    let locked = locked.iter().flatten().find(|l| is_it(&l.address));
                    let Some(locked) = locked else { continue };
                    let known = project.constraints(parent(path), None).0;
                    let mut places = known.iter().map(place);
                    if places.any(|(path, at)| raised.contains_key(&(path.to_owned(), at))) {
                        warn!(
                            "{} still has {name} {}, since Git ignores it: run `terraform init -upgrade` or `tofu init -upgrade` there",
                            path.display(),
                            locked.version
                        );
                    }
                }
            }
        }

        for (path, locked, known, held, elsewhere, stale) in locks {
            let mut wanted = elsewhere;
            let mut places = known.iter().map(place);
            let is_raised = places.any(|(path, at)| raised.contains_key(&(path.to_owned(), at)));
            for (path, constraint) in known {
                wanted.extend(parts(path, constraint, &raised)?);
            }
            let search = self.search(Kind::Provider, &locked.address);
            let fits = |version: &Version| {
                constraint::accepts(&wanted, version) && constraint::accepts(&held, version)
            };
            let version = match search.newest(Some(&locked.version), fits).await? {
                Found::Move(version) => version,
                found => {
                    if !raised.is_empty() && !fits(&locked.version) {
                        bail!(
                            "{} has no version that every constraint accepts in {}",
                            locked.host,
                            path.display()
                        );
                    }
                    // It stays, and still has the constraints from before.
                    if is_raised {
                        let edit = locked.constrain(constraint::normal(&wanted));
                        self.edits.entry(path.clone()).or_default().extend(edit);
                    }
                    if matches!(found, Found::Wait) {
                        let version = locked.version.to_string();
                        self.changes.push(Change {
                            path: path.clone(),
                            name: name.to_owned(),
                            from: version.clone(),
                            to: version,
                            breaking: false,
                            deferred: true,
                            undated: false,
                            shown: None,
                            release: None,
                        });
                    }
                    continue;
                }
            };
            let release = search.package.page(&version);
            // A preview has no use for hashes, which can take large downloads.
            if !self.opts.dry_run {
                let hashes = search
                    .registry
                    .hashes(&search.package, &locked.version, &version, &locked.hashes)
                    .await?;
                let constraints =
                    (stale || !raised.is_empty()).then(|| constraint::normal(&wanted));
                let edits = locked.edits(&version, constraints, &hashes);
                self.edits.entry(path.clone()).or_default().extend(edits);
            }
            self.changes.push(Change {
                path: path.clone(),
                name: name.to_owned(),
                from: locked.version.to_string(),
                to: version.to_string(),
                breaking: constraint::is_breaking(&locked.version, &version),
                deferred: false,
                undated: false,
                shown: None,
                release,
            });
        }
        Ok(())
    }

    /// Puts the changes of `name` into one pull request, breaking or not.
    fn together(&mut self, name: &str) {
        let ours = self.changes.iter_mut().filter(|change| change.name == name);
        let mut ours = ours.filter(|change| !change.deferred).collect_vec();
        let breaking = ours.iter().any(|change| change.breaking);
        ours.iter_mut()
            .for_each(|change| change.breaking = breaking);
    }

    /// Raises the constraints on the module `name`. Terraform has no lock for
    /// modules, so one that accepts the newest version needs no change.
    async fn modules(&mut self, name: &str) -> Result<()> {
        if !self.opts.bump {
            return Ok(());
        }
        for Module {
            path,
            addresses,
            literal,
        } in &self.modules
        {
            // `plan` warns about the ones that several sources share.
            if addresses.iter().any(|address| address.name() != name) {
                continue;
            }
            let parts = constraint::parse(&literal.text)
                .wrap_err_with(|| format!("reading {}", path.display()))?;
            let searches = addresses.iter();
            let searches = searches.map(|address| self.search(Kind::Module, address));
            let searches = searches.collect_vec();
            let base = constraint::base(&parts);
            let fits = |version: &Version| {
                base.is_none_or(|base| version > base)
                    && !constraint::accepts(&parts, version)
                    && constraint::reaches(&parts, version)
            };
            let (to, breaking, deferred, release) = match newest_in_all(&searches, fits).await? {
                Found::Current => continue,
                Found::Wait => (literal.text.clone(), false, true, None),
                Found::Move(target) => (
                    constraint::raise(&literal.text, &target)?,
                    base.is_none_or(|base| constraint::is_breaking(base, &target)),
                    false,
                    searches
                        .first()
                        .and_then(|search| search.package.page(&target)),
                ),
            };
            if !deferred {
                let edits = self.edits.entry(path.to_path_buf()).or_default();
                edits.push((literal.span.clone(), to.clone()));
            }
            self.changes.push(Change {
                path: path.to_path_buf(),
                name: name.to_owned(),
                from: literal.text.clone(),
                to,
                breaking,
                deferred,
                undated: false,
                shown: None,
                release,
            });
        }
        Ok(())
    }
}

fn search_page(
    project: &Project,
    kind: Kind,
    address: &Address,
    version: &Version,
) -> Option<String> {
    Package::new(kind, address, project.default_host).page(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) -> Result<()> {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("below the root"))?;
        Ok(std::fs::write(path, text)?)
    }

    #[test]
    fn reads_a_project() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let provider = |name: &str, version: &str| {
            format!(
                "terraform {{\n  required_providers {{\n    {name} = {{ version = \"{version}\" }}\n  }}\n}}\n"
            )
        };
        assert!(Project::read(root, &[])?.names().is_empty());
        write(
            root,
            "env/main.tf",
            &(provider("aws", "~> 5.0") + "module \"x\" {\n  source = \"../modules/x\"\n}\n"),
        )?;
        write(root, "modules/x/main.tf", &provider("aws", ">= 4.0"))?;
        write(root, "modules/y/main.tf", &provider("random", "3.0.0"))?;
        write(
            root,
            "env/.terraform/modules/z/main.tf",
            &provider("http", "3.0.0"),
        )?;
        write(root, "broken/main.tf", "terraform {")?;
        let error = Project::read(root, &[]).err().expect("a broken file");
        assert!(format!("{error:#}").contains("main.tf"), "{error:#}");
        let project = Project::read(root, &["./broken".into()])?;
        assert_eq!(project.default_host, "registry.terraform.io");
        assert_eq!(
            Vec::from_iter(project.names()),
            ["hashicorp/aws", "hashicorp/random"]
        );
        // A lock is for the local modules its directory calls, too.
        let (constraints, complete) = project.constraints(Path::new("env"), Some(false));
        let texts = constraints.iter().map(|(_, c)| c.literal.text.as_str());
        assert_eq!(texts.collect_vec(), ["~> 5.0", ">= 4.0"]);
        assert!(complete);
        let call = "module \"g\" {\n  source = \"git::https://git.example/m\"\n}\n";
        write(root, "modules/x/calls.tf", call)?;
        let project = Project::read(root, &["broken".into()])?;
        assert!(!project.constraints(Path::new("env"), Some(false)).1);
        std::fs::remove_file(root.join("modules/x/calls.tf"))?;
        // Leaving a file out leaves what it asks for unknown.
        let project = Project::read(root, &["broken".into(), "modules/x".into()])?;
        assert!(!project.constraints(Path::new("env"), Some(false)).1);

        write(
            root,
            "env/.terraform.lock.hcl",
            "provider \"registry.opentofu.org/hashicorp/aws\" {\n  version = \"5.1.0\"\n}\n",
        )?;
        let project = Project::read(root, &["broken".into()])?;
        assert_eq!(project.default_host, "registry.opentofu.org");
        Ok(())
    }

    #[test]
    fn reads_the_files_each_tool_does() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions =
            |text: &str| format!("terraform {{\n  required_providers {{\n{text}\n  }}\n}}\n");
        write(root, "main.tf", &versions("aws = \"1.0\"\nhttp = \"1.0\""))?;
        write(
            root,
            "main.tofu",
            &versions("aws = \"2.0\"\nhttp = \"2.0\""),
        )?;
        write(root, "a_override.tf", &versions("http = \"3.0\""))?;
        write(
            root,
            "z_override.tf",
            &versions("http = { source = \"a/http\" }"),
        )?;
        write(
            root,
            "calls.tf",
            "module \"m\" {\n  source = \"a/b/c\"\n}\n",
        )?;
        let said = |exclude: &[PathBuf], opentofu: bool| -> Result<(String, bool)> {
            let project = Project::read(root, exclude)?;
            let (found, complete) = project.constraints(Path::new(""), Some(opentofu));
            Ok((
                found.iter().map(|(_, c)| &c.literal.text).join(" "),
                complete,
            ))
        };
        assert_eq!(said(&[], false)?, ("1.0".into(), false));
        assert_eq!(said(&[], true)?, ("2.0".into(), false));
        // An override of the module's source counts instead of it.
        write(root, "m/main.tf", &versions("dns = \"4.0\""))?;
        write(
            root,
            "b_override.tf",
            "module \"m\" {\n  source = \"./m\"\n}\n",
        )?;
        write(
            root,
            "c_override.tf",
            "module \"m\" {\n  version = \"1.0\"\n}\n",
        )?;
        assert_eq!(said(&[], false)?, ("1.0 4.0".into(), true));
        // Terraform has no use for the one that is left out. For OpenTofu it still
        // takes the place of `main.tf`.
        let exclude = ["main.tofu".into()];
        assert_eq!(said(&exclude, false)?, ("1.0 4.0".into(), true));
        assert_eq!(said(&exclude, true)?, ("4.0".into(), false));
        Ok(())
    }

    #[test]
    fn only_what_a_tool_uses_is_raised() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = |version: &str| {
            format!("terraform {{\n  required_providers {{\n    aws = \"{version}\"\n  }}\n}}\n")
        };
        write(root, "versions.tf", &versions(">= 7.0"))?;
        write(root, "versions.tofu", &versions("2.0"))?;
        write(root, "a/main.tf", &versions(">= 8.0"))?;
        write(root, "a/main_override.tf", &versions("3.0"))?;
        write(
            root,
            "calls.tf",
            "module \"m\" {\n  source = \"a/b/c\"\n  version = \"1.0\"\n}\n",
        )?;
        // The source stays when only the version is overridden.
        write(
            root,
            "calls_override.tf",
            "module \"m\" {\n  version = \"1.5\"\n}\n",
        )?;
        let asked = || -> Result<(String, String)> {
            let project = Project::read(root, &[])?;
            let (providers, modules) = project.asked();
            let modules = modules.iter();
            Ok((
                providers.iter().map(|(_, c)| &c.literal.text).join(" "),
                modules
                    .map(|m| {
                        format!(
                            "{} {} {}",
                            m.path.display(),
                            m.addresses.iter().map(Address::name).unique().join("|"),
                            m.literal.text
                        )
                    })
                    .join(" "),
            ))
        };
        // Without a lock file, the project can be for either tool.
        let module = "calls_override.tf a/b/c 1.5";
        assert_eq!(asked()?, ("3.0 >= 7.0 2.0".into(), module.into()));
        for (host, providers) in [
            ("registry.terraform.io", "3.0 >= 7.0"),
            ("registry.opentofu.org", "3.0 2.0"),
        ] {
            let lock = format!("provider \"{host}/hashicorp/aws\" {{\n  version = \"2.0.0\"\n}}\n");
            write(root, LOCK, &lock)?;
            assert_eq!(asked()?, (providers.into(), module.into()));
        }
        Ok(())
    }

    #[test]
    fn a_directory_is_for_the_tools_that_lead_to_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = |version: &str| {
            format!("terraform {{\n  required_providers {{\n    aws = \"{version}\"\n  }}\n}}\n")
        };
        for (dir, host) in [
            ("a", "registry.terraform.io"),
            ("b", "registry.opentofu.org"),
        ] {
            let lock = format!("provider \"{host}/hashicorp/aws\" {{\n  version = \"5.1.0\"\n}}\n");
            write(root, &format!("{dir}/{LOCK}"), &lock)?;
        }
        write(root, "a/main.tf", &versions("1.0"))?;
        let call = "module \"m\" {\n  source = \"../m\"\n}\n";
        write(root, "b/main.tf", &versions(">= 99.0"))?;
        write(root, "b/main.tofu", &(versions("2.0") + call))?;
        write(root, "m/main.tf", &versions(">= 98.0"))?;
        write(root, "m/main.tofu", &versions("3.0"))?;
        let texts = || -> Result<String> {
            let project = Project::read(root, &[])?;
            let (providers, _) = project.asked();
            Ok(providers.iter().map(|(_, c)| &c.literal.text).join(" "))
        };
        assert_eq!(texts()?, "1.0 2.0 3.0");
        write(root, "a/calls.tf", call)?;
        assert_eq!(texts()?, "1.0 2.0 >= 98.0 3.0");
        Ok(())
    }

    #[test]
    fn a_module_is_in_the_registry_of_each_tool_that_uses_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let module = |rest: &str| {
            format!(
                "module \"m\" {{\n  source = {rest}\n}}\nterraform {{\n  required_providers {{\n    aws = \"5.1.0\"\n  }}\n}}\n"
            )
        };
        let called = module("\"a/b/c\"\n  version = \"1.0\"");
        write(root, "m/main.tf", &called)?;
        for (dir, host, all) in [
            ("a", REGISTRIES[1], &REGISTRIES[1..]),
            ("b", REGISTRIES[0], &REGISTRIES[..]),
        ] {
            write(root, &format!("{dir}/main.tf"), &module("\"../m\""))?;
            let lock = format!("provider \"{host}/hashicorp/aws\" {{\n  version = \"5.1.0\"\n}}\n");
            write(root, &format!("{dir}/{LOCK}"), &lock)?;
            let project = Project::read(root, &[])?;
            let (_, modules) = project.asked();
            assert_eq!(modules.len(), 1);
            let hosts = modules[0].addresses.iter().flat_map(|a| a.host.as_deref());
            assert_eq!(
                hosts.sorted().collect_vec(),
                all.iter().copied().sorted().collect_vec()
            );
        }
        // One that no lock file leads to can be either tool's.
        write(root, "other/main.tf", &called)?;
        let project = Project::read(root, &[])?;
        let (_, modules) = project.asked();
        let other = modules.iter().find(|m| m.path.starts_with("other"));
        assert_eq!(other.map(|module| module.addresses.len()), Some(1));
        Ok(())
    }

    #[test]
    fn a_provider_is_in_the_registry_of_each_tool_that_uses_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = "terraform {\n  required_providers {\n    aws = \"5.1.0\"\n  }\n}\n";
        for (dir, host) in [("a", REGISTRIES[0]), ("b", REGISTRIES[1])] {
            write(root, &format!("{dir}/main.tf"), versions)?;
            let lock = format!("provider \"{host}/hashicorp/aws\" {{\n  version = \"5.1.0\"\n}}\n");
            write(root, &format!("{dir}/{LOCK}"), &lock)?;
        }
        // Only OpenTofu loads this one, which has no lock file.
        write(root, "c/main.tofu", versions)?;
        let project = Project::read(root, &[])?;
        let addresses = project.provider_addresses();
        let hosts = addresses.iter().map(|((path, _), addresses)| {
            let hosts = addresses.iter().flat_map(|a| a.host.as_deref());
            (*path, hosts.collect_vec())
        });
        assert_eq!(
            hosts.collect_vec(),
            [
                (Path::new("a/main.tf"), vec![REGISTRIES[0]]),
                (Path::new("b/main.tf"), vec![REGISTRIES[1]]),
                (Path::new("c/main.tofu"), vec![REGISTRIES[1]]),
            ]
        );
        Ok(())
    }

    #[test]
    fn a_broken_file_stops_only_a_tool_that_loads_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = "terraform {\n  required_providers {\n    aws = \"5.1.0\"\n  }\n}\n";
        let lock = |host: &str| {
            let text = format!("provider \"{host}/hashicorp/aws\" {{\n  version = \"5.1.0\"\n}}\n");
            write(root, LOCK, &text)
        };
        write(root, "versions.tf", versions)?;
        write(root, "main.tofu", "resource {")?;
        assert!(Project::read(root, &[]).is_err());
        lock(REGISTRIES[0])?;
        Project::read(root, &[])?;
        lock(REGISTRIES[1])?;
        assert!(Project::read(root, &[]).is_err());
        // OpenTofu has `main.tofu` instead.
        write(root, "main.tf", "resource {")?;
        write(root, "main.tofu", "")?;
        Project::read(root, &[])?;
        lock(REGISTRIES[0])?;
        assert!(Project::read(root, &[]).is_err());
        Ok(())
    }

    #[test]
    fn hidden_files_do_not_count() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = |version: &str| {
            format!("terraform {{\n  required_providers {{\n    aws = \"{version}\"\n  }}\n}}\n")
        };
        write(root, "main.tf", &versions("1.0"))?;
        write(root, ".old.tf", &versions("2.0"))?;
        write(root, ".broken.tofu", "resource {")?;
        write(root, ".more.tf.json", "{}")?;
        write(root, "_more.tf", &versions("3.0"))?;
        let project = Project::read(root, &[])?;
        let (constraints, complete) = project.constraints(Path::new(""), None);
        let texts = constraints.iter().map(|(_, c)| c.literal.text.as_str());
        assert_eq!(texts.sorted().collect_vec(), ["1.0", "3.0"]);
        assert!(complete);
        assert_eq!(project.default_host, REGISTRIES[0]);
        Ok(())
    }

    #[test]
    fn a_version_that_cannot_be_read_is_not_a_missing_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = |value: &str| {
            format!("terraform {{\n  required_providers {{\n    aws = {value}\n  }}\n}}\n")
        };
        for (value, complete) in [
            ("\"~> 5.0\"", true),
            ("{ source = \"hashicorp/aws\" }", true),
            ("\"~> 5.\\u0030\"", false),
            ("{ version = \"~> 5.\\u0030\" }", false),
            (
                "{ source = \"acme/a\\u0077s\", version = \"~> 5.0\" }",
                false,
            ),
        ] {
            write(root, "main.tf", &versions(value))?;
            let project = Project::read(root, &[])?;
            let (_, all) = project.constraints(Path::new(""), Some(false));
            assert_eq!(all, complete, "{value}");
            // It is not a provider by the name it has here, either.
            assert_eq!(project.asked().0.is_empty(), value != "\"~> 5.0\"");
        }
        Ok(())
    }

    #[test]
    fn a_shared_module_version_has_every_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let call = |line: &str| format!("module \"m\" {{\n  {line}\n}}\n");
        write(root, "main.tf", &call("source = \"a/b/c\""))?;
        write(root, "main.tofu", &call("source = \"d/e/f\""))?;
        write(root, "override.tf", &call("version = \"1.0\""))?;
        write(root, LOCK, "not a lock file")?;
        // Git ignoring a lock file does not make its constraints go away.
        write(root, ".gitignore", LOCK)?;
        std::fs::create_dir(root.join(".git"))?;
        let project = Project::read(root, &[LOCK.into()])?;
        let (_, modules) = project.asked();
        assert_eq!(modules.len(), 1);
        let names = || -> Result<Vec<String>> {
            let project = Project::read(root, &[LOCK.into()])?;
            let (_, modules) = project.asked();
            Ok(modules[0]
                .addresses
                .iter()
                .map(Address::name)
                .unique()
                .collect())
        };
        assert_eq!(names()?, ["a/b/c", "d/e/f"]);
        // With and without its registry, it is one module.
        write(
            root,
            "main.tofu",
            &call("source = \"registry.terraform.io/a/b/c\""),
        )?;
        assert_eq!(names()?, ["a/b/c"]);
        // Which providers an excluded lock file has can stay unknown.
        assert!(project.kept[Path::new(LOCK)].is_none());
        Ok(())
    }

    #[test]
    fn keeps_what_a_lock_says_when_either_tool_can_have_written_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let versions = |source: &str, version: &str| {
            format!(
                "terraform {{\n  required_providers {{\n    aws = {{\n      source = \"{source}\"\n      version = \"{version}\"\n    }}\n  }}\n}}\n"
            )
        };
        let hosted = "registry.terraform.io/hashicorp/aws";
        write(root, "main.tf", &versions(hosted, ">= 5.0"))?;
        let lock = format!("provider \"{hosted}\" {{\n  version = \"5.1.0\"\n}}\n");
        write(root, LOCK, &lock)?;
        let read = || -> Result<(Option<bool>, String, bool)> {
            let project = Project::read(root, &[])?;
            let tool = project.tools[Path::new(LOCK)];
            let (found, complete) = project.constraints(Path::new(""), tool);
            let found = found.iter().map(|(_, c)| &c.literal.text).join(" ");
            Ok((tool, found, complete))
        };
        // It makes no difference as long as both read the same files.
        assert_eq!(read()?, (None, ">= 5.0".into(), true));
        write(root, "main.tofu", &versions(hosted, "~> 5.0"))?;
        assert_eq!(read()?, (None, ">= 5.0 ~> 5.0".into(), false));
        // OpenTofu has a provider without a host from another registry.
        write(root, "main.tofu", &versions("hashicorp/aws", "~> 5.0"))?;
        assert_eq!(read()?, (Some(false), ">= 5.0".into(), true));
        Ok(())
    }

    #[test]
    fn only_files_that_a_tool_loads_leave_something_unknown() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let partial = |exclude: &[PathBuf]| -> Result<[bool; 2]> {
            let project = Project::read(root, exclude)?;
            Ok([false, true].map(|tool| project.is_partial(Path::new(""), Some(tool))))
        };
        write(
            root,
            "main.tf",
            "provider \"aws\" {\n  version = \"1.0\"\n}\n",
        )?;
        assert_eq!(partial(&[])?, [true, true]);
        // OpenTofu has this one instead, also when mise leaves it out.
        write(root, "main.tofu", "")?;
        assert_eq!(partial(&[])?, [true, false]);
        write(root, "main.tf", "")?;
        assert_eq!(partial(&["main.tofu".into()])?, [false, true]);
        let project = Project::read(root, &["main.tofu".into()])?;
        assert!(project.loaded(Path::new(""), true).is_empty());
        std::fs::remove_file(root.join("main.tofu"))?;
        write(root, "more.tofu.json", "{}")?;
        assert_eq!(partial(&[])?, [false, true]);
        write(root, "more.tf.json", "{}")?;
        assert_eq!(partial(&[])?, [true, true]);
        Ok(())
    }

    #[test]
    fn a_file_git_ignores_is_not_read_but_known() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::create_dir(root.join(".git"))?;
        write(root, ".gitignore", "*override.tf\n")?;
        write(root, "main.tf", "")?;
        let complete = || -> Result<bool> {
            let project = Project::read(root, &[])?;
            Ok(project.constraints(Path::new(""), None).1)
        };
        assert!(complete()?);
        write(root, "override.tf", "")?;
        assert!(!complete()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_counts_where_it_is() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let text = "terraform {\n  required_providers {\n    aws = \"1.0\"\n  }\n}\n";
        write(root, "shared/versions.tf", text)?;
        write(root, "env/main.tf", "")?;
        symlink("../shared/versions.tf", root.join("env/versions.tf"))?;
        let constraints = |exclude: &[PathBuf]| -> Result<(Vec<PathBuf>, bool)> {
            let project = Project::read(root, exclude)?;
            let (found, complete) = project.constraints(Path::new("env"), Some(false));
            Ok((
                found.iter().map(|(path, _)| path.to_path_buf()).collect(),
                complete,
            ))
        };
        assert_eq!(constraints(&[])?, (vec!["shared/versions.tf".into()], true));
        assert_eq!(constraints(&["shared".into()])?, (vec![], false));
        assert_eq!(constraints(&["env/versions.tf".into()])?, (vec![], false));
        // So does one in a directory with nothing else.
        std::fs::create_dir(root.join("links"))?;
        symlink("../shared/versions.tf", root.join("links/versions.tf"))?;
        // Its own name matters, not that of the file it leads to.
        let hidden = "terraform {\n  required_providers {\n    http = \"4.0\"\n  }\n}\n";
        write(root, "hidden/.shared.tf", hidden)?;
        write(root, "hidden/.unused.tf", hidden)?;
        symlink(".shared.tf", root.join("hidden/versions.tf"))?;
        let project = Project::read(root, &[])?;
        let (found, complete) = project.constraints(Path::new("hidden"), Some(false));
        let paths = found.iter().map(|(path, _)| *path).collect_vec();
        assert_eq!(paths, [Path::new("hidden/.shared.tf")]);
        assert!(complete);
        std::fs::remove_dir_all(root.join("hidden"))?;
        let project = Project::read(root, &[])?;
        let (found, complete) = project.constraints(Path::new("links"), Some(false));
        assert_eq!((found.len(), complete), (1, true));
        symlink("missing.tf", root.join("env/other.tf"))?;
        assert!(!constraints(&[])?.1);
        symlink("elsewhere", root.join("env").join(LOCK))?;
        assert!(constraints(&[]).is_err());
        // Which lock files there are does not depend on what the files say.
        write(root, "broken.tf", "terraform {")?;
        assert_eq!(Terraform.locks(root)?, [Path::new("env").join(LOCK)]);
        Ok(())
    }
}
