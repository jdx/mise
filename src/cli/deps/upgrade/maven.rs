//! Updates the versions in pom.xml files: of dependencies, BOMs, plugins,
//! extensions and parents. mise asks the repositories itself, so Maven does not
//! run.
mod pom;
pub(super) mod repo;
mod settings;
pub(super) mod version;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use eyre::{OptionExt, Result, WrapErr};
use itertools::Itertools;
use jiff::Timestamp;

use self::pom::{Kind, Pom, Repositories, Wanted};
use self::repo::{Package, Repo};
use self::settings::Settings;
use super::DepsUpgrade;
use super::pins::{self, Pin, Registry, Release, Rules};
use super::planner::{Plan, Planner, Takes};
use super::tools::Tools;
use super::xml::{self, Value};

/// How many parents a parent can have.
const PARENTS: usize = 10;

pub(super) struct Maven;

#[async_trait(?Send)]
impl Planner for Maven {
    fn name(&self) -> &'static str {
        "maven"
    }

    fn title(&self) -> &'static str {
        "Update Maven dependencies"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: true,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(!Project::read(root, &[])?.pins.is_empty())
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        // The project chooses the hosts, so none of them gets a netrc login.
        mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(plan(root, opts))).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(pins::names(&Project::read(root, &opts.exclude_path)?.pins))
    }
}

/// A place with a version, and a package that takes it from there.
type Taken = (PathBuf, usize, String);

struct Project {
    files: BTreeMap<PathBuf, String>,
    poms: BTreeMap<PathBuf, Pom>,
    /// The packages the project itself builds, with where.
    own: BTreeMap<Package, PathBuf>,
    pins: Vec<Pin>,
    /// The files that use each version, and as what.
    used: BTreeMap<Taken, BTreeSet<(PathBuf, Kind)>>,
}

/// `path` with a `..` only at its start, where it leads out of the project.
fn upward(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        let is_named = matches!(plain.components().next_back(), Some(Component::Normal(_)));
        match part {
            Component::CurDir => {}
            Component::ParentDir if is_named => drop(plain.pop()),
            part => plain.push(part),
        }
    }
    plain
}

/// The text of the file at `path`, whether mise can edit it, and what it says.
fn read_pom(
    root: &Path,
    path: &Path,
    given: &BTreeMap<String, String>,
) -> Result<(String, bool, Pom)> {
    let (text, is_editable) = xml::decoded(std::fs::read(root.join(path))?);
    let dir = root.join(path);
    let dir = dir.parent().unwrap_or(root).display().to_string();
    let pom = Pom::parse(&text, &dir, given)?;
    Ok((text, is_editable, pom))
}

/// Where Maven's folder on this machine can be.
pub(super) fn local(tools: &Tools) -> Result<Vec<PathBuf>> {
    settings::local(tools)
}

impl Project {
    /// Adds the parents that the search for files leaves out: links, what Git
    /// ignores, and those above the project. What they say counts, and mise edits none of them.
    fn add_missed(
        &mut self,
        root: &Path,
        paths: &[PathBuf],
        given: &BTreeMap<String, String>,
    ) -> Result<()> {
        let mut next: Vec<_> = self.poms.keys().cloned().collect();
        while let Some(path) = next.pop() {
            let Some(parent) = &self.poms[&path].parent else {
                continue;
            };
            let near = parent.path.as_ref();
            let near = near.and_then(|near| Some(upward(&path.parent()?.join(near))));
            let Some(near) = near else { continue };
            for file in [near.clone(), near.join("pom.xml")] {
                let is_known = paths.contains(&file) || self.poms.contains_key(&file);
                if is_known || !root.join(&file).is_file() {
                    continue;
                }
                let read = read_pom(root, &file, given);
                let (.., pom) = read.wrap_err_with(|| format!("reading {}", file.display()))?;
                if pom.package.as_ref() != Some(&parent.package) {
                    continue;
                }
                // An edit of the file it leads to would not count what uses the link.
                let target = root.join(&file).canonicalize()?;
                let target = target.strip_prefix(root.canonicalize()?);
                if let Ok(target) = target.map(Path::to_owned)
                    && self.files.remove(&target).is_some()
                {
                    warn_once!(
                        "not updating {}: {} is a link to it",
                        target.display(),
                        file.display()
                    );
                }
                let own = self.own.entry(parent.package.clone());
                own.or_insert_with(|| file.clone());
                self.poms.insert(file.clone(), pom);
                next.push(file);
                break;
            }
        }
        Ok(())
    }

