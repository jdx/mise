pub(in crate::cli) mod advisories;
mod age;
mod bump;
mod cargo_lock;
mod ci;
mod clauses;
pub(in crate::cli) mod composer;
mod custom;
mod exempt;
mod flakes;
mod gemfile;
mod go;
mod go_imports;
mod go_majors;
mod gradle;
mod msrv;
pub(in crate::cli) use ci::actions::references as action_references;
pub(in crate::cli) use custom::try_upgrade_hook;
pub(in crate::cli) mod group;
mod helm;
mod inputs;
mod known;
pub(in crate::cli) mod limits;
mod maven;
mod nuget;
mod pins;
pub(in crate::cli) mod planner;
mod poetry;
mod python;
mod requirements;
pub(in crate::cli) mod submodules;
mod terraform;
mod tools;
mod uv;
mod uv_ages;
mod xml;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail};

use crate::config::{Config, Settings, SettingsExt};
use crate::deps::{DepsCommand, DepsEngine};
use crate::toolset::ToolsetBuilder;
use limits::Limits;

// A project file can be public within a private checkout. Preserve
// that boundary when package managers and hooks work on copies.
fn private_tempdir() -> Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?)
    }
    #[cfg(not(unix))]
    Ok(tempfile::tempdir()?)
}

/// Refresh project dependencies using built-in or configured upgrade providers
///
/// Select composer explicitly to update composer.lock with the project's
/// Composer 2.7 or newer, without scripts or plugins. Add --bump to raise
/// requirements in composer.json.
/// Select nuget explicitly to update the NuGet packages in project files,
/// Directory.Packages.props, global.json and .NET tool manifests. A
/// packages.lock.json is refreshed with `dotnet restore`. Add --bump for new
/// major versions.
/// Select maven explicitly to update dependencies, BOMs, plugins and parents
/// in pom.xml files. Maven is not run. Add --bump for new major versions.
/// Select gradle explicitly to update version catalogs, the versions written
/// out in build scripts, and the Gradle wrapper. Gradle is not run. Add --bump
/// for new major versions.
/// Select docker explicitly to pin the container images in Dockerfiles,
/// Compose files and GitHub workflows. Add --bump for numeric tags.
/// Select kubernetes explicitly to do the same in Kubernetes manifests, which
/// docker leaves alone, and to update the tags and digests in Kustomize files.
/// Select helm explicitly to update the charts in Chart.yaml and Chart.lock.
/// Select github-actions explicitly to update workflow references with
/// arbitre. Existing actions.lock files also require gh-actions-lock.
/// Select git-submodule explicitly to move submodules to newer commits of
/// their branch, or from one version tag to the next.
/// Select nix explicitly to update the inputs in flake.lock, without Nix.
/// Select terraform explicitly to update .terraform.lock.hcl files here and in
/// subdirectories. Add --bump to raise provider and module constraints in *.tf
/// files. Neither Terraform nor OpenTofu is run.
/// Select pip explicitly to update the versions pinned in requirements files.
/// pip finds the releases for files that you write yourself. pip-compile or uv
/// write theirs again, and uv does so without pip.
/// Use --all to run every provider the project has something for, except
/// kubernetes and pip, whose files can be copies or examples.
/// Configure additional providers with [deps.<name>.upgrade] in mise.toml.
/// List providers in upgrade_providers under [deps] to run those, and no others,
/// when you name none.
/// Looks for each manifest and lockfile together in the current directory.
/// Go updates go.mod and go.sum together, with workspace mode disabled.
/// Bundler, Cargo, Go, Poetry and uv run in the mise environment. The npm provider uses embedded
/// aube for npm, pnpm, Bun, Yarn and aube lockfiles. No external JavaScript
/// package manager is required. This does not install packages or upgrade tools.
///
/// Aube writes npm v3 and pnpm v9 lockfiles. Updating an older lockfile can
/// make it unreadable by older clients such as npm 6.
#[derive(Debug, Clone, Default, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise deps upgrade",
        help = "Update all supported lockfiles here, or what upgrade_providers lists"
    ),
    example(
        "mise deps upgrade npm",
        help = "Update the JavaScript lockfile with embedded aube"
    ),
    example("mise deps upgrade uv", help = "Update only uv.lock"),
    example(
        "mise deps upgrade --all --bump --dry-run",
        help = "Preview updates from every provider the project uses"
    )
)]
pub(super) struct DepsUpgrade {
    /// Update only this provider
    provider: Option<String>,

    /// Run every provider that has something to update in this project
    ///
    /// Covers the lockfiles found without it, custom providers, and the
    /// providers that otherwise have to be named, such as docker,
    /// github-actions and terraform. Leaves out kubernetes and pip, which
    /// still have to be named, since a project can hold manifests and
    /// requirements files that are not its own to update.
    ///
    /// Options apply to the providers that take them: one with nothing to
    /// bump updates as it does without --bump. When a minimum release age is
    /// set, a provider that cannot enforce it is skipped with a warning.
    /// Everything is planned before a file is changed, so an update that
    /// cannot be planned leaves the project as it was.
    ///
    /// Runs them all, whatever upgrade_providers under [deps] lists.
    #[usage(
        long,
        conflicts = [
            "provider",
            "package",
            "exclude_package",
            "allowed_version",
            "age_exclude",
            "json"
        ]
    )]
    all: bool,

    /// Limit updates to releases older than a duration (7d) or published by a date (2026-01-01)
    ///
    /// Uses the age policies of uv, Poetry and embedded aube. Checks new Cargo.lock entries
    /// against crates.io and retries young releases with cargo update --precise.
    /// Goes by the dates of Go's module proxy for Go modules, also those that
    /// other modules require, and holds back a release that needs a younger one.
    #[usage(long)]
    minimum_release_age: Option<String>,

    /// Raise requirements and Terraform constraints, advance Docker tags or allow major GitHub Actions and submodule updates
    ///
    /// Requires an explicit provider, --all, or upgrade_providers under [deps]. With the
    /// last two, providers with nothing to bump update as usual. Keeps bare Cargo requirements, and any in
    /// pyproject.toml and a Gemfile, that already accept the new release. Skips
    /// path, git and, except for Bundler, Poetry, Terraform and uv, complex ranges.
    /// Bundler runs the Gemfile to find the releases, and Poetry and uv can
    /// run the build code of a package that has no wheel, also with --dry-run.
    /// Moves Go modules to new major versions, which have paths of their own,
    /// and changes the imports to match.
    #[usage(long)]
    bump: bool,

    /// Select packages for Bundler, Cargo, Go, Composer, NuGet, Maven, Gradle, Poetry, uv, submodules, Nix inputs, Terraform, planners or --bump (repeatable)
    #[usage(long, value_name = "NAME")]
    package: Vec<String>,

    /// Skip this project-relative file or directory with nuget, maven, gradle, docker, kubernetes, helm, terraform or pip (repeatable)
    #[usage(long, value_name = "PATH")]
    exclude_path: Vec<PathBuf>,

    /// Leave a package, GitHub Action, Docker image, Helm chart, git submodule, Nix flake input, or Terraform provider or module as it is (repeatable)
    ///
    /// A glob for Cargo, npm, Go, Bundler, Composer, NuGet, Maven, Gradle, Poetry, uv and planners, such as `aws-*`, and an
    /// exact name for github-actions, docker, kubernetes, helm, git-submodule, nix
    /// and terraform.
    /// An update that would still move the package, because another one needs a
    /// newer release of it, fails and leaves the lockfile alone. Custom
    /// `run` commands cannot leave a package out. Cargo needs 1.97 or newer.
    #[usage(long, value_name = "NAME")]
    exclude_package: Vec<String>,

    /// Take only releases of a Cargo or npm package within a range, as in 'typescript=<7' (repeatable)
    ///
    /// NAME is a glob, and RANGE is what Cargo or npm calls one. Limits
    /// --bump as well as updates within the requirement. Cargo needs 1.97 or
    /// newer.
    #[usage(long, value_name = "NAME=RANGE")]
    allowed_version: Vec<String>,

    /// Leave an action or image that names a tag on a tag, as mise's own
    /// `[upgrade_prs]` groups do, rather than pin it to a commit or digest.
    #[usage(skip)]
    keep_tags: bool,

    /// Leave a file alone when updating it takes a breaking release of a package
    /// that the plan does not list, as a group that separates those does.
    #[usage(skip)]
    without_breaking: bool,

    /// One of the providers `upgrade_providers` lists: it writes nothing itself,
    /// since the others are planned first.
    #[usage(skip)]
    listed: bool,

    /// Take only the releases that fix an advisory, as an `[upgrade_prs]`
    /// group does on the days its schedule leaves out.
    #[usage(skip)]
    security: bool,

    /// Exempt a crate, npm, Composer, NuGet, Maven or Gradle package, Go module, GitHub Actions repository, Docker image, Helm chart, git submodule, or Terraform provider or module from --minimum-release-age (repeatable)
    #[usage(long, value_name = "NAME")]
    age_exclude: Vec<String>,

    /// Print proposed changes with --dry-run for a planner or --bump
    #[usage(long)]
    json: bool,

    /// Preview changes from planners and print other commands without running them
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Commit the update to a branch and open a pull request for it on GitHub, GitLab, Forgejo or Gitea
    ///
    /// Works with every provider, and with --bump and --package where the
    /// provider accepts them (a custom provider with a `run` command takes
    /// neither). Commits only the files the update is allowed to change
    /// (lockfiles and the files a custom provider declares, plus the manifests
    /// --bump edits, composer.lock, the files nuget, maven, gradle, docker, kubernetes, helm, github-actions and
    /// terraform edit, flake.lock, or the commits git-submodule records) to
    /// the `mise/deps-<provider>` branch, `mise/all-deps` with --all, or
    /// `mise/deps` without a provider (`--pr-branch`), pushes it to the `origin` remote, and opens or updates
    /// a pull request against the current branch (`--pr-base`). A change to any
    /// other tracked file stops the pull request, and new files it does not own
    /// are left out. The package managers and commands it runs do not see the
    /// token variables of GitHub or of the service the project is on, except
    /// for the git commands of git-submodule itself. GitLab's `CI_JOB_TOKEN`
    /// stays, as its package registries need it. The checkout is left as it
    /// was.
    ///
    /// A later run force-pushes the branch and updates the pull request. A run
    /// that changes nothing closes the pull request mise opened once merging it
    /// would change nothing on the base branch, unless the pull request also
    /// carries commits the base lacks. A branch with commits mise did not make,
    /// such as an amend with changed files, is left alone until it is deleted.
    /// An amend that changes only the message is replaced, and so is a clean
    /// merge of the base branch, as GitHub's "Update branch" button makes.
    ///
    /// Needs a clean working tree and a token for the service the project is
    /// on, as `mise upgrade --pr` does. Experimental.
    #[usage(long, conflicts = ["dry_run", "json"])]
    pr: bool,

    /// Branch to push the update to [default: mise/deps-<provider>, mise/all-deps with --all, or mise/deps]
    ///
    /// A custom provider whose name has a slash needs one.
    #[usage(long, requires = "pr", value_name = "BRANCH")]
    pr_branch: Option<String>,

    /// Branch the pull request targets [default: the current branch]
    #[usage(long, requires = "pr", value_name = "BRANCH")]
    pr_base: Option<String>,

    /// Run this task after updating, and open no pull request if it fails
    #[usage(long, requires = "pr", value_name = "TASK")]
    pr_verify: Option<String>,

    /// Title of the pull request and its commit [default: Update <provider> dependencies]
    #[usage(long, requires = "pr", value_name = "TITLE")]
    pr_title: Option<String>,
}

