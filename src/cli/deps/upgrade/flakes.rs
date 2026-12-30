//! Updates the inputs of the project's Nix flake in `flake.lock`, as
//! `mise nix update` does. jdix resolves them in this process: no `nix` is
//! run, no output of the flake is evaluated, and nothing is built.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use jdx_err::{Result, WrapErr, bail};
use serde_json::Value;

use super::DepsUpgrade;
use super::planner::{Plan, Planner, Takes};

const FLAKE: &str = "flake.nix";
const LOCK: &str = "flake.lock";

pub(super) struct Flake;

#[async_trait(?Send)]
impl Planner for Flake {
    fn name(&self) -> &'static str {
        "nix"
    }

    fn title(&self) -> &'static str {
        "Update Nix flake inputs"
    }

    fn takes(&self) -> Takes {
        Takes {
            // An input moves along the branch flake.nix names, and a
            // different branch is a choice, not a newer version.
            bump: false,
            // A lock knows when a commit was made, not when it reached the
            // branch, and a branch has no list of what it pointed to before.
            release_age: false,
            exclude_path: false,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(cfg!(nix_store) && root.join(FLAKE).is_file() && root.join(LOCK).is_file())
    }

    fn locks(&self, _root: &Path) -> Result<Vec<PathBuf>> {
        Ok(vec![LOCK.into()])
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts).await
    }

    async fn names(&self, root: &Path, _opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        root_inputs(&read_lock(root)?)
    }
}

fn read_lock(root: &Path) -> Result<String> {
    for name in [FLAKE, LOCK] {
        let path = root.join(name);
        if !path.is_file() {
            bail!(
                "nix needs {}{}",
                path.display(),
                match name {
                    LOCK => "; create it with `mise nix lock`",
                    _ => "",
                }
            );
        }
    }
    let path = root.join(LOCK);
    // It could lead out of the project, which is not trusted yet.
    if path.symlink_metadata()?.is_symlink() {
        bail!(
            "{} is a symlink, which mise does not follow",
            path.display()
        );
    }
    std::fs::read_to_string(&path).wrap_err_with(|| format!("reading {}", path.display()))
}

/// The inputs flake.nix has a lock for. One that follows another input has
/// nothing of its own to update.
fn root_inputs(lock: &str) -> Result<BTreeSet<String>> {
    let lock: Value = serde_json::from_str(lock).wrap_err("reading flake.lock")?;
    let root = lock["root"].as_str().unwrap_or("root");
    let inputs = lock["nodes"][root]["inputs"].as_object();
    let locked = inputs
        .into_iter()
        .flatten()
        .filter(|(_, node)| node.is_string());
    Ok(locked.map(|(name, _)| name.clone()).collect())
}

/// The inputs to resolve again: an empty list for every one, and None when
/// there is nothing to do.
fn selected(
    inputs: &BTreeSet<String>,
    only: &[String],
    exclude: &[String],
) -> Result<Option<Vec<String>>> {
    if let Some(name) = only.iter().find(|name| !inputs.contains(*name)) {
        bail!(
            "{LOCK} has no input named {name} to update; `mise nix lock` adds one that is new in {FLAKE}"
        );
    }
    // Also when the lock has none, since flake.nix can have a first one now.
    if only.is_empty() && exclude.is_empty() {
        return Ok(Some(vec![]));
    }
    let takes =
        |name: &&String| (only.is_empty() || only.contains(name)) && !exclude.contains(name);
    let names: Vec<_> = inputs.iter().filter(takes).cloned().collect();
    Ok(match names.len() {
        0 => None,
        n if n == inputs.len() => Some(vec![]),
        _ => Some(names),
    })
}

#[cfg(not(nix_store))]
async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    selected(
        &root_inputs(&read_lock(root)?)?,
        &opts.package,
        &opts.exclude_package,
    )?;
    bail!(
        "updating a Nix flake requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
    )
}

