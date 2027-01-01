//! Fetch objects without checking out a repository. Only regular blobs in
//! the selected tree can become files (no Git hooks, filters or submodules).
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use jdx_err::{Result, bail, err};
use mise_util::remote_source::{RemoteGitSource, RemoteSource};

pub(super) fn parse(source: &str) -> Result<RemoteGitSource> {
    if source.chars().any(char::is_control) || source.contains('&') || source.contains("{{") {
        bail!("conf.d sources must be static Git directory references");
    }
    let parsed = if let Some(local) = source.strip_prefix("git::file:///") {
        // Keep the same directory and ref checks for local bare repositories.
        RemoteSource::parse_git(&format!("git::https://local/{local}")).map(|mut s| {
            s.url = s.url.replacen("https://local/", "file:///", 1);
            s
        })
    } else {
        RemoteSource::parse_git(source)
    };
    let git = parsed.ok_or_else(|| err!("expected git::<url>.git//<folder>?ref=<ref>"))?;
    crate::system::remote_repository::validate_origin(&git.url)?;
    if git
        .git_ref
        .as_ref()
        .is_some_and(|r| r.contains([':', '*', ' ', '^', '~', '\\']) || r.starts_with('+'))
    {
        bail!("expected a Git branch, tag or commit");
    }
    if crate::config::Settings::get().paranoid.config()
        && !git.git_ref.as_deref().is_some_and(is_sha)
    {
        bail!("paranoid mode requires a full commit SHA for conf.d sources");
    }
    Ok(git)
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn validate_commit(git: &RemoteGitSource, commit: &str) -> Result<()> {
    if !is_sha(commit) {
        bail!("expected a full Git commit SHA for conf.d");
    }
    if let Some(pin) = git.git_ref.as_deref()
        && is_sha(pin)
        && !pin.eq_ignore_ascii_case(commit)
    {
        bail!("the conf.d commit does not match the requested SHA");
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    mise_util::git::sanitize_git_command(&mut cmd);
    let out = cmd
        .current_dir(dir)
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "http.followRedirects=false",
            "-c",
            &mise_util::git::github_credential_config("github.com"),
            "-c",
            &mise_util::git::github_credential_config("github.com:443"),
        ])
        .args(args)
        .output()?;
    if !out.status.success() {
        // A credential helper or insteadOf can put a token in stderr.
        bail!("git {} failed ({})", args[0], out.status);
    }
    Ok(out.stdout)
}

#[derive(Debug, Default)]
pub(super) struct Fetches(BTreeMap<(String, Option<String>), (tempfile::TempDir, String)>);

impl Fetches {
    pub(super) fn resolve(&mut self, source: &RemoteGitSource) -> Result<(&Path, &str)> {
        let key = (source.url.clone(), source.git_ref.clone());
        if let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(key.clone()) {
            use crate::config::{Settings, SettingsExt};
            if Settings::get().offline() && !source.url.starts_with("file:///") {
                bail!("cannot fetch a conf.d folder offline");
            }
            let repo = tempfile::tempdir()?;
            let reference = source.git_ref.as_deref().unwrap_or("HEAD");
            // An object ID supplies its format. For branches and tags use
            // the advertised object ID, independent of init.defaultObjectFormat.
            let size = if is_sha(reference) {
                reference.len()
            } else {
                let refs = git(
                    repo.path(),
                    &["ls-remote", "--", &source.url, "HEAD", reference],
                )?;
                let oid = refs.split(|b| *b == b'\t').next().unwrap_or_default();
                oid.len()
            };
            let format = match size {
                40 => "--object-format=sha1",
                64 => "--object-format=sha256",
                _ => bail!("could not determine the Git object format for conf.d"),
            };
            git(repo.path(), &["init", "--bare", "-q", format])?;
            git(
                repo.path(),
                &[
                    "fetch",
                    "--depth=1",
                    "--no-tags",
                    "--",
                    &source.url,
                    reference,
                ],
            )?;
            let rev = git(
                repo.path(),
                &["log", "-1", "--format=%H", "FETCH_HEAD", "--"],
            )?;
            let commit = String::from_utf8(rev)?.trim().to_owned();
            validate_commit(source, &commit)?;
            entry.insert((repo, commit));
        }
        let (repo, sha) = &self.0[&key];
        Ok((repo.path(), sha))
    }
}

fn safe_path(name: &str) -> Result<PathBuf> {
    if name.contains(['\\', ':'])
        || name.chars().any(char::is_control)
        || name.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || part.eq_ignore_ascii_case(".git")
                || part.ends_with([' ', '.'])
        })
    {
        bail!("unsafe path in Git folder");
    }
    Ok(name.into())
}

pub(super) fn export(
    repo: &Path,
    commit: &str,
    folder: &str,
    dest: &Path,
) -> Result<BTreeSet<String>> {
    let mut executables = BTreeSet::new();
    let tree = format!("{commit}:{folder}");
    let files = git(repo, &["ls-tree", "-rlz", &tree])?;
    let mut total = 0u64;
    for (i, record) in files
        .split(|b| *b == 0)
        .filter(|r| !r.is_empty())
        .enumerate()
    {
        let (meta, name) = std::str::from_utf8(record)?
            .split_once('\t')
            .ok_or_else(|| err!("invalid Git tree"))?;
        let fields = meta.split_whitespace().collect::<Vec<_>>();
        let [mode @ ("100644" | "100755"), "blob", oid, size] = fields.as_slice() else {
            bail!("conf.d folders may contain only regular files, no links or submodules");
        };
        total = total.saturating_add(size.parse()?);
        if i >= 10000 || total > 100 * 1024 * 1024 {
            bail!("conf.d folder exceeds 10000 files or 100 MiB");
        }
        let path = dest.join(safe_path(name)?);
        fs::create_dir_all(path.parent().unwrap())?;
        let bytes = git(repo, &["cat-file", "blob", oid])?;
        use std::io::Write;
        fs::File::create_new(&path)?.write_all(&bytes)?;
        if *mode == "100755" {
            executables.insert(name.to_owned());
        }
    }
    Ok(executables)
}