    fn read(root: &Path, exclude: &[PathBuf]) -> Result<Self> {
        let args = std::env::var(settings::ARGS).unwrap_or_default();
        Self::read_with(root, exclude, &args)
    }

    /// Reads it with `args` for Maven.
    fn read_with(root: &Path, exclude: &[PathBuf], args: &str) -> Result<Self> {
        let mut project = Self {
            files: BTreeMap::new(),
            poms: BTreeMap::new(),
            own: BTreeMap::new(),
            pins: vec![],
            used: BTreeMap::new(),
        };
        let given = settings::given(root, args)?;
        let paths = super::ci::included(root, &[])?;
        for path in paths.iter().cloned() {
            if !path.ends_with("pom.xml") && !path.ends_with(".mvn/extensions.xml") {
                continue;
            }
            match read_pom(root, &path, &given) {
                Ok((text, is_editable, pom)) => {
                    if let Some(package) = &pom.package {
                        project.own.insert(package.clone(), path.clone());
                    }
                    // What it says still counts for the other files.
                    match is_editable {
                        true => drop(project.files.insert(path.clone(), text)),
                        false => warn_once!("not updating {}: it is not UTF-8", path.display()),
                    }
                    project.poms.insert(path, pom);
                }
                // A template of a pom.xml is not one yet.
                Err(err) => warn_once!("not updating {}: {err}", path.display()),
            }
        }
        project.add_missed(root, &paths, &given)?;
        let mut pins = vec![];
        let mut used_by: BTreeMap<Taken, BTreeSet<_>> = BTreeMap::new();
        // The versions that have to stay, such as those of the project's modules.
        let mut own = BTreeSet::new();
        // The properties that count in a way mise cannot follow, by user.
        let mut loose = vec![];
        let mut heirs: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
        for path in project.poms.keys() {
            for (above, _) in project.chain(path) {
                heirs.entry(above).or_default().push(path);
            }
        }
        for (above, pom) in &project.poms {
            loose.extend(pom.parts.iter().map(|name| (above.clone(), name.clone())));
            // A child has what it inherits from its own repositories, and can set
            // the property to something else.
            let uses = pom.uses.iter().flat_map(|used| {
                let heirs = heirs[above.as_path()].iter().copied();
                let users = heirs.filter(|heir| used.inherited || *heir == above);
                users.map(move |user| (user, used)).collect_vec()
            });
            for (path, used) in uses {
                let is_own = project.own.contains_key(&used.package);
                let place = match &used.version {
                    Wanted::Literal(value) => Some((above.as_path(), value.clone())),
                    Wanted::Property(name) => project.property(path, name),
                };
                let Some((at, value)) = place else {
                    if let Wanted::Property(name) = &used.version {
                        loose.push((path.to_owned(), name.clone()));
                    }
                    continue;
                };
                if is_own {
                    own.insert((at.to_owned(), value.span.start));
                    continue;
                }
                let package = used.package.to_string();
                let taken = (at.to_owned(), value.span.start, package.clone());
                let users = used_by.entry(taken).or_default();
                users.insert((path.to_owned(), used.kind));
                pins.push(Pin {
                    path: at.to_owned(),
                    span: value.span,
                    version: value.text,
                    packages: [package].into(),
                });
            }
        }
        let spots = |user: &Path, name: &str| {
            let heirs = heirs.get(user).into_iter().flatten();
            let spots = heirs.flat_map(|heir| project.spots(heir, name));
            spots.collect_vec()
        };
        own.extend(pins::behind(loose, &spots));
        pins.retain(|pin| {
            let mut excluded = exclude.iter();
            !excluded.any(|p| pin.path.starts_with(p.strip_prefix(".").unwrap_or(p)))
                && project.files.contains_key(&pin.path)
                && !own.contains(&(pin.path.clone(), pin.span.start))
        });
        project.pins = pins::merged(pins);
        // Nothing is asked about what stays.
        let spots = project.pins.iter();
        let spots: BTreeSet<_> = spots.map(|pin| (&pin.path, pin.span.start)).collect();
        used_by.retain(|(path, start, _), _| spots.contains(&(path, *start)));
        project.used = used_by;
        Ok(project)
    }

