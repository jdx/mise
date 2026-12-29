//! Updates the versions in Gradle builds: in version catalogs, in build scripts
//! that write them out, and of Gradle itself in the wrapper. mise reads the files
//! and never runs a build script, so what only Gradle can work out stays as it is.
mod catalog;
mod script;
mod version;
mod wrapper;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::Result;
use jiff::Timestamp;

use self::script::{Declared, Filter, Found, Name, Script, Secret, Variable};
use self::wrapper::Wrapper;
use super::DepsUpgrade;
use super::maven::repo::{self, Login, Package, Place, Repo};
use super::maven::version as maven;
use super::pins::{self, Choice, Pin, Registry, Release, Rules};
use super::planner::{Plan, Planner, Takes};
use super::tools::{Tools, is_there};
use super::xml;

const GOOGLE: &str = "https://dl.google.com/dl/android/maven2";
const PLUGINS: &str = "https://plugins.gradle.org/m2";
/// What stands for Gradle itself. No package has a name like it.
const GRADLE: &str = "gradle";

pub(super) struct Gradle;

#[async_trait(?Send)]
impl Planner for Gradle {
    fn name(&self) -> &'static str {
        "gradle"
    }

    fn title(&self) -> &'static str {
        "Update Gradle dependencies"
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

/// A file that only Gradle can bring up to date with other versions.
fn is_lock(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "lockfile")
        || path.ends_with("gradle/verification-metadata.xml")
}

/// Where Gradle has those files.
const LOCKS: [&str; 4] = [
    "gradle/dependency-locks",
    "gradle.lockfile",
    "buildscript-gradle.lockfile",
    "gradle/verification-metadata.xml",
];

fn is_script(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.ends_with(".gradle") || name.ends_with(".gradle.kts"))
}

/// `path` without the `..` in it, or None when that leads out of the project.
fn plain(path: &Path) -> Option<PathBuf> {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(part) => plain.push(part),
            Component::CurDir => {}
            Component::ParentDir if plain.pop() => {}
            _ => return None,
        }
    }
    Some(plain)
}

/// Whether `applied`, which the script at `path` takes something from, is one of the
/// `known` files, which are all in the project at `root`.
fn is_known(applied: &str, path: &Path, root: &Path, known: &[PathBuf]) -> bool {
    // It can start with the directory of a project, such as `$rootDir/`.
    let rest = match applied
        .strip_prefix('$')
        .and_then(|rest| rest.split_once('/'))
    {
        Some((dir, rest)) => {
            let dir = dir.trim_start_matches('{').trim_end_matches('}');
            let of = ["project.", "rootProject.", "settings."];
            let own = of.iter().find_map(|of| dir.strip_prefix(of));
            if !matches!(own.unwrap_or(dir), "rootDir" | "projectDir" | "settingsDir") {
                return false;
            }
            rest
        }
        None => applied,
    };
    if rest.is_empty() || rest.contains(['$', ':']) {
        return false;
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    let files = [dir.join(rest), PathBuf::from(rest)];
    let is_read =
        |file: &PathBuf| plain(file).is_some_and(|file| is_script(&file) && known.contains(&file));
    let mut missed = files.iter().filter(|file| !is_read(file));
    files.iter().any(is_read) && !missed.any(|file| root.join(file).exists())
}

/// What stands for repositories that mise does not see. Settings and the scripts of
/// the user can have some for `plugins` too.
fn unseen(kind: String, plugins: bool) -> Vec<Declared> {
    let all = [false, true].into_iter().filter(|p| plugins || !p);
    let all = all.map(|plugins| Declared {
        kind: kind.clone(),
        plugins,
        ..Declared::default()
    });
    all.collect()
}

fn is_settings(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.starts_with("settings.gradle"))
}

/// Whether the build at a script has classes that can add repositories.
fn makes_plugins(path: &Path, source: &str) -> bool {
    path.parent().is_some_and(|dir| dir.ends_with("buildSrc"))
        || ["kotlin-dsl", "gradle-plugin", "gradleApi()"]
            .iter()
            .any(|sign| source.contains(sign))
}

#[derive(Default)]
struct Project {
    files: BTreeMap<PathBuf, String>,
    pins: Vec<Pin>,
    wrappers: BTreeMap<PathBuf, Wrapper>,
    repositories: Vec<Declared>,
    /// What gradle.properties files set.
    properties: Vec<Variable>,
    /// What scripts set.
    variables: Vec<Variable>,
    lock: Option<PathBuf>,
}

/// Whether a variable in the file at `path` can count in the one at `user`. A
/// project shares its own with the ones below it alone. A script with another
/// name can be applied to any.
fn reaches(path: &Path, user: &Path) -> bool {
    let of_project = |path: &Path| {
        let name = path.file_name().and_then(|name| name.to_str());
        name.is_some_and(|name| {
            name.starts_with("build.gradle")
                || name.starts_with("settings.gradle")
                || name == "gradle.properties"
        })
    };
    let dir = path.parent().unwrap_or(Path::new(""));
    !of_project(path) || !of_project(user) || user.starts_with(dir)
}

