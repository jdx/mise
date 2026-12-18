//! `mise upgrade --pr` with `[upgrade_prs]` in mise.toml: one pull request per
//! group instead of one for everything.
//!
//! Groups are matched in the order they are written, and a tool or package
//! belongs to the first group whose globs match it, so a later catch-all group
//! (`cargo = ["*"]`) gets only what the groups before it left. Each group then
//! runs through the same publisher as a plain `mise upgrade --pr`, from the
//! checkout as it was, on a branch of its own: a group with nothing left to
//! update closes its stale pull request, and a branch someone else pushed to
//! is left alone.
//!
//! A group with `breaking = "separate"` opens a pull request of its own for
//! each package update its provider calls breaking. Tools are never split:
//! which tool version is a breaking one is the backend's business.
//!
//! A group with `dir` runs in a child mise started in that directory, so it
//! sees that directory's config, tools and lockfiles as a run there would.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use eyre::{Result, WrapErr, bail, eyre};
use globset::{Glob, GlobSet, GlobSetBuilder};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use mise_config::upgrade_prs::{Breaking, GROUP_NAME_PATTERN, UpgradePrGroup, UpgradePrsConfig};
use serde::{Deserialize, Serialize};

use super::deps::upgrade as deps_upgrade;
use super::deps::upgrade::group::{Package, Request, Selection};
use crate::args::ToolArg;
use crate::config::{Config, Settings};
use crate::toolset::{ConfigScope, ToolsetBuilder};

/// `[upgrade_prs]` from the closest config that has it, and the directory
/// that config applies to: a group's `dir` is relative to it.
pub(super) struct Declared {
    root: PathBuf,
    config: UpgradePrsConfig,
}

/// The closest config's `[upgrade_prs]`, if any config has one.
pub(super) fn declared(config: &Config) -> Option<Declared> {
    config.config_files.values().find_map(|cf| {
        cf.upgrade_prs_config().map(|config| Declared {
            root: cf.config_root(),
            config,
        })
    })
}

/// What the command line asks of a grouped run.
pub(super) struct Args {
    /// Globs of the groups to run; every group when empty.
    pub groups: Vec<String>,
    pub base: Option<String>,
    pub dry_run: bool,
    pub json: bool,
}

/// What a group takes, as the matcher decided.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Claims {
    tools: Vec<String>,
    providers: IndexMap<String, Selection>,
}

/// What groups at one directory can take: the tools its config declares, and
/// each provider's package names, or None for a provider a group takes whole.
#[derive(Debug, Default)]
struct Universe {
    tools: Vec<String>,
    providers: BTreeMap<String, Option<BTreeSet<String>>>,
    /// Providers whose names could not be listed, with why. The groups that
    /// name one fail, and the others still run.
    failed: BTreeMap<String, String>,
}

fn globs(group: &str, key: &str, patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(
            Glob::new(pattern)
                .wrap_err_with(|| format!("[upgrade_prs.groups.{group}] {key}: {pattern:?}"))?,
        );
    }
    Ok(set.build()?)
}

/// Matches tools and packages to `groups`, in order: each goes to the first
/// group that matches it. A group that takes all of a provider's packages
/// before any other group took one gets [`Selection::All`], which lets the
/// provider update its lockfile as a whole.
fn claim(groups: &[(&str, &UpgradePrGroup)], universe: &Universe) -> Result<Vec<Claims>> {
    let mut taken_tools = BTreeSet::new();
    let mut taken: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut taken_whole = BTreeSet::new();
    let mut result = vec![];
    for (name, group) in groups {
        let mut claims = Claims::default();
        if !group.tools.is_empty() {
            let include = globs(name, "tools", &group.tools)?;
            let exclude = globs(name, "exclude_tools", &group.exclude_tools)?;
            for tool in &universe.tools {
                if include.is_match(tool) && !exclude.is_match(tool) && taken_tools.insert(tool) {
                    claims.tools.push(tool.clone());
                }
            }
        }
        for (provider, patterns) in &group.providers {
            let set = globs(name, provider, patterns)?;
            if universe.failed.contains_key(provider) {
                continue;
            }
            match universe.providers.get(provider) {
                Some(Some(names)) => {
                    let earlier = taken.entry(provider.as_str()).or_default();
                    let untouched = earlier.is_empty();
                    let matched = names
                        .iter()
                        .filter(|name| set.is_match(name.as_str()) && !earlier.contains(*name))
                        .cloned()
                        .collect_vec();
                    earlier.extend(matched.iter().cloned());
                    if matched.is_empty() {
                        continue;
                    }
                    let selection = if untouched && matched.len() == names.len() {
                        Selection::All
                    } else {
                        Selection::Only(matched)
                    };
                    claims.providers.insert(provider.clone(), selection);
                }
                _ => {
                    if !patterns.iter().any(|p| p == "*") {
                        bail!(
                            "[upgrade_prs.groups.{name}] {provider}: this provider has no package names to match here, so a group takes it whole with [\"*\"]"
                        );
                    }
                    if taken_whole.insert(provider.as_str()) {
                        claims.providers.insert(provider.clone(), Selection::All);
                    }
                }
            }
        }
        result.push(claims);
    }
    Ok(result)
}

