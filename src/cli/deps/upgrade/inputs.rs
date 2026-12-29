//! Local inputs a package manager can read while updating a project lockfile.
//! A Cargo workspace and its members may be siblings inside the same repository.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use jdx_err::{Result, WrapErr, bail};
use regex::{Captures, Regex};
use toml::Value;

use super::{ProjectLock, submodules};

impl ProjectLock {
    pub(in crate::cli) fn manifests(&self, repo: &Path) -> Result<Vec<PathBuf>> {
        let root = dunce::canonicalize(self.manifest.parent().expect("absolute manifest path"))?;
        let root = root.as_path();
        let mut files = vec![self.manifest.clone()];
        match self.provider {
            // The module file is a writable output, tracked alongside go.sum.
            "go" => {
                let module = std::fs::read_to_string(&self.manifest)?;
                let mut inputs = Vec::new();
                for dir in crate::task::workspace::go::local_replacements(&module)? {
                    let dir = root.join(dir);
                    check_input_path(&dir, repo)?;
                    // A self-replacement already participates as an output.
                    if dunce::canonicalize(&dir)
                        .wrap_err_with(|| format!("checking Go replacement {}", dir.display()))?
                        != root
                    {
                        inputs.push(dir.join("go.mod"));
                    }
                }
                return Ok(inputs);
            }
            "bundler" => {
                local_manifests(&mut files, repo, |path, files| gemfiles(path, files, repo))?;
                for entry in std::fs::read_dir(root)? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|e| e == "gemspec") {
                        files.push(path);
                    }
                }
                for path in gem_paths(&std::fs::read_to_string(&self.lockfile)?)? {
                    gemspecs(&root.join(path), repo, &mut files)?;
                }
                let config = root.join(".bundle/config");
                if config.is_file() {
                    check_input_path(&config, repo)?;
                    files.push(config);
                }
            }
            "cargo" => {
                for dir in root.ancestors().take_while(|d| d.starts_with(repo)) {
                    if let Some(path) = cargo_config(&dir.join(".cargo")) {
                        files.push(path);
                    }
                }
                local_manifests(&mut files, repo, |path, files| {
                    cargo_paths(path, root, repo, files)
                })?;
            }
            "uv" => {
                files.extend(crate::task::workspace::uv::try_member_manifests(root)?);
                // uv stops at the first uv.toml or [tool.uv] table.
                for dir in root.ancestors() {
                    let config = dir.join("uv.toml");
                    if config.is_file() {
                        files.push(config);
                        break;
                    }
                    let project = dir.join("pyproject.toml");
                    if project.is_file()
                        && read(&project)?
                            .get("tool")
                            .and_then(|v| v.get("uv"))
                            .is_some()
                    {
                        files.push(project);
                        break;
                    }
                }
                local_manifests(&mut files, repo, uv_paths)?;
            }
            "poetry" => {
                let config = root.join("poetry.toml");
                if config.is_file() {
                    files.push(config);
                }
                local_manifests(&mut files, repo, poetry_paths)?;
            }
            "npm" => {
                // A per-project lockfile can still use the workspace's
                // catalogs and resolve sibling packages through workspace:.
                if let Some(workspace) = root
                    .ancestors()
                    .find(|dir| aube::embed::is_workspace_project_root(dir))
                {
                    let members = super::aube_members(workspace)?;
                    if workspace == root || members.contains(&root.canonicalize()?) {
                        for name in [
                            "package.json",
                            "aube-workspace.yaml",
                            "pnpm-workspace.yaml",
                            ".config/aube/config.toml",
                        ] {
                            let path = workspace.join(name);
                            if path.is_file() {
                                files.push(path);
                            }
                        }
                        files.extend(members.into_iter().map(|dir| dir.join("package.json")));
                    }
                }
                local_manifests(&mut files, repo, node_paths)?;
            }
            _ => unreachable!("only built-in package managers are discovered"),
        }
        Ok(files)
    }

    /// Fails when git does not have a file that updating this project reads. A
    /// bump runs the package manager before the pull request looks at that, and
    /// Bundler runs the Gemfiles.
    pub(super) fn check_committed(&self) -> Result<()> {
        let dir = self.manifest.parent().expect("absolute manifest path");
        let run = |dir: &Path, args: &[&str], paths: &[&Path]| {
            let mut cmd = submodules::git(dir);
            cmd.args(args).args(paths);
            let output = submodules::output(&mut cmd)?;
            submodules::text(&mut cmd, output)
        };
        let repo = run(dir, &["rev-parse", "--show-toplevel"], &[])?;
        let repo = dunce::canonicalize(repo)?;
        let mut files = BTreeSet::new();
        let mut inputs = self.manifests(&repo)?;
        match self.provider {
            "bundler" => {
                let project = dunce::canonicalize(dir)?;
                let is_ruby = |path: &&PathBuf| !path.ends_with(".bundle/config");
                let named = inputs.iter().filter(is_ruby);
                let named = named.map(|path| {
                    let dir = dunce::canonicalize(path.parent().expect("absolute Gemfile path"))?;
                    ruby_files(&dir.join(path.file_name().expect("a file")), &project)
                });
                let named = named.collect::<Result<Vec<_>>>()?.concat();
                for path in &named {
                    check_input_path(path, &repo)?;
                }
                inputs.extend(named);
            }
            "uv" => {
                let names = [".python-version", ".python-versions"].iter();
                let project = dunce::canonicalize(dir)?;
                let paths = names.map(|name| project.join(name));
                for path in paths.filter(|path| path.is_file()) {
                    check_input_path(&path, &repo)?;
                    inputs.push(path);
                }
            }
            _ => {}
        }
        // The bump starts from what it has.
        if self.lockfile.exists() {
            inputs.push(self.lockfile.clone());
        }
        for file in inputs {
            // A checkout needs the links on the way, too.
            links(&file, &repo, &mut files)?;
            let real = dunce::canonicalize(&file)
                .wrap_err_with(|| format!("reading {}", file.display()))?;
            let path = real.strip_prefix(&repo);
            let path =
                path.wrap_err_with(|| format!("{} is outside the repository", file.display()))?;
            files.insert(path.to_owned());
        }
        for file in &files {
            let args = [
                "--literal-pathspecs",
                "ls-files",
                "--recurse-submodules",
                "--",
            ];
            // One that is only staged is not in a commit yet.
            let staged = [
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--name-only",
                "--diff-filter=A",
                "HEAD",
                "--",
            ];
            // Nor is one that `git add -N` only announced.
            let announced = [
                "--literal-pathspecs",
                "diff",
                "--name-only",
                "--diff-filter=A",
                "--",
            ];
            if run(&repo, &args, &[file])?.is_empty()
                || !run(&repo, &staged, &[file])?.is_empty()
                || !run(&repo, &announced, &[file])?.is_empty()
            {
                bail!(
                    "commit {} before updating {} in a pull request",
                    file.display(),
                    self.lockfile.display()
                );
            }
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<toml::Table> {
    // Never echo the contents of a config file, which can include credentials.
    std::fs::read_to_string(path)
        .wrap_err_with(|| format!("reading {}", path.display()))?
        .parse()
        .map_err(|_| jdx_err::err!("failed to parse {}", path.display()))
}

/// Adds the symlinks in `repo` that `path` leads through, from its root.
fn links(path: &Path, repo: &Path, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    for part in path.ancestors() {
        let (Some(name), Some(dir)) = (part.file_name(), part.parent()) else {
            continue;
        };
        if !part.is_symlink() {
            continue;
        }
        let dir = dunce::canonicalize(dir)?;
        let link = dir.join(name);
        // One outside, such as the way to the repository, is not the project's.
        if let Ok(relative) = link.strip_prefix(repo)
            && found.insert(relative.to_owned())
        {
            links(&dir.join(std::fs::read_link(&link)?), repo, found)?;
        }
    }
    Ok(())
}

// Git must be able to recreate the name the resolver actually opens.
// Checking only the canonical target would silently omit a parent symlink.
fn check_input_path(path: &Path, repo: &Path) -> Result<()> {
    path.strip_prefix(repo)?;
    for part in path.ancestors().take_while(|p| *p != repo) {
        if part.is_symlink() {
            bail!("symlink in dependency input: {}", part.display());
        }
    }
    Ok(())
}

// Strings without Ruby in them, and comments.
static INERT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"'((?:[^'\\]|\\.)*)'|"((?:[^"\\#]|\\.|#[^{"])*)"|#.*$"#).unwrap()
});
// What can start a literal that only Ruby can tell from code. A quote in that,
// or Ruby in a string, makes it unclear what else on the line is a string.
static UNCLEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["'`/%?]"#).unwrap());

// Literals that end on their line, and comments.
static CLOSED: LazyLock<Regex> = LazyLock::new(|| {
    // Any punctuation can be around one with a percent sign.
    let same = r##"!"#$%&'*+,-./:;?@^_`|~"##.chars().map(|mark| {
        let mark = format!(r"\x{:02x}", mark as u32);
        format!("|%[a-zA-Z]?{mark}[^{mark}]*{mark}")
    });
    // Without a letter, that is an assignment.
    let same: String = same.chain(["|%[a-zA-Z]=[^=]*=".to_string()]).collect();
    let brackets = concat!(
        r#"'(?:[^'\\]|\\.)*'|"(?:#\{[^{}]*\}|[^"\\]|\\.)*"|`(?:[^`\\]|\\.)*`"#,
        r"|%[a-zA-Z]?(?:\[[^\[\]]*\]|\([^()]*\)|\{[^{}]*\}|<[^<>]*>)",
    );
    let others = r"|/[^\s/\\](?:[^/\\]|\\.)*/|#.*$";
    Regex::new(&format!("{brackets}{same}{others}")).unwrap()
});
static HEREDOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<<[~-]?['\w]").unwrap());
// What starts a literal, where those that end on the line are gone.
static OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"["'`]|%(?:[a-zA-Z]=|[a-zA-Z]?[^\w\s=])|(?:^|[\s(,=~])/(?:\S|$)"#).unwrap()
});

