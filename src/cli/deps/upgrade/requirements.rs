//! Updates the versions pinned in requirements.txt files.
//!
//! pip finds the newer releases itself, from a copy of the files in which the
//! pins are lower bounds. It applies its own configuration to that, so mise
//! never has to ask an index for a package, or know which one has it. A file that
//! pip-compile or uv wrote is written again by the same command.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use eyre::{Result, WrapErr, bail, eyre};
use itertools::Itertools;
use jiff::Timestamp;
use regex::Regex;
use serde::Deserialize;

use super::ci::included;
use super::group::planning_env;
use super::limits::{Limits, excluded_moved};
use super::planner::{Change, Plan, Planner, Takes, cutoff};
use super::python::{self, Found, Manifests, Requirement, Syntax, Target, normalize};
use super::{DepsCommand, DepsUpgrade, clauses, probe};

pub(super) struct Pip;

#[async_trait(?Send)]
impl Planner for Pip {
    fn name(&self) -> &'static str {
        "pip"
    }

    fn title(&self) -> &'static str {
        "Update Python requirements"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: false,
            release_age: true,
            exclude_path: true,
        }
    }

    /// Only a group that names it updates these files. mise's own groups wait for
    /// releases to age, which needs a newer pip than most systems have, and a
    /// project in another language can have such a file only for its docs.
    fn used(&self, _root: &Path) -> Result<bool> {
        Ok(false)
    }

    fn used_by_name(&self, root: &Path) -> Result<bool> {
        Ok(!Project::read(root, &[])?.names().is_empty())
    }

    fn locks(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let mut files = included(root, &[])?;
        files.retain(|path| is_requirements(path));
        Ok(files)
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        if !opts.age_exclude.is_empty() {
            bail!(
                "--age-exclude does not support pip, which has one release age for every package"
            );
        }
        let project = Project::read(root, &opts.exclude_path)?;
        let limits = Limits::new(self.name(), &opts.exclude_package, &Default::default())?;
        let selected: Vec<_> = opts.package.iter().map(|name| normalize(name)).collect();
        project.check(&selected)?;
        let (env, remove) = planning_env().await?;
        let run = Run {
            root,
            selected,
            limits,
            cutoff: cutoff(opts)?,
            env,
            remove,
        };
        project.plan(&run)
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(Project::read(root, &opts.exclude_path)?.names())
    }
}

/// Whether a file with this name has requirements, as most projects name them.
fn is_requirements(path: &Path) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(.*[-_.])?(requirements|constraints)([-_.].*)?\.(txt|pip)$").unwrap()
    });
    let name = path.file_name().and_then(|name| name.to_str());
    let dir = path.parent().and_then(Path::file_name);
    name.is_some_and(|name| {
        NAME.is_match(name)
            || name.ends_with(".txt") && dir.is_some_and(|dir| dir == "requirements")
    })
}

/// One line of a file, where a backslash continues it on the next.
#[derive(Debug, PartialEq)]
enum Line {
    Requirement {
        name: String,
        /// The whole requirement, and its versions.
        text: Range<usize>,
        specifier: Range<usize>,
        has_marker: bool,
    },
    Include {
        file: String,
        is_constraint: bool,
    },
    /// A setting of pip's, such as an index.
    Option(String),
    /// Something that is not from an index.
    Local(String),
}

/// What a file says a tool wrote it with.
#[derive(Debug, PartialEq)]
enum Origin {
    Command(String),
    Unknown,
}

#[derive(Debug)]
struct File {
    text: String,
    lines: Vec<Line>,
    has_hashes: bool,
    origin: Option<Origin>,
}

impl File {
    fn parse(text: String) -> Self {
        let mut file = Self {
            lines: vec![],
            has_hashes: false,
            origin: origin(&text),
            text,
        };
        let mut at = 0;
        let mut line = String::new();
        for physical in file.text.split_inclusive('\n') {
            let end = physical.trim_end_matches(['\r', '\n']);
            // Spaces keep what follows where the file has it.
            if let Some(continued) = end.strip_suffix('\\') {
                line.push_str(continued);
                line.push_str(&" ".repeat(physical.len() - continued.len()));
                continue;
            }
            line.push_str(physical);
            let (parsed, has_hash) = parse_line(&line, at);
            file.lines.extend(parsed);
            file.has_hashes |= has_hash;
            at += line.len();
            line.clear();
        }
        let (parsed, has_hash) = parse_line(&line, at);
        file.lines.extend(parsed);
        file.has_hashes |= has_hash;
        file
    }

    /// Each pinned package with the version it is at. A package can have a pin
    /// for each of several environments.
    fn pins(&self) -> BTreeMap<String, Vec<String>> {
        let mut pins: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for line in &self.lines {
            if let Line::Requirement {
                name, specifier, ..
            } = line
                && let Some(clause) = self.pin(specifier)
            {
                pins.entry(name.clone()).or_default().push(clause.version);
            }
        }
        pins
    }

    /// The version `specifier` pins, if that is all it does.
    fn pin(&self, specifier: &Range<usize>) -> Option<clauses::Clause> {
        let text = &self.text[specifier.clone()];
        let clauses = python::clauses_in(text, specifier.start, Syntax::Python)?;
        let [clause] = <[_; 1]>::try_from(clauses).ok()?;
        (clause.op == "==" && !clause.version.ends_with(".*")).then_some(clause)
    }
}

