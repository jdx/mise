//! Remembers the pull requests someone closed, so that the next run does not
//! open the same one again. The description names what its pull request updates
//! in a hidden line, and GitHub keeps the description once the branch is gone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::Result;

use crate::hash::hash_sha256_to_str;

use super::deps_upgrade::PlannedChange;
use super::forge::{Forge, PullCommit, PullRequest};
use super::lock_changes::LockChange;
use super::{GitRepo, Target, ToolChange, has_trailers, is_fixup};

/// Starts the line that names the updates in a description.
const MARKER: &str = "<!-- mise updates:";
/// A description names no updates when there are more than this: it would have
/// no room left. Closing that pull request does not turn its updates down.
const MAX_NAMED: usize = 4000;
/// How many pages of closed pull requests to look through.
const MAX_PAGES: usize = 10;

/// What a pull request updates: a short hash for each version a package or tool
/// moves to. The versions it moves from are left out: whoever turns
/// an update down does not want it from an earlier version either.
#[derive(Debug, Default)]
pub(super) struct Updates(BTreeSet<String>);

impl Updates {
    /// The updates in a commit of `files`, which are in `root`. A lockfile
    /// among `locks` that names no version moved, as when mise cannot read its
    /// format, counts by its content, and so does every file if nothing does.
    pub(super) fn new(
        root: &Path,
        files: &[PathBuf],
        locks: &BTreeSet<PathBuf>,
        tools: &[ToolChange],
        changes: &[PlannedChange],
        lock_changes: &[LockChange],
    ) -> Self {
        let mut updates = BTreeSet::new();
        for tool in tools {
            updates.extend(each(None, &tool.name, &tool.to));
        }
        let mut named = BTreeSet::new();
        for change in changes {
            named.insert(change.path.as_path());
            updates.insert(update(Some(&change.path), &change.name, &change.to));
        }
        for change in lock_changes {
            named.insert(change.path());
            updates.extend(each(Some(change.path()), change.name(), change.to()));
        }
        let nothing_named = updates.is_empty();
        for file in files {
            // go.sum follows go.mod, which names the versions.
            let source = match file.file_name().is_some_and(|name| name == "go.sum") {
                true => file.with_file_name("go.mod"),
                false => file.clone(),
            };
            if nothing_named || (locks.contains(file) && !named.contains(source.as_path())) {
                let bytes = std::fs::read(root.join(file)).unwrap_or_default();
                let content = hash_sha256_to_str(&String::from_utf8_lossy(&bytes));
                updates.insert(update(Some(file), "", &content));
            }
        }
        Self(updates)
    }

    /// The latest pull request someone closed, if every one of these updates
    /// was in a pull request that was closed rather than merged. One mise
    /// closed names no updates. One with commits that are neither mise's nor
    /// fixups does not count: closing it, or deleting its branch, is how
    /// someone who took those commits over lets mise update the branch again.
    pub(super) async fn turned_down(
        &self,
        git: &GitRepo,
        repo: &dyn Forge,
        target: &Target,
        fixup_authors: &[String],
    ) -> Result<Option<PullRequest>> {
        let mut left = self.0.clone();
        let mut latest = None;
        for page in 1..=MAX_PAGES {
            let (branch, base) = (&target.branch, &target.base);
            let (pulls, more) = repo.closed_pulls(branch, base, page).await?;
            for pull in pulls {
                let closed = pull.body.as_deref().map(named_in).unwrap_or_default();
                if left.is_disjoint(&closed) {
                    continue;
                }
                let mut commits = repo.pull_commits(pull.number).await?;
                if let Some(commits) = &mut commits {
                    git.read_commits(repo, commits);
                }
                if commits.is_some_and(|commits| only_own(&commits, branch, fixup_authors)) {
                    left.retain(|update| !closed.contains(update));
                    latest.get_or_insert(pull);
                }
                if left.is_empty() {
                    return Ok(latest);
                }
            }
            if !more {
                break;
            }
        }
        Ok(None)
    }
}

/// Whether a pull request for `branch` had mise's commit and its fixups alone.
/// A merge brings in other commits, whoever made it. A commit whose tree is
/// not known may be someone's amend of mise's, or a merge, so it does not
/// count: at worst, an update someone declined is offered once more.
fn only_own(commits: &[PullCommit], branch: &str, fixup_authors: &[String]) -> bool {
    !commits.is_empty()
        && commits.iter().all(|commit| {
            commit.tree.as_ref().is_some_and(|tree| {
                commit.parents <= 1
                    && (has_trailers(&commit.message, branch, tree)
                        || is_fixup(&commit.message, &commit.author, branch, fixup_authors))
            })
        })
}

/// The hidden line that names the updates, or nothing without any to name.
impl std::fmt::Display for Updates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() || self.0.len() > MAX_NAMED {
            return Ok(());
        }
        writeln!(f, "{MARKER} {} -->", self.0.iter().join(" "))
    }
}