/// `name` as a part of a branch name: anything but letters, digits, `.`,
/// `_` and `-` becomes `-`, as `@types/node` becomes `types-node`.
fn branch_part(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    replaced
        .split('-')
        .filter(|part| !part.is_empty())
        .join("-")
        .trim_matches('.')
        .to_string()
}

/// A group's planned packages, split by whether they get a pull request of
/// their own.
#[derive(Debug, Default)]
struct Split {
    /// The breaking updates, by the branch each goes to, as (provider, package).
    separate: IndexMap<String, Vec<(String, String)>>,
    /// The packages that stay in the group's own pull request, by provider.
    together: IndexMap<String, Vec<String>>,
}

/// Splits a group's planned `packages` by `breaking`.
fn split_breaking(branch: &str, breaking: Breaking, packages: &[Package]) -> Split {
    let Split {
        mut separate,
        mut together,
    } = Split::default();
    for package in packages {
        if breaking == Breaking::Separate && package.breaking {
            let pair = (package.provider.clone(), package.name.clone());
            let entry = separate
                .entry(format!("{branch}-{}", branch_part(&package.name)))
                .or_default();
            if !entry.contains(&pair) {
                entry.push(pair);
            }
        } else {
            let names = together.entry(package.provider.clone()).or_default();
            if !names.contains(&package.name) {
                names.push(package.name.clone());
            }
        }
    }
    // A package with a breaking update somewhere moves as a whole.
    for (_, names) in &mut together {
        names.retain(|name| {
            !separate
                .values()
                .flatten()
                .any(|(_, breaking)| breaking == name)
        });
    }
    Split { separate, together }
}

/// One pull request: a group's, or one of its breaking updates.
struct Job {
    branch: String,
    title: Option<String>,
    tools: Vec<String>,
    packages: Vec<Package>,
    upgrades: deps_upgrade::Upgrades,
}

/// A planned pull request, as `--dry-run` shows it.
#[derive(Debug, Serialize, Deserialize)]
struct Report {
    group: String,
    branch: String,
    dir: String,
    tools: Vec<String>,
    packages: Vec<Package>,
}

/// What every group at this directory shares.
struct Context<'a> {
    args: &'a Args,
    config: &'a UpgradePrsConfig,
    dir: String,
    /// Every tool the config here resolves, which a group that does not take
    /// one leaves out.
    all_tools: Vec<String>,
    /// The first group to take a tool, which also moves `[skills]`.
    skills_group: Option<String>,
    /// Every group's branch, which a breaking update's must not be.
    branches: BTreeSet<String>,
}