/// What the logical line `line`, which starts `at` bytes into its file, has, and
/// whether that includes a hash.
fn parse_line(line: &str, at: usize) -> (Option<Line>, bool) {
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|\s)#").unwrap());
    let end = COMMENT.find(line).map_or(line.len(), |found| found.start());
    let line = &line[..end];
    let text = line.trim();
    if text.is_empty() {
        return (None, false);
    }
    if text.starts_with('-') {
        let (option, value) = match text.find([' ', '\t', '=']) {
            Some(split) => (&text[..split], text[split + 1..].trim()),
            // The short ones can have it right after.
            None if !text.starts_with("--") && text.len() > 2 && text.is_char_boundary(2) => {
                text.split_at(2)
            }
            None => (text, ""),
        };
        let value = value.trim_matches(['"', '\'']);
        let parsed = match option {
            "-r" | "--requirement" | "-c" | "--constraint" => Line::Include {
                file: value.into(),
                is_constraint: matches!(option, "-c" | "--constraint"),
            },
            "-e" | "--editable" => Line::Local(value.into()),
            _ => Line::Option(text.into()),
        };
        return (Some(parsed), false);
    }
    // Options of the one requirement follow it.
    let options = [" --", "\t--"].iter().filter_map(|start| line.find(start));
    let options = options.min().unwrap_or(line.len());
    let has_hash = line[options..].contains("--hash");
    let requirement = line[..options].trim_end();
    let start = requirement.len() - requirement.trim_start().len();
    let requirement = requirement.trim_start();
    let parsed = match Requirement::parse(requirement) {
        Some(parsed) if !parsed.is_url => Line::Requirement {
            name: parsed.name,
            text: at + start..at + start + requirement.len(),
            specifier: at + start + parsed.specifier.start..at + start + parsed.specifier.end,
            has_marker: parsed.has_marker,
        },
        _ => Line::Local(requirement.into()),
    };
    (Some(parsed), has_hash)
}

/// The tool that wrote `text`, by the comment it starts its files with.
fn origin(text: &str) -> Option<Origin> {
    static GENERATED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(auto-?generated|generated by)\b").unwrap());
    let mut comments = text
        .lines()
        .map_while(|line| match line.trim() {
            "" => Some(""),
            line => line.strip_prefix('#'),
        })
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let generated = comments.find(|line| GENERATED.is_match(line))?;
    let mut rest = std::iter::once(generated).chain(comments);
    let command = rest
        .find(|line| line.ends_with("command:"))
        .and_then(|_| rest.next());
    Some(match command {
        Some(command) => Origin::Command(command.into()),
        None => Origin::Unknown,
    })
}

/// The command that wrote a file, in the terms of the tool.
#[derive(Debug, PartialEq)]
struct Compile {
    /// As the file has it.
    command: String,
    tool: Tool,
    /// The options that decide what it writes.
    options: Vec<String>,
    inputs: Vec<String>,
    /// Relative to the project.
    dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    PipCompile,
    Uv,
}

/// The options of either tool that mise passes on, with whether each takes a
/// value. A file could name others that run something or write elsewhere.
const OPTIONS: &[(&str, bool)] = &[
    ("--all-extras", false),
    ("--all-build-deps", false),
    ("--allow-unsafe", false),
    ("--annotate", false),
    ("--annotation-style", true),
    ("--constraint", true),
    ("--default-index", true),
    ("--emit-build-options", false),
    ("--emit-find-links", false),
    ("--emit-index-annotation", false),
    ("--emit-index-url", false),
    ("--emit-marker-expression", false),
    ("--emit-options", false),
    ("--emit-trusted-host", false),
    ("--extra", true),
    ("--extra-index-url", true),
    ("--fork-strategy", true),
    ("--generate-hashes", false),
    ("--group", true),
    ("--header", false),
    ("--index", true),
    ("--index-strategy", true),
    ("--index-url", true),
    ("--newline", true),
    ("--no-allow-unsafe", false),
    ("--no-annotate", false),
    ("--no-build", false),
    ("--no-emit-find-links", false),
    ("--no-emit-index-url", false),
    ("--no-emit-options", false),
    ("--no-emit-package", true),
    ("--no-emit-trusted-host", false),
    ("--no-index", false),
    ("--no-reuse-hashes", false),
    ("--no-sources", false),
    ("--no-strip-extras", false),
    ("--no-strip-markers", false),
    ("--only-binary", true),
    ("--override", true),
    ("--pre", false),
    ("--prerelease", true),
    ("--python-platform", true),
    ("--python-version", true),
    ("--resolution", true),
    ("--resolver", true),
    ("--strip-extras", false),
    ("--universal", false),
    ("--unsafe-package", true),
];
/// The ones that say what to update and where to write it, or how much to print.
const DROPPED: &[(&str, bool)] = &[
    ("--output-file", true),
    ("--quiet", false),
    ("--upgrade", false),
    ("--upgrade-package", true),
    ("--verbose", false),
];
/// What the short options both have, or only one of them, stand for.
const SHORT: &[(&str, &str)] = &[
    ("-U", "--upgrade"),
    ("-P", "--upgrade-package"),
    ("-c", "--constraint"),
    ("-i", "--index-url"),
    ("-o", "--output-file"),
    ("-q", "--quiet"),
    ("-v", "--verbose"),
];

