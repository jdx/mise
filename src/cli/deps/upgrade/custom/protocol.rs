//! The provider owns ecosystem-specific resolution. Mise decides which
//! proposed changes reach apply. A file-backed stdin avoids a pipe deadlock
//! with commands which emit diagnostics before reading the request.
use crate::cmd::CmdLineRunner;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Seek;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use jdx_err::{Result, WrapErr, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::super::limits::Limits;
use super::{DepsCommand, Provider};

#[derive(Debug, Default, Clone)]
pub(in crate::cli::deps::upgrade) struct Selection {
    pub bump: bool,
    pub packages: Vec<String>,
    pub json: bool,
    /// When it applies, only the changes whose `breaking` is this.
    pub breaking: Option<bool>,
    /// The packages whose changes are not taken.
    pub limits: std::sync::Arc<Limits>,
}

/// A change a structured provider plans, as a pull request group splits them.
#[derive(Debug, Clone)]
pub(in crate::cli) struct Planned {
    /// The file it is in, relative to the project.
    pub path: String,
    pub name: String,
    pub from: String,
    pub to: String,
    pub breaking: bool,
}

#[derive(Serialize)]
struct Request<'a> {
    version: u8,
    provider: &'a str,
    files: Vec<&'a Path>,
    bump: bool,
    packages: &'a [String],
    #[serde(skip)]
    limits: &'a Limits,
    cutoff: Option<Timestamp>,
    changes: Vec<Change>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    path: PathBuf,
    name: String,
    from: String,
    to: String,
    #[serde(default)]
    breaking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    published_at: Option<Timestamp>,
}

impl Request<'_> {
    fn select(&mut self, changes: Vec<Change>) -> Result<()> {
        let mut seen = BTreeSet::new();
        for change in changes {
            if !self.files.contains(&change.path.as_path()) {
                bail!(
                    "{} proposed an undeclared file: {}",
                    self.provider,
                    change.path.display()
                );
            }
            if [&change.name, &change.from, &change.to]
                .iter()
                .any(|s| s.trim().is_empty() || s.contains(char::is_control))
                || change.from == change.to
                || !seen.insert((change.path.clone(), change.name.clone()))
            {
                bail!("invalid or duplicate change for {:?}", change.name);
            }
            if !self.packages.is_empty() && !self.packages.contains(&change.name)
                || self.limits.excludes(&change.name)
            {
                continue;
            }
            if let Some(cutoff) = self.cutoff {
                let Some(date) = change.published_at else {
                    bail!(
                        "{} did not supply published_at for {}",
                        self.provider,
                        change.name
                    );
                };
                if date > cutoff {
                    continue;
                }
            }
            self.changes.push(change);
        }
        Ok(())
    }
}

pub(super) struct Runner<'a> {
    pub work: &'a Path,
    pub env: &'a BTreeMap<String, String>,
    pub remove: &'a BTreeSet<String>,
}