/// The catalog `name` that the script at `user` has, out of `paths`, or None when mise
/// cannot tell.
fn nearest<'a>(
    paths: impl Iterator<Item = &'a Path>,
    name: &str,
    user: &Path,
    is_build: &dyn Fn(&Path) -> bool,
) -> Option<&'a Path> {
    let file = format!("{name}.versions.toml");
    let mut near = vec![];
    for path in paths.filter(|path| path.ends_with(&file)) {
        let dir = path.parent().unwrap_or(Path::new(""));
        let build = match dir.ends_with("gradle") {
            true => dir.parent().unwrap_or(dir),
            false => dir,
        };
        if user.starts_with(build) {
            near.push((build.components().count(), build, path));
        }
    }
    let count = near.len();
    let most = near.iter().map(|(depth, ..)| *depth).max();
    let mut near = near.into_iter().filter(|(depth, ..)| Some(*depth) == most);
    match (near.next(), near.next()) {
        // One next to a project of a larger build may not count for it.
        (Some((_, build, path)), None) if count == 1 || is_build(build) => Some(path),
        _ => None,
    }
}

impl Project {
    fn read(root: &Path, exclude: &[PathBuf]) -> Result<Self> {
        let paths = super::ci::included(root, &[])?;
        let mut project = Self {
            lock: paths.iter().find(|path| is_lock(path)).cloned(),
            ..Self::default()
        };
        let mut pins = vec![];
        let mut named = vec![];
        // The variables that count in a way mise cannot follow, by user.
        let mut loose: Vec<(PathBuf, String)> = vec![];
        let mut variables: Vec<(PathBuf, Variable)> = vec![];
        // The versions of the catalogs, and the scripts' own uses of those.
        let mut shared_versions = vec![];
        let mut catalog_uses = vec![];
        let mut plugin_dirs = vec![];
        for path in &paths {
            let is_catalog = path.to_string_lossy().ends_with(".versions.toml");
            let is_wrapper = path.ends_with("gradle/wrapper/gradle-wrapper.properties");
            let is_properties = path.ends_with("gradle.properties");
            if !is_catalog && !is_wrapper && !is_properties && !is_script(path) {
                continue;
            }
            let (text, is_editable) = match std::fs::read(root.join(path)) {
                Ok(bytes) => xml::decoded(bytes),
                Err(err) => {
                    warn_once!("not updating {}: {err}", path.display());
                    continue;
                }
            };
            let mut found = vec![];
            if is_catalog {
                match catalog::read(&text) {
                    Ok(read) => {
                        found = read.found;
                        let versions = read.versions.into_iter();
                        shared_versions.extend(versions.map(|version| (path.clone(), version)));
                    }
                    Err(err) => warn_once!("not updating {}: {err}", path.display()),
                }
            } else if is_wrapper {
                if let Some(wrapper) = wrapper::read(&text) {
                    pins.push(Pin {
                        path: path.clone(),
                        span: wrapper.span.clone(),
                        version: wrapper.version.clone(),
                        packages: [GRADLE.to_string()].into(),
                    });
                    project.wrappers.insert(path.clone(), wrapper);
                }
            } else if is_properties {
                let read = script::properties(&text);
                variables.extend(read.into_iter().map(|variable| (path.clone(), variable)));
            } else {
                let script = Script::read(path, &text);
                found = script.found;
                let uses = script.catalog.into_iter();
                catalog_uses.extend(uses.map(|(name, used)| (path.clone(), name, used)));
                let uses = script.named.into_iter();
                named.extend(uses.map(|named| (path.clone(), named)));
                loose.extend(script.parts.into_iter().map(|name| (path.clone(), name)));
                let read = script.variables.into_iter();
                variables.extend(read.map(|variable| (path.clone(), variable)));
                project.repositories.extend(script.repositories);
                let mut applied = script.applied.into_iter();
                if let Some(text) = applied.find(|text| !is_known(text, path, root, &paths)) {
                    let kind = format!("the script {text:?} in {}", path.display());
                    let unseen = unseen(kind, is_settings(path));
                    project.repositories.extend(unseen);
                }
                if makes_plugins(path, &text) {
                    plugin_dirs.extend(path.parent().map(Path::to_owned));
                }
            }
            let found = found.into_iter().map(
                |Found {
                     name,
                     version,
                     span,
                 }| Pin {
                    path: path.clone(),
                    span,
                    version,
                    packages: [name.to_string()].into(),
                },
            );
            pins.extend(found);
            // What it says still counts for the other files.
            match is_editable {
                true => drop(project.files.insert(path.clone(), text)),
                false => warn_once!("not updating {}: it is not UTF-8", path.display()),
            }
        }
        // A version of a catalog that a script puts in something else stays.
        let mut held = BTreeSet::new();
        for (user, name, used) in catalog_uses {
            let known = shared_versions.iter();
            let known = known.filter(|(_, v)| v.accessor == used.version);
            let known = known.collect_vec();
            let named = known.iter().map(|(path, _)| path.as_path());
            // Also with settings that are a link or that Git ignores.
            let is_build = |dir: &Path| {
                let mut kinds = ["", ".kts", ".dcl"].into_iter();
                dir.ends_with("buildSrc")
                    || kinds.any(|kind| {
                        let name = format!("settings.gradle{kind}");
                        root.join(dir).join(name).is_file()
                    })
            };
            let nearest = nearest(named, &used.catalog, &user, &is_build);
            // When it can be one of several, all of them stay.
            let known = known.into_iter();
            for (path, shared) in known.filter(|(path, _)| nearest.is_none_or(|n| n == path)) {
                match name.as_ref().filter(|_| nearest.is_some()) {
                    Some(name) => pins.push(Pin {
                        path: path.clone(),
                        span: shared.span.clone(),
                        version: shared.version.clone(),
                        packages: [name.to_string()].into(),
                    }),
                    None => drop(held.insert((path.clone(), shared.span.start))),
                }
            }
        }
        pins.retain(|pin| !held.contains(&(pin.path.clone(), pin.span.start)));
        let mut shared = vec![];
        // One that is written with escapes, or over lines, stays.
        let is_plain = |path: &PathBuf, variable: &Variable| {
            let text = project.files.get(path);
            text.is_some_and(|text| {
                text.get(variable.span.clone()) == Some(variable.value.as_str())
            })
        };
        for (user, named) in named {
            // That is the version of the project itself.
            if named.variable == "version" {
                continue;
            }
            let same = variables.iter().filter(|(_, v)| v.name == named.variable);
            let mut defined = same.filter(|(path, _)| reaches(path, &user));
            // One that has several values is up to Gradle.
            if let (Some((path, variable)), None) = (defined.next(), defined.next())
                && script::is_version(&variable.value)
                && is_plain(path, variable)
            {
                shared.push(Pin {
                    path: path.clone(),
                    span: variable.span.clone(),
                    version: variable.value.clone(),
                    packages: [named.name.to_string()].into(),
                });
            } else {
                loose.push((user, named.variable));
            }
        }
        let spots = |user: &Path, name: &str| {
            let same = variables.iter().filter(|(_, v)| v.name == name);
            let defined = same.filter(|(path, _)| reaches(path, user));
            let spots = defined.map(|(path, v)| ((path.clone(), v.span.start), v.uses.clone()));
            spots.collect_vec()
        };
        let stay = pins::behind(loose, &spots);
        shared.retain(|pin| !stay.contains(&(pin.path.clone(), pin.span.start)));
        pins.extend(shared);
        // Gradle reads these also when they are links, or Git ignores them.
        let dirs = paths.iter().filter(|path| is_script(path));
        let dirs = dirs.filter_map(|path| path.parent()).chain([Path::new("")]);
        for dir in dirs.collect::<BTreeSet<_>>() {
            for name in ["settings.gradle", "build.gradle"] {
                let files = [dir.join(name), dir.join(format!("{name}.kts"))];
                let missed = |file: &&PathBuf| !paths.contains(file) && root.join(file).exists();
                if let Some(file) = files.iter().find(missed) {
                    let kind = format!("the one in {}, a link or ignored by Git", file.display());
                    let unseen = unseen(kind, is_settings(file));
                    project.repositories.extend(unseen);
                }
            }
        }
        // Git can ignore them, and Gradle still checks them.
        if project.lock.is_none() {
            let dirs = paths.iter().filter(|path| is_script(path));
            let dirs: BTreeSet<_> = dirs.filter_map(|path| path.parent()).collect();
            let mut locks = dirs
                .into_iter()
                .flat_map(|dir| LOCKS.map(|name| dir.join(name)));
            project.lock = locks.find(|lock| root.join(lock).exists());
        }
        // A plugin of the project can add repositories to it.
        for path in &paths {
            let is_source = path
                .extension()
                .is_some_and(|ext| ext == "kt" || ext == "java" || ext == "groovy");
            if is_source
                && plugin_dirs.iter().any(|dir| path.starts_with(dir))
                && std::fs::read(root.join(path))
                    .is_ok_and(|bytes| xml::decoded(bytes).0.contains("repositories"))
            {
                project.repositories.push(Declared {
                    kind: format!("the one in {}", path.display()),
                    ..Declared::default()
                });
            }
        }
        pins.retain(|pin| {
            let mut excluded = exclude.iter();
            !excluded.any(|p| pin.path.starts_with(p.strip_prefix(".").unwrap_or(p)))
                && project.files.contains_key(&pin.path)
        });
        project.pins = pins::merged(pins);
        for (path, variable) in variables {
            match is_script(&path) {
                true => project.variables.push(variable),
                false => project.properties.push(variable),
            }
        }
        Ok(project)
    }
}

