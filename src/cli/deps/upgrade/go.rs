//! Go updates that mise resolves itself, because `go get` takes the newest
//! release of a module whatever its age.
//!
//! Go still answers every question about modules: `go list` reads versions and
//! dates by the project's `GOPROXY`, `GOPRIVATE` and `GONOPROXY`, so no name goes
//! anywhere `go get` would not send it, and `go get` still verifies what it
//! downloads. mise picks the versions. Go's minimal version selection can then
//! raise others that a picked release requires, so the result is checked as a
//! whole, and a release that needs one the project does not allow is held back.
//!
//! A module can also ask for a newer Go, which `go` by itself downloads and runs
//! at once. While mise resolves, `go` stays at the release that runs, and mise
//! has it use another only after checking that release's date.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use jiff::Timestamp;
use semver::Version;
use serde::Deserialize;

use super::go_majors::{Major, MajorPlan};
use super::group::go_unquote;
use super::limits::excluded_moved;
use super::{DepsCommand, ProjectLock, bump, private_tempdir, probe};
use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::config::{Settings, SettingsExt};
use crate::dirs;

/// Module paths and versions given to one `go` command, which Windows limits
/// the length of.
const MAX_ARGS: usize = 100;
/// How many of a module's releases are dated at a time, from the newest.
const DATED_AT_ONCE: usize = 5;
/// How often a module is tried at an older release before it stays as it is.
pub(super) const MAX_STEPS: usize = 5;

/// A module as `go list -m -json` prints it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Module {
    pub path: String,
    version: String,
    time: String,
    main: bool,
    /// The Go release its go.mod asks for, and where a copy of that file is.
    go_version: String,
    go_mod: String,
    update: Option<Box<Module>>,
    replace: Option<Box<Module>>,
    pub versions: Vec<String>,
    error: Option<ModuleError>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ModuleError {
    err: String,
}

impl Module {
    fn node(&self) -> String {
        format!("{}@{}", self.path, self.version)
    }

    /// What is built for this module, which a `replace` can change.
    fn built(&self) -> &Module {
        self.replace.as_deref().unwrap_or(self)
    }

    fn id(&self) -> (String, String) {
        let built = self.built();
        (built.path.clone(), built.version.clone())
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_ref().map(|error| error.err.trim())
    }

    /// The date the module proxy or repository gives the release. Go prints
    /// the year 1 for one without a date, which would pass for a very old one.
    fn date(&self) -> Option<Timestamp> {
        let date: Timestamp = self.time.parse().ok()?;
        (date > Timestamp::UNIX_EPOCH).then_some(date)
    }
}

/// A go.mod as `go mod edit -json` prints it.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct GoMod {
    go: String,
    toolchain: String,
    require: Option<Vec<Module>>,
    replace: Option<Vec<Replace>>,
    exclude: Option<Vec<Module>>,
    tool: Option<Vec<Module>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Replace {
    old: Module,
}

impl GoMod {
    pub(super) fn required(&self) -> BTreeSet<&str> {
        self.versions().into_keys().collect()
    }

    /// The version go.mod requires of each module.
    pub(super) fn versions(&self) -> BTreeMap<&str, &str> {
        let modules = self.require.iter().flatten();
        modules
            .map(|module| (module.path.as_str(), module.version.as_str()))
            .collect()
    }

    /// The modules go.mod replaces, in any version.
    fn replaced(&self) -> BTreeSet<&str> {
        let replaced = self.replace.iter().flatten();
        replaced.map(|replace| replace.old.path.as_str()).collect()
    }

    /// The modules go.mod excludes releases of, which Go then does not list.
    pub(super) fn excluded(&self) -> BTreeSet<&str> {
        let excluded = self.exclude.iter().flatten();
        excluded.map(|module| module.path.as_str()).collect()
    }

    /// Why go.mod itself keeps a module from moving.
    pub(super) fn replaces(&self, major: &Major) -> Option<String> {
        let replaced = self.replaced();
        let name = [&major.old, &major.new]
            .into_iter()
            .find(|name| replaced.contains(name.as_str()))?;
        Some(format!("go.mod replaces {name}"))
    }

    /// The packages in `tool` lines.
    pub(super) fn tools(&self) -> Vec<String> {
        let tools = self.tool.iter().flatten();
        tools.map(|tool| tool.path.clone()).collect()
    }

    /// Whether go.mod names every module that provides a package to the
    /// project, as it does from Go 1.17 on.
    fn is_complete(&self) -> bool {
        go_release(&self.go).is_some_and(|(version, _)| version >= (1, 17, 0))
    }
}

/// A module update: the version it is at, and the one it goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    /// None for a new major version, which is another module.
    from: Option<String>,
    pub to: String,
    steps: usize,
}

impl Target {
    pub(super) fn major(to: &str) -> Self {
        Self {
            from: None,
            to: to.to_string(),
            steps: 0,
        }
    }
}

pub(super) type Targets = BTreeMap<String, Target>;

/// Why the project cannot take a version Go selected, and the version's name in
/// `go mod graph`.
pub(super) struct Refused {
    node: String,
    reason: String,
}

/// The Go release that runs, and whether `go` may use another.
struct Toolchain {
    /// None when it is not a release, such as one built from a branch.
    running: Option<GoRelease>,
    /// The project's `GOTOOLCHAIN`.
    setting: String,
}

impl Toolchain {
    /// Whether `go` would download the release a module asks for.
    fn switches(&self) -> bool {
        self.setting == "auto" || self.setting.ends_with("+auto")
    }
}

/// What a failure of Go says about the release that runs.
pub(super) enum NewerGo {
    /// It is new enough, so something else is wrong.
    No,
    Refused(Vec<Refused>),
    /// The modules need this one, which the project may take.
    Allowed(GoRelease),
}

/// What the project has before an update.
pub(super) struct State {
    go_mod: GoMod,
    modules: Vec<Module>,
}

