//! New major versions of Go modules. One is a module of its own, whose path
//! ends in the major version (`example.com/x/v2`, `gopkg.in/x.v3`), so moving to
//! it changes the imports of the project as well as go.mod.
//!
//! Go says which module each import comes from, so a nested module or another
//! major version is not taken for the one that moves. When something else would
//! have to change too, such as a file that a tool generates, the module stays
//! at its version and mise says why.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, bail};

use super::go::{
    Go, GoMod, MAX_STEPS, Module, NewerGo, Refused, Target, Targets, go_version, is_crossing,
};
use super::go_imports::{Import, imports, is_generated, rewrite};
use super::{DepsCommand, PlannedChange, ProjectLock, bump, private_tempdir, probe};
use crate::cli::upgrade_pr::links;

/// How many major versions after the last one found are asked for at a time.
/// Some projects skip one or two. A longer gap ends the search.
const MAJORS_AT_ONCE: u64 = 3;

/// A module and the new major version it goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Major {
    pub old: String,
    pub from: String,
    /// The new path. A module without a go.mod keeps its path in every major
    /// version, and those end in `+incompatible`.
    pub new: String,
    pub to: String,
}

/// The major versions an update moves to, and what that changes besides go.mod
/// and go.sum.
#[derive(Debug, Default)]
pub(super) struct MajorPlan {
    pub majors: Vec<Major>,
    /// The Go files whose imports change, by path, before and after.
    pub sources: BTreeMap<PathBuf, (String, String)>,
    /// The packages of `tool` lines in go.mod that move, and where to.
    pub tools: Vec<(String, String)>,
    /// What used the modules when the plan was made.
    uses: Uses,
}

/// The imports of some modules by file, None for a file that cannot be read as
/// Go, and the packages of `tool` lines from them.
type Uses = (BTreeMap<PathBuf, Option<Vec<String>>>, Vec<String>);

fn uses(sources: &[Source], go_mod: &GoMod, majors: &[Major]) -> Uses {
    let modules: BTreeSet<_> = majors.iter().map(|major| major.old.as_str()).collect();
    let mut files = BTreeMap::new();
    for source in sources {
        let imports = source.imports.as_ref().map(|imports| {
            let paths = imports.iter().map(|import| import.path.clone());
            paths.filter(|path| is_in_any(path, &modules)).collect_vec()
        });
        if imports.as_ref().is_none_or(|imports| !imports.is_empty()) {
            files.insert(source.path.clone(), imports);
        }
    }
    let mut tools = go_mod.tools();
    tools.retain(|tool| is_in_any(tool, &modules));
    (files, tools)
}

impl MajorPlan {
    pub(super) fn changes(&self) -> Vec<bump::Change> {
        let majors = self.majors.iter();
        majors
            .map(|major| bump::Change {
                path: "go.mod".into(),
                name: major.old.clone(),
                from: major.from.clone(),
                to: major.to.clone(),
                to_name: (major.new != major.old).then(|| major.new.clone()),
                // Even one that only gains a go.mod has other types to Go.
                breaking: true,
            })
            .collect()
    }

    pub(super) fn planned_changes(&self) -> Vec<PlannedChange> {
        let majors = self.majors.iter();
        majors
            .map(|major| PlannedChange {
                path: "go.mod".into(),
                name: major.old.clone(),
                from: major.from.clone(),
                to: major.to.clone(),
                shown: None,
                release: links::page(links::Source::Go, &major.new, &major.to),
                planner: None,
            })
            .collect()
    }

    /// Fails when something else uses the modules than when the plan was made, and
    /// would keep the old major version.
    pub(super) fn check_uses(&self, root: &Path, go_mod: &GoMod) -> Result<()> {
        let modules = self.majors.iter().map(|major| major.old.as_str()).collect();
        if uses(&sources(root, &modules), go_mod, &self.majors) != self.uses {
            bail!("the imports or tools of the project have changed; run the update again");
        }
        Ok(())
    }

    pub(super) fn targets(&self) -> Targets {
        let majors = self.majors.iter();
        majors
            .map(|major| (major.new.clone(), Target::major(&major.to)))
            .collect()
    }
}

/// A Go file that imports a module go.mod requires, or that mise cannot read.
struct Source {
    path: PathBuf,
    text: String,
    /// None for a file that is not valid Go.
    imports: Option<Vec<Import>>,
    link: bool,
    /// Why it cannot be read at all.
    error: Option<String>,
}

