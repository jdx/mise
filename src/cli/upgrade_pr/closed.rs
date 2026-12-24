//! Remembers the pull requests someone closed, so that the next run does not
//! open the same one again. The description names what its pull request updates
//! in a hidden line, and GitHub keeps the description once the branch is gone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use eyre::Result;
use itertools::Itertools;

use crate::hash::hash_sha256_to_str;

use super::deps_upgrade::PlannedChange;
use super::lock_changes::LockChange;
use super::{GithubRepo, PullCommit, PullRequest, Target, ToolChange, has_trailers, is_fixup};

/// Starts the line that names the updates in a description.
const MARKER: &str = "<!-- mise updates:";
/// More updates than this are named together, to leave the description room.
const MAX_NAMED: usize = 1000;

/// What a pull request updates: a short hash for each package or tool with the
/// versions it moves to. The versions it moves from are left out: whoever turns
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
            updates.insert(update(None, &tool.name, &tool.to));
        }
        let mut named = BTreeSet::new();
        for change in changes {
            named.insert(change.path.as_path());
            let to = std::slice::from_ref(&change.to);
            updates.insert(update(Some(&change.path), &change.name, to));
        }
        for change in lock_changes {
            named.insert(change.path());
            updates.insert(update(Some(change.path()), change.name(), change.to()));
        }
        let nothing_named = updates.is_empty();
        for file in files {
            // go.sum follows go.mod, which names the versions.
            let source = match file.file_name().is_some_and(|name| name == "go.sum") {
                true => file.with_file_name("go.mod"),
                false => file.clone(),
            };
            // A planned change names its file relative to the project, which can
            // be in a subdirectory of the repository.
            let is_named = named.iter().any(|path| source.ends_with(path));
            if nothing_named || (locks.contains(file) && !is_named) {
                let bytes = std::fs::read(root.join(file)).unwrap_or_default();
                let content = hash_sha256_to_str(&String::from_utf8_lossy(&bytes));
                updates.insert(update(Some(file), "", &[content]));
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
        repo: &GithubRepo,
        target: &Target,
        fixup_authors: &[String],
    ) -> Result<Option<PullRequest>> {
        let mut left = self.names();
        let mut latest = None;
        for pull in repo.closed_pulls(&target.branch, &target.base).await? {
            let closed = pull.body.as_deref().map(named_in).unwrap_or_default();
            if left.is_disjoint(&closed) {
                continue;
            }
            let commits = repo.pull_commits(pull.number).await?;
            if only_own(&commits, &target.branch, fixup_authors) {
                left.retain(|update| !closed.contains(update));
                latest.get_or_insert(pull);
            }
            if left.is_empty() {
                return Ok(latest);
            }
        }
        Ok(None)
    }

    fn names(&self) -> BTreeSet<String> {
        if self.0.len() <= MAX_NAMED {
            return self.0.clone();
        }
        BTreeSet::from([short_hash(&self.0.iter().join(" "))])
    }
}

/// Whether a pull request for `branch` had mise's commit and its fixups alone.
fn only_own(commits: &[PullCommit], branch: &str, fixup_authors: &[String]) -> bool {
    !commits.is_empty()
        && commits.iter().all(|PullCommit { commit, .. }| {
            let tree = commit.tree.as_ref().map_or("", |tree| &tree.sha);
            let author = commit.author.as_ref().map_or("", |author| &author.email);
            has_trailers(&commit.message, branch, tree)
                || is_fixup(&commit.message, author, branch, fixup_authors)
        })
}

/// The hidden line that names the updates, or nothing without any.
impl std::fmt::Display for Updates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return Ok(());
        }
        writeln!(f, "{MARKER} {} -->", self.names().iter().join(" "))
    }
}

fn update(path: Option<&Path>, name: &str, to: &[String]) -> String {
    let path = path.map(|path| path.iter().map(|c| c.to_string_lossy()).join("/"));
    short_hash(&serde_json::json!([path, name, to]).to_string())
}

fn short_hash(text: &str) -> String {
    hash_sha256_to_str(text)[..12].to_string()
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
        assert_eq!(named_in(&body), updates(&[("toml", "0.7", "1")]).names());
        assert_ne!(named_in(&body), updates(&[("toml", "0.8", "2")]).names());
        // GitHub can send a description back with CRLF line ends.
        assert_eq!(named_in(&body.replace('\n', "\r\n")), named_in(&body));
        assert_eq!(without_updates(&body), "table\n\n<!-- end -->\n");
        assert_eq!(named_in(&without_updates(&body)), BTreeSet::new());
        assert_eq!(Updates::default().to_string(), "");
    }

    #[test]
    fn commits_someone_added_are_told_from_mises() {
        let commit = |tree: &str, email: &str, message: &str| -> PullCommit {
            serde_json::from_value(serde_json::json!({
                "sha": "0",
                "commit": {
                    "message": message,
                    "author": { "email": email },
                    "tree": { "sha": tree },
                },
            }))
            .unwrap()
        };
        let own = "Upgrade\n\nMise-Upgrade-Branch: mise/upgrade\nMise-Upgrade-Tree: abc\n";
        let bot = ["bot@example.com".to_string()];
        let only_own = |commits: &[PullCommit]| only_own(commits, "mise/upgrade", &bot);
        let mise = || commit("abc", "mise@example.com", own);
        assert!(only_own(&[mise()]));
        assert!(only_own(&[mise(), commit("def", &bot[0], "Relock")]));
        assert!(!only_own(&[mise(), commit("def", "me@example.com", "Fix")]));
        // An amended commit no longer has the tree it names.
        assert!(!only_own(&[commit("def", "me@example.com", own)]));
        assert!(!only_own(&[]));
    }

    #[test]
    fn many_updates_are_named_together() {
        let names = (0..=MAX_NAMED).map(|i| format!("p{i}")).collect_vec();
        let moves = names.iter().map(|n| (n.as_str(), "1", "2")).collect_vec();
        assert_eq!(updates(&moves).names().len(), 1);
        assert_eq!(updates(&moves[1..]).names().len(), MAX_NAMED);
    }

    #[test]
    fn a_file_that_names_no_version_counts_by_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let files = [PathBuf::from("mix.lock")];
        let read = || Updates::new(dir.path(), &files, &BTreeSet::new(), &[], &[], &[]).0;
        std::fs::write(dir.path().join("mix.lock"), "one").unwrap();
        let one = read();
        assert_eq!(one.len(), 1);
        std::fs::write(dir.path().join("mix.lock"), "two").unwrap();
        assert_ne!(read(), one);
    }
}
