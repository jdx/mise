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
use eyre::{Result, WrapErr, bail};
use itertools::Itertools;
use jiff::Timestamp;
use semver::Version;

use self::config::{Address, Config, Constraint, Locked, REGISTRIES, Source};
use self::constraint::Part;
use self::registry::{Kind, Package, Registry};
use super::DepsUpgrade;
use super::ci::files;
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
        Ok(Project::read(root, &[])?.locks.into_keys().collect())
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        // The project and its registries choose the hosts, so none of them gets
        // a netrc login.
        mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(plan(root, opts))).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(Project::read(root, &opts.exclude_path)?.names())
    }
}

struct File<T> {
    text: String,
    says: T,
}

/// The project's files, by path relative to it.
struct Project {
    configs: BTreeMap<PathBuf, File<Config>>,
    locks: BTreeMap<PathBuf, File<Vec<Locked>>>,
    /// Symlinks to one of `configs`, with which one.
    links: BTreeMap<PathBuf, PathBuf>,
    /// The directories with configuration that is not read: a `*.tf.json` file,
    /// an excluded one, or a symlink to something that is not in `configs`.
    unread: BTreeSet<PathBuf>,
    /// The registry an address without a host means.
    default_host: &'static str,
}

impl Project {
    fn read(root: &Path, exclude: &[PathBuf]) -> Result<Self> {
        let mut project = Self {
            configs: BTreeMap::new(),
            locks: BTreeMap::new(),
            links: BTreeMap::new(),
            unread: BTreeSet::new(),
            default_host: REGISTRIES[0],
        };
        let mut opentofu = false;
        for path in files(root, false) {
            let path = path?;
            // Terraform's own copies of modules and providers, which some
            // projects commit.
            if path.iter().any(|part| part == ".terraform") {
                continue;
            }
            let excluded = is_excluded(&path, exclude);
            let name = path.file_name().and_then(|name| name.to_str());
            let is_lock = name == Some(LOCK);
            let json = |name: &str| name.ends_with(".tf.json") || name.ends_with(".tofu.json");
            if name.is_some_and(json) || excluded && is_config(&path) {
                project.unread.insert(parent(&path).to_owned());
            }
            if excluded {
                continue;
            }
            let tofu = path
                .extension()
                .is_some_and(|extension| extension == "tofu");
            opentofu |= tofu || name == Some(".opentofu-version");
            if !is_lock && !is_config(&path) {
                continue;
            }
            let mut read = || -> Result<()> {
                let text = std::fs::read_to_string(root.join(&path))?;
                if is_lock {
                    let says = Locked::read_all(&text)?;
                    project.locks.insert(path.clone(), File { text, says });
                } else {
                    let says = Config::read(&text)?;
                    project.configs.insert(path.clone(), File { text, says });
                }
                Ok(())
            };
            read().wrap_err_with(|| format!("reading {}", path.display()))?;
        }
        project.read_links(root, exclude)?;
        let locked = project.locks.values().flat_map(|lock| &lock.says);
        let hosts: BTreeSet<&str> = locked.map(|locked| locked.host.as_str()).collect();
        if !hosts.contains(REGISTRIES[0]) && (hosts.contains(REGISTRIES[1]) || opentofu) {
            project.default_host = REGISTRIES[1];
        }
        Ok(project)
    }