    /// The file at `path` and the ones it inherits from in the project, closest
    /// first.
    fn chain<'a>(&'a self, path: &'a Path) -> Vec<(&'a Path, &'a Pom)> {
        let mut chain: Vec<(&Path, &Pom)> = vec![];
        let mut next = Some(path);
        while let Some(path) = next.take() {
            let Some(pom) = self.poms.get(path) else {
                break;
            };
            if chain.iter().any(|(known, _)| *known == path) {
                break;
            }
            chain.push((path, pom));
            let Some(parent) = &pom.parent else { break };
            let is_it = |path: &&Path| self.poms.get(*path).is_some_and(|pom| parent.is_at(pom));
            let own = self.own.get(&parent.package).map(PathBuf::as_path);
            next = own.filter(is_it);
            // Two files can build the same package; the one it points at counts.
            if let Some(near) = &parent.path {
                let near = upward(&path.parent().unwrap_or(Path::new("")).join(near));
                let files = [near.clone(), near.join("pom.xml")];
                let mut poms = files
                    .iter()
                    .filter_map(|file| self.poms.get_key_value(file));
                let found = poms.find(|(_, pom)| {
                    pom.package.as_ref() == Some(&parent.package) && parent.is_at(pom)
                });
                next = found.map(|(path, _)| path.as_path()).or(next);
            }
        }
        chain
    }

    /// Every place that can set the property `name` for the file at `path`, with the
    /// properties it names.
    fn spots(&self, path: &Path, name: &str) -> Vec<pins::Setting> {
        let mut spots = vec![];
        for (path, pom) in self.chain(path) {
            let Some(values) = pom.properties.get(name) else {
                continue;
            };
            spots.extend(values.iter().map(|value| {
                let spot = (path.to_owned(), value.span.start);
                (spot, pom::properties_in(&value.text))
            }));
            // Without the profile, it is what a parent says.
            if !pom.profiled.contains(name) {
                break;
            }
        }
        spots
    }

    /// The version in the property `name` as the file at `path` has it, when one
    /// place says so.
    fn property<'a>(&'a self, path: &'a Path, name: &str) -> Option<(&'a Path, Value)> {
        let mut chain = self.chain(path).into_iter();
        let (path, pom, values) =
            chain.find_map(|(path, pom)| Some((path, pom, pom.properties.get(name)?)))?;
        // Without the profile, it is what a parent says.
        if pom.profiled.contains(name) {
            return None;
        }
        // A profile can have another one.
        let [value] = values.as_slice() else {
            return None;
        };
        match pom::wanted(value.clone())? {
            Wanted::Literal(value) => Some((path, value)),
            Wanted::Property(_) => None,
        }
    }
}

/// The repositories of the project.
struct Repos {
    /// The repositories of each file that uses a package, or None when mise cannot
    /// work them out.
    known: BTreeMap<Taken, Option<Vec<Vec<Repo>>>>,
}

impl Repos {
    async fn read(root: &Path, project: &Project, tools: &Tools) -> Result<Self> {
        let settings = Settings::read(root, tools)?;
        let mut of_files: BTreeMap<&(PathBuf, Kind), Option<Vec<Repo>>> = BTreeMap::new();
        let mut known = BTreeMap::new();
        let mut parents = Parents::new();
        for (taken, users) in &project.used {
            let mut all: Option<Vec<Vec<Repo>>> = Some(vec![]);
            for user in users {
                if !of_files.contains_key(user) {
                    let found = of_file(project, &settings, &mut parents, &user.0, user.1);
                    let found = found.await?;
                    of_files.insert(user, found);
                }
                match (&mut all, &of_files[user]) {
                    (Some(all), Some(repos)) if !all.contains(repos) => all.push(repos.clone()),
                    (Some(_), Some(_)) => {}
                    _ => all = None,
                }
            }
            known.insert(taken.clone(), all);
        }
        Ok(Self { known })
    }