// The lines of a Ruby file, each with where it starts, without its block comments and
// what follows the code.
// After a literal that goes on over several lines, these can be part of it, and then
// all lines count.
pub(super) fn ruby_lines(text: &str) -> Vec<(usize, &str)> {
    let mut lines = vec![];
    let (mut in_comment, mut in_string) = (false, false);
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let at = start;
        start += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        if in_comment {
            in_comment = !line.starts_with("=end");
            continue;
        }
        if !in_string && line == "__END__" {
            break;
        }
        if !in_string && line.starts_with("=begin") {
            in_comment = true;
            continue;
        }
        let code = CLOSED.replace_all(line, "''");
        in_string |= HEREDOC.is_match(&code) || OPEN.is_match(&code.replace("''", ""));
        lines.push((at, line));
    }
    lines
}

// Follow literal includes without evaluating project Ruby during discovery.
fn gemfiles(path: &Path, files: &mut Vec<PathBuf>, repo: &Path) -> Result<()> {
    static INCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^eval_gemfile\s*\(?\s*(?:'([^'\\]+)'|"([^"\\#]+)")\s*\)?\s*(?:#.*)?$"#)
            .unwrap()
    });
    for line in ruby_lines(&std::fs::read_to_string(path)?)
        .into_iter()
        .map(|(_, line)| line.trim())
    {
        if !line
            .strip_prefix("eval_gemfile")
            .is_some_and(|rest| rest.starts_with('(') || rest.starts_with(char::is_whitespace))
        {
            continue;
        }
        let name = INCLUDE
            .captures(line)
            .and_then(|c| c.get(1).or_else(|| c.get(2)))
            .map(|m| m.as_str())
            .filter(|name| Path::new(name).is_relative())
            .ok_or_else(|| {
                jdx_err::err!(
                    "expected eval_gemfile with a literal relative path in {}",
                    path.display()
                )
            })?;
        let included = path.parent().expect("absolute Gemfile path").join(name);
        check_input_path(&included, repo)?;
        files.push(included);
    }
    Ok(())
}