/// The Go files of the module at `root` that matter to `required` modules. Like
/// Go, it leaves out nested modules and the directories `./...` does not match.
fn sources(root: &Path, required: &BTreeSet<&str>) -> Vec<Source> {
    let hidden = |name: &str| name.starts_with(['.', '_']);
    let walk = walkdir::WalkDir::new(root).sort_by_file_name();
    let entries = walk.into_iter().filter_entry(|entry| {
        let name = entry.file_name().to_string_lossy();
        entry.depth() == 0
            || !hidden(&name)
                && (!entry.file_type().is_dir()
                    || !matches!(&*name, "vendor" | "testdata")
                        && !entry.path().join("go.mod").is_file())
    });
    let mut found = vec![];
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                found.push(unreadable(err.path().unwrap_or(root), &err));
                continue;
            }
        };
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "go") || path.is_dir() {
            continue;
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            // Go cannot read a link to nowhere either.
            Err(err) if entry.path_is_symlink() && err.kind() == std::io::ErrorKind::NotFound => {
                warn!("{} is a link to nothing", path.display());
                continue;
            }
            Err(err) => {
                found.push(unreadable(path, &err));
                continue;
            }
        };
        let (text, imports) = match String::from_utf8(bytes) {
            Ok(text) => {
                let imports = imports(&text);
                (text, imports)
            }
            Err(err) => (String::from_utf8_lossy(err.as_bytes()).into_owned(), None),
        };
        let matters = |import: &Import| is_in_any(&import.path, required);
        if imports.as_ref().is_none_or(|i| i.iter().any(matters)) {
            found.push(Source {
                path: path.to_path_buf(),
                text,
                imports,
                link: entry.path_is_symlink(),
                error: None,
            });
        }
    }
    found
}

fn unreadable(path: &Path, error: &dyn std::error::Error) -> Source {
    Source {
        path: path.to_path_buf(),
        text: String::new(),
        imports: None,
        link: false,
        error: Some(error.to_string()),
    }
}

/// Whether the package `import` is in a module at `path`, by its name alone.
fn is_in(import: &str, path: &str) -> bool {
    import
        .strip_prefix(path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn is_in_any(import: &str, modules: &BTreeSet<&str>) -> bool {
    let ends = import.match_indices('/').map(|(at, _)| at);
    ends.chain([import.len()])
        .any(|end| modules.contains(&import[..end]))
}

/// A module path without its major version, and that version.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    stem: String,
    /// `gopkg.in/x.v2` rather than `example.com/x/v2`.
    dotted: bool,
    major: u64,
}

impl Line {
    /// None for a path that has no major versions to go to.
    fn new(path: &str, version: &str) -> Option<Self> {
        let number = |text: &str| {
            let plain = !text.starts_with('0') || text == "0";
            let plain = plain && text.bytes().all(|b| b.is_ascii_digit());
            text.parse::<u64>().ok().filter(|_| plain)
        };
        if path.starts_with("gopkg.in/") {
            let (stem, major) = path.rsplit_once(".v")?;
            return Some(Self {
                stem: stem.to_string(),
                dotted: true,
                major: number(major)?,
            });
        }
        let suffix = path.rsplit_once("/v");
        let suffix = suffix.and_then(|(stem, major)| Some((stem, number(major)?)));
        Some(match suffix {
            Some((stem, major)) if major >= 2 => Self {
                stem: stem.to_string(),
                dotted: false,
                major,
            },
            _ => Self {
                stem: path.to_string(),
                dotted: false,
                major: go_version(version)?.major.max(1),
            },
        })
    }

    fn path(&self, major: u64) -> String {
        match self.dotted {
            true => format!("{}.v{major}", self.stem),
            false => format!("{}/v{major}", self.stem),
        }
    }
}

/// Whether Go's `error` for a module says that there is none, rather than that
/// it could not look.
fn is_absent(error: &str) -> bool {
    [
        "no matching versions",
        "404 Not Found",
        "410 Gone",
        "no go-import meta tags",
        "Repository not found",
        // From a proxy in a directory.
        "no such file or directory",
        "The system cannot find the",
    ]
    .iter()
    .any(|text| error.contains(text))
}

/// Whether there is a module. For a major version that a repository does not
/// have, Go fails only if a proxy says so. When it asks the repository itself,
/// as it does by default after the proxy, it lists no versions and no error.
/// It does the same for one whose releases are all `excluded` by go.mod.
fn exists<'a>(module: &'a Module, excluded: &BTreeSet<&str>) -> Result<bool, &'a str> {
    match module.error() {
        Some(error) if is_absent(error) => Ok(false),
        Some(error) => Err(error),
        None => Ok(!module.versions.is_empty() || excluded.contains(module.path.as_str())),
    }
}