    fn of(&self, pin: &Pin, package: &str) -> Result<Option<&[Vec<Repo>]>> {
        let taken = (pin.path.clone(), pin.span.start, package.to_string());
        let repos = self.known.get(&taken);
        Ok(repos
            .ok_or_eyre("the package has no repositories")?
            .as_deref())
    }
}

/// `repositories` and Maven's own, as `settings` has them reached.
fn reached(settings: &Settings, repositories: &Repositories, kind: Kind) -> Vec<Repo> {
    let list = |repositories: &Repositories| match kind {
        Kind::Plugin => repositories.plugins.clone(),
        Kind::Package | Kind::Parent => repositories.packages.clone(),
    };
    let mut repos = list(&settings.repositories);
    pom::inherit(&mut repos, list(repositories));
    // One of that name takes its place.
    if !repos.iter().any(|repo| repo.id == "central") {
        repos.push(Repo::central());
    }
    // What a file from elsewhere names gets no login for its name alone: the file
    // could send it anywhere. It gets the one that its server gets anyway.
    let known = [&settings.repositories, repositories];
    let known = known
        .into_iter()
        .flat_map(|r| r.packages.iter().chain(&r.plugins));
    let known = known.filter(|repo| !repo.fetched).cloned();
    let known = known.chain([Repo::central()]);
    let known: Vec<_> = known.map(|repo| settings.applied(repo)).collect();
    let repos = repos.into_iter().filter(|repo| !repo.off);
    let applied = repos.map(|repo| {
        let mut repo = settings.applied(repo);
        if repo.fetched
            && let Some(known) = known.iter().find(|known| known.shares_server(&repo))
        {
            repo.login = known.login.clone();
        }
        repo
    });
    applied.collect()
}

/// The repositories for what the file at `path` uses.
async fn of_file(
    project: &Project,
    settings: &Settings,
    parents: &mut Parents,
    path: &Path,
    kind: Kind,
) -> Result<Option<Vec<Repo>>> {
    let chain = project.chain(path);
    let mut repositories = Repositories::default();
    for (_, pom) in &chain {
        repositories.inherit(pom.repositories.clone());
    }
    // A parent comes from what its file and the settings say alone.
    if kind != Kind::Parent
        && let Some((top, pom)) = chain.last()
        && let Some(parent) = &pom.parent
    {
        let version = match &parent.version {
            Some(Wanted::Literal(value)) => Some(value.text.clone()),
            Some(Wanted::Property(name)) => {
                let given = settings.given.get(name).cloned();
                given.or_else(|| Some(project.property(top, name)?.1.text))
            }
            None => None,
        };
        let inherited = match version {
            Some(version) => {
                let key = (
                    parent.package.clone(),
                    version.clone(),
                    repositories.packages.clone(),
                );
                match parents.get(&key) {
                    Some(known) => known.clone(),
                    None => {
                        let package = parent.package.clone();
                        let found = inherited(settings, &repositories, package, version).await?;
                        parents.insert(key, found.clone());
                        found
                    }
                }
            }
            None => None,
        };
        let Some(inherited) = inherited else {
            warn_once!(
                "not updating {}: mise cannot read its parent {}, which may name repositories",
                path.display(),
                parent.package
            );
            return Ok(None);
        };
        repositories.inherit(inherited);
    }
    Ok(Some(reached(settings, &repositories, kind)))
}

/// What parents outside the project add, by which one and the repositories to
/// look for it in. Modules often share theirs.
type Parents = HashMap<(Package, String, Vec<Repo>), Option<Repositories>>;

