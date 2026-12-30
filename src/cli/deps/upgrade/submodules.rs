//! Moves git submodules to newer commits. A submodule is a gitlink in the
//! repository's tree, not a file, so a plan holds the commits to record
//! rather than edits. The remote is only asked for its refs and for commits
//! without their files: nothing a submodule contains is
//! read, and no hook of one runs.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{ContextCompat, Result, WrapErr, bail, err};
use jiff::Timestamp;

use super::DepsUpgrade;
use super::planner::{Change, Plan, Planner, Takes, cutoff};
use crate::cli::upgrade_pr::links;

const MODULES: &str = ".gitmodules";
const NEEDS_GIT: &str = "running git, which the git-submodule provider needs";
/// The transports a submodule may use, unless `GIT_ALLOW_PROTOCOL` says
/// otherwise. A repository chooses its submodules' addresses, so ones that
/// read local files, run a command or skip authentication are left out.
const PROTOCOLS: &str = "https:ssh";
/// How many commits of a branch to fetch at first when looking for the one a
/// submodule is at.
const DEPTH: usize = 100;
/// What git takes for all of them.
const MAX_DEPTH: usize = i32::MAX as usize;
/// How many tags to fetch at once when looking for one that is old enough.
const TAGS: usize = 20;

/// The commits submodules move from and to, by path from the repository's root.
pub(in crate::cli) type Gitlinks = BTreeMap<PathBuf, (String, String)>;

/// The repository's git submodules.
pub(super) struct Submodules;

#[async_trait(?Send)]
impl Planner for Submodules {
    fn name(&self) -> &'static str {
        "git-submodule"
    }

    fn title(&self) -> &'static str {
        "Update git submodules"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: false,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(root.join(MODULES).is_file()
            && is_repository_root(root)?
            && !Module::read_all(root)?.is_empty())
    }

    fn locks(&self, _root: &Path) -> Result<Vec<PathBuf>> {
        Ok(vec![MODULES.into()])
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        let (root, opts) = (root.to_owned(), Options::new(opts)?);
        tokio::task::spawn_blocking(move || plan(&root, &opts)).await?
    }

    async fn names(&self, root: &Path, _opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        let modules = Module::read_all(root)?;
        Ok(modules.into_iter().map(|module| module.name).collect())
    }
}

/// What the plan needs of the command line.
struct Options {
    bump: bool,
    package: Vec<String>,
    exclude_package: Vec<String>,
    age_exclude: Vec<String>,
    cutoff: Option<Timestamp>,
}

impl Options {
    fn new(opts: &DepsUpgrade) -> Result<Self> {
        Ok(Self {
            bump: opts.bump,
            package: opts.package.clone(),
            exclude_package: opts.exclude_package.clone(),
            age_exclude: opts.age_exclude.clone(),
            cutoff: cutoff(opts)?,
        })
    }
}

fn plan(root: &Path, opts: &Options) -> Result<Plan> {
    let mut plan = Plan::default();
    if !root.join(MODULES).exists() {
        bail!("git-submodule needs {}", root.join(MODULES).display());
    }
    if !is_repository_root(root)? {
        bail!("git-submodule updates the submodules at the root of a repository; run it there");
    }
    // The plan is for these addresses and branches.
    let text = read_modules(root)?.unwrap_or_default();
    let modules = Module::parse_all(root, &text)?;
    for name in &opts.package {
        if !modules.iter().any(|module| &module.name == name) {
            bail!("no submodule is named {name} in {MODULES}");
        }
    }
    plan.edit(root, Path::new(MODULES), text.clone(), text);
    let origin = Origin::read(root)?;
    for module in modules {
        if (!opts.package.is_empty() && !opts.package.contains(&module.name))
            || opts.exclude_package.contains(&module.name)
        {
            continue;
        }
        let cutoff = opts.cutoff.filter(|_| {
            let exempt = opts.age_exclude.contains(&module.name);
            !exempt
        });
        let url = origin.resolve(&module.url)?;
        let found = module
            .update(root, &url, opts.bump, cutoff)
            .wrap_err_with(|| format!("looking for updates of the submodule {}", module.name))?;
        let (to, deferred) = match found {
            Found::Current => continue,
            Found::Wait => (Target::default(), true),
            Found::Move(target) => (target, false),
        };
        let from = module.commit.clone();
        let to_commit = if deferred { from.clone() } else { to.commit };
        if !deferred {
            let link = (from.clone(), to_commit.clone());
            plan.gitlinks.insert(module.path.clone(), link);
        }
        let release = match (&to.tag, github_name(&url)) {
            (Some((_, tag)), Some(repo)) => links::page(links::Source::GitHub, &repo, tag),
            (None, Some(repo)) if !deferred => Some(format!(
                "https://github.com/{repo}/compare/{from}...{to_commit}"
            )),
            _ => None,
        };
        let shown = match to.tag {
            Some((from, to)) => (from, to),
            None => (short(&from).to_owned(), short(&to_commit).to_owned()),
        };
        plan.changes.push(Change {
            path: module.path,
            name: module.name,
            from,
            to: to_commit,
            breaking: to.breaking,
            deferred,
            undated: false,
            shown: Some(shown),
            release,
        });
    }
    Ok(plan)
}

/// What a look at the remote says about a submodule.
enum Found {
    /// It has the newest commit there is for it.
    Current,
    /// There is a newer one, but none that is old enough.
    Wait,
    Move(Target),
}

#[derive(Default)]
struct Target {
    commit: String,
    /// The tags it moves from and to, for one that follows tags.
    tag: Option<(String, String)>,
    breaking: bool,
}

/// A submodule as `.gitmodules` and the index have it.
#[derive(Debug, PartialEq, Eq)]
struct Module {
    name: String,
    path: PathBuf,
    url: String,
    branch: Option<String>,
    commit: String,
}

impl Module {
    /// The submodules at `root` that have a gitlink. One with `update = none`
    /// is not for git to update, so it is not for mise either.
    fn read_all(root: &Path) -> Result<Vec<Self>> {
        match read_modules(root)? {
            Some(text) => Self::parse_all(root, &text),
            None => Ok(vec![]),
        }
    }