// The files with a Ruby version that a Gemfile names. Bundler has them next to it,
// and before 2.5 next to the project's own, in `root`. Which release runs is not
// known here, so both count. Fails for a name that has to be computed, and for an
// include that `gemfiles` does not see.
fn ruby_files(path: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    static INCLUDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\beval_gemfile\b").unwrap());
    static MAYBE_RUBY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bruby[\s({].*(?:\bfile\b|[,\\]\s*$)").unwrap());
    // The arguments can go on over several lines. Strings are numbers here.
    static RUBY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)(?:^|[^\w:.@$])ruby[\s({*\\]+(?:[^;\n,]*,[\s{*\\]*)*(?:file:|:file\s*=>)\s*(?:<(\d+)>[ \t]*(?:[,;)}]|$|if\b|unless\b|end\b))?",
        )
        .unwrap()
    });
    // Arguments that are computed can have a file in them.
    static COMPUTED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)(?:^|[^\w:.@$])ruby(?:[ \t]*\([\s\\]*|[ \t]+)(?:[^;\n,]*,[\s\\]*)*[\s({*\\]*\*\s*[\w(@$:]").unwrap()
    });
    let mut strings = vec![];
    let mut code = String::new();
    for (_, line) in ruby_lines(&std::fs::read_to_string(path)?) {
        let read = INERT.replace_all(line, |found: &Captures| {
            let Some(string) = found.get(1).or_else(|| found.get(2)) else {
                return String::new();
            };
            strings.push(string.as_str().to_string());
            format!("<{}>", strings.len() - 1)
        });
        let unclear = UNCLEAR.is_match(&read);
        let mut includes = INCLUDE.find_iter(if unclear { line.trim() } else { read.trim() });
        if includes.any(|found| found.start() > 0) {
            bail!(
                "expected eval_gemfile at the start of a line in {}",
                path.display()
            );
        }
        if unclear && MAYBE_RUBY.is_match(line) {
            bail!(
                "could not tell which file ruby reads from this line in {}: {}",
                path.display(),
                line.trim()
            );
        }
        code.push_str(&read);
        code.push('\n');
    }
    if COMPUTED.is_match(&code) {
        bail!(
            "expected ruby without computed arguments in {}",
            path.display()
        );
    }
    let mut files = vec![];
    for found in RUBY.captures_iter(&code) {
        let name = found
            .get(1)
            .and_then(|at| at.as_str().parse::<usize>().ok());
        let name = name.and_then(|at| strings.get(at));
        let Some(name) = name.filter(|name| !name.contains('\\')) else {
            bail!(
                "expected ruby with the literal name of a file in {}",
                path.display()
            );
        };
        let paths = path.parent().into_iter().chain([root]);
        let paths = paths.map(|dir| dir.join(name));
        files.extend(paths.filter(|path| path.is_file()));
    }
    Ok(files)
}

// Bundler records local sources in PATH sections. The Gemfile is Ruby,
// so check the actual resolver input and output instead of parsing Ruby.
pub(super) fn gem_paths(lock: &str) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    let mut local = false;
    for line in lock.lines() {
        if !line.starts_with(' ') {
            local = line == "PATH";
        } else if local {
            if let Some(path) = line.strip_prefix("  remote: ") {
                let path = Path::new(path);
                if path.is_absolute() || path.as_os_str().is_empty() {
                    bail!(
                        "expected a relative path to a local gem: {}",
                        path.display()
                    );
                }
                paths.insert(path.to_owned());
            } else if line.starts_with("  glob:") {
                bail!("custom gemspec globs are not supported in upgrade pull requests");
            }
        }
    }
    Ok(paths)
}