/// The releases among `versions`, newest first.
fn releases(versions: &[String]) -> Vec<String> {
    versions
        .iter()
        .filter_map(|text| Some((go_version(text)?, text)))
        .filter(|(version, _)| version.pre.is_empty())
        .sorted_by(|(a, _), (b, _)| b.cmp_precedence(a))
        .map(|(_, text)| text.clone())
        .collect()
}

/// By module, the releases of its newer major versions, newest first, each with
/// its path.
type Candidates = BTreeMap<String, Vec<(String, String)>>;

/// What a look for packages in the new major versions found.
enum NewPackages {
    /// The modules, by old path, whose new version lacks one.
    Missing(BTreeSet<String>),
    /// Go cannot look before it runs a newer release, which the project does not
    /// allow.
    Refused(Vec<Refused>),
}

/// What the project has that a new major version has to fit.
struct Project<'a> {
    go_mod: &'a GoMod,
    /// The module each imported package is from.
    packages: &'a BTreeMap<String, Option<String>>,
    /// Why a module cannot move, if so.
    blocked: &'a dyn Fn(&Major) -> Option<String>,
}

/// A search for the newer major versions of a module.
struct Search {
    from: String,
    line: Line,
    next: u64,
    /// The releases of newer major versions, each with its path.
    found: Vec<(String, String)>,
    done: bool,
}

