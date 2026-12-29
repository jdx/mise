//! Skills from a `git::` source: any repository git can reach, with git's own
//! authentication (an SSH agent, credential helpers).
//!
//! mise keeps a bare repository per source and reads trees and blobs out of
//! it. Nothing is checked out, so no hook, filter or line-ending conversion
//! changes the files, which are the same on every machine.

use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail, ensure, err};
use jiff::Timestamp;

use crate::config::Settings;
use crate::config::settings::SettingsExt;
use crate::ui::progress_report::SingleReport;
use crate::versions_host::GithubContentsEntry;
use crate::{file, git, github};

/// As for a GitHub repository, so that naming a large tree fails early.
const MAX_ENTRIES: usize = 1024;

/// What `ls-remote` appends to a tag to list the commit it stands for. Never
/// passed to git, as MSYS2 would expand the braces.
const PEELED: &str = concat!("^{", "}");

/// The transports git may use, which keeps out `ext::` and other helpers that
/// run commands.
const PROTOCOLS: &str = "file:http:https:ssh";

/// What a `git::` source does not hold.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct NotFound(String);

/// The repository of one `git::` source.
#[derive(Debug, Clone)]
pub(super) struct GitRepo {
    /// What follows `git::`.
    pub(super) url: String,
    /// The bare repository mise fetches into.
    pub(super) dir: PathBuf,
}

impl GitRepo {
    /// The commit `git_ref`, a branch, tag, full SHA or `HEAD`, names now. A
    /// branch wins over a tag of the same name.
    pub(super) async fn resolve(&self, git_ref: &str) -> Result<String> {
        if github::is_full_commit_sha(git_ref) {
            return Ok(git_ref.to_ascii_lowercase());
        }
        Ok(self.lookup(git_ref).await?.0)
    }

    /// The commit `git_ref` names, and whether that name is a tag, which a
    /// release-age cutoff does not move.
    async fn lookup(&self, git_ref: &str) -> Result<(String, bool)> {
        self.ensure_online()?;
        // every ref is listed, as the pattern that would name a tag's commit
        // holds braces, which MSYS2's git expands
        let args = git::ls_remote_args(&[], &self.url, &[]);
        let listing = run(command(), &args)
            .await
            .map(|out| String::from_utf8_lossy(&out).into_owned())
            .wrap_err_with(|| format!("failed to list the refs of {}", self.url))?;
        find_ref(&listing, git_ref).ok_or_else(|| {
            NotFound(format!(
                "{} has no branch or tag {git_ref}; give a commit as its full SHA",
                self.url
            ))
            .into()
        })
    }

    /// [`Self::resolve`] under a release-age cutoff, as for a GitHub
    /// repository: a tag or a SHA is answered however new it is, and anything
    /// else is followed back along its first parents to the newest commit made
    /// by `cutoff`. While the ref still holds `keep`, a cutoff only moves
    /// anyone from it to a commit that descends from it.
    pub(super) async fn resolve_before(
        &self,
        git_ref: &str,
        cutoff: Timestamp,
        keep: Option<&str>,
    ) -> Result<String> {
        if github::is_full_commit_sha(git_ref) {
            return Ok(git_ref.to_ascii_lowercase());
        }
        let (tip, is_tag) = self.lookup(git_ref).await?;
        if is_tag {
            return Ok(tip);
        }
        self.fetch(&tip, true).await?;
        let log = self
            .text(&["log", "--first-parent", "--format=%H %ct", &tip, "--"])
            .await?;
        let keep = keep.map(str::to_ascii_lowercase);
        let found = log.lines().find_map(|line| {
            let (sha, time) = line.split_once(' ')?;
            let kept = keep.as_deref() == Some(sha);
            let old = time.parse().is_ok_and(|t: i64| t <= cutoff.as_second());
            (kept || old).then(|| sha.to_string())
        });
        if let Some(keep) = keep
            && found.as_deref() != Some(keep.as_str())
            && self.is_ancestor(&keep, &tip).await
        {
            return Ok(match found {
                Some(found) if self.is_ancestor(&keep, &found).await => found,
                _ => keep,
            });
        }
        found.ok_or_else(|| {
            err!(
                "{git_ref} of {} has no commit older than the minimum_release_age cutoff {cutoff}",
                self.url
            )
        })
    }

    /// The directory `dir` at `commit`; an empty `dir` is the root.
    pub(super) async fn list_dir(&self, commit: &str, dir: &str) -> Result<github::RepoDir> {
        self.fetch(commit, false).await?;
        let entries = self
            .tree(commit, dir)
            .await?
            .into_iter()
            .map(|entry| GithubContentsEntry {
                name: entry.name,
                kind: entry.kind.to_string(),
            })
            .collect();
        Ok(github::RepoDir {
            entries,
            private: true,
        })
    }