/// Runs `mise upgrade --pr` once per group of `declared`.
pub(super) async fn run(args: Args, declared: Declared) -> Result<()> {
    Settings::get().ensure_experimental(mise_config::experimental::UPGRADE_PRS.what)?;
    let Declared { root, config } = declared;
    let name_pattern = regex::Regex::new(GROUP_NAME_PATTERN)?;
    for name in config.groups.keys() {
        if !name_pattern.is_match(name) {
            bail!(
                "[upgrade_prs.groups.{name}]: a group name is part of its branch name, so it may only use letters, digits, ., _ and -"
            );
        }
    }
    if config.groups.is_empty() {
        bail!(
            "[upgrade_prs] has no groups; add one such as [upgrade_prs.groups.tools] with tools = [\"*\"]"
        );
    }
    let selected = select(config.groups.keys(), &args.groups)?;
    #[cfg(target_os = "linux")]
    if !args.dry_run {
        mise_util::sandbox::hide_environment_from_children()?;
    }
    let root = canonical(&root);
    let cwd = canonical(&std::env::current_dir()?);
    let dir_of =
        |group: &UpgradePrGroup| canonical(&root.join(group.dir.as_deref().unwrap_or(".")));
    let here = config
        .groups
        .iter()
        .filter(|(_, group)| dir_of(group) == cwd)
        .map(|(name, group)| (name.as_str(), group))
        .collect_vec();
    let branches = config
        .groups
        .keys()
        .map(|name| format!("{}{name}", config.branch_prefix()))
        .collect::<BTreeSet<_>>();
    let mut ctx = Context {
        args: &args,
        config: &config,
        dir: display_dir(&root, &cwd),
        all_tools: vec![],
        skills_group: None,
        branches,
    };
    let mut unlisted = BTreeMap::new();
    let claims = if here
        .iter()
        .any(|(name, _)| selected.iter().any(|s| s == name))
    {
        let (universe, all_tools) = universe(&here).await?;
        ctx.all_tools = all_tools;
        let claims = claim(&here, &universe)?;
        unlisted = universe.failed;
        ctx.skills_group = here
            .iter()
            .zip(&claims)
            .find(|(_, claims)| !claims.tools.is_empty())
            .map(|((name, _), _)| name.to_string());
        here.iter()
            .map(|(name, _)| name.to_string())
            .zip(claims)
            .collect::<BTreeMap<_, _>>()
    } else {
        BTreeMap::new()
    };

    let mut reports = vec![];
    let mut failed = vec![];
    for name in &selected {
        let group = &config.groups[name];
        let dir = dir_of(group);
        let unlisted = group
            .providers
            .keys()
            .find_map(|provider| unlisted.get(provider).map(|err| (provider, err)));
        let result = if let Some((provider, err)) = unlisted {
            Err(eyre!("listing the {provider} packages failed: {err}"))
        } else if dir != cwd {
            run_child(&args, name, &dir)
        } else {
            run_group(&ctx, name, group, &claims[name.as_str()]).await
        };
        match result {
            // A dry run shows each group as it is planned, as a group in
            // another directory does.
            Ok(planned) if !args.json => {
                for report in &planned {
                    print_report(report)?;
                }
            }
            Ok(planned) => reports.extend(planned),
            Err(err) => {
                error!("upgrade group {name}: {err:#}");
                failed.push(name.clone());
            }
        }
    }
    if args.json {
        miseprintln!("{}", serde_json::to_string_pretty(&reports)?);
    }
    if !failed.is_empty() {
        bail!(
            "{} of {} upgrade groups failed: {}",
            failed.len(),
            selected.len(),
            failed.join(", ")
        );
    }
    Ok(())
}

/// The groups whose names match any of `patterns`, in the order they are
/// written; every group without patterns.
fn select<'a>(
    names: impl Iterator<Item = &'a String> + Clone,
    patterns: &[String],
) -> Result<Vec<String>> {
    if patterns.is_empty() {
        return Ok(names.cloned().collect());
    }
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern).wrap_err_with(|| format!("--group {pattern:?}"))?;
        let one = glob.compile_matcher();
        if !names.clone().any(|name| one.is_match(name)) {
            bail!(
                "--group {pattern:?} matches no group in [upgrade_prs]; the groups are {}",
                names.clone().join(", ")
            );
        }
        set.add(glob);
    }
    let set = set.build()?;
    Ok(names.filter(|name| set.is_match(name)).cloned().collect())
}