fn gemspecs(dir: &Path, repo: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    check_input_path(dir, repo)?;
    let root =
        dunce::canonicalize(dir).wrap_err_with(|| format!("local gem at {}", dir.display()))?;
    if !root.starts_with(repo) {
        bail!(
            "expected a local gem directory inside the repository: {}",
            dir.display()
        );
    }
    let before = files.len();
    // Bundler's default glob includes the source and its immediate children.
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "gemspec") {
            files.push(path);
        } else if path.is_dir() {
            check_input_path(&path, repo)?;
            for child in std::fs::read_dir(path)? {
                let path = child?.path();
                if path.extension().is_some_and(|e| e == "gemspec") {
                    files.push(path);
                }
            }
        }
    }
    if files.len() == before {
        bail!("no gemspec found for local gem at {}", dir.display());
    }
    Ok(())
}

fn cargo_config(dir: &Path) -> Option<PathBuf> {
    ["config", "config.toml"]
        .map(|name| dir.join(name))
        .into_iter()
        .find(|file| file.is_file())
}

/// Cargo also reads ancestor configs and CARGO_HOME, which may itself be inside the checkout.
/// Reject local resolution overrides that would not accompany the commit.
pub(super) fn check_cargo_config(
    root: &Path,
    repo: &Path,
    tracked: &BTreeSet<PathBuf>,
    home: &Path,
) -> Result<()> {
    let dirs = root
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain([home.to_owned()]);
    for path in dirs.filter_map(|dir| cargo_config(&dir)) {
        if dunce::canonicalize(&path)?
            .strip_prefix(repo)
            .is_ok_and(|file| tracked.contains(file))
        {
            continue;
        }
        let config = read(&path)?;
        if ["patch", "paths", "source", "include"]
            .iter()
            .any(|key| config.contains_key(*key))
        {
            bail!(
                "Cargo resolution override outside the tracked project inputs: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn local_manifests(
    files: &mut Vec<PathBuf>,
    repo: &Path,
    visit: impl Fn(&Path, &mut Vec<PathBuf>) -> Result<()>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut index = 0;
    while index < files.len() {
        let path = &files[index];
        index += 1;
        let resolved =
            dunce::canonicalize(path).wrap_err_with(|| format!("checking {}", path.display()))?;
        if path.is_symlink() || !resolved.starts_with(repo) {
            bail!(
                "expected a regular project file inside the repository: {}",
                path.display()
            );
        }
        if !seen.insert(resolved.clone()) {
            continue;
        }
        visit(&resolved, files)?;
    }
    Ok(())
}

fn values(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value
        .and_then(Value::as_table)
        .into_iter()
        .flat_map(|table| table.values())
}

fn inherits_workspace(table: &toml::Table) -> bool {
    table.get("workspace").and_then(Value::as_bool) == Some(true)
        || table
            .values()
            .filter_map(Value::as_table)
            .any(inherits_workspace)
}

fn cargo_paths(path: &Path, root: &Path, repo: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let dir = path.parent().expect("absolute path");
    let doc = read(path)?;
    let base = if path.ends_with("Cargo.toml") {
        if let Some(workspace) = doc
            .get("package")
            .and_then(|package| package.get("workspace"))
            .and_then(Value::as_str)
        {
            files.push(dir.join(workspace).join("Cargo.toml"));
        } else if !doc.contains_key("workspace") && inherits_workspace(&doc) {
            // Cargo can resolve workspace = true for a path dependency
            // even when the parent does not list it as a member. Without
            // inheritance, an unrelated ancestor need not be tracked.
            for ancestor in dir.ancestors().skip(1).take_while(|p| p.starts_with(repo)) {
                let parent = ancestor.join("Cargo.toml");
                if parent.is_file() && read(&parent)?.contains_key("workspace") {
                    files.push(parent);
                    break;
                }
            }
        }
        dir
    } else {
        // A tracked configuration does not imply that the contents of a
        // local registry or vendored source would be present in the PR.
        if values(doc.get("source")).any(|source| {
            source.get("directory").is_some() || source.get("local-registry").is_some()
        }) {
            bail!("unsupported local Cargo source in {}", path.display());
        }
        for entry in doc
            .get("include")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = entry
                .as_str()
                .or_else(|| entry.get("path").and_then(Value::as_str))
                .ok_or_else(|| jdx_err::err!("invalid Cargo include in {}", path.display()))?;
            let included = dir.join(name);
            if included.exists() || entry.get("optional").and_then(Value::as_bool) != Some(true) {
                files.push(included);
            }
        }
        // Cargo resolves paths relative to the parent of the config's
        // directory, even for an included file outside .cargo.
        let base = dir.parent().unwrap_or(dir);
        for entry in doc
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            files.push(base.join(entry).join("Cargo.toml"));
        }
        base
    };
    let workspace = doc.get("workspace").and_then(Value::as_table);
    // Only the workspace being upgraded contributes its full member list.
    // A path dependency in another workspace does not pull in its siblings.
    if let Some(ws) = workspace.filter(|_| dir == root) {
        let patterns = |key: &str| {
            ws.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        };
        // Cargo treats excludes as literal directory prefixes. Explicit
        // members take precedence over excludes applied to glob expansions.
        let excludes = patterns("exclude").map(Path::new).collect::<Vec<_>>();
        for requested in patterns("members") {
            let pattern = format!(
                "{}/{}",
                glob::Pattern::escape(&dir.to_string_lossy()),
                requested
            );
            for member in glob::glob_with(
                &pattern,
                glob::MatchOptions {
                    require_literal_separator: true,
                    ..Default::default()
                },
            )? {
                let member = member?;
                let relative = member.strip_prefix(dir)?;
                if (relative == Path::new(requested)
                    || !excludes.iter().any(|p| relative.starts_with(p)))
                    && member.join("Cargo.toml").is_file()
                {
                    files.push(member.join("Cargo.toml"));
                }
            }
        }
    }
    let tables = std::iter::once(&doc)
        .chain(workspace)
        .chain(values(doc.get("target")).filter_map(Value::as_table));
    let deps = tables
        .flat_map(|t| {
            ["dependencies", "build-dependencies", "dev-dependencies"]
                .into_iter()
                .flat_map(|key| values(t.get(key)))
        })
        .chain(values(doc.get("patch")).flat_map(|v| values(Some(v))))
        .chain(values(doc.get("replace")));
    for dep in deps {
        if let Some(path) = dep.get("path").and_then(Value::as_str) {
            files.push(base.join(path).join("Cargo.toml"));
        }
    }
    Ok(())
}

fn node_paths(path: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    use serde_json::Value as Json;
    let dir = path.parent().expect("absolute path");
    let doc: Json = if path.ends_with("package.json") {
        serde_json::from_slice(&std::fs::read(path)?)
            .wrap_err_with(|| format!("reading {}", path.display()))?
    } else if path.ends_with("pnpm-workspace.yaml") || path.ends_with("aube-workspace.yaml") {
        mise_util::yaml::from_str(&std::fs::read_to_string(path)?)
            .map_err(|_| jdx_err::err!("failed to parse {}", path.display()))?
    } else {
        return Ok(());
    };
    // npm overrides can be nested by parent package. Only walk dependency
    // sections so unrelated strings (scripts, documentation, etc.) stay inert.
    let mut specs = [
        "/dependencies",
        "/devDependencies",
        "/optionalDependencies",
        "/peerDependencies",
        "/overrides",
        "/resolutions",
        "/pnpm/overrides",
        "/aube/overrides",
        "/catalog",
        "/catalogs",
    ]
    .into_iter()
    .filter_map(|key| doc.pointer(key))
    .collect::<Vec<_>>();
    while let Some(spec) = specs.pop() {
        if let Some(nested) = spec.as_object() {
            specs.extend(nested.values());
        } else if let Some(spec) = spec.as_str()
            && let Some(local) = ["file:", "link:", "portal:", "exec:"]
                .into_iter()
                .find_map(|prefix| spec.strip_prefix(prefix))
        {
            let path = dir.join(local);
            files.push(if path.is_file() {
                path
            } else {
                path.join("package.json")
            });
        }
    }
    Ok(())
}

fn uv_paths(path: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if !path.ends_with("pyproject.toml") && !path.ends_with("uv.toml") {
        return Ok(()); // A local wheel or source archive.
    }
    let dir = path.parent().expect("absolute path");
    let doc = read(path)?;
    let uv = if path.ends_with("uv.toml") {
        Some(&doc)
    } else {
        doc.get("tool")
            .and_then(|v| v.get("uv"))
            .and_then(Value::as_table)
    };
    for value in values(uv.and_then(|v| v.get("sources"))) {
        let entries = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(value));
        for source in entries {
            if let Some(path) = source.get("path").and_then(Value::as_str) {
                uv_local_source(dir.join(path), files);
            }
        }
    }
    // PEP 508 direct references can bypass [tool.uv.sources] entirely.
    let lists = [
        "dev-dependencies",
        "constraint-dependencies",
        "override-dependencies",
        "build-constraint-dependencies",
    ];
    let lists = lists.into_iter().filter_map(|key| uv?.get(key));
    direct_references(path, &doc, lists, files)
}