    /// The same for the `.gitmodules` in `text`.
    fn parse_all(root: &Path, text: &str) -> Result<Vec<Self>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(text.as_bytes())?;
        file.rewind()?;
        let mut cmd = git(root);
        cmd.args(["config", "--no-includes", "-z", "--file", "-"])
            .args(["--get-regexp", r"^submodule\."])
            .stdin(file);
        // It exits with 1 when nothing matches.
        let output = cmd.output().wrap_err(NEEDS_GIT)?;
        if output.status.code() == Some(1) {
            return Ok(vec![]);
        }
        let config = self::text(&mut cmd, output)?;
        Ok(modules(&config, &gitlinks(&read_gitlinks(root)?)))
    }

    /// What `.gitmodules` and the remote at `url` have for this submodule.
    fn update(
        &self,
        root: &Path,
        url: &str,
        bump: bool,
        cutoff: Option<Timestamp>,
    ) -> Result<Found> {
        let refs = Refs::list(root, url, self.branch.as_deref())?;
        let branch = match self.branch.as_deref() {
            None => {
                if let Some(tag) = refs.tag_at(&self.commit) {
                    let newer = refs.newer_tags(tag, bump);
                    return newest_tag(root, url, &self.commit, tag, newer, cutoff);
                }
                "HEAD".to_owned()
            }
            // The branch the repository itself has checked out.
            Some(".") => {
                let current = read(git(root).args(["branch", "--show-current"]))?;
                if current.is_empty() {
                    bail!("it follows the repository's branch, and HEAD is not on one");
                }
                format!("refs/heads/{current}")
            }
            Some(name) => format!("refs/heads/{name}"),
        };
        let Some(tip) = refs.commits.get(&branch) else {
            let name = branch.trim_start_matches("refs/heads/");
            if refs.commits.contains_key(&format!("refs/tags/{name}")) {
                warn!(
                    "{}: {MODULES} gives the tag {name} as its branch, so it stays there; without `branch`, mise moves a submodule on a version tag to the next one",
                    self.name
                );
                return Ok(Found::Current);
            }
            bail!("the remote has no {name}");
        };
        if tip == &self.commit {
            return Ok(Found::Current);
        }
        let commit = match along(root, url, &branch, &self.commit, cutoff)? {
            Step::To(commit) => commit,
            Step::Wait => return Ok(Found::Wait),
            Step::Ahead => {
                let name = branch.trim_start_matches("refs/heads/");
                warn!(
                    "{}: the remote's {name} went back to an older commit, so the submodule stays where it is",
                    self.name
                );
                return Ok(Found::Current);
            }
        };
        self.check(&commit)?;
        Ok(Found::Move(Target {
            commit,
            ..Default::default()
        }))
    }

    /// Refuses anything but a commit ID of the repository's own format, which
    /// a remote with another one, or a broken one, could send.
    fn check(&self, commit: &str) -> Result<()> {
        if commit.len() != self.commit.len() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("the remote sent {commit:?}, which is not a commit ID this repository can hold");
        }
        Ok(())
    }
}

/// The gitlinks in the output of `git ls-files --stage -z`, by path.
fn gitlinks(index: &str) -> HashMap<&str, &str> {
    index
        .split_terminator('\0')
        .filter_map(|entry| {
            let (entry, path) = entry.split_once('\t')?;
            let (mode, commit, _stage) = entry.split(' ').collect_tuple()?;
            (mode == "160000").then_some((path, commit))
        })
        .collect()
}

/// The submodules `config`, the output of `git config -z --get-regexp`, names
/// that `links` has a commit for.
fn modules(config: &str, links: &HashMap<&str, &str>) -> Vec<Module> {
    let mut settings: BTreeMap<&str, HashMap<&str, &str>> = BTreeMap::new();
    for entry in config.split_terminator('\0') {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let Some(key) = key.strip_prefix("submodule.") else {
            continue;
        };
        // A name can have dots of its own; the setting has none.
        if let Some((name, setting)) = key.rsplit_once('.') {
            settings.entry(name).or_default().insert(setting, value);
        }
    }
    settings
        .into_iter()
        .filter_map(|(name, settings)| {
            let path = settings.get("path")?.trim_end_matches('/');
            // Git has no such path in its index either.
            let mut parts = Path::new(path).components();
            let plain = parts.all(|part| matches!(part, std::path::Component::Normal(_)));
            if settings.get("update") == Some(&"none") || !plain {
                return None;
            }
            Some(Module {
                name: name.to_owned(),
                path: PathBuf::from(path),
                url: settings.get("url")?.to_string(),
                branch: settings.get("branch").map(|branch| branch.to_string()),
                commit: links.get(path)?.to_string(),
            })
        })
        .collect()
}

/// The refs of a remote that decide an update.
struct Refs {
    /// Commits by ref. A tag of its own object has the commit it leads to.
    commits: BTreeMap<String, String>,
}

impl Refs {
    fn list(root: &Path, url: &str, branch: Option<&str>) -> Result<Self> {
        let mut cmd = remote_git(root);
        cmd.args(["ls-remote", "--quiet", "--", url, "HEAD", "refs/tags/*"]);
        cmd.arg(match branch {
            Some(branch) if branch != "." => format!("refs/heads/{branch}"),
            Some(_) => "refs/heads/*".into(),
            None => "HEAD".into(),
        });
        Ok(Self::parse(&read(&mut cmd)?))
    }

    fn parse(text: &str) -> Self {
        let mut commits = BTreeMap::new();
        let mut peeled = vec![];
        for (commit, name) in text.lines().filter_map(|line| line.split_once('\t')) {
            match name.strip_suffix("^{}") {
                Some(name) => peeled.push((name.to_owned(), commit.to_owned())),
                None => {
                    commits.insert(name.to_owned(), commit.to_owned());
                }
            }
        }
        commits.extend(peeled);
        Self { commits }
    }

    fn tags(&self) -> impl Iterator<Item = (&str, &str)> {
        self.commits
            .iter()
            .filter_map(|(name, commit)| Some((name.strip_prefix("refs/tags/")?, commit.as_str())))
    }

    /// The version tag at `commit`; of several, the one with the most parts,
    /// since a `v1` next to `v1.2.3` moves by itself, and then the newest.
    fn tag_at(&self, commit: &str) -> Option<&str> {
        self.tags()
            .filter(|(_, at)| *at == commit)
            .filter_map(|(tag, _)| Some((series(tag)?.1, tag)))
            .max_by(|(a, first), (b, second)| (a.len(), a, first).cmp(&(b.len(), b, second)))
            .map(|(_, tag)| tag)
    }

    /// The tags after `current` written the way it is, newest first; without
    /// `bump`, only those with the same leading number.
    fn newer_tags(&self, current: &str, bump: bool) -> Vec<(String, String)> {
        let Some((prefix, from)) = series(current) else {
            return vec![];
        };
        self.tags()
            .filter_map(|(tag, commit)| Some((tag, commit, series(tag)?)))
            .filter(|(_, _, (other, to))| *other == prefix && to.len() == from.len() && *to > from)
            .filter(|(_, _, (_, to))| bump || !is_breaking(&from, to))
            .sorted_by(|a, b| b.2.1.cmp(&a.2.1))
            .map(|(tag, commit, _)| (tag.to_owned(), commit.to_owned()))
            .collect()
    }
}