/// What `--pr` turns into a pull request.
struct PrFlags {
    branch: Option<String>,
    base: Option<String>,
    verify: Option<String>,
    title: Option<String>,
}

/// The title of a pull request that updates `provider`, or every provider.
fn default_pr_title(provider: Option<&str>) -> String {
    match provider {
        None => "Update project dependencies".into(),
        Some("cargo") => "Update Cargo dependencies".into(),
        Some(name) => match planner::find(name) {
            Some(planner) => planner.title().into(),
            None => format!("Update {name} dependencies"),
        },
    }
}

impl DepsUpgrade {
    pub(super) async fn run(mut self) -> Result<()> {
        let pr = self.pr.then(|| PrFlags {
            branch: self.pr_branch.take(),
            base: self.pr_base.take(),
            verify: self.pr_verify.take(),
            title: self.pr_title.take(),
        });
        let provider = self.provider.clone();
        let all = self.all;
        let dry_run = self.dry_run;
        // `mise deps --dry-run upgrade --pr` sets dry_run after parsing, past
        // the flag conflict, so check again before anything runs.
        if pr.is_some() && dry_run {
            bail!("--pr cannot be combined with --dry-run");
        }
        if pr.is_some() {
            crate::cli::upgrade_pr::check_job_token()?;
        }
        // Planning runs tools the project picks, such as arbitre. Keep
        // them from reading the token from this process's environment.
        #[cfg(target_os = "linux")]
        if pr.is_some() {
            mise_util::sandbox::hide_environment_from_children()?;
        }
        // Before anything is updated, as it fails on a table this mise cannot read.
        let release_notes = match pr {
            Some(_) => Some(crate::cli::upgrade_groups::release_notes(
                &*Config::get().await?,
            )?),
            None => None,
        };
        // A preview, or a run that already wrote its edits, has nothing left.
        let prepared = match all {
            true => Some(self.prepare_all().await?),
            false => self.prepare().await?,
        };
        let Some(upgrades) = prepared else {
            return Ok(());
        };
        let Some(pr) = pr else {
            return update(&upgrades, dry_run).await;
        };
        let branch = match (pr.branch, &provider) {
            (Some(branch), _) => branch,
            // A slash would nest one provider's branch in another's, and
            // replacing it could name another provider's branch.
            (None, Some(name)) if name.contains('/') => {
                bail!("pass --pr-branch for the {name} provider, whose name has a slash")
            }
            (None, Some(name)) => format!("mise/deps-{name}"),
            // Not `mise/deps-all`, which a custom provider named `all` has.
            (None, None) if all => "mise/all-deps".into(),
            (None, None) => "mise/deps".into(),
        };
        let opts = crate::cli::upgrade_pr::PrOptions {
            branch: Some(branch),
            base: pr.base,
            verify: pr.verify,
            verify_task_only: false,
            title: Some(
                pr.title
                    .unwrap_or_else(|| default_pr_title(provider.as_deref())),
            ),
            subject: None,
            scope: Some(crate::toolset::ConfigScope::LocalOnly),
            defer_lazy: true,
            tools: false,
            same_version: None,
            other_paired_crates: Default::default(),
            task_tools: false,
            upgrades,
            retire: false,
            carries: vec![],
            updates: vec![],
            resolved: false,
            label: None,
            unplanned: false,
            group: None,
            rebase: None,
            only: None,
            fixup_authors: vec![],
            published: Default::default(),
            automerge: false,
            automerge_breaking: false,
            release_notes,
        };
        crate::cli::upgrade_pr::run(&opts, async { Ok(()) })
            .await
            .map(drop)
    }

    /// Plans the update of every provider the project has something for, so
    /// that one that cannot be planned stops the command before any writes.
    async fn prepare_all(self) -> Result<Upgrades> {
        planner::ensure_allowed()?;
        let root = dunce::canonicalize(".")?;
        let has_cutoff = planner::cutoff(&self)?.is_some();
        let mut upgrades = Upgrades::default();
        for found in group::found_for_all(&root).await? {
            let name = found.provider;
            if has_cutoff && !found.release_age {
                warn!(
                    "skipping {name}, which cannot enforce a minimum release age; to update it anyway, run `mise deps upgrade {name} --minimum-release-age 0s`"
                );
                continue;
            }
            let mut one = self.clone();
            one.bump &= found.bump;
            if !group::excludes_paths(&name) {
                one.exclude_path.clear();
            }
            one.provider = Some(name.clone());
            let planned = Box::pin(one.prepare())
                .await
                .wrap_err_with(|| format!("planning {name} updates"))?;
            upgrades.extend(planned.unwrap_or_default())?;
        }
        upgrades.check_custom_files()?;
        upgrades.check_submodule_files()?;
        if self.pr {
            upgrades.check_locked_submodules()?;
        }
        // Custom providers plan again when they run. A preview only does that.
        if !self.dry_run && upgrades.custom.iter().any(|p| p.refresh().is_none()) {
            let (env, remove) = group::child_env(self.pr).await?;
            for provider in &upgrades.custom {
                provider
                    .planned(&env, &remove)
                    .wrap_err_with(|| format!("planning {} updates", provider.name()))?;
            }
        }
        for name in planner::found_only_by_name(&root) {
            info!("--all leaves {name} out; run `mise deps upgrade {name}` to update it");
        }
        Ok(upgrades)
    }

    /// Discovers and plans the update. Returns what is left to run, or
    /// nothing when this was a preview or the update is already written.
    async fn prepare(self) -> Result<Option<Upgrades>> {
        if self.provider.is_none() {
            planner::ensure_allowed()?;
            let config = Config::get().await?;
            let root = dunce::canonicalize(".")?;
            if let Some(names) = custom::listed(&config, &root)? {
                return Box::pin(self.prepare_listed(names)).await;
            }
        }
        self.prepare_one().await
    }

    /// Plans the update of each provider in `names`, as if the command named it,
    /// and puts them together. Nothing is written until all of them are planned. A
    /// package manager or `run` command has no plan, and can still fail later.
    async fn prepare_listed(self, names: Vec<String>) -> Result<Option<Upgrades>> {
        // These are about the packages or the output of one provider.
        let flags = [
            ("--package", !self.package.is_empty()),
            ("--exclude-package", !self.exclude_package.is_empty()),
            ("--exclude-path", !self.exclude_path.is_empty()),
            ("--allowed-version", !self.allowed_version.is_empty()),
            ("--age-exclude", !self.age_exclude.is_empty()),
            ("--json", self.json),
        ];
        if let Some((flag, _)) = flags.iter().find(|(_, given)| *given) {
            bail!("{flag} requires a provider, also when [deps] has upgrade_providers");
        }
        let names: indexmap::IndexSet<String> = names.into_iter().collect();
        let mut upgrades = None;
        for name in &names {
            let one = Self {
                provider: Some(name.clone()),
                listed: true,
                ..self.clone()
            };
            let planned = one
                .prepare_one()
                .await
                .wrap_err_with(|| format!("{name}, from upgrade_providers in [deps]"))?;
            if let Some(planned) = planned {
                upgrades
                    .get_or_insert_with(Upgrades::default)
                    .extend(planned)?;
            }
        }
        if names.is_empty() {
            return Ok(Some(Upgrades::default()));
        }
        if let Some(upgrades) = &mut upgrades {
            upgrades.check_owners()?;
            if self.pr {
                upgrades.check_locked_submodules()?;
            }
            if !self.dry_run && !self.pr {
                let root = dunce::canonicalize(".")?;
                for links in upgrades.planned.iter().filter_map(Planned::gitlinks) {
                    submodules::check_unmoved(&root, links)?;
                }
            }
            if self.dry_run {
                // Their changes have been printed.
                upgrades.planned.clear();
            }
        }
        Ok(upgrades.filter(|upgrades| !self.dry_run || !upgrades.is_empty()))
    }

