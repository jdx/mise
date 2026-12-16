//! The provider owns ecosystem-specific resolution. Mise decides which
//! proposed changes reach apply. A file-backed stdin avoids a pipe deadlock
//! with commands which emit diagnostics before reading the request.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Seek;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use eyre::{Result, WrapErr, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{DepsCommand, Provider};

#[derive(Debug, Default, Clone)]
pub(in crate::cli::deps::upgrade) struct Selection {
    pub bump: bool,
    pub packages: Vec<String>,
    pub json: bool,
}

#[derive(Serialize)]
struct Request<'a> {
    version: u8,
    provider: &'a str,
    files: Vec<&'a Path>,
    bump: bool,
    packages: &'a [String],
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
            if !self.packages.is_empty() && !self.packages.contains(&change.name) {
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

fn command(cmd: &DepsCommand) -> Command {
    #[cfg(windows)]
    if cmd.inline
        && let Some((body, flags)) = cmd.args.split_last()
        && let Some(command) = crate::path::cmd_verbatim_command(&cmd.program, flags, body)
    {
        return command;
    }
    let mut command = Command::new(&cmd.program);
    command.args(&cmd.args);
    command
}

impl Runner<'_> {
    fn invoke(&self, cmd: &DepsCommand, input: &Request<'_>) -> Result<Vec<u8>> {
        let mut stdin = tempfile::tempfile()?;
        serde_json::to_writer(&mut stdin, input)?;
        stdin.rewind()?;
        let mut child = command(cmd);
        for key in self.remove {
            child.env_remove(key);
        }
        let output = child
            .current_dir(self.work)
            .envs(self.env)
            .envs(&cmd.env)
            .stdin(stdin)
            .stderr(Stdio::inherit())
            .output()
            .wrap_err_with(|| format!("running {}", cmd.description))?;
        if !output.status.success() {
            bail!("{} failed with {}", cmd.description, output.status);
        }
        Ok(output.stdout)
    }

    pub(super) fn run(
        &self,
        provider: &Provider,
        plan: &DepsCommand,
        apply: &DepsCommand,
        dry_run: bool,
    ) -> Result<bool> {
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
            bump: options.bump,
            cutoff: provider.cutoff,
            changes: vec![],
        };
        // A planner cannot smuggle an unselected change into apply.
        // Give it an independent copy, discarded even on success.
        let temp = tempfile::tempdir()?;
        for path in &request.files {
            let copy = temp.path().join(path);
            std::fs::create_dir_all(copy.parent().expect("project file"))?;
            std::fs::copy(self.work.join(path), copy)?;
        }
        let planner = Runner {
            work: temp.path(),
            ..*self
        };
        let output = planner.invoke(plan, &request)?;
        let changes = serde_json::from_slice(&output)
            .wrap_err_with(|| format!("invalid upgrade plan from {}", provider.name))?;
        request.select(changes)?;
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
        if dry_run || request.changes.is_empty() {
            return Ok(false);
        }
        self.invoke(apply, &request)?;
        Ok(true)
    }
}