/// A repository, and what it is for.
struct Source {
    repo: Repo,
    only: Option<Vec<Filter>>,
    never: Vec<Filter>,
    unclear: bool,
    exclusive: bool,
}

impl Source {
    /// Whether `package` can come from it, or None when mise cannot tell.
    fn takes(&self, package: &Package) -> Option<bool> {
        // Whether a filter is for all versions of the package, of those for it.
        let mut only = self.only.iter().flatten().filter(|f| f.takes(package));
        let mut never = self.never.iter().filter(|f| f.takes(package));
        let whole = |filter: &Filter| !matches!(filter, Filter::Versions(_));
        if self.only.is_some() && only.clone().next().is_none() || never.clone().any(whole) {
            return Some(false);
        }
        let is_whole = self.only.is_none() || only.any(whole);
        (is_whole && never.next().is_none() && !self.unclear).then_some(true)
    }
}

/// The repositories of the project.
struct Repos {
    libraries: Vec<Source>,
    plugins: Vec<Source>,
    /// Where Maven's folder on this machine can be, when the project uses it.
    local: Vec<PathBuf>,
    /// Why mise cannot tell where that is.
    unclear: Option<String>,
}

/// The value of the property `name`, which Gradle looks for in the environment,
/// then in the user's gradle.properties, then in the project's.
fn property(name: &str, tools: &Tools, own: &[Variable], shared: &[Variable]) -> Option<String> {
    tools
        .var(&format!("ORG_GRADLE_PROJECT_{name}"))
        .or_else(|| in_files(name, own, shared))
}

/// The same without the environment. One that is empty counts too.
fn in_files(name: &str, own: &[Variable], shared: &[Variable]) -> Option<String> {
    // In one file, the last one counts.
    if let Some(own) = own.iter().rfind(|variable| variable.name == name) {
        return Some(own.value.clone());
    }
    let mut shared = shared.iter().filter(|variable| variable.name == name);
    let first = shared.next()?;
    shared.next().is_none().then(|| first.value.clone())
}