#[cfg(nix_store)]
async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    use super::planner::Change;
    use crate::backend::nix_flake::relock;

    let lock = read_lock(root)?;
    let inputs = root_inputs(&lock)?;
    let mut plan = Plan::default();
    let Some(names) = selected(&inputs, &opts.package, &opts.exclude_package)? else {
        return Ok(plan);
    };
    let config = crate::config::Config::get().await?;
    let relock = relock(config, names).await?;
    // The names were selected from this lock.
    if relock.before != lock {
        bail!("{LOCK} changed while upgrading dependencies");
    }
    // The new lock is for these declarations, which flake.nix can have in
    // another file of the project.
    let flake = dunce::canonicalize(root.join(FLAKE))?;
    plan.edit(root, &flake, relock.declared.clone(), relock.declared);
    plan.edit(root, Path::new(LOCK), relock.before, relock.after);
    for change in relock.changes {
        let pin = |at: Option<&crate::backend::nix_flake::LockedAt>| {
            at.map(|at| Pin::new(&at.address, at.last_modified))
        };
        let (from, to) = (pin(change.from.as_ref()), pin(change.to.as_ref()));
        // Only the lock knows where an input was that flake.nix no longer has.
        let from = match to {
            None => from.or_else(|| locked_at(&lock, &change.input)),
            Some(_) => from,
        };
        let release = match (&from, &to) {
            (Some(from), Some(to)) => compare(from, to),
            _ => None,
        };
        let moved = |same: &dyn Fn(&Pin) -> String, pin: &Option<Pin>| {
            pin.as_ref().map_or_else(|| "none".to_owned(), same)
        };
        // Another repository can have the same commit.
        let same = from.as_ref().map(|pin| &pin.commit) == to.as_ref().map(|pin| &pin.commit);
        let id = |pin: &Pin| match same {
            true => pin.address.clone(),
            false => pin.commit.clone(),
        };
        let shown = |pin: &Pin| match same {
            true => pin.address.clone(),
            false => pin.shown(),
        };
        plan.changes.push(Change {
            path: LOCK.into(),
            name: change.input,
            from: moved(&id, &from),
            to: moved(&id, &to),
            breaking: false,
            deferred: false,
            undated: false,
            shown: Some((moved(&shown, &from), moved(&shown, &to))),
            release,
        });
    }
    Ok(plan)
}

/// The pin `lock` has for the input at `path`, such as `utils/systems`. None
/// for one that follows another.
#[cfg_attr(not(nix_store), allow(dead_code))]
fn locked_at(lock: &str, path: &str) -> Option<Pin> {
    let lock: Value = serde_json::from_str(lock).ok()?;
    let mut node = lock["root"].as_str()?;
    for name in path.split('/') {
        node = lock["nodes"][node]["inputs"][name].as_str()?;
    }
    let locked = &lock["nodes"][node]["locked"];
    let rev = locked["rev"].as_str().filter(|rev| is_commit(rev));
    let hash = locked["narHash"].as_str();
    let commit = rev.or(hash.filter(|hash| hash.bytes().all(|b| b.is_ascii_graphic())))?;
    Some(Pin::new(commit, locked["lastModified"].as_u64()))
}

/// What a locked address says of the input's version.
#[cfg_attr(not(nix_store), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
struct Pin {
    address: String,
    /// The commit, or for a file, which has none, its hash.
    commit: String,
    last_modified: Option<u64>,
}

#[cfg_attr(not(nix_store), allow(dead_code))]
impl Pin {
    fn new(address: &str, last_modified: Option<u64>) -> Self {
        let (path, query) = address.split_once('?').unwrap_or((address, ""));
        let param = |key: &str| {
            let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
            pairs.find(|(name, _)| *name == key).map(|(_, value)| value)
        };
        let last = path.rsplit('/').next().filter(|last| is_commit(last));
        let commit = param("rev").or(last).or(param("narHash"));
        Self {
            address: address.to_owned(),
            commit: commit.unwrap_or(address).to_owned(),
            last_modified,
        }
    }

    /// The start of the commit, and its date, which says more.
    fn shown(&self) -> String {
        let id = match is_commit(&self.commit) {
            true => &self.commit[..7],
            false => &self.commit,
        };
        let date = self
            .last_modified
            .and_then(|time| i64::try_from(time).ok())
            .and_then(|time| jiff::Timestamp::from_second(time).ok());
        match date {
            Some(date) => format!("{id} ({})", date.strftime("%Y-%m-%d")),
            None => id.to_owned(),
        }
    }

    /// The repository on github.com it is in, as `owner/name`.
    fn github(&self) -> Option<&str> {
        let (path, query) = self.address.split_once('?').unwrap_or((&self.address, ""));
        let repo = path
            .strip_prefix("github:")?
            .strip_suffix(self.commit.as_str())?;
        let repo = repo.strip_suffix('/')?;
        let plain = |part: &str| {
            let word = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
            !part.is_empty() && part.bytes().all(word)
        };
        let (owner, name) = repo.split_once('/')?;
        let elsewhere = query.split('&').any(|pair| pair.starts_with("host="));
        (is_commit(&self.commit) && plain(owner) && plain(name) && !elsewhere).then_some(repo)
    }
}