/// What groups here can take, and every tool the config here resolves.
async fn universe(groups: &[(&str, &UpgradePrGroup)]) -> Result<(Universe, Vec<String>)> {
    let mut universe = Universe::default();
    let mut all_tools = vec![];
    if groups.iter().any(|(_, group)| !group.tools.is_empty()) {
        let config = Config::get().await?;
        let ts = ToolsetBuilder::new()
            .with_scope(ConfigScope::LocalOnly)
            .with_deferred_lazy_resolution_online()
            .build(&config)
            .await?;
        let cwd = canonical(&std::env::current_dir()?);
        let mut tools = IndexSet::new();
        let mut every = IndexSet::new();
        for (_, tv) in ts.list_current_versions() {
            let name = tv.ba().short.clone();
            // Only the config here: a parent directory's tools belong to
            // the groups that run there.
            let here = tv.request.source().path().is_some_and(|path| {
                canonical(&crate::config::config_file::config_root::config_root(path)) == cwd
            });
            if here {
                tools.insert(name.clone());
            }
            every.insert(name);
        }
        universe.tools = tools.into_iter().collect();
        all_tools = every.into_iter().collect();
    }
    let mut referenced: IndexMap<&str, Vec<&Vec<String>>> = IndexMap::new();
    for (_, group) in groups {
        for (provider, patterns) in &group.providers {
            referenced.entry(provider).or_default().push(patterns);
        }
    }
    for (provider, uses) in referenced {
        // One group that takes everything needs no names, which for
        // github-actions would take a full preview.
        let whole = uses.len() == 1 && uses[0].iter().all(|p| p == "*");
        let names = if deps_upgrade::group::by_name(provider) && !whole {
            match deps_upgrade::group::package_names(provider, &[]).await {
                Ok(names) => names,
                Err(err) => {
                    universe
                        .failed
                        .insert(provider.to_string(), format!("{err:#}"));
                    continue;
                }
            }
        } else {
            None
        };
        universe.providers.insert(provider.to_string(), names);
    }
    Ok((universe, all_tools))
}

/// Plans `group` and opens its pull requests, or only reports them in a dry run.
async fn run_group(
    ctx: &Context<'_>,
    name: &str,
    group: &UpgradePrGroup,
    claims: &Claims,
) -> Result<Vec<Report>> {
    let branch = format!("{}{name}", ctx.config.branch_prefix());
    let jobs = plan_group(ctx, name, group, claims, &branch).await?;
    if ctx.args.dry_run {
        return Ok(jobs
            .into_iter()
            .map(|job| Report {
                group: name.to_string(),
                branch: job.branch,
                dir: ctx.dir.clone(),
                tools: job.tools,
                packages: job.packages,
            })
            .collect());
    }
    let live = jobs
        .iter()
        .map(|job| job.branch.clone())
        .collect::<BTreeSet<_>>();
    let mut failed = vec![];
    for job in jobs {
        let job_branch = job.branch.clone();
        if let Err(err) = publish(ctx, name, group, job).await {
            error!("{job_branch}: {err:#}");
            failed.push(job_branch);
        }
    }
    if group.breaking == Breaking::Separate {
        // A breaking update that has since landed, or stopped being one,
        // leaves its branch: a run with nothing on it closes its pull request.
        for stale in remote_split_branches(ctx, &branch)? {
            if live.contains(&stale) {
                continue;
            }
            let job = Job {
                branch: stale.clone(),
                title: None,
                tools: vec![],
                packages: vec![],
                upgrades: Default::default(),
            };
            if let Err(err) = publish(ctx, name, group, job).await {
                error!("{stale}: {err:#}");
                failed.push(stale);
            }
        }
    }
    if !failed.is_empty() {
        bail!("could not update {}", failed.join(", "));
    }
    Ok(vec![])
}

/// The remote branches of `branch`'s breaking updates: those that start with
/// it and a `-`, unless they are another group's, or start with a longer
/// group branch that owns them.
fn remote_split_branches(ctx: &Context<'_>, branch: &str) -> Result<Vec<String>> {
    let prefix = format!("{branch}-");
    Ok(super::upgrade_pr::remote_branches(&prefix)?
        .into_iter()
        .filter(|name| {
            !ctx.branches.contains(name)
                && !ctx.branches.iter().any(|other| {
                    other.len() > branch.len() && name.starts_with(&format!("{other}-"))
                })
        })
        .collect())
}

