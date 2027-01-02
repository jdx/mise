//! Updates the versions pinned in requirements.txt files.
//!
//! pip finds the newer releases itself, from a copy of the files in which the
//! pins are lower bounds. It applies its own configuration to that, so mise
//! never has to ask an index for a package, or know which one has it. A file that
//! pip-compile or uv wrote is written again by the same command.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use jiff::Timestamp;
use pep508_rs::{MarkerEnvironment, MarkerTree};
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

    fn only_by_name(&self) -> bool {
        true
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
        let mut project = Project::read(root, &opts.exclude_path)?;
        let limits = Limits::new(self.name(), &opts.exclude_package, &Default::default())?;
        let selected: Vec<_> = opts.package.iter().map(|name| normalize(name)).collect();
        project.check(&selected)?;
        let (env, remove) = planning_env().await?;
        let run = Run {
            root,
            selected,
            limits,
            cutoff: cutoff(opts)?,
            without_breaking: opts.without_breaking,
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
        /// The options of pip's for only this one, such as settings for its build.
        options: String,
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

/// The version of each package that pip would install, by name, and what markers
/// are about there.
type Installed = (BTreeMap<String, String>, Option<MarkerEnvironment>);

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

    /// The marker of the requirement at `text`, without line breaks.
    fn marker(&self, text: &Range<usize>) -> String {
        let marker = self.text[text.clone()].split_once(';');
        let marker = marker.map_or("", |(_, marker)| marker);
        marker.replace("\\\n", "").replace("\\\r\n", "")
    }
}

/// Whether `marker` is for `environment`. Not when either is unknown.
fn applies(marker: &str, environment: Option<&MarkerEnvironment>) -> bool {
    let marker = MarkerTree::from_str(marker.trim()).ok();
    marker
        .zip(environment)
        .is_some_and(|(marker, environment)| marker.evaluate(environment, &[]))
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
    let options = [" -", "\t-"].iter().filter_map(|start| line.find(start));
    let options = options.min().unwrap_or(line.len());
    let (requirement, options) = line.split_at(options);
    let has_hash = options.contains("--hash");
    let requirement = requirement.trim_end();
    let start = requirement.len() - requirement.trim_start().len();
    let requirement = requirement.trim_start();
    let parsed = match Requirement::parse(requirement) {
        Some(parsed) if !parsed.is_url => Line::Requirement {
            name: parsed.name,
            text: at + start..at + start + requirement.len(),
            specifier: at + start + parsed.specifier.start..at + start + parsed.specifier.end,
            has_marker: parsed.has_marker,
            options: options.trim().to_string(),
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
#[derive(Debug, Clone, PartialEq)]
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
                    Some(*value.ok_or_else(|| err!("{name} has no value in `{command}`"))?)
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

    /// The files of the project at `root` that decide what it writes.
    fn reads(&self, root: &Path) -> BTreeSet<PathBuf> {
        let named = self.options.iter().filter_map(|option| {
            let (name, value) = option.split_once('=')?;
            matches!(name, "--constraint" | "--override").then_some(value)
        });
        let named = self.inputs.iter().map(String::as_str).chain(named);
        let mut paths = named.map(|file| self.dir.join(file)).collect_vec();
        let mut reads = BTreeSet::new();
        while let Some(path) = paths.pop() {
            let Ok(path) = dunce::canonicalize(root.join(path)) else {
                continue;
            };
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            if !reads.insert(relative.to_owned()) || path.extension().is_some_and(|e| e == "toml") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let dir = path.parent().expect("a file");
            let lines = File::parse(text).lines.into_iter();
            paths.extend(lines.filter_map(|line| match line {
                Line::Include { file, .. } => Some(dir.join(file)),
                _ => None,
            }));
        }
        reads
    }
}

/// What to plan, and what to plan it with.
struct Run<'a> {
    root: &'a Path,
    selected: Vec<String>,
    limits: Limits,
    cutoff: Option<Timestamp>,
    /// See `DepsUpgrade::without_breaking`.
    without_breaking: bool,
    env: BTreeMap<String, String>,
    remove: BTreeSet<String>,
}

impl Run<'_> {
    fn takes(&self, name: &str) -> bool {
        (self.selected.is_empty() || self.selected.iter().any(|selected| selected == name))
            && !self.limits.excludes(name)
    }

    /// The output of `program` in `dir`, which can be relative to the project.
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
            env_remove: Default::default(),
            cwd: None,
            description: String::new(),
            inline: false,
        };
        let args = args.iter().map(String::as_str).collect_vec();
        probe(&cmd, &self.env, &self.remove, &self.root.join(dir), &args)
    }
}