#[cfg_attr(not(nix_store), allow(dead_code))]
fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The page with the commits between two pins of one GitHub repository.
#[cfg_attr(not(nix_store), allow(dead_code))]
fn compare(from: &Pin, to: &Pin) -> Option<String> {
    let repo = to.github()?;
    (from.github() == Some(repo) && from.commit != to.commit).then(|| {
        format!(
            "https://github.com/{repo}/compare/{}...{}",
            from.commit, to.commit
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "42f17a57f4f6e33b3de3dca0a2a5ea5233169d02";
    const NEW: &str = "825e2028c29b702a4a5f085f08095d12099784f2";

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn names_the_locked_inputs_of_the_root() -> Result<()> {
        let lock = r#"{
          "nodes": {
            "nixpkgs_2": {"locked": {}},
            "systems": {"locked": {}},
            "utils": {"inputs": {"systems": "systems"}, "locked": {}},
            "root": {"inputs": {"nixpkgs": "nixpkgs_2", "utils": "utils", "pkgs": ["nixpkgs"]}}
          },
          "root": "root",
          "version": 7
        }"#;
        assert_eq!(
            Vec::from_iter(root_inputs(lock)?),
            names(&["nixpkgs", "utils"])
        );
        assert!(root_inputs(r#"{"nodes":{"root":{}},"root":"root","version":7}"#)?.is_empty());
        assert!(root_inputs("not JSON").is_err());
        Ok(())
    }

    #[test]
    fn finds_the_pin_of_an_input() {
        let lock = format!(
            r#"{{
              "nodes": {{
                "systems": {{"locked": {{"rev": "{OLD}", "lastModified": 1788746152}}}},
                "data": {{"locked": {{"narHash": "sha256-a="}}}},
                "utils": {{"inputs": {{"systems": "systems", "pkgs": ["data"]}}}},
                "root": {{"inputs": {{"data": "data", "utils": "utils"}}}}
              }},
              "root": "root"
            }}"#
        );
        let shown = |path: &str| locked_at(&lock, path).map(|pin| pin.shown());
        assert_eq!(
            shown("utils/systems").as_deref(),
            Some("42f17a5 (2026-09-07)")
        );
        assert_eq!(shown("data").as_deref(), Some("sha256-a="));
        for none in ["utils", "utils/pkgs", "other"] {
            assert_eq!(shown(none), None);
        }
    }

    #[test]
    fn selects_inputs() -> Result<()> {
        let inputs = BTreeSet::from_iter(names(&["nixpkgs", "utils"]));
        let select =
            |only: &[&str], exclude: &[&str]| selected(&inputs, &names(only), &names(exclude));
        assert_eq!(select(&[], &[])?, Some(vec![]));
        assert_eq!(select(&["utils"], &[])?, Some(names(&["utils"])));
        assert_eq!(select(&[], &["utils"])?, Some(names(&["nixpkgs"])));
        assert_eq!(select(&["utils"], &["utils"])?, None);
        assert!(select(&["other"], &[]).is_err());
        let none = BTreeSet::new();
        assert_eq!(selected(&none, &[], &[])?, Some(vec![]));
        assert_eq!(selected(&none, &[], &names(&["utils"]))?, None);
        Ok(())
    }

    #[test]
    fn reads_what_an_address_pins() {
        let github = |rev: &str| {
            Pin::new(
                &format!("github:NixOS/nixpkgs/{rev}?narHash=sha256-RaKn%3D"),
                Some(1788746152),
            )
        };
        let (old, new) = (github(OLD), github(NEW));
        assert_eq!(old.commit, OLD);
        assert_eq!(old.shown(), "42f17a5 (2026-09-07)");
        assert_eq!(
            compare(&old, &new),
            Some(format!(
                "https://github.com/NixOS/nixpkgs/compare/{OLD}...{NEW}"
            ))
        );
        let tarball = Pin::new(
            &format!("https://example.com/nixexprs.tar.xz?narHash=sha256-a&rev={NEW}"),
            None,
        );
        assert_eq!(tarball.shown(), "825e202");
        assert_eq!(compare(&old, &tarball), None);
        let file = Pin::new("https://example.com/data?narHash=sha256-a", None);
        assert_eq!(file.shown(), "sha256-a");
        let elsewhere = Pin::new(&format!("github:a/b/{NEW}?host=git.example.com"), None);
        assert_eq!(elsewhere.github(), None);
        assert_eq!(
            Pin::new("follows 'nixpkgs'", None).commit,
            "follows 'nixpkgs'"
        );
    }
}