impl Compile {
    /// Reads `command`, which wrote the file at `path`.
    fn parse(command: &str, path: &Path, root: &Path) -> Result<Self> {
        let words = shell_words::split(command)?;
        let words: Vec<_> = words.iter().map(String::as_str).collect();
        let (tool, args) = match words.as_slice() {
            ["pip-compile", args @ ..] => (Tool::PipCompile, args),
            ["uv", "pip", "compile", args @ ..] => (Tool::Uv, args),
            _ => bail!("mise does not run `{command}`"),
        };
        let (mut options, mut inputs, mut output) = (vec![], vec![], None);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with('-') {
                inputs.push(arg.to_string());
                continue;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (*arg, None),
            };
            let short = SHORT.iter().find(|(short, _)| *short == name);
            let name = short.map_or(name, |(_, long)| long);
            let known = |options: &[(&str, bool)]| {
                let mut options = options.iter();
                options.find(|(known, _)| *known == name).map(|(_, v)| *v)
            };
            let kept = known(OPTIONS);
            let Some(takes_value) = kept.or_else(|| known(DROPPED)) else {
                bail!("mise does not pass on {name} from `{command}`");
            };
            let value = match (takes_value, inline) {
                (true, Some(value)) => Some(value),
                (true, None) => {
                    let value = args.next();
                    Some(*value.ok_or_else(|| eyre!("{name} has no value in `{command}`"))?)
                }
                (false, None) => None,
                (false, Some(_)) => bail!("{name} takes no value in `{command}`"),
            };
            if name == "--output-file" {
                output = value.map(PathBuf::from);
            } else if kept.is_some() {
                options.push(match value {
                    Some(value) => format!("{name}={value}"),
                    None => name.to_string(),
                });
            }
        }
        // `pip-compile x.in` writes x.txt, and that of a project requirements.txt.
        if output.is_none()
            && tool == Tool::PipCompile
            && let [input] = inputs.as_slice()
        {
            let input = Path::new(input);
            output = Some(match input.extension().is_some_and(|ext| ext == "in") {
                true => input.with_extension("txt"),
                false => input.with_file_name("requirements.txt"),
            });
        }
        // The command does not say where it ran, but its paths lead there.
        let is_file = |path: PathBuf| {
            let file = dunce::canonicalize(root.join(path));
            file.is_ok_and(|file| file.is_file() && file.starts_with(root))
        };
        let own = dunce::canonicalize(root.join(path))?;
        let dirs = path.ancestors().skip(1);
        let dir = dirs.into_iter().find(|dir| {
            let writes_it = output.as_ref().is_none_or(|output| {
                dunce::canonicalize(root.join(dir).join(output)).is_ok_and(|output| output == own)
            });
            writes_it && inputs.iter().all(|input| is_file(dir.join(input)))
        });
        let Some(dir) = dir.filter(|_| !inputs.is_empty()) else {
            bail!("mise did not find the files that `{command}` reads");
        };
        Ok(Self {
            command: command.into(),
            tool,
            options,
            dir: dir.into(),
            inputs,
        })
    }
}

/// What to plan, and what to plan it with.
struct Run<'a> {
    root: &'a Path,
    selected: Vec<String>,
    limits: Limits,
    cutoff: Option<Timestamp>,
    env: BTreeMap<String, String>,
    remove: BTreeSet<String>,
}

impl Run<'_> {
    fn takes(&self, name: &str) -> bool {
        (self.selected.is_empty() || self.selected.iter().any(|selected| selected == name))
            && !self.limits.excludes(name)
    }

    /// The output of `program` in `dir`, relative to the project.
    fn output(
        &self,
        program: &str,
        dir: &Path,
        args: &[String],
        env: &[(&str, &str)],
    ) -> Result<std::process::Output> {
        let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        let cmd = DepsCommand {
            program: program.into(),
            args: vec![],
            env: env.collect(),
            cwd: None,
            description: String::new(),
            inline: false,
        };
        let args = args.iter().map(String::as_str).collect_vec();
        probe(&cmd, &self.env, &self.remove, &self.root.join(dir), &args)
    }
}

/// Why `program` failed, by what it wrote.
fn failure(program: &str, output: &std::process::Output) -> eyre::Report {
    let said = String::from_utf8_lossy(&output.stderr);
    if said.contains("--uploaded-prior-to") && said.contains("no such option") {
        return eyre!(
            "--minimum-release-age requires pip 26.0 or newer; upgrade it or use --minimum-release-age 0s"
        );
    }
    eyre!("{program} could not resolve the update: {}", said.trim())
}

/// The requirements files of a project, by path relative to it.
struct Project {
    files: BTreeMap<PathBuf, File>,
    /// The files each one includes, with whether that is as constraints.
    includes: BTreeMap<PathBuf, Vec<(PathBuf, bool)>>,
    /// The ones to write again with the command that wrote them.
    compiled: BTreeMap<PathBuf, Compile>,
    /// The ones to leave as they are, with why.
    left: BTreeMap<PathBuf, String>,
}