/// Adds the local packages that the requirements of a manifest, and the ones in
/// `others`, name with a file URL.
fn direct_references<'a>(
    path: &Path,
    doc: &'a toml::Table,
    others: impl Iterator<Item = &'a Value>,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    let dir = path.parent().expect("absolute path");
    let project = doc.get("project");
    let requirements = project
        .and_then(|p| p.get("dependencies"))
        .into_iter()
        .chain(values(project.and_then(|p| p.get("optional-dependencies"))))
        .chain(values(doc.get("dependency-groups")))
        .chain(doc.get("build-system").and_then(|b| b.get("requires")))
        .chain(others);
    for requirement in requirements
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some((_, spec)) = requirement.split_once('@')
            && let Some(reference) = spec.split_whitespace().next()
            && reference
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
        {
            let reference = reference.replace("${PROJECT_ROOT}", &dir.to_string_lossy());
            let path = url::Url::parse(&reference)?
                .to_file_path()
                .map_err(|_| jdx_err::err!("invalid local dependency in {}", path.display()))?;
            uv_local_source(path, files);
        }
    }
    Ok(())
}

fn poetry_paths(path: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if !path.ends_with("pyproject.toml") {
        return Ok(());
    }
    let dir = path.parent().expect("absolute path");
    let doc = read(path)?;
    direct_references(path, &doc, std::iter::empty(), files)?;
    for local in super::poetry::local_paths(&std::fs::read_to_string(path)?)? {
        uv_local_source(dir.join(local), files);
    }
    Ok(())
}

