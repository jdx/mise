//! One dependency provider's share of an `[upgrade_prs]` group: the names its
//! packages are matched by, and the update for the packages a group takes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{OptionExt, Result, WrapErr, bail, err};
use serde::{Deserialize, Serialize};

use super::advisories::ActionAdvisories;
use super::ci::actions;
use super::go_majors::MajorPlan;
use super::known::Known;
use super::limits::Limits;
use super::pins::Pin;
use super::planner::{Planner, Wanted};
use super::{
    DepsUpgrade, Planned, PlannedChange, PlannedEdit, ProjectLock, Upgrades, bump, custom,
    discover, pins, planner, poetry, publishing_token_vars, uv,
};
use crate::config::Config;
use crate::deps::DepsCommand;
use crate::toolset::ToolsetBuilder;

/// Whether `provider` is one of the built-in planners, which leave out the
/// packages `exclude_packages` names themselves, by exact name.
pub(in crate::cli) fn is_planner(provider: &str) -> bool {
    planner::find(provider).is_some()
}

/// Whether `provider` leaves out the files `exclude_paths` names.
pub(in crate::cli) fn excludes_paths(provider: &str) -> bool {
    planner::find(provider).is_some_and(|planner| planner.takes().exclude_path)
}

/// The providers `exclude_paths` applies to, as a message lists them.
pub(in crate::cli) fn excluding_paths() -> String {
    planner::excluding_paths()
}

/// Whether `age_exclude` can exempt a package of `provider`. These look for
/// releases themselves, with one age for all.
pub(in crate::cli) fn exempts_packages(provider: &str) -> bool {
    !matches!(provider, "bundler" | "pip" | "poetry" | "uv")
}

/// Which of a provider's packages a group takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::cli) enum Selection {
    /// Everything the provider updates.
    All,
    /// These packages only.
    Only(Vec<String>),
}

/// How a group updates one provider.
#[derive(Debug, Clone)]
pub(in crate::cli) struct Request {
    pub provider: String,
    pub selection: Selection,
    pub bump: bool,
    pub minimum_release_age: Option<String>,
    pub age_exclude: Vec<String>,
    pub exclude_paths: Vec<PathBuf>,
    /// The packages to leave alone: names of GitHub Actions and Docker images,
    /// and globs for the other providers.
    pub exclude_packages: Vec<String>,
    /// The versions it may take of a cargo or npm package, by a glob of names.
    pub allowed_versions: IndexMap<String, String>,
    /// Whether an action or image that names a tag stays on a tag.
    pub keep_tags: bool,
    pub dry_run: bool,
    /// For a group that separates breaking updates: when a structured
    /// provider applies, it makes only the changes whose `breaking` is this,
    /// since a change it calls otherwise by then belongs on another branch.
    pub breaking: Option<bool>,
    /// The packages whose breaking update has a pull request of its own,
    /// which a cargo group that refreshes its lockfile whole leaves out.
    pub held: Vec<String>,
    /// Whether to take only packages with an advisory that a release fixes.
    pub security: bool,
}

/// A package a group updates, as `mise upgrade --pr --dry-run --json` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::cli) struct Package {
    pub provider: String,
    /// The package, or `*` for a lockfile refreshed as a whole.
    pub name: String,
    /// The file the planner changes it in, relative to the project, where it
    /// plans ahead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// What the planner moves it from and to, where it plans ahead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub breaking: bool,
    /// `from` and `to` as a reader names them, where those are commits or
    /// digests (see `PlannedChange::shown`).
    #[serde(skip)]
    pub shown: Option<(String, String)>,
}

/// What a provider's update for a group changes, and the update itself.
#[derive(Debug, Default)]
pub(in crate::cli) struct ProviderPlan {
    pub packages: Vec<Package>,
    pub upgrades: Upgrades,
    /// For an update for advisories, what it found.
    pub security: Option<Security>,
    /// Why some packages could not be looked up, which the update leaves as they are.
    pub unverified: Vec<String>,
}

/// The packages with an advisory, for an update that takes only those.
#[derive(Debug, Default)]
pub(in crate::cli) struct Security {
    /// The release that fixes each, if one does. All of the provider's, also
    /// those the group does not take.
    pub vulnerable: BTreeMap<String, Option<String>>,
    /// The ones with a fix that the group could take, whatever holds that back.
    pub ours: BTreeSet<String>,
    /// The ones the update is for.
    pub taken: BTreeSet<String>,
    /// Whether some packages could not be looked up.
    pub is_partial: bool,
    /// Why the group leaves the others with a fix out.
    pub limited: BTreeMap<String, &'static str>,
    found: Affected,
}

/// Where the versions with an advisory are.
#[derive(Debug, Default)]
enum Affected {
    #[default]
    Nowhere,
    Lock(Box<ProjectLock>),
    /// In workflows: these are the ones in which the update changes each action. It
    /// cannot fix another one, which is held back, so neither does it wait for that.
    Actions(Vec<actions::Vulnerable>, BTreeSet<(String, PathBuf)>),
    Planned {
        provider: &'static str,
        exclude_paths: Vec<PathBuf>,
        known: Known,
        /// Where the versions are. One of the packages that share one names its
        /// update.
        pins: Vec<Pin>,
    },
}

impl Security {
    /// Whether the files as `read` has them, given their absolute paths, have
    /// `name` only at versions without an advisory or that fix one. One it does not
    /// have counts as unchanged.
    pub(in crate::cli) async fn is_fixed_in(
        &self,
        name: &str,
        read: impl Fn(&Path) -> Option<String>,
    ) -> Result<bool> {
        Ok(match &self.found {
            Affected::Nowhere => false,
            Affected::Lock(lock) => match read(lock.listing()) {
                Some(text) => lock.is_fixed_in(name, &text).await?,
                None => false,
            },
            Affected::Actions(vulnerable, changed) => {
                let changed = changed.iter().filter(|(action, _)| action == name);
                let mut paths = changed.map(|(_, path)| path).peekable();
                if paths.peek().is_none() {
                    return Ok(false);
                }
                let Some(known) = ActionAdvisories::read().await? else {
                    return Ok(false);
                };
                let is_affected = |version: &str| known.is_affected(name, version);
                let is_fixed = |path: &PathBuf| {
                    read(path).is_some_and(|text| {
                        actions::is_fixed_in(name, vulnerable, is_affected, &text)
                    })
                };
                paths.all(is_fixed)
            }
            Affected::Planned {
                provider,
                exclude_paths,
                known,
                ..
            } => {
                let planner = planner::find(provider).wrap_err("no such provider")?;
                let root = std::env::current_dir()?;
                match planner
                    .versions_at(&root, exclude_paths, name, &read)
                    .await?
                {
                    Some(versions) => known.are_fixed(name, versions).await?,
                    None => false,
                }
            }
        })
    }
}

/// Whether mise can look up advisories for `provider`'s packages.
pub(in crate::cli) fn has_advisories(provider: &str) -> bool {
    matches!(
        provider,
        "cargo" | "npm" | "uv" | "bundler" | "go" | "composer" | "nuget" | "github-actions"
    )
}

/// A provider with something to update in a project, for mise's own groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::cli) struct Found {
    pub provider: String,
    /// Whether it can raise requirements, or only refreshes its files.
    pub bump: bool,
    /// Whether it can hold back a release that is too young.
    pub release_age: bool,
}