fn update(path: Option<&Path>, name: &str, to: &str) -> String {
    let path = path.map(|path| path.iter().map(|c| c.to_string_lossy()).join("/"));
    // Short, since a pull request is only skipped when every update matches.
    hash_sha256_to_str(&serde_json::json!([path, name, to]).to_string())[..8].to_string()
}

/// Each version of `to` on its own, as one can land without the others. A
/// package that goes moves to none.
fn each(path: Option<&Path>, name: &str, to: &[String]) -> Vec<String> {
    if to.is_empty() {
        return vec![update(path, name, "")];
    }
    to.iter().map(|to| update(path, name, to)).collect()
}

/// The updates a description names.
fn named_in(body: &str) -> BTreeSet<String> {
    body.lines()
        .filter_map(|line| line.trim().strip_prefix(MARKER)?.strip_suffix("-->"))
        .flat_map(|names| names.split_whitespace().map(str::to_string))
        .collect()
}

/// `body` without the line that names its updates.
pub(super) fn without_updates(body: &str) -> String {
    body.split_inclusive('\n')
        .filter(|line| !line.trim().starts_with(MARKER))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn updates(moves: &[(&str, &str, &str)]) -> Updates {
        let changes = moves
            .iter()
            .map(|(name, from, to)| PlannedChange {
                path: "Cargo.toml".into(),
                name: name.to_string(),
                from: from.to_string(),
                to: to.to_string(),
                shown: None,
                release: None,
                planner: None,
            })
            .collect_vec();
        Updates::new(Path::new(""), &[], &BTreeSet::new(), &[], &changes, &[])
    }

    #[test]
    fn a_description_names_its_updates_by_the_version_they_move_to() {
        let body = format!(
            "table\n\n{}<!-- end -->\n",
            updates(&[("toml", "0.8", "1")])
        );
        assert_eq!(named_in(&body), updates(&[("toml", "0.7", "1")]).0);
        assert_ne!(named_in(&body), updates(&[("toml", "0.8", "2")]).0);
        // GitHub can send a description back with CRLF line ends.
        assert_eq!(named_in(&body.replace('\n', "\r\n")), named_in(&body));
        assert_eq!(without_updates(&body), "table\n\n<!-- end -->\n");
        assert_eq!(named_in(&without_updates(&body)), BTreeSet::new());
        assert_eq!(Updates::default().to_string(), "");
    }

    #[test]
    fn each_version_counts_on_its_own() {
        let to = |versions: &[&str]| {
            let versions = versions.iter().map(|v| v.to_string()).collect_vec();
            each(None, "windows-sys", &versions)
        };
        assert_eq!(to(&["1.1.0", "2.1.0"])[1..], to(&["2.1.0"]));
        assert_eq!(to(&[]).len(), 1);
    }

    #[test]
    fn commits_someone_added_are_told_from_mises() {
        let commit = |tree: &str, email: &str, message: &str| PullCommit {
            sha: "0".into(),
            message: message.into(),
            author: email.into(),
            tree: Some(tree.into()),
            parents: 1,
        };
        let own = "Upgrade\n\nMise-Upgrade-Branch: mise/upgrade\nMise-Upgrade-Tree: abc\n";
        let bot = ["bot@example.com".to_string()];
        let only_own = |commits: &[PullCommit]| only_own(commits, "mise/upgrade", &bot);
        let mise = || commit("abc", "mise@example.com", own);
        assert!(only_own(&[mise()]));
        assert!(only_own(&[mise(), commit("def", &bot[0], "Relock")]));
        assert!(!only_own(&[mise(), commit("def", "me@example.com", "Fix")]));
        let mut merge = commit("def", &bot[0], "Merge");
        merge.parents = 2;
        assert!(!only_own(&[mise(), merge]));
        // An amended commit no longer has the tree it names.
        let mut amended = commit("def", "me@example.com", own);
        assert!(!only_own(std::slice::from_ref(&amended)));
        // Nor does one that nobody could read count as mise's.
        amended.tree = None;
        assert!(!only_own(&[amended]));
        let mut unread = commit("def", &bot[0], "Relock");
        unread.tree = None;
        assert!(!only_own(&[mise(), unread]));
        assert!(!only_own(&[]));
    }

    #[test]
    fn too_many_updates_are_not_named() {
        let names = (0..=MAX_NAMED).map(|i| format!("p{i}")).collect_vec();
        let moves = names.iter().map(|n| (n.as_str(), "1", "2")).collect_vec();
        assert_eq!(updates(&moves).to_string(), "");
        assert!(named_in(&updates(&moves[1..]).to_string()).len() > MAX_NAMED - 10);
    }

    #[test]
    fn a_file_that_names_no_version_counts_by_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let files = [PathBuf::from("mix.lock")];
        let read = || {
            let locks = BTreeSet::new();
            Updates::new(dir.path(), &files, &locks, &[], &[], &[]).0
        };
        std::fs::write(dir.path().join("mix.lock"), "one").unwrap();
        let one = read();
        assert_eq!(one.len(), 1);
        std::fs::write(dir.path().join("mix.lock"), "two").unwrap();
        assert_ne!(read(), one);
    }
}
