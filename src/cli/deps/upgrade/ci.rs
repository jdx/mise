//! Explicit CI providers. Scanning a repository and contacting registries
//! is opt-in, separate from refreshing a project's package lockfiles.
mod actions;
mod docker;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use jiff::Timestamp;
use serde::Serialize;

use super::{DepsUpgrade, Settings, SettingsExt, bump};

#[derive(Serialize)]
struct Change {
    path: PathBuf,
    name: String,
    from: String,
    to: String,
    breaking: bool,
    deferred: bool,
    #[serde(skip)]
    shown: Option<(String, String)>,
    #[serde(skip)]
    release: Option<String>,
}

#[derive(Default)]
struct Plan {
    changes: Vec<Change>,
    edits: BTreeMap<PathBuf, (String, String)>,
}

impl Plan {
    fn edit(&mut self, root: &Path, path: &Path, before: String, after: String) {
        // The lock depends on unchanged workflows as well as edited ones.
        self.edits.insert(root.join(path), (before, after));
    }
}

fn workflow(path: &Path) -> bool {
    path.parent() == Some(Path::new(".github/workflows"))
        && matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("yml" | "yaml")
        )
}

fn files(root: &Path, actions: bool) -> impl Iterator<Item = Result<PathBuf>> + '_ {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|entry| {
            entry.depth() == 0
                || (!matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".claude" | ".codex" | "node_modules" | "vendor" | "target")
                ) && !(entry.file_type().is_some_and(|ty| ty.is_dir())
                    && entry.path().join(".git").exists()))
        })
        .build()
        .filter_map(move |entry| match entry {
            Ok(entry) if actions && entry.file_type()?.is_symlink() => {
                let path = entry.path().strip_prefix(root).expect("walked below root");
                if (path == Path::new(".github") || path == Path::new(".github/workflows"))
                    || workflow(path)
                    || actions::is_config(path)
                    || matches!(
                        path.file_name().and_then(|s| s.to_str()),
                        Some("action.yml" | "action.yaml" | "actions.lock")
                    )
                    || entry.path().join("action.yml").is_file()
                    || entry.path().join("action.yaml").is_file()
                {
                    Some(Err(eyre::eyre!(
                        "refusing to follow symlink {}",
                        path.display()
                    )))
                } else {
                    None
                }
            }
            Ok(entry) if entry.file_type()?.is_file() => Some(Ok(entry
                .into_path()
                .strip_prefix(root)
                .expect("walked below root")
                .to_owned())),
            Ok(_) => None,
            Err(err) => Some(Err(err.into())),
        })
}

fn cutoff(opts: &DepsUpgrade) -> Result<Option<Timestamp>> {
    if opts
        .minimum_release_age
        .as_deref()
        .is_some_and(|age| crate::duration::parse_duration(age).is_ok_and(|d| d.is_zero()))
    {
        return Ok(None);
    }
    crate::install_before::resolve_cli_minimum_release_age(opts.minimum_release_age.as_deref())
}

/// Which of the two providers have something to update at `root`, for mise's
/// own groups. Actions need arbitre, which reads and resolves them.
pub(super) async fn found(root: &Path) -> Result<Vec<&'static str>> {
    let root = dunce::canonicalize(root)?;
    let mut found = vec![];
    // Files that cannot be read still get their group, which reports that and
    // leaves the others to run.
    let used = |used: Result<bool>| {
        used.unwrap_or_else(|err| {
            debug!("looking for actions and images to update: {err:#}");
            true
        })
    };
    if used(actions::used(&root)) {
        if actions::has_arbitre().await? {
            found.push("github-actions");
        } else {
            warn!(
                "the project's GitHub Actions are not updated without arbitre; run `mise use arbitre` to include them"
            );
        }
    }
    if used(docker::used(&root)) {
        found.push("docker");
    }
    Ok(found)
}

async fn plan(opts: &DepsUpgrade) -> Result<Plan> {
    Settings::get().ensure_experimental("project dependency upgrades")?;
    Settings::ensure_not_safe("project dependency upgrades")?;
    let root = dunce::canonicalize(".")?;
    if opts.provider.as_deref() == Some("docker") {
        docker::plan(&root, opts).await
    } else {
        actions::plan(&root, opts).await
    }
}

/// The names of the images or actions the update could move: read from the
/// files for docker, and from a full preview for github-actions, which only
/// arbitre can read.
pub(super) async fn names(opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
    if opts.provider.as_deref() == Some("docker") {
        Settings::get().ensure_experimental("project dependency upgrades")?;
        return docker::names(&dunce::canonicalize(".")?, opts);
    }
    Ok(plan(opts)
        .await?
        .changes
        .into_iter()
        .map(|change| change.name)
        .collect())
}

/// Plans the update without printing or writing it, for a pull request
/// group: each change with whether it is breaking, and the edits to write.
pub(super) async fn plan_group(
    opts: &DepsUpgrade,
) -> Result<(Vec<(super::PlannedChange, bool)>, super::Planned)> {
    let plan = plan(opts).await?;
    let changes = plan
        .changes
        .into_iter()
        .filter(|change| !change.deferred)
        .map(|change| {
            let breaking = change.breaking;
            (change.into_planned(), breaking)
        })
        .collect::<Vec<_>>();
    let planned = super::Planned::files(
        changes.iter().map(|(change, _)| change.clone()).collect(),
        plan.edits,
    );
    Ok((changes, planned))
}

impl Change {
    fn into_planned(self) -> super::PlannedChange {
        super::PlannedChange {
            path: self.path,
            name: self.name,
            from: self.from,
            to: self.to,
            shown: self.shown,
            release: self.release,
        }
    }
}

/// Plans and prints the update. With `--pr` it returns the edits for the
/// pull request to write; otherwise it writes them, or only previews.
pub(super) async fn run(opts: &DepsUpgrade) -> Result<Option<super::Planned>> {
    if opts.json && !opts.dry_run {
        bail!("--json requires --dry-run")
    }
    let plan = plan(opts).await?;
    if opts.json {
        miseprintln!("{}", serde_json::to_string(&plan.changes)?);
        return Ok(None);
    }
    for change in &plan.changes {
        if change.deferred {
            info!(
                "{}: keeping {} pending an eligible release",
                change.path.display(),
                change.from
            );
            continue;
        }
        miseprintln!(
            "{}: {} {} -> {}",
            change.path.display(),
            change.name,
            change.from,
            change.to
        );
    }
    if opts.dry_run {
        return Ok(None);
    }
    if opts.pr {
        let changes = plan
            .changes
            .into_iter()
            .filter(|change| !change.deferred)
            .map(Change::into_planned)
            .collect();
        return Ok(Some(super::Planned::files(changes, plan.edits)));
    }
    bump::commit(&plan.edits)?;
    Ok(None)
}