/// The repositories that a parent outside the project adds, or None when it
/// cannot be read.
async fn inherited(
    settings: &Settings,
    known: &Repositories,
    mut package: Package,
    mut version: String,
) -> Result<Option<Repositories>> {
    let mut found = Repositories::default();
    for _ in 0..PARENTS {
        let mut all = known.clone();
        all.inherit(found.clone());
        let mut repos = reached(settings, &all, Kind::Parent);
        repos.sort_by_key(Repo::is_public);
        let file = format!(
            "{}/{version}/{}-{version}.pom",
            package.dir(),
            package.artifact
        );
        let mut read = None;
        for repo in &repos {
            // A private one can have the parent, and not this version of it.
            if repo.is_public() && repo::has(&repos, &package).await != Some(false) {
                debug!("not asking {} about {package}, which is private", repo.id);
                return Ok(None);
            }
            match repo.read(&file).await {
                Ok(Some(text)) => {
                    read = Some(text);
                    break;
                }
                Ok(None) => {}
                Err(err) if repo.is_public() && !super::ci::docker::unavailable(&err) => {
                    return Err(err.wrap_err(format!("reading the parent {package}")));
                }
                // A public one may have another package by that name.
                Err(err) => {
                    debug!("asking {} about {package}: {err:#}", repo.id);
                    return Ok(None);
                }
            }
        }
        let Some(text) = read else {
            return Ok(None);
        };
        let pom = match Pom::parse(&text, "", &settings.given) {
            Ok(pom) => pom,
            Err(err) => {
                debug!("reading {file}: {err:#}");
                return Ok(None);
            }
        };
        let mut repositories = pom.repositories;
        let lists = [&mut repositories.packages, &mut repositories.plugins];
        for repo in lists.into_iter().flatten() {
            repo.fetched = true;
        }
        found.inherit(repositories);
        let Some(parent) = pom.parent else {
            return Ok(Some(found));
        };
        let Some(Wanted::Literal(next)) = parent.version else {
            return Ok(None);
        };
        (package, version) = (parent.package, next.text);
    }
    Ok(None)
}

#[async_trait(?Send)]
impl Registry for Repos {
    async fn releases(&self, pin: &Pin, package: &str) -> Result<Option<Vec<Release>>> {
        match (self.of(pin, package)?, Package::parse(package)) {
            (Some(all), Some(package)) => {
                // A name that is private to one file is not for a public repository
                // that another one would ask.
                if all.len() > 1 {
                    let private = repo::has(&all.concat(), &package).await;
                    for repos in all.iter().filter(|_| private != Some(false)) {
                        if private.is_none() || repo::has(repos, &package).await != Some(true) {
                            warn_once!(
                                "keeping {package}: the modules that use it take it from different repositories"
                            );
                            return Ok(None);
                        }
                    }
                }
                // Every file has to be able to get it.
                let mut common: Option<Vec<Release>> = None;
                for repos in all {
                    let Some(mut releases) = repo::releases(repos, &package).await? else {
                        return Ok(None);
                    };
                    if let Some(common) = common {
                        releases.retain(|r| common.iter().any(|c| c.version == r.version));
                    }
                    common = Some(releases);
                }
                Ok(common)
            }
            _ => Ok(None),
        }
    }

    async fn published(
        &self,
        pin: &Pin,
        package: &str,
        release: &Release,
    ) -> Result<Option<Timestamp>> {
        match (self.of(pin, package)?, Package::parse(package)) {
            (Some(all), Some(package)) => {
                let mut last = None;
                for repos in all {
                    let date = repo::published(repos, &package, &release.version).await?;
                    if date.is_none() {
                        return Ok(None);
                    }
                    last = last.max(date);
                }
                Ok(last)
            }
            _ => Ok(None),
        }
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        version::order(a, b)
    }

    /// A version is a part of the address, so the text counts.
    fn same(&self, a: &str, b: &str) -> bool {
        a == b
    }

    fn follows(&self, from: &str, to: &str) -> bool {
        version::follows(from, to)
    }