fn uv_local_source(path: PathBuf, files: &mut Vec<PathBuf>) {
    if path.is_file() {
        files.push(path);
    } else {
        files.extend(
            ["pyproject.toml", "setup.py", "setup.cfg"]
                .map(|name| path.join(name))
                .into_iter()
                .filter(|file| file.is_file()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_links_that_lead_to_a_file_count() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("app/real")).unwrap();
        std::fs::write(repo.join("app/real/pyproject.toml"), "").unwrap();
        symlink("../second", repo.join("app/alias")).unwrap();
        symlink("app/real", repo.join("second")).unwrap();
        symlink(&repo, root.join("outside")).unwrap();
        let found = |path: PathBuf| {
            let mut found = BTreeSet::new();
            links(&path, &repo, &mut found).unwrap();
            found.into_iter().collect::<Vec<_>>()
        };
        let aliases = [PathBuf::from("app/alias"), "second".into()];
        assert_eq!(found(repo.join("app/alias/pyproject.toml")), aliases);
        assert_eq!(
            found(root.join("outside/app/../app/alias/pyproject.toml")),
            aliases
        );
        assert!(found(root.join("outside/app/real/pyproject.toml")).is_empty());
    }

    #[test]
    fn poetry_does_not_read_what_is_for_uv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyproject.toml");
        let text = "[tool.uv.sources]\na = { path = 'a' }\n[tool.poetry.dependencies]\nb = { path = 'b' }\n";
        std::fs::write(&path, text).unwrap();
        for name in ["a", "b"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::write(dir.path().join(name).join("pyproject.toml"), "").unwrap();
        }
        let read = |of: fn(&Path, &mut Vec<PathBuf>) -> Result<()>| {
            let mut files = vec![];
            of(&path, &mut files).unwrap();
            files
        };
        assert_eq!(read(uv_paths), [dir.path().join("a/pyproject.toml")]);
        assert_eq!(read(poetry_paths), [dir.path().join("b/pyproject.toml")]);
        // Next to requirements in `[project]`, the table only adds to those.
        let text = "[project]\ndependencies = ['a']\n[tool.poetry.dependencies]\na = [{ path = 'a' }]\nb = { path = 'b' }\n";
        std::fs::write(&path, text).unwrap();
        assert_eq!(read(poetry_paths), [dir.path().join("a/pyproject.toml")]);
    }

    #[test]
    fn a_gemfile_names_the_other_files_it_reads() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let version = nested.join("version.txt");
        std::fs::write(&version, "3.4.1").unwrap();
        let gemfile = nested.join("Gemfile");
        let read = |text: &str| {
            std::fs::write(&gemfile, text).unwrap();
            ruby_files(&gemfile, dir.path())
        };
        for text in [
            "ruby file: 'version.txt'",
            "  ruby(:file => \"version.txt\")",
            "eval_gemfile 'other'\nruby file: \"version.txt\"",
            "ruby(\n  file: \"version.txt\" # not '3.4'\n)",
            "ruby '3.4.1',\n  engine: 'ruby',\n  file: 'version.txt'",
            "if true; ruby file: 'version.txt'; end",
            "ruby(engine('ruby'), file: 'version.txt') if true",
            "ruby '3.4.1', { file: 'version.txt' }",
            "ruby(**{file: 'version.txt'})",
            "ruby \\\n  file: 'version.txt'",
            "ruby engine('ruby'), \\\n  file: 'version.txt'",
        ] {
            assert_eq!(
                read(text).unwrap(),
                std::slice::from_ref(&version),
                "{text}"
            );
        }
        assert!(
            read("ruby '3.4.1'\n# if true; eval_gemfile 'x'; end")
                .unwrap()
                .is_empty()
        );
        for text in [
            "gem 'rake' # not from eval_gemfile",
            "puts 'eval_gemfile'",
            "puts 'ruby file: name'",
            r#"puts "an \"eval_gemfile\" #1""#,
            "gem 'ruby', file: name",
            "=begin\nruby file: name\nputs; eval_gemfile 'x'\n=end",
            "gem 'rake'\n__END__\nruby file: name",
            r##"source "https://#{ENV.fetch("HOST")}/a"
gems = []
gems << (name.empty? ? %w[a b] : 4 / 2) if name =~ /'/
gems << %q-it's- if name =~ %r/"/ && 5 % 2 == 1
=begin
ruby file: name
=end
__END__
ruby file: name"##,
            "#{eval_gemfile 'x'}",
            "gem 'a' if /'/ =~ name",
            r##"ruby "~> #{File.read('.ruby-version')}""##,
        ] {
            assert!(read(text).unwrap().is_empty(), "{text}");
        }
        for text in [
            "if true; eval_gemfile 'x'; end",
            r##"puts "#{eval_gemfile 'x'}""##,
            "puts(/'/); eval_gemfile 'x'",
            "puts ?'; eval_gemfile 'x'",
            "puts(/'/); ruby file: 'version.txt'",
            r##"ruby "3.#{minor}", file: 'version.txt'"##,
            "ruby file: 'version' + '.txt'",
            "ruby file: name",
            "ruby file: <0>",
            "=begin\n=end\nruby file: name",
            "a = <<~TEXT\n=begin\nTEXT\nruby file: name",
            "a = <<TEXT\n__END__\nTEXT\nif true; eval_gemfile 'x'; end",
            "a = \"\n__END__\n\"\nruby file: name",
            "a = %w[\n__END__\n]\nruby file: name",
            "a = %r/\n__END__\n/\nruby file: name",
            "a = %q-\n__END__\n-\nruby file: name",
            "a = %q=\n__END__\n=\nruby file: name",
            "a = <<'A'\n__END__\nA\nruby file: name",
            "ruby(\n  file: File.join('a', 'b')\n)",
            "opts = {file: 'version.txt'}\nruby(**opts)",
            "ruby '3.4', **opts",
            "ruby(\n  '3.4',\n  **opts\n)",
            "ruby(*args)",
            "ruby(**{engine: 'ruby', **opts})",
            "ruby \\\n  **opts",
        ] {
            assert!(read(text).is_err(), "{text}");
        }
        // Those of another call do not count.
        let other = read("ruby '3.4'\ngem 'a', **opts\nplatform(:ruby) { gem 'b', *args }");
        assert_eq!(other.unwrap(), Vec::<PathBuf>::new());
        // Older releases of Bundler have the file next to the project's Gemfile.
        let own = dir.path().join("version.txt");
        std::fs::write(&own, "3.4.1").unwrap();
        assert_eq!(read("ruby file: 'version.txt'").unwrap(), [version, own]);
    }
}