impl Project {
    fn read(root: &Path, exclude_path: &[PathBuf]) -> Result<Self> {
        let edited: BTreeSet<_> = included(root, exclude_path)?.into_iter().collect();
        let mut project = Self {
            files: BTreeMap::new(),
            includes: BTreeMap::new(),
            compiled: BTreeMap::new(),
            left: BTreeMap::new(),
        };
        // The ones to leave alone can still name the index for one they include.
        let mut paths = included(root, &[])?;
        paths.retain(|path| is_requirements(path));
        let mut unknown = BTreeSet::new();
        while let Some(path) = paths.pop() {
            if project.files.contains_key(&path) || project.left.contains_key(&path) {
                continue;
            }
            // Another encoding is one that pip can read and mise cannot.
            let text = match std::fs::read_to_string(root.join(&path)) {
                Ok(text) => text,
                Err(err) => {
                    unknown.insert(path.clone());
                    project.left.insert(path, format!("reading it: {err}"));
                    continue;
                }
            };
            let file = File::parse(text);
            let mut includes = vec![];
            for line in &file.lines {
                let Line::Include {
                    file: include,
                    is_constraint,
                } = line
                else {
                    continue;
                };
                if include.contains("://") {
                    continue; // pip reads it itself.
                }
                let dir = root.join(&path);
                let include_path = dir.parent().expect("a file").join(include);
                let found = dunce::canonicalize(&include_path).ok();
                let found = found.filter(|found| found.is_file());
                match found.as_deref().and_then(|f| f.strip_prefix(root).ok()) {
                    Some(found) => {
                        includes.push((found.to_owned(), *is_constraint));
                        paths.push(found.to_owned());
                    }
                    None => {
                        unknown.insert(path.clone());
                        let why = format!("it includes {include}, which is not in the project");
                        project.left.insert(path.clone(), why);
                    }
                }
            }
            match &file.origin {
                Some(Origin::Command(command)) => match Compile::parse(command, &path, root) {
                    Ok(compile) => {
                        project.compiled.insert(path.clone(), compile);
                    }
                    Err(err) => {
                        project.left.insert(path.clone(), format!("{err:#}"));
                    }
                },
                Some(Origin::Unknown) => {
                    let why = "it says that another program writes it";
                    project.left.insert(path.clone(), why.into());
                }
                None if file.has_hashes => {
                    let why = "its hashes are only for the versions it has; let pip-compile or uv write it to have them updated";
                    project.left.insert(path.clone(), why.into());
                }
                None => {}
            }
            if !edited.contains(&path) {
                let why = "it is excluded, ignored by Git or a symbolic link";
                project.compiled.remove(&path);
                project.left.entry(path.clone()).or_insert(why.into());
            }
            project.includes.insert(path.clone(), includes);
            project.files.insert(path, file);
        }
        // pip wants a hash for every package as soon as one has it, and cannot
        // read a set of files without all of them.
        let sets = project.files.keys().cloned().collect_vec();
        for path in sets {
            if project.left.contains_key(&path) || project.compiled.contains_key(&path) {
                continue;
            }
            let reads = project.reads(&path);
            let hashed = reads
                .iter()
                .find(|read| (project.files.get(*read)).is_none_or(|file| file.has_hashes));
            if let Some(hashed) = hashed {
                let why = format!("it includes {}, which has hashes", hashed.display());
                project.left.insert(path, why);
            }
        }
        // An index can be in what mise did not read, and pip would look for the
        // packages elsewhere without it.
        for set in project.sets() {
            let Some(file) = set.iter().find(|path| unknown.contains(*path)) else {
                continue;
            };
            let why = format!("mise cannot read all of what {} needs", file.display());
            for path in set.iter().filter(|path| *path != file) {
                if project.is_edited(path) {
                    project.left.insert(path.clone(), why.clone());
                }
            }
        }
        Ok(project)
    }

    /// The files that `path` includes, and those that they do.
    fn reads(&self, path: &Path) -> BTreeSet<PathBuf> {
        let mut seen = BTreeSet::new();
        let mut paths = vec![path.to_owned()];
        while let Some(path) = paths.pop() {
            for (include, _) in self.includes.get(&path).into_iter().flatten() {
                if seen.insert(include.clone()) {
                    paths.push(include.clone());
                }
            }
        }
        seen.remove(path);
        seen
    }

    /// Whether mise edits the pins in the file at `path`.
    fn is_edited(&self, path: &Path) -> bool {
        self.files.contains_key(path)
            && !self.left.contains_key(path)
            && !self.compiled.contains_key(path)
    }

    /// The packages an update could move.
    fn names(&self) -> BTreeSet<String> {
        let files = self.files.iter();
        let files = files.filter(|(path, _)| !self.left.contains_key(*path));
        files
            .flat_map(|(_, file)| file.pins().into_keys())
            .collect()
    }

    fn check(&self, selected: &[String]) -> Result<()> {
        let names = self.names();
        for name in selected {
            if names.contains(name) {
                continue;
            }
            let mut left = self.left.iter().filter(|(path, _)| {
                let file = self.files.get(*path);
                file.is_some_and(|file| file.pins().contains_key(name))
            });
            match left.next() {
                Some((path, why)) => bail!("not updating {}: {why}", path.display()),
                None => bail!("no requirements file pins {name}"),
            }
        }
        Ok(())
    }

    fn plan(&self, run: &Run) -> Result<Plan> {
        for (path, why) in &self.left {
            let has_pins = |file: &File| !file.pins().is_empty();
            if self.files.get(path).is_none_or(has_pins) {
                info!("not updating {}: {why}", path.display());
            }
        }
        let mut plan = Plan::default();
        for set in self.sets() {
            self.plan_set(&set, run, &mut plan)?;
        }
        for (path, compile) in &self.compiled {
            self.compile(path, compile, run, &mut plan)
                .wrap_err_with(|| format!("updating {}", path.display()))?;
        }
        plan.changes
            .sort_by(|a, b| (&a.path, &a.name).cmp(&(&b.path, &b.name)));
        Ok(plan)
    }

    /// The files, those that include one another together, where mise edits any.
    fn sets(&self) -> Vec<BTreeSet<PathBuf>> {
        let mut sets: Vec<BTreeSet<PathBuf>> = vec![];
        for path in self.includes.keys() {
            let mut set = self.reads(path);
            set.insert(path.clone());
            let (same, others) = sets.into_iter().partition(|other| !other.is_disjoint(&set));
            sets = others;
            set.extend(same.into_iter().flatten());
            sets.push(set);
        }
        sets.retain(|set| set.iter().any(|path| self.is_edited(path)));
        sets
    }