/// `tag` as text before a dotted number, and the parts of that number. Tags
/// follow no scheme git knows of, so only ones that are plainly the same series
/// are compared: `v1.2.0` and `v1.10.0`, but no `v1.10.0-rc1` or `nightly`.
fn series(tag: &str) -> Option<(&str, Vec<u64>)> {
    let start = tag.find(|c: char| c.is_ascii_digit())?;
    let (prefix, number) = tag.split_at(start);
    let parts = number.split('.').map(|part| {
        let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| part.parse().ok()).flatten()
    });
    Some((prefix, parts.collect::<Option<_>>()?))
}

/// Whether the leading number changes, or below 1.0 the one after it.
fn is_breaking(from: &[u64], to: &[u64]) -> bool {
    let leading = 1 + usize::from(from.first() == Some(&0));
    from.iter().take(leading).ne(to.iter().take(leading))
}

/// The newest of `tags` that is old enough, for a submodule at `current`.
fn newest_tag(
    root: &Path,
    url: &str,
    commit: &str,
    current: &str,
    tags: Vec<(String, String)>,
    cutoff: Option<Timestamp>,
) -> Result<Found> {
    if tags.is_empty() {
        return Ok(Found::Current);
    }
    let found = match cutoff {
        None => tags.first(),
        Some(cutoff) => {
            let mut found = None;
            for tags in tags.chunks(TAGS) {
                let scratch = Scratch::new(root, commit)?;
                let refs = tags.iter().map(|(tag, _)| {
                    let name = format!("refs/tags/{tag}");
                    format!("+{name}:{name}")
                });
                scratch.fetch(url, &["--depth=1"], refs)?;
                // The commit too: the tag can have moved since it was listed.
                let format = "--format=%(creatordate:unix) %(if)%(*objectname)%(then)%(*objectname)%(else)%(objectname)%(end) %(refname:strip=2)";
                let dates = scratch.read(&["for-each-ref", format, "refs/tags"])?;
                let old = dates
                    .lines()
                    .filter_map(|line| line.split_once(' '))
                    .filter(|(date, _)| is_before(date, cutoff))
                    .filter_map(|(_, tag)| tag.split_once(' '))
                    .collect::<BTreeSet<_>>();
                found = tags
                    .iter()
                    .find(|(tag, commit)| old.contains(&(commit.as_str(), tag.as_str())));
                if found.is_some() {
                    break;
                }
            }
            found
        }
    };
    let Some((tag, to)) = found else {
        return Ok(Found::Wait);
    };
    let (Some((_, from)), Some((_, number))) = (series(current), series(tag)) else {
        bail!("{tag} is not a version tag");
    };
    if to.len() != commit.len() || !to.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the remote sent {to:?}, which is not a commit ID this repository can hold");
    }
    Ok(Found::Move(Target {
        commit: to.clone(),
        breaking: is_breaking(&from, &number),
        tag: Some((current.to_owned(), tag.clone())),
    }))
}

/// Whether `date`, in seconds since 1970, is not after `cutoff`.
fn is_before(date: &str, cutoff: Timestamp) -> bool {
    date.parse::<i64>()
        .is_ok_and(|date| date <= cutoff.as_second())
}

/// Where a submodule goes on its branch.
enum Step {
    To(String),
    /// Nothing after its commit is old enough.
    Wait,
    /// The branch is at a commit from before the submodule's.
    Ahead,
}

/// Follows `branch` from `current` to its newest commit, or with a `cutoff` to
/// the newest one it had by then: only first parents, since a merged commit is
/// older than its merge. The history says which way that goes, so a submodule
/// never goes back.
fn along(
    root: &Path,
    url: &str,
    branch: &str,
    current: &str,
    cutoff: Option<Timestamp>,
) -> Result<Step> {
    const TIP: &str = "refs/heads/tip";
    const CURRENT: &str = "refs/heads/current";
    let scratch = Scratch::new(root, current)?;
    let tip = format!("+{branch}:{TIP}");
    let this = format!("+{current}:{CURRENT}");
    let mut depth = DEPTH;
    loop {
        let args = [&*format!("--depth={depth}")];
        // Most often `current` is not far down the branch. Only when it is not
        // there is it asked for by its ID, which not every server allows.
        let mut has_current = false;
        if depth > DEPTH {
            match scratch.fetch(url, &args, [tip.clone(), this.clone()]) {
                Ok(()) => has_current = true,
                Err(err) => debug!("fetching {current}: {err:#}"),
            }
        }
        if !has_current {
            scratch.fetch(url, &args, [tip.clone()])?;
        }
        let log = scratch.read(&["log", "--first-parent", "--format=%ct %H", TIP])?;
        let target = log
            .lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(date, _)| cutoff.is_none_or(|cutoff| is_before(date, cutoff)));
        if let Some((_, target)) = target
            && target != current
            && scratch.leads_to(current, target)?
        {
            return Ok(Step::To(target.to_owned()));
        }
        if scratch.leads_to(current, TIP)? {
            return Ok(Step::Wait);
        }
        if has_current && scratch.leads_to(TIP, CURRENT)? {
            return Ok(Step::Ahead);
        }
        if let Some((_, target)) = target
            && has_current
            && scratch.leads_to(target, CURRENT)?
        {
            return Ok(Step::Wait);
        }
        let shallow = scratch.read(&["rev-parse", "--is-shallow-repository"])? == "true";
        if shallow && depth < MAX_DEPTH {
            depth = (depth * 10).min(MAX_DEPTH);
            continue;
        }
        // The first round can have all of the branch, and not `current`.
        if depth == DEPTH {
            depth = MAX_DEPTH;
            continue;
        }
        if !has_current {
            bail!(
                "the remote's {} does not have the commit it is at, {}, and the remote does not send that, so mise cannot tell which is newer; move it with `git submodule update --remote`",
                branch.trim_start_matches("refs/heads/"),
                short(current)
            );
        }
        // The branch was written anew, or the commit is from another one.
        return Ok(match (target, cutoff) {
            (Some((_, target)), None) => Step::To(target.to_owned()),
            (Some((date, target)), Some(_)) => {
                let now = scratch.read(&["log", "--no-walk", "--format=%ct", CURRENT])?;
                match date.parse::<i64>()? >= now.parse::<i64>()? {
                    true => Step::To(target.to_owned()),
                    false => Step::Wait,
                }
            }
            (None, _) => Step::Wait,
        });
    }
}

