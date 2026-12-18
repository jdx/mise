//! One dependency provider's share of an `[upgrade_prs]` group: the names its
//! packages are matched by, and the update for the packages a group takes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};

use super::{
    DepsUpgrade, Planned, PlannedChange, PlannedEdit, Upgrades, ci, custom, discover,
    github_token_vars,
};
use crate::config::Config;
use crate::toolset::ToolsetBuilder;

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

/// The names `provider`'s packages are matched by: what the manifests
/// require for cargo and npm, the modules go.mod requires, the gems
/// Gemfile.lock holds, the images for docker, and the packages with an update
/// for github-actions and a provider with a `plan` command. None for a
/// provider that updates its files as a whole, which only needs to exist here.
pub(in crate::cli) async fn package_names(
    provider: &str,
    exclude_paths: &[PathBuf],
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
        dry_run: true,
    };
    if matches!(provider, "github-actions" | "docker") {
        return Ok(Some(ci::names(&options(&everything)).await?));
    }
    let mut upgrades = discover(Some(provider), None).await?;
    if let Some(custom) = upgrades.custom.first_mut() {
        custom.selection = custom::Selection {
            bump: true,
            ..Default::default()
        };
        let (env, remove) = planning_env().await?;
        return Ok(custom
            .planned(&env, &remove)?
            .map(|changes| changes.into_iter().map(|change| change.name).collect()));
    }
    let lock = &upgrades.locks[0];
    let read = |path: &Path| {
        std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))
    };
    Ok(match provider {
        "cargo" | "npm" => Some(lock.dependency_names()?),
        "go" => Some(go_modules(&read(&lock.manifest)?)),
        "bundler" => Some(locked_gems(&read(&lock.lockfile)?)),
        _ => None,
    })
}

/// Of `package_names`, the cargo or npm requirements a bump knows how to
/// raise; None for another provider.
pub(in crate::cli) async fn bumpable_names(provider: &str) -> Result<Option<BTreeSet<String>>> {
    if !matches!(provider, "cargo" | "npm") {
        return Ok(None);
    }
    let upgrades = discover(Some(provider), None).await?;
    Ok(Some(upgrades.locks[0].requirement_names()?))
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
        if let Some(module) = entry.split_whitespace().next() {
            names.insert(module.trim_matches('"').to_string());
        }
    }
    names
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
async fn planning_env() -> Result<(BTreeMap<String, String>, BTreeSet<String>)> {
    let config = Config::get().await?;
    let ts = ToolsetBuilder::new().build(&config).await?;
    let (mut env, mut remove) = ts.env_with_path_and_removals(&config).await?;
    // A project .npmrc can send a token to its registry.
    for key in github_token_vars() {
        env.remove(&key);
        remove.insert(key);
    }
    Ok((env, remove))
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
    if let Some(custom) = upgrades.custom.first_mut() {
        if custom.refresh().is_some() {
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
        // The pull request applies this selection, and plans it again then.
        custom.selection = custom::Selection {
            bump: req.bump,
            packages: only.unwrap_or_default(),
            json: false,
        };
        let (env, remove) = planning_env().await?;
        let packages = custom
            .planned(&env, &remove)?
            .unwrap_or_default()
            .into_iter()
            .map(|change| Package {
                provider: provider.to_string(),
                name: change.name,
                from: Some(change.from),
                to: Some(change.to),
                breaking: change.breaking,
            })
            .collect::<Vec<_>>();
        if packages.is_empty() {
            return Ok(ProviderPlan::default());
        }
        return Ok(ProviderPlan { packages, upgrades });
    }
    let mut lock = upgrades.locks.remove(0);
    if req.bump {
        if !matches!(provider, "cargo" | "npm") {
            bail!("bump needs the cargo or npm provider, not {provider}");
        }
        // A group takes any package the manifests require; a bump raises
        // only the ranges it knows how to.
        let only = match only {
            Some(names) => {
                let bumpable = lock.requirement_names()?;
                let names = names
                    .into_iter()
                    .filter(|name| bumpable.contains(name))
                    .collect::<Vec<_>>();
                if names.is_empty() {
                    return Ok(ProviderPlan::default());
                }
                Some(names)
            }
            None => None,
        };
        lock.refresh_for_bump();
        let (env, remove) = planning_env().await?;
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
    /// Adds `other`'s updates to these. Edits planned from the same checkout
    /// go together, so two providers that read or change one file, as docker
    /// and github-actions do a workflow, do not find it changed by the other.
    pub(in crate::cli) fn extend(&mut self, other: Upgrades) -> Result<()> {
        self.locks.extend(other.locks);
        self.custom.extend(other.custom);
        for Planned { changes, edit } in other.planned {
            let PlannedEdit::Files(files) = edit else {
                self.planned.push(Planned { changes, edit });
                continue;
            };
            let existing = self
                .planned
                .iter_mut()
                .find_map(|planned| match &mut planned.edit {
                    PlannedEdit::Files(existing) => Some((&mut planned.changes, existing)),
                    PlannedEdit::Bump(_) => None,
                });
            match existing {
                Some((existing_changes, existing)) => {
                    merge_files(existing, files)?;
                    existing_changes.extend(changes);
                }
                None => self.planned.push(Planned::files(changes, files)),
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
            eyre!(
                "two updates change the same lines of {}; put them in separate groups",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_mod_requires_lines_and_blocks() {
        let names = go_modules(
            r#"module example.com/app

go 1.22

require github.com/single/one v1.0.0 // indirect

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
                "github.com/foo/bar",
                "github.com/single/one",
                "golang.org/x/sync"
            ]
        );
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