    fn breaking(&self, from: &str, to: &str) -> bool {
        version::breaking(from, to)
    }
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let mut project = Project::read(root, &opts.exclude_path)?;
    let rules = Rules::new(opts)?;
    if project.files.is_empty() {
        rules.check_named(&project.pins)?;
        return Ok(Plan::default());
    }
    let tools = Tools::load(opts.pr).await?;
    // The config of the project can set it too.
    if let Some(args) = tools.var(settings::ARGS) {
        project = Project::read_with(root, &opts.exclude_path, &args)?;
    }
    rules.check_named(&project.pins)?;
    if project.pins.is_empty() {
        return Ok(Plan::default());
    }
    let repos = Repos::read(root, &project, &tools).await?;
    let choices = rules.choices(&project.pins, &repos).await?;
    Ok(pins::plan(
        root,
        &project.files,
        &project.pins,
        &choices,
        &rules,
        &repos,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pom(artifact: &str, rest: &str) -> String {
        format!(
            "<project><groupId>com.acme</groupId><artifactId>{artifact}</artifactId>{rest}</project>"
        )
    }

    fn dependency(package: &str, version: &str) -> String {
        let (group, artifact) = package.split_once(':').unwrap();
        format!(
            "<dependencies><dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId><version>{version}</version></dependency></dependencies>"
        )
    }

    const PARENT: &str = "<parent><groupId>com.acme</groupId><artifactId>parent</artifactId><version>1</version></parent>";

    fn pins(files: &[(&str, String)]) -> Vec<(String, String, String)> {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let project = Project::read(dir.path(), &[]).unwrap();
        let pins = project.pins.iter().map(|pin| {
            let packages: Vec<_> = pin.packages.iter().cloned().collect();
            assert_eq!(project.files[&pin.path][pin.span.clone()], pin.version);
            let path = pin.path.to_string_lossy().replace('\\', "/");
            (path, packages.join(" "), pin.version.clone())
        });
        pins.collect()
    }

    fn one(path: &str, packages: &str, version: &str) -> (String, String, String) {
        (path.into(), packages.into(), version.into())
    }

    #[test]
    fn a_file_that_is_not_utf8_counts_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let own = pom("own", &dependency("a:x", "1.0"));
        let own = own.replace("<project>", "<project><name>\u{e9}</name>");
        std::fs::create_dir(dir.path().join("own")).unwrap();
        let latin: Vec<u8> = own.chars().map(|c| c as u8).collect();
        std::fs::write(dir.path().join("own/pom.xml"), latin).unwrap();
        let user = pom("user", &dependency("com.acme:own", "1.0"));
        std::fs::write(dir.path().join("pom.xml"), user).unwrap();
        // Not even asked about, as the project builds it.
        assert!(Project::read(dir.path(), &[]).unwrap().pins.is_empty());
    }

    #[test]
    fn a_parent_at_another_version_is_not_the_one_here() {
        let shared = "<version>2</version><properties><a>1.0</a></properties>";
        let app = pom("app", &format!("{PARENT}{}", dependency("a:x", "${a}")));
        let with = |shared: &str| {
            let files = [
                ("pom.xml", pom("parent", shared)),
                ("app/pom.xml", app.clone()),
            ];
            pins(&files).len()
        };
        assert_eq!(with(shared), 0);
        assert_eq!(with(&shared.replace("n>2<", "n>1<")), 1);
        assert_eq!(with(&shared.replace("n>2<", "n>${revision}<")), 1);
    }

    #[test]
    fn a_property_comes_from_the_closest_file() {
        let shared =
            "<properties><a.version>1.0</a.version><b.version>2.0</b.version></properties>";
        let own = "<properties><b.version>3.0</b.version></properties>";
        let found = pins(&[
            ("pom.xml", pom("parent", shared)),
            (
                "one/pom.xml",
                pom(
                    "one",
                    &format!("{PARENT}{}", dependency("a:x", "${a.version}")),
                ),
            ),
            (
                "two/pom.xml",
                pom(
                    "two",
                    &format!("{PARENT}{own}{}", dependency("b:y", "${b.version}")),
                ),
            ),
            (
                "three/pom.xml",
                pom(
                    "three",
                    &format!("{PARENT}{}", dependency("a:z", "${a.version}")),
                ),
            ),
        ]);
        assert_eq!(
            found,
            [
                one("pom.xml", "a:x a:z", "1.0"),
                one("two/pom.xml", "b:y", "3.0")
            ]
        );
    }

    #[test]
    fn a_profile_makes_a_property_ambiguous() {
        let text = format!(
            "<properties><v>1.0</v></properties><profiles><profile><properties><v>2.0</v></properties></profile></profiles>{}",
            dependency("a:x", "${v}")
        );
        assert_eq!(pins(&[("pom.xml", pom("app", &text))]), []);
    }

    #[test]
    fn a_child_can_set_the_version_of_what_it_inherits() {
        let property = |version: &str| format!("<properties><v>{version}</v></properties>");
        let found = pins(&[
            (
                "pom.xml",
                pom("parent", &(property("1.0") + &dependency("a:x", "${v}"))),
            ),
            (
                "app/pom.xml",
                pom("app", &format!("{PARENT}{}", property("1.1"))),
            ),
            ("lib/pom.xml", pom("lib", PARENT)),
        ]);
        assert_eq!(
            found,
            [
                one("app/pom.xml", "a:x", "1.1"),
                one("pom.xml", "a:x", "1.0")
            ]
        );
    }

    #[test]
    fn a_property_that_more_depends_on_stays() {
        let own = "<properties><v>1.0</v></properties>";
        // A profile of the child sets it, and without that it is the parent's.
        let child = "<profiles><profile><properties><v>2.0</v></properties></profile></profiles>";
        let files = |child: &str, more: &str| {
            let uses = dependency("a:x", "${v}");
            pins(&[
                ("pom.xml", pom("parent", own)),
                ("app/pom.xml", pom("app", &format!("{PARENT}{child}{uses}"))),
                (
                    "lib/pom.xml",
                    pom("lib", &format!("{PARENT}<version>1.0</version>{more}")),
                ),
            ])
        };
        assert_eq!(files("", "").len(), 1);
        assert_eq!(files(child, ""), []);
        assert_eq!(files("", &dependency("a:y", "${v}-beta")), []);
        let both = format!("{}{own}", dependency("com.acme:lib", "${v}"));
        assert_eq!(
            pins(&[
                ("pom.xml", pom("app", &(both + &dependency("a:x", "${v}")))),
                ("lib/pom.xml", pom("lib", "<version>1.0</version>")),
            ]),
            []
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_that_is_a_link_counts() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: String| std::fs::write(dir.path().join(path), text).unwrap();
        std::fs::create_dir(dir.path().join("app")).unwrap();
        write(
            "shared.xml",
            pom("parent", "<properties><v>1.0</v></properties>"),
        );
        std::os::unix::fs::symlink("shared.xml", dir.path().join("pom.xml")).unwrap();
        let app = format!("{PARENT}{}", dependency("a:x", "${v}"));
        write("app/pom.xml", pom("app", &app));
        let project = Project::read(dir.path(), &[]).unwrap();
        assert_eq!(project.chain("app/pom.xml".as_ref()).len(), 2);
        assert!(project.pins.is_empty() && project.files.len() == 1);
        // One above the project counts too.
        let project = Project::read(&dir.path().join("app"), &[]).unwrap();
        assert_eq!(project.chain("pom.xml".as_ref()).len(), 2);
        assert!(project.pins.is_empty());
        // The file that it leads to stays, for what uses the link.
        std::fs::create_dir(dir.path().join("shared")).unwrap();
        std::fs::rename(
            dir.path().join("shared.xml"),
            dir.path().join("shared/pom.xml"),
        )
        .unwrap();
        std::fs::remove_file(dir.path().join("pom.xml")).unwrap();
        std::os::unix::fs::symlink("shared/pom.xml", dir.path().join("pom.xml")).unwrap();
        let project = Project::read(dir.path(), &[]).unwrap();
        assert!(!project.files.contains_key(Path::new("shared/pom.xml")));
    }

    #[test]
    fn a_property_in_a_name_stays() {
        let uses = dependency("a:x", "${v}") + &dependency("a:y-${v}", "2.0");
        let pom = pom("app", &format!("<properties><v>1.0</v></properties>{uses}"));
        assert_eq!(pins(&[("pom.xml", pom)]), []);
    }

    #[test]
    fn a_property_in_the_address_of_a_repository_stays() {
        let of = |url: &str| {
            let repo = format!(
                "<repositories><repository><id>r</id><url>https://a.example/{url}</url></repository></repositories>"
            );
            let uses = dependency("a:x", "${v}");
            pom(
                "app",
                &format!("<properties><v>1.0</v></properties>{repo}{uses}"),
            )
        };
        assert_eq!(pins(&[("pom.xml", of("m2"))]).len(), 1);
        assert_eq!(pins(&[("pom.xml", of("m2/${v}"))]), []);
    }

    #[test]
    fn a_property_that_the_config_sets_has_that_value() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".mvn")).unwrap();
        let config = "-Dv=2.0\n-Dhost=private.example\n";
        std::fs::write(dir.path().join(".mvn/maven.config"), config).unwrap();
        let body = "<properties><v>1.0</v><w>1.0</w><host>old.example</host></properties><repositories><repository><id>r</id><url>https://${host}/m2</url></repository></repositories>";
        let text = format!(
            "{body}<dependencies>{}{}</dependencies>",
            "<dependency><groupId>a</groupId><artifactId>x</artifactId><version>${v}</version></dependency>",
            "<dependency><groupId>a</groupId><artifactId>y</artifactId><version>${w}</version></dependency>"
        );
        std::fs::write(dir.path().join("pom.xml"), pom("app", &text)).unwrap();
        let project = Project::read(dir.path(), &[]).unwrap();
        let names: Vec<_> = project.pins.iter().flat_map(|pin| &pin.packages).collect();
        assert_eq!(names, ["a:y"]);
        let repos = &project.poms[Path::new("pom.xml")].repositories.packages;
        let place = repo::Place::Remote(url::Url::parse("https://private.example/m2/").unwrap());
        assert!(repos[0].place == place);
    }

    #[test]
    fn a_property_counts_for_what_can_see_it() {
        let app = |more: &str| {
            let text = format!(
                "<properties><v>1.0</v><w>${{v}}-jre</w></properties><dependencies><dependency><groupId>a</groupId><artifactId>x</artifactId><version>${{v}}</version></dependency>{more}</dependencies>"
            );
            let other = "<properties><v>2.0</v></properties>".to_string();
            pins(&[
                ("app/pom.xml", pom("app", &text)),
                (
                    "other/pom.xml",
                    pom("other", &(other + &dependency("b:y", "${v}-jre"))),
                ),
            ])
            .len()
        };
        let uses = |group: &str, version: &str| {
            format!(
                "<dependency><groupId>{group}</groupId><artifactId>y</artifactId><version>{version}</version></dependency>"
            )
        };
        // Another project has a property of that name for itself.
        assert_eq!(app(""), 1);
        assert_eq!(app(&uses("b", "3.0")), 2);
        // One can lead to another, and be for a package that is not known.
        assert_eq!(app(&uses("b", "${w}")), 0);
        assert_eq!(app(&uses("${g}", "${v}")), 0);
        assert_eq!(app(&uses("b", "${v}<!-- x -->")), 0);
        assert_eq!(
            app("</dependencies><properties><x>${v}<!-- x --></x></properties><dependencies>"),
            0
        );
        let own = "<version>${v}</version><properties><v>1.0</v></properties>";
        let own = pom("app", &format!("{own}{}", dependency("a:x", "${v}")));
        assert_eq!(pins(&[("pom.xml", own)]), []);
        // A child has another value in a profile, and this one without it.
        let profile = "<profiles><profile><properties><v>2.0</v></properties></profile></profiles>";
        let found = pins(&[
            (
                "pom.xml",
                pom("parent", "<properties><v>1.0</v></properties>"),
            ),
            (
                "one/pom.xml",
                pom("one", &format!("{PARENT}{}", dependency("a:x", "${v}"))),
            ),
            (
                "two/pom.xml",
                pom(
                    "two",
                    &format!("{PARENT}{profile}{}", dependency("a:y", "${v}")),
                ),
            ),
        ]);
        assert_eq!(found, []);
    }

    #[test]
    fn the_packages_of_the_project_are_left_out() {
        let found = pins(&[
            ("pom.xml", pom("parent", &dependency("com.acme:lib", "1"))),
            ("lib/pom.xml", pom("lib", PARENT)),
        ]);
        assert_eq!(found, []);
    }

    #[test]
    fn paths_stay_in_the_project() {
        assert_eq!(upward(Path::new("a/b/../../pom.xml")), Path::new("pom.xml"));
        assert_eq!(
            upward(Path::new("a/../../../pom.xml")),
            Path::new("../../pom.xml")
        );
    }
}