/// A repository of its own for commits that are only looked at. Files are left
/// out where the server can do that, and never checked out.
struct Scratch {
    dir: tempfile::TempDir,
    /// How the project's repository reaches its remotes, and then what the
    /// environment has for git, which wins.
    config: Vec<(OsString, OsString)>,
}

impl Scratch {
    /// One for commits with IDs like `commit`.
    fn new(root: &Path, commit: &str) -> Result<Self> {
        let dir = super::private_tempdir()?;
        let format = if commit.len() == 64 { "sha256" } else { "sha1" };
        read(
            git(dir.path())
                .args(["init", "--quiet", "--bare", "--template="])
                .args([format!("--object-format={format}").as_str(), "."]),
        )?;
        // A checkout in CI keeps its credentials, for its own host, here.
        let mut cmd = git(root);
        cmd.args(["config", "--local", "--includes", "-z", "--get-regexp"])
            .arg("^(http|url|credential|core\\.sshcommand)(\\.|$)");
        let output = output(&mut cmd)?;
        let config = match output.status.code() {
            Some(1) => String::new(),
            _ => text(&mut cmd, output)?,
        };
        let config = config
            .split_terminator('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .map(|(key, value)| (key.into(), value.into()));
        let count = std::env::var("GIT_CONFIG_COUNT").ok();
        let count = count.and_then(|count| count.parse::<usize>().ok());
        let inherited = (0..count.unwrap_or_default()).map_while(|i| {
            let var = |name| std::env::var_os(format!("GIT_CONFIG_{name}_{i}"));
            Some((var("KEY")?, var("VALUE")?))
        });
        let config = config.chain(inherited).collect();
        Ok(Self { dir, config })
    }

    fn cmd(&self) -> Command {
        let mut cmd = remote_git(self.dir.path());
        // Not on the command line, where other users could read a credential.
        cmd.env("GIT_CONFIG_COUNT", self.config.len().to_string());
        for (i, (key, value)) in self.config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        // A missing file is one that was left out on purpose.
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        cmd
    }

    fn read(&self, args: &[&str]) -> Result<String> {
        read(self.cmd().args(args))
    }

    fn fetch(
        &self,
        url: &str,
        args: &[&str],
        refs: impl IntoIterator<Item = String>,
    ) -> Result<()> {
        let mut cmd = self.cmd();
        cmd.args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
            .args(["--no-recurse-submodules", "--filter=tree:0"])
            .args(args)
            .args(["--", url])
            .args(refs);
        read(&mut cmd).map(drop)
    }

    /// Whether `commit` is `other` or in its history, as far as that is here.
    fn leads_to(&self, commit: &str, other: &str) -> Result<bool> {
        let mut cmd = self.cmd();
        let here = output(cmd.args(["cat-file", "-e", commit]))?;
        if !here.status.success() {
            return Ok(false);
        }
        let mut cmd = self.cmd();
        cmd.args(["merge-base", "--is-ancestor", commit, other]);
        let output = output(&mut cmd)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => text(&mut cmd, output).map(|_| false),
        }
    }
}

/// The address relative submodule URLs start from.
struct Origin(Option<String>);

impl Origin {
    fn read(root: &Path) -> Result<Self> {
        let mut cmd = git(root);
        cmd.args(["config", "--get", "remote.origin.url"]);
        let output = output(&mut cmd)?;
        Ok(Self(match output.status.code() {
            Some(1) => None,
            _ => Some(text(&mut cmd, output)?),
        }))
    }

    /// `url` as git resolves it: `./` and `../` start from the remote.
    fn resolve(&self, url: &str) -> Result<String> {
        if !url.starts_with("./") && !url.starts_with("../") {
            return Ok(url.to_owned());
        }
        let origin = self.0.as_deref();
        let origin = origin.wrap_err_with(|| {
            format!("{url} is relative to the origin remote, and there is none")
        })?;
        // Going up stops at the host: past it is another one.
        let host = match origin.find("://") {
            Some(at) => {
                let at = at + "://".len();
                origin[at..].find('/').map_or(origin.len(), |end| at + end)
            }
            // `host:path`, which a local path cannot look like.
            None => match (origin.find(':'), origin.find('/')) {
                (Some(colon), slash) if slash.is_none_or(|slash| colon < slash) => colon + 1,
                _ => 0,
            },
        };
        let (host, path) = origin.split_at(host);
        let (mut base, mut rest) = (path.trim_end_matches('/'), url);
        loop {
            if let Some(next) = rest.strip_prefix("./") {
                rest = next;
            } else if let Some(next) = rest.strip_prefix("../") {
                rest = next;
                if base.is_empty() {
                    bail!("{url} leads out of the origin remote");
                }
                base = base.rfind('/').map_or("", |at| &base[..at]);
            } else {
                break;
            }
        }
        let separator = match base.is_empty() && host.ends_with(':') {
            true => "",
            false => "/",
        };
        Ok(format!(
            "{host}{base}{separator}{}",
            rest.trim_end_matches('/')
        ))
    }
}

/// `owner/repo` for an address on github.com.
fn github_name(url: &str) -> Option<String> {
    let rest = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let (owner, repo) = rest.split_once('/')?;
    (plain(owner) && plain(repo)).then(|| format!("{owner}/{repo}"))
}

/// The start of a commit ID.
fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The text of `.gitmodules`, if there is one.
fn read_modules(root: &Path) -> Result<Option<String>> {
    let file = root.join(MODULES);
    let Ok(meta) = file.symlink_metadata() else {
        return Ok(None);
    };
    if !meta.is_file() {
        bail!("expected a regular file: {}", file.display());
    }
    Ok(Some(std::fs::read_to_string(&file)?))
}

fn is_repository_root(root: &Path) -> Result<bool> {
    let mut cmd = git(root);
    cmd.args(["rev-parse", "--show-toplevel"]);
    let output = output(&mut cmd)?;
    if !output.status.success() {
        return Ok(false);
    }
    let top = text(&mut cmd, output)?;
    Ok(dunce::canonicalize(top)? == dunce::canonicalize(root)?)
}

/// A git command in `dir` that runs no hooks and has no publishing token.
pub(super) fn git(dir: &Path) -> Command {
    let mut cmd = git_with_tokens(dir);
    super::withhold_tokens(&mut cmd);
    cmd
}

fn git_with_tokens(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    crate::git::sanitize_git_command(&mut cmd);
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.fsmonitor=false"]);
    cmd
}

/// A git command that may reach a submodule's remote.
fn remote_git(dir: &Path) -> Command {
    let mut cmd = git_with_tokens(dir);
    cmd.arg("-c")
        .arg(crate::git::github_credential_config("github.com"))
        .env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_ALLOW_PROTOCOL").is_none() {
        cmd.env("GIT_ALLOW_PROTOCOL", PROTOCOLS);
    }
    cmd
}