    fn plan_set(&self, set: &BTreeSet<PathBuf>, run: &Run, plan: &mut Plan) -> Result<()> {
        let mut manifests = Manifests::default();
        for path in set.iter().filter(|path| self.is_edited(path)) {
            let file = &self.files[path];
            for line in &file.lines {
                let Line::Requirement {
                    name,
                    specifier,
                    has_marker,
                    ..
                } = line
                else {
                    continue;
                };
                let Some(clause) = file.pin(specifier) else {
                    continue;
                };
                let clauses = vec![clause];
                if !clauses::is_supported(&clauses) {
                    let why = "mise cannot raise the way its requirement is written";
                    manifests.skipped.insert(name.clone(), why);
                    continue;
                }
                manifests.found.push(Found {
                    path: run.root.join(path),
                    name: name.clone(),
                    clauses,
                    specifier: specifier.clone(),
                    has_marker: *has_marker,
                    syntax: Syntax::Python,
                });
            }
            let text = file.text.clone();
            manifests.texts.push((run.root.join(path), text));
        }
        manifests.settle(false);
        let names = manifests.names();
        let selected = run.selected.iter().filter(|name| names.contains(*name));
        let selected = selected.cloned().collect_vec();
        if selected.is_empty() && !run.selected.is_empty() {
            return Ok(());
        }
        let raised = manifests.with_ceiling(&selected, &run.limits)?;
        if raised.is_empty() {
            return Ok(());
        }
        let versions = self.resolve_set(set, &raised, run)?;
        for name in raised.iter().filter(|name| !versions.contains_key(**name)) {
            info!("leaving {name} as it is: pip does not install it here");
        }
        let current = |name: &str| {
            let found = manifests.found.iter().filter(|found| found.name == name);
            let pinned = found.map(|found| found.clauses[0].version.as_str());
            pinned.collect()
        };
        let newest = |name: &str| versions.get(name).map(String::as_str).into_iter().collect();
        let bumped = manifests.raise(run.root, &raised, current, newest)?;
        plan.changes
            .extend(bumped.changes.iter().map(|change| Change {
                path: change.path.clone(),
                name: change.name.clone(),
                from: change.from.clone(),
                to: change.to.clone(),
                breaking: change.breaking,
                deferred: false,
                shown: None,
                release: None,
            }));
        for (path, (before, after)) in bumped.into_files() {
            let path = path.strip_prefix(run.root)?.to_owned();
            plan.edit(run.root, &path, before, after);
        }
        Ok(())
    }

    /// The version pip picks for each package that the files in `set` install,
    /// when the pins of `raised` are lower bounds. Each file that no other one
    /// includes is installed by itself, also one that mise does not edit. When two of them get a different version
    /// from a pin they share, both have to do with the older one.
    fn resolve_set(
        &self,
        set: &BTreeSet<PathBuf>,
        raised: &BTreeSet<&str>,
        run: &Run,
    ) -> Result<BTreeMap<String, String>> {
        let included: BTreeSet<_> = set.iter().flat_map(|path| self.reads(path)).collect();
        let mut tops = set.iter().filter(|path| !included.contains(*path));
        let mut tops = tops.by_ref().collect_vec();
        if tops.is_empty() {
            // They include each other in a circle.
            tops.extend(set.first());
        }
        let mut fixed = BTreeMap::new();
        loop {
            let mut versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for top in &tops {
                let installed = self.resolve(top, raised, &fixed, run)?;
                for (name, version) in installed {
                    if raised.contains(name.as_str()) {
                        versions.entry(name).or_default().insert(version);
                    }
                }
            }
            let several = versions.iter().filter(|(_, versions)| versions.len() > 1);
            let several = several.map(|(name, versions)| {
                let oldest = python::target(versions.iter().map(String::as_str));
                (name.clone(), oldest)
            });
            let several = several.collect_vec();
            if several.is_empty() {
                let one = |(name, versions): (String, BTreeSet<String>)| {
                    Some((name, versions.into_iter().next()?))
                };
                return Ok(versions.into_iter().filter_map(one).collect());
            }
            for (name, oldest) in several {
                let oldest = oldest.filter(|_| !fixed.contains_key(&name));
                let Some(Target { text, .. }) = oldest else {
                    bail!("no version of {name} suits every file that requires it");
                };
                fixed.insert(name, text);
            }
        }
    }

    /// What pip would install from the file at `top`, by name.
    fn resolve(
        &self,
        top: &Path,
        raised: &BTreeSet<&str>,
        fixed: &BTreeMap<String, String>,
        run: &Run,
    ) -> Result<BTreeMap<String, String>> {
        #[derive(Deserialize)]
        struct Report {
            install: Vec<Install>,
        }
        #[derive(Deserialize)]
        struct Install {
            metadata: Metadata,
        }
        #[derive(Deserialize)]
        struct Metadata {
            name: String,
            version: String,
        }
        let mut copy = Copy {
            project: self,
            root: run.root,
            raised,
            fixed,
            requirements: String::new(),
            constraints: String::new(),
            seen: BTreeSet::new(),
        };
        copy.add(top, is_constraints(top));
        // An index can have its credentials in there.
        let temp = super::private_tempdir()?;
        let mut args = [
            "install",
            "--dry-run",
            "--ignore-installed",
            "--quiet",
            "--no-input",
            "--disable-pip-version-check",
            "--report=-",
        ]
        .map(String::from)
        .to_vec();
        for (option, name, text) in [
            ("--requirement", "requirements.txt", &copy.requirements),
            ("--constraint", "constraints.txt", &copy.constraints),
        ] {
            let path = temp.path().join(name);
            std::fs::write(&path, text)?;
            args.push(format!("{option}={}", path.display()));
        }
        if let Some(cutoff) = run.cutoff {
            args.push(format!("--uploaded-prior-to={cutoff}"));
        }
        debug!("looking for newer releases of what {} pins", top.display());
        // Nothing gets installed, so that needs no virtualenv.
        let env = [("PIP_REQUIRE_VIRTUALENV", "false")];
        let dir = Path::new("");
        let output = match run.output("pip", dir, &args, &env) {
            Err(err) if is_missing(&err) => run
                .output("pip3", dir, &args, &env)
                .wrap_err("updating requirements files needs pip on PATH")?,
            output => output?,
        };
        if !output.status.success() {
            return Err(failure("pip", &output))
                .wrap_err_with(|| format!("updating {}", top.display()));
        }
        let report: Report =
            serde_json::from_slice(&output.stdout).wrap_err("reading what pip would install")?;
        let packages = report.install.into_iter().map(|install| install.metadata);
        Ok(packages
            .map(|package| (normalize(&package.name), package.version))
            .collect())
    }