fn run_go(
    cmd: &DepsCommand,
    env: &BTreeMap<String, String>,
    remove: &BTreeSet<String>,
    root: &Path,
    args: &[&str],
) -> Result<String> {
    let output = probe(cmd, env, remove, root, args)?;
    if !output.status.success() {
        bail!(
            "go {} failed: {}",
            args.iter().take(2).join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The settings of Go that decide where it looks for a module.
const SOURCE_SETTINGS: &[&str] = &[
    "GOVERSION",
    "GOFLAGS",
    "GOPROXY",
    "GOPRIVATE",
    "GONOPROXY",
    "GOVCS",
    "GOINSECURE",
];

/// Runs the project's `go` on copies of its module files.
pub(super) struct Go<'a> {
    cmd: DepsCommand,
    env: &'a BTreeMap<String, String>,
    remove: &'a BTreeSet<String>,
    /// By the path of each file in the project: its contents and its copy.
    files: BTreeMap<PathBuf, (String, PathBuf)>,
    modfile: PathBuf,
    /// The module's directory, without links.
    pub root: PathBuf,
    /// Where the copies are.
    dir: PathBuf,
    /// Set when `go` may not switch to another release by itself.
    toolchain: Option<Toolchain>,
}

impl<'a> Go<'a> {
    /// Copies the module files of `lock` to `dir`.
    pub(super) fn new(
        lock: &ProjectLock,
        cmd: &DepsCommand,
        env: &'a BTreeMap<String, String>,
        remove: &'a BTreeSet<String>,
        dir: &Path,
    ) -> Result<Self> {
        let dir = dunce::canonicalize(dir)?;
        let root = lock.manifest.parent().expect("absolute manifest path");
        let root = dunce::canonicalize(root)?;
        let mut cmd = cmd.clone();
        // Go names files by the directory a shell says it is in, and has to
        // find those in an overlay by the same names.
        let pwd = root.to_string_lossy().into_owned();
        cmd.env.insert("PWD".into(), pwd);
        cmd.cwd = Some(root.clone());
        let mut go = Self {
            files: lock.copies(&dir)?,
            modfile: dir.join("go.mod"),
            cmd,
            env,
            remove,
            root,
            dir,
            toolchain: None,
        };
        if lock.cutoff.is_some() {
            go.pin()?;
        }
        Ok(go)
    }

    /// Keeps `go` at the release that runs in the project.
    fn pin(&mut self) -> Result<()> {
        let output = self.run(&["env", "GOVERSION", "GOTOOLCHAIN"])?;
        let mut lines = output.lines();
        let version = lines.next().unwrap_or_default();
        let version = version.split_whitespace().next().unwrap_or_default();
        let setting = lines.next().unwrap_or_default().trim();
        self.toolchain = Some(Toolchain {
            running: version.strip_prefix("go").and_then(go_release),
            setting: setting.to_string(),
        });
        let name = match version.starts_with("go") {
            true => version,
            false => "local",
        };
        // With `path`, `go` only uses releases that are installed already.
        if !setting.ends_with("path") {
            self.cmd.env.insert("GOTOOLCHAIN".into(), name.into());
        }
        Ok(())
    }

    /// Has `go` be this release from now on.
    pub(super) fn switch(&mut self, release: GoRelease) {
        let name = format!("go{}", release.1);
        self.cmd.env.insert("GOTOOLCHAIN".into(), name);
        if let Some(toolchain) = &mut self.toolchain {
            toolchain.running = Some(release);
        }
    }

    pub(super) fn run(&self, args: &[&str]) -> Result<String> {
        run_go(&self.cmd, self.env, self.remove, &self.root, args)
    }

    /// Whether `go mod tidy` has nothing to change in the project.
    pub(super) fn is_tidy(&self, lock: &ProjectLock) -> Result<bool> {
        lock.is_tidy(&self.cmd, self.env, self.remove, &self.files)
    }

    /// Runs commands without showing what they print.
    pub(super) fn quiet(&self) -> impl Fn(&DepsCommand) -> Result<()> + use<'a> {
        let (env, remove, root) = (self.env, self.remove, self.root.clone());
        move |cmd| {
            let args = cmd.args.iter().map(String::as_str).collect_vec();
            run_go(cmd, env, remove, &root, &args).map(drop)
        }
    }

    fn modfile_arg(&self) -> String {
        format!("-modfile={}", self.modfile.display())
    }

    /// `go list -m -json` of `modules`, which can be queries, with `flags`.
    pub(super) fn list(&self, flags: &[&str], modules: &[String]) -> Result<Vec<Module>> {
        let modfile = self.modfile_arg();
        let mut found = vec![];
        for modules in modules.chunks(MAX_ARGS) {
            // Without -mod=mod, Go reads vendor/ in place of the modules. It can
            // write go.mod, which is the copy here.
            let mut args = vec!["list", "-m", "-mod=mod", &modfile, "-e", "-json"];
            args.extend(flags);
            args.push("--");
            args.extend(modules.iter().map(String::as_str));
            let output = self.run(&args)?;
            let modules = serde_json::Deserializer::from_str(&output).into_iter::<Module>();
            for module in modules {
                found.push(module.wrap_err("reading go list -m -json")?);
            }
        }
        Ok(found)
    }

    /// What decides where `go` looks for a module: its settings, and the rules
    /// by which Git goes to another repository than the one a path names.
    /// None when those rules are not known.
    fn source(&self) -> Result<Option<[String; 2]>> {
        let settings = self.run(&[&["env"], SOURCE_SETTINGS].concat())?;
        let git = DepsCommand {
            program: "git".into(),
            ..self.cmd.clone()
        };
        let keys = r"^(url\..*\.insteadof|includeif\..*)$";
        let args = ["config", "--get-regexp", keys];
        let Ok(output) = probe(&git, self.env, self.remove, &self.root, &args) else {
            return Ok(None);
        };
        let rules = String::from_utf8_lossy(&output.stdout).into_owned();
        // Git ends with 1 when there are none. Go runs it in another directory,
        // where an `includeIf` can apply that does not apply here.
        let known = matches!(output.status.code(), Some(0 | 1))
            && !rules.lines().any(|line| line.starts_with("includeif."));
        Ok(known.then_some([settings, rules]))
    }

    /// The modules at `paths`, which name new major versions, with their releases.
    /// Leaves out those Go found no releases of a short while ago, for this
    /// project or another: the update groups of a project often have the same
    /// modules, and each directory has a mise of its own.
    ///
    /// Only an answer without an error is kept. An error that says there is no
    /// such module can also mean that this project has no access to it.
    pub(super) fn major_versions(&self, go_mod: &GoMod, paths: &[String]) -> Result<Vec<Module>> {
        let source = self.source()?;
        // Go lists the releases of these otherwise because of this go.mod.
        let mut own = go_mod.replaced();
        own.extend(go_mod.excluded());
        let shared = |path: &str| source.is_some() && !own.contains(path);
        let absent = |path: &str| -> CacheManager<bool> {
            let file = dirs::CACHE.join("go-majors").join("absent.msgpack.z");
            let builder = CacheManagerBuilder::new(file).with_cache_key(path.to_string());
            let keys = source.iter().flatten().cloned();
            keys.fold(builder, CacheManagerBuilder::with_cache_key)
                .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
                .build()
        };
        let asked = paths
            .iter()
            .filter(|path| !shared(path) || !absent(path).has_fresh_value())
            .cloned()
            .collect_vec();
        let found = self.list(&["-versions"], &asked)?;
        for module in &found {
            if module.error().is_none()
                && module.versions.is_empty()
                && shared(&module.path)
                && let Err(err) = absent(&module.path).write(&true)
            {
                debug!("could not keep that there is no {}: {err:#}", module.path);
            }
        }
        Ok(found)
    }

    /// The module each of `packages` is from. None where go.mod has none for it.
    pub(super) fn packages(&self, packages: &[String]) -> Result<BTreeMap<String, Option<String>>> {
        let modfile = self.modfile_arg();
        let mut found: BTreeMap<_, _> = packages.iter().map(|p| (p.clone(), None)).collect();
        for packages in packages.chunks(MAX_ARGS) {
            // With -e and -find, a package counts whatever its files are built for.
            let mut args = vec!["list", "-mod=mod", &modfile, "-e", "-find", "-f"];
            args.extend(["{{.ImportPath}} {{with .Module}}{{.Path}}{{end}}", "--"]);
            args.extend(packages.iter().map(String::as_str));
            for line in self.run(&args)?.lines() {
                if let Some((path, module)) = line.split_once(' ')
                    && !module.is_empty()
                {
                    found.insert(path.to_string(), Some(module.to_string()));
                }
            }
        }
        Ok(found)
    }

    /// What the copy of go.mod has and selects.
    pub(super) fn state(&self) -> Result<State> {
        Ok(State {
            go_mod: self.read_mod()?,
            modules: self.selected()?,
        })
    }

    pub(super) fn read_mod(&self) -> Result<GoMod> {
        let path = self.modfile.to_string_lossy();
        let output = self.run(&["mod", "edit", "-json", &path])?;
        serde_json::from_str(&output).wrap_err("reading go mod edit -json")
    }

    /// Puts the copies back to what the project has.
    pub(super) fn reset(&self) -> Result<()> {
        for (original, copy) in self.files.values() {
            std::fs::write(copy, original)?;
        }
        Ok(())
    }

    /// Has the copy of go.mod require each target's version.
    pub(super) fn require(&self, targets: &Targets) -> Result<()> {
        let edits = targets
            .iter()
            .map(|(name, target)| format!("-require={name}@{}", target.to))
            .collect_vec();
        self.edit(&edits)
    }

    /// Edits the copy of go.mod with these flags of `go mod edit`.
    fn edit(&self, edits: &[String]) -> Result<()> {
        let path = self.modfile.to_string_lossy();
        for edits in edits.chunks(MAX_ARGS) {
            let mut args = vec!["mod", "edit"];
            args.extend(edits.iter().map(String::as_str));
            args.push(&path);
            self.run(&args)?;
        }
        Ok(())
    }

    /// Has Go read `sources` as they are after their edits. Returns the flag
    /// that does.
    fn overlay(&self, sources: &BTreeMap<PathBuf, (String, String)>) -> Result<String> {
        let mut replace = BTreeMap::new();
        for (index, (path, (_, after))) in sources.iter().enumerate() {
            let copy = self.dir.join(format!("{index}.go"));
            std::fs::write(&copy, after)?;
            replace.insert(path, copy);
        }
        let overlay = self.dir.join("overlay.json");
        let json = serde_json::json!({ "Replace": replace });
        std::fs::write(&overlay, json.to_string())?;
        Ok(format!("-overlay={}", overlay.display()))
    }

    /// The modules Go selects for the copy of go.mod.
    fn selected(&self) -> Result<Vec<Module>> {
        let mut modules = self.list(&[], &["all".to_string()])?;
        modules.retain(|module| !module.main);
        Ok(modules)
    }

    /// The modules that provide a package to the project.
    fn providers(&self) -> Result<BTreeSet<String>> {
        let modfile = self.modfile_arg();
        let format = "{{with .Module}}{{if not .Main}}{{.Path}}{{end}}{{end}}";
        let args = ["list", "-mod=mod", &modfile, "-e", "-deps", "-test", "-f"];
        let output = self.run(&[&args[..], &[format, "./..."]].concat())?;
        let paths = output.lines().filter(|line| !line.is_empty());
        Ok(paths.map(String::from).collect())
    }

    /// What each selected module requires, as `go mod graph` prints it. That
    /// stops at a module that asks for a newer Go.
    fn graph(&self) -> Result<String> {
        if let Ok(graph) = self.run(&["mod", "graph", &self.modfile_arg()]) {
            return Ok(graph);
        }
        let mut graph = String::new();
        for module in self.selected()? {
            if let Ok(text) = std::fs::read_to_string(&module.go_mod) {
                for required in requirements(&text) {
                    graph.push_str(&format!("{} {required}\n", module.node()));
                }
            }
        }
        Ok(graph)
    }
}

impl ProjectLock {
    /// Whether mise picks the versions Go updates to. Without a release age or
    /// major versions to keep apart, `go get -u` does.
    pub(super) fn resolves_go(&self) -> bool {
        self.provider == "go"
            && (self.cutoff.is_some() || self.within_major || self.majors.is_some())
    }

    /// Updates go.mod and go.sum to releases that are old enough, on copies.
    /// The project gets both files once every version in them is checked.
    pub(super) fn update_go(
        &self,
        cmd: &DepsCommand,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let temp = private_tempdir()?;
        let mut go = Go::new(self, cmd, env, remove, temp.path())?;
        let tidy = go.is_tidy(self)?;
        let before = go.state()?;
        let none = MajorPlan::default();
        let majors = self.majors.as_deref();
        let mut targets = match majors {
            // The files can have changed since the plan was made.
            Some(majors) => {
                let mut moves = majors.majors.iter();
                if let Some(reason) = moves.find_map(|m| before.go_mod.replaces(m)) {
                    bail!("the new major version cannot be taken: {reason}");
                }
                majors.check_uses(&go.root, &before.go_mod)?;
                majors.targets()
            }
            None => self.go_targets(&go, &before.go_mod)?,
        };
        loop {
            if targets.is_empty() {
                info!("no Go module has an update to take");
                return Ok(());
            }
            let plan = majors.unwrap_or(&none);
            let refused = self.resolve_go(&mut go, &targets, plan, tidy, &before, &execute)?;
            if refused.is_empty() {
                break;
            }
            // Planned with what the project had then. The next run plans anew.
            if majors.is_some() {
                let mut reasons = refused.iter().map(|refused| &refused.reason);
                bail!(
                    "the new major version cannot be taken: {}",
                    reasons.join("; ")
                );
            }
            self.hold_back(&go, &mut targets, refused)?;
        }
        let mut edits = majors.unwrap_or(&none).sources.clone();
        for (path, (original, copy)) in &go.files {
            if !copy.symlink_metadata()?.is_file() {
                bail!("expected a regular file at {}", copy.display());
            }
            let updated = std::fs::read_to_string(copy)?;
            if path.file_name().is_some_and(|name| name == "go.mod") {
                self.limits.check(path, original, &updated)?;
            }
            edits.insert(path.clone(), (original.clone(), updated));
        }
        bump::commit(&edits)
    }

    /// Has Go work out go.mod and go.sum for `targets`, on the copies. Returns
    /// what it selects that the project does not allow.
    pub(super) fn resolve_go(
        &self,
        go: &mut Go,
        targets: &Targets,
        majors: &MajorPlan,
        tidy: bool,
        before: &State,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<Vec<Refused>> {
        loop {
            go.reset()?;
            go.require(targets)?;
            let tools = majors.tools.iter();
            let tools = tools
                .flat_map(|(old, new)| [format!("-droptool={old}"), format!("-tool={new}")])
                .collect_vec();
            go.edit(&tools)?;
            let mut flags = vec![go.modfile_arg()];
            if !majors.sources.is_empty() {
                flags.push(go.overlay(&majors.sources)?);
            }
            let flags = flags.iter().map(String::as_str).collect_vec();
            let mut steps = vec![[&["get"][..], &flags[..], &["-t", "./..."]].concat()];
            if tidy {
                steps.push([&["mod", "tidy"][..], &flags[..]].concat());
            }
            let run = |args: &Vec<&str>| {
                let mut run = go.cmd.clone();
                run.args = args.iter().map(|arg| arg.to_string()).collect();
                let mut shown = args.iter().filter(|arg| !flags.contains(*arg));
                run.description = format!("go {}", shown.join(" "));
                execute(&run)
            };
            let Err(err) = steps.iter().try_for_each(run) else {
                return self.refused(go, before, majors);
            };
            match self.newer_go(go, &steps)? {
                NewerGo::No => return Err(err),
                NewerGo::Refused(refused) => return Ok(refused),
                NewerGo::Allowed(release) => {
                    info!("Go {} is needed, and old enough", release.1);
                    go.switch(release);
                }
            }
        }
    }

    /// The newest of each list of releases, newest first and by module path,
    /// that is old enough or fixes an advisory. The name of a list can be exempt too.
    pub(super) fn newest_old_enough(
        &self,
        go: &Go,
        mut lists: BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<BTreeMap<String, (String, String)>> {
        let mut found = BTreeMap::new();
        lists.retain(|name, releases| {
            let any = |path: &str| self.old_enough(name, None) || self.old_enough(path, None);
            match releases.iter().position(|(path, _)| any(path)) {
                Some(0) => {
                    found.insert(name.clone(), releases.swap_remove(0));
                    false
                }
                _ => true,
            }
        });
        while !lists.is_empty() {
            let mut asked = BTreeMap::new();
            lists.retain(|name, releases| {
                let batch = releases.len().min(DATED_AT_ONCE);
                for (order, release) in releases.drain(..batch).enumerate() {
                    asked.insert(release, (order, name.clone()));
                }
                batch > 0
            });
            let mut dated: BTreeMap<String, (usize, (String, String))> = BTreeMap::new();
            let queries = asked
                .keys()
                .map(|(path, version)| format!("{path}@{version}"));
            for module in go.list(&[], &queries.collect_vec())? {
                if let Some(error) = module.error() {
                    warn!("{} {} waits: {error}", module.path, module.version);
                    continue;
                }
                let date = module.date();
                let is_fix = self.fixes_advisory(&module);
                let release = (module.path, module.version);
                if let Some((order, name)) = asked.get(&release)
                    && (is_fix || self.old_enough(name, date) || self.old_enough(&release.0, date))
                    && dated.get(name).is_none_or(|(first, _)| order < first)
                {
                    dated.insert(name.clone(), (*order, release));
                }
            }
            lists.retain(|name, _| !dated.contains_key(name));
            found.extend(
                dated
                    .into_iter()
                    .map(|(name, (_, release))| (name, release)),
            );
        }
        Ok(found)
    }

    /// Whether the project takes a release of `name` with this `date`.
    fn old_enough(&self, name: &str, date: Option<Timestamp>) -> bool {
        self.age_exclude.contains(name)
            || self
                .cutoff
                .is_none_or(|cutoff| date.is_some_and(|date| date <= cutoff))
    }

    /// Whether the project takes this release now. One that fixes an advisory does
    /// not have to be old enough.
    fn takes_now(&self, module: &Module) -> bool {
        self.old_enough(&module.path, module.built().date()) || self.fixes_advisory(module)
    }

    /// Whether this release fixes an advisory for the version in go.mod. With a
    /// `replace`, something else is built.
    fn fixes_advisory(&self, module: &Module) -> bool {
        module.replace.is_none() && self.is_fix(&module.path, &module.version)
    }

    /// The newest release each module can go to.
    fn go_targets(&self, go: &Go, go_mod: &GoMod) -> Result<Targets> {
        let mut names: BTreeSet<String> = match self.selected.is_empty() {
            true => go_mod.required().into_iter().map(String::from).collect(),
            false => self.selected.iter().cloned().collect(),
        };
        if self.selected.is_empty() && !go_mod.is_complete() {
            names.extend(go.providers()?);
        }
        let names = names
            .into_iter()
            .filter(|name| !self.limits.excludes(name))
            .collect_vec();
        let mut targets = Targets::new();
        let (mut held, mut young, mut current) = (vec![], vec![], vec![]);
        for module in go.list(&["-u"], &names)? {
            if let Some(error) = &module.error {
                bail!("looking up {}: {}", module.path, error.err.trim());
            }
            // What is built comes from elsewhere, whatever go.mod requires.
            if module.replace.is_some() {
                if self.selected.contains(&module.path) {
                    warn!(
                        "{} is replaced in go.mod, so it stays as it is",
                        module.path
                    );
                }
                continue;
            }
            let Some(update) = &module.update else {
                current.push(module.path);
                continue;
            };
            // `go get -u` goes on to the next major version of a module that has
            // no go.mod.
            let crosses = self.within_major && is_crossing(&module.version, &update.version);
            let target = Target {
                from: Some(module.version.clone()),
                to: update.version.clone(),
                steps: 0,
            };
            if crosses {
                young.push(module.path.clone());
            } else if !self.takes_now(update) {
                young.push(module.path.clone());
                held.push(match update.date() {
                    Some(date) => format!("{} {} ({date})", module.path, update.version),
                    None => format!("{} {} (no date)", module.path, update.version),
                });
            }
            targets.insert(module.path, target);
        }
        if !held.is_empty() {
            info!("not old enough to take yet: {}", held.join(", "));
        }
        self.report_unseen(go, &current)?;
        self.step_down(go, &mut targets, &young)?;
        Ok(targets)
    }

    /// Reports the modules among `names`, which have no update, whose releases
    /// cannot be seen. To Go, one that is not found has no newer release, so a
    /// private module it has no access to would pass for an up-to-date one.
    fn report_unseen(&self, go: &Go, names: &[String]) -> Result<()> {
        for module in go.list(&["-versions"], names)? {
            let Some(error) = &module.error else {
                continue;
            };
            let (name, error) = (&module.path, error.err.trim());
            if self.selected.contains(name) {
                bail!("looking up the versions of {name}: {error}");
            }
            warn!("{name} stays as it is, since its versions cannot be read: {error}");
        }
        Ok(())
    }

    /// Moves the targets `names` to the newest release before the one they go
    /// to that is old enough, and drops those that have none.
    fn step_down(&self, go: &Go, targets: &mut Targets, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut older = BTreeMap::new();
        for module in go.list(&["-versions"], names)? {
            if let Some(error) = &module.error {
                bail!(
                    "looking up the versions of {}: {}",
                    module.path,
                    error.err.trim()
                );
            }
            if let Some(target) = targets.get(&module.path) {
                let from = target.from.as_deref();
                let versions = between(&module.versions, from, &target.to).into_iter();
                let versions = versions.filter(|version| {
                    !self.within_major || from.is_none_or(|from| !is_crossing(from, version))
                });
                let versions = versions.map(|version| (module.path.clone(), version));
                older.insert(module.path.clone(), versions.collect_vec());
            }
        }
        let mut found = self.newest_old_enough(go, older)?;
        for name in names {
            match (found.remove(name), targets.get_mut(name)) {
                (Some((_, version)), Some(target)) => target.to = version,
                _ => {
                    targets.remove(name);
                }
            }
        }
        Ok(())
    }

    /// What the update selects that the project does not allow.
    fn refused(&self, go: &Go, before: &State, majors: &MajorPlan) -> Result<Vec<Refused>> {
        let selected: BTreeSet<_> = before.modules.iter().map(Module::id).collect();
        // One that only took part in choosing versions was not in use yet.
        let used = before.go_mod.required();
        let all = !before.go_mod.is_complete();
        let had = before.modules.iter();
        let had: BTreeSet<_> = had
            .filter(|module| all || used.contains(module.path.as_str()))
            .map(Module::id)
            .collect();
        let versions = before.modules.iter();
        let versions: BTreeMap<_, _> = versions
            .map(|module| (module.path.as_str(), module.version.as_str()))
            .collect();
        // One exempt by its old path is exempt by its new one.
        let exempt = |name: &str| {
            let mut majors = majors.majors.iter();
            majors.any(|major| major.new == name && self.old_enough(&major.old, None))
        };
        let after_mod = go.read_mod()?;
        let required = after_mod.required();
        let mut refused = vec![];
        for module in go.selected()? {
            // The others only take part in choosing versions. Nothing in the
            // project imports a package from them.
            if after_mod.is_complete() && !required.contains(module.path.as_str()) {
                continue;
            }
            let built = module.built();
            // A directory in the project has no version.
            if built.version.is_empty() || had.contains(&module.id()) {
                continue;
            }
            let (name, version) = (&module.path, &module.version);
            let reason = if self.limits.excludes(name)
                && versions.contains_key(name.as_str())
                && !selected.contains(&module.id())
            {
                excluded_moved(name, version)
            } else if self.within_major
                && let Some(from) = versions.get(name.as_str())
                && is_crossing(from, version)
            {
                format!("{name} {version} is a new major version")
            } else if exempt(name) || self.takes_now(&module) {
                continue;
            } else {
                match (built.date(), &module.error) {
                    (Some(date), _) => too_young(&format!("{name} {version}"), date),
                    (None, Some(error)) => format!(
                        "the release date of {name} {version} is unknown: {}",
                        error.err.trim()
                    ),
                    (None, None) => format!("{name} {version} has no release date"),
                }
            };
            refused.push(Refused {
                node: module.node(),
                reason,
            });
        }
        // Everyone who builds the project gets the Go release go.mod asks for.
        let toolchain = after_mod.toolchain.trim_start_matches("go");
        let asked = [
            (after_mod.go != before.go_mod.go).then_some(after_mod.go.as_str()),
            (after_mod.toolchain != before.go_mod.toolchain).then_some(toolchain),
        ];
        for (number, release) in asked.into_iter().flatten().filter_map(go_release) {
            // No Go downloads one from before 1.21.
            if (number.0, number.1) < (1, 21) {
                continue;
            }
            let Some(reason) = self.young_go(&release, go_date(go, &release)?) else {
                continue;
            };
            refused.push(Refused {
                node: format!("go@{}", after_mod.go),
                reason,
            });
            break;
        }
        Ok(refused)
    }

    /// Whether `steps` failed because modules ask for a newer Go than the one
    /// that runs, and whether the project may take that release.
    fn newer_go(&self, go: &Go, steps: &[Vec<&str>]) -> Result<NewerGo> {
        if go.toolchain.is_none() {
            return Ok(NewerGo::No);
        }
        let Some(err) = steps.iter().find_map(|args| go.run(args).err()) else {
            return Ok(NewerGo::No);
        };
        self.asked_go(go, &err)
    }

    /// Whether `err`, which is Go's, is about a newer release, and the project
    /// allows that one.
    pub(super) fn asked_go(&self, go: &Go, err: &jdx_err::Report) -> Result<NewerGo> {
        let Some(toolchain) = &go.toolchain else {
            return Ok(NewerGo::No);
        };
        let Some(running) = &toolchain.running else {
            return Ok(NewerGo::No);
        };
        let is_newer = |version: &str| {
            let release = go_release(version);
            release.filter(|(number, _)| *number > running.0)
        };
        // Go names one at a time, which go.mod does not have to require yet. The
        // others would fail next.
        let mut asks = go_requirements(&err.to_string());
        if asks.is_empty() {
            return Ok(NewerGo::No);
        }
        let selected = go.selected()?.into_iter();
        asks.extend(selected.map(|module| (module.node(), module.go_version)));
        let asks = asks
            .into_iter()
            .filter_map(|(node, version)| Some((node, is_newer(&version)?)))
            .collect::<BTreeMap<_, _>>();
        let mut reasons: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut refused = vec![];
        for (node, (_, release)) in &asks {
            if !reasons.contains_key(release) {
                let reason = self.refused_go(go, toolchain, release)?;
                reasons.insert(release.clone(), reason);
            }
            if let Some(reason) = &reasons[release] {
                refused.push(Refused {
                    node: node.clone(),
                    reason: reason.clone(),
                });
            }
        }
        if !refused.is_empty() {
            return Ok(NewerGo::Refused(refused));
        }
        let newest = asks.into_values().max();
        Ok(newest.map_or(NewerGo::No, NewerGo::Allowed))
    }

    /// Why the project cannot take this Go release, if so.
    fn refused_go(&self, go: &Go, toolchain: &Toolchain, release: &str) -> Result<Option<String>> {
        if !toolchain.switches() {
            let setting = &toolchain.setting;
            return Ok(Some(format!(
                "it needs Go {release}, which GOTOOLCHAIN={setting} does not download"
            )));
        }
        Ok(self.young_go(release, go_date(go, release)?))
    }

    /// Why a Go release with this date is not old enough, if so.
    fn young_go(&self, release: &str, date: Option<Timestamp>) -> Option<String> {
        if self.old_enough("go", date) {
            return None;
        }
        Some(match date {
            Some(date) => too_young(&format!("Go {release}"), date),
            None => format!("the release date of Go {release} is unknown"),
        })
    }

    /// The targets that need a refused version.
    pub(super) fn culprits(
        &self,
        go: &Go,
        targets: &Targets,
        refused: Vec<Refused>,
    ) -> Result<BTreeSet<String>> {
        let graph = go.graph()?;
        let mut names = BTreeSet::new();
        for Refused { node, reason } in refused {
            let culprits = requirers(&graph, &node, targets);
            if culprits.is_empty() {
                bail!("{reason}, and no update that could be held back needs it");
            }
            info!("holding back {}: {reason}", culprits.iter().join(", "));
            for name in &culprits {
                if let Some(target) = targets.get(name)
                    && self.is_fix(name, &target.to)
                {
                    warn!(
                        "{name} {} fixes an advisory, but waits, as it needs a release the project cannot take yet",
                        target.to
                    );
                }
            }
            names.extend(culprits);
        }
        Ok(names)
    }

    /// Has the targets that need a refused version go to an older release, or
    /// stay as they are.
    fn hold_back(&self, go: &Go, targets: &mut Targets, refused: Vec<Refused>) -> Result<()> {
        let mut names = self.culprits(go, targets, refused)?;
        // One that keeps needing something newer is not worth more rounds.
        names.retain(|name| {
            let Some(target) = targets.get_mut(name) else {
                return false;
            };
            target.steps += 1;
            let retry = target.steps <= MAX_STEPS;
            if !retry {
                targets.remove(name);
            }
            retry
        });
        self.step_down(go, targets, &names.into_iter().collect_vec())
    }
}

/// The date of a Go release.
fn go_date(go: &Go, release: &str) -> Result<Option<Timestamp>> {
    // Every release has this one, and all of them the same date.
    let query = format!("golang.org/toolchain@v0.0.1-go{release}.linux-amd64");
    let found = go.list(&[], &[query])?;
    Ok(found.first().and_then(Module::date))
}

fn too_young(release: &str, date: Timestamp) -> String {
    format!("{release} is from {date}, after the release cutoff")
}

/// A module version, by which Go orders them.
pub(super) fn go_version(version: &str) -> Option<Version> {
    Version::parse(version.strip_prefix('v')?).ok()
}

/// Whether a module that goes `from` one version `to` another, and keeps its
/// path, gets a new major version. Its path says so otherwise. Go takes v0 and
/// v1 for one line.
pub(super) fn is_crossing(from: &str, to: &str) -> bool {
    let major = |version| go_version(version).map(|version| version.major.max(1));
    major(to) > major(from)
}

/// The releases after `from` and before `to`, newest first. A prerelease only
/// counts when `to` is one, which Go picks for a module without releases.
fn between(versions: &[String], from: Option<&str>, to: &str) -> Vec<String> {
    let from = from.map(go_version);
    let (Some(to), false) = (go_version(to), matches!(from, Some(None))) else {
        return vec![];
    };
    let from = from.flatten();
    versions
        .iter()
        .filter_map(|text| Some((go_version(text)?, text)))
        .filter(|(version, _)| {
            from.as_ref()
                .is_none_or(|from| version.cmp_precedence(from).is_gt())
                && version.cmp_precedence(&to).is_lt()
                && (version.pre.is_empty() || !to.pre.is_empty())
        })
        .sorted_by(|(a, _), (b, _)| b.cmp_precedence(a))
        .map(|(_, text)| text.clone())
        .collect()
}

/// The modules in Go's `error` that ask for a newer release than the one that
/// runs, and the release each asks for.
fn go_requirements(error: &str) -> Vec<(String, String)> {
    xx::regex!(r"(\S+@[^\s:]+)(?:: module \S+)? requires go >= (\S+) \(running go")
        .captures_iter(error)
        .map(|found| (found[1].to_string(), found[2].to_string()))
        .collect()
}

/// What the go.mod `text` requires, each as `path@version`.
fn requirements(text: &str) -> Vec<String> {
    let mut found = vec![];
    let mut block = None;
    for line in text.lines() {
        // Go also takes `require(` for the start of a block.
        let line = line.split("//").next().unwrap_or_default();
        let line = line.replace('(', " ( ");
        let words = line.split_whitespace().collect_vec();
        let (is_require, rest) = match (block, words.as_slice()) {
            (None, [verb, "("]) => {
                block = Some(*verb == "require");
                continue;
            }
            (Some(_), [")"]) => {
                block = None;
                continue;
            }
            (Some(is_require), rest) => (is_require, rest),
            (None, [verb, rest @ ..]) => (*verb == "require", rest),
            (None, []) => continue,
        };
        if is_require
            && let [path, version] = rest
            && let (Some(path), Some(version)) = (go_unquote(path), go_unquote(version))
        {
            found.push(format!("{path}@{version}"));
        }
    }
    found
}

/// The numbers of a Go release, and its name.
type GoRelease = ((u32, u32, i32), String);

/// The numbers of a Go release such as `1.24.1` or `1.25rc1`, and its name. A
/// `go` line can name only a language version, whose first release ends in `.0`.
fn go_release(version: &str) -> Option<GoRelease> {
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    let (major, rest) = version.split_once('.')?;
    let (minor, rest) = rest.split_at(digits(rest));
    let numbers = (major.parse().ok()?, minor.parse().ok()?);
    let number = |text: &str| text[..digits(text)].parse::<i32>().ok();
    // The betas and release candidates come before the first release.
    let patch = match rest {
        "" => 0,
        _ => rest
            .strip_prefix('.')
            .map(number)
            .or_else(|| Some(number(rest.strip_prefix("rc")?).map(|n| n - 1000)))
            .or_else(|| Some(number(rest.strip_prefix("beta")?).map(|n| n - 2000)))
            .unwrap_or(Some(0))?,
    };
    let release = match rest.is_empty() {
        true => format!("{version}.0"),
        false => version.to_string(),
    };
    Some(((numbers.0, numbers.1, patch), release))
}

/// The targets whose new release requires `node`, itself or through others, by
/// the output of `go mod graph`.
fn requirers(graph: &str, node: &str, targets: &Targets) -> BTreeSet<String> {
    let mut by_required: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (requirer, required) in graph.lines().filter_map(|line| line.split_once(' ')) {
        by_required.entry(required).or_default().push(requirer);
    }
    let mut found = BTreeSet::new();
    let mut seen = BTreeSet::from([node]);
    let mut queue = vec![node];
    while let Some(node) = queue.pop() {
        if let Some((name, version)) = node.split_once('@')
            && targets.get(name).is_some_and(|target| target.to == version)
        {
            found.insert(name.to_string());
        }
        for requirer in by_required.get(node).into_iter().flatten() {
            if seen.insert(requirer) {
                queue.push(requirer);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(names: &[(&str, &str)]) -> Targets {
        let target = |to: &str| Target {
            from: Some("v1.0.0".into()),
            to: to.into(),
            steps: 0,
        };
        let names = names.iter();
        names
            .map(|(name, to)| (name.to_string(), target(to)))
            .collect()
    }

    #[test]
    fn a_release_without_a_date_is_not_an_old_one() {
        let date = |json: &str| serde_json::from_str::<Module>(json).unwrap().date();
        assert!(date(r#"{"Time":"2024-01-23T18:54:04Z"}"#).is_some());
        // What Go prints for one its proxy gives no date.
        assert_eq!(date(r#"{"Time":"0001-01-01T00:00:00Z"}"#), None);
        assert_eq!(date(r#"{"Path":"example.com/a"}"#), None);
    }

    #[test]
    fn older_releases_come_newest_first() {
        let versions = [
            "v1.0.0",
            "v1.9.0",
            "v1.10.0",
            "v1.11.0-rc.1",
            "v1.11.0",
            "v2.0.0+incompatible",
        ]
        .map(String::from);
        assert_eq!(
            between(&versions, Some("v1.0.0"), "v1.11.0"),
            ["v1.10.0", "v1.9.0"]
        );
        assert_eq!(
            between(&versions, Some("v1.9.0"), "v2.0.0+incompatible"),
            ["v1.11.0", "v1.10.0"]
        );
        // Go picks a prerelease only for a module that has nothing else.
        let versions = ["v0.1.0-a", "v0.1.0-b", "v0.1.0-c"].map(String::from);
        assert_eq!(
            between(&versions, Some("v0.1.0-a"), "v0.1.0-c"),
            ["v0.1.0-b"]
        );
        // A commit has no releases before it.
        let commit = "v0.0.0-20240123185404-0123456789ab";
        assert!(between(&[], Some("v0.0.0-20200123185404-0123456789ab"), commit).is_empty());
    }

    #[test]
    fn a_path_can_go_through_major_versions() {
        assert!(is_crossing("v1.5.0", "v2.0.0+incompatible"));
        assert!(is_crossing("v2.9.0+incompatible", "v3.0.0+incompatible"));
        assert!(!is_crossing("v2.0.0+incompatible", "v2.1.0+incompatible"));
        // Go promises nothing about v0, and does not give v1 another path.
        assert!(!is_crossing("v0.9.0", "v1.0.0"));
    }

    #[test]
    fn gos_message_names_the_module_that_needs_a_newer_one() {
        assert_eq!(
            go_requirements(
                "go get failed: go: example.com/a@v1.1.0: module example.com/a@v1.1.0 requires go >= 1.99.0 (running go 1.27.5; GOTOOLCHAIN=go1.27.5)"
            ),
            [("example.com/a@v1.1.0".to_string(), "1.99.0".to_string())]
        );
        // One that go.mod replaces with a directory.
        assert_eq!(
            go_requirements(
                "go: example.com/a@v1.0.0: module ../a requires go >= 1.99 (running go 1.27.5)"
            ),
            [("example.com/a@v1.0.0".to_string(), "1.99".to_string())]
        );
        assert!(go_requirements("go: example.com/a@v1.1.0: checksum mismatch").is_empty());
    }

    #[test]
    fn requirements_are_read_in_both_forms() {
        let text = "module example.com/a\n\ngo 1.21\n\nrequire \"example.com/b\" v1.0.0 // indirect\nrequire(\n\texample.com/c v0.0.0-20200101000000-abcdefabcdef\n\texample.com/d v2.0.0+incompatible\n)\nexclude example.com/e v1.0.0\nexclude (\n\texample.com/e v1.1.0\n)\nreplace example.com/f => ../f\n";
        assert_eq!(
            requirements(text),
            [
                "example.com/b@v1.0.0",
                "example.com/c@v0.0.0-20200101000000-abcdefabcdef",
                "example.com/d@v2.0.0+incompatible",
            ]
        );
    }

    #[test]
    fn go_releases_are_ordered_by_number() {
        let release = |version| go_release(version).unwrap();
        assert_eq!(release("1.24.10"), ((1, 24, 10), "1.24.10".into()));
        // A language version is not a release itself.
        assert_eq!(release("1.24"), ((1, 24, 0), "1.24.0".into()));
        assert_eq!(release("1.25rc1"), ((1, 25, -999), "1.25rc1".into()));
        let ordered = [
            "1.24.9",
            "1.24.10",
            "1.25beta2",
            "1.25rc1",
            "1.25rc2",
            "1.25.0",
        ];
        assert!(
            ordered
                .map(|version| release(version).0)
                .is_sorted_by(|a, b| a < b)
        );
        assert!(go_release("default").is_none());
        let is_complete = |go: &str| {
            let go = go.into();
            GoMod {
                go,
                ..Default::default()
            }
            .is_complete()
        };
        assert!(is_complete("1.17"));
        assert!(!is_complete("1.16"));
        // Without a go line, Go takes a module for one from Go 1.16.
        assert!(!is_complete(""));
    }

    #[test]
    fn only_updates_that_need_a_version_are_held_back_for_it() {
        let graph = "example.com/app example.com/a@v1.2.0
example.com/app example.com/b@v1.5.0
example.com/app example.com/c@v1.1.0
example.com/a@v1.2.0 example.com/mid@v1.0.0
example.com/a@v1.1.0 example.com/b@v1.5.0
example.com/mid@v1.0.0 example.com/b@v1.5.0
example.com/mid@v1.0.0 example.com/a@v1.2.0
example.com/c@v1.1.0 example.com/b@v1.4.0";
        let targets = targets(&[
            ("example.com/a", "v1.2.0"),
            ("example.com/b", "v1.4.0"),
            ("example.com/c", "v1.1.0"),
        ]);
        let found = requirers(graph, "example.com/b@v1.5.0", &targets);
        assert_eq!(found, BTreeSet::from(["example.com/a".to_string()]));
        // The project itself is no update that could be held back.
        assert!(requirers(graph, "example.com/d@v1.0.0", &targets).is_empty());
    }
}