pub(super) fn output(cmd: &mut Command) -> Result<std::process::Output> {
    cmd.stdin(Stdio::null()).output().wrap_err(NEEDS_GIT)
}

/// The output of a command that has to succeed, without its last line break.
pub(super) fn text(cmd: &mut Command, output: std::process::Output) -> Result<String> {
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        // The arguments can hold a URL with a password in it.
        let args = cmd.get_args().map(|arg| arg.to_string_lossy());
        let name = args.skip_while(|arg| arg.starts_with('-') || arg.contains(['/', '=']));
        let name = name.take(1).join("");
        bail!(
            "git {name} failed: {}",
            mise_util::redactions::redact_url_userinfo(error.trim())
        );
    }
    let text = String::from_utf8(output.stdout).wrap_err("git printed text that is not UTF-8")?;
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

fn read(cmd: &mut Command) -> Result<String> {
    let output = output(cmd)?;
    text(cmd, output)
}

/// The entries of the index at `root` that are submodules. The names of other
/// files do not have to be UTF-8.
fn read_gitlinks(root: &Path) -> Result<String> {
    let mut cmd = git(root);
    let mut index = output(cmd.args(["ls-files", "--stage", "-z"]))?;
    let entries = index.stdout.split_inclusive(|byte| *byte == 0);
    let links = entries.filter(|entry| entry.starts_with(b"160000 "));
    index.stdout = links.flatten().copied().collect();
    text(&mut cmd, index)
}

/// Records the new commits in the index at `root`, after checking that it
/// still has the ones the plan started from.
pub(super) fn stage(root: &Path, links: &Gitlinks) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    let index = read_gitlinks(root)?;
    let current = gitlinks(&index);
    for (path, (from, _)) in links {
        let path = path_text(path)?;
        if current.get(path) != Some(&from.as_str()) {
            bail!("the submodule {path} changed while upgrading dependencies");
        }
    }
    let new = links.iter().map(|(path, (_, to))| (path, to));
    set_index(&mut git(root), new)
}

/// Adds gitlinks to `cmd`'s index, whatever its working tree has.
pub(in crate::cli) fn set_index<'a>(
    cmd: &mut Command,
    links: impl Iterator<Item = (&'a PathBuf, &'a String)>,
) -> Result<()> {
    cmd.args(["update-index", "--add"]);
    for (path, commit) in links {
        let path = path_text(path)?;
        cmd.args(["--cacheinfo", &format!("160000,{commit},{path}")]);
    }
    read(cmd).map(drop)
}

/// A pathspec for `path` alone: git would take `a*b` for a pattern.
fn literal(path: &str) -> String {
    format!(":(literal){path}")
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| err!("{} is not valid UTF-8", path.display()))
}

/// Refuses submodules that have another commit checked out than the one recorded,
/// as `apply` does, for a check before anything else is written.
pub(super) fn check_unmoved(root: &Path, links: &Gitlinks) -> Result<()> {
    Checkouts::read(root, links)?.check_unmoved()
}

/// Applies `links` to the checkout at `root` for a person to commit.
pub(super) fn apply(root: &Path, links: &Gitlinks) -> Result<()> {
    let checkouts = Checkouts::read(root, links)?;
    checkouts.check_unmoved()?;
    stage(root, links)?;
    if let Err(err) = checkouts.update() {
        // The index goes back with the checkouts, so a second run starts over.
        let old = links.iter().map(|(path, (from, _))| (path, from));
        if let Err(back) = set_index(&mut git(root), old) {
            // The checkouts follow the index, so they stay too.
            let finish = checkouts.update_command();
            let undo = checkouts.unstage_command();
            warn!(
                "the index still has the new commits, since restoring it failed: {back:#}. To finish the update, run `{finish}`. To undo it, run `{undo}` and then `{finish}`"
            );
            return Err(err);
        }
        if let Err(back) = checkouts.move_back() {
            let command = checkouts.update_command();
            warn!("{back:#}. Run `{command}` to put the submodules back");
        }
        return Err(err);
    }
    let absent = checkouts.absent();
    if !absent.is_empty() {
        info!("not checked out here, which `git submodule update --init` does: {absent}");
    }
    Ok(())
}

/// The working trees of the submodules an update moves, as they were.
pub(in crate::cli) struct Checkouts {
    root: PathBuf,
    modules: Vec<Checkout>,
}

struct Checkout {
    path: String,
    /// The commit the plan started from.
    from: String,
    /// The one it moves to.
    to: String,
    /// What it has checked out, if it is checked out.
    head: Option<Head>,
    /// The submodules in it that are checked out, by path from the
    /// repository's root. They move with it.
    nested: Vec<(PathBuf, Head)>,
    /// Whether an index in it hid changes from `git status` already.
    hides: bool,
    /// The files with its git config and that of `nested`, and what is in them.
    /// When it is not checked out, that of the repository, which can have it
    /// registered.
    configs: Vec<(PathBuf, Vec<u8>)>,
}

/// The commit and branch a repository has checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Head {
    commit: String,
    branch: Option<String>,
}

impl Head {
    /// None when the submodule in `dir` is not checked out.
    fn read(dir: &Path) -> Result<Option<Self>> {
        if !is_checked_out(dir) {
            return Ok(None);
        }
        let branch = read(git(dir).args(["branch", "--show-current"]))?;
        Ok(Some(Self {
            commit: read(git(dir).args(["rev-parse", "--verify", "HEAD"]))?,
            branch: Some(branch).filter(|branch| !branch.is_empty()),
        }))
    }

    /// Checks the branch out again in `dir`, which is at the commit.
    fn back_to_branch(&self, dir: &Path) -> Result<()> {
        let Some(branch) = &self.branch else {
            return Ok(());
        };
        let name = format!("refs/heads/{branch}");
        if read(git(dir).args(["rev-parse", "--verify", &name]))? != self.commit {
            bail!("its branch {branch} moved during the run");
        }
        read(git(dir).args(["checkout", "--quiet", branch, "--"])).map(drop)
    }
}

/// Adds the submodules in `root/path` that are checked out, and theirs.
fn read_nested(root: &Path, path: &Path, found: &mut Vec<(PathBuf, Head)>) -> Result<()> {
    let index = read_gitlinks(&root.join(path))?;
    for inner in gitlinks(&index).into_keys().sorted() {
        let inner = path.join(inner);
        if let Some(head) = Head::read(&root.join(&inner))? {
            found.push((inner.clone(), head));
            read_nested(root, &inner, found)?;
        }
    }
    Ok(())
}