/// The value of the variable `name`, when `variables` have one that is written out.
fn one(name: &str, variables: &[Variable]) -> Option<String> {
    let mut named = variables.iter().filter(|variable| variable.name == name);
    let first = named.next()?;
    (named.next().is_none() && !first.value.is_empty()).then(|| first.value.clone())
}

/// What `name` is in a text of a script, where `set` are the variables of the
/// scripts. One of those can hide the `property` or not, so mise cannot tell when
/// they differ.
fn in_text(name: &str, set: &[Variable], property: Option<String>) -> Option<String> {
    let mut set = set.iter().filter(|variable| variable.name == name);
    let Some(first) = set.next() else {
        return property;
    };
    let mut others = set.map(|variable| &variable.value).chain(&property);
    let is_one = others.all(|other| *other == first.value) && !first.value.is_empty();
    is_one.then(|| first.value.clone())
}

/// The same for a script of the project. Scripts of the user, which set `users`, can
/// change what it has for `name`, but their variables are not its own.
fn in_project(
    name: &str,
    set: &[Variable],
    users: &[Variable],
    property: Option<String>,
) -> Option<String> {
    if property.is_none() && !set.iter().any(|variable| variable.name == name) {
        return None;
    }
    in_text(name, &[set, users].concat(), property)
}

/// `text` with the variables in it, such as `$host` and `${host}`, written out.
fn expanded(text: &str, value: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut expanded = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('$') {
        expanded.push_str(before);
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        let (name, after) = match after.strip_prefix('{') {
            Some(after) => after.split_once('}')?,
            None => after.split_at(after.find(|c| !is_name(c)).unwrap_or(after.len())),
        };
        expanded.push_str(&value(name)?);
        rest = after;
    }
    expanded.push_str(rest);
    Some(expanded)
}

impl Repos {
    fn read(project: &Project, tools: &Tools) -> Self {
        let home = tools
            .var("GRADLE_USER_HOME")
            .map_or_else(|| crate::dirs::HOME.join(".gradle"), PathBuf::from);
        let own = home.join("gradle.properties");
        // It can say where mavenLocal() is.
        let (own, hidden) = match std::fs::read(&own) {
            Ok(own) => (own, None),
            Err(err) if err.kind() == ErrorKind::NotFound => (vec![], None),
            Err(err) => (vec![], Some(format!("reading {}: {err}", own.display()))),
        };
        let (own, _) = xml::decoded(own);
        let own = script::properties(&own);
        // Each with the variables of the script of the user that it is in.
        let mut users: Vec<Variable> = vec![];
        let shared = project.repositories.iter().cloned();
        let mut declared: Vec<(Declared, Option<Vec<Variable>>)> =
            shared.map(|declared| (declared, None)).collect();
        let any = |kind: String| unseen(kind, true).into_iter().map(|any| (any, None));
        // Scripts of the user can add repositories to every project.
        let dir = home.join("init.d");
        let scripts = std::fs::read_dir(&dir).and_then(|dir| {
            let paths = dir.map(|entry| Ok(entry?.path()));
            paths.collect::<std::io::Result<Vec<_>>>()
        });
        let scripts = scripts.unwrap_or_else(|err| {
            // It can have any.
            if err.kind() != ErrorKind::NotFound {
                declared.extend(any(format!("that {} may add", dir.display())));
            }
            vec![]
        });
        let scripts = scripts
            .into_iter()
            .chain(["init.gradle", "init.gradle.kts"].map(|name| home.join(name)));
        for path in scripts.filter(|path| is_script(path)).sorted() {
            let script = match std::fs::read(&path) {
                Ok(bytes) => Script::read(&path, &xml::decoded(bytes).0),
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                // It can name any.
                Err(_) => Script {
                    applied: vec![String::new()],
                    ..Default::default()
                },
            };
            let set = &script.variables;
            let found = script.repositories.into_iter();
            declared.extend(found.map(|declared| (declared, Some(set.clone()))));
            users.extend(script.variables);
            if !script.applied.is_empty() {
                declared.extend(any(format!("that {} may add", path.display())));
            }
        }
        let property = |name: &str| property(name, tools, &own, &project.properties);
        let mut repos = Self {
            libraries: vec![],
            plugins: vec![],
            local: vec![],
            unclear: None,
        };
        for (declared, set) in declared {
            let written = |name: &str| match &set {
                Some(set) => in_text(name, set, property(name)),
                None => in_project(name, &project.variables, &users, property(name)),
            };
            let value = |name: &str| {
                let set = set.as_ref().unwrap_or(&project.variables);
                property(name).or_else(|| one(name, set))
            };
            let url = |default: &str| match &declared.url {
                Some(url) => expanded(url, &written).unwrap_or_else(|| url.clone()),
                None => default.to_string(),
            };
            let mut repo = match declared.kind.as_str() {
                "mavenCentral" => Repo::new("mavenCentral", &url(repo::CENTRAL)),
                "google" => Repo::new("google", &url(GOOGLE)),
                "gradlePluginPortal" => Repo::new("gradlePluginPortal", &url(PLUGINS)),
                "mavenLocal" if declared.url.is_none() => {
                    let named = property("systemProp.maven.repo.local");
                    let named = named.filter(|path| !path.is_empty()).map(PathBuf::from);
                    // The property counts over the settings.
                    match (super::maven::local(tools), &named) {
                        (Ok(local), _) => repos.local = local,
                        (Err(_), Some(_)) => {}
                        (Err(err), None) => repos.unclear = Some(format!("{err:#}")),
                    }
                    if hidden.is_some() {
                        repos.unclear = hidden.clone();
                    }
                    repos.local.extend(named);
                    continue;
                }
                "maven" | "mavenLocal" => {
                    let name = declared.name.as_deref().unwrap_or("maven");
                    let what = "its address is not written out in the build script";
                    Repo::new(name, &url(what))
                }
                other => {
                    let mut repo = Repo::new(other, "");
                    repo.place = Place::Unknown("mise reads only Maven repositories".into());
                    repo
                }
            };
            let secret = |secret: &Secret| match secret {
                Secret::Text(text, true) => expanded(text, &written),
                Secret::Text(text, false) => Some(text.clone()),
                Secret::Variable(name) => tools.var(name),
                Secret::Property(name) => value(name),
            };
            let mut user = declared.user.as_ref().and_then(secret);
            let mut password = declared.password.as_ref().and_then(secret);
            if declared.login
                && let Some(name) = &declared.name
            {
                user = user.or_else(|| value(&format!("{name}Username")));
                password = password.or_else(|| value(&format!("{name}Password")));
            }
            if let (Some(user), Some(password)) = (user, password) {
                repo.login = Login::basic(&user, &password);
            }
            let list = match declared.plugins {
                true => &mut repos.plugins,
                false => &mut repos.libraries,
            };
            list.push(Source {
                repo,
                only: declared.only,
                never: declared.never,
                unclear: declared.unclear,
                exclusive: declared.exclusive,
            });
        }
        if repos.plugins.is_empty() {
            repos.plugins.push(Source {
                repo: Repo::new("gradlePluginPortal", PLUGINS),
                only: None,
                never: vec![],
                unclear: false,
                exclusive: false,
            });
        }
        repos
    }