/// Why `program` failed, by what it wrote.
fn failure(program: &str, output: &std::process::Output) -> jdx_err::Report {
    let said = String::from_utf8_lossy(&output.stderr);
    if said.contains("--uploaded-prior-to") && said.contains("no such option") {
        return err!(
            "--minimum-release-age requires pip 26.0 or newer; upgrade it or use --minimum-release-age 0s"
        );
    }
    err!("{program} could not resolve the update: {}", said.trim())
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
    /// The files that the plan changes, by now.
    changed: BTreeSet<PathBuf>,
}

impl Project {
    fn read(root: &Path, exclude_path: &[PathBuf]) -> Result<Self> {
        let edited: BTreeSet<_> = included(root, exclude_path)?.into_iter().collect();
        let mut project = Self {
            files: BTreeMap::new(),
            includes: BTreeMap::new(),
            compiled: BTreeMap::new(),
            left: BTreeMap::new(),
            changed: BTreeSet::new(),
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
        // pip would ask an index for a package that is only somewhere else.
        for set in project.sets() {
            let unnamed = set.iter().find_map(|path| {
                let dir = root.join(path);
                let dir = dir.parent().expect("a file");
                let mut lines = project.files.get(path)?.lines.iter();
                let what = lines.find_map(|line| match line {
                    Line::Local(what) if local_constraint(what, root, dir).is_none() => Some(what),
                    _ => None,
                })?;
                // A URL can have credentials.
                let what = match what.contains("://") {
                    true => "a URL",
                    false => what.as_str(),
                };
                Some(format!("{what} in {}", path.display()))
            });
            let Some(unnamed) = unnamed else {
                continue;
            };
            let why = format!(
                "mise cannot tell which package {unnamed} is, and pip could take another one of that name from an index"
            );
            for path in set
                .iter()
                .filter(|path| project.is_edited(path))
                .collect_vec()
            {
                project.left.insert(path.clone(), why.clone());
            }
        }
        // pip installs nothing for constraints alone.
        let mut alone = project.sets();
        alone.retain(|set| set.iter().all(|path| is_constraints(path)));
        for path in alone.into_iter().flatten() {
            let why = "no requirements file includes it, so pip has nothing to find versions for";
            project.left.entry(path).or_insert(why.into());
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

    /// The packages that the pins mise edits are for in the file at `path` and those it
    /// includes, where `environment` is the one of pip.
    fn pinned(&self, path: &Path, environment: Option<&MarkerEnvironment>) -> BTreeSet<&str> {
        let mut paths = self.reads(path);
        paths.insert(path.to_owned());
        let edited = paths.iter().filter(|path| self.is_edited(path));
        let files = edited.map(|path| &self.files[path]);
        let lines = files.flat_map(|file| file.lines.iter().map(move |line| (file, line)));
        let names = lines.filter_map(|(file, line)| match line {
            Line::Requirement {
                name,
                text,
                specifier,
                has_marker,
                ..
            } => {
                let is_here = !has_marker || applies(&file.marker(text), environment);
                (is_here && file.pin(specifier).is_some()).then_some(name.as_str())
            }
            _ => None,
        });
        names.collect()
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

    fn plan(&mut self, run: &Run) -> Result<Plan> {
        for (path, why) in &self.left {
            let has_pins = |file: &File| !file.pins().is_empty();
            if self.files.get(path).is_none_or(has_pins) {
                info!("not updating {}: {why}", path.display());
            }
        }
        let mut plan = Plan::default();
        // What another file is made from, or installed with, goes first.
        let mut sets = self.sets();
        let compiled = std::mem::take(&mut self.compiled).into_iter();
        let mut compiled = compiled
            .map(|(path, compile)| {
                let reads = compile.reads(run.root);
                (path, compile, reads)
            })
            .collect_vec();
        // Which files come from a command stays known.
        self.compiled = compiled
            .iter()
            .map(|(p, c, _)| (p.clone(), c.clone()))
            .collect();
        let mut inputs = BTreeSet::new();
        while !sets.is_empty() || !compiled.is_empty() {
            let waits = |path: &PathBuf| compiled.iter().any(|(other, ..)| other == path);
            let ready = compiled.iter().position(|(path, _, reads)| {
                let mut reads = reads.iter().filter(|read| *read != path);
                !reads.any(|read| {
                    let is_in = |set: &BTreeSet<PathBuf>| set.contains(read);
                    waits(read) || self.is_edited(read) && sets.iter().any(is_in)
                })
            });
            let set = sets.iter().position(|set| !set.iter().any(waits));
            let count = self.changed.len();
            // Without either, some are made from each other.
            let reads = if ready.is_some() || set.is_none() && !compiled.is_empty() {
                let (path, compile, mut reads) = compiled.remove(ready.unwrap_or_default());
                self.compile(&path, &compile, &reads, run, &mut plan)
                    .wrap_err_with(|| format!("updating {}", path.display()))?;
                reads.extend(settings(run.root, &compile.dir));
                reads
            } else {
                let set = sets.remove(set.unwrap_or_default());
                self.plan_set(&set, run, &mut plan)?;
                set
            };
            if self.changed.len() > count {
                inputs.extend(reads);
            }
        }
        // The versions are only right while these stay as they are.
        for path in inputs.difference(&self.changed) {
            let text = std::fs::read_to_string(run.root.join(path))?;
            plan.edit(run.root, path, text.clone(), text);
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

    fn plan_set(&mut self, set: &BTreeSet<PathBuf>, run: &Run, plan: &mut Plan) -> Result<()> {
        let mut manifests = Manifests::default();
        let mut markers = BTreeMap::new();
        for path in set.iter().filter(|path| self.is_edited(path)) {
            let file = &self.files[path];
            for line in &file.lines {
                let Line::Requirement {
                    name,
                    text,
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
                if *has_marker {
                    markers.insert((run.root.join(path), specifier.start), file.marker(text));
                }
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
        // Another file can still have one to update.
        for name in &run.selected {
            if let Some(why) = manifests.skipped.get(name) {
                info!("leaving {name} as it is: {why}");
            }
        }
        let names = manifests.names();
        let selected = run.selected.iter().filter(|name| names.contains(*name));
        let selected = selected.cloned().collect_vec();
        if selected.is_empty() && !run.selected.is_empty() {
            return Ok(());
        }
        let mut raised = manifests.with_ceiling(&selected, &run.limits)?;
        if raised.is_empty() {
            return Ok(());
        }
        let (versions, environment) = self.resolve_set(set, &mut raised, run)?;
        let raised = raised.into_iter().map(str::to_string).collect_vec();
        // pip can install a package for another one where the marker of its pin
        // leaves it out.
        manifests.found.retain(|found| {
            let marker = markers.get(&(found.path.clone(), found.specifier.start));
            marker.is_none_or(|marker| applies(marker, environment.as_ref()))
        });
        let raised: BTreeSet<_> = raised.iter().map(String::as_str).collect();
        let is_here = |name: &str| {
            versions.contains_key(name) && manifests.found.iter().any(|found| found.name == name)
        };
        for name in raised.iter().filter(|name| !is_here(name)) {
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
                undated: false,
                shown: None,
                release: None,
            }));
        for (path, (before, after)) in bumped.into_files() {
            let path = path.strip_prefix(run.root)?.to_owned();
            self.change(&path, after.clone());
            plan.edit(run.root, &path, before, after);
        }
        Ok(())
    }

    /// The version pip picks for each package that the files in `set` install,
    /// when the pins of `raised` are lower bounds. Each file that no other one
    /// includes is installed by itself, also one that mise does not edit. When two
    /// of them get a different version from a pin they share, both have to do with
    /// the older one. A package for which pip picks a prerelease leaves `raised`, and
    /// the others have to do with its pin.
    fn resolve_set(
        &self,
        set: &BTreeSet<PathBuf>,
        raised: &mut BTreeSet<&str>,
        run: &Run,
    ) -> Result<Installed> {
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
            let mut environment = None;
            for top in &tops {
                let (installed, markers) = self.resolve(top, raised, &fixed, run)?;
                environment = markers;
                // Without a pin of the package, this one can have another version.
                let pinned = self.pinned(top, environment.as_ref());
                for (name, version) in installed {
                    if raised.contains(name.as_str()) && pinned.contains(name.as_str()) {
                        versions.entry(name).or_default().insert(version);
                    }
                }
            }
            let count = raised.len();
            raised.retain(|name| {
                let Some(versions) = versions.get(*name) else {
                    return true;
                };
                let is_release = python::target(versions.iter().map(String::as_str)).is_some();
                if !is_release {
                    let versions = versions.iter().join(" and ");
                    info!("leaving {name} as it is: mise does not raise a pin to {versions}");
                }
                is_release
            });
            if raised.is_empty() {
                return Ok((BTreeMap::new(), environment));
            }
            if raised.len() < count {
                fixed.clear();
                continue;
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
                return Ok((versions.into_iter().filter_map(one).collect(), environment));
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

    /// What pip would install from the file at `top`.
    fn resolve(
        &self,
        top: &Path,
        raised: &BTreeSet<&str>,
        fixed: &BTreeMap<String, String>,
        run: &Run,
    ) -> Result<Installed> {
        #[derive(Deserialize)]
        struct Report {
            install: Vec<Install>,
            #[serde(default)]
            environment: serde_json::Value,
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
        let packages = report.install.into_iter().map(|install| {
            let Metadata { name, version } = install.metadata;
            (normalize(&name), version)
        });
        // Without one that mise can read, every pin with a marker stays.
        let environment = serde_json::from_value(report.environment).ok();
        Ok((packages.collect(), environment))
    }

    /// Has the plan go on from `text` for the file at `path`.
    fn change(&mut self, path: &Path, text: String) {
        self.files.insert(path.to_owned(), File::parse(text));
        self.changed.insert(path.to_owned());
    }

    /// Plans what the command that wrote the file at `path`, from the ones in
    /// `reads`, writes now.
    fn compile(
        &mut self,
        path: &Path,
        compile: &Compile,
        reads: &BTreeSet<PathBuf>,
        run: &Run,
        plan: &mut Plan,
    ) -> Result<()> {
        let file = &self.files[path];
        let old = file.pins();
        let names = old.keys().filter(|name| run.takes(name));
        let names = names.collect_vec();
        let changed = reads.intersection(&self.changed).collect_vec();
        // What this one is made from can need other versions here now.
        if names.is_empty() && changed.is_empty() {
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
        if !names.is_empty() && names.len() == old.len() {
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
        let is_input_changed = !changed.is_empty();
        let mirror = temp.path().join("project");
        let dir = if changed.is_empty() {
            compile.dir.clone()
        } else {
            let texts = changed
                .iter()
                .map(|path| (path.as_path(), &self.files[*path].text));
            // What `..` leads to from a directory depends on where that is.
            let mut dirs: BTreeSet<_> = reads.iter().filter_map(|path| path.parent()).collect();
            dirs.insert(&compile.dir);
            if let Err(err) = mirrored(run.root, &mirror, texts.collect(), dirs) {
                info!(
                    "not updating {}: it is made from {}, which this update changes, and mise could not show it that: {err:#}",
                    path.display(),
                    changed.iter().map(|path| path.display()).join(" and ")
                );
                return Ok(());
            }
            mirror.join(&compile.dir)
        };
        let output = run.output(program, &dir, &args, &env)?;
        // The versions depend on the Python that pip-compile runs on.
        let other_python = |text: &str| {
            let (Some(before), Some(after)) = (written_by(&file.text), written_by(text)) else {
                return false;
            };
            if before != after {
                info!(
                    "not updating {}: it was written with another Python, `{before}` and not `{after}`",
                    path.display()
                );
            }
            before != after
        };
        if !output.status.success() {
            // Another Python can be why, and it says its version in any file.
            if compile.tool == Tool::PipCompile {
                let empty = temp.path().join("empty.in");
                std::fs::write(&empty, "")?;
                let written = temp.path().join("empty.txt");
                let args = [
                    "--quiet".to_string(),
                    format!("--output-file={}", written.display()),
                    empty.to_string_lossy().into_owned(),
                ];
                run.output(program, temp.path(), &args, &[])?;
                if std::fs::read_to_string(&written).is_ok_and(|text| other_python(&text)) {
                    return Ok(());
                }
            }
            return Err(failure(program, &output));
        }
        let text = std::fs::read_to_string(&copy)?;
        if other_python(&text) {
            return Ok(());
        }
        if text.contains(&*temp.path().to_string_lossy()) {
            info!(
                "not updating {}: it has the place of a file that this update changes",
                path.display()
            );
            return Ok(());
        }
        let text = match file.text.contains("\r\n") && !text.contains("\r\n") {
            true => text.replace('\n', "\r\n"),
            false => text,
        };
        let new = File::parse(text);
        let mut changes = vec![];
        let mut others = vec![];
        for (name, versions) in new.pins() {
            let Some(before) = old.get(&name).filter(|before| **before != versions) else {
                continue;
            };
            let to = versions.iter().join(", ");
            if run.limits.excludes(&name) {
                bail!("{}", excluded_moved(&name, &to));
            }
            let breaking = is_breaking(before, &versions);
            if !run.takes(&name) {
                info!(
                    "{}: {name} moves to {to} with the packages that need it",
                    path.display()
                );
                others.extend(breaking.then_some(name));
                continue;
            }
            changes.push(Change {
                path: path.to_owned(),
                name,
                from: format!("=={}", before.iter().join(", ==")),
                to: format!("=={}", versions.iter().join(", ==")),
                breaking,
                deferred: false,
                undated: false,
                shown: None,
                release: None,
            });
        }
        // A breaking update that nobody would see does not go along with others.
        if run.without_breaking && !others.is_empty() && !changes.iter().any(|c| c.breaking) {
            info!(
                "not updating {}: its update has a breaking one of {}",
                path.display(),
                others.join(" and ")
            );
            return Ok(());
        }
        // Another version of the tool can lay the same versions out anew.
        if !changes.is_empty() || is_input_changed && new.pins() != old {
            plan.changes.extend(changes);
            plan.edit(run.root, path, file.text.clone(), new.text.clone());
            self.change(path, new.text);
        }
        Ok(())
    }
}

/// Whether an environment can get a breaking release when the pins of a package go
/// from the versions in `before` to those in `after`. There can be one for each of
/// several environments, and nothing says which became which.
fn is_breaking(before: &[String], after: &[String]) -> bool {
    let target = |version: &String| python::target([version.as_str()]);
    let fits = |old: &String, new: &String| {
        old == new
            || match (target(old), target(new)) {
                (Some(old), Some(new)) => !clauses::is_breaking(&old.text, &new),
                _ => false,
            }
    };
    let kept = before
        .iter()
        .all(|old| after.iter().any(|new| fits(old, new)));
    let known = after
        .iter()
        .all(|new| before.iter().any(|old| fits(old, new)));
    !(kept && known)
}

/// The comment in which pip-compile says which Python it ran on.
fn written_by(text: &str) -> Option<&str> {
    let line = text.lines().find(|line| line.contains("autogenerated by"));
    line.map(|line| line.trim_start_matches(['#', ' ']))
}

/// Makes `mirror` look like the project at `root` where the files in `changed`
/// have those contents. Everything else in it leads to the project, but `dirs` are
/// directories of its own.
fn mirrored(
    root: &Path,
    mirror: &Path,
    changed: BTreeMap<&Path, &String>,
    dirs: BTreeSet<&Path>,
) -> Result<()> {
    // The tools would no longer find these from there.
    for dir in root.ancestors().skip(1) {
        if let Some(path) = settings_in(dir).next() {
            bail!("{} can have settings for it", path.display());
        }
    }
    let changed_dirs = changed.keys().filter_map(|path| path.parent());
    let dirs = dirs.into_iter().chain(changed_dirs);
    let dirs: BTreeSet<_> = dirs.flat_map(|dir| dir.ancestors()).collect();
    for dir in &dirs {
        std::fs::create_dir_all(mirror.join(dir))?;
        for entry in std::fs::read_dir(root.join(dir))? {
            let path = dir.join(entry?.file_name());
            if !dirs.contains(path.as_path()) && !changed.contains_key(path.as_path()) {
                let (from, to) = (root.join(&path), mirror.join(&path));
                // Windows only has links to directories for everyone.
                if cfg!(windows) && from.is_file() {
                    std::fs::copy(from, to)?;
                } else {
                    crate::file::make_symlink(&from, &to)?;
                }
            }
        }
    }
    for (path, text) in changed {
        std::fs::write(mirror.join(path), text)?;
    }
    Ok(())
}

/// The files in the repository with settings for uv or pip-compile when that runs
/// in `dir`, which is relative to `root`. The ones in the project are too.
fn settings(root: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut above = root.ancestors();
    let repo = above.find(|dir| dir.join(".git").exists()).unwrap_or(root);
    let dir = root.join(dir);
    let dirs = dir.ancestors().take_while(|dir| dir.starts_with(repo));
    dirs.flat_map(settings_in)
        .map(|path| path.strip_prefix(root).map_or(path.clone(), Path::to_owned))
        .collect()
}

fn settings_in(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let names = ["uv.toml", ".pip-tools.toml", "pyproject.toml"];
    let paths = names.map(|name| dir.join(name)).into_iter();
    paths.filter(|path| {
        path.is_file() && (!path.ends_with("pyproject.toml") || has_tool_settings(path))
    })
}

/// Whether the `pyproject.toml` at `path` has settings for uv or pip-compile, or
/// cannot be read.
fn has_tool_settings(path: &Path) -> bool {
    let text = std::fs::read_to_string(path).ok();
    let table = text.and_then(|text| text.parse::<toml::Table>().ok());
    table.is_none_or(|table| {
        let tool = table.get("tool");
        let has = |name: &str| tool.is_some_and(|tool| tool.get(name).is_some());
        has("uv") || has("pip-tools")
    })
}

/// Whether the file at `path` only says which versions others may have.
fn is_constraints(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.to_ascii_lowercase().contains("constraints"))
}

fn is_missing(err: &jdx_err::Report) -> bool {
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
                        // As in pip, only the option says what the file is for.
                        self.add(include, *as_constraint);
                    }
                    continue;
                }
                Line::Option(option) => absolute(option, self.root, dir),
                Line::Local(what) => {
                    debug!("leaving {what} out of the update of {}", path.display());
                    // No index is to be asked for it when another package needs it.
                    if let Some(constraint) = local_constraint(what, self.root, dir) {
                        self.constraints.push_str(&constraint);
                        self.constraints.push('\n');
                    }
                    continue;
                }
                Line::Requirement {
                    name,
                    text,
                    specifier,
                    options,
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
                    let line = line.replace("\\\r\n", " ").replace("\\\n", " ");
                    // The build can go by them when it says what the package needs.
                    format!("{line} {options}").trim_end().to_string()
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
///
/// pip takes a path from where it runs, which is `root` here, and not from the
/// file, which is in `dir`. A path that is only there is for running pip there.
fn local_constraint(what: &str, root: &Path, dir: &Path) -> Option<String> {
    if let Some(requirement) = Requirement::parse(what).filter(|parsed| parsed.is_url) {
        // A constraint cannot have extras.
        let url = what.split_once('@')?.1.trim();
        return Some(format!("{} @ {url}", requirement.name));
    }
    let (place, fragment) = what.split_once('#').unwrap_or((what, ""));
    let mut eggs = fragment.split('&');
    let egg = eggs.find_map(|part| part.strip_prefix("egg="));
    let egg = egg.map(|egg| normalize(egg.split('[').next().unwrap_or(egg)));
    let wheel = |file: &str| {
        let name = file.strip_suffix(".whl")?;
        Some(normalize(name.split('-').next()?))
    };
    if place.contains("://") {
        let mut rest = fragment.split('&').filter(|part| !part.starts_with("egg="));
        let rest = rest.by_ref().filter(|part| !part.is_empty()).join("&");
        let fragment = if rest.is_empty() {
            rest
        } else {
            format!("#{rest}")
        };
        let name = egg.or_else(|| wheel(place.rsplit('/').next()?))?;
        return Some(format!("{name} @ {place}{fragment}"));
    }
    // A path can have extras after it.
    let path = place.split('[').next().unwrap_or(place).trim();
    let mut places = [root, dir].into_iter().map(|dir| dir.join(path));
    let place = places.find(|place| place.exists())?;
    let name = egg
        .or_else(|| wheel(place.file_name()?.to_str()?))
        .or_else(|| local_name(&place))?;
    let place = dunce::canonicalize(&place).unwrap_or(place);
    let url = url::Url::from_file_path(place).ok()?;
    Some(format!("{name} @ {url}"))
}

/// The name of the package at `place`, a directory or an sdist, where its files say
/// it without running any.
fn local_name(place: &Path) -> Option<String> {
    static SETUP_CFG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\[metadata\][^\[]*?^name\s*=[ \t]*([\w.-]+)[ \t]*\r?$").unwrap()
    });
    static SETUP_PY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^(?:setuptools\.)?setup\(\s*name\s*=\s*["']([\w.-]+)["']\s*[,)]"#)
            .unwrap()
    });
    let file = place.file_name()?.to_str()?;
    if let Some((name, _)) = file
        .strip_suffix(".tar.gz")
        .and_then(|f| f.rsplit_once('-'))
    {
        return Some(normalize(name));
    }
    let read = |name: &str| std::fs::read_to_string(place.join(name)).ok();
    let manifest = read("pyproject.toml").and_then(|text| text.parse::<toml::Table>().ok());
    let manifest = manifest.unwrap_or_default();
    let poetry = manifest.get("tool").and_then(|tool| tool.get("poetry"));
    let tables = [manifest.get("project"), poetry].into_iter().flatten();
    let mut names = tables.filter_map(|table| table.get("name")?.as_str().map(str::to_string));
    let find = |file: &str, regex: &Regex| Some(regex.captures(&read(file)?)?[1].to_string());
    let name = names
        .next()
        .or_else(|| find("setup.cfg", &SETUP_CFG))
        .or_else(|| find("setup.py", &SETUP_PY))?;
    Some(normalize(&name))
}

/// `option`, from a file in `dir`, as it reads from anywhere. pip takes a path that
/// is not there from where it runs, which is `root`.
fn absolute(option: &str, root: &Path, dir: &Path) -> String {
    for name in ["--find-links", "-f"] {
        if let Some(value) = option.strip_prefix(name)
            && let value = value.trim_start_matches([' ', '\t', '=']).trim()
            && !value.contains("://")
            && !value.starts_with("file:")
        {
            let near = dir.join(value);
            let place = if near.exists() {
                near
            } else {
                root.join(value)
            };
            return format!("--find-links={}", place.display());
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
        let settings = "a==1 ; python_version > '3' -C x=y \\\n  --config-settings=\"z=1\" # why\n";
        let settings = File::parse(settings.into());
        let [Line::Requirement { options, .. }] = &settings.lines[..] else {
            panic!("{settings:?}");
        };
        let words = options.split_whitespace().join(" ");
        assert_eq!(words, "-C x=y --config-settings=\"z=1\"");
        assert_eq!(settings.pins()["a"], ["1"]);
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
    fn a_breaking_release_for_one_environment_counts() {
        for (before, after, breaking) in [
            (&["1.26.0"][..], &["1.26.4"][..], false),
            (&["1.26.0"], &["2.0.0"], true),
            (&["1.26.0", "2.1"], &["1.26.4", "2.2"], false),
            (&["1.26.0", "2.1"], &["1.26.0", "3.0"], true),
            // The only one left is new to an environment, or a new one has its own.
            (&["1.26.0", "2.1"], &["2.1"], true),
            (&["2.1"], &["1.26.0", "2.1"], true),
            (&["1.0rc1", "2.1"], &["1.0rc1", "2.2"], false),
            (&["1.0rc1"], &["1.0"], true),
        ] {
            let owned = |versions: &[&str]| versions.iter().map(|v| v.to_string()).collect_vec();
            let found = is_breaking(&owned(before), &owned(after));
            assert_eq!(found, breaking, "{before:?} {after:?}");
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
                ("old/setup.py", "setup(name=NAME)"),
                ("script/setup.py", "setup(\n    name='A.b',\n)"),
                ("cfg/setup.cfg", "[metadata]\nversion = 1\nname = c_d\n"),
                ("poetry/pyproject.toml", "[tool.poetry]\nname = 'e'\n"),
                ("x_y-1.0-py3-none-any.whl", ""),
                ("x_y-1.0.tar.gz", ""),
                ("sub/lib/pyproject.toml", "[project]\nname = 'unrelated'\n"),
                ("sub/old/pyproject.toml", "[project]\nname = 'old'\n"),
                ("sub/other/pyproject.toml", "[project]\nname = 'other'\n"),
            ],
        );
        let url = |path: &str| url::Url::from_file_path(root.join(path)).unwrap();
        let lib = url("lib");
        for (what, constraint) in [
            ("./lib[extra]", Some(format!("my-lib @ {lib}"))),
            ("./old", None),
            // Only next to the file.
            ("./other", Some(format!("other @ {}", url("sub/other")))),
            #[cfg(windows)]
            (
                r".\x_y-1.0-py3-none-any.whl",
                Some(format!("x-y @ {}", url("x_y-1.0-py3-none-any.whl"))),
            ),
            ("./script", Some(format!("a-b @ {}", url("script")))),
            ("./cfg", Some(format!("c-d @ {}", url("cfg")))),
            ("./poetry", Some(format!("e @ {}", url("poetry")))),
            (
                "./x_y-1.0-py3-none-any.whl",
                Some(format!("x-y @ {}", url("x_y-1.0-py3-none-any.whl"))),
            ),
            (
                "./x_y-1.0.tar.gz",
                Some(format!("x-y @ {}", url("x_y-1.0.tar.gz"))),
            ),
            ("git+https://example.com/a.git", None),
            ("./gone-1.0-py3-none-any.whl", None),
            (
                "Tool[x] @ https://example.com/tool.whl",
                Some("tool @ https://example.com/tool.whl".into()),
            ),
            (
                "git+https://example.com/a.git@main#egg=A_b&subdirectory=c",
                Some("a-b @ git+https://example.com/a.git@main#subdirectory=c".into()),
            ),
        ] {
            let sub = root.join("sub");
            assert_eq!(local_constraint(what, &root, &sub), constraint, "{what}");
        }
    }

    #[test]
    fn files_with_a_local_package_without_a_name_stay() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(
            &root,
            &[
                ("old/setup.py", "setup(name=NAME)"),
                ("requirements.txt", "-r base-requirements.txt\na==1\n"),
                ("base-requirements.txt", "-e ./old\nb==1\n"),
                (
                    "url-requirements.txt",
                    "git+https://user:secret@example.com/a.git\nc==1\n",
                ),
                ("other-requirements.txt", "d==1\n"),
            ],
        );
        let project = Project::read(&root, &[]).unwrap();
        assert_eq!(project.names(), ["d".to_string()].into());
        let why = |path: &str| &project.left[Path::new(path)];
        for path in ["requirements.txt", "base-requirements.txt"] {
            assert!(why(path).contains("old in base-requirements.txt"));
        }
        assert!(!why("url-requirements.txt").contains("secret"));
    }

    #[test]
    fn settings_of_the_tools_are_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dunce::canonicalize(dir.path()).unwrap().join("repo");
        write(
            &repo,
            &[
                ("../uv.toml", ""),
                (".git/HEAD", ""),
                ("uv.toml", ""),
                ("app/pyproject.toml", "[tool.black]\n"),
                ("app/sub/pyproject.toml", "[tool.uv]\n"),
                ("app/other/uv.toml", ""),
            ],
        );
        let found = settings(&repo.join("app"), Path::new("sub"));
        assert_eq!(
            found,
            [PathBuf::from("sub/pyproject.toml"), repo.join("uv.toml")]
        );
    }

    #[test]
    fn a_constraints_file_can_include_requirements() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(
            &root,
            &[
                ("requirements.txt", "-c constraints.txt\n"),
                ("constraints.txt", "a==1\n-r base-requirements.txt\n"),
                ("base-requirements.txt", "b==1\n"),
            ],
        );
        let project = Project::read(&root, &[]).unwrap();
        let mut copy = Copy {
            project: &project,
            root: &root,
            raised: &BTreeSet::new(),
            fixed: &BTreeMap::new(),
            requirements: String::new(),
            constraints: String::new(),
            seen: BTreeSet::new(),
        };
        copy.add(Path::new("requirements.txt"), false);
        assert_eq!(
            (copy.requirements.as_str(), copy.constraints.as_str()),
            ("b==1\n", "a==1\n")
        );
    }

    #[test]
    fn files_that_include_each_other_are_updated_together() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(
            &root,
            &[
                ("pyproject.toml", "[project]\nname = 'app'\n"),
                ("requirements/wheels/a.whl", ""),
                (
                    "requirements/base.txt",
                    "a==1.0 --config-settings=x=y\nb>=2\n-f wheels\n-e .\n",
                ),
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
        let shown = |path: &PathBuf| path.to_string_lossy().replace('\\', "/");
        assert_eq!(project.names().iter().join(" "), "a c d e");
        assert_eq!(
            project.left.keys().map(shown).join(" "),
            "hashed/requirements.txt up/requirements.txt"
        );
        let mut sets = project.sets();
        sets.sort();
        let sets = sets.iter().map(|set| {
            let edited = set.iter().filter(|path| project.is_edited(path));
            edited.map(shown).join(" ")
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
            format!(
                "a>=1.0 --config-settings=x=y\nb>=2\n--find-links={}\nc==1.5\n",
                wheels.display()
            )
        );
        let dir = root.join("requirements");
        let links = |place: PathBuf| format!("--find-links={}", place.display());
        assert_eq!(absolute("-f gone", &root, &dir), links(root.join("gone")));
        let app = url::Url::from_file_path(&root).unwrap();
        assert_eq!(copy.constraints, format!("app @ {app}\na>=1.0\nd==1.0\n"));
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