impl Checkouts {
    pub(in crate::cli) fn read(root: &Path, links: &Gitlinks) -> Result<Self> {
        let modules = links.iter().map(|(path, (from, to))| {
            let dir = root.join(path);
            let head = Head::read(&dir)?;
            let mut nested = vec![];
            if head.is_some() {
                read_nested(root, path, &mut nested)?;
            }
            let hides = head.is_some() && hides_changes(root, path)?;
            let mut configs = vec![];
            let itself: &Path = match head {
                Some(_) => path,
                None => Path::new(""),
            };
            let nested_paths = nested.iter().map(|(path, _)| path.as_path());
            for path in std::iter::once(itself).chain(nested_paths) {
                let dir = root.join(path);
                let args = ["rev-parse", "--git-path", "config"];
                let config = dir.join(read(git(&dir).args(args))?);
                let bytes = std::fs::read(&config)
                    .wrap_err_with(|| format!("reading {}", config.display()))?;
                configs.push((config, bytes));
            }
            Ok(Checkout {
                path: path_text(path)?.to_owned(),
                from: from.clone(),
                to: to.clone(),
                head,
                nested,
                hides,
                configs,
            })
        });
        Ok(Self {
            root: root.to_owned(),
            modules: modules.collect::<Result<_>>()?,
        })
    }

    /// Refuses to move a submodule that has another commit checked out than
    /// the repository records, which is someone's work in progress.
    fn check_unmoved(&self) -> Result<()> {
        for module in &self.modules {
            if let Some(Head { commit, .. }) = &module.head
                && commit != &module.from
            {
                bail!(
                    "the submodule {} has {} checked out, not {} as the repository records; commit that or run `git submodule update` first",
                    module.path,
                    short(commit),
                    short(&module.from)
                );
            }
        }
        Ok(())
    }

    /// The submodules that are not checked out, as a message lists them.
    fn absent(&self) -> String {
        let absent = self.modules.iter().filter(|module| module.head.is_none());
        absent.map(|module| &module.path).join(", ")
    }

    /// What a person runs to check out what the index records, as
    /// [`Self::update`] does.
    fn update_command(&self) -> String {
        let args = ["submodule", "update", "--checkout", "--recursive", "--"];
        let here = self.modules.iter().filter(|module| module.head.is_some());
        let here = here.map(|module| literal(&module.path)).collect_vec();
        self.command(args.into_iter().chain(here.iter().map(String::as_str)))
    }

    /// What a person runs to have the index record the old commits again, and
    /// nothing else in it changed.
    fn unstage_command(&self) -> String {
        let links = self.modules.iter();
        let links = links.map(|m| format!("160000,{},{}", m.from, m.path));
        let links = links.flat_map(|link| ["--cacheinfo".to_owned(), link]);
        let args = links.collect_vec();
        self.command(
            ["update-index"]
                .into_iter()
                .chain(args.iter().map(String::as_str)),
        )
    }

    /// What a run that cannot put anything back says about the submodules.
    pub(in crate::cli) fn left_moved(&self) -> Option<String> {
        if self.modules.is_empty() {
            return None;
        }
        let paths = self.modules.iter().map(|module| &module.path).join(", ");
        let undo = self.unstage_command();
        let mut message = format!(
            "these submodules can still have the new commits: {paths}. To undo that once the rest is solved, run `{undo}`"
        );
        if self.modules.iter().any(|module| module.head.is_some()) {
            message += &format!(" and then `{}`", self.update_command());
        }
        Some(message)
    }