    /// The path of every file at `commit`, symlinks and submodules left out.
    pub(super) async fn list_files(&self, commit: &str) -> Result<Vec<String>> {
        self.fetch(commit, false).await?;
        let listing = self.output(&["ls-tree", "-r", "-z", commit]).await?;
        let entries = parse_tree(&listing);
        // a path that is not UTF-8 cannot be written to `[skills]`
        let records = listing.split(|b| *b == 0).filter(|r| !r.is_empty()).count();
        if entries.len() < records {
            warn!(
                "left out {} paths of {} that mise cannot read as text",
                records - entries.len(),
                self.url
            );
        }
        Ok(entries
            .into_iter()
            .filter(|entry| entry.kind == "file")
            .map(|entry| entry.name)
            .collect())
    }

    /// Write the skill directory `dir` at `commit` into `dest`, leaving out
    /// symlinks and submodules.
    pub(super) async fn fetch_dir(
        &self,
        commit: &str,
        dir: &str,
        dest: &Path,
        pr: &dyn SingleReport,
    ) -> Result<()> {
        pr.set_message(format!("fetch {}", self.url));
        self.fetch(commit, false).await?;
        let mut dirs = vec![(dir.to_string(), dest.to_path_buf())];
        let mut listed = 0;
        let mut skill_dir = true;
        while let Some((dir, dest)) = dirs.pop() {
            let entries = self.tree(commit, &dir).await?;
            listed += entries.len();
            ensure!(
                listed <= MAX_ENTRIES,
                "{} holds more than {MAX_ENTRIES} files and directories there",
                self.url
            );
            if skill_dir {
                if !entries
                    .iter()
                    .any(|e| e.name == "SKILL.md" && e.kind == "file")
                {
                    return Err(crate::packslip::NoSkillMd::new(&self.url, &dir, commit).into());
                }
                skill_dir = false;
            }
            file::create_dir_all(&dest)?;
            for entry in entries {
                if !file::is_plain_file_name(&entry.name) {
                    continue;
                }
                let target = dest.join(&entry.name);
                match entry.kind {
                    "dir" => {
                        let path = match dir.as_str() {
                            "" => entry.name,
                            dir => format!("{dir}/{}", entry.name),
                        };
                        dirs.push((path, target));
                    }
                    "file" => {
                        let blob = self.output(&["cat-file", "blob", &entry.oid]).await?;
                        file::write(&target, blob)?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Get `commit` into the bare repository, with its history if `history`.
    async fn fetch(&self, commit: &str, history: bool) -> Result<()> {
        let _lock = super::store_lock(&self.dir).lock()?;
        let shallow = self.dir.join("shallow");
        if self.has(commit).await && !(history && shallow.exists()) {
            return self.retain(commit).await;
        }
        self.ensure_online()?;
        if !self.dir.join("HEAD").exists() {
            file::create_dir_all(&self.dir)?;
            // Git before 2.29 knows no `--object-format`, so it is only given
            // for SHA-256, and a user's default of that is overridden
            let mut cmd = command();
            cmd.env_remove("GIT_DEFAULT_HASH")
                .args(["-c", "init.defaultObjectFormat=sha1"]);
            let mut args = vec!["init", "--quiet", "--bare"];
            args.extend((commit.len() == 64).then_some("--object-format=sha256"));
            cmd.arg("--git-dir").arg(&self.dir);
            run(cmd, &args).await?;
        }
        let depth = if !history {
            Some("--depth=1")
        } else {
            shallow.exists().then_some("--unshallow")
        };
        // a ref of its own keeps git from collecting the commit
        let refspec = format!("+{commit}:refs/mise/{commit}");
        let mut args = vec!["fetch", "--quiet", "--no-tags"];
        args.extend(depth);
        args.extend(["--", &self.url, &refspec]);
        if let Err(err) = self.output(&args).await {
            // a server may refuse to be asked for a commit, so take every ref
            debug!("fetching {commit} of {}: {err:#}", self.url);
            let mut args = vec!["fetch", "--quiet"];
            args.extend(shallow.exists().then_some("--unshallow"));
            args.extend([
                "--",
                &self.url,
                "+refs/heads/*:refs/heads/*",
                "+refs/tags/*:refs/tags/*",
            ]);
            self.output(&args)
                .await
                .wrap_err_with(|| format!("failed to fetch {}", self.url))?;
        }
        if !self.has(commit).await {
            return Err(NotFound(format!("{} has no commit {commit}", self.url)).into());
        }
        self.retain(commit).await
    }

    /// Give `commit` a ref of its own, however it arrived: the remote may move
    /// the others away from a commit a lockfile still pins.
    async fn retain(&self, commit: &str) -> Result<()> {
        self.output(&["update-ref", &format!("refs/mise/{commit}"), commit])
            .await?;
        Ok(())
    }

    async fn has(&self, commit: &str) -> bool {
        self.dir.join("HEAD").exists()
            && self
                .text(&["cat-file", "-t", commit])
                .await
                // a tag's SHA stands for its commit
                .is_ok_and(|kind| matches!(kind.trim(), "commit" | "tag"))
    }

    async fn is_ancestor(&self, ancestor: &str, commit: &str) -> bool {
        self.output(&["merge-base", "--is-ancestor", ancestor, commit])
            .await
            .is_ok()
    }

    async fn tree(&self, commit: &str, dir: &str) -> Result<Vec<TreeEntry>> {
        let tree = match dir {
            "" => commit.to_string(),
            dir => format!("{commit}:{dir}"),
        };
        if !dir.is_empty() {
            let kind = self.text(&["cat-file", "-t", &tree]).await;
            if !kind.is_ok_and(|kind| kind.trim() == "tree") {
                return Err(NotFound(format!(
                    "{dir} is not a directory of {} at {commit}",
                    self.url
                ))
                .into());
            }
        }
        let listing = self.output(&["ls-tree", "-z", &tree]).await?;
        Ok(parse_tree(&listing))
    }

    fn ensure_online(&self) -> Result<()> {
        ensure!(
            !Settings::get().offline(),
            "offline mode is on, so mise does not fetch {}",
            self.url
        );
        Ok(())
    }

    async fn text(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.output(args).await?).into_owned())
    }

    /// Run git on the bare repository.
    async fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = command();
        cmd.arg("--git-dir").arg(&self.dir);
        run(cmd, args).await
    }
}

/// A git command away from the current directory's config, which never stops
/// to ask for anything.
fn command() -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    git::detach_git_command(cmd.as_std_mut());
    cmd.env("GIT_ALLOW_PROTOCOL", PROTOCOLS)
        // a prompt would hang behind the progress bar
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn run(mut cmd: tokio::process::Command, args: &[&str]) -> Result<Vec<u8>> {
    let output = cmd
        .args(args)
        .output()
        .await
        .wrap_err("failed to run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// The commit `git_ref` names in the output of `git ls-remote`, and whether it
/// is a tag's.
fn find_ref(listing: &str, git_ref: &str) -> Option<(String, bool)> {
    let find = |name: &str| {
        listing.lines().find_map(|line| {
            let (sha, found) = line.split_once('\t')?;
            (found == name && github::is_full_commit_sha(sha)).then(|| sha.to_ascii_lowercase())
        })
    };
    // an annotated tag is listed as itself and, suffixed, as its commit
    let tag = |name: &str| find(&[name, PEELED].concat()).or_else(|| find(name));
    if git_ref == "HEAD" {
        return find("HEAD").map(|sha| (sha, false));
    }
    if git_ref.starts_with("refs/tags/") {
        return tag(git_ref).map(|sha| (sha, true));
    }
    if git_ref.starts_with("refs/") {
        return find(git_ref).map(|sha| (sha, false));
    }
    find(&format!("refs/heads/{git_ref}"))
        .map(|sha| (sha, false))
        .or_else(|| tag(&format!("refs/tags/{git_ref}")).map(|sha| (sha, true)))
}

#[derive(Debug, PartialEq, Eq)]
struct TreeEntry {
    name: String,
    /// `file`, `dir`, `symlink` or `submodule`, as a GitHub listing says.
    kind: &'static str,
    oid: String,
}

/// The entries of `git ls-tree -z`.
fn parse_tree(listing: &[u8]) -> Vec<TreeEntry> {
    listing
        .split(|b| *b == 0)
        .filter_map(|record| {
            let (meta, name) = std::str::from_utf8(record).ok()?.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (mode, _, oid) = (meta.next()?, meta.next()?, meta.next()?);
            let kind = match mode {
                "040000" => "dir",
                "120000" => "symlink",
                "160000" => "submodule",
                _ => "file",
            };
            Some(TreeEntry {
                name: name.to_string(),
                kind,
                oid: oid.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    #[test]
    fn a_ref_is_found_by_name() {
        let listing = format!(
            "{A}\tHEAD\n{A}\trefs/heads/main\n{B}\trefs/tags/v1\n{C}\trefs/tags/v1{PEELED}\n{B}\trefs/tags/main\n"
        );
        let found = |name| find_ref(&listing, name);
        assert_eq!(found("HEAD"), Some((A.to_string(), false)));
        assert_eq!(found("main"), Some((A.to_string(), false)));
        assert_eq!(found("v1"), Some((C.to_string(), true)));
        assert_eq!(found("refs/tags/main"), Some((B.to_string(), true)));
        assert_eq!(found("ain"), None);
    }

    #[test]
    fn a_tree_is_read() {
        let listing =
            format!("100644 blob {A}\tSKILL.md\x00040000 tree {B}\ta b\x00120000 blob {C}\tlink\0");
        let entries = parse_tree(listing.as_bytes());
        let kinds: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(
            kinds,
            [("SKILL.md", "file"), ("a b", "dir"), ("link", "symlink")]
        );
    }
}