impl ProjectLock {
    /// Plans the move of each of the project's modules, or of those `selected`,
    /// to its newest major version. Only modules the project imports or runs as
    /// a tool can move: others are there because another module needs them.
    pub(super) fn plan_majors(
        &self,
        selected: &[String],
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<MajorPlan> {
        let temp = private_tempdir()?;
        let mut go = Go::new(self, &self.command, env, remove, temp.path())?;
        let go_mod = go.read_mod()?;
        let required = go_mod.required();
        if let Some(name) = selected.iter().find(|n| !required.contains(n.as_str())) {
            bail!("go.mod does not require {name}");
        }
        let sources = sources(&go.root, &required);
        let imported = sources
            .iter()
            .flat_map(|source| source.imports.iter().flatten())
            .map(|import| import.path.clone())
            .chain(go_mod.tools())
            .filter(|path| is_in_any(path, &required))
            .unique()
            .collect_vec();
        // Which module each package is from. The project's own are left out.
        let packages = go.packages(&imported)?;
        let used: BTreeSet<_> = packages
            .values()
            .flatten()
            .map(String::as_str)
            .filter(|module| required.contains(module))
            .collect();
        let names = used
            .iter()
            .filter(|name| selected.is_empty() || selected.iter().any(|s| s == *name))
            .filter(|name| !self.limits.excludes(name))
            .map(|name| name.to_string())
            .collect_vec();
        let root = go.root.clone();
        let blocked = |major: &Major| {
            let reason = go_mod.replaces(major).or_else(|| parallel(major, &used));
            reason.or_else(|| unmovable(major, &sources, &packages, &root))
        };
        let mut majors = vec![];
        let (found, candidates) = self.newer_majors(&go, &go_mod, &names)?;
        for major in found {
            let reason = blocked(&major);
            match reason {
                Some(reason) => stays(&major, &reason),
                None => majors.push(major),
            }
        }
        for major in &mut majors {
            raise(major, &go_mod);
        }
        let project = Project {
            go_mod: &go_mod,
            packages: &packages,
            blocked: &blocked,
        };
        let plan = |majors: Vec<Major>| -> MajorPlan {
            let moves = moves(&majors, &packages);
            let all = &sources;
            let sources = all.iter().filter_map(|source| {
                let after = rewrite(&source.text, source.imports.as_ref()?, &moves);
                let changed = after != source.text;
                changed.then(|| (source.path.clone(), (source.text.clone(), after)))
            });
            let sources = sources.collect();
            let tools = go_mod.tools().into_iter();
            let tools = tools.filter_map(|tool| Some((tool.clone(), moves.get(&tool)?.clone())));
            MajorPlan {
                tools: tools.collect(),
                uses: uses(all, &go_mod, &majors),
                majors,
                sources,
            }
        };
        let mut plan = self.settled(&mut go, majors, candidates, &project, plan)?;
        self.format_sources(env, remove, &go, &mut plan)?;
        Ok(plan)
    }

    /// The newest major version of each module in `names` that is newer than
    /// the one it is at, and old enough. An update for advisories takes only a
    /// release that fixes one, which has the same path: advisories do not say what
    /// another path fixes.
    fn newer_majors(
        &self,
        go: &Go,
        go_mod: &GoMod,
        names: &[String],
    ) -> Result<(Vec<Major>, Candidates)> {
        let versions = go_mod.versions();
        let excluded = go_mod.excluded();
        let mut searches: BTreeMap<&str, Search> = BTreeMap::new();
        for name in names {
            let from = versions[name.as_str()];
            let Some(line) = Line::new(name, from) else {
                continue;
            };
            // The next release of a major version without a go.mod can have one.
            let next = line.major + u64::from(!from.ends_with("+incompatible"));
            searches.insert(
                name,
                Search {
                    from: from.to_string(),
                    line,
                    next,
                    found: vec![],
                    done: false,
                },
            );
        }
        let mut failed = vec![];
        self.find_incompatible(go, &mut searches)?;
        if self.security.is_some() {
            for (name, search) in &mut searches {
                search.done = true;
                search
                    .found
                    .retain(|(_, version)| self.is_fix(name, version));
            }
        }
        while searches.values().any(|search| !search.done) {
            let mut asked: BTreeMap<String, &str> = BTreeMap::new();
            for (name, search) in searches.iter().filter(|(_, search)| !search.done) {
                for major in search.next..search.next + MAJORS_AT_ONCE {
                    asked.insert(search.line.path(major), *name);
                }
            }
            for search in searches.values_mut() {
                search.next += MAJORS_AT_ONCE;
                search.done = true;
            }
            let paths = asked.keys().cloned().collect_vec();
            for module in go.major_versions(go_mod, &paths)? {
                let Some(&name) = asked.get(&module.path) else {
                    continue;
                };
                match exists(&module, &excluded) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        failed.push(format!("{}: {error}", module.path));
                        continue;
                    }
                }
                let releases = releases(&module.versions);
                if let Some(search) = searches.get_mut(name) {
                    // Also when it only has prereleases, which are not taken.
                    search.done = false;
                    // The one it is at can also be a module of its own by now.
                    let from = go_version(&search.from);
                    let newer = releases.into_iter().filter(|version| {
                        let (version, from) = (go_version(version), from.as_ref());
                        version.is_some_and(|v| from.is_none_or(|f| v.cmp_precedence(f).is_gt()))
                    });
                    let path = &module.path;
                    search
                        .found
                        .extend(newer.map(|version| (path.clone(), version)));
                }
            }
        }
        if !failed.is_empty() {
            warn!(
                "could not look for some new major versions:\n{}",
                failed.join("\n")
            );
        }
        // The newest first. In the same major version, a module with a go.mod goes
        // before one without.
        let lists = searches.iter_mut().map(|(name, search)| {
            let mut releases = std::mem::take(&mut search.found);
            releases.retain(|(path, _)| !self.limits.excludes(path));
            releases.sort_by(|a, b| {
                let key = |(path, version): &(String, String)| {
                    let version = go_version(version)?;
                    Some((version.major, path != name, version))
                };
                key(b).cmp(&key(a))
            });
            (name.to_string(), releases)
        });
        let lists: Candidates = lists.filter(|(_, releases)| !releases.is_empty()).collect();
        let picked = self.newest_old_enough(go, lists.clone())?;
        let mut waiting = lists.iter().filter_map(|(name, releases)| {
            let (path, version) = &releases[0];
            (picked.get(name) != Some(&releases[0])).then(|| format!("{path} {version}"))
        });
        let waiting = waiting.join(", ");
        if !waiting.is_empty() {
            info!("not old enough to take yet: {waiting}");
        }
        let majors = picked
            .into_iter()
            .map(|(old, (new, to))| Major {
                from: searches[old.as_str()].from.clone(),
                old,
                new,
                to,
            })
            .collect();
        Ok((majors, lists))
    }

    /// Adds the major versions that keep a module's path, because they have no
    /// go.mod.
    fn find_incompatible(&self, go: &Go, searches: &mut BTreeMap<&str, Search>) -> Result<()> {
        let names = searches
            .iter()
            .filter(|(name, search)| **name == search.line.stem)
            .map(|(name, _)| name.to_string())
            .collect_vec();
        for module in go.list(&["-versions"], &names)? {
            if let Some(error) = module.error() {
                // Go also needs access to a private module to have updated it.
                warn!("the versions of {} cannot be read: {error}", module.path);
                continue;
            }
            let Some(search) = searches.get_mut(module.path.as_str()) else {
                continue;
            };
            let newer = releases(&module.versions).into_iter();
            let newer = newer.filter(|version| is_crossing(&search.from, version));
            let path = &module.path;
            search
                .found
                .extend(newer.map(|version| (path.clone(), version)));
        }
        Ok(())
    }

    /// Looks for the packages the project imports in the new major versions.
    fn new_packages(
        &self,
        go: &mut Go,
        majors: &[Major],
        packages: &BTreeMap<String, Option<String>>,
    ) -> Result<NewPackages> {
        let targets = majors
            .iter()
            .map(|major| (major.new.clone(), Target::major(&major.to)))
            .collect();
        let moves = moves(majors, packages);
        let paths = moves.values().cloned().collect_vec();
        let found = loop {
            go.reset()?;
            go.require(&targets)?;
            let err = match go.packages(&paths) {
                Ok(found) => break found,
                Err(err) => err,
            };
            match self.asked_go(go, &err)? {
                NewerGo::No => return Err(err),
                NewerGo::Refused(refused) => return Ok(NewPackages::Refused(refused)),
                NewerGo::Allowed(release) => go.switch(release),
            }
        };
        let mut without = BTreeSet::new();
        for major in majors {
            let missing = moves
                .values()
                .filter(|path| is_in(path, &major.new))
                .filter(|path| {
                    let module = found.get(*path).and_then(|module| module.as_ref());
                    module.is_none_or(|module| *module != major.new)
                })
                // Another module that moves can have a longer path.
                .filter(|path| {
                    moves.iter().any(|(from, to)| {
                        to == *path && packages[from].as_ref() == Some(&major.old)
                    })
                })
                .join(", ");
            if !missing.is_empty() {
                stays(major, &format!("it has no package {missing}"));
                without.insert(major.old.clone());
            }
        }
        Ok(NewPackages::Missing(without))
    }

    /// The plan for `majors`, without those that need a release of another
    /// module that the project does not allow. An older release, or an older
    /// major version, can do without it.
    fn settled(
        &self,
        go: &mut Go,
        majors: Vec<Major>,
        mut candidates: Candidates,
        project: &Project,
        plan: impl Fn(Vec<Major>) -> MajorPlan,
    ) -> Result<MajorPlan> {
        let mut current = plan(majors);
        if current.majors.is_empty() {
            return Ok(current);
        }
        let limited = self.cutoff.is_some() || !self.limits.is_empty();
        let before = go.state()?;
        let quiet = go.quiet();
        let tidy = go.is_tidy(self)?;
        let mut steps: BTreeMap<String, usize> = BTreeMap::new();
        while !current.majors.is_empty() {
            let targets = current.targets();
            let packages = self.new_packages(go, &current.majors, project.packages)?;
            let refused = match packages {
                NewPackages::Refused(refused) => Ok(refused),
                NewPackages::Missing(without) if !without.is_empty() => {
                    current.majors.retain(|major| !without.contains(&major.old));
                    current = plan(current.majors);
                    continue;
                }
                NewPackages::Missing(_) if !limited => break,
                NewPackages::Missing(_) => {
                    self.resolve_go(go, &targets, &current, tidy, &before, &quiet)
                }
            };
            let refused = match refused {
                Ok(refused) => refused,
                Err(err) => {
                    // The update runs into it too, and reports it for its own
                    // pull request.
                    debug!("could not try the new major versions: {err:#}");
                    break;
                }
            };
            if refused.is_empty() {
                break;
            }
            let held = match self.culprits(go, &targets, refused) {
                Ok(held) => held,
                Err(err) => {
                    warn!("no module moves to a new major version: {err:#}");
                    current = plan(vec![]);
                    break;
                }
            };
            let (held, mut majors): (Vec<_>, Vec<_>) = current
                .majors
                .into_iter()
                .partition(|major| held.contains(&major.new));
            let mut older = Candidates::new();
            for major in &held {
                let Some(releases) = candidates.get_mut(&major.old) else {
                    continue;
                };
                let steps = steps.entry(major.new.clone()).or_default();
                *steps += 1;
                let tried = releases
                    .iter()
                    .position(|release| release.0 == major.new && release.1 == major.to);
                match tried {
                    // One that keeps needing something newer is not worth more
                    // rounds.
                    Some(at) if *steps <= MAX_STEPS => drop(releases.drain(..=at)),
                    _ => releases.retain(|(path, _)| *path != major.new),
                }
                older.insert(major.old.clone(), releases.clone());
            }
            let mut found = self.newest_old_enough(go, older)?;
            let mut moved = vec![];
            for major in held {
                let Some((new, to)) = found.remove(&major.old) else {
                    continue;
                };
                let mut major = Major { new, to, ..major };
                raise(&mut major, project.go_mod);
                if let Some(reason) = (project.blocked)(&major) {
                    stays(&major, &reason);
                } else {
                    moved.push(major);
                }
            }
            majors.extend(moved);
            majors.sort_by(|a, b| a.old.cmp(&b.old));
            current = plan(majors);
        }
        Ok(current)
    }

    /// Sorts the imports of the changed files again, where gofmt had nothing to
    /// change before: a new path can belong in another place.
    fn format_sources(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
        go: &Go,
        plan: &mut MajorPlan,
    ) -> Result<()> {
        if plan.sources.is_empty() {
            return Ok(());
        }
        let bin = PathBuf::from(go.run(&["env", "GOROOT"])?.trim()).join("bin");
        let program = bin.join(format!("gofmt{}", std::env::consts::EXE_SUFFIX));
        if !program.is_file() {
            debug!(
                "there is no {}, so imports are not sorted",
                program.display()
            );
            return Ok(());
        }
        let cmd = DepsCommand {
            program: program.to_string_lossy().into_owned(),
            ..self.command.clone()
        };
        let temp = private_tempdir()?;
        let file = temp.path().join("file.go");
        let arg = file.to_string_lossy();
        for (before, after) in plan.sources.values_mut() {
            let format = |text: &str| -> Result<Option<String>> {
                std::fs::write(&file, text)?;
                let output = probe(&cmd, env, remove, temp.path(), &[&arg])?;
                let ok = output.status.success();
                Ok(ok.then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
            };
            if format(before)?.as_ref() == Some(before)
                && let Some(formatted) = format(after)?
            {
                *after = formatted;
            }
        }
        Ok(())
    }
}