    fn command<'a>(&self, args: impl Iterator<Item = &'a str>) -> String {
        let root = self.root.to_string_lossy();
        let git = ["git", "-C", &root].map(str::to_owned);
        shell_words::join(git.into_iter().chain(args.map(str::to_owned)))
    }

    /// The submodules inside the ones here that are not checked out.
    fn absent_nested(&self) -> Result<Vec<String>> {
        let mut absent = vec![];
        for module in self.modules.iter().filter(|module| module.head.is_some()) {
            let mut dirs = vec![];
            read_nested(&self.root, Path::new(&module.path), &mut dirs)?;
            let dirs = dirs.into_iter().map(|(dir, _)| dir);
            for dir in [PathBuf::from(&module.path)].into_iter().chain(dirs) {
                let index = read_gitlinks(&self.root.join(&dir))?;
                let inner = gitlinks(&index).into_keys().sorted();
                let inner = inner.map(|inner| dir.join(inner));
                let inner = inner.filter(|inner| !is_checked_out(&self.root.join(inner)));
                absent.extend(inner.map(|inner| inner.display().to_string()));
            }
        }
        Ok(absent)
    }

    /// Checks out the new commits for a task that verifies the update. Only
    /// in submodules that are checked out already: checking one out for the
    /// first time changes the repository's git config, which a pull request
    /// run does not allow.
    pub(in crate::cli) fn update_to_verify(&self) -> Result<()> {
        if let Some(module) = self.modules.iter().find(|module| module.hides) {
            bail!(
                "the submodule {} has files marked assume-unchanged or skip-worktree, which hides changes to them from the verification; clear that with `git update-index --no-assume-unchanged` or `--no-skip-worktree` first",
                module.path
            );
        }
        let absent = self.absent();
        if !absent.is_empty() {
            warn!(
                "the update is verified without these submodules, which are not checked out: {absent}. Run `git submodule update --init` first, or set `submodules: true` for actions/checkout"
            );
        }
        self.update()?;
        // The new commit can have one that the old one did not.
        let nested = self.absent_nested()?.join(", ");
        if !nested.is_empty() {
            warn!(
                "the update is verified without these submodules of submodules, which are not checked out: {nested}. The verification can check them out with `git submodule update --init --recursive`"
            );
        }
        Ok(())
    }

    /// Refuses a task that checked out or edited something else than the update
    /// in a submodule: it did not verify what goes into the pull request. New
    /// files are fine.
    pub(in crate::cli) fn check_verified(&self) -> Result<()> {
        for module in &self.modules {
            let dir = self.root.join(&module.path);
            let head = Head::read(&dir)?;
            // The task can have checked it out.
            if head.is_none() && module.head.is_none() {
                continue;
            }
            let args = [
                "status",
                "--porcelain=v1",
                "--untracked-files=no",
                "--ignore-submodules=untracked",
            ];
            if head.is_none_or(|head| head.commit != module.to)
                || !read(git(&dir).args(args))?.is_empty()
                || hides_changes(&self.root, Path::new(&module.path))?
            {
                bail!("the submodule {} changed during verification", module.path);
            }
        }
        Ok(())
    }

    /// Checks out what the index records in the submodules that are checked
    /// out. The others stay as they are.
    fn update(&self) -> Result<()> {
        self.submodule_update(&[], |module| module.head.is_some())
    }

    fn submodule_update(&self, args: &[&str], which: impl Fn(&Checkout) -> bool) -> Result<()> {
        let paths = self.modules.iter().filter(|module| which(module));
        let paths = paths.map(|module| literal(&module.path)).collect_vec();
        if paths.is_empty() {
            return Ok(());
        }
        let mut cmd = remote_git(&self.root);
        // --checkout rather than a command the user's config can name.
        cmd.args([
            "submodule",
            "--quiet",
            "update",
            "--checkout",
            "--recursive",
        ])
        .args(args)
        .arg("--")
        .args(paths);
        read(&mut cmd)
            .map(drop)
            .wrap_err("checking out the updated submodules")
    }

    /// Undoes an update that failed partway, once the index is back. It forces
    /// nothing: changes someone has in a submodule stay.
    fn move_back(&self) -> Result<()> {
        let mut moved = vec![];
        for module in &self.modules {
            let dir = self.root.join(&module.path);
            if let Some(head) = &module.head
                && Head::read(&dir)?.as_ref() != Some(head)
            {
                moved.push((module, head));
            }
        }
        self.submodule_update(&["--no-fetch"], |module| {
            moved.iter().any(|(moved, _)| moved.path == module.path)
        })?;
        for (module, head) in moved {
            head.back_to_branch(&self.root.join(&module.path))?;
            for (path, head) in &module.nested {
                let dir = self.root.join(path);
                let now = Head::read(&dir)?;
                if now.is_none() || now.as_ref() == Some(head) {
                    continue;
                }
                // Its parent can record another commit than it had.
                read(git(&dir).args(["checkout", "--quiet", "--detach", &head.commit]))?;
                head.back_to_branch(&dir)?;
            }
        }
        Ok(())
    }

    /// Puts the submodules back as they were, once the index is: the ones that
    /// were checked out at their commit and branch, and without what the run
    /// left in them, and the ones it checked out removed again.
    pub(in crate::cli) fn restore(&self) -> Result<()> {
        let mut failures = vec![];
        for module in &self.modules {
            // A task that checks out a submodule in it registers that there.
            let configs = module.configs.iter().map(|(path, bytes)| {
                if std::fs::read(path).ok().as_ref() == Some(bytes) {
                    return Ok(());
                }
                std::fs::write(path, bytes).wrap_err_with(|| format!("writing {}", path.display()))
            });
            for result in [self.restore_one(module)].into_iter().chain(configs) {
                if let Err(err) = result {
                    failures.push(format!("{}: {err:#}", module.path));
                }
            }
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("; "));
        }
        Ok(())
    }

    fn restore_one(&self, module: &Checkout) -> Result<()> {
        let dir = self.root.join(&module.path);
        let Some(head) = &module.head else {
            if is_checked_out(&dir) {
                let args = ["submodule", "--quiet", "deinit", "--force", "--"];
                read(git(&self.root).args(args).arg(literal(&module.path)))?;
            }
            return Ok(());
        };
        if !is_checked_out(&dir) {
            bail!("it is not checked out anymore");
        }
        let clean = |dir: &Path| -> Result<bool> {
            let args = ["status", "--porcelain=v1", "--ignore-submodules=none"];
            Ok(read(git(dir).args(args))?.is_empty())
        };
        let nested_now = || {
            let mut nested = vec![];
            read_nested(&self.root, Path::new(&module.path), &mut nested).map(|()| nested)
        };
        // A run starts only when nothing is hidden.
        let hidden = !module.hides && hides_changes(&self.root, Path::new(&module.path))?;
        if !hidden
            && Head::read(&dir)?.as_ref() == Some(head)
            && nested_now()? == module.nested
            && clean(&dir)?
        {
            return Ok(());
        }
        // By commit rather than with `git submodule update`, which would follow
        // an index that could not be restored.
        let nested = module.nested.iter();
        let nested = nested.map(|(path, head)| (self.root.join(path), head));
        for (dir, head) in std::iter::once((dir, head)).chain(nested) {
            if !is_checked_out(&dir) {
                bail!("{} is not checked out anymore", dir.display());
            }
            if hidden {
                // Without an index, every file is checked out anew.
                read(git(&dir).args(["read-tree", "--empty"]))?;
            }
            // Its parent can record another commit than it had.
            read(git(&dir).args(["checkout", "--quiet", "--force", "--detach", &head.commit]))?;
            // It was clean before, so whatever is left came from the run. The
            // second --force is for a repository, such as a submodule that
            // only the new commit has.
            read(git(&dir).args(["clean", "--quiet", "--force", "--force", "-d"]))?;
            head.back_to_branch(&dir)?;
        }
        // The ones the run checked out for the first time. An outer one takes those in it along.
        for (path, _) in nested_now()? {
            if module.nested.iter().any(|(known, _)| *known == path) {
                continue;
            }
            let parents = module.nested.iter().map(|(known, _)| known.as_path());
            let parents = parents.chain([Path::new(&module.path)]);
            let parent = parents
                .filter(|parent| path.starts_with(parent))
                .max_by_key(|parent| parent.components().count());
            let Some(parent) = parent else { continue };
            let args = ["submodule", "--quiet", "deinit", "--force", "--"];
            let parent_dir = self.root.join(parent);
            if is_checked_out(&self.root.join(&path)) {
                let path = literal(path_text(path.strip_prefix(parent)?)?);
                read(git(&parent_dir).args(args).arg(path))?;
            }
        }
        Ok(())
    }
}