    /// Plans what the command that wrote the file at `path` writes now.
    fn compile(&self, path: &Path, compile: &Compile, run: &Run, plan: &mut Plan) -> Result<()> {
        let file = &self.files[path];
        let old = file.pins();
        let names = old.keys().filter(|name| run.takes(name));
        let names = names.collect_vec();
        if names.is_empty() {
            return Ok(());
        }
        let temp = super::private_tempdir()?;
        let copy = temp.path().join("requirements.txt");
        // The versions it has for the packages that are not to move.
        std::fs::write(&copy, &file.text)?;
        let mut args = match compile.tool {
            Tool::Uv => vec!["pip".to_string(), "compile".into()],
            Tool::PipCompile => vec![],
        };
        args.push("--quiet".into());
        args.extend(compile.options.iter().cloned());
        args.push(format!("--output-file={}", copy.display()));
        if names.len() == old.len() {
            args.push("--upgrade".into());
        } else {
            args.extend(names.iter().map(|name| format!("--upgrade-package={name}")));
        }
        if let Some(cutoff) = run.cutoff {
            args.push(match compile.tool {
                Tool::Uv => format!("--exclude-newer={cutoff}"),
                Tool::PipCompile => format!("--pip-args=--uploaded-prior-to={cutoff}"),
            });
        }
        args.push("--".into());
        args.extend(compile.inputs.iter().cloned());
        // The command to name in the file is still the one it has.
        let (program, variable) = match compile.tool {
            Tool::Uv => ("uv", "UV_CUSTOM_COMPILE_COMMAND"),
            Tool::PipCompile => ("pip-compile", "CUSTOM_COMPILE_COMMAND"),
        };
        let env = [(variable, compile.command.as_str())];
        let output = run.output(program, &compile.dir, &args, &env)?;
        if !output.status.success() {
            return Err(failure(program, &output));
        }
        let text = std::fs::read_to_string(&copy)?;
        // The versions depend on the Python that pip-compile runs on.
        let python = |text: &str| {
            let line = text.lines().find(|line| line.contains("autogenerated by"));
            line.map(str::to_string)
        };
        if let (Some(before), Some(after)) = (python(&file.text), python(&text))
            && before != after
        {
            info!(
                "not updating {}: it was written with another Python, `{}` and not `{}`",
                path.display(),
                before.trim_start_matches(['#', ' ']),
                after.trim_start_matches(['#', ' '])
            );
            return Ok(());
        }
        let text = match file.text.contains("\r\n") && !text.contains("\r\n") {
            true => text.replace('\n', "\r\n"),
            false => text,
        };
        let new = File::parse(text);
        let count = plan.changes.len();
        for (name, versions) in new.pins() {
            let Some(before) = old.get(&name).filter(|before| **before != versions) else {
                continue;
            };
            let to = versions.iter().join(", ");
            if run.limits.excludes(&name) {
                bail!("{}", excluded_moved(&name, &to));
            }
            if !run.takes(&name) {
                info!(
                    "{}: {name} moves to {to} with the packages that need it",
                    path.display()
                );
                continue;
            }
            let target = |versions: &[String]| python::target(versions.iter().map(String::as_str));
            let breaking = match (target(before), target(&versions)) {
                (Some(before), Some(after)) => clauses::is_breaking(&before.text, &after),
                _ => true,
            };
            plan.changes.push(Change {
                path: path.to_owned(),
                name,
                from: format!("=={}", before.iter().join(", ==")),
                to: format!("=={}", versions.iter().join(", ==")),
                breaking,
                deferred: false,
                shown: None,
                release: None,
            });
        }
        // Another version of the tool can lay the same versions out anew.
        if plan.changes.len() > count {
            plan.edit(run.root, path, file.text.clone(), new.text);
        }
        Ok(())
    }
}

/// Whether the file at `path` only says which versions others may have.
fn is_constraints(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.to_ascii_lowercase().contains("constraints"))
}

fn is_missing(err: &eyre::Report) -> bool {
    let err = err
        .chain()
        .find_map(|err| err.downcast_ref::<std::io::Error>());
    err.is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

/// The files that pip reads for one of the project, as two: what they include is
/// in them, and what is not from an index is not.
struct Copy<'a> {
    project: &'a Project,
    root: &'a Path,
    raised: &'a BTreeSet<&'a str>,
    fixed: &'a BTreeMap<String, String>,
    requirements: String,
    constraints: String,
    seen: BTreeSet<(PathBuf, bool)>,
}

impl Copy<'_> {
    fn add(&mut self, path: &Path, is_constraint: bool) {
        if !self.seen.insert((path.to_owned(), is_constraint)) {
            return;
        }
        let Some(file) = self.project.files.get(path) else {
            return;
        };
        let dir = self.root.join(path);
        let dir = dir.parent().expect("a file");
        let mut includes = self.project.includes[path].iter();
        for line in &file.lines {
            let line = match line {
                Line::Include {
                    file,
                    is_constraint: as_constraint,
                } if file.contains("://") => {
                    let option = if *as_constraint { "-c" } else { "-r" };
                    format!("{option} {file}")
                }
                Line::Include { .. } => {
                    if let Some((include, as_constraint)) = includes.next() {
                        self.add(include, is_constraint || *as_constraint);
                    }
                    continue;
                }
                Line::Option(option) => absolute(option, dir),
                Line::Local(what) => {
                    debug!("leaving {what} out of the update of {}", path.display());
                    // No index is to be asked for it when another package needs it.
                    if let Some(constraint) = local_constraint(what, dir) {
                        self.constraints.push_str(&constraint);
                        self.constraints.push('\n');
                    }
                    continue;
                }
                Line::Requirement {
                    name,
                    text,
                    specifier,
                    ..
                } => {
                    let mut line = file.text[text.clone()].to_string();
                    if self.project.is_edited(path)
                        && self.raised.contains(name.as_str())
                        && let Some(pin) = file.pin(specifier)
                    {
                        let range = specifier.start - text.start..specifier.end - text.start;
                        let version = match self.fixed.get(name) {
                            Some(version) => format!("=={version}"),
                            None => format!(">={}", pin.version),
                        };
                        line.replace_range(range, &version);
                    }
                    // It can go on after a backslash.
                    line.replace("\\\r\n", " ").replace("\\\n", " ")
                }
            };
            // An option counts wherever it is, and a constraint file takes fewer.
            let to = match is_constraint && !line.starts_with('-') {
                true => &mut self.constraints,
                false => &mut self.requirements,
            };
            to.push_str(&line);
            to.push('\n');
        }
    }
}