/// The pull requests `group` opens: its own, and one for each breaking
/// update it separates.
async fn plan_group(
    ctx: &Context<'_>,
    name: &str,
    group: &UpgradePrGroup,
    claims: &Claims,
    branch: &str,
) -> Result<Vec<Job>> {
    let request = |provider: &str, selection: Selection| Request {
        provider: provider.to_string(),
        selection,
        bump: group.bump,
        minimum_release_age: group
            .minimum_release_age
            .clone()
            .or_else(|| ctx.config.minimum_release_age.clone()),
        age_exclude: group.age_exclude.clone(),
        exclude_paths: group.exclude_paths.iter().map(PathBuf::from).collect(),
        dry_run: ctx.args.dry_run,
    };
    let mut main = Job {
        branch: branch.to_string(),
        title: None,
        tools: claims.tools.clone(),
        packages: vec![],
        upgrades: Default::default(),
    };
    let mut splits: IndexMap<String, Job> = IndexMap::new();
    for (provider, selection) in &claims.providers {
        let plan = deps_upgrade::group::plan(&request(provider, selection.clone()))
            .await
            .wrap_err_with(|| format!("planning {provider}"))?;
        let Split { separate, together } = split_breaking(branch, group.breaking, &plan.packages);
        if separate.is_empty() {
            main.packages.extend(plan.packages);
            main.upgrades.extend(plan.upgrades);
            continue;
        }
        // Plan again without the breaking updates, then each on its own.
        let rest = together.get(provider.as_str()).cloned().unwrap_or_default();
        let plan = deps_upgrade::group::plan(&request(provider, Selection::Only(rest))).await?;
        main.packages.extend(plan.packages);
        main.upgrades.extend(plan.upgrades);
        for (split, packages) in separate {
            if ctx.branches.contains(&split) {
                bail!(
                    "the breaking update of {} would go to {split}, which is another group's branch; rename one of them",
                    packages[0].1
                );
            }
            let job = splits.entry(split.clone()).or_insert_with(|| Job {
                branch: split,
                title: None,
                tools: vec![],
                packages: vec![],
                upgrades: Default::default(),
            });
            for (provider, package) in packages {
                let plan = deps_upgrade::group::plan(&request(
                    &provider,
                    Selection::Only(vec![package.clone()]),
                ))
                .await?;
                job.packages.extend(plan.packages);
                job.upgrades.extend(plan.upgrades);
            }
        }
    }
    main.title = match (main.tools.is_empty(), main.packages.is_empty()) {
        // The publisher names the tools it upgraded.
        (false, true) => None,
        (true, _) => Some(format!("Update {name} dependencies")),
        (false, false) => Some(format!("Upgrade {name} tools and dependencies")),
    };
    for job in splits.values_mut() {
        job.title = match job.packages.as_slice() {
            [package] => Some(match (&package.to, package.provider.as_str()) {
                // A requirement reads well in a title; a pinned digest does not.
                (Some(to), "cargo" | "npm") => format!("Update {} to {to}", package.name),
                _ => format!("Update {}", package.name),
            }),
            _ => Some(format!("Update {} breaking dependencies", name)),
        };
    }
    Ok(std::iter::once(main).chain(splits.into_values()).collect())
}

/// Opens or updates `job`'s pull request, or closes it once it is stale.
async fn publish(ctx: &Context<'_>, name: &str, group: &UpgradePrGroup, job: Job) -> Result<()> {
    let tools = !job.tools.is_empty();
    let opts = super::upgrade_pr::PrOptions {
        branch: Some(job.branch),
        base: ctx.args.base.clone(),
        verify: group.verify.clone(),
        title: job.title,
        scope: Some(ConfigScope::LocalOnly),
        defer_lazy: true,
        tools,
        upgrades: job.upgrades,
    };
    if !tools {
        return super::upgrade_pr::run(opts, async { Ok(()) }).await;
    }
    let exclude = ctx
        .all_tools
        .iter()
        .filter(|tool| !job.tools.contains(tool))
        .map(|tool| tool.parse::<ToolArg>())
        .collect::<Result<Vec<_>>>()?;
    let upgrade = super::upgrade::Upgrade::for_group(super::upgrade::GroupUpgrade {
        exclude,
        bump: group.bump || group.pin,
        pin: group.pin,
        minimum_release_age: group
            .minimum_release_age
            .clone()
            .or_else(|| ctx.config.minimum_release_age.clone()),
        skills: ctx.skills_group.as_deref() == Some(name),
    });
    super::upgrade_pr::run(opts, Box::pin(upgrade.run_tools())).await
}