/// Whether an index in the submodule at `root/path`, or in one inside it, marks
/// a file assume-unchanged or skip-worktree: `git status` misses edits of it.
fn hides_changes(root: &Path, path: &Path) -> Result<bool> {
    let mut nested = vec![];
    read_nested(root, path, &mut nested)?;
    let nested = nested.iter().map(|(path, _)| path.as_path());
    for path in std::iter::once(path).chain(nested) {
        let mut cmd = git(&root.join(path));
        let mut list = output(cmd.args(["ls-files", "-v", "-z"]))?;
        let found = std::mem::take(&mut list.stdout)
            .split(|byte| *byte == 0)
            .filter_map(|entry| entry.first())
            .any(|tag| tag.is_ascii_lowercase() || *tag == b'S');
        text(&mut cmd, list)?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the submodule in `dir` is checked out. Without a `.git` of its own,
/// git would take the repository around it.
fn is_checked_out(dir: &Path) -> bool {
    dir.join(".git").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const C: &str = "3333333333333333333333333333333333333333";

    #[test]
    fn recovery_commands_name_only_the_submodules() {
        let module = |path: &str, checked_out: bool| Checkout {
            path: path.into(),
            from: A.into(),
            to: B.into(),
            head: checked_out.then(|| Head {
                commit: A.into(),
                branch: None,
            }),
            nested: vec![],
            hides: false,
            configs: vec![],
        };
        let checkouts = Checkouts {
            root: "/my repo".into(),
            modules: vec![module("a b", true), module("c", false)],
        };
        assert_eq!(
            checkouts.update_command(),
            "git -C '/my repo' submodule update --checkout --recursive -- ':(literal)a b'"
        );
        assert_eq!(
            checkouts.unstage_command(),
            format!(
                "git -C '/my repo' update-index --cacheinfo '160000,{A},a b' --cacheinfo 160000,{A},c"
            )
        );
        let left = checkouts.left_moved().unwrap();
        assert!(left.contains("new commits: a b, c."), "{left}");
        assert!(left.ends_with("-- ':(literal)a b'`"), "{left}");
        let none = Checkouts {
            root: "/".into(),
            modules: vec![],
        };
        assert_eq!(none.left_moved(), None);
    }

    #[test]
    fn modules_are_the_ones_with_a_gitlink() {
        let index = format!(
            "100644 {B} 0\t.gitmodules\0160000 {A} 0\ttest/bats\0160000 {A} 0\tother\0160000 {A} 0\tleft\0160000 {A} 0\t../up\0"
        );
        let config = "submodule.test/bats.path\ntest/bats\0\
            submodule.test/bats.url\nhttps://github.com/bats-core/bats-core.git\0\
            submodule.v1.2.path\nother\0submodule.v1.2.url\n../o.git\0submodule.v1.2.branch\nmain\0\
            submodule.gone.path\ngone\0submodule.gone.url\n../g.git\0\
            submodule.left.path\nleft\0submodule.left.url\n../l.git\0submodule.left.update\nnone\0\
            submodule.up.path\n../up\0submodule.up.url\n../u.git\0";
        let found = modules(config, &gitlinks(&index));
        assert_eq!(
            found,
            [
                Module {
                    name: "test/bats".into(),
                    path: "test/bats".into(),
                    url: "https://github.com/bats-core/bats-core.git".into(),
                    branch: None,
                    commit: A.into(),
                },
                Module {
                    name: "v1.2".into(),
                    path: "other".into(),
                    url: "../o.git".into(),
                    branch: Some("main".into()),
                    commit: A.into(),
                },
            ]
        );
    }

    #[test]
    fn a_commit_on_a_version_tag_stays_on_tags() {
        let peeled = "^{}";
        let refs = Refs::parse(&format!(
            "{C}\tHEAD\n{B}\trefs/tags/v1.9.0\n{A}\trefs/tags/v1.9.0{peeled}\n{A}\trefs/tags/v1\n\
             {A}\trefs/tags/stable\n{B}\trefs/tags/v1.10.0\n{C}\trefs/tags/v1.11.0-rc1\n\
             {C}\trefs/tags/v2.0.0\n{C}\trefs/tags/release-3.0.0\n{C}\trefs/tags/v1.12\n"
        ));
        // The tag's commit counts, not the object an annotated one has.
        assert_eq!(refs.tag_at(A), Some("v1.9.0"));
        assert_eq!(refs.tag_at(&"4".repeat(40)), None);
        let names = |bump| {
            let tags = refs.newer_tags("v1.9.0", bump);
            tags.into_iter().map(|(tag, _)| tag).collect_vec()
        };
        assert_eq!(names(false), ["v1.10.0"]);
        assert_eq!(names(true), ["v2.0.0", "v1.10.0"]);
        // Two for one commit: the greater number, not the greater text.
        let refs = Refs::parse(&format!(
            "{A}\trefs/tags/v1.9.0\n{A}\trefs/tags/v1.10.0\n{A}\trefs/tags/v2\n"
        ));
        assert_eq!(refs.tag_at(A), Some("v1.10.0"));
        assert!(refs.newer_tags("v1.10.0", true).is_empty());
    }

    #[test]
    fn a_new_leading_number_is_breaking() {
        for (from, to, breaking) in [
            ("v1.2.3", "v1.3.0", false),
            ("v1.2.3", "v2.0.0", true),
            ("v0.3.0", "v0.3.1", false),
            ("v0.3.0", "v0.4.0", true),
            ("7", "8", true),
        ] {
            let parts = |tag| series(tag).unwrap().1;
            assert_eq!(
                is_breaking(&parts(from), &parts(to)),
                breaking,
                "{from} {to}"
            );
        }
        for tag in ["nightly", "v1.0-rc1", "v1..2", "v1.", ""] {
            assert_eq!(series(tag), None, "{tag}");
        }
    }

    #[test]
    fn relative_urls_start_from_the_origin() {
        let resolve = |origin: &str, url: &str| Origin(Some(origin.into())).resolve(url).ok();
        for (origin, url, expected) in [
            ("https://h/a/b.git", "../c.git", "https://h/a/c.git"),
            ("https://h/a/b.git/", "../../d/c.git", "https://h/d/c.git"),
            ("https://h/a/b.git", "./c.git", "https://h/a/b.git/c.git"),
            ("git@h:a/b.git", "../c.git", "git@h:a/c.git"),
            ("git@h:b.git", "../c.git", "git@h:c.git"),
            ("https://h/a/b.git", "https://x/c.git", "https://x/c.git"),
        ] {
            assert_eq!(
                resolve(origin, url).as_deref(),
                Some(expected),
                "{origin} {url}"
            );
        }
        for url in ["../../c.git", "../../../c.git", "../../../../c.git"] {
            assert_eq!(resolve("https://h/a.git", url), None, "{url}");
        }
        // The port is no part of the path, so this gets to no other host.
        let port = resolve("https://h:80/a.git", "../../1@x/c.git");
        assert_eq!(port, None);
        assert_eq!(resolve("git@h:a/b.git", "../../../c.git"), None);
        assert!(Origin(None).resolve("../c.git").is_err());
    }

    #[test]
    fn only_plain_github_addresses_get_links() {
        for url in [
            "https://github.com/o/r.git",
            "https://github.com/o/r/",
            "git@github.com:o/r.git",
        ] {
            assert_eq!(github_name(url).as_deref(), Some("o/r"));
        }
        for url in [
            "https://example.com/o/r",
            "https://github.com/o/r/s",
            "https://github.com/o/r)](x",
            "https://user:pw@github.com/o/r",
            "https://github.com/../r",
        ] {
            assert_eq!(github_name(url), None, "{url}");
        }
    }
}