/// A constraint that has pip look for `what`, a package that is not from an
/// index, only where it is. pip does not go there unless another package needs
/// it. None when nothing says what the package is called.
fn local_constraint(what: &str, dir: &Path) -> Option<String> {
    if let Some(requirement) = Requirement::parse(what).filter(|parsed| parsed.is_url) {
        // A constraint cannot have extras.
        let url = what.split_once('@')?.1.trim();
        return Some(format!("{} @ {url}", requirement.name));
    }
    let (place, fragment) = what.split_once('#').unwrap_or((what, ""));
    let mut eggs = fragment.split('&');
    let egg = eggs.find_map(|part| part.strip_prefix("egg="));
    let egg = egg.map(|egg| normalize(egg.split('[').next().unwrap_or(egg)));
    if place.contains("://") {
        let mut rest = fragment.split('&').filter(|part| !part.starts_with("egg="));
        let rest = rest.by_ref().filter(|part| !part.is_empty()).join("&");
        let fragment = if rest.is_empty() {
            rest
        } else {
            format!("#{rest}")
        };
        return Some(format!("{} @ {place}{fragment}", egg?));
    }
    // A path can have extras after it.
    let place = dir.join(place.split('[').next().unwrap_or(place).trim());
    let name = egg.or_else(|| {
        let text = std::fs::read_to_string(place.join("pyproject.toml")).ok()?;
        let manifest: toml::Table = text.parse().ok()?;
        Some(normalize(manifest.get("project")?.get("name")?.as_str()?))
    })?;
    let place = dunce::canonicalize(&place).unwrap_or(place);
    let url = url::Url::from_file_path(place).ok()?;
    Some(format!("{name} @ {url}"))
}