/// Runs the group `name` in `dir` through a child mise, which reads that
/// directory's config as a run there would.
fn run_child(args: &Args, name: &str, dir: &Path) -> Result<Vec<Report>> {
    let mut cmd = Command::new(&*crate::env::MISE_BIN);
    cmd.arg("--cd")
        .arg(dir)
        .args(["upgrade", "--pr", "--group", name])
        .envs(crate::env::mise_env_for_child());
    if let Some(base) = &args.base {
        cmd.args(["--pr-base", base]);
    }
    if args.dry_run {
        cmd.arg("--dry-run");
    }
    if !args.json {
        let status = cmd
            .status()
            .wrap_err_with(|| format!("running the {name} group in {}", dir.display()))?;
        if !status.success() {
            bail!("the {name} group failed in {}", dir.display());
        }
        return Ok(vec![]);
    }
    let output = cmd
        .arg("--json")
        .stderr(Stdio::inherit())
        .output()
        .wrap_err_with(|| format!("running the {name} group in {}", dir.display()))?;
    if !output.status.success() {
        bail!("the {name} group failed in {}", dir.display());
    }
    serde_json::from_slice(&output.stdout).map_err(|err| {
        eyre!(
            "reading the {name} group's plan from {}: {err}",
            dir.display()
        )
    })
}

fn print_report(report: &Report) -> Result<()> {
    miseprintln!(
        "{} (group {}, in {})",
        report.branch,
        report.group,
        report.dir
    );
    for tool in &report.tools {
        miseprintln!("  tool {tool}");
    }
    for package in &report.packages {
        let breaking = if package.breaking { " (breaking)" } else { "" };
        match (&package.from, &package.to) {
            (Some(from), Some(to)) => miseprintln!(
                "  {} {} {from} -> {to}{breaking}",
                package.provider,
                package.name
            ),
            _ => miseprintln!("  {} {}", package.provider, package.name),
        }
    }
    if report.tools.is_empty() && report.packages.is_empty() {
        miseprintln!("  nothing to update");
    }
    Ok(())
}