    /// `prepare` for the provider the command names, or for the detected ones.
    async fn prepare_one(mut self) -> Result<Option<Upgrades>> {
        let planner = self.provider.as_deref().and_then(planner::find);
        if !self.exclude_path.is_empty() && !planner.is_some_and(|p| p.takes().exclude_path) {
            bail!("--exclude-path requires {}", planner::excluding_paths());
        }
        let mut allowed = IndexMap::new();
        for arg in &self.allowed_version {
            let Some((name, range)) = arg.split_once('=') else {
                bail!("--allowed-version takes NAME=RANGE, such as 'typescript=<7', not {arg:?}");
            };
            allowed.insert(name.trim().to_string(), range.trim().to_string());
        }
        if !allowed.is_empty() && !matches!(self.provider.as_deref(), Some("cargo" | "npm")) {
            bail!("--allowed-version requires the cargo or npm provider");
        }
        if let Some(planner) = planner {
            // The other providers in the list can have something to bump.
            if self.listed && !planner.takes().bump {
                self.bump = false;
            }
            if !self.age_exclude.is_empty() && !planner.takes().release_age {
                bail!("--age-exclude does not apply to {}", planner.name());
            }
            // The warning reads the project's config, which can need the network.
            planner::ensure_allowed()?;
            custom::warn_unused(planner.name()).await;
            let planned = planner::run(planner, &self).await?;
            return Ok(planned.map(|planned| Upgrades {
                planned: vec![planned],
                ..Default::default()
            }));
        }
        if self.provider.as_deref().is_some_and(python::names) {
            for name in &mut self.package {
                *name = python::normalize(name);
            }
        }
        let limits = match self.provider.as_deref() {
            Some(provider) => Limits::new(provider, &self.exclude_package, &allowed)?,
            None if !self.exclude_package.is_empty() => {
                bail!("--exclude-package requires a provider")
            }
            None => Limits::default(),
        };
        let limits = std::sync::Arc::new(limits);
        let mut upgrades = discover(
            self.provider.as_deref(),
            self.minimum_release_age.as_deref(),
        )
        .await?;
        let locks = &mut upgrades.locks;
        for lock in locks.iter_mut() {
            lock.limits = limits.clone();
        }
        if !self.age_exclude.is_empty() {
            if !matches!(self.provider.as_deref(), Some("cargo" | "npm" | "go")) {
                bail!("--age-exclude requires the cargo, npm or go provider");
            }
            locks[0].age_exclude.extend(self.age_exclude);
        }
        if self.provider.is_some()
            && let Some(provider) = upgrades.custom.first_mut()
        {
            if provider.refresh().is_some() {
                let bump = self.bump && !self.listed;
                if self.json || bump || !self.package.is_empty() || !limits.is_empty() {
                    bail!(
                        "upgrade.run does not support --json, --bump, --package or --exclude-package"
                    );
                }
            } else {
                if self.json && !self.dry_run {
                    bail!("--json requires --dry-run");
                }
                provider.selection = custom::Selection {
                    bump: self.bump,
                    packages: self.package,
                    json: self.json,
                    breaking: None,
                    limits,
                };
                // It plans again when it applies. A plan that fails has to do so
                // here, before the other providers in the list write anything.
                if self.listed && !self.dry_run {
                    let (env, remove) = group::child_env(self.pr).await?;
                    provider.planned(&env, &remove)?;
                }
            }
            return Ok(Some(upgrades));
        }
        if self.json && !(self.bump && self.dry_run) {
            bail!("--json requires --bump --dry-run");
        }
        // --exclude-package wins over --package.
        let named = !self.package.is_empty();
        let cargo = self.provider.as_deref() == Some("cargo");
        self.package
            .retain(|spec| !limits.excludes(if cargo { cargo_spec_name(spec) } else { spec }));
        if named && self.package.is_empty() {
            if self.json {
                miseprintln!("[]");
            }
            return Ok(self.pr.then(Upgrades::default));
        }
        if self.bump {
            if !self.provider.as_deref().is_some_and(bumps) {
                bail!(
                    "--bump requires --all or the cargo, npm, go, bundler, uv or poetry provider, or upgrade_providers under [deps]"
                )
            }
            let lock = &mut locks[0];
            let go = lock.provider == "go";
            if !go {
                lock.refresh_for_bump();
            }
            // The preview must target a lockfile that the same manager
            // can actually refresh. Check before any registry lookup.
            let config = Config::get().await?;
            let ts = ToolsetBuilder::new().build(&config).await?;
            let (mut env, mut remove) = ts.env_with_path_and_removals(&config).await?;
            // A project .npmrc can send a token to its registry. Keep the
            // token that pushes the pull request out of those lookups.
            if self.pr {
                for key in publishing_token_vars() {
                    env.remove(&key);
                    remove.insert(key);
                }
                lock.check_pr_env(&env, &remove)?;
                lock.check_pr_inputs()?;
            }
            lock.workspace_command(&env, &remove)?;
            let (changes, planned) = if go {
                let plan = lock.plan_majors(&self.package, &env, &remove)?;
                (plan.changes(), Planned::majors(lock.clone(), plan))
            } else {
                let mut plan = lock.plan(&self.package, &env, &remove).await?;
                if !plan.changes.is_empty() {
                    lock.refresh_bumped(&plan)?;
                }
                let planned = plan.planned_changes();
                let changes = std::mem::take(&mut plan.changes);
                (changes, Planned::bump(lock.clone(), plan, planned))
            };
            if self.json {
                miseprintln!("{}", serde_json::to_string(&changes)?);
                return Ok(None);
            }
            for change in &changes {
                miseprintln!("{change}");
            }
            // A preview of several providers also checks that they fit together.
            if self.dry_run && !self.all && !self.listed {
                return Ok(None);
            }
            if changes.is_empty() {
                // A pull request run still looks for its stale pull request.
                return Ok(self.pr.then(Upgrades::default));
            }
            return Ok(Some(Upgrades {
                planned: vec![planned],
                ..Default::default()
            }));
        }
        if !self.package.is_empty() {
            if !self.provider.as_deref().is_some_and(refreshes_by_name) {
                bail!("--package requires cargo, bundler, go, uv, poetry or --bump");
            }
            locks[0].select(self.package)?;
        } else if !limits.is_empty() && !locks[0].leave_out_excluded()? {
            return Ok(self.pr.then(Upgrades::default));
        }
        Ok(Some(upgrades))
    }
}

#[derive(Debug, Clone)]
pub(in crate::cli) struct ProjectLock {
    provider: &'static str,
    manifest: PathBuf,
    pub lockfile: PathBuf,
    age_exclude: BTreeSet<String>,
    /// The releases that need not be older than `cutoff`.
    fixes: std::sync::Arc<advisories::Fixes>,
    cutoff: Option<jiff::Timestamp>,
    /// The packages it updates when it is only for ones with an advisory.
    security: Option<BTreeSet<String>>,
    /// The packages it leaves alone, and the releases it may take of others.
    limits: std::sync::Arc<Limits>,
    /// The Go modules to update, or none for all of them.
    selected: Vec<String>,
    /// Whether Go modules stay within their major version, also those that have
    /// the next one at the same path.
    within_major: bool,
    /// The major versions Go modules move to, in place of the usual update.
    majors: Option<std::sync::Arc<go_majors::MajorPlan>>,
    /// The lockfile of the lookup that raised requirements to a release that need not
    /// be older than `cutoff`, which the update that follows has to take too.
    raised: Option<std::sync::Arc<exempt::Raised>>,
    command: DepsCommand,
}

/// Makes embedded aube's `cmd` resolve only what the manifests need, rather
/// than refresh every package.
fn install_instead_of_update(cmd: &mut DepsCommand) {
    cmd.args[1] = "install".into();
    // Without the packages an update names, which an install would add.
    let mut at = 0;
    cmd.args.retain(|arg| {
        at += 1;
        arg != "--no-save" && (at <= 2 || arg.starts_with('-'))
    });
    cmd.description = cmd
        .description
        .replace("aube update", "aube install")
        .replace(" --no-save", "");
}

/// What a command's description says of the age its releases need.
fn release_cutoff(cutoff: jiff::Timestamp) -> String {
    format!(" (release cutoff {cutoff})")
}

/// The packages, or releases of them, that aube takes at any age.
const AGE_EXCEPTIONS: &str = "AUBE_MINIMUM_RELEASE_AGE_EXCLUDE";
/// The variables aube reads them from, the one that wins first.
const AGE_EXCEPTION_VARS: [&str; 3] = [
    AGE_EXCEPTIONS,
    "NPM_CONFIG_MINIMUM_RELEASE_AGE_EXCLUDE",
    "npm_config_minimum_release_age_exclude",
];