/// `option`, from a file in `dir`, as it reads from anywhere.
fn absolute(option: &str, dir: &Path) -> String {
    for name in ["--find-links", "-f"] {
        if let Some(value) = option.strip_prefix(name)
            && let value = value.trim_start_matches([' ', '\t', '=']).trim()
            && !value.contains("://")
            && !value.starts_with("file:")
        {
            return format!("--find-links={}", dir.join(value).display());
        }
    }
    option.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn requirements_files_go_by_their_names() {
        for path in [
            "requirements.txt",
            "requirements-dev.txt",
            "dev-requirements.txt",
            "test.requirements.pip",
            "api/constraints.txt",
            "requirements/base.txt",
        ] {
            assert!(is_requirements(Path::new(path)), "{path}");
        }
        for path in [
            "notes.txt",
            "requirements.in",
            "requirements.md",
            "docs/a.txt",
        ] {
            assert!(!is_requirements(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn a_line_is_read_as_pip_does() {
        let file = File::parse(
            "\u{23} comment\r\n\
             Django[argon2] == 4.2 ; python_version > '3' # why\r\n\
             \r\n\
             requests==2.0 \\\r\n    --hash=sha256:aa \\\r\n    --hash=sha256:bb\r\n\
             -r base.txt\r\n--constraint=c.txt\r\n-cother.txt\r\n\
             --index-url https://example.com/simple#frag\r\n\
             -e .\r\n./local\r\nx @ https://example.com/x.whl\r\n\
             click>=8,<9\r\nlast==1.0"
                .into(),
        );
        let at = |name: &str| {
            let found = file.lines.iter().find_map(|line| match line {
                Line::Requirement {
                    name: found,
                    specifier,
                    has_marker,
                    ..
                } if found == name => Some((&file.text[specifier.clone()], *has_marker)),
                _ => None,
            });
            found.unwrap()
        };
        assert_eq!(at("django"), ("== 4.2", true));
        assert_eq!(at("requests"), ("==2.0", false));
        assert_eq!(at("click"), (">=8,<9", false));
        assert_eq!(at("last"), ("==1.0", false));
        assert_eq!(file.pins().keys().join(" "), "django last requests");
        assert!(file.has_hashes);
        assert!(File::parse("a==1\t--hash=sha256:00\n".into()).has_hashes);
        let others = file.lines.iter();
        let others = others.filter(|line| !matches!(line, Line::Requirement { .. }));
        let include = |file: &str, is_constraint| Line::Include {
            file: file.into(),
            is_constraint,
        };
        assert_eq!(
            others.collect_vec(),
            [
                &include("base.txt", false),
                &include("c.txt", true),
                &include("other.txt", true),
                &Line::Option("--index-url https://example.com/simple#frag".into()),
                &Line::Local(".".into()),
                &Line::Local("./local".into()),
                &Line::Local("x @ https://example.com/x.whl".into()),
            ]
        );
    }

    #[test]
    fn a_file_names_what_wrote_it() {
        let command = |command: &str| Some(Origin::Command(command.into()));
        assert_eq!(
            origin(
                "#\n# This file is autogenerated by pip-compile with Python 3.12\n\
                 # by the following command:\n#\n#    pip-compile requirements.in\n#\na==1\n"
            ),
            command("pip-compile requirements.in")
        );
        assert_eq!(
            origin(
                "# This file was autogenerated by uv via the following command:\n\
                 #    uv pip compile a.in -o a.txt\na==1\n"
            ),
            command("uv pip compile a.in -o a.txt")
        );
        assert_eq!(
            origin("# Generated by our script\na==1\n"),
            Some(Origin::Unknown)
        );
        assert_eq!(origin("# our tools\na==1\n# autogenerated\n"), None);
    }

    #[test]
    fn a_command_runs_where_its_files_are_and_only_with_known_options() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(
            &root,
            &[
                ("requirements/dev.in", ""),
                ("requirements/dev.txt", ""),
                ("outside.in", ""),
            ],
        );
        let path = Path::new("requirements/dev.txt");
        let parse = |command: &str| Compile::parse(command, path, &root);
        let compile = parse(
            "pip-compile --generate-hashes -U --index-url=https://example.com -o requirements/dev.txt requirements/dev.in",
        )
        .unwrap();
        assert_eq!(compile.dir, Path::new(""));
        assert_eq!(compile.tool, Tool::PipCompile);
        assert_eq!(
            compile.options,
            ["--generate-hashes", "--index-url=https://example.com"]
        );
        assert_eq!(compile.inputs, ["requirements/dev.in"]);
        assert_eq!(
            parse("pip-compile dev.in").unwrap().dir,
            Path::new("requirements")
        );
        let uv = parse("uv pip compile --python-version 3.12 dev.in -o dev.txt").unwrap();
        assert_eq!(uv.options, ["--python-version=3.12"]);
        for (command, why) in [
            ("make requirements", "does not run"),
            ("uv export -o requirements/dev.txt", "does not run"),
            ("pip-compile --pip-args=x dev.in", "--pip-args"),
            ("uv pip compile --python ./bin/python dev.in", "--python"),
            ("pip-compile missing.in", "did not find"),
            ("pip-compile ../../outside.in -o dev.txt", "did not find"),
            ("pip-compile -o other.txt dev.in", "did not find"),
            ("pip-compile", "did not find"),
        ] {
            let err = parse(command).unwrap_err().to_string();
            assert!(err.contains(why), "{command}: {err}");
        }
    }

    #[test]
    fn a_local_package_is_not_asked_for_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(
            &root,
            &[
                ("lib/pyproject.toml", "[project]\nname = 'My_Lib'\n"),
                ("old/setup.py", ""),
            ],
        );
        let lib = url::Url::from_file_path(root.join("lib")).unwrap();
        for (what, constraint) in [
            ("./lib[extra]", Some(format!("my-lib @ {lib}"))),
            ("./old", None),
            (
                "Tool[x] @ https://example.com/tool.whl",
                Some("tool @ https://example.com/tool.whl".into()),
            ),
            (
                "git+https://example.com/a.git@main#egg=A_b&subdirectory=c",
                Some("a-b @ git+https://example.com/a.git@main#subdirectory=c".into()),
            ),
        ] {
            assert_eq!(local_constraint(what, &root), constraint, "{what}");
        }
    }

    #[test]
    fn files_that_include_each_other_are_updated_together() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(
            &root,
            &[
                ("requirements/base.txt", "a==1.0\nb>=2\n-f wheels\n-e .\n"),
                (
                    "requirements/dev.txt",
                    "-r base.txt\n-c ../limits.txt\nc==1.0\n",
                ),
                ("limits.txt", "a==1.0\nd==1.0\n"),
                ("other/requirements.txt", "e==1.0\n"),
                ("hashed/requirements.txt", "f==1.0 --hash=sha256:aa\n"),
                ("up/requirements.txt", "-r ../../nowhere.txt\ng==1.0\n"),
            ],
        );
        let project = Project::read(&root, &[]).unwrap();
        assert_eq!(project.names().iter().join(" "), "a c d e");
        assert_eq!(
            project.left.keys().map(|path| path.display()).join(" "),
            "hashed/requirements.txt up/requirements.txt"
        );
        let mut sets = project.sets();
        sets.sort();
        let sets = sets.iter().map(|set| {
            let edited = set.iter().filter(|path| project.is_edited(path));
            edited.map(|path| path.display()).join(" ")
        });
        assert_eq!(
            sets.collect_vec(),
            [
                "limits.txt requirements/base.txt requirements/dev.txt",
                "other/requirements.txt"
            ]
        );
        let mut copy = Copy {
            project: &project,
            root: &root,
            raised: &["a", "c"].into(),
            fixed: &[("c".to_string(), "1.5".to_string())].into(),
            requirements: String::new(),
            constraints: String::new(),
            seen: BTreeSet::new(),
        };
        copy.add(Path::new("requirements/dev.txt"), false);
        let wheels = root.join("requirements").join("wheels");
        assert_eq!(
            copy.requirements,
            format!("a>=1.0\nb>=2\n--find-links={}\nc==1.5\n", wheels.display())
        );
        assert_eq!(copy.constraints, "a>=1.0\nd==1.0\n");
        assert!(project.check(&["e".into()]).is_ok());
        let err = project.check(&["f".into()]).unwrap_err().to_string();
        assert!(err.contains("hashes"), "{err}");
        assert!(project.check(&["b".into()]).is_err());
        // An excluded file is still read for the ones that include it.
        let project = Project::read(&root, &["requirements/base.txt".into()]).unwrap();
        assert_eq!(project.names().iter().join(" "), "a c d e");
        assert!(!project.is_edited(Path::new("requirements/base.txt")));
        // And one that includes another can have the index for that.
        let project = Project::read(&root, &["requirements/dev.txt".into()]).unwrap();
        let sets = project.sets();
        let base = sets
            .iter()
            .find(|set| set.contains(Path::new("requirements/base.txt")));
        assert!(base.unwrap().contains(Path::new("requirements/dev.txt")));
        // Without all of it, pip could ask another index.
        write(
            &root,
            &[("requirements/all.txt", "-r /nowhere.txt\n-r base.txt\n")],
        );
        let project = Project::read(&root, &[]).unwrap();
        let why = &project.left[Path::new("requirements/base.txt")];
        assert!(why.contains("all.txt"), "{why}");
    }
}