    /// The repositories that can have `name`, or None to leave it alone.
    fn of(&self, name: &Name, package: &Package) -> Option<Vec<Repo>> {
        if let Some(why) = &self.unclear {
            warn_once!("keeping {name}: mise cannot tell where mavenLocal() is: {why}");
            return None;
        }
        let built = Path::new(&package.dir()).join("maven-metadata-local.xml");
        for local in &self.local {
            match is_there(&local.join(&built)) {
                Ok(false) => {}
                Ok(true) => {
                    warn_once!("keeping {name}: it was built on this machine, for mavenLocal()");
                    return None;
                }
                Err(err) => {
                    warn_once!("keeping {name}: mise cannot look into mavenLocal(): {err:#}");
                    return None;
                }
            }
        }
        let sources = match name {
            Name::Library(_) => &self.libraries,
            Name::Plugin(_) => &self.plugins,
        };
        if let Some(source) = sources.iter().find(|s| s.takes(package).is_none()) {
            warn_once!(
                "keeping {name}: mise cannot tell whether it can come from the repository {}",
                source.repo.id
            );
            return None;
        }
        let sources = sources.iter().filter(|s| s.takes(package) == Some(true));
        let sources = sources.collect_vec();
        let exclusive = sources.iter().any(|source| source.exclusive);
        let sources = sources.iter().filter(|s| !exclusive || s.exclusive);
        let mut repos: Vec<Repo> = vec![];
        for source in sources {
            if !repos.contains(&source.repo) {
                repos.push(source.repo.clone());
            }
        }
        if repos.is_empty() {
            warn_once!("keeping {name}: the build scripts name no repository for it");
            return None;
        }
        Some(repos)
    }

    fn find(&self, name: &str) -> Option<(Vec<Repo>, Package)> {
        let name = Name::parse(name)?;
        let package = name.package()?;
        Some((self.of(&name, &package)?, package))
    }
}

#[async_trait(?Send)]
impl Registry for Repos {
    async fn releases(&self, _pin: &Pin, name: &str) -> Result<Option<Vec<Release>>> {
        if name == GRADLE {
            return Ok(Some(wrapper::releases().await?));
        }
        match self.find(name) {
            Some((repos, package)) => repo::releases(&repos, &package).await,
            None => Ok(None),
        }
    }

