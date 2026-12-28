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
use std::path::PathBuf;

use eyre::{Result, WrapErr, bail};
use itertools::Itertools;
use jiff::Timestamp;
use semver::Version;
use serde::Deserialize;

use super::group::go_unquote;
use super::limits::excluded_moved;
use super::{DepsCommand, ProjectLock, bump, private_tempdir, probe};

/// Module paths and versions given to one `go` command, which Windows limits
/// the length of.
const MAX_ARGS: usize = 100;
/// How many of a module's releases are dated at a time, from the newest.
const DATED_AT_ONCE: usize = 5;
/// How often a module is tried at an older release before it stays as it is.
const MAX_STEPS: usize = 5;

/// A module as `go list -m -json` prints it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Module {
    path: String,
    version: String,
    time: String,
    main: bool,
    /// The Go release its go.mod asks for, and where a copy of that file is.
    go_version: String,
    go_mod: String,
    update: Option<Box<Module>>,
    replace: Option<Box<Module>>,
    versions: Vec<String>,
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
struct GoMod {
    go: String,
    toolchain: String,
    require: Option<Vec<Module>>,
}

impl GoMod {
    fn required(&self) -> BTreeSet<&str> {
        let modules = self.require.iter().flatten();
        modules.map(|module| module.path.as_str()).collect()
    }

    /// Whether go.mod names every module that provides a package to the
    /// project, as it does from Go 1.17 on.
    fn is_complete(&self) -> bool {
        go_release(&self.go).is_some_and(|(version, _)| version >= (1, 17, 0))
    }
}

/// A module update: the version it is at, and the one it goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    from: String,
    to: String,
    steps: usize,
}

type Targets = BTreeMap<String, Target>;

/// Why the project cannot take a version Go selected, and the version's name in
/// `go mod graph`.
struct Refused {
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
enum NewerGo {
    /// It is new enough, so something else is wrong.
    No,
    Refused(Vec<Refused>),
    /// The modules need this one, which the project may take.
    Allowed(GoRelease),
}

/// Runs the project's `go` on copies of its module files.
struct Go<'a> {
    lock: &'a ProjectLock,
    cmd: DepsCommand,
    env: &'a BTreeMap<String, String>,
    remove: &'a BTreeSet<String>,
    /// By the path of each file in the project: its contents and its copy.
    files: BTreeMap<PathBuf, (String, PathBuf)>,
    modfile: PathBuf,
    /// Set when `go` may not switch to another release by itself.
    toolchain: Option<Toolchain>,
}