/// `dir` relative to `root`, as `--dry-run` shows it.
fn display_dir(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(path) if path.as_os_str().is_empty() => ".".into(),
        Ok(path) => path.display().to_string(),
        Err(_) => dir.display().to_string(),
    }
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(toml: &str) -> UpgradePrGroup {
        toml::from_str(toml).unwrap()
    }

    fn universe() -> Universe {
        Universe {
            tools: vec!["node".into(), "aube".into(), "python".into()],
            providers: BTreeMap::from([
                (
                    "cargo".into(),
                    Some(BTreeSet::from(
                        ["aube", "aube-lock", "serde", "tokio"].map(String::from),
                    )),
                ),
                ("hex".into(), None),
            ]),
            failed: BTreeMap::new(),
        }
    }

    fn only(names: &[&str]) -> Selection {
        Selection::Only(names.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn the_first_matching_group_claims_a_package() {
        let aube = group(
            r#"
            cargo = ["aube", "aube-*"]
            tools = ["aube"]
            "#,
        );
        let cargo = group(r#"cargo = ["*"]"#);
        let tools = group(r#"tools = ["*"]"#);
        let claims = claim(
            &[("aube", &aube), ("cargo", &cargo), ("tools", &tools)],
            &universe(),
        )
        .unwrap();
        // One group takes both the tool and its crates.
        assert_eq!(claims[0].tools, ["aube"]);
        assert_eq!(claims[0].providers["cargo"], only(&["aube", "aube-lock"]));
        // The catch-all gets only what is left.
        assert_eq!(claims[1].providers["cargo"], only(&["serde", "tokio"]));
        assert!(claims[1].tools.is_empty());
        assert_eq!(claims[2].tools, ["node", "python"]);
        assert!(claims[2].providers.is_empty());
    }

    #[test]
    fn a_group_that_takes_everything_first_takes_it_whole() {
        let cargo = group(r#"cargo = ["*"]"#);
        let later = group(r#"cargo = ["serde"]"#);
        let claims = claim(&[("cargo", &cargo), ("later", &later)], &universe()).unwrap();
        assert_eq!(claims[0].providers["cargo"], Selection::All);
        assert!(claims[1].providers.is_empty());
    }

    #[test]
    fn exclude_tools_leaves_a_tool_to_a_later_group() {
        let first = group(
            r#"
            tools = ["*"]
            exclude_tools = ["node"]
            "#,
        );
        let node = group(r#"tools = ["node"]"#);
        let claims = claim(&[("tools", &first), ("node", &node)], &universe()).unwrap();
        assert_eq!(claims[0].tools, ["aube", "python"]);
        assert_eq!(claims[1].tools, ["node"]);
    }

    #[test]
    fn a_whole_provider_goes_to_the_first_group_with_a_star() {
        let first = group(r#"hex = ["*"]"#);
        let second = group(r#"hex = ["*"]"#);
        let claims = claim(&[("a", &first), ("b", &second)], &universe()).unwrap();
        assert_eq!(claims[0].providers["hex"], Selection::All);
        assert!(claims[1].providers.is_empty());
        let named = group(r#"hex = ["phoenix"]"#);
        let err = claim(&[("named", &named)], &universe()).unwrap_err();
        assert!(err.to_string().contains("takes it whole"), "{err}");
    }

    #[test]
    fn a_provider_that_could_not_be_listed_claims_nothing() {
        let mut universe = universe();
        universe.providers.remove("cargo");
        universe
            .failed
            .insert("cargo".into(), "crates.io is down".into());
        let both = group(
            r#"
            tools = ["node"]
            cargo = ["serde"]
            "#,
        );
        let claims = claim(&[("both", &both)], &universe).unwrap();
        assert_eq!(claims[0].tools, ["node"]);
        assert!(claims[0].providers.is_empty());
    }

    #[test]
    fn invalid_globs_name_the_group() {
        let bad = group(r#"cargo = ["aube-{"]"#);
        let err = claim(&[("bad", &bad)], &universe()).unwrap_err();
        assert!(
            err.to_string().contains("[upgrade_prs.groups.bad] cargo"),
            "{err}"
        );
    }

    fn package(provider: &str, name: &str, breaking: bool) -> Package {
        Package {
            provider: provider.into(),
            name: name.into(),
            from: Some("1".into()),
            to: Some("2".into()),
            breaking,
        }
    }

    #[test]
    fn separate_gives_each_breaking_package_a_branch() {
        let packages = [
            package("cargo", "serde", false),
            package("cargo", "tokio", true),
            package("npm", "@types/node", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-deps", Breaking::Separate, &packages);
        assert_eq!(
            separate.keys().collect_vec(),
            ["mise/upgrade-deps-tokio", "mise/upgrade-deps-types-node"]
        );
        assert_eq!(
            separate["mise/upgrade-deps-types-node"],
            [("npm".to_string(), "@types/node".to_string())]
        );
        assert_eq!(together["cargo"], ["serde"]);
        assert!(!together.contains_key("npm"));
    }

    #[test]
    fn together_keeps_breaking_packages_in_the_group() {
        let packages = [
            package("cargo", "serde", false),
            package("cargo", "tokio", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-cargo", Breaking::Together, &packages);
        assert!(separate.is_empty());
        assert_eq!(together["cargo"], ["serde", "tokio"]);
    }

    #[test]
    fn a_package_breaking_in_one_manifest_moves_as_a_whole() {
        // The same crate in two workspace members, breaking in one.
        let packages = [
            package("cargo", "tokio", false),
            package("cargo", "tokio", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-cargo", Breaking::Separate, &packages);
        assert_eq!(separate.len(), 1);
        assert!(together["cargo"].is_empty());
    }

    #[test]
    fn branch_parts_keep_only_safe_characters() {
        assert_eq!(branch_part("@types/node"), "types-node");
        assert_eq!(branch_part("ghcr.io/jdx/mise"), "ghcr.io-jdx-mise");
        assert_eq!(branch_part("serde_json"), "serde_json");
    }

    #[test]
    fn groups_are_selected_by_glob_in_written_order() {
        let names = ["tools", "cargo-aube", "cargo-usage", "cargo"].map(String::from);
        let picked = select(names.iter(), &["cargo-*".into()]).unwrap();
        assert_eq!(picked, ["cargo-aube", "cargo-usage"]);
        assert_eq!(select(names.iter(), &[]).unwrap().len(), 4);
        assert!(select(names.iter(), &["nope".into()]).is_err());
    }
}