impl Runner<'_> {
    fn invoke(&self, cmd: &DepsCommand, input: &Request<'_>, stdout: Stdio) -> Result<()> {
        let mut stdin = tempfile::tempfile()?;
        serde_json::to_writer(&mut stdin, input)?;
        stdin.rewind()?;
        let mut child = CmdLineRunner::new(&cmd.program).never_raw();
        if let Some((body, flags)) = cmd.args.split_last() {
            child = child.cmd_body_args(flags, body);
        }
        for key in self.remove {
            child = child.env_remove(key);
        }
        child = child.current_dir(self.work).envs(self.env).envs(&cmd.env);
        if !cmd.inline && self.remove.contains("GITHUB_TOKEN") {
            child = child.env("MISE_DEPS_ANONYMOUS", "1");
        }
        child
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::inherit())
            .execute()
            .wrap_err_with(|| format!("running {}", cmd.description))
    }

    pub(super) fn run(
        &self,
        provider: &Provider,
        plan: &DepsCommand,
        apply: &DepsCommand,
        dry_run: bool,
    ) -> Result<bool> {
        let options = &provider.selection;
        let mut request = self.plan(provider, plan)?;
        if !dry_run && let Some(breaking) = options.breaking {
            // As the group splits them: a package with a breaking change in
            // any file moves as a whole, its other changes with it.
            let breaking_packages = request
                .changes
                .iter()
                .filter(|change| change.breaking)
                .map(|change| change.name.clone())
                .collect::<BTreeSet<_>>();
            let (keep, defer): (Vec<_>, Vec<_>) = std::mem::take(&mut request.changes)
                .into_iter()
                .partition(|change| breaking_packages.contains(&change.name) == breaking);
            for change in defer {
                info!(
                    "{}: {} {} -> {} is {} now, so it waits for a later run on its own branch",
                    provider.name,
                    change.name,
                    change.from,
                    change.to,
                    if breaking {
                        "no longer breaking"
                    } else {
                        "breaking"
                    }
                );
            }
            request.changes = keep;
        }
        if options.json {
            miseprintln!("{}", serde_json::to_string(&request.changes)?);
        } else {
            for change in &request.changes {
                miseprintln!(
                    "{}: {} {} -> {}",
                    change.path.display(),
                    change.name,
                    change.from,
                    change.to
                );
            }
        }
        if dry_run {
            return Ok(false);
        }
        if request.changes.is_empty() {
            provider.record_applied(vec![]);
            return Ok(false);
        }
        self.invoke(apply, &request, Stdio::inherit())?;
        // Apply has to make every change it was given: one it left, which
        // the planner proposes again from where it was, to any version,
        // would be in the commit's update trailers without being in it.
        let left = self
            .plan(provider, plan)?
            .changes
            .into_iter()
            .filter(|again| {
                request.changes.iter().any(|change| {
                    (&change.path, &change.name, &change.from)
                        == (&again.path, &again.name, &again.from)
                })
            })
            .map(|change| format!("{} {} -> {}", change.name, change.from, change.to))
            .collect::<Vec<_>>();
        if !left.is_empty() {
            bail!(
                "{} applied its update without making {}",
                provider.name,
                left.join(", ")
            );
        }
        provider.record_applied(
            request
                .changes
                .into_iter()
                .map(|change| Planned {
                    path: change.path.to_string_lossy().into_owned(),
                    name: change.name,
                    from: change.from,
                    to: change.to,
                    breaking: change.breaking,
                })
                .collect(),
        );
        Ok(true)
    }

    /// The changes `provider`'s planner proposes for its selection, as mise
    /// keeps them, without applying anything.
    pub(super) fn changes(&self, provider: &Provider, plan: &DepsCommand) -> Result<Vec<Planned>> {
        Ok(self
            .plan(provider, plan)?
            .changes
            .into_iter()
            .map(|change| Planned {
                path: change.path.to_string_lossy().into_owned(),
                name: change.name,
                from: change.from,
                to: change.to,
                breaking: change.breaking,
            })
            .collect())
    }

    fn plan<'a>(&self, provider: &'a Provider, plan: &DepsCommand) -> Result<Request<'a>> {
        let options = &provider.selection;
        let mut request = Request {
            version: 1,
            provider: &provider.name,
            files: provider
                .files
                .iter()
                .map(|p| p.strip_prefix(&provider.root))
                .collect::<Result<_, _>>()?,
            packages: &options.packages,
            limits: &options.limits,
            bump: options.bump,
            cutoff: provider.cutoff,
            changes: vec![],
        };
        // A planner cannot smuggle an unselected change into apply.
        // Give it an independent copy, discarded even on success.
        let temp = super::super::private_tempdir()?;
        for path in &request.files {
            let copy = temp.path().join(path);
            std::fs::create_dir_all(copy.parent().expect("project file"))?;
            std::fs::copy(self.work.join(path), copy)?;
        }
        let planner = Runner {
            work: temp.path(),
            ..*self
        };
        // A background process may inherit stdout. Wait only for the
        // planner's exit, without waiting for descendants to close a pipe.
        let output = if plan.inline {
            let mut output = tempfile::tempfile()?;
            planner.invoke(plan, &request, output.try_clone()?.into())?;
            output.rewind()?;
            output
        } else {
            // A Lua hook can launch other commands that inherit stdout.
            // Keep its return value separate from that diagnostic stream.
            let result = super::super::private_tempdir()?;
            let path = result.path().join("plan.json");
            let mut hook = plan.clone();
            hook.env.insert(
                "MISE_DEPS_PLAN_OUTPUT".into(),
                path.to_string_lossy().into_owned(),
            );
            planner.invoke(&hook, &request, Stdio::null())?;
            std::fs::File::open(path)?
        };
        let changes = serde_json::from_reader(output)
            .wrap_err_with(|| format!("invalid upgrade plan from {}", provider.name))?;
        request.select(changes)?;
        Ok(request)
    }
}