    /// Finds the symlinks next to the files that were read, which the walk over
    /// the project leaves out.
    fn read_links(&mut self, root: &Path, exclude: &[PathBuf]) -> Result<()> {
        let real = dunce::canonicalize(root)?;
        let files = self.configs.keys().chain(self.locks.keys());
        let dirs: BTreeSet<PathBuf> = files.map(|path| parent(path).to_owned()).collect();
        for dir in dirs {
            for entry in std::fs::read_dir(root.join(&dir))? {
                let entry = entry?;
                let path = dir.join(entry.file_name());
                let is_lock = path.file_name().is_some_and(|name| name == LOCK);
                if !entry.file_type()?.is_symlink() || !(is_lock || is_config(&path)) {
                    continue;
                }
                let excluded = is_excluded(&path, exclude);
                if is_lock {
                    if !excluded {
                        bail!("refusing to follow symlink {}", path.display());
                    }
                    continue;
                }
                let target = dunce::canonicalize(root.join(&path)).ok();
                let target =
                    target.and_then(|path| Some(path.strip_prefix(&real).ok()?.to_owned()));
                match target.filter(|path| !excluded && self.configs.contains_key(path)) {
                    Some(target) => {
                        self.links.insert(path, target);
                    }
                    None => {
                        self.unread.insert(dir.clone());
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the lock file with `locked` is OpenTofu's.
    fn is_opentofu(&self, locked: &Locked) -> bool {
        match REGISTRIES.contains(&locked.host.as_str()) {
            true => locked.host == REGISTRIES[1],
            false => self.default_host == REGISTRIES[1],
        }
    }

    /// The configuration that Terraform, or OpenTofu, loads from `dir`, with the
    /// file each is in: first the files that override nothing, then the ones
    /// that do, in the order they apply.
    fn loaded(&self, dir: &Path, opentofu: bool) -> Vec<(bool, &Path, &Config)> {
        let files = self.configs.keys().map(|path| (path, path));
        let files = files.chain(&self.links);
        let files = files.filter(|(name, _)| parent(name) == dir).collect_vec();
        let names: BTreeSet<&Path> = files.iter().map(|(name, _)| name.as_path()).collect();
        let is_loaded = |name: &Path| match name.extension().is_some_and(|e| e == "tofu") {
            true => opentofu,
            // OpenTofu takes `x.tofu` instead of `x.tf`.
            false => !opentofu || !names.contains(name.with_extension("tofu").as_path()),
        };
        let files = files.iter().filter(|(name, _)| is_loaded(name));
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

    fn names(&self) -> BTreeSet<String> {
        let asked = self.configs.values().flat_map(|file| {
            let Config {
                providers, modules, ..
            } = &file.says;
            providers.iter().chain(modules).map(|c| c.address.name())
        });
        let locked = self.locks.values().flat_map(|file| &file.says);
        asked
            .chain(locked.map(|locked| locked.address.name()))
            .collect()
    }

    /// The constraints on providers that the module in `dir` and the local
    /// modules it calls have, with the file each is in, as Terraform or OpenTofu
    /// reads them. The lock file in `dir`
    /// is for all of them. Also whether that is every constraint there is,
    /// which it is not when one of them calls a module that is elsewhere.
    fn constraints(&self, dir: &Path, opentofu: bool) -> (Vec<(&Path, &Constraint)>, bool) {
        let (mut found, mut seen) = (vec![], BTreeSet::new());
        let mut complete = true;
        let mut left = vec![dir.to_owned()];
        while let Some(dir) = left.pop() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            let here = self.loaded(&dir, opentofu);
            // The last file that overrides a provider or a call decides.
            let (mut provider, mut called) = (BTreeMap::new(), BTreeMap::new());
            for (index, (_, _, config)) in here.iter().enumerate().filter(|(_, f)| f.0) {
                provider.extend(config.requires.iter().map(|name| (name.as_str(), index)));
                let calls = config.calls.iter();
                let calls = calls.filter(|(_, source)| *source != Source::Unsaid);
                called.extend(calls.map(|(name, _)| (name.as_str(), index)));
            }
            let counts = |decides: &BTreeMap<&str, usize>, name: &str, index: usize| {
                decides.get(name).is_none_or(|last| *last == index)
            };
            complete &= !here.is_empty() && !self.unread.contains(&dir);
            for (index, (overrides, path, config)) in here.into_iter().enumerate() {
                let providers = config.providers.iter();
                let providers = providers.filter(|c| counts(&provider, &c.name, index));
                found.extend(providers.map(|constraint| (path, constraint)));
                let calls = config.calls.iter();
                for (_, source) in calls.filter(|(name, _)| counts(&called, name, index)) {
                    let below = match source {
                        Source::Local(call) => config::below(&dir, call),
                        Source::Unsaid if overrides => continue,
                        Source::Unsaid | Source::Elsewhere => None,
                    };
                    match below {
                        Some(dir) => left.push(dir),
                        None => complete = false,
                    }
                }
            }
        }
        (found, complete)
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

fn is_config(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "tf" || e == "tofu")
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
    /// The newest release after `current` that `fits`.
    async fn newest(
        &self,
        current: Option<&Version>,
        fits: impl Fn(&Version) -> bool,
    ) -> Result<Found> {
        let releases = self.registry.releases(&self.package).await?;
        let newer = releases
            .into_iter()
            .map(|release| release.version)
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
        let found = first.newest(None, fits).await?;
        let Found::Move(version) = found else {
            return Ok(found);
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

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let project = Project::read(root, &opts.exclude_path)?;
    let names = project.names();
    if names.is_empty() {
        bail!(
            "terraform found no {LOCK} and no version of a provider or module in {}",
            root.display()
        );
    }
    for name in &opts.package {
        if !names.contains(name) {
            bail!("no {LOCK} or *.tf file has a version of {name}");
        }
    }
    let selected = |name: &String| {
        (opts.package.is_empty() || opts.package.contains(name))
            && !opts.exclude_package.contains(name)
    };
    let mut updates = Updates {
        project: &project,
        opts,
        cutoff: cutoff(opts)?,
        registry: Registry::default(),
        edits: Edits::new(),
        changes: vec![],
    };
    for name in names.iter().filter(|name| selected(name)) {
        let update = async {
            updates.providers(name).await?;
            updates.modules(name).await
        };
        update
            .await
            .wrap_err_with(|| format!("looking for updates of {name}"))?;
    }
    let Updates {
        mut edits, changes, ..
    } = updates;
    let mut plan = Plan::default();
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
    opts: &'a DepsUpgrade,
    cutoff: Option<Timestamp>,
    registry: Registry,
    edits: Edits,
    changes: Vec<Change>,
}

impl Updates<'_> {
    fn search(&self, kind: Kind, address: &Address) -> Search<'_> {
        let exempt = self.opts.age_exclude.contains(&address.name());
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
        let asked = project.configs.iter().flat_map(|(path, file)| {
            let providers = file.says.providers.iter();
            providers.map(move |constraint| (path.as_path(), constraint))
        });
        let asked = asked.filter(|(_, c)| is_it(&c.address)).collect_vec();
        let locks = project.locks.iter().flat_map(|(path, file)| {
            let locked = file.says.iter().map(move |locked| (path, locked));
            locked.filter(|(_, locked)| is_it(&locked.address))
        });
        // Each lock, with the constraints it has for the provider in files
        // here, and the ones it has from modules that are elsewhere.
        let locks = locks
            .map(|(path, locked)| {
                let opentofu = project.is_opentofu(locked);
                let (known, complete) = project.constraints(parent(path), opentofu);
                let known = known.into_iter().filter(|(_, c)| is_it(&c.address));
                let known = known.collect_vec();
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
                Ok((path, locked, known, elsewhere, stale))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut raised = BTreeMap::new();
        if self.opts.bump
            && let Some((_, first)) = asked.first()
        {
            let elsewhere = locks.iter().flat_map(|(.., elsewhere, _)| elsewhere);
            let elsewhere: Vec<Part> = elsewhere.cloned().collect();
            let all = asked.iter().map(|(path, c)| parts(path, c, &raised));
            let all = all.collect::<Result<Vec<_>>>()?;
            let address = locks
                .first()
                .map_or(&first.address, |(_, l, ..)| &l.address);
            let addresses = locks.iter().map(|(_, l, ..)| &l.address);
            let addresses = addresses.chain(asked.iter().map(|(_, c)| &c.address));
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
                        shown: None,
                        release: search_page(self.project, Kind::Provider, address, &target),
                    });
                    let edits = self.edits.entry(path.to_path_buf()).or_default();
                    edits.push((literal.span.clone(), text.clone()));
                    raised.insert((path.to_path_buf(), literal.span.start), text);
                }
            }
        }

        for (path, locked, known, elsewhere, stale) in locks {
            let mut wanted = elsewhere;
            for (path, constraint) in known {
                wanted.extend(parts(path, constraint, &raised)?);
            }
            let search = self.search(Kind::Provider, &locked.address);
            let fits = |version: &Version| constraint::accepts(&wanted, version);
            let version = match search.newest(Some(&locked.version), fits).await? {
                Found::Current if raised.is_empty() || fits(&locked.version) => continue,
                Found::Current => bail!(
                    "{} has no version that every constraint accepts in {}",
                    locked.host,
                    path.display()
                ),
                Found::Wait => {
                    let version = locked.version.to_string();
                    self.changes.push(Change {
                        path: path.clone(),
                        name: name.to_owned(),
                        from: version.clone(),
                        to: version,
                        breaking: false,
                        deferred: true,
                        shown: None,
                        release: None,
                    });
                    continue;
                }
                Found::Move(version) => version,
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
                shown: None,
                release,
            });
        }
        // One package's changes go into one pull request, breaking or not.
        let ours = self.changes.iter_mut().filter(|change| change.name == name);
        let mut ours = ours.filter(|change| !change.deferred).collect_vec();
        let breaking = ours.iter().any(|change| change.breaking);
        ours.iter_mut()
            .for_each(|change| change.breaking = breaking);
        Ok(())
    }

    /// Raises the constraints on the module `name`. Terraform has no lock for
    /// modules, so one that accepts the newest version needs no change.
    async fn modules(&mut self, name: &str) -> Result<()> {
        if !self.opts.bump {
            return Ok(());
        }
        for (path, file) in &self.project.configs {
            let modules = file.says.modules.iter();
            for module in modules.filter(|module| module.address.name() == name) {
                let literal = &module.literal;
                let parts = constraint::parse(&literal.text)
                    .wrap_err_with(|| format!("reading {}", path.display()))?;
                let search = self.search(Kind::Module, &module.address);
                let fits = |version: &Version| {
                    !constraint::accepts(&parts, version) && constraint::reaches(&parts, version)
                };
                let base = constraint::base(&parts);
                let (to, breaking, deferred, release) = match search.newest(base, fits).await? {
                    Found::Current => continue,
                    Found::Wait => (literal.text.clone(), false, true, None),
                    Found::Move(target) => (
                        constraint::raise(&literal.text, &target)?,
                        base.is_none_or(|base| constraint::is_breaking(base, &target)),
                        false,
                        search.package.page(&target),
                    ),
                };
                if !deferred {
                    let edits = self.edits.entry(path.clone()).or_default();
                    edits.push((literal.span.clone(), to.clone()));
                }
                self.changes.push(Change {
                    path: path.clone(),
                    name: name.to_owned(),
                    from: literal.text.clone(),
                    to,
                    breaking,
                    deferred,
                    shown: None,
                    release,
                });
            }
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
        let (constraints, complete) = project.constraints(Path::new("env"), false);
        let texts = constraints.iter().map(|(_, c)| c.literal.text.as_str());
        assert_eq!(texts.collect_vec(), ["~> 5.0", ">= 4.0"]);
        assert!(complete);
        let call = "module \"g\" {\n  source = \"git::https://git.example/m\"\n}\n";
        write(root, "modules/x/calls.tf", call)?;
        let project = Project::read(root, &["broken".into()])?;
        assert!(!project.constraints(Path::new("env"), false).1);
        std::fs::remove_file(root.join("modules/x/calls.tf"))?;
        // Leaving a file out leaves what it asks for unknown.
        let project = Project::read(root, &["broken".into(), "modules/x".into()])?;
        assert!(!project.constraints(Path::new("env"), false).1);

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
            let (found, complete) = project.constraints(Path::new(""), opentofu);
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
        assert_eq!(
            said(&["main.tofu".into()], false)?,
            ("1.0 4.0".into(), false)
        );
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
            let (found, complete) = project.constraints(Path::new("env"), false);
            Ok((
                found.iter().map(|(path, _)| path.to_path_buf()).collect(),
                complete,
            ))
        };
        assert_eq!(constraints(&[])?, (vec!["shared/versions.tf".into()], true));
        assert_eq!(constraints(&["shared".into()])?, (vec![], false));
        assert_eq!(constraints(&["env/versions.tf".into()])?, (vec![], false));
        symlink("missing.tf", root.join("env/other.tf"))?;
        assert!(!constraints(&[])?.1);
        symlink("elsewhere", root.join("env").join(LOCK))?;
        assert!(constraints(&[]).is_err());
        Ok(())
    }
}