/// Does not take back a version that a dependency requires already.
fn raise(major: &mut Major, go_mod: &GoMod) {
    if let Some(version) = go_mod.versions().get(major.new.as_str())
        && major.new != major.old
        && go_version(version) > go_version(&major.to)
    {
        major.to = version.to_string();
    }
}

fn stays(major: &Major, reason: &str) {
    let Major { old, from, new, to } = major;
    warn!("{old} stays at {from} and does not go to {new} {to}: {reason}");
}

/// Where each imported package of the modules that move goes.
fn moves(
    majors: &[Major],
    packages: &BTreeMap<String, Option<String>>,
) -> BTreeMap<String, String> {
    let majors: BTreeMap<_, _> = majors
        .iter()
        .map(|major| (major.old.as_str(), major.new.as_str()))
        .collect();
    let moved = packages.iter().filter_map(|(path, module)| {
        let old = module.as_deref()?;
        let new = majors.get(old)?;
        Some((path.clone(), format!("{new}{}", path.strip_prefix(old)?)))
    });
    moved.collect()
}

/// Another major version of the module that the project imports next to it, on
/// purpose or because a person is halfway through a move.
fn parallel(major: &Major, used: &BTreeSet<&str>) -> Option<String> {
    let stem = |path: &str| Line::new(path, "v1.0.0").map(|line| line.stem);
    let own = stem(&major.old)?;
    let other = used
        .iter()
        .find(|path| **path != major.old && stem(path).as_ref() == Some(&own))?;
    Some(format!("the project also imports {other}"))
}