/// The providers with files in the project at `root`, in the order their
/// groups run: package managers with a manifest and a lockfile, the project's
/// own `[deps.<name>.upgrade]` providers, and the ones that plan ahead.
pub(in crate::cli) async fn found(root: &Path) -> Result<Vec<Found>> {
    find(root, Wanted::Own).await
}

/// The providers `mise deps upgrade --all` runs at `root`: the same ones, and
/// what they update only when named, such as images without a version to pin.
pub(super) async fn found_for_all(root: &Path) -> Result<Vec<Found>> {
    find(root, Wanted::All).await
}

/// Those of the providers `named` by groups that have something to take at `root`,
/// which can be more than mise's own groups do. Other planners are not asked.
pub(in crate::cli) async fn found_by_name(
    root: &Path,
    named: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let found = find(root, Wanted::Named(named)).await?;
    Ok(found.into_iter().map(|found| found.provider).collect())
}

async fn find(root: &Path, wanted: Wanted<'_>) -> Result<Vec<Found>> {
    let config = Config::get().await?;
    let custom = custom::found(&config, root).await?;
    // A project's own provider for a lockfile updates it instead.
    let files = custom.iter().flat_map(|(_, files, _)| files);
    let files = files.filter_map(|file| dunce::canonicalize(file).ok());
    let files: BTreeSet<PathBuf> = files.collect();
    let owned = |file: &Path| dunce::canonicalize(file).is_ok_and(|file| files.contains(&file));
    let mut found = vec![];
    for (provider, manifest, lockfiles) in super::BUILT_IN {
        let lockfile = lockfiles.iter().find(|name| root.join(name).is_file());
        let Some(lockfile) = lockfile.filter(|_| root.join(manifest).is_file()) else {
            continue;
        };
        if owned(&root.join(lockfile)) {
            continue;
        }
        found.push(Found {
            provider: provider.to_string(),
            bump: super::bumps(provider),
            release_age: true,
        });
    }
    // One with a `run` command does as it likes; a `plan` command is told both.
    found.extend(custom.into_iter().map(|(provider, _, plans)| Found {
        provider,
        bump: plans,
        release_age: plans,
    }));
    found.extend(
        planner::found(root, wanted, owned)?
            .into_iter()
            .map(|(name, takes)| Found {
                provider: name.to_string(),
                bump: takes.bump,
                release_age: takes.release_age,
            }),
    );
    Ok(found)
}

/// Whether `provider` is one of mise's own, which [`found`] knows in any
/// directory, and not one that the config of a directory declares.
pub(in crate::cli) fn is_built_in(provider: &str) -> bool {
    custom::is_built_in(provider)
}

/// What the project's Cargo calls its version, when it is one that cannot
/// resolve with a release age. None also when it does not run, which the
/// update itself reports.
pub(in crate::cli) async fn cargo_without_age(root: &Path) -> Result<Option<String>> {
    let (env, remove) = planning_env().await?;
    let cargo = DepsCommand {
        inline: false,
        program: "cargo".into(),
        args: vec![],
        env: Default::default(),
        env_remove: Default::default(),
        cwd: None,
        description: String::new(),
    };
    Ok(super::probe(&cargo, &env, &remove, root, &["--version"])
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|version| !super::resolves_elsewhere(version)))
}

/// The names `provider`'s packages are matched by: what the manifests
/// require for cargo and npm, the modules go.mod requires, the gems
/// Gemfile.lock and the packages uv.lock hold, the images for docker, and the packages with an update
/// for github-actions and, without a bump, for a provider with a `plan`
/// command. None for a provider that updates its files as a whole, which only
/// needs to exist here. `exclude_packages` are left out of the listing, so a
/// github-actions reference that cannot be verified does not stop it.
pub(in crate::cli) async fn package_names(
    provider: &str,
    exclude_paths: &[PathBuf],
    exclude_packages: &[String],
) -> Result<Option<BTreeSet<String>>> {
    // A bump with no release age sees every package a narrower update
    // could move.
    let everything = Request {
        provider: provider.to_string(),
        selection: Selection::All,
        bump: true,
        minimum_release_age: Some("0s".into()),
        age_exclude: vec![],
        exclude_paths: exclude_paths.to_vec(),
        exclude_packages: exclude_packages.to_vec(),
        allowed_versions: IndexMap::new(),
        keep_tags: false,
        dry_run: true,
        breaking: None,
        held: vec![],
        security: false,
    };
    if let Some(planner) = planner::find(provider) {
        let mut opts = options(&everything);
        opts.bump = planner.takes().bump;
        return Ok(Some(planner::names(planner, &opts).await?));
    }
    let mut upgrades = discover(Some(provider), None).await?;
    if let Some(custom) = upgrades.custom.first_mut() {
        return planned_names(custom, false).await;
    }
    let lock = &upgrades.locks[0];
    let read = |path: &Path| {
        std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))
    };
    Ok(match provider {
        // Cargo.lock also holds the crates only other crates require.
        "cargo" => {
            let mut names = lock.dependency_names()?;
            if lock.lockfile.exists() {
                names.extend(locked_names(&read(&lock.lockfile)?)?);
            }
            Some(names)
        }
        "npm" => Some(lock.dependency_names()?),
        "go" => Some(go_modules(&read(&lock.manifest)?)),
        "bundler" => Some(locked_gems(&read(&lock.lockfile)?)),
        "uv" => Some(uv::locked_names(&read(&lock.lockfile)?)?),
        "poetry" => Some(poetry::locked_names(&read(&lock.lockfile)?)?),
        _ => None,
    })
}

/// Every package the project's Cargo or npm lockfile holds, also those
/// [`package_names`] leaves out: the npm packages only other packages require,
/// and the crates from git. None for a provider whose names are all of them.
pub(in crate::cli) async fn every_locked_name(provider: &str) -> Result<Option<BTreeSet<String>>> {
    if !matches!(provider, "cargo" | "npm") {
        return Ok(None);
    }
    let upgrades = discover(Some(provider), None).await?;
    let path = &upgrades.locks[0].lockfile;
    if provider == "cargo" && !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))?;
    let packages = crate::cli::upgrade_pr::lock_changes::all_packages(path, &text)?;
    Ok(Some(packages.into_iter().map(|(name, _)| name).collect()))
}

/// Where each of `provider`'s packages is developed, by name: the
/// `repository` each locked package of that name names in its published
/// manifest, as `cargo metadata` reads it. None for a provider mise cannot
/// ask. A package that names none has "" for its repository.
pub(in crate::cli) async fn source_urls(
    provider: &str,
) -> Result<Option<BTreeMap<String, BTreeSet<String>>>> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<MetadataPackage>,
    }
    #[derive(Deserialize)]
    struct MetadataPackage {
        name: String,
        source: Option<String>,
        repository: Option<String>,
    }
    if provider != "cargo" {
        return Ok(None);
    }
    let upgrades = discover(Some(provider), None).await?;
    let lock = &upgrades.locks[0];
    let (env, remove) = planning_env().await?;
    // The update itself refuses a manifest that is not its workspace's root,
    // whose metadata would describe another workspace.
    let update = lock.workspace_command(&env, &remove)?;
    let mut cmd = tokio::process::Command::new(&update.program);
    // A caller that stops waiting must not leave cargo running.
    cmd.kill_on_drop(true);
    for key in &remove {
        cmd.env_remove(key);
    }
    // --locked: reading where packages come from must not change Cargo.lock.
    let output = cmd
        .envs(&env)
        .envs(&update.env)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            // An optional dependency is a package to update too.
            "--all-features",
            "--manifest-path",
        ])
        .arg(&lock.manifest)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .wrap_err("running cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let metadata: Metadata =
        serde_json::from_slice(&output.stdout).wrap_err("reading cargo metadata")?;
    let mut urls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Workspace members and path dependencies are not published.
    // A copy that names no repository is recorded as "", which no glob
    // matches, so a group does not take it along with a same-named copy.
    for package in metadata.packages.into_iter().filter(|p| p.source.is_some()) {
        let url = package.repository.as_deref().map(normalize_source_url);
        urls.entry(package.name)
            .or_default()
            .insert(url.unwrap_or_default());
    }
    Ok(Some(urls))
}