impl ProjectLock {
    /// Refuses variables that have the package manager read other settings than
    /// the ones in the repository, which an update in a pull request goes by.
    fn check_pr_env(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<()> {
        let (name, file) = match self.provider {
            "bundler" => ("BUNDLE_APP_CONFIG", "Gemfile.lock"),
            "uv" => ("UV_CONFIG_FILE", "uv.lock"),
            _ => return Ok(()),
        };
        let inherited = std::env::var_os(name).filter(|_| !remove.contains(name));
        let value = env.get(name).map(Into::into).or(inherited);
        // Bundler takes an empty one for the project's directory.
        if value.is_some_and(|value| self.provider == "bundler" || !value.is_empty()) {
            bail!("unset {name} before updating {file} in a pull request");
        }
        Ok(())
    }

    /// Refuses a project with files that a pull request could not have, before a
    /// package manager that can run code from them does.
    fn check_pr_inputs(&self) -> Result<()> {
        match self.provider {
            "bundler" | "uv" | "poetry" => self.check_committed(),
            _ => Ok(()),
        }
    }

    /// Refresh only the parts that need to move to satisfy new requirements,
    /// as a bump does. Ordinary lockfile maintenance stays separate.
    fn refresh_for_bump(&mut self) {
        let cmd = &mut self.command;
        match self.provider {
            "cargo" => {
                cmd.args.push("--workspace".into());
                cmd.description.push_str(" --workspace");
            }
            "npm" => install_instead_of_update(cmd),
            // These are told which packages the bump raised.
            _ => {}
        }
    }

    /// Has a manager that keeps a locked version while it can take the packages
    /// `plan` raised to their new releases, and leave the others.
    fn refresh_bumped(&mut self, plan: &bump::Plan) -> Result<()> {
        if !matches!(self.provider, "bundler" | "uv" | "poetry") {
            return Ok(());
        }
        let names: BTreeSet<_> = plan.changes.iter().map(|c| c.name.clone()).collect();
        self.select(names.into_iter().collect())?;
        // Bundler also updates what the named gems share with others.
        let conservative = "--conservative";
        if self.provider == "bundler" && !self.command.args.iter().any(|a| a == conservative) {
            self.command.args.push(conservative.into());
            describe(&mut self.command.description, " --conservative");
        }
        Ok(())
    }

    /// Updates only `packages`, for a provider that `refreshes_by_name`, or for npm
    /// the ones with an advisory.
    fn select(&mut self, packages: Vec<String>) -> Result<()> {
        let cmd = &mut self.command;
        if self.provider == "go" {
            cmd.args.truncate(1);
            cmd.description = "go get".to_owned();
        }
        if python::names(self.provider) {
            let mut flags = vec![];
            for package in packages {
                if package.is_empty()
                    || package.starts_with('-')
                    || !package
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    bail!("invalid Python package name {package:?}");
                }
                flags.push(match self.provider {
                    "uv" => format!("--upgrade-package={package}"),
                    _ => package,
                });
            }
            if self.provider == "poetry" {
                describe(&mut cmd.description, &format!(" {}", flags.join(" ")));
                cmd.args.extend(flags);
                return Ok(());
            }
            cmd.description = cmd.description.replace("--upgrade", &flags.join(" "));
            cmd.args.truncate(1);
            cmd.args.extend(flags);
            return Ok(());
        }
        // Bundler also updates what the named gems share with others.
        let conservative =
            self.provider == "bundler" && (self.security.is_some() || !self.limits.is_empty());
        for package in packages {
            if self.provider == "npm" {
                if package.is_empty()
                    || package.starts_with(['-', '.'])
                    || package.contains(|c: char| c.is_whitespace() || c == '=')
                {
                    bail!("invalid package name {package:?}");
                }
                describe(&mut cmd.description, &format!(" {package}"));
                cmd.args.push(package);
                continue;
            }
            if self.provider == "go" {
                if package.starts_with('-')
                    || matches!(package.as_str(), "all" | "std" | "cmd" | "go" | "toolchain")
                    || package.contains("...")
                    || package
                        .split('/')
                        .any(|part| part.is_empty() || matches!(part, "." | ".."))
                    || !package.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~')
                    })
                {
                    bail!("invalid Go module path {package:?}");
                }
                describe(&mut cmd.description, &format!(" {package}@upgrade"));
                cmd.args.push(format!("{package}@upgrade"));
                self.selected.push(package);
                continue;
            }
            if self.provider == "bundler" {
                if package.is_empty()
                    || package.starts_with('-')
                    || !package
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                {
                    bail!("invalid gem name {package:?}");
                }
                describe(&mut cmd.description, &format!(" {package}"));
                cmd.args.push(package);
                continue;
            }
            if !valid_cargo_spec(&package) {
                bail!("invalid Cargo package spec {package:?}");
            }
            cmd.args.push(format!("--package={package}"));
            describe(&mut cmd.description, &format!(" -p {package}"));
        }
        if conservative {
            cmd.args.push("--conservative".into());
            describe(&mut cmd.description, " --conservative");
        }
        if self.provider == "go"
            && let Some(cutoff) = self.cutoff
        {
            cmd.description.push_str(&release_cutoff(cutoff));
        }
        Ok(())
    }

    /// The current Cargo.lock, if Cargo accepts it for the manifests as they are.
    /// It is asked before the update, and `--locked` keeps it from writing.
    ///
    /// The answer is only about these contents: compare them with the lockfile
    /// to keep, as something else can write the file meanwhile.
    fn accepted_cargo_lock(
        &self,
        cmd: &DepsCommand,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<Option<String>> {
        let contents = std::fs::read_to_string(&self.lockfile)?;
        let root = self.manifest.parent().expect("absolute manifest path");
        let args = ["update", "--workspace", "--locked"];
        // The user's config can send Cargo to another lockfile. The path is
        // relative to `root` because Cargo refuses one with braces in it.
        let mut cmd = cmd.clone();
        cmd.env
            .insert("CARGO_RESOLVER_LOCKFILE_PATH".into(), "Cargo.lock".into());
        match probe(&cmd, env, remove, root, &args) {
            Ok(output) if output.status.success() => return Ok(Some(contents)),
            Ok(output) => debug!(
                "Cargo.lock does not fit its manifests: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(err) => debug!("{err:#}"),
        }
        Ok(None)
    }

    // A workspace member may still have a standalone lockfile. Running the
    // manager there would update a different file, outside the PR snapshot.
    fn workspace_command(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<DepsCommand> {
        let root = self.manifest.parent().expect("absolute manifest path");
        let mut cmd = self.command.clone();
        let query = |dir: &Path, args: &[&str]| -> Result<String> {
            let output = probe(&self.command, env, remove, dir, args)?;
            if !output.status.success() {
                bail!(
                    "{} {} failed: {}",
                    self.command.program,
                    args.join(" "),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(String::from_utf8(output.stdout)?
                .trim_end_matches(['\r', '\n'])
                .to_owned())
        };
        if self.provider == "npm"
            && self.cutoff.is_some()
            && !(self.fixes.is_empty() && self.age_exclude.is_empty())
        {
            // The variable takes the place of the project's own exceptions,
            // which it can set too.
            let own = match own_age_exceptions(env, remove) {
                Some(set) => set,
                None => {
                    let args = [
                        aube::embed::CLI_TRAMPOLINE_ARG,
                        "config",
                        "get",
                        "minimumReleaseAgeExclude",
                    ];
                    query(root, &args)?
                }
            };
            let exceptions = self.aube_exceptions(own.trim());
            cmd.env.insert(AGE_EXCEPTIONS.into(), exceptions);
        }
        let owner = match self.provider {
            "bundler" | "go" => return Ok(cmd),
            "poetry" => {
                // An older Poetry ignores the variable that asks for this.
                if self.cutoff.is_some_and(|cutoff| age::days(cutoff) > 0) {
                    let asked = query(root, &["config", "solver.min-release-age"]);
                    asked.map_err(|err| match format!("{err:#}").contains("There is no") {
                        true => jdx_err::err!(
                            "--minimum-release-age requires Poetry 2.4 or newer; upgrade it or use --minimum-release-age 0s"
                        ),
                        false => err,
                    })?;
                }
                return Ok(cmd);
            }
            "cargo" => {
                if self.verifies_cargo() && !resolves_elsewhere(&query(root, &["--version"])?) {
                    let limit = match self.cutoff {
                        Some(_) => "--minimum-release-age",
                        None => "excluding packages or limiting their versions",
                    };
                    bail!("{limit} requires Cargo 1.97 or newer for isolated lockfile resolution");
                }
                let mut manifest = PathBuf::from(query(
                    root,
                    &["locate-project", "--workspace", "--message-format", "plain"],
                )?);
                manifest.pop();
                manifest
            }
            "uv" => PathBuf::from(query(root, &["workspace", "dir"])?),
            "npm" => {
                // An ancestor workspace only owns projects selected by its
                // member globs. A nonmember has its own independent lockfile.
                let Some(workspace) = root
                    .ancestors()
                    .find(|dir| aube::embed::is_workspace_project_root(dir))
                else {
                    return Ok(cmd);
                };
                let members = aube_members(workspace)?;
                let project = root.canonicalize()?;
                if workspace != root && !members.contains(&project) {
                    cmd.args.push("--ignore-workspace".into());
                    cmd.description.push_str(" --ignore-workspace");
                    return Ok(cmd);
                }
                // `aube config get` merges file settings at the workspace
                // root. The update command also applies environment overrides.
                let shared = shared_workspace_lockfile(env, remove, || {
                    query(
                        workspace,
                        &[
                            aube::embed::CLI_TRAMPOLINE_ARG,
                            "config",
                            "get",
                            "shared-workspace-lockfile",
                        ],
                    )
                })?;
                cmd.env
                    .insert("AUBE_SHARED_WORKSPACE_LOCKFILE".into(), shared.to_string());
                if !shared
                    && cmd.args.get(1).is_some_and(|op| op == "install")
                    && workspace == root
                    && !members.is_empty()
                {
                    bail!("--bump at a workspace root requires a shared JavaScript lockfile");
                }
                if !shared {
                    return self.project_install(cmd, workspace, &project, &members);
                }
                cmd.args.push("--recursive".into());
                cmd.description.push_str(" --recursive");
                workspace.to_owned()
            }
            _ => unreachable!("only built-in package managers are discovered"),
        };
        if dunce::canonicalize(&owner)? != dunce::canonicalize(root)? {
            bail!(
                "{} would update a different lockfile; run `mise deps upgrade` at the workspace root {}",
                self.provider,
                owner.display()
            );
        }
        Ok(cmd)
    }

    // Aube 2.12's update chains an unfiltered install (aubepkg/aube#2079).
    // Resolve afresh with a filtered lockfile-only install so workspace:
    // links remain visible without writing the other projects' lockfiles.
    fn project_install(
        &self,
        mut cmd: DepsCommand,
        workspace: &Path,
        project: &Path,
        members: &[PathBuf],
    ) -> Result<DepsCommand> {
        if self.security.is_some() {
            bail!(
                "a workspace whose projects have a lockfile each cannot update only the packages with an advisory"
            );
        }
        let base = workspace.canonicalize()?;
        let mut args = vec![
            "install".to_string(),
            "--lockfile-only".into(),
            "--no-frozen-lockfile".into(),
            "--ignore-scripts".into(),
            "--ignore-pnpmfile".into(),
            "--fail-if-no-match".into(),
        ];
        // Aube path filters include descendants. Exclude any nested members
        // explicitly, including all children when selecting the root.
        for dir in std::iter::once(project).chain(
            members
                .iter()
                .map(PathBuf::as_path)
                .filter(|p| *p != project && p.starts_with(project)),
        ) {
            let path = dir
                .strip_prefix(&base)?
                .to_str()
                .ok_or_else(|| jdx_err::err!("workspace path is not UTF-8"))?;
            let exclude = if dir == project { "" } else { "!" };
            let suffix = if path.is_empty() { "" } else { "/" };
            args.push(format!("--filter={exclude}./{path}{suffix}"));
        }
        cmd.description = format!(
            "aube {} (embedded, {})",
            args.join(" "),
            self.lockfile.display()
        );
        args.insert(0, aube::embed::CLI_TRAMPOLINE_ARG.to_owned());
        cmd.args = args;
        cmd.cwd = Some(workspace.to_owned());
        Ok(cmd)
    }

    // Unlike lock-only providers, go get updates the manifest as well.
    pub(in crate::cli) fn outputs(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.lockfile).chain((self.provider == "go").then_some(&self.manifest))
    }

    /// The files the manager writes, by path: their contents and a copy of each
    /// in `dir`.
    fn copies(&self, dir: &Path) -> Result<BTreeMap<PathBuf, (String, PathBuf)>> {
        let mut files = BTreeMap::new();
        for path in self.outputs() {
            let original = std::fs::read_to_string(path)?;
            let copy = dir.join(path.file_name().unwrap());
            std::fs::write(&copy, &original)?;
            files.insert(dunce::canonicalize(path)?, (original, copy));
        }
        Ok(files)
    }

    // Run the manager against copies, keeping partial writes out of the checkout.
    async fn refresh_isolated(
        &self,
        mut cmd: DepsCommand,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
        execute: impl Fn(&DepsCommand) -> Result<()>,
        for_pr: bool,
    ) -> Result<()> {
        let temp = private_tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        let files = self.copies(&dir)?;
        // The same contents the update starts from: `commit` refuses to write
        // over an edit made since.
        let tidy = self.provider == "go" && self.is_tidy(&cmd, env, remove, &files)?;
        if self.provider == "go" {
            // Keep the module's original working directory for ./... and replace paths.
            cmd.args
                .insert(1, format!("-modfile={}", dir.join("go.mod").display()));
        } else {
            let output = dir.join("Gemfile.lock");
            cmd.env.insert(
                "BUNDLE_LOCKFILE".into(),
                output.to_string_lossy().into_owned(),
            );
            cmd.args
                .insert(1, format!("--lockfile={}", output.display()));
        }
        if self.provider == "bundler" {
            let copy = dir.join("Gemfile.lock");
            self.update_gems(&cmd, &copy, &execute).await?;
        } else {
            execute(&cmd)?;
        }
        if tidy {
            // go get leaves checksums in go.sum that nothing uses any more.
            cmd.args = vec!["mod".into(), "tidy".into(), cmd.args.swap_remove(1)];
            cmd.description = "go mod tidy".into();
            execute(&cmd)?;
        }
        let mut edits = BTreeMap::new();
        for (path, (original, copy)) in files {
            if !copy.symlink_metadata()?.is_file() {
                bail!("expected a regular file at {}", copy.display());
            }
            let updated = std::fs::read_to_string(copy)?;
            if for_pr
                && self.provider == "bundler"
                && !inputs::gem_paths(&updated)?.is_subset(&inputs::gem_paths(&original)?)
            {
                bail!(
                    "commit the new local gem paths in Gemfile.lock before opening an upgrade PR"
                );
            }
            if path.file_name().is_some_and(|name| name != "go.sum") {
                self.limits.check(&path, &original, &updated)?;
            }
            edits.insert(path, (original, updated));
        }
        bump::commit(&edits)
    }

    /// Whether `go mod tidy` leaves the module in `files` as it is, asked on
    /// copies. One that isn't kept tidy would get changes unrelated to the
    /// update.
    fn is_tidy(
        &self,
        cmd: &DepsCommand,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
        files: &BTreeMap<PathBuf, (String, PathBuf)>,
    ) -> Result<bool> {
        let temp = private_tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        let mut copies = vec![];
        for (path, (original, _)) in files {
            let copy = dir.join(path.file_name().unwrap());
            std::fs::write(&copy, original)?;
            copies.push((original, copy));
        }
        let modfile = format!("-modfile={}", dir.join("go.mod").display());
        let root = self.manifest.parent().expect("absolute manifest path");
        let output = probe(cmd, env, remove, root, &["mod", "tidy", &modfile])?;
        if !output.status.success() {
            debug!(
                "go mod tidy failed before the update, so it is not run after it: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Ok(false);
        }
        for (original, copy) in copies {
            if std::fs::read_to_string(copy)? != *original {
                debug!("the module is not tidy, so go mod tidy is not run after the update");
                return Ok(false);
            }
        }
        Ok(true)
    }

    // An earlier command (including a tool install) can replace either file
    // between discovery and execution. Never follow a replacement symlink.
    fn check_files(&self) -> Result<()> {
        for path in [&self.manifest, &self.lockfile] {
            if !std::fs::symlink_metadata(path)
                .wrap_err_with(|| format!("checking {}", path.display()))?
                .is_file()
            {
                bail!(
                    "{} must be a regular file, not a symlink or directory",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

/// Whether the Cargo that prints `version` can resolve into a lockfile outside
/// the project. An older one silently ignores resolver.lockfile-path.
fn resolves_elsewhere(version: &str) -> bool {
    version
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.split_once('.'))
        .and_then(|(major, rest)| {
            Some((
                major.parse::<u32>().ok()?,
                rest.split('.').next()?.parse::<u32>().ok()?,
            ))
        })
        .is_some_and(|v| v >= (1, 97))
}

/// Asks a package manager something, with its output captured.
fn probe(
    cmd: &DepsCommand,
    env: &BTreeMap<String, String>,
    remove: &BTreeSet<String>,
    dir: &Path,
    args: &[&str],
) -> Result<std::process::Output> {
    let mut probe = Command::new(&cmd.program);
    for key in remove {
        probe.env_remove(key);
    }
    probe.current_dir(dir).envs(env);
    for key in &cmd.env_remove {
        probe.env_remove(key);
    }
    probe
        .envs(&cmd.env)
        .args(args)
        .output()
        .wrap_err_with(|| format!("running {} {}", cmd.program, args.join(" ")))
}

/// The project's own exceptions to aube's release age, when a variable sets them.
fn own_age_exceptions(env: &BTreeMap<String, String>, remove: &BTreeSet<String>) -> Option<String> {
    AGE_EXCEPTION_VARS.iter().find_map(|&key| {
        env.get(key)
            .cloned()
            .or_else(|| std::env::var(key).ok().filter(|_| !remove.contains(key)))
    })
}

fn shared_workspace_lockfile(
    env: &BTreeMap<String, String>,
    remove: &BTreeSet<String>,
    from_files: impl FnOnce() -> Result<String>,
) -> Result<bool> {
    let parse = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    };
    // Match the alias priority of aube-settings in the child environment.
    let setting = [
        "AUBE_SHARED_WORKSPACE_LOCKFILE",
        "NPM_CONFIG_SHARED_WORKSPACE_LOCKFILE",
        "npm_config_shared_workspace_lockfile",
    ]
    .iter()
    .find_map(|&key| {
        env.get(key)
            .cloned()
            .or_else(|| std::env::var(key).ok().filter(|_| !remove.contains(key)))
    });
    if let Some(value) = setting.as_deref().and_then(parse) {
        return Ok(value);
    }
    Ok(parse(&from_files()?).unwrap_or(true))
}

fn aube_members(root: &Path) -> Result<Vec<PathBuf>> {
    // Match aube's CLI, including parent-relative workspace patterns.
    // Its default discovery returns lexical paths, even for symlinked members.
    aube::embed::discover_workspace_packages(root, Default::default())
        .map_err(|err| jdx_err::err!("discovering aube workspace members: {err}"))?
        .into_iter()
        .map(|path| Ok(path.canonicalize()?))
        .collect()
}

#[derive(Debug, Default)]
pub(in crate::cli) struct Upgrades {
    pub locks: Vec<ProjectLock>,
    pub custom: Vec<custom::Provider>,
    /// Edits worked out before anything is written: requirement bumps and
    /// docker or github-actions references.
    pub planned: Vec<Planned>,
}

impl Upgrades {
    pub(in crate::cli) fn is_empty(&self) -> bool {
        self.locks.is_empty() && self.custom.is_empty() && self.planned.is_empty()
    }

    /// Refuses two updates of which one writes a file that the other uses. Files
    /// that both only read, as uv and Poetry do pyproject.toml, are fine.
    fn check_owners(&self) -> Result<()> {
        // What each update writes and what it only reads.
        let mut uses: Vec<(Vec<&PathBuf>, Vec<&PathBuf>)> = vec![];
        for lock in &self.locks {
            uses.push((lock.outputs().collect(), vec![&lock.manifest]));
        }
        for provider in &self.custom {
            uses.push((provider.files.iter().collect(), vec![]));
        }
        for planned in &self.planned {
            let (mut writes, mut reads) = (planned.edited(), planned.inputs());
            if let Some(lock) = planned.lock() {
                writes.extend(lock.outputs());
                reads.push(&lock.manifest);
            }
            uses.push((writes, reads));
        }
        let mut written = BTreeSet::new();
        let mut read = BTreeSet::new();
        for (writes, reads) in uses {
            let canonical = |paths: Vec<&PathBuf>| -> Result<BTreeSet<PathBuf>> {
                let paths = paths.into_iter().map(|path| Ok(dunce::canonicalize(path)?));
                paths.collect()
            };
            let (writes, reads) = (canonical(writes)?, canonical(reads)?);
            let taken = writes
                .iter()
                .find(|path| written.contains(*path) || read.contains(*path))
                .or_else(|| reads.iter().find(|path| written.contains(*path)));
            if let Some(path) = taken {
                bail!("multiple upgrade providers use {}", path.display());
            }
            written.extend(writes);
            read.extend(reads);
        }
        self.check_submodule_files()
    }

    /// Refuses an update that uses a file in a submodule that another one moves,
    /// since its new commit can change any file in it.
    fn check_submodule_files(&self) -> Result<()> {
        let links = self.planned.iter().filter_map(Planned::gitlinks).flatten();
        let links = links.map(|(path, _)| path).collect::<Vec<_>>();
        if links.is_empty() {
            return Ok(());
        }
        let root = dunce::canonicalize(".")?;
        let locks = self.planned.iter().filter_map(Planned::lock);
        let locks = locks.chain(&self.locks);
        let files = locks
            .flat_map(|lock| lock.outputs().chain([&lock.manifest]))
            .chain(self.custom.iter().flat_map(|provider| &provider.files))
            .chain(self.planned.iter().flat_map(Planned::edited))
            .chain(self.planned.iter().flat_map(Planned::inputs));
        for file in files {
            let file = dunce::canonicalize(file)?;
            if let Some(path) = links.iter().find(|path| file.starts_with(root.join(path))) {
                bail!(
                    "{} is in the submodule {}, which another upgrade provider moves",
                    file.display(),
                    path.display()
                );
            }
        }
        Ok(())
    }

    /// Refuses to move a submodule for a pull request when a lockfile in the same
    /// one covers packages in it. The checkout keeps the old commit there, which
    /// the package manager would lock.
    fn check_locked_submodules(&self) -> Result<()> {
        let links = self.planned.iter().filter_map(Planned::gitlinks).flatten();
        let links = links.map(|(path, _)| path).collect::<Vec<_>>();
        if links.is_empty() {
            return Ok(());
        }
        let root = dunce::canonicalize(".")?;
        let planned = self.planned.iter().filter_map(Planned::lock);
        for lock in self.locks.iter().chain(planned) {
            for manifest in lock.manifests(&root)? {
                let manifest = dunce::canonicalize(manifest)?;
                let inside = |path: &&&PathBuf| manifest.starts_with(root.join(path));
                if let Some(path) = links.iter().find(inside) {
                    bail!(
                        "{} covers packages in the submodule {}, so one pull request cannot update both; run `mise deps upgrade git-submodule --pr` on its own, and the {} provider once that is merged",
                        lock.lockfile.display(),
                        path.display(),
                        lock.provider
                    );
                }
            }
        }
        Ok(())
    }

    /// Refuses a custom provider's file that another update reads or writes.
    /// Custom providers write first, and the others would then stop halfway.
    fn check_custom_files(&self) -> Result<()> {
        let planned = self.planned.iter();
        let locks = planned.clone().filter_map(Planned::lock);
        let locks = locks.chain(&self.locks);
        let mut used: BTreeSet<PathBuf> = locks
            .flat_map(|lock| [&lock.manifest, &lock.lockfile])
            .chain(planned.flat_map(|p| p.edited().into_iter().chain(p.inputs())))
            .filter_map(|path| dunce::canonicalize(path).ok())
            .collect();
        for provider in &self.custom {
            for file in &provider.files {
                if !used.insert(file.clone()) {
                    bail!(
                        "{} and another upgrade provider use {}; run `mise deps upgrade <provider>` for each provider instead of --all",
                        provider.name(),
                        file.display()
                    );
                }
            }
        }
        Ok(())
    }
}

/// One package or reference a planned update moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::cli) struct PlannedChange {
    /// The file it is in, relative to the project.
    pub path: PathBuf,
    pub name: String,
    pub from: String,
    pub to: String,
    /// `from` and `to` as a reader names them, where those are commits or
    /// digests: the version a comment gives, or the first characters.
    pub shown: Option<(String, String)>,
    /// The page of the release it moves to, where the name and version alone
    /// tell its address.
    pub release: Option<String>,
    /// The provider that planned it, if a built-in one did.
    pub planner: Option<&'static str>,
}

impl PlannedChange {
    /// What a description says it moves from and to.
    pub(in crate::cli) fn shown(&self) -> (&str, &str) {
        match &self.shown {
            Some((from, to)) => (from, to),
            None => (&self.from, &self.to),
        }
    }
}

/// An update whose edits are known before it runs, so a pull request knows
/// which manifests, workflows or Dockerfiles it may commit.
#[derive(Debug)]
pub(in crate::cli) struct Planned {
    pub changes: Vec<PlannedChange>,
    edit: PlannedEdit,
    /// Symlinks the update was planned with, and where each has to lead. All by
    /// absolute path.
    links: BTreeMap<PathBuf, PathBuf>,
}

#[derive(Debug)]
enum PlannedEdit {
    /// New manifest requirements, then a lockfile refresh to match them.
    Bump(Box<(ProjectLock, bump::Plan)>),
    /// New major versions of Go modules, in go.mod and the project's imports.
    Majors(Box<ProjectLock>),
    /// Whole files, keyed by absolute path, as (before, after). Unchanged
    /// entries are inputs that must still read as they did when planned. With
    /// them, the commits to record for submodules.
    Files(BTreeMap<PathBuf, (String, String)>, submodules::Gitlinks),
}

impl Planned {
    fn bump(lock: ProjectLock, plan: bump::Plan, changes: Vec<PlannedChange>) -> Self {
        Self {
            changes,
            edit: PlannedEdit::Bump(Box::new((lock, plan))),
            links: BTreeMap::new(),
        }
    }

    fn majors(mut lock: ProjectLock, plan: go_majors::MajorPlan) -> Self {
        let changes = plan.planned_changes();
        lock.majors = Some(std::sync::Arc::new(plan));
        Self {
            changes,
            edit: PlannedEdit::Majors(Box::new(lock)),
            links: BTreeMap::new(),
        }
    }

    fn files(
        changes: Vec<PlannedChange>,
        files: BTreeMap<PathBuf, (String, String)>,
        gitlinks: submodules::Gitlinks,
    ) -> Self {
        Self {
            changes,
            edit: PlannedEdit::Files(files, gitlinks),
            links: BTreeMap::new(),
        }
    }

    /// The commits this update records for submodules, by path from the root
    /// of the repository.
    pub(in crate::cli) fn gitlinks(&self) -> Option<&submodules::Gitlinks> {
        match &self.edit {
            PlannedEdit::Bump(_) | PlannedEdit::Majors(_) => None,
            PlannedEdit::Files(_, gitlinks) => Some(gitlinks),
        }
    }

    /// The absolute paths of the files this update rewrites.
    pub(in crate::cli) fn edited(&self) -> Vec<&PathBuf> {
        let files = match &self.edit {
            PlannedEdit::Bump(bump) => Some(bump.1.files()),
            PlannedEdit::Majors(lock) => lock.majors.as_ref().map(|plan| &plan.sources),
            PlannedEdit::Files(files, _) => Some(files),
        };
        files
            .into_iter()
            .flatten()
            .filter(|(_, (before, after))| before != after)
            .map(|(path, _)| path)
            .collect()
    }

    /// The absolute paths of the files the update reads but leaves as they are.
    pub(in crate::cli) fn inputs(&self) -> Vec<&PathBuf> {
        match &self.edit {
            PlannedEdit::Bump(_) | PlannedEdit::Majors(_) => vec![],
            PlannedEdit::Files(files, _) => files
                .iter()
                .filter(|(_, (before, after))| before == after)
                .map(|(path, _)| path)
                .collect(),
        }
    }

    /// The lockfile a bump refreshes after editing the manifests.
    pub(in crate::cli) fn lock(&self) -> Option<&ProjectLock> {
        match &self.edit {
            PlannedEdit::Bump(bump) => Some(&bump.0),
            PlannedEdit::Majors(lock) => Some(lock),
            PlannedEdit::Files(..) => None,
        }
    }

    /// Whether this update has to run before `lock` refreshes the same lockfile. A
    /// bump of a gem to a release that is too young works only from the lockfile it
    /// was planned with.
    fn goes_before(&self, lock: &ProjectLock) -> bool {
        match &self.edit {
            PlannedEdit::Bump(bump) => {
                lock.provider == "bundler"
                    && bump.0.lockfile == lock.lockfile
                    && bump.1.raised.is_some()
            }
            PlannedEdit::Majors(_) | PlannedEdit::Files(..) => false,
        }
    }

    async fn apply(
        &self,
        pr: Option<(&Path, &BTreeSet<PathBuf>)>,
    ) -> Result<Option<(PathBuf, String)>> {
        match &self.edit {
            PlannedEdit::Bump(bump) => bump.1.apply(&bump.0, pr).await,
            PlannedEdit::Majors(lock) => run_updates(std::slice::from_ref(&**lock), &[], pr).await,
            PlannedEdit::Files(files, gitlinks) => {
                bump::check_links(&self.links)?;
                bump::commit(files)?;
                // Without a pull request, `run_all` has moved them.
                if let Some((root, _)) = pr {
                    submodules::stage(root, gitlinks)?;
                }
                Ok(None)
            }
        }
    }
}

/// The lockfiles the npm provider reads, in aube's order of precedence.
const NPM_LOCKS: &[&str] = &[
    "aube-lock.yaml",
    "pnpm-lock.yaml",
    "bun.lock",
    "yarn.lock",
    "npm-shrinkwrap.json",
    "package-lock.json",
];

/// Whether `provider`, a built-in package manager, can raise requirements.
fn bumps(provider: &str) -> bool {
    matches!(
        provider,
        "cargo" | "npm" | "go" | "bundler" | "uv" | "poetry"
    )
}

/// Whether finding releases for `provider` can run code from them: its package
/// manager builds one without a wheel to read what that requires.
pub(in crate::cli) fn builds_releases(provider: &str) -> bool {
    matches!(provider, "uv" | "poetry" | "pip")
}

/// Whether `provider`, a built-in package manager, can refresh its lockfile for
/// some packages only.
fn refreshes_by_name(provider: &str) -> bool {
    matches!(provider, "cargo" | "bundler" | "go" | "uv" | "poetry")
}

/// The built-in package managers: each one's manifest and lockfiles.
const BUILT_IN: &[(&str, &str, &[&str])] = &[
    ("cargo", "Cargo.toml", &["Cargo.lock"]),
    ("npm", "package.json", NPM_LOCKS),
    ("go", "go.mod", &["go.sum"]),
    ("bundler", "Gemfile", &["Gemfile.lock"]),
    ("uv", "pyproject.toml", &["uv.lock"]),
    ("poetry", "pyproject.toml", &["poetry.lock"]),
];

/// Discover once, before the tool upgrade, so the PR's file list and the
/// commands we run agree even if a tool install creates more files.
pub(in crate::cli) async fn discover(only: Option<&str>, age: Option<&str>) -> Result<Upgrades> {
    Settings::get().ensure_experimental("project dependency upgrades")?;
    Settings::ensure_not_safe("project dependency upgrades")?;
    let cutoff = crate::install_before::resolve_cli_minimum_release_age(age)?;
    // Only an explicit zero disables validation. An absolute deadline
    // can pass while a combined upgrade installs tools. Embedded aube
    // still needs the override to disable its own default.
    let enforced = cutoff.filter(|_| {
        !age.is_some_and(|value| crate::duration::parse_duration(value).is_ok_and(|d| d.is_zero()))
    });
    let cwd = std::env::current_dir()?;
    let mut locks = Vec::new();
    // Match aube's lockfile precedence. Select one file for package.json
    // and pin the embedded update to it, even in a mixed checkout.
    let npm_lock = NPM_LOCKS
        .iter()
        .copied()
        .find(|name| cwd.join(name).exists());
    if only == Some("npm") && npm_lock.is_none() {
        bail!(
            "npm needs package.json and one of: {}",
            NPM_LOCKS.join(", ")
        );
    }
    let aube_args = &[
        "update",
        "--lockfile-only",
        "--no-save",
        "--no-frozen-lockfile",
        "--ignore-scripts",
        "--ignore-pnpmfile",
    ][..];
    for (provider, args, manifest, lockfile) in [
        (
            "bundler",
            &["lock", "--update"][..],
            "Gemfile",
            "Gemfile.lock",
        ),
        ("go", &["get", "-u", "-t", "./..."], "go.mod", "go.sum"),
        ("cargo", &["update"][..], "Cargo.toml", "Cargo.lock"),
        (
            "npm",
            aube_args,
            "package.json",
            npm_lock.unwrap_or("package-lock.json"),
        ),
        ("uv", &["lock", "--upgrade"], "pyproject.toml", "uv.lock"),
        (
            "poetry",
            &["update", "--lock"],
            "pyproject.toml",
            "poetry.lock",
        ),
    ] {
        if only.is_some_and(|name| name != provider) {
            continue;
        }
        let lock_name = lockfile;
        let manifest = cwd.join(manifest);
        let lockfile = cwd.join(lockfile);
        if !manifest.is_file() || !lockfile.is_file() {
            if only.is_some() {
                bail!(
                    "{provider} needs {} and {}",
                    manifest.display(),
                    lockfile.display()
                );
            }
            continue;
        }
        // Keep uv on the selected project even if the calling shell or CI
        // points elsewhere.
        let mut env = BTreeMap::new();
        let mut env_remove = BTreeSet::new();
        if provider == "go" {
            for (key, value) in [("GO111MODULE", "on"), ("GOWORK", "off"), ("GOFLAGS", "")] {
                env.insert(key.to_owned(), value.to_owned());
            }
        }
        if provider == "uv" {
            for key in ["UV_PROJECT", "UV_WORKING_DIR"] {
                env.insert(key.to_string(), ".".to_string());
            }
            // Setting them to false is not enough: before 0.9.23, uv refuses
            // --upgrade with any value. Older releases also lack --no-frozen
            // and --no-locked.
            env_remove.extend(["UV_FROZEN", "UV_LOCKED"].map(String::from));
        }
        let mut args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (program, description) = if provider == "bundler" {
            env.insert(
                "BUNDLE_GEMFILE".into(),
                manifest.to_string_lossy().into_owned(),
            );
            ("bundle".into(), format!("bundle {}", args.join(" ")))
        } else if provider == "npm" {
            // Run aube in the current mise binary with the same child
            // environment as the other providers.
            env.insert("AUBE_DEFAULT_LOCKFILE".into(), lock_name.into());
            env.insert("AUBE_LOCKFILE_DIR".into(), ".".into());
            env.insert("AUBE_GIT_BRANCH_LOCKFILE".into(), "false".into());
            let description = format!("aube {} (embedded, {lock_name})", args.join(" "));
            args.insert(0, aube::embed::CLI_TRAMPOLINE_ARG.to_string());
            let exe = std::env::current_exe()?
                .into_os_string()
                .into_string()
                .map_err(|_| jdx_err::err!("mise executable path is not UTF-8"))?;
            (exe, description)
        } else {
            (
                provider.to_owned(),
                format!("{provider} {}", args.join(" ")),
            )
        };
        let cutoff = if matches!(provider, "cargo" | "go") {
            enforced
        } else {
            cutoff
        };
        let mut lock = ProjectLock {
            age_exclude: BTreeSet::new(),
            fixes: Default::default(),
            limits: Default::default(),
            security: None,
            selected: vec![],
            within_major: false,
            majors: None,
            raised: None,
            cutoff,
            provider,
            manifest,
            lockfile,
            command: DepsCommand {
                program,
                args,
                description,
                cwd: Some(cwd.clone()),
                inline: false,
                env,
                env_remove,
            },
        };
        lock.check_files()?;
        if let Some(cutoff) = cutoff {
            lock.command.description.push_str(&release_cutoff(cutoff));
        }
        locks.push(lock);
    }
    let custom =
        if only.is_some_and(|name| BUILT_IN.iter().any(|(built_in, _, _)| *built_in == name)) {
            Vec::new()
        } else {
            let config = Config::get().await?;
            custom::discover(&config, &cwd, only, enforced).await?
        };
    if let Some(name) = only
        && locks.is_empty()
        && custom.is_empty()
    {
        bail!("unknown dependency upgrade provider {name:?}");
    }
    if only.is_none() {
        locks.retain(|lock| {
            lock.provider != "npm"
                || !custom
                    .iter()
                    .any(|provider| provider.owns_javascript_project(lock))
        });
    }
    if enforced.is_some() {
        for lock in &mut locks {
            lock.find_fixes().await;
        }
    }
    let upgrades = Upgrades {
        locks,
        custom,
        planned: Vec::new(),
    };
    upgrades.check_owners()?;
    Ok(upgrades)
}

/// Whether the project lists the providers that run when the command names none.
pub(in crate::cli) async fn has_listed() -> Result<bool> {
    planner::ensure_allowed()?;
    let config = Config::get().await?;
    Ok(custom::listed(&config, &dunce::canonicalize(".")?)?.is_some())
}

/// What `mise deps upgrade` without a provider updates, for `mise upgrade --deps`:
/// what is left to run, or nothing when the preview has been printed.
pub(in crate::cli) async fn prepare_default(
    minimum_release_age: Option<String>,
    dry_run: bool,
    pr: bool,
) -> Result<Option<Upgrades>> {
    let opts = DepsUpgrade {
        minimum_release_age,
        dry_run,
        pr,
        ..Default::default()
    };
    opts.prepare().await
}

pub(in crate::cli) async fn update(upgrades: &Upgrades, dry_run: bool) -> Result<()> {
    if upgrades.is_empty() {
        info!("no dependency upgrades in the current directory");
        return Ok(());
    }
    if dry_run {
        if !upgrades.custom.is_empty() {
            let config = Config::get().await?;
            let ts = ToolsetBuilder::new().build(&config).await?;
            let (env, remove) = ts.env_with_path_and_removals(&config).await?;
            for provider in &upgrades.custom {
                if let Some(cmd) = provider.refresh() {
                    miseprintln!("{}", cmd.description);
                } else {
                    provider.run(&env, &remove, true)?;
                }
            }
        }
        for lock in &upgrades.locks {
            miseprintln!("{}", lock.command.description);
        }
        return Ok(());
    }
    run_all(upgrades, None).await.map(drop)
}

/// Runs every update: lockfile refreshes and custom providers first, then
/// the planned edits. A refresh that would keep one of those from working goes last. Returns the Cargo.lock a release age check verified.
pub(in crate::cli) async fn run_all(
    upgrades: &Upgrades,
    pr: Option<(&Path, &BTreeSet<PathBuf>)>,
) -> Result<Option<(PathBuf, String)>> {
    let mut verified = None;
    if pr.is_none() {
        // A lockfile can lock packages in a submodule, so it needs the new commit.
        let root = dunce::canonicalize(".")?;
        let links = upgrades.planned.iter().filter_map(Planned::gitlinks);
        for links in links.filter(|links| !links.is_empty()) {
            submodules::apply(&root, links)?;
        }
    }
    let (after_bump, locks): (Vec<_>, Vec<_>) = (upgrades.locks.iter().cloned())
        .partition(|lock| upgrades.planned.iter().any(|p| p.goes_before(lock)));
    if !locks.is_empty() || !upgrades.custom.is_empty() {
        verified = run_updates(&locks, &upgrades.custom, pr).await?;
    }
    for planned in &upgrades.planned {
        if let Some(lock) = planned.apply(pr).await? {
            verified = Some(lock);
        }
    }
    for lock in after_bump {
        if let Some(lock) = lock.without_gone_gems()? {
            run_updates(&[lock], &[], pr).await?;
        }
    }
    for lock in &upgrades.locks {
        lock.report_left()?;
    }
    Ok(verified)
}

// Package resolution and verification can run code from newly resolved
// dependencies. Keep the PR token out of those child environments.
const GITHUB_TOKEN_VARS: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_API_TOKEN",
    "MISE_GITHUB_TOKEN",
    "MISE_GITHUB_ENTERPRISE_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    // Activation can save a token's old value when project env replaces it.
    "__MISE_DIFF",
    "__MISE_SESSION",
];

pub(in crate::cli) fn publishing_token_vars() -> BTreeSet<String> {
    let own = crate::cli::upgrade_pr::token_vars();
    let mut keys: BTreeSet<_> = GITHUB_TOKEN_VARS
        .iter()
        .chain(own)
        .map(|s| s.to_string())
        .collect();
    let settings = Settings::get();
    let export = settings.github.oauth_export_env.trim();
    if !export.is_empty() {
        keys.insert(export.to_owned());
    }
    // A shell activated before the export name changed can carry an older binding.
    if std::env::var_os(crate::github::oauth::EXPORT_MARKER_ENV).is_some() {
        for (name, value) in std::env::vars_os() {
            if let (Some(key), Some(token)) = (name.to_str(), value.to_str())
                && crate::github::oauth::exported_token_api_host(key, token).is_some()
            {
                keys.insert(key.to_owned());
            }
        }
    }
    keys
}

/// Takes the publishing tokens from a git command that needs none. Git runs the
/// filters and other programs a repository's config names, also one that an update
/// or its verification changed.
pub(in crate::cli) fn withhold_tokens(cmd: &mut std::process::Command) {
    for key in publishing_token_vars() {
        cmd.env_remove(key);
    }
}

pub(in crate::cli) async fn run_updates(
    locks: &[ProjectLock],
    custom: &[custom::Provider],
    pr: Option<(&Path, &BTreeSet<PathBuf>)>,
) -> Result<Option<(PathBuf, String)>> {
    let mut verified = None;
    // A combined upgrade may just have changed the package managers themselves.
    let config = Config::reset().await?;
    let ts = ToolsetBuilder::new().build(&config).await?;
    let (mut env, mut remove) = ts.env_with_path_and_removals(&config).await?;
    // Exclude both the inherited values and overrides from the mise environment.
    if let Some((repo, tracked)) = pr {
        for key in publishing_token_vars() {
            env.remove(&key);
            remove.insert(key);
        }
        // Match the effective child environment, including project [env].
        let child_var = |name: &str| {
            env.get(name)
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os(name).filter(|_| !remove.contains(name)))
                .filter(|s| !s.is_empty())
        };
        for lock in locks {
            lock.check_pr_env(&env, &remove)?;
        }
        if let Some(cargo) = locks.iter().find(|l| l.provider == "cargo") {
            let root = cargo.manifest.parent().expect("absolute manifest path");
            let home = if let Some(dir) = child_var("CARGO_HOME") {
                root.join(dir)
            } else {
                let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
                child_var(name)
                    .map(|dir| root.join(dir))
                    .unwrap_or_else(|| crate::dirs::HOME.to_path_buf())
                    .join(".cargo")
            };
            inputs::check_cargo_config(root, &dunce::canonicalize(repo)?, tracked, &home)?;
        }
    }
    let mut refreshed = Vec::new();
    for provider in custom {
        refreshed.push(provider.refreshed(&config).await?);
    }
    for provider in &refreshed {
        provider.run(&env, &remove, false)?;
    }
    for lock in locks {
        lock.check_files()?;
        let mut cmd = lock.workspace_command(&env, &remove)?;
        lock.configure_age(&mut cmd);
        let execute = |cmd: &DepsCommand| {
            lock.check_files()?;
            info!("running {}", cmd.description);
            DepsEngine::execute_command(cmd, &env, &remove, None, None, None).wrap_err_with(
                || {
                    format!(
                        "updating {} with {}",
                        lock.lockfile.display(),
                        cmd.description
                    )
                },
            )?;
            lock.check_files()
        };
        if lock.resolves_go() {
            lock.update_go(&cmd, &env, &remove, execute)?;
        } else if matches!(lock.provider, "bundler" | "go") {
            lock.refresh_isolated(cmd, &env, &remove, execute, pr.is_some())
                .await?;
        } else if lock.verifies_cargo() {
            let accepted = lock.accepted_cargo_lock(&cmd, &env, &remove)?;
            let before = pr
                .map(|_| std::fs::read_to_string(&lock.lockfile))
                .transpose()?;
            let contents = lock.update_cargo(&cmd, accepted, execute).await?;
            if let Some(before) = before {
                msrv::verify(lock, &cmd, &env, &remove, &before)?;
            }
            verified = Some((lock.lockfile.clone(), contents));
        } else if lock.provider == "cargo" {
            let accepted = lock.accepted_cargo_lock(&cmd, &env, &remove)?;
            let original = std::fs::read_to_string(&lock.lockfile)?;
            execute(&cmd)?;
            let updated = std::fs::read_to_string(&lock.lockfile)?;
            let root = lock.manifest.parent().expect("absolute manifest path");
            let isolates = probe(&cmd, &env, &remove, root, &["--version"])
                .is_ok_and(|out| resolves_elsewhere(&String::from_utf8_lossy(&out.stdout)));
            let settled = match isolates {
                true => lock.settle_cargo_lock(&cmd, &original, updated.clone(), execute),
                false => updated.clone(),
            };
            let kept = if accepted.as_ref() == Some(&original)
                && cargo_lock::only_repoints(&original, &settled)
            {
                info!("cargo updated no package, keeping Cargo.lock as it was");
                original.clone()
            } else {
                settled
            };
            // Leave a lockfile that something else wrote meanwhile alone.
            lock.check_files()?;
            if kept != updated && std::fs::read_to_string(&lock.lockfile)? == updated {
                crate::file::write_atomic(&lock.lockfile, &kept)?;
            }
            if pr.is_some() {
                msrv::verify(lock, &cmd, &env, &remove, &original)?;
            }
        } else if lock.provider == "npm" && (lock.security.is_some() || !lock.limits.is_empty()) {
            lock.update_npm(cmd, &env, &remove, execute).await?;
        } else if lock.provider == "uv" {
            let root = lock.manifest.parent().expect("absolute manifest path");
            let uv_lock =
                |dir: &Path, args: &[&str]| uv_ages::uv_lock(&cmd, &env, &remove, root, dir, args);
            lock.update_uv_project(&cmd, execute, uv_lock).await?;
        } else if lock.provider == "poetry" && !lock.limits.is_empty() {
            lock.update_within_limits(|| execute(&cmd))?;
        } else {
            execute(&cmd)?;
        }
    }
    Ok(verified)
}

/// The package a Cargo package spec that mise takes names.
fn cargo_spec_name(spec: &str) -> &str {
    let package = spec.rsplit_once('#').map_or(spec, |(_, package)| package);
    package.split_once('@').map_or(package, |(name, _)| name)
}

/// Adds arguments to a command's description, ahead of the note on its cutoff.
fn describe(description: &mut String, args: &str) {
    let end = (description.find(" (release cutoff")).unwrap_or(description.len());
    description.insert_str(end, args);
}

/// Whether `spec` is a Cargo package spec mise passes to `cargo update`:
/// `name` or `name@version`, optionally after the source Cargo.lock names
/// for it, as in `registry+https://github.com/rust-lang/crates.io-index#foo@1.2.3`.
fn valid_cargo_spec(spec: &str) -> bool {
    let (source, package) = match spec.rsplit_once('#') {
        Some((source, package)) => (Some(source), package),
        None => (None, spec),
    };
    let source_ok = source.is_none_or(|source| {
        ["registry+", "sparse+", "git+", "path+"]
            .iter()
            .any(|kind| source.starts_with(kind))
            && !source
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '#')
    });
    source_ok
        && !package.is_empty()
        && !package.starts_with('-')
        && package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b'+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_exceptions_come_from_every_variable_aube_reads() {
        // Variables of the shell that runs the tests do not count.
        let unset = AGE_EXCEPTION_VARS.map(str::to_string).into();
        let own = |vars: &[(&str, &str)]| {
            let env = vars.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            own_age_exceptions(&env.collect(), &unset)
        };
        let (upper, lower) = (
            ("NPM_CONFIG_MINIMUM_RELEASE_AGE_EXCLUDE", "upper"),
            ("npm_config_minimum_release_age_exclude", "lower"),
        );
        assert_eq!(own(&[lower]).as_deref(), Some("lower"));
        assert_eq!(own(&[lower, upper]).as_deref(), Some("upper"));
        assert_eq!(
            own(&[(AGE_EXCEPTIONS, "aube"), lower, upper]).as_deref(),
            Some("aube")
        );
        // An empty one means no exceptions, also to aube.
        assert_eq!(own(&[(AGE_EXCEPTIONS, ""), lower]).as_deref(), Some(""));
    }

    #[test]
    fn an_update_for_advisories_names_its_packages() {
        let lock = |provider, args: &[&str]| ProjectLock {
            manifest: "manifest".into(),
            lockfile: "lockfile".into(),
            provider,
            age_exclude: Default::default(),
            fixes: Default::default(),
            security: Some(Default::default()),
            selected: vec![],
            within_major: false,
            majors: None,
            raised: None,
            limits: Default::default(),
            cutoff: None,
            command: DepsCommand {
                inline: false,
                program: provider.into(),
                args: args.iter().map(|arg| arg.to_string()).collect(),
                env: Default::default(),
                env_remove: Default::default(),
                cwd: None,
                description: args.join(" "),
            },
        };
        let select = |mut lock: ProjectLock, packages: &[&str]| {
            let packages = packages.iter().map(|p| p.to_string()).collect();
            lock.select(packages).map(|()| lock.command)
        };
        let uv = select(lock("uv", &["lock", "--upgrade"]), &["a", "b"]).unwrap();
        assert_eq!(
            uv.args,
            ["lock", "--upgrade-package=a", "--upgrade-package=b"]
        );
        assert_eq!(uv.description, uv.args.join(" "));

        let update = ["aube", "update", "--no-save", "--lockfile-only"];
        let mut npm = select(lock("npm", &update), &["@acme/a", "b"]).unwrap();
        assert_eq!(
            npm.args[2..],
            ["--no-save", "--lockfile-only", "@acme/a", "b"]
        );
        // An install would add the packages it names.
        install_instead_of_update(&mut npm);
        assert_eq!(npm.args, ["aube", "install", "--lockfile-only"]);

        for name in ["", "-g", "./a", "a b", "a=1"] {
            assert!(select(lock("npm", &update), &[name]).is_err(), "{name:?}");
        }
    }
}
