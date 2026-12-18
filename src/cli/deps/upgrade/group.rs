//! One dependency provider's share of an `[upgrade_prs]` group: the names its
//! packages are matched by, and the update for the packages a group takes.

use std::collections::BTreeSet;
use std::path::PathBuf;

use eyre::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{DepsUpgrade, Planned, PlannedChange, Upgrades, ci, discover, github_token_vars};
use crate::config::Config;
use crate::toolset::ToolsetBuilder;

/// The providers whose packages a group can take one by one. The others
/// update their lockfile as a whole.
const BY_NAME: &[&str] = &["cargo", "npm", "github-actions", "docker"];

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
    pub dry_run: bool,
}

/// A package a group updates, as `mise upgrade --pr --dry-run --json` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::cli) struct Package {
    pub provider: String,
    /// The package, or `*` for a lockfile refreshed as a whole.
    pub name: String,
    /// What the planner moves it from and to, where it plans ahead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub breaking: bool,
}

/// What a provider's update for a group changes, and the update itself.
#[derive(Debug, Default)]
pub(in crate::cli) struct ProviderPlan {
    pub packages: Vec<Package>,
    pub upgrades: Upgrades,
}

/// Whether a group can take `provider`'s packages one by one.
pub(in crate::cli) fn by_name(provider: &str) -> bool {
    BY_NAME.contains(&provider)
}

/// The names `provider`'s packages are matched by: the requirements a bump
/// could raise for cargo and npm, the images for docker and the actions with
/// an update for github-actions. None for a provider that updates its
/// lockfile as a whole, which only needs to exist here.
pub(in crate::cli) async fn package_names(
    provider: &str,
    exclude_paths: &[PathBuf],
) -> Result<Option<BTreeSet<String>>> {
    match provider {
        "cargo" | "npm" => {
            let upgrades = discover(Some(provider), None).await?;
            Ok(Some(upgrades.locks[0].requirement_names()?))
        }
        "github-actions" | "docker" => {
            // A bump with no release age sees every package a narrower
            // update could move.
            let opts = options(&Request {
                provider: provider.to_string(),
                selection: Selection::All,
                bump: true,
                minimum_release_age: Some("0s".into()),
                age_exclude: vec![],
                exclude_paths: exclude_paths.to_vec(),
                dry_run: true,
            });
            Ok(Some(ci::names(&opts).await?))
        }
        _ => {
            discover(Some(provider), None).await?;
            Ok(None)
        }
    }
}

fn options(req: &Request) -> DepsUpgrade {
    DepsUpgrade {
        provider: Some(req.provider.clone()),
        minimum_release_age: req.minimum_release_age.clone(),
        bump: req.bump,
        package: match &req.selection {
            Selection::All => vec![],
            Selection::Only(names) => names.clone(),
        },
        exclude_path: req.exclude_paths.clone(),
        exclude_package: vec![],
        age_exclude: req.age_exclude.clone(),
        json: false,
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
                name: change.name,
                from: Some(change.from),
                to: Some(change.to),
                breaking,
            })
            .collect::<Vec<_>>()
    };
    if matches!(provider, "github-actions" | "docker") {
        let (changes, edits) = ci::plan_group(&options(req)).await?;
        let packages = planned(changes);
        let upgrades = if packages.is_empty() {
            Upgrades::default()
        } else {
            Upgrades {
                planned: vec![edits],
                ..Default::default()
            }
        };
        return Ok(ProviderPlan { packages, upgrades });
    }
    let mut upgrades = discover(Some(provider), req.minimum_release_age.as_deref()).await?;
    if !req.age_exclude.is_empty()
        && let Some(lock) = upgrades.locks.iter_mut().find(|l| l.provider == "cargo")
    {
        lock.age_exclude.extend(req.age_exclude.iter().cloned());
    }
    if !upgrades.custom.is_empty() {
        if only.is_some() {
            bail!(
                "the {provider} provider updates its files as a whole; a group takes it with [\"*\"]"
            );
        }
        return Ok(ProviderPlan {
            packages: vec![whole(provider)],
            upgrades,
        });
    }
    let mut lock = upgrades.locks.remove(0);
    if req.bump {
        if !matches!(provider, "cargo" | "npm") {
            bail!("bump needs the cargo or npm provider, not {provider}");
        }
        lock.refresh_for_bump();
        let config = Config::get().await?;
        let ts = ToolsetBuilder::new().build(&config).await?;
        let (mut env, mut remove) = ts.env_with_path_and_removals(&config).await?;
        // A project .npmrc can send a token to its registry.
        for key in github_token_vars() {
            env.remove(&key);
            remove.insert(key);
        }
        lock.workspace_command(&env, &remove)?;
        let plan = lock
            .plan(only.as_deref().unwrap_or_default(), &env, &remove)
            .await?;
        let packages = plan
            .changes
            .iter()
            .map(|change| Package {
                provider: provider.to_string(),
                name: change.name.clone(),
                from: Some(change.from.clone()),
                to: Some(change.to.clone()),
                breaking: change.breaking,
            })
            .collect::<Vec<_>>();
        let upgrades = if packages.is_empty() {
            Upgrades::default()
        } else {
            Upgrades {
                planned: vec![Planned::bump(lock, plan)],
                ..Default::default()
            }
        };
        return Ok(ProviderPlan { packages, upgrades });
    }
    let packages = match only {
        None => vec![whole(provider)],
        Some(names) => {
            if !matches!(provider, "cargo" | "bundler" | "go") {
                bail!(
                    "the {provider} provider refreshes its lockfile as a whole; give the group bump = true to take some of its packages"
                );
            }
            lock.select(names.clone())?;
            names
                .into_iter()
                .map(|name| Package {
                    provider: provider.to_string(),
                    name,
                    from: None,
                    to: None,
                    breaking: false,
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
    })
}

/// A lockfile or provider updated as a whole.
fn whole(provider: &str) -> Package {
    Package {
        provider: provider.to_string(),
        name: "*".into(),
        from: None,
        to: None,
        breaking: false,
    }
}

impl Upgrades {
    /// Adds `other`'s updates to these.
    pub(in crate::cli) fn extend(&mut self, other: Upgrades) {
        self.locks.extend(other.locks);
        self.custom.extend(other.custom);
        self.planned.extend(other.planned);
    }
}