    async fn published(
        &self,
        _pin: &Pin,
        name: &str,
        release: &Release,
    ) -> Result<Option<Timestamp>> {
        if name == GRADLE {
            return Ok(release.published);
        }
        match self.find(name) {
            Some((repos, package)) => repo::published(&repos, &package, &release.version).await,
            None => Ok(None),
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
        version::order(to, from).is_gt() && maven::suits(from, to)
    }

    fn breaking(&self, from: &str, to: &str) -> bool {
        maven::breaking(from, to)
    }
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let mut project = Project::read(root, &opts.exclude_path)?;
    let rules = Rules::new(opts)?;
    rules.check_named(&project.pins)?;
    if let Some(lock) = &project.lock {
        let all = project.pins.len();
        let wrappers = &project.wrappers;
        project.pins.retain(|pin| wrappers.contains_key(&pin.path));
        if project.pins.len() < all {
            warn_once!(
                "not updating Gradle dependencies: {} would have to change too, and only Gradle can do that, by running the build scripts",
                lock.display()
            );
        }
    }
    if project.pins.is_empty() {
        return Ok(Plan::default());
    }
    let tools = Tools::load(opts.pr).await?;
    let repos = Repos::read(&project, &tools);
    let (files, pins) = (&project.files, &project.pins);
    let choices = rules.choices(pins, &repos).await?;
    let mut plan = pins::plan(root, files, pins, &choices, &rules, &repos);
    let mut edited = pins::edited(files, pins, &choices);
    for (pin, choice) in pins.iter().zip(&choices) {
        if let (Choice::Move(release), Some(wrapper)) = (choice, project.wrappers.get(&pin.path))
            && let Some(text) = edited.remove(&pin.path)
        {
            let text = wrapper.with_checksum(text, &release.version).await?;
            plan.edit(root, &pin.path, files[&pin.path].clone(), text);
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(files: &[(&str, &str)]) -> Project {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Project::read(dir.path(), &[]).unwrap()
    }

    #[test]
    fn a_script_can_use_the_versions_of_a_catalog() {
        let catalog = r#"[versions]
my-log = "1.0"
[libraries]
log = { module = "a:log", version.ref = "my-log" }"#;
        let pins = |script: &str| {
            pins(&read(&[
                ("gradle/libs.versions.toml", catalog),
                ("build.gradle.kts", script),
            ]))
        };
        let log = "gradle/libs.versions.toml a:log 1.0";
        assert_eq!(pins(""), [log]);
        let both = ["gradle/libs.versions.toml a:log,a:y 1.0"];
        let used = |version: &str| format!("dependencies {{ api(\"a:y:{version}\") }}");
        assert_eq!(pins(&used("${libs.versions.my.log.get()}")), both);
        assert_eq!(pins(&used("${libs.versions.my.log.get()}-jre")), [""; 0]);
        assert_eq!(pins(&used("${libs.versions.other.get()}")), [log]);
        let plugin = "plugins { id(\"b\") version libs.versions.my.log.get() }";
        assert_eq!(pins(plugin), ["gradle/libs.versions.toml a:log,b 1.0"]);
        let applied = "plugins {\nid(\"b\") version libs.versions.my.log.get() apply false\n}";
        assert_eq!(pins(applied), ["gradle/libs.versions.toml a:log,b 1.0"]);
        let joined = "plugins {\nid(\"b\") version libs.versions.my.log.get() + \"-jre\"\n}";
        assert_eq!(pins(joined), [""; 0]);
    }

    #[test]
    fn a_script_has_the_catalogs_of_its_build() {
        let catalog = "[versions]\nlog = \"1.0\"\n[libraries]\nlog = { module = \"a:log\", version.ref = \"log\" }";
        let script = "dependencies { api(\"a:y:${libs.versions.log.get()}\") }";
        let project = read(&[
            ("gradle/libs.versions.toml", catalog),
            ("gradle/test.versions.toml", catalog),
            ("settings.gradle.kts", ""),
            ("other/settings.gradle.kts", ""),
            ("other/gradle/libs.versions.toml", catalog),
            ("other/app/build.gradle.kts", script),
        ]);
        assert_eq!(
            pins(&project),
            [
                "gradle/libs.versions.toml a:log 1.0",
                "gradle/test.versions.toml a:log 1.0",
                "other/gradle/libs.versions.toml a:log,a:y 1.0",
            ]
        );
        // buildSrc is a build of its own.
        let project = read(&[
            ("gradle/libs.versions.toml", catalog),
            ("settings.gradle.kts", ""),
            ("buildSrc/gradle/libs.versions.toml", catalog),
            ("buildSrc/build.gradle.kts", script),
        ]);
        assert_eq!(
            pins(&project),
            [
                "buildSrc/gradle/libs.versions.toml a:log,a:y 1.0",
                "gradle/libs.versions.toml a:log 1.0",
            ]
        );
        // What is next to a project may be for it or not.
        let project = read(&[
            ("gradle/libs.versions.toml", catalog),
            ("settings.gradle.kts", ""),
            ("app/gradle/libs.versions.toml", catalog),
            ("app/build.gradle.kts", script),
        ]);
        assert_eq!(pins(&project), [""; 0]);
        // One with a name that is set elsewhere can be any.
        let project = read(&[
            ("gradle/a.versions.toml", catalog),
            ("gradle/b.versions.toml", catalog),
            ("build.gradle.kts", script),
        ]);
        assert_eq!(pins(&project), [""; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn settings_that_are_a_link_can_name_repositories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("build.gradle"), "").unwrap();
        let repositories = || Project::read(dir.path(), &[]).unwrap().repositories.len();
        assert_eq!(repositories(), 0);
        let link = dir.path().join("settings.gradle");
        std::os::unix::fs::symlink("build.gradle", link).unwrap();
        // For libraries, and for plugins.
        assert_eq!(repositories(), 2);
    }

    #[test]
    fn a_script_that_is_applied_has_to_be_known() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("private.gradle"), "").unwrap();
        let known = ["build.gradle", "gradle/a.gradle"].map(PathBuf::from);
        let is_known =
            |text: &str| super::is_known(text, "app/x.gradle".as_ref(), dir.path(), &known);
        for text in [
            "../gradle/a.gradle",
            "$rootDir/gradle/a.gradle",
            "${rootProject.projectDir}/gradle/a.gradle",
            "gradle/a.gradle",
        ] {
            assert!(is_known(text), "{text}");
        }
        for text in [
            "",
            "private.gradle",
            "$x",
            "$a/$b",
            "$outside/gradle/a.gradle",
            "${outside.rootDir}/gradle/a.gradle",
            "../../gradle/a.gradle",
            "https://a.example/gradle/a.gradle",
        ] {
            assert!(!is_known(text), "{text}");
        }
        let read = |text: &str| Script::read("build.gradle".as_ref(), text).applied;
        assert_eq!(read("apply from: 'a.gradle'"), ["a.gradle"]);
        assert_eq!(read("apply(from = file(\"a.gradle\"))"), ["a.gradle"]);
        assert_eq!(read("apply {\n from(other)\n}"), [""]);
        assert!(read("apply plugin: 'java'\ncopy { from 'src' }").is_empty());
    }

    fn pins(project: &Project) -> Vec<String> {
        let pins = project.pins.iter().map(|pin| {
            assert_eq!(project.files[&pin.path][pin.span.clone()], pin.version);
            let path = pin.path.to_string_lossy().replace('\\', "/");
            format!("{path} {} {}", pin.packages.iter().join(","), pin.version)
        });
        pins.collect()
    }

    #[test]
    fn a_variable_is_followed_when_one_place_sets_it() {
        let app = r#"dependencies { implementation("a:x:$a"); implementation("b:y:$b") }"#;
        let project = read(&[
            ("gradle.properties", "a=1.0\n"),
            ("app/build.gradle.kts", app),
            (
                "lib/build.gradle.kts",
                r#"dependencies { implementation("a:z:$a") }"#,
            ),
            ("one.gradle", "ext.b = '1.0'"),
            ("two.gradle", "ext.b = '2.0'"),
        ]);
        assert_eq!(pins(&project), ["gradle.properties a:x,a:z 1.0"]);
    }

    #[test]
    fn a_variable_of_another_project_does_not_count() {
        let app = r#"dependencies { implementation("a:x:$a") }"#;
        let with = |path: &str| {
            let text = match path.ends_with(".properties") {
                true => "a = 1.0\n",
                false => "ext.a = '1.0'\n",
            };
            let files = [("app/build.gradle.kts", app), (path, text)];
            pins(&read(&files)).len()
        };
        assert_eq!(with("lib/build.gradle"), 0);
        assert_eq!(with("lib/gradle.properties"), 0);
        assert_eq!(with("build.gradle"), 1);
        assert_eq!(with("lib/versions.gradle"), 1);
    }

    #[test]
    fn a_variable_that_is_a_part_of_a_version_stays() {
        let with = |more: &str| {
            let text = format!(
                r#"val a = "1.0"
dependencies {{
    implementation("a:x:$a")
    implementation("a:y:{more}")
}}"#
            );
            pins(&read(&[("build.gradle.kts", &text)])).len()
        };
        assert_eq!(with("2.0"), 2);
        assert_eq!(with("$a-beta"), 0);
        assert_eq!(with("1.${a}"), 0);
        assert_eq!(with("${b}.1"), 1);
        assert_eq!(with("${a + b}"), 0);
        assert_eq!(with("$a\" + \"-jre"), 0);
        assert_eq!(with("$a\"\n+ \"-jre"), 0);
        // One can lead to another, and be another project's.
        let app = r#"val a = "1.0"
dependencies { implementation("a:x:$a") }"#;
        let count = |more: &str, other: &str| {
            let text = format!("{app}\n{more}");
            let files = [
                ("app/build.gradle.kts", text.as_str()),
                ("lib/build.gradle.kts", other),
            ];
            pins(&read(&files)).len()
        };
        let uses = r#"dependencies { implementation("a:y:$b") }"#;
        assert_eq!(count("", ""), 1);
        assert_eq!(count(&format!("val b = \"$a-jre\"\n{uses}"), ""), 0);
        assert_eq!(count(&format!("val b = a + \"-jre\"\n{uses}"), ""), 0);
        assert_eq!(count("a += \"-jre\"", ""), 0);
        let other = r#"val a = "2.0"
dependencies { implementation("a:y:$a-jre") }"#;
        assert_eq!(count("", other), 1);
        // The project's own version stays, and not that of others.
        for version in [
            "version = a",
            "version = \"$a\"",
            "version(\"$a\")",
            "project.version = a",
        ] {
            assert_eq!(count(version, ""), 0, "{version}");
        }
        assert_eq!(count("version = \"3.0\"", ""), 1);
        let map = r#"dependencies { implementation(group: "a", name: "z", version: "$a") }"#;
        assert_eq!(count(map, ""), 1);
        // So does what is in a name.
        assert_eq!(
            count(r#"dependencies { implementation("a:y-$a:2.0") }"#, ""),
            0
        );
        assert_eq!(
            count(r#"dependencies { implementation("a:y:2.0:$a") }"#, ""),
            1
        );
    }

    #[test]
    fn a_plugin_of_the_project_can_add_repositories() {
        let class = "class P : Plugin<Project> { fun apply() { project.repositories.corp() } }";
        let of = |build: &str| {
            let files = [
                ("logic/build.gradle.kts", build),
                ("logic/src/main/kotlin/P.kt", class),
            ];
            read(&files).repositories.len()
        };
        assert_eq!(of("plugins { `kotlin-dsl` }"), 1);
        assert_eq!(of("plugins { application }"), 0);
    }

    #[test]
    fn only_gradle_refreshes_a_lock() {
        for path in [
            "app/gradle.lockfile",
            "buildscript-gradle.lockfile",
            "gradle/dependency-locks/compile.lockfile",
            "gradle/verification-metadata.xml",
        ] {
            assert!(is_lock(Path::new(path)), "{path}");
        }
        assert!(!is_lock(Path::new("gradle/libs.versions.toml")));
    }

    fn sources(script: &str) -> Vec<Source> {
        let declared = Script::parse(script).repositories.into_iter();
        let sources = declared.map(|declared| Source {
            repo: Repo::new(
                &declared.kind,
                declared.url.as_deref().unwrap_or(repo::CENTRAL),
            ),
            only: declared.only,
            never: declared.never,
            unclear: declared.unclear,
            exclusive: declared.exclusive,
        });
        sources.collect()
    }

    #[test]
    fn an_exclusive_repository_is_the_only_one() {
        let repos = Repos {
            libraries: sources(
                r#"repositories {
                    mavenCentral()
                    exclusiveContent {
                        forRepository { maven("https://corp.example/m2") }
                        filter { includeGroup("com.corp") }
                    }
                }"#,
            ),
            plugins: vec![],
            local: vec![],
            unclear: None,
        };
        let ids = |name: &str| {
            let (repos, _) = repos.find(name).unwrap();
            repos.into_iter().map(|repo| repo.id).collect_vec()
        };
        assert_eq!(ids("com.corp:lib"), ["maven"]);
        assert_eq!(ids("org.other:lib"), ["mavenCentral"]);
    }

    #[test]
    fn a_filter_can_leave_a_package_in_doubt() {
        let takes = |filters: &str, name: &str| {
            let script = format!(
                "repositories {{ maven {{\nurl = \"https://a.example\"\ncontent {{\n{filters}\n}} }} }}"
            );
            sources(&script)[0].takes(&Package::parse(name).unwrap())
        };
        let version = r#"includeVersion("a", "b", "1.0")"#;
        assert_eq!(takes("", "a:b"), Some(true));
        assert_eq!(takes(version, "a:b"), None);
        assert_eq!(takes(version, "a:c"), Some(false));
        assert_eq!(
            takes(&format!("{version}\nincludeGroup(\"a\")"), "a:b"),
            Some(true)
        );
        let exclude = "excludeGroup(\"a\")\nexcludeGroup(other)";
        assert_eq!(takes("excludeGroup(other)", "a:b"), None);
        assert_eq!(
            takes(&format!("includeGroup(\"c\")\n{exclude}"), "a:b"),
            Some(false)
        );
        assert_eq!(takes(r#"excludeVersion("a", "b", "1.0")"#, "a:b"), None);
    }

    #[test]
    fn the_version_of_the_project_is_its_own() {
        let build = "version = \"1.0\"\ndependencies { implementation(\"a:x:$version\") }";
        assert!(pins(&read(&[("build.gradle.kts", build)])).is_empty());
    }

    #[test]
    fn an_empty_property_of_the_user_counts() {
        let read = |text: &str| script::properties(text);
        let shared = read("path=legacy\n");
        assert_eq!(in_files("path", &[], &shared).as_deref(), Some("legacy"));
        assert_eq!(
            in_files("path", &read("path=\n"), &shared).as_deref(),
            Some("")
        );
        let twice = read("path=a\npath=b\n");
        assert_eq!(in_files("path", &twice, &shared).as_deref(), Some("b"));
        assert_eq!(in_files("path", &[], &twice), None);
        assert_eq!(in_files("path", &[], &[]), None);
    }

    #[test]
    fn a_variable_of_a_script_of_the_user_is_not_one_of_the_project() {
        let read = |text: &str| Script::read("build.gradle".as_ref(), text).variables;
        let (a, b) = (read("def host = 'a'"), read("def host = 'b'"));
        let own = Some("a".to_string());
        assert_eq!(in_project("host", &[], &a, None), None);
        assert_eq!(in_project("host", &a, &[], None), own);
        assert_eq!(in_project("host", &a, &a, None), own);
        assert_eq!(in_project("host", &a, &b, None), None);
        assert_eq!(in_project("host", &[], &b, own.clone()), None);
        assert_eq!(in_project("host", &[], &[], own.clone()), own);
    }

    #[test]
    fn a_variable_of_a_script_is_not_a_property() {
        let set = |values: &[&str]| {
            let lines = values.iter().map(|value| format!("host={value}\n"));
            script::properties(&lines.collect::<String>())
        };
        let host = |values: &[&str], property: Option<&str>| {
            in_text("host", &set(values), property.map(str::to_string))
        };
        assert_eq!(host(&[], Some("a")).as_deref(), Some("a"));
        assert_eq!(host(&["a"], None).as_deref(), Some("a"));
        assert_eq!(host(&["a", "a"], Some("a")).as_deref(), Some("a"));
        assert_eq!(host(&["a"], Some("b")), None);
        assert_eq!(host(&["a", "b"], None), None);
        // One that is worked out.
        assert_eq!(host(&[""], None), None);
        assert_eq!(host(&[""], Some("b")), None);
        assert_eq!(one("host", &set(&[""])), None);
        assert_eq!(one("host", &set(&["a"])).as_deref(), Some("a"));

        let build = "def host = \"a\"\nrepositories { maven { url \"https://$host/m2\" } }";
        let project = read(&[("build.gradle", build), ("gradle.properties", "host=b\n")]);
        let values = |variables: &[Variable]| one("host", variables);
        assert_eq!(values(&project.variables).as_deref(), Some("a"));
        assert_eq!(values(&project.properties).as_deref(), Some("b"));
    }

    #[test]
    fn an_address_can_have_variables() {
        let value = |name: &str| (name == "host").then(|| "corp.example".to_string());
        assert_eq!(
            expanded("https://${host}/m2", &value).as_deref(),
            Some("https://corp.example/m2")
        );
        assert_eq!(
            expanded("https://$host/m2", &value).as_deref(),
            Some("https://corp.example/m2")
        );
        assert_eq!(expanded("https://$other/m2", &value), None);
    }

    #[test]
    fn only_the_order_of_gradle_counts() {
        let repos = Repos {
            libraries: vec![],
            plugins: vec![],
            local: vec![],
            unclear: None,
        };
        // To Maven, a release is the same as one without a word, and sp is newer.
        assert!(repos.follows("1.0-ga", "1.0"));
        assert!(repos.follows("1.0-sp", "1.0"));
        assert!(!repos.follows("1.0", "1.0-sp"));
        assert!(!repos.follows("1.0", "1.1-rc-1"));
    }
}