impl Go<'_> {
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
    fn switch(&mut self, release: GoRelease) {
        let name = format!("go{}", release.1);
        self.cmd.env.insert("GOTOOLCHAIN".into(), name);
        if let Some(toolchain) = &mut self.toolchain {
            toolchain.running = Some(release);
        }
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let root = self.lock.manifest.parent().expect("absolute manifest path");
        let output = probe(&self.cmd, self.env, self.remove, root, args)?;
        if !output.status.success() {
            bail!(
                "go {} failed: {}",
                args.iter().take(2).join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    fn modfile_arg(&self) -> String {
        format!("-modfile={}", self.modfile.display())
    }

    /// `go list -m -json` of `modules`, which can be queries, with `flags`.
    fn list(&self, flags: &[&str], modules: &[String]) -> Result<Vec<Module>> {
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

    fn read_mod(&self) -> Result<GoMod> {
        let path = self.modfile.to_string_lossy();
        let output = self.run(&["mod", "edit", "-json", &path])?;
        serde_json::from_str(&output).wrap_err("reading go mod edit -json")
    }

    /// Puts the copies back to what the project has.
    fn reset(&self) -> Result<()> {
        for (original, copy) in self.files.values() {
            std::fs::write(copy, original)?;
        }
        Ok(())
    }

    /// Has the copy of go.mod require each target's version.
    fn require(&self, targets: &Targets) -> Result<()> {
        let path = self.modfile.to_string_lossy();
        let edits = targets
            .iter()
            .map(|(name, target)| format!("-require={name}@{}", target.to))
            .collect_vec();
        for edits in edits.chunks(MAX_ARGS) {
            let mut args = vec!["mod", "edit"];
            args.extend(edits.iter().map(String::as_str));
            args.push(&path);
            self.run(&args)?;
        }
        Ok(())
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
    /// Whether mise picks the versions Go updates to, which only a release age
    /// asks for.
    pub(super) fn resolves_go(&self) -> bool {
        self.provider == "go" && self.cutoff.is_some()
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
        let dir = dunce::canonicalize(temp.path())?;
        let mut go = Go {
            lock: self,
            cmd: cmd.clone(),
            env,
            remove,
            files: self.copies(&dir)?,
            modfile: dir.join("go.mod"),
            toolchain: None,
        };
        go.pin()?;
        let tidy = self.is_tidy(&go.cmd, env, remove, &go.files)?;
        let before_mod = go.read_mod()?;
        let before = go.selected()?;
        let mut targets = self.go_targets(&go, &before_mod)?;
        loop {
            if targets.is_empty() {
                info!("no Go module has an update to take");
                return Ok(());
            }
            go.reset()?;
            go.require(&targets)?;
            let modfile = go.modfile_arg();
            let mut steps = vec![vec!["get", &modfile, "-t", "./..."]];
            if tidy {
                steps.push(vec!["mod", "tidy", &modfile]);
            }
            let run = |args: &Vec<&str>| {
                let mut run = go.cmd.clone();
                run.args = args.iter().map(|arg| arg.to_string()).collect();
                let mut shown = args.iter().filter(|arg| **arg != modfile);
                run.description = format!("go {}", shown.join(" "));
                execute(&run)
            };
            let refused = match steps.iter().try_for_each(run) {
                Ok(()) => self.refused(&go, &before_mod, &before)?,
                Err(err) => match self.newer_go(&go, &steps)? {
                    NewerGo::No => return Err(err),
                    NewerGo::Refused(refused) => refused,
                    NewerGo::Allowed(release) => {
                        info!("Go {} is needed, and old enough", release.1);
                        go.switch(release);
                        continue;
                    }
                },
            };
            if refused.is_empty() {
                break;
            }
            self.hold_back(&go, &mut targets, refused)?;
        }
        let mut edits = BTreeMap::new();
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

    /// Whether the project takes a release of `name` with this `date`.
    fn old_enough(&self, name: &str, date: Option<Timestamp>) -> bool {
        self.age_exclude.contains(name)
            || self
                .cutoff
                .is_none_or(|cutoff| date.is_some_and(|date| date <= cutoff))
    }

    /// Whether the project takes this release now. One that fixes an advisory for
    /// the version in go.mod does not have to be old enough, unless a `replace`
    /// has something else built.
    fn takes_now(&self, module: &Module) -> bool {
        self.old_enough(&module.path, module.built().date())
            || (module.replace.is_none() && self.is_fix(&module.path, &module.version))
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
            let target = Target {
                from: module.version.clone(),
                to: update.version.clone(),
                steps: 0,
            };
            if !self.takes_now(update) {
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
        let mut older: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for module in go.list(&["-versions"], names)? {
            if let Some(error) = &module.error {
                bail!(
                    "looking up the versions of {}: {}",
                    module.path,
                    error.err.trim()
                );
            }
            if let Some(target) = targets.get(&module.path) {
                let versions = between(&module.versions, &target.from, &target.to);
                older.insert(module.path, versions);
            }
        }
        let mut found = BTreeMap::new();
        while !older.is_empty() {
            let mut queries = vec![];
            older.retain(|name, versions| {
                let batch = versions.len().min(DATED_AT_ONCE);
                let batch = versions.drain(..batch).collect_vec();
                queries.extend(batch.iter().map(|version| format!("{name}@{version}")));
                !batch.is_empty()
            });
            // In the order asked for, so the first is the newest.
            for module in go.list(&[], &queries)? {
                if let Some(error) = &module.error {
                    warn!(
                        "{} {} waits: {}",
                        module.path,
                        module.version,
                        error.err.trim()
                    );
                    continue;
                }
                if !found.contains_key(&module.path) && self.takes_now(&module) {
                    older.remove(&module.path);
                    found.insert(module.path, module.version);
                }
            }
        }
        for name in names {
            match (found.remove(name), targets.get_mut(name)) {
                (Some(version), Some(target)) => target.to = version,
                _ => {
                    targets.remove(name);
                }
            }
        }
        Ok(())
    }

    /// What the update selects that the project does not allow.
    fn refused(&self, go: &Go, before_mod: &GoMod, before: &[Module]) -> Result<Vec<Refused>> {
        let selected: BTreeSet<_> = before.iter().map(Module::id).collect();
        // One that only took part in choosing versions was not in use yet.
        let used = before_mod.required();
        let had: BTreeSet<_> = before
            .iter()
            .filter(|module| !before_mod.is_complete() || used.contains(module.path.as_str()))
            .map(Module::id)
            .collect();
        let names: BTreeSet<_> = before.iter().map(|module| module.path.as_str()).collect();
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
                && names.contains(name.as_str())
                && !selected.contains(&module.id())
            {
                excluded_moved(name, version)
            } else if self.takes_now(&module) {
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
            (after_mod.go != before_mod.go).then_some(after_mod.go.as_str()),
            (after_mod.toolchain != before_mod.toolchain).then_some(toolchain),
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
        let Some(err) = steps.iter().find_map(|args| go.run(args).err()) else {
            return Ok(NewerGo::No);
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

    /// Has the targets that need a refused version go to an older release, or
    /// stay as they are.
    fn hold_back(&self, go: &Go, targets: &mut Targets, refused: Vec<Refused>) -> Result<()> {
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
fn go_version(version: &str) -> Option<Version> {
    Version::parse(version.strip_prefix('v')?).ok()
}

/// The releases after `from` and before `to`, newest first. A prerelease only
/// counts when `to` is one, which Go picks for a module without releases.
fn between(versions: &[String], from: &str, to: &str) -> Vec<String> {
    let (Some(from), Some(to)) = (go_version(from), go_version(to)) else {
        return vec![];
    };
    versions
        .iter()
        .filter_map(|text| Some((go_version(text)?, text)))
        .filter(|(version, _)| {
            version.cmp_precedence(&from).is_gt()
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
            from: "v1.0.0".into(),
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
            between(&versions, "v1.0.0", "v1.11.0"),
            ["v1.10.0", "v1.9.0"]
        );
        assert_eq!(
            between(&versions, "v1.9.0", "v2.0.0+incompatible"),
            ["v1.11.0", "v1.10.0"]
        );
        // Go picks a prerelease only for a module that has nothing else.
        let versions = ["v0.1.0-a", "v0.1.0-b", "v0.1.0-c"].map(String::from);
        assert_eq!(between(&versions, "v0.1.0-a", "v0.1.0-c"), ["v0.1.0-b"]);
        // A commit has no releases before it.
        let commit = "v0.0.0-20240123185404-0123456789ab";
        assert!(between(&[], "v0.0.0-20200123185404-0123456789ab", commit).is_empty());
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