/// `url` as source_urls globs match it: without a `git+` scheme prefix, a
/// `.git` suffix or a trailing slash.
pub(in crate::cli) fn normalize_source_url(url: &str) -> String {
    // The globs ignore case, and so do these affixes.
    let url = url.trim();
    let url = match url.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("git+") => &url[4..],
        _ => url,
    };
    let url = url.trim_end_matches('/');
    match url.len().checked_sub(4).and_then(|start| url.get(start..)) {
        Some(suffix) if suffix.eq_ignore_ascii_case(".git") => url[..url.len() - 4].to_string(),
        _ => url.to_string(),
    }
}

/// The names a group without `bump` takes `provider`'s packages by, where they
/// are fewer than `package_names`: a later group with `bump` gets the rest.
pub(in crate::cli) async fn refreshable_names(
    provider: &str,
    exclude_paths: &[PathBuf],
) -> Result<Option<BTreeSet<String>>> {
    let Some(planner) = planner::find(provider).filter(|planner| planner.has_bump_only()) else {
        return Ok(None);
    };
    let opts = options(&Request {
        provider: provider.to_string(),
        selection: Selection::All,
        bump: false,
        minimum_release_age: Some("0s".into()),
        age_exclude: vec![],
        exclude_paths: exclude_paths.to_vec(),
        exclude_packages: vec![],
        allowed_versions: IndexMap::new(),
        keep_tags: false,
        dry_run: true,
        breaking: None,
        held: vec![],
        security: false,
    });
    Ok(Some(planner::names(planner, &opts).await?))
}

/// Whether a group without `bump` can take some of `provider`'s packages. Only
/// npm lockfiles are refreshed as a whole; a command of the project's either
/// plans by name or has no names to take.
pub(in crate::cli) fn refreshes_some(provider: &str) -> bool {
    provider != "npm"
}

/// The names a group with `bump` takes `provider`'s packages by, where they
/// differ from `package_names`: the packages a `plan` command updates with a
/// bump. A cargo or npm group with `bump` takes every package, since it also
/// refreshes the ones whose requirement need not change.
pub(in crate::cli) async fn bumpable_names(provider: &str) -> Result<Option<BTreeSet<String>>> {
    if planner::find(provider).is_some() {
        return Ok(None);
    }
    let mut upgrades = discover(Some(provider), None).await?;
    if let Some(custom) = upgrades.custom.first_mut() {
        return planned_names(custom, true).await;
    }
    Ok(None)
}

/// The packages a `plan` command updates, with `bump` or without; None for a
/// provider that updates its files as a whole.
async fn planned_names(
    custom: &mut custom::Provider,
    bump: bool,
) -> Result<Option<BTreeSet<String>>> {
    custom.selection = custom::Selection {
        bump,
        ..Default::default()
    };
    let (env, remove) = planning_env().await?;
    Ok(custom
        .planned(&env, &remove)?
        .map(|changes| changes.into_iter().map(|change| change.name).collect()))
}

/// The crates `lockfile`, a Cargo.lock, holds from a registry.
fn locked_names(lockfile: &str) -> Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<Locked>,
    }
    #[derive(Deserialize)]
    struct Locked {
        name: String,
        source: Option<String>,
    }
    let lock: Lock = toml::from_str(lockfile).wrap_err("reading Cargo.lock")?;
    Ok(lock
        .package
        .into_iter()
        .filter(|package| {
            package.source.as_deref().is_some_and(|source| {
                source.starts_with("registry+") || source.starts_with("sparse+")
            })
        })
        .map(|package| package.name)
        .collect())
}

/// The `cargo update` package specs for `names`: a package Cargo.lock holds
/// at more than one version, such as a parallel release line, is named once
/// per version, and one it holds at the same version from more than one
/// source once per source, which cargo needs to tell them apart.
/// A group takes registry crates: a git copy of the same name is left as it is.
fn cargo_specs(lockfile: &str, names: &[String]) -> Result<Vec<String>> {
    specs(lockfile, names, false)
}

/// As `cargo_specs`, but with the copies of a package from every source.
pub(super) fn all_cargo_specs(lockfile: &str, names: &[String]) -> Result<Vec<String>> {
    specs(lockfile, names, true)
}

fn specs(lockfile: &str, names: &[String], every_source: bool) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<Locked>,
    }
    #[derive(Deserialize)]
    struct Locked {
        name: String,
        version: String,
        source: Option<String>,
    }
    let lock: Lock = toml::from_str(lockfile).wrap_err("reading Cargo.lock")?;
    let mut specs = vec![];
    for name in names {
        let locked = lock
            .package
            .iter()
            .filter(|package| &package.name == name)
            .collect_vec();
        if locked.len() <= 1 {
            specs.push(name.clone());
            continue;
        }
        let versions = locked.iter().map(|package| &package.version).counts();
        let sourced = |version: &String| {
            locked
                .iter()
                .any(|package| &package.version == version && package.source.is_some())
        };
        let registry = |package: &&&Locked| {
            package.source.as_deref().is_some_and(|source| {
                source.starts_with("registry+") || source.starts_with("sparse+")
            })
        };
        let targets = if !every_source && locked.iter().any(|package| registry(&package)) {
            locked.iter().filter(registry).copied().collect_vec()
        } else {
            locked.clone()
        };
        for package in &targets {
            let version = &package.version;
            match &package.source {
                // A git source's fragment is the commit; the spec's is the
                // package.
                Some(source) if versions[version] > 1 => {
                    let source = source.split('#').next().unwrap_or(source);
                    specs.push(format!("{source}#{name}@{version}"));
                }
                // A path package at the same version as one from a source has
                // nothing for `cargo update` to fetch, and its bare spec would
                // be ambiguous.
                None if versions[version] > 1 && sourced(version) => {}
                _ => specs.push(format!("{name}@{version}")),
            }
        }
    }
    Ok(specs.into_iter().unique().collect())
}

/// The modules go.mod requires, in `require` lines and blocks.
fn go_modules(go_mod: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut block = false;
    for line in go_mod.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        let entry = if block {
            if line == ")" {
                block = false;
                continue;
            }
            line
        } else if let Some(rest) = line.strip_prefix("require") {
            let rest = rest.trim();
            if rest == "(" {
                block = true;
                continue;
            }
            rest
        } else {
            continue;
        };
        if let Some(module) = entry.split_whitespace().next().and_then(go_unquote) {
            names.insert(module);
        }
    }
    names
}