/// What keeps the project's own files from moving to `major`, if anything.
fn unmovable(
    major: &Major,
    sources: &[Source],
    packages: &BTreeMap<String, Option<String>>,
    root: &Path,
) -> Option<String> {
    if major.old == major.new {
        return None;
    }
    let old = major.old.as_str();
    if let Some((path, _)) = packages
        .iter()
        .find(|(path, module)| module.is_none() && is_in(path, old))
    {
        return Some(format!("go.mod has no module for the import of {path}"));
    }
    sources.iter().find_map(|source| {
        let shown = source.path.strip_prefix(root).unwrap_or(&source.path);
        let shown = shown.display();
        if let Some(error) = &source.error {
            return Some(format!(
                "{shown} may import it, and cannot be read: {error}"
            ));
        }
        let Some(imports) = &source.imports else {
            let named = source.text.contains(old);
            return named.then(|| format!("{shown} names it but cannot be read as Go"));
        };
        if !imports
            .iter()
            .any(|i| packages.get(&i.path).and_then(Option::as_deref) == Some(old))
        {
            return None;
        }
        if source.link {
            return Some(format!("{shown}, which imports it, is a link"));
        }
        is_generated(&source.text).then(|| {
            format!("{shown}, which imports it, is generated; have its generator use the new path")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_is_stale_once_something_else_uses_the_module() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, import: &str| {
            let text = format!("package a\n\nimport _ \"{import}\"\n");
            std::fs::write(dir.path().join(name), text).unwrap();
        };
        write("a.go", "example.com/lib/sub");
        let go_mod: GoMod = serde_json::from_str("{}").unwrap();
        let majors = vec![Major {
            old: "example.com/lib".into(),
            from: "v1.0.0".into(),
            new: "example.com/lib/v2".into(),
            to: "v2.0.0".into(),
        }];
        let modules = BTreeSet::from(["example.com/lib"]);
        let plan = MajorPlan {
            uses: uses(&sources(dir.path(), &modules), &go_mod, &majors),
            majors,
            ..Default::default()
        };
        let check = |go_mod: &GoMod| plan.check_uses(dir.path(), go_mod).is_ok();
        assert!(check(&go_mod));
        write("b_windows.go", "example.com/other");
        assert!(check(&go_mod));
        write("b_windows.go", "example.com/lib");
        assert!(!check(&go_mod));
        std::fs::remove_file(dir.path().join("b_windows.go")).unwrap();
        let tool = r#"{"Tool": [{"Path": "example.com/lib/cmd"}]}"#;
        assert!(!check(&serde_json::from_str(tool).unwrap()));
    }

    #[test]
    fn paths_name_their_major_version() {
        let line = |path, version| Line::new(path, version).unwrap();
        for (path, version, major, next) in [
            ("example.com/x", "v0.3.0", 1, "example.com/x/v2"),
            ("example.com/x", "v1.3.0", 1, "example.com/x/v2"),
            ("example.com/x/v2", "v2.3.0", 2, "example.com/x/v3"),
            ("example.com/x/v10", "v10.0.0", 10, "example.com/x/v11"),
            (
                "example.com/x",
                "v3.2.0+incompatible",
                3,
                "example.com/x/v4",
            ),
            // These end in a name, not a major version.
            ("example.com/v2ray", "v1.0.0", 1, "example.com/v2ray/v2"),
            ("example.com/x/v1", "v1.0.0", 1, "example.com/x/v1/v2"),
            ("example.com/x/v02", "v1.0.0", 1, "example.com/x/v02/v2"),
            ("gopkg.in/yaml.v2", "v2.4.0", 2, "gopkg.in/yaml.v3"),
            ("gopkg.in/user/x.v1", "v1.0.0", 1, "gopkg.in/user/x.v2"),
        ] {
            let line = line(path, version);
            assert_eq!(line.major, major, "{path}");
            assert_eq!(line.path(major + 1), next, "{path}");
        }
        assert_eq!(Line::new("gopkg.in/x.v2-unstable", "v2.0.0"), None);
    }

    #[test]
    fn only_a_missing_module_is_absent() {
        for error in [
            "module github.com/a/b/v3: no matching versions for query \"latest\"",
            "gopkg.in/yaml.v4: unrecognized import path \"gopkg.in/yaml.v4\": reading https://gopkg.in/yaml.v4?go-get=1: 404 Not Found",
            "module a/v3: reading file:///proxy/a/v3/@v/list: no such file or directory",
        ] {
            assert!(is_absent(error), "{error}");
        }
        for error in [
            "module a/v3: Get \"https://proxy.golang.org/a/v3/@v/list\": dial tcp: lookup proxy.golang.org: i/o timeout",
            "unrecognized import path \"a/v3\": https fetch: Get \"https://a/v3?go-get=1\": dial tcp: connection refused",
            "module a/v3: module lookup disabled by GOPROXY=off",
        ] {
            assert!(!is_absent(error), "{error}");
        }
    }

    #[test]
    fn a_module_without_versions_does_not_exist() {
        let exists = |json: &str| {
            let module: Module = serde_json::from_str(json).unwrap();
            exists(&module, &BTreeSet::from(["a/v4"])).map_err(String::from)
        };
        // What Go prints for a major version that the repository does not have.
        assert_eq!(exists(r#"{"Path": "example.com/x/v68"}"#), Ok(false));
        assert_eq!(exists(r#"{"Path": "a/v4"}"#), Ok(true));
        let gone = r#"{"Path": "a/v3", "Error": {"Err": "a/v3: 404 Not Found"}}"#;
        assert_eq!(exists(gone), Ok(false));
        let pre = r#"{"Path": "a/v3", "Versions": ["v3.0.0-rc.1"]}"#;
        assert_eq!(exists(pre), Ok(true));
        let broken = r#"{"Path": "a/v3", "Error": {"Err": "i/o timeout"}}"#;
        assert_eq!(exists(broken), Err("i/o timeout".into()));
    }

    #[test]
    fn a_package_moves_with_the_module_it_is_from() {
        let major = Major {
            old: "example.com/x".into(),
            from: "v1.0.0".into(),
            new: "example.com/x/v2".into(),
            to: "v2.0.0".into(),
        };
        let packages = [
            ("example.com/x", Some("example.com/x")),
            ("example.com/x/sub", Some("example.com/x")),
            // A nested module, and another major version.
            ("example.com/x/nested", Some("example.com/x/nested")),
            ("example.com/x/v3/sub", Some("example.com/x/v3")),
            ("example.com/x/none", None),
        ];
        let packages: BTreeMap<_, _> = packages
            .into_iter()
            .map(|(path, module)| (path.to_string(), module.map(String::from)))
            .collect();
        let moved = moves(std::slice::from_ref(&major), &packages);
        let moved = moved.iter().map(|(from, to)| (from.as_str(), to.as_str()));
        assert_eq!(
            moved.collect_vec(),
            [
                ("example.com/x", "example.com/x/v2"),
                ("example.com/x/sub", "example.com/x/v2/sub"),
            ]
        );
        let used = BTreeSet::from(["example.com/x", "example.com/x/nested"]);
        assert_eq!(parallel(&major, &used), None);
        let used = BTreeSet::from(["example.com/x", "example.com/x/v3"]);
        assert!(
            parallel(&major, &used)
                .unwrap()
                .contains("example.com/x/v3")
        );
    }

    #[test]
    fn files_go_leaves_out_are_not_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let text = "package a\n\nimport _ \"example.com/x/sub\"\n";
        for file in [
            "a.go",
            "a_test.go",
            "tagged_windows.go",
            "sub/b.go",
            "vendor/example.com/y/y.go",
            "testdata/c.go",
            "_old/d.go",
            ".hidden/e.go",
            "_f.go",
            "nested/g.go",
            "notes.txt",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        std::fs::write(root.join("nested/go.mod"), "module nested\n").unwrap();
        std::fs::write(root.join("other.go"), "package a\nimport \"fmt\"\n").unwrap();
        std::fs::write(root.join("broken.go"), "package {{.Name}}\n").unwrap();
        let found = sources(root, &BTreeSet::from(["example.com/x"]));
        let mut names = found
            .iter()
            .map(|s| s.path.strip_prefix(root).unwrap().to_string_lossy())
            .map(|name| name.replace('\\', "/"))
            .collect_vec();
        names.sort();
        assert_eq!(
            names,
            [
                "a.go",
                "a_test.go",
                "broken.go",
                "sub/b.go",
                "tagged_windows.go"
            ]
        );
    }
}