/// A go.mod token as Go reads it: a quoted path is a Go string literal,
/// escapes and all, and a backquoted one is raw. None for one Go would reject.
pub(in crate::cli) fn go_unquote(token: &str) -> Option<String> {
    if let Some(raw) = token.strip_prefix('`') {
        return raw.strip_suffix('`').map(str::to_string);
    }
    let Some(quoted) = token.strip_prefix('"') else {
        return Some(token.to_string());
    };
    let quoted = quoted.strip_suffix('"')?;
    let mut bytes = vec![];
    let mut chars = quoted.chars();
    let digits = |chars: &mut std::str::Chars, n: usize, radix: u32| -> Option<u32> {
        let digits = chars.by_ref().take(n).collect::<String>();
        (digits.len() == n).then_some(())?;
        u32::from_str_radix(&digits, radix).ok()
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let escaped = chars.next()?;
        let byte = match escaped {
            'a' => 0x07,
            'b' => 0x08,
            'f' => 0x0c,
            'n' => b'\n',
            'r' => b'\r',
            't' => b'\t',
            'v' => 0x0b,
            '\\' | '"' => escaped as u8,
            'x' => u8::try_from(digits(&mut chars, 2, 16)?).ok()?,
            '0'..='7' => {
                let rest = digits(&mut chars, 2, 8)?;
                u8::try_from(escaped.to_digit(8)? * 64 + rest).ok()?
            }
            'u' | 'U' => {
                let n = if escaped == 'u' { 4 } else { 8 };
                let c = char::from_u32(digits(&mut chars, n, 16)?)?;
                let mut buf = [0; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                continue;
            }
            _ => return None,
        };
        bytes.push(byte);
    }
    String::from_utf8(bytes).ok()
}

/// The gems Gemfile.lock holds: the specs, indented by four spaces, of each
/// source section.
fn locked_gems(lockfile: &str) -> BTreeSet<String> {
    lockfile
        .lines()
        .filter_map(|line| line.strip_prefix("    "))
        .filter(|spec| !spec.starts_with(' '))
        .filter_map(|spec| spec.split([' ', '(']).next())
        .filter(|name| !name.is_empty())
        .map(String::from)
        .collect()
}

/// The environment a provider's own commands plan in: the project's tools and
/// [env], without the token that publishes the pull request.
pub(in crate::cli) async fn planning_env() -> Result<(BTreeMap<String, String>, BTreeSet<String>)> {
    child_env(true).await
}

/// The project's tools and [env], without the token that publishes the pull
/// request when the update is for one.
pub(super) async fn child_env(pr: bool) -> Result<(BTreeMap<String, String>, BTreeSet<String>)> {
    let config = Config::get().await?;
    let ts = ToolsetBuilder::new().build(&config).await?;
    let (mut env, mut remove) = ts.env_with_path_and_removals(&config).await?;
    if pr {
        // A project .npmrc can send a token to its registry.
        for key in publishing_token_vars() {
            env.remove(&key);
            remove.insert(key);
        }
    }
    Ok((env, remove))
}

fn options(req: &Request) -> DepsUpgrade {
    DepsUpgrade {
        provider: Some(req.provider.clone()),
        all: false,
        minimum_release_age: req.minimum_release_age.clone(),
        bump: req.bump,
        package: match &req.selection {
            Selection::All => vec![],
            Selection::Only(names) => names.clone(),
        },
        exclude_path: req.exclude_paths.clone(),
        exclude_package: req.exclude_packages.clone(),
        allowed_version: vec![],
        keep_tags: req.keep_tags,
        security: req.security,
        without_breaking: req.breaking == Some(false),
        // It can be for another provider of the group.
        age_exclude: match exempts_packages(&req.provider) {
            true => req.age_exclude.clone(),
            false => vec![],
        },
        json: false,
        listed: false,
        dry_run: req.dry_run,
        // Keeps the token that publishes the pull request from the tools
        // planning runs, such as arbitre.
        pr: true,
        pr_branch: None,
        pr_base: None,
        pr_verify: None,
        pr_title: None,
    }
}

/// Plans `req`'s update, without writing anything: the packages it moves and
/// the update for a pull request to run. A provider with nothing to move
/// leaves no update.
pub(in crate::cli) async fn plan(req: &Request) -> Result<ProviderPlan> {
    let provider = req.provider.as_str();
    let only = match &req.selection {
        Selection::All => None,
        Selection::Only(names) if names.is_empty() => return Ok(ProviderPlan::default()),
        Selection::Only(names) => Some(names.clone()),
    };
    let planned = |changes: Vec<(PlannedChange, bool)>| {
        changes
            .into_iter()
            .map(|(change, breaking)| Package {
                provider: provider.to_string(),
                path: Some(change.path.to_string_lossy().into_owned()),
                name: change.name,
                from: Some(change.from),
                to: Some(change.to),
                breaking,
                shown: change.shown,
            })
            .collect::<Vec<_>>()
    };
    if req.security && !has_advisories(provider) {
        return Ok(ProviderPlan::default());
    }
    if let Some(planner) = planner::find(provider) {
        let mut opts = options(req);
        let mut security = None;
        if req.security {
            let found = match provider {
                "github-actions" => vulnerable_actions(req, only.as_deref()).await?,
                _ => vulnerable_packages(planner, req, &opts, only.as_deref()).await?,
            };
            opts.package = found.taken.iter().cloned().collect();
            let nothing = opts.package.is_empty();
            security = Some(found);
            if nothing {
                return Ok(ProviderPlan {
                    security,
                    ..Default::default()
                });
            }
        }
        let (changes, edits, unverified) = planner::plan_group(planner, &opts).await?;
        let packages = planned(changes);
        if let Some(found) = &mut security {
            found.keep_planned(&packages)?;
        }
        let upgrades = if packages.is_empty() {
            Upgrades::default()
        } else {
            Upgrades {
                planned: vec![edits],
                ..Default::default()
            }
        };
        return Ok(ProviderPlan {
            packages,
            upgrades,
            security,
            unverified,
        });
    }
    let limits = Limits::new(provider, &req.exclude_packages, &req.allowed_versions)?;
    let limits = std::sync::Arc::new(limits);
    let mut upgrades = discover(Some(provider), req.minimum_release_age.as_deref()).await?;
    for lock in &mut upgrades.locks {
        lock.limits = limits.clone();
        if matches!(lock.provider, "cargo" | "npm" | "go") {
            lock.age_exclude.extend(req.age_exclude.iter().cloned());
        }
    }
    if let Some(custom) = upgrades.custom.first_mut() {
        if custom.refresh().is_some() {
            if req.bump {
                bail!(
                    "the {provider} provider updates its files as a whole, so it cannot bump; take it in a group without bump"
                );
            }
            if only.is_some() {
                bail!(
                    "the {provider} provider updates its files as a whole; a group takes it with [\"*\"]"
                );
            }
            if !limits.is_empty() {
                bail!(
                    "the {provider} provider updates its files as a whole, so it cannot leave packages out"
                );
            }
            return Ok(ProviderPlan {
                packages: vec![whole(provider)],
                upgrades,
                ..Default::default()
            });
        }
        // The pull request applies this selection, and plans it again then.
        custom.selection = custom::Selection {
            bump: req.bump,
            packages: only.unwrap_or_default(),
            json: false,
            breaking: req.breaking,
            limits,
        };
        let (env, remove) = planning_env().await?;
        let planned = custom.planned(&env, &remove)?.unwrap_or_default();
        // The pull request plans again when it applies, after the group's
        // tool upgrade, and takes only the packages planned here: one that
        // appears by then is a later run's, for whichever group claims it.
        if custom.selection.packages.is_empty() {
            custom.selection.packages = planned.iter().map(|c| c.name.clone()).unique().collect();
        }
        let packages = planned
            .into_iter()
            .map(|change| Package {
                provider: provider.to_string(),
                path: Some(change.path),
                name: change.name,
                from: Some(change.from),
                to: Some(change.to),
                breaking: change.breaking,
                shown: None,
            })
            .collect::<Vec<_>>();
        if packages.is_empty() {
            return Ok(ProviderPlan::default());
        }
        return Ok(ProviderPlan {
            packages,
            upgrades,
            ..Default::default()
        });
    }
    let mut lock = upgrades.locks.remove(0);
    if req.security {
        return plan_security(req, lock, only).await;
    }
    // An excluded name can be written another way than the lockfile has it.
    let mut only = only;
    if let Some(names) = &mut only {
        names.retain(|name| !lock.limits.excludes(name));
        if names.is_empty() {
            return Ok(ProviderPlan::default());
        }
    }
    if req.bump {
        if provider == "go" {
            return plan_go_bump(lock, only, req).await;
        }
        if !super::bumps(provider) {
            bail!("bump needs the cargo, npm, go, bundler, uv or poetry provider, not {provider}");
        }
        return plan_bump(provider, lock, only, req).await;
    }
    let packages = match only {
        None if !lock.leave_out_excluded()? => return Ok(ProviderPlan::default()),
        None => vec![whole(provider)],
        Some(names) => {
            if !super::refreshes_by_name(provider) {
                bail!(
                    "the {provider} provider refreshes its lockfile as a whole; give the group bump = true to take some of its packages"
                );
            }
            let specs = match provider {
                "cargo" if lock.lockfile.exists() => {
                    let text = std::fs::read_to_string(&lock.lockfile)
                        .wrap_err_with(|| format!("reading {}", lock.lockfile.display()))?;
                    cargo_specs(&text, &names)?
                }
                _ => names.clone(),
            };
            lock.select(specs)?;
            names
                .into_iter()
                .map(|name| Package {
                    provider: provider.to_string(),
                    path: None,
                    name,
                    from: None,
                    to: None,
                    breaking: false,
                    shown: None,
                })
                .collect()
        }
    };
    Ok(ProviderPlan {
        packages,
        upgrades: Upgrades {
            locks: vec![lock],
            ..Default::default()
        },
        ..Default::default()
    })
}

impl Security {
    /// Leaves out what was found but not planned: `packages` are.
    fn keep_planned(&mut self, packages: &[Package]) -> Result<()> {
        let (pins, why) = match &self.found {
            Affected::Planned { pins, .. } => (
                pins.as_slice(),
                "a requirement, another package or the release age keeps it out, or it is a breaking update, which needs `bump = true`",
            ),
            _ => (
                &[][..],
                "a breaking update needs `bump = true`, and arbitre needs a tag with the full version and a `uses` on a line of its own",
            ),
        };
        let affected: BTreeSet<_> = match &self.found {
            Affected::Planned { known, .. } => known.affected().collect(),
            _ => BTreeSet::new(),
        };
        let moves = |pin: &Pin| {
            packages.iter().any(|package| {
                pin.packages.contains(&package.name)
                    && package.path.as_deref() == pin.path.to_str()
                    && package.from.as_ref() == Some(&pin.version)
            })
        };
        let planned = |name: &String| {
            let mut pins = pins.iter().filter(|pin| pin.packages.contains(name));
            if pins.clone().next().is_none() {
                return packages.iter().any(|package| package.name == *name);
            }
            // Another place can have a version without an advisory.
            pins.any(|pin| affected.contains(&(name.clone(), pin.version.clone())) && moves(pin))
        };
        for name in std::mem::take(&mut self.taken) {
            if planned(&name) {
                self.taken.insert(name);
            } else {
                self.limited.insert(name, why);
            }
        }
        if let Affected::Actions(_, changed) = &mut self.found {
            let root = std::env::current_dir()?;
            changed.extend(packages.iter().filter_map(|package| {
                Some((package.name.clone(), root.join(package.path.as_ref()?)))
            }));
        }
        Ok(())
    }
}

/// The actions with an advisory that a group can take a fix for: `only` these,
/// or all.
async fn vulnerable_actions(req: &Request, only: Option<&[String]>) -> Result<Security> {
    let root = std::env::current_dir()?;
    let (vulnerable, is_complete) = actions::vulnerable(&root).await?;
    let mut found = Security {
        is_partial: !is_complete,
        ..Default::default()
    };
    for action in &vulnerable {
        let name = &action.name;
        // An action can be in use at several versions.
        let fix = found.vulnerable.entry(name.clone()).or_default();
        *fix = fix.take().or_else(|| action.fix.clone());
        if req.exclude_packages.contains(name) {
            let why = "exclude_packages leaves it out";
            found.limited.insert(name.clone(), why);
            continue;
        }
        if only.is_some_and(|only| !only.contains(name)) {
            continue;
        }
        if action.fix.is_some() {
            found.ours.insert(name.clone());
            found.taken.insert(name.clone());
        }
    }
    found.found = Affected::Actions(vulnerable, Default::default());
    Ok(found)
}

/// The same for the packages of another planner.
async fn vulnerable_packages(
    planner: &dyn Planner,
    req: &Request,
    opts: &DepsUpgrade,
    only: Option<&[String]>,
) -> Result<Security> {
    planner::ensure_allowed()?;
    let root = dunce::canonicalize(".")?;
    let in_use = planner.in_use(&root, opts).await?;
    let known = Known::look_up(planner.name(), &in_use).await?;
    let excluded = pins::globs(&req.exclude_packages)?;
    let mut found = Security {
        is_partial: !in_use.is_complete,
        ..Default::default()
    };
    for (name, version) in known.affected() {
        let first = known.fixes_for(name, version).into_iter().next();
        let has_fix = first.is_some();
        // A package can be in use at several versions.
        let fix = found.vulnerable.entry(name.clone()).or_default();
        *fix = fix.take().or_else(|| first.map(|fix| fix.to_string()));
        if excluded.is_match(name) {
            let why = "exclude_packages leaves it out";
            found.limited.insert(name.clone(), why);
            continue;
        }
        if has_fix && only.is_none_or(|only| only.contains(name)) {
            found.ours.insert(name.clone());
            found.taken.insert(name.clone());
        }
    }
    found.found = Affected::Planned {
        provider: planner.name(),
        exclude_paths: req.exclude_paths.clone(),
        known,
        pins: in_use.pins,
    };
    Ok(found)
}

/// Updates the packages with an advisory that a release fixes, and nothing they
/// do not need. A group with `bump` also raises the requirements in the way, for
/// Cargo, npm and Go.
async fn plan_security(
    req: &Request,
    mut lock: ProjectLock,
    only: Option<Vec<String>>,
) -> Result<ProviderPlan> {
    let provider = req.provider.as_str();
    lock.only_vulnerable().await?;
    let mut security = Security {
        is_partial: !lock.fixes.is_complete,
        ..Default::default()
    };
    for name in lock.vulnerable() {
        let fix = lock.fixes_of(&name).next().map(|fix| fix.to_string());
        let has_fix = fix.is_some();
        security.vulnerable.insert(name.clone(), fix);
        if let Some(why) = lock.limited(&name) {
            security.limited.insert(name, why);
            continue;
        }
        if only.as_ref().is_some_and(|only| !only.contains(&name)) {
            continue;
        }
        if has_fix {
            security.ours.insert(name.clone());
            security.taken.insert(name);
        }
    }
    let names = security.taken.iter().cloned().collect_vec();
    security.found = Affected::Lock(Box::new(lock.clone()));
    if names.is_empty() {
        return Ok(ProviderPlan {
            security: Some(security),
            ..Default::default()
        });
    }
    lock.security = Some(security.taken.clone());
    if matches!(provider, "cargo" | "npm") {
        lock.refuse_vulnerable(&names).await?;
    }
    if provider == "go" && req.bump {
        return plan_go_security(req, lock, names, security).await;
    }
    let mut refresh = lock.clone();
    let specs = match provider {
        "cargo" => {
            let text = std::fs::read_to_string(&lock.lockfile)
                .wrap_err_with(|| format!("reading {}", lock.lockfile.display()))?;
            cargo_specs(&text, &names)?
        }
        _ => names.clone(),
    };
    refresh.select(specs)?;
    let mut plan = ProviderPlan {
        packages: names.iter().map(|name| refreshed(provider, name)).collect(),
        upgrades: Upgrades {
            locks: vec![refresh],
            ..Default::default()
        },
        security: Some(security),
        ..Default::default()
    };
    // uv and Bundler look for releases themselves and take the newest, not the one
    // with the fix. What needs a new requirement waits for the group's regular run.
    if req.bump && matches!(provider, "cargo" | "npm") {
        let bumpable = lock.requirement_names()?;
        let names = names.into_iter().filter(|name| bumpable.contains(name));
        let names = names.collect_vec();
        if !names.is_empty() {
            lock.refresh_for_bump();
            let (env, remove) = planning_env().await?;
            lock.workspace_command(&env, &remove)?;
            let bump = lock.plan(&names, &env, &remove).await?;
            add_bump(provider, lock, bump, &mut plan.packages, &mut plan.upgrades)?;
        }
    }
    Ok(plan)
}

/// Moves the modules `names` to the releases that fix their advisories. As in the
/// group's regular update, one in a new major version is a breaking update.
async fn plan_go_security(
    req: &Request,
    lock: ProjectLock,
    names: Vec<String>,
    security: Security,
) -> Result<ProviderPlan> {
    let (env, remove) = planning_env().await?;
    let majors = lock.plan_majors(&names, &env, &remove)?;
    let mut plan = ProviderPlan {
        security: Some(security),
        ..Default::default()
    };
    let moves = |name: &String| majors.majors.iter().any(|major| major.old == *name);
    let names = names.into_iter().filter(|name| !moves(name)).collect_vec();
    // A pull request of its own for a new major version has nothing else in it.
    if req.breaking != Some(true) && !names.is_empty() {
        let mut refresh = lock.clone();
        refresh.within_major = true;
        refresh.select(names.clone())?;
        plan.packages
            .extend(names.iter().map(|name| refreshed("go", name)));
        plan.upgrades.locks.push(refresh);
    }
    plan.add_go_majors(lock, majors);
    Ok(plan)
}

/// A package that is refreshed within its requirement.
fn refreshed(provider: &str, name: &str) -> Package {
    Package {
        name: name.to_string(),
        ..whole(provider)
    }
}

/// Adds what `plan` raises, for `lock`, to what `packages` and `upgrades` have already.
fn add_bump(
    provider: &str,
    mut lock: ProjectLock,
    plan: bump::Plan,
    packages: &mut Vec<Package>,
    upgrades: &mut Upgrades,
) -> Result<()> {
    if plan.changes.is_empty() {
        return Ok(());
    }
    let bumped = plan
        .changes
        .iter()
        .map(|change| change.name.as_str())
        .collect::<BTreeSet<_>>();
    // A package the bump moves is listed with its new requirement.
    packages.retain(|package| !bumped.contains(package.name.as_str()));
    packages.extend(plan.changes.iter().map(|change| Package {
        provider: provider.to_string(),
        path: Some(change.path.to_string_lossy().into_owned()),
        name: change.name.clone(),
        from: Some(change.from.clone()),
        to: Some(change.to.clone()),
        breaking: change.breaking,
        shown: None,
    }));
    lock.refresh_bumped(&plan)?;
    let planned = plan.planned_changes();
    upgrades.planned.push(Planned::bump(lock, plan, planned));
    Ok(())
}

/// A group with `bump` raises the requirements it takes when a release needs
/// it, and refreshes its packages within them, so a release the requirement
/// already allows still arrives: each package it names, or the lockfile whole
/// when it takes the provider whole. npm refreshes its lockfile only whole. A
/// group planned again without its breaking updates gets `*`, the whole
/// lockfile, back in its selection; the others then refresh every locked
/// package but the `held` ones, whose updates are elsewhere.
async fn plan_bump(
    provider: &str,
    lock: ProjectLock,
    only: Option<Vec<String>>,
    req: &Request,
) -> Result<ProviderPlan> {
    let held = &req.held;
    let (whole_refresh, only) = match only {
        None => (true, None),
        Some(names) => (
            names.iter().any(|name| name == "*"),
            Some(names.into_iter().filter(|name| name != "*").collect_vec()),
        ),
    };
    let mut refresh = lock.clone();
    let mut packages = vec![];
    let mut upgrades = Upgrades::default();
    let by_name = super::refreshes_by_name(provider);
    if whole_refresh && !(by_name && !held.is_empty()) {
        if refresh.leave_out_excluded()? {
            packages.push(whole(provider));
        }
    } else if by_name && let Some(names) = only.as_ref() {
        let text = match refresh.lockfile.exists() {
            true => std::fs::read_to_string(&refresh.lockfile)
                .wrap_err_with(|| format!("reading {}", refresh.lockfile.display()))?,
            false => String::new(),
        };
        let locked = match provider {
            "bundler" => locked_gems(&text),
            "uv" => uv::locked_names(&text)?,
            "poetry" => poetry::locked_names(&text)?,
            _ => locked_names(&text)?,
        };
        let names = if whole_refresh {
            locked
                .iter()
                .filter(|name| !held.contains(*name) && !refresh.limits.excludes(name))
                .cloned()
                .collect_vec()
        } else {
            names
                .iter()
                .filter(|name| locked.contains(*name))
                .cloned()
                .collect_vec()
        };
        if !names.is_empty() {
            refresh.select(match provider {
                "cargo" => cargo_specs(&text, &names)?,
                _ => names.clone(),
            })?;
            packages.extend(names.into_iter().map(|name| Package {
                provider: provider.to_string(),
                path: None,
                name,
                from: None,
                to: None,
                breaking: false,
                shown: None,
            }));
        }
    }
    if !packages.is_empty() {
        upgrades.locks.push(refresh);
    }
    // A bump raises only the ranges it knows how to.
    let mut only = match only {
        Some(names) if !names.is_empty() => {
            let bumpable = lock.requirement_names()?;
            Some(
                names
                    .into_iter()
                    .filter(|name| bumpable.contains(name))
                    .collect_vec(),
            )
        }
        Some(_) if whole_refresh => Some(vec![]),
        Some(_) => return Ok(ProviderPlan::default()),
        None => None,
    };
    let mut lock = lock;
    lock.refresh_for_bump();
    while only.as_ref().is_none_or(|names| !names.is_empty()) {
        let (env, remove) = planning_env().await?;
        lock.check_pr_env(&env, &remove)?;
        lock.check_pr_inputs()?;
        lock.workspace_command(&env, &remove)?;
        let plan = lock
            .plan(only.as_deref().unwrap_or_default(), &env, &remove)
            .await?;
        // Bundler, uv and Poetry find releases that fit together, so without the held
        // packages another one can go further than it did next to them.
        let further = plan.changes.iter().filter(|change| change.breaking);
        let further: BTreeSet<_> = further.map(|change| change.name.clone()).collect();
        if matches!(provider, "bundler" | "uv" | "poetry")
            && !held.is_empty()
            && !further.is_empty()
            && let Some(names) = &mut only
        {
            info!(
                "leaving {} for a later run: without {}, the update is a breaking one",
                further.iter().join(", "),
                held.iter().join(", ")
            );
            names.retain(|name| !further.contains(name));
            continue;
        }
        add_bump(provider, lock, plan, &mut packages, &mut upgrades)?;
        break;
    }
    // One that moves only together with another package has no breaking update
    // on its own, but can have another one.
    if req.breaking == Some(true) && !packages.iter().any(|package| package.breaking) {
        for name in packages.iter().map(|package| &package.name).unique() {
            warn!(
                "no breaking update for {name}: it needs another package to move with it, which the group updates in another pull request"
            );
        }
    }
    Ok(ProviderPlan {
        packages,
        upgrades,
        ..Default::default()
    })
}

/// A Go group with `bump` moves modules to new major versions, and updates the
/// others within theirs. As for cargo, `*` in the selection is every module but
/// the `held` ones, which move in pull requests of their own.
async fn plan_go_bump(
    lock: ProjectLock,
    only: Option<Vec<String>>,
    req: &Request,
) -> Result<ProviderPlan> {
    let text = std::fs::read_to_string(&lock.manifest)
        .wrap_err_with(|| format!("reading {}", lock.manifest.display()))?;
    let required = go_modules(&text);
    let whole_refresh = only
        .as_ref()
        .is_none_or(|names| names.iter().any(|n| n == "*"));
    let named = only.as_ref().map(|names| {
        let names = names.iter().filter(|name| required.contains(*name));
        names.cloned().collect_vec()
    });
    let (env, remove) = planning_env().await?;
    let majors = match &named {
        Some(names) if names.is_empty() => Default::default(),
        names => lock.plan_majors(names.as_deref().unwrap_or_default(), &env, &remove)?,
    };
    let changes = majors.changes();
    let mut plan = ProviderPlan::default();
    // A pull request of its own for a new major version has nothing else in it.
    if req.breaking != Some(true) {
        let moves = |name: &String| changes.iter().any(|change| change.name == *name);
        let names = match (whole_refresh, named) {
            (false, Some(names)) => names,
            _ => required.into_iter().collect(),
        };
        let all = names.len();
        let names = names
            .into_iter()
            .filter(|name| !moves(name) && !req.held.contains(name) && !lock.limits.excludes(name))
            .collect_vec();
        if !names.is_empty() {
            let mut refresh = lock.clone();
            refresh.within_major = true;
            if !whole_refresh || names.len() < all {
                refresh.select(names.clone())?;
            }
            plan.upgrades.locks.push(refresh);
            if whole_refresh {
                plan.packages.push(whole("go"));
            } else {
                plan.packages.extend(names.into_iter().map(|name| Package {
                    name,
                    ..whole("go")
                }));
            }
        }
    }
    plan.add_go_majors(lock, majors);
    Ok(plan)
}

impl ProviderPlan {
    /// Adds the new major versions of Go modules that `lock` moves to.
    fn add_go_majors(&mut self, mut lock: ProjectLock, majors: MajorPlan) {
        let changes = majors.changes();
        if changes.is_empty() {
            return;
        }
        self.packages
            .extend(changes.into_iter().map(|change| Package {
                path: Some(change.path.to_string_lossy().into_owned()),
                name: change.name,
                from: Some(change.from),
                to: Some(change.to),
                breaking: change.breaking,
                ..whole("go")
            }));
        lock.selected.clear();
        self.upgrades.planned.push(Planned::majors(lock, majors));
    }
}

/// A lockfile or provider updated as a whole.
fn whole(provider: &str) -> Package {
    Package {
        provider: provider.to_string(),
        path: None,
        name: "*".into(),
        from: None,
        to: None,
        breaking: false,
        shown: None,
    }
}

impl Upgrades {
    /// Adds `other`'s updates to these. Edits planned from the same checkout
    /// go together, so two providers that read or change one file, as docker
    /// and github-actions do a workflow, do not find it changed by the other.
    pub(in crate::cli) fn extend(&mut self, other: Upgrades) -> Result<()> {
        self.locks.extend(other.locks);
        self.custom.extend(other.custom);
        for planned in other.planned {
            let Planned {
                changes,
                edit,
                links,
            } = planned;
            let PlannedEdit::Files(files, gitlinks) = edit else {
                self.planned.push(Planned {
                    changes,
                    edit,
                    links,
                });
                continue;
            };
            let existing = self
                .planned
                .iter_mut()
                .find_map(|planned| match &mut planned.edit {
                    PlannedEdit::Files(existing, existing_gitlinks) => Some((
                        &mut planned.changes,
                        existing,
                        existing_gitlinks,
                        &mut planned.links,
                    )),
                    PlannedEdit::Bump(_) | PlannedEdit::Majors(_) => None,
                });
            match existing {
                Some((existing_changes, existing, existing_gitlinks, existing_links)) => {
                    merge_files(existing, files)?;
                    existing_gitlinks.extend(gitlinks);
                    existing_links.extend(links);
                    existing_changes.extend(changes);
                }
                None => self.planned.push(Planned {
                    links,
                    ..Planned::files(changes, files, gitlinks)
                }),
            }
        }
        Ok(())
    }
}

/// Adds `other`'s (before, after) edits to `into`'s, merging the two changes
/// of a file both edit.
fn merge_files(
    into: &mut BTreeMap<PathBuf, (String, String)>,
    other: BTreeMap<PathBuf, (String, String)>,
) -> Result<()> {
    for (path, (before, after)) in other {
        let Some((was, now)) = into.get_mut(&path) else {
            into.insert(path, (before, after));
            continue;
        };
        if *was != before {
            bail!("{} changed between two updates' plans", path.display());
        }
        if after == before || *now == after {
            continue;
        }
        if now == was {
            *now = after;
            continue;
        }
        *now = diffy::merge(&before, now, &after).map_err(|_| {
            err!(
                "two updates change the same lines of {}; put them in separate groups or upgrade one provider at a time",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn an_action_is_not_fixed_when_no_workflow_was_looked_at() {
        let security = Security {
            found: Affected::Actions(vec![], Default::default()),
            ..Default::default()
        };
        let read = |_: &Path| Some(String::new());
        assert!(!security.is_fixed_in("a/b", read).await.unwrap());
    }

    #[test]
    fn a_package_moves_with_the_one_that_shares_its_version_there() {
        let pin = |version: &str, packages: &[&str]| Pin {
            path: "app.csproj".into(),
            span: 0..1,
            version: version.into(),
            packages: packages.iter().map(|name| name.to_string()).collect(),
        };
        let mut security = Security {
            taken: ["A", "B", "C"].map(String::from).into(),
            found: Affected::Planned {
                provider: "nuget",
                exclude_paths: vec![],
                known: Known::of("NuGet", &[("A", "1.0"), ("B", "2.0"), ("C", "4.0")], &[]),
                // Z also has a version of its own, which is the one that moves. So
                // does C, where it has no advisory.
                pins: vec![
                    pin("1.0", &["A", "Y"]),
                    pin("2.0", &["B", "Z"]),
                    pin("3.0", &["Z"]),
                    pin("4.0", &["C"]),
                    pin("5.0", &["C"]),
                ],
            },
            ..Default::default()
        };
        let moved = |name: &str, from: &str| Package {
            path: Some("app.csproj".into()),
            from: Some(from.into()),
            ..refreshed("nuget", name)
        };
        let packages = [moved("Y", "1.0"), moved("Z", "3.0"), moved("C", "5.0")];
        security.keep_planned(&packages).unwrap();
        assert_eq!(security.taken, ["A".to_string()].into());
        assert!(security.limited.keys().eq(["B", "C"]));
    }

    #[test]
    fn source_urls_drop_git_affixes_in_any_case() {
        for url in [
            "https://github.com/jdx/xx",
            "git+https://github.com/jdx/xx.git",
            "GIT+https://github.com/jdx/xx.GIT/",
            " https://github.com/jdx/xx/ ",
        ] {
            assert_eq!(
                super::normalize_source_url(url),
                "https://github.com/jdx/xx"
            );
        }
        assert_eq!(super::normalize_source_url("é.git"), "é");
        assert_eq!(super::normalize_source_url("git"), "git");
    }

    use super::*;

    #[test]
    fn an_exemption_is_only_for_the_providers_that_have_one() {
        let exempt = |provider: &str| {
            let req = Request {
                provider: provider.into(),
                selection: Selection::All,
                bump: false,
                minimum_release_age: Some("7d".into()),
                age_exclude: vec!["react".into()],
                exclude_paths: vec![],
                exclude_packages: vec![],
                allowed_versions: IndexMap::new(),
                keep_tags: false,
                dry_run: true,
                breaking: None,
                held: vec![],
                security: false,
            };
            options(&req).age_exclude
        };
        assert_eq!(exempt("docker"), ["react"]);
        assert!(exempt("pip").is_empty());
    }

    #[test]
    fn go_mod_requires_lines_and_blocks() {
        let names = go_modules(
            r#"module example.com/app

go 1.22

require github.com/single/one v1.0.0 // indirect
require "example.com/\x6fne" v1.0.0
require `example.com/raw` v1.0.0

require (
	github.com/foo/bar v1.2.3
	golang.org/x/sync v0.7.0 // indirect
	// github.com/commented/out v1.0.0
)

replace github.com/foo/bar => ../bar
"#,
        );
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            [
                "example.com/one",
                "example.com/raw",
                "github.com/foo/bar",
                "github.com/single/one",
                "golang.org/x/sync"
            ]
        );
    }

    #[test]
    fn a_package_locked_twice_is_named_by_version() {
        let lock = r#"
version = 4

[[package]]
name = "serde"
version = "1.0.200"

[[package]]
name = "tera"
version = "1.20.0"

[[package]]
name = "tera"
version = "2.0.1"
"#;
        let names = ["serde", "tera"].map(String::from);
        assert_eq!(
            cargo_specs(lock, &names).unwrap(),
            ["serde", "tera@1.20.0", "tera@2.0.1"]
        );
    }

    #[test]
    fn a_package_locked_twice_at_one_version_is_named_by_source() {
        let lock = r#"
version = 4

[[package]]
name = "foo"
version = "1.2.3"
source = "git+file:///a?branch=main#0123abc"

[[package]]
name = "foo"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
version = "1.2.3"
"#;
        // The git copy is not a registry crate, so it is left as it is.
        assert_eq!(
            cargo_specs(lock, &["foo".to_string()]).unwrap(),
            [
                "registry+https://github.com/rust-lang/crates.io-index#foo@1.2.3",
                "foo@2.0.0"
            ]
        );
        // An update of all but some packages is not a group's choice of crates.
        assert_eq!(
            all_cargo_specs(lock, &["foo".to_string()]).unwrap(),
            [
                "git+file:///a?branch=main#foo@1.2.3",
                "registry+https://github.com/rust-lang/crates.io-index#foo@1.2.3",
                "foo@2.0.0"
            ]
        );
        // `select` takes every spec it makes, and nothing else with a `#`.
        let git_only = lock.replace("registry+https://github.com/rust-lang/crates.io-index", "");
        let git_only = git_only.replace("source = \"\"\n", "");
        assert_eq!(
            cargo_specs(&git_only, &["foo".to_string()]).unwrap(),
            ["git+file:///a?branch=main#foo@1.2.3", "foo@2.0.0"]
        );
        for spec in cargo_specs(lock, &["foo".to_string()])
            .unwrap()
            .into_iter()
            .chain(cargo_specs(&git_only, &["foo".to_string()]).unwrap())
        {
            assert!(super::super::valid_cargo_spec(&spec), "{spec}");
        }
        for spec in [
            "-foo",
            "foo bar",
            "https://x#foo",
            "git+x y#foo",
            "git+x#-foo",
            "",
        ] {
            assert!(!super::super::valid_cargo_spec(spec), "{spec}");
        }
    }

    #[test]
    fn go_strings_unquote_as_go_reads_them() {
        assert_eq!(go_unquote("plain").as_deref(), Some("plain"));
        assert_eq!(
            go_unquote(r#""a\x2fb\u00e9\057""#).as_deref(),
            Some("a/bé/")
        );
        assert_eq!(go_unquote(r#""bad\q""#), None);
        assert_eq!(go_unquote(r#""open"#), None);
    }

    #[test]
    fn gemfile_lock_specs_are_its_gems() {
        let names = locked_gems(
            "GEM
  remote: https://rubygems.org/
  specs:
    nokogiri (1.16.0-x86_64-linux)
      racc (~> 1.4)
    racc (1.7.3)
    rake (13.1.0)

PLATFORMS
  x86_64-linux

DEPENDENCIES
  nokogiri
  rake

BUNDLED WITH
   2.5.4
",
        );
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["nokogiri", "racc", "rake"]
        );
    }

    fn edits(path: &str, before: &str, after: &str) -> BTreeMap<PathBuf, (String, String)> {
        BTreeMap::from([(PathBuf::from(path), (before.into(), after.into()))])
    }

    #[test]
    fn two_updates_of_one_workflow_merge() {
        let before = "image: node:20\nsteps:\n  - uses: actions/checkout@v4\n";
        let docker = "image: node:22\nsteps:\n  - uses: actions/checkout@v4\n";
        let actions = "image: node:20\nsteps:\n  - uses: actions/checkout@v5\n";
        let mut into = edits("ci.yml", before, docker);
        merge_files(&mut into, edits("ci.yml", before, actions)).unwrap();
        assert_eq!(
            into[Path::new("ci.yml")].1,
            "image: node:22\nsteps:\n  - uses: actions/checkout@v5\n"
        );
        // A file one update only reads takes the other's change.
        let mut into = edits("ci.yml", before, before);
        merge_files(&mut into, edits("ci.yml", before, actions)).unwrap();
        assert_eq!(into[Path::new("ci.yml")].1, actions);
        let mut into = edits("ci.yml", before, actions);
        merge_files(&mut into, edits("ci.yml", before, before)).unwrap();
        assert_eq!(into[Path::new("ci.yml")].1, actions);
    }

    #[test]
    fn two_updates_of_one_line_do_not_merge() {
        let before = "image: node:20\n";
        let mut into = edits("ci.yml", before, "image: node:22\n");
        let err = merge_files(&mut into, edits("ci.yml", before, "image: node:21\n")).unwrap_err();
        assert!(err.to_string().contains("separate groups"), "{err}");
    }
}
