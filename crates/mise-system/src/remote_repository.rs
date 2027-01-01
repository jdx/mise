//! Transfer a pinned repository without copying its configuration or credentials.
use jdx_err::{Context, Result, bail};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Output},
};

#[derive(Debug)]
pub struct Source {
    _directory: tempfile::TempDir,
    pub bundle: PathBuf,
    pub revision: String,
    pub origin: String,
    /// `?ref=` named the bundled branch, so the target's checkout must be on
    /// it rather than on whatever branch it already has.
    pub requested_branch: bool,
}

/// How the target installs the transferred revision.
pub struct InstallOptions {
    pub update: bool,
    pub yes: bool,
    pub dry_run: bool,
    /// An existing checkout must be on the transferred branch; `update`
    /// switches it there.
    pub require_branch: bool,
}

/// What git said about a failed command, for the end of an error message.
/// `validate_origin` keeps credentials out of the origin itself, but
/// `url.<base>.insteadOf` can put them back into the URL git prints. Git prints
/// that URL raw, so a space or a quote does not end it: each line is redacted
/// as one URL, which drops the rest of a line that has a credential in a query.
/// Control characters are escaped because a remote can send its own messages.
fn git_failure(output: &Output) -> String {
    git_failure_in_env(output, std::env::vars_os())
}

fn git_failure_in_env(
    output: &Output,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> String {
    match broken_git_config_var(vars) {
        // git refuses to run and prints the key, which can be a URL whose
        // credential the line break splits, so no line of it is a whole URL.
        Some(name) => format!(
            "{}\ngit's message is hidden because {name} contains a line break",
            output.status
        ),
        None => git_failure_message(output),
    }
}

/// The name of a variable that gives git a config key and holds a line break.
/// git reads `GIT_CONFIG_KEY_<n>` only for an `n` below `GIT_CONFIG_COUNT`.
/// `GIT_CONFIG_PARAMETERS`, which `git -c` sets, holds values too. A line break
/// in one of those is valid, but telling them apart takes git's own parser.
fn broken_git_config_var(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Option<String> {
    let vars: Vec<(String, String)> = vars
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.to_str()?.to_ascii_uppercase();
            Some((name, value.to_string_lossy().into_owned()))
        })
        .collect();
    let count = vars
        .iter()
        .find(|(name, _)| name == "GIT_CONFIG_COUNT")
        .and_then(|(_, count)| count.trim_start().parse::<u32>().ok())
        .unwrap_or(0);
    vars.into_iter().find_map(|(name, value)| {
        let holds_key = name == "GIT_CONFIG_PARAMETERS"
            || name
                .strip_prefix("GIT_CONFIG_KEY_")
                .and_then(|index| index.parse::<u32>().ok())
                .is_some_and(|index| index < count);
        (holds_key && value.contains(['\n', '\r'])).then_some(name)
    })
}

fn git_failure_message(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = mise_util::redactions::redact_output_by_line(stderr.trim())
        .split(['\n', '\r'])
        .filter(|line| !line.trim().is_empty())
        .map(mise_util::style::escape_controls)
        .collect::<Vec<_>>()
        .join("\n");
    if stderr.is_empty() {
        output.status.to_string()
    } else {
        format!("{}\n{stderr}", output.status)
    }
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    mise_util::git::sanitize_git_command(&mut command);
    let output = command.arg("-C").arg(path).args(args).output()?;
    if !output.status.success() {
        bail!("repository operation failed: {}", git_failure(&output));
    }
    Ok(String::from_utf8(output.stdout)?
        .trim_end_matches('\n')
        .to_string())
}

async fn git_async(path: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    mise_util::git::sanitize_git_command(&mut command);
    command.arg("-C").arg(path).args(args);
    let output = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        bail!("repository operation failed: {}", git_failure(&output));
    }
    Ok(String::from_utf8(output.stdout)?
        .trim_end_matches('\n')
        .to_string())
}

pub fn validate_origin(origin: &str) -> Result<()> {
    if origin.starts_with('-') || origin.chars().any(char::is_control) {
        bail!("invalid repository origin");
    }
    // Explicit local paths may contain colons; otherwise :: selects a Git helper.
    let explicit_local = std::path::Path::new(origin).is_absolute()
        || origin.starts_with("./")
        || origin.starts_with("../");
    if !explicit_local
        && origin.split_once("::").is_some_and(|(prefix, _)| {
            !prefix.is_empty() && !prefix.contains(['/', '\\', '[', ']', '@', ':'])
        })
    {
        bail!("Git remote helpers are not supported for remote onboarding");
    }
    if !explicit_local && origin.contains("://") {
        let url = url::Url::parse(origin).wrap_err("invalid repository URL")?;
        if !matches!(url.scheme(), "https" | "ssh" | "file") {
            bail!("remote bootstrap requires HTTPS, SSH, or a local path");
        }
    }
    if let Ok(url) = url::Url::parse(origin)
        && (url.password().is_some()
            || (url.scheme() != "ssh" && !url.username().is_empty())
            || url.query().is_some()
            || url.fragment().is_some())
    {
        bail!("repository origin must not contain credentials, query parameters, or fragments");
    }
    Ok(())
}

impl Source {
    /// Read only the static source list of the pinned bundle. Never check
    /// out the repository or evaluate its templates on the controller.
    pub fn export_miserc(&self, dest: &Path) -> Result<()> {
        let repo = self._directory.path().join("repo");
        let history = git(
            &repo,
            &[
                "cat-file",
                "-e",
                &format!("{}:.mise-history/format.toml", self.revision),
            ],
        )
        .is_ok();
        for name in ["miserc.toml", "miserc.local.toml"] {
            let path = if history {
                format!("config/{name}")
            } else {
                name.to_owned()
            };
            let entry = git(&repo, &["ls-tree", &self.revision, "--", &path])?;
            if entry.is_empty() {
                continue;
            }
            if !entry.starts_with("100") {
                bail!("expected a regular {path} in the adopted repository")
            }
            let spec = format!("{}:{path}", self.revision);
            let size = git(&repo, &["cat-file", "-s", &spec])?.parse::<u64>()?;
            if size > mise_util::file::CONFIG_FILE_LIMIT {
                bail!("oversized {path}")
            }
            std::fs::write(dest.join(name), git(&repo, &["show", &spec])?)?;
        }
        Ok(())
    }

    /// Clones `origin` and bundles one branch of it: `branch` when `?ref=`
    /// named one, else the repository's default branch.
    pub async fn fetch(origin: String, branch: Option<String>) -> Result<Self> {
        let requested_branch = branch.is_some();
        validate_origin(&origin)?;
        let directory = tempfile::tempdir()?;
        let repo = directory.path().join("repo");
        let mut command = Command::new("git");
        mise_util::git::sanitize_git_command(&mut command);
        // No checkout: source templates and hooks are never evaluated locally.
        command
            .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
            .args([
                "-c",
                &mise_util::git::github_credential_config("github.com"),
            ])
            .args([
                "-c",
                &mise_util::git::github_credential_config("github.com:443"),
            ])
            .args(["-c", "http.followRedirects=false"])
            .args(["clone", "--no-checkout", "--no-local", "--"])
            .arg(&origin)
            .arg(&repo);
        let output = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .output()
            .await?;
        if !output.status.success() {
            bail!(
                "could not fetch setup repository using local Git authentication: {}",
                git_failure(&output)
            );
        }
        if let Some(branch) = &branch {
            // the clone has every branch of origin; without a checkout, HEAD
            // is moved to the requested one by its refs alone
            let tracking = format!("refs/remotes/origin/{branch}");
            if git_async(&repo, &["show-ref", "--verify", "--quiet", &tracking])
                .await
                .is_err()
            {
                bail!("--adopt takes a branch, and {branch:?} is not a branch of {origin}");
            }
            let head = format!("refs/heads/{branch}");
            git_async(&repo, &["update-ref", &head, &tracking]).await?;
            git_async(&repo, &["symbolic-ref", "HEAD", &head]).await?;
        }
        let revision = git_async(&repo, &["rev-parse", "HEAD"]).await?;
        let branch = git_async(&repo, &["symbolic-ref", "HEAD"]).await?;
        let bundle = directory.path().join("repository.bundle");
        git_async(
            &repo,
            &[
                "bundle",
                "create",
                bundle
                    .to_str()
                    .ok_or_else(|| jdx_err::err!("non-UTF8 staging path"))?,
                "HEAD",
                &branch,
            ],
        )
        .await?;
        Ok(Self {
            _directory: directory,
            bundle,
            revision,
            origin,
            requested_branch,
        })
    }
}

pub fn global_directory() -> PathBuf {
    mise_util::env::MISE_GLOBAL_CONFIG_FILE
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or(*mise_util::dirs::CONFIG)
        .to_path_buf()
}

/// The branch of a transferred bundle whose tree carries the setup
/// repository marker (`.mise-history/format.toml`); `None` for an ordinary
/// repository.
pub fn history_branch(bundle: &Path, revision: &str) -> Result<Option<String>> {
    let temporary = tempfile::tempdir()?;
    let checkout = temporary.path().join("checkout");
    let mut command = Command::new("git");
    mise_util::git::sanitize_git_command(&mut command);
    let output = command
        .args(["clone", "--no-checkout", "--"])
        .arg(bundle)
        .arg(&checkout)
        .output()?;
    if !output.status.success() {
        bail!(
            "invalid transferred repository bundle: {}",
            git_failure(&output)
        );
    }
    let marker = format!("{revision}:.mise-history/format.toml");
    if git(&checkout, &["cat-file", "-e", &marker]).is_err() {
        return Ok(None);
    }
    Ok(Some(git(&checkout, &["symbolic-ref", "--short", "HEAD"])?))
}

/// Installs the transferred revision as the global configuration checkout.
/// A dry run runs every check and says what it would do (clone, fast-forward,
/// adopt) without writing anything persistent.
pub fn install(
    bundle: &Path,
    origin: &str,
    revision: &str,
    options: &InstallOptions,
) -> Result<PathBuf> {
    install_at(bundle, origin, revision, options, &global_directory())
}

fn install_at(
    bundle: &Path,
    origin: &str,
    revision: &str,
    options: &InstallOptions,
    destination: &Path,
) -> Result<PathBuf> {
    let &InstallOptions {
        update,
        yes,
        dry_run,
        require_branch,
    } = options;
    validate_origin(origin)?;
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid pinned revision");
    }
    if destination.is_symlink() {
        bail!("global configuration directory must not be a symlink");
    }
    let parent = destination
        .parent()
        .ok_or_else(|| jdx_err::err!("missing parent directory"))?;
    if !dry_run {
        std::fs::create_dir_all(parent)?;
    }
    let _lock = mise_util::lock_file::LockFile::new(destination).lock()?;
    // the checkout is renamed into place, so it is staged next to the
    // destination; a dry run never renames and leaves the parent alone
    let temporary = if dry_run {
        tempfile::tempdir()?
    } else {
        tempfile::tempdir_in(parent)?
    };
    let checkout = temporary.path().join("checkout");
    let shown = mise_util::file::display_path(destination);
    let mut command = Command::new("git");
    mise_util::git::sanitize_git_command(&mut command);
    let output = command
        .args(["clone", "--no-checkout", "--"])
        .arg(bundle)
        .arg(&checkout)
        .output()?;
    if !output.status.success() {
        bail!(
            "invalid transferred repository bundle: {}",
            git_failure(&output)
        );
    }
    if git(&checkout, &["rev-parse", "HEAD"])? != revision {
        bail!("transferred revision mismatch");
    }
    let entries = git(&checkout, &["ls-tree", "-r", "-z", "--name-only", revision])?;
    for entry in entries.split('\0').filter(|s| !s.is_empty()) {
        let path = Path::new(entry);
        if path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
            || entry.split('/').any(|p| p.eq_ignore_ascii_case(".git"))
        {
            bail!("unsafe source repository path");
        }
        if entry.to_ascii_lowercase().ends_with(".local.toml") {
            bail!(
                "source contains machine-local configuration ({entry}); remove it from the repository before onboarding"
            );
        }
    }
    git(&checkout, &["remote", "set-url", "origin", origin])?;
    let branch = git(&checkout, &["symbolic-ref", "--short", "HEAD"])?;
    git(
        &checkout,
        &["-c", "core.hooksPath=/dev/null", "checkout", &branch],
    )?;
    if destination.join(".git").exists() {
        if git(destination, &["remote", "get-url", "origin"])? != origin {
            bail!("global configuration origin does not match");
        }
        if !git(
            destination,
            &["status", "--porcelain", "--untracked-files=no"],
        )?
        .is_empty()
        {
            bail!("global configuration has uncommitted changes");
        }
        // mise only ever fast-forwards the branch a checkout is on, and never
        // moves it to another one; the full name, since `--short` prints
        // `heads/<name>` when a tag shares it
        if require_branch
            && git(destination, &["symbolic-ref", "HEAD"]).ok().as_deref()
                != Some(format!("refs/heads/{branch}").as_str())
        {
            bail!(
                "global configuration at {shown} is not on branch {branch:?}; switch it with git, then run this again"
            );
        }
        if update {
            // the full name, since `--short` prints `heads/<name>` when a tag
            // shares it
            if git(destination, &["symbolic-ref", "HEAD"])? != format!("refs/heads/{branch}") {
                bail!("global configuration branch differs from the transferred branch");
            }
            if dry_run {
                // the bundle holds the history from the checkout's commit on,
                // so the fast-forward is checked there without fetching into
                // the destination
                let head = git(destination, &["rev-parse", "HEAD"])?;
                if head == revision {
                    miseprintln!(
                        "Would keep {shown} at {revision}, already the transferred revision"
                    );
                } else if git(&checkout, &["merge-base", "--is-ancestor", &head, revision]).is_ok()
                {
                    miseprintln!("Would fast-forward {shown} from {head} to {revision}");
                } else {
                    bail!(
                        "global configuration at {shown} cannot be fast-forwarded to the transferred revision"
                    );
                }
                return Ok(destination.to_path_buf());
            }
            git(
                destination,
                &[
                    "fetch",
                    "--no-tags",
                    bundle
                        .to_str()
                        .ok_or_else(|| jdx_err::err!("invalid bundle path"))?,
                    "HEAD",
                ],
            )?;
            git(
                destination,
                &["merge-base", "--is-ancestor", "HEAD", revision],
            )?;
            git(
                destination,
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "merge",
                    "--ff-only",
                    revision,
                ],
            )?;
            git(
                destination,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/{branch}"),
                    revision,
                ],
            )?;
        } else if dry_run {
            miseprintln!(
                "Would keep the existing checkout of {origin} at {shown}; --update fast-forwards it"
            );
        }
        return Ok(destination.to_path_buf());
    }
    let nonempty = destination.exists() && destination.read_dir()?.next().is_some();
    if nonempty {
        for entry in entries.split('\0').filter(|s| !s.is_empty()) {
            let mut ancestor = destination.to_path_buf();
            for component in Path::new(entry).components() {
                ancestor.push(component);
                if ancestor.is_symlink() {
                    bail!("existing symbolic link conflicts with adoption: {entry}");
                }
            }
            let existing = destination.join(entry);
            if existing.exists()
                && (checkout.join(entry).is_symlink()
                    || !existing.is_file()
                    || std::fs::read(&existing)? != std::fs::read(checkout.join(entry))?)
            {
                bail!("existing file conflicts with adoption: {entry}");
            }
        }
        if dry_run {
            let new_files = entries
                .split('\0')
                .filter(|s| !s.is_empty())
                .filter(|entry| !destination.join(entry).exists())
                .count();
            miseprintln!(
                "Would adopt {shown} as the global configuration repository ({new_files} new file(s); existing files and local overrides preserved)"
            );
            return Ok(destination.to_path_buf());
        }
        eprintln!(
            "Adopt existing global configuration at {} (preserving existing files and local overrides)",
            destination.display()
        );
        if !yes
            && !mise_ui::confirm("Adopt this directory as the global configuration repository?")?
                .is_yes()
        {
            bail!("adoption requires confirmation; review the directory and retry with --yes");
        }
        // Existing files are never replaced. Move only new files and Git metadata;
        // an interrupted adoption remains recoverable without deleting user data.
        for entry in entries.split('\0').filter(|s| !s.is_empty()) {
            let target = destination.join(entry);
            if !target.exists() {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(checkout.join(entry), target)?;
            }
        }
        std::fs::rename(checkout.join(".git"), destination.join(".git"))?;
    } else if dry_run {
        miseprintln!("Would clone {origin} at {revision} into {shown}");
    } else {
        if destination.exists() {
            std::fs::remove_dir(destination)?;
        }
        std::fs::rename(checkout, destination)?;
    }
    Ok(destination.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn repository() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-b", "main"]).unwrap();
        git(
            temp.path(),
            &["config", "user.email", "test@example.invalid"],
        )
        .unwrap();
        git(temp.path(), &["config", "user.name", "Test"]).unwrap();
        // Keep byte-comparison fixtures independent of Git for Windows' autocrlf.
        commit(temp.path(), ".gitattributes", "* -text\n");
        commit(temp.path(), "config.toml", "[tools]\n");
        temp
    }
    fn commit(repo: &Path, path: &str, contents: &str) {
        std::fs::write(repo.join(path), contents).unwrap();
        git(repo, &["add", path]).unwrap();
        git(
            repo,
            &["-c", "core.hooksPath=/dev/null", "commit", "-m", "test"],
        )
        .unwrap();
    }
    fn install_source(source: &Source, dest: &Path, update: bool) -> Result<PathBuf> {
        install_at(
            &source.bundle,
            &source.origin,
            &source.revision,
            &InstallOptions {
                update,
                yes: true,
                dry_run: false,
                require_branch: source.requested_branch,
            },
            dest,
        )
    }
    fn preview_source(source: &Source, dest: &Path, update: bool) -> Result<PathBuf> {
        install_at(
            &source.bundle,
            &source.origin,
            &source.revision,
            &InstallOptions {
                update,
                yes: true,
                dry_run: true,
                require_branch: source.requested_branch,
            },
            dest,
        )
    }
    #[test]
    fn git_failures_hide_a_config_key_split_by_a_line_break() {
        let failure = |count: &str, name: &str, value: &str| {
            // what git prints for a key that holds a line break
            let output = Output {
                status: Default::default(),
                stdout: vec![],
                stderr: format!("error: invalid key (newline): {value}\nfatal: bye\n").into(),
            };
            let vars = [("GIT_CONFIG_COUNT", count), (name, value)];
            git_failure_in_env(&output, vars.map(|(k, v)| (k.into(), v.into())))
        };
        for newline in ["\n", "\r", "\r\n"] {
            let key = format!("url.https://u:TOP{newline}SECRET@host/.insteadOf");
            for (count, name, value) in [
                ("1", "GIT_CONFIG_KEY_0", key.clone()),
                ("13", "GIT_CONFIG_KEY_12", key.clone()),
                ("", "GIT_CONFIG_PARAMETERS", format!("'{key}'='https://x/'")),
            ] {
                let message = failure(count, name, &value);
                assert!(message.contains(name), "{message}");
                assert!(!message.contains("TOP"), "{message}");
                assert!(!message.contains("SECRET"), "{message}");
            }
        }
        // Any other variable leaves git's message in place, as does a key that
        // git does not read.
        for (count, name, value) in [
            ("1", "GIT_CONFIG_KEY_0", "url.https://host/.insteadOf"),
            ("1", "GIT_CONFIG_KEY_1", "two\nlines"),
            ("", "GIT_CONFIG_KEY_0", "two\nlines"),
            ("1", "GIT_CONFIG_PARAMETERS", "'a.b'='c'"),
            ("1", "GIT_CONFIG_VALUE_0", "two\nlines"),
            ("1", "OTHER", "two\nlines"),
        ] {
            let message = failure(count, name, value);
            assert!(message.ends_with("\nfatal: bye"), "{message}");
        }
    }

    #[test]
    fn git_failures_say_why_without_url_credentials() {
        let failure = |stderr: &str| {
            git_failure_message(&Output {
                status: Default::default(),
                stdout: vec![],
                stderr: stderr.into(),
            })
        };
        // a URL rewritten by `url.<base>.insteadOf` carries the user's token
        let message = failure(
            "fatal: unable to access 'https://user:hunter2@example.invalid/r.git': timed out\n",
        );
        assert!(message.contains("unable to access"), "{message}");
        assert!(message.contains("example.invalid/r.git"), "{message}");
        assert!(message.ends_with("timed out"), "{message}");
        assert!(!message.contains("hunter"), "{message}");
        for url in [
            "https://example.invalid/r.git?private_token=hunter2",
            "https://example.invalid/my\"r.git?private_token=hunter2",
            "https://example.invalid/my r.git?private_token=hunter2",
            "https://example.invalid/r.git?private_token=a\"hunter2",
        ] {
            let message = failure(&format!(
                "fatal: repository '{url}' not found\nfatal: bye\n"
            ));
            assert!(message.contains("example.invalid"), "{message}");
            assert!(message.ends_with("\nfatal: bye"), "{message}");
            assert!(!message.contains("hunter"), "{message}");
        }
        // A token can hold a space or a URL, so a second URL on the line is
        // dropped with the first one's token rather than taken as its end.
        let message = failure(
            "fatal: https://one.invalid/a?private_token=hunter2 https://two.invalid/b?private_token=hunter3\nfatal: bye\n",
        );
        assert!(message.contains("one.invalid/a"), "{message}");
        assert!(message.ends_with("\nfatal: bye"), "{message}");
        assert!(!message.contains("hunter"), "{message}");
        // without a credential in the first query, both URLs stay
        let message =
            failure("fatal: https://one.invalid/a https://two.invalid/b?private_token=hunter3\n");
        assert!(message.contains("one.invalid/a"), "{message}");
        assert!(message.contains("two.invalid/b"), "{message}");
        assert!(!message.contains("hunter"), "{message}");
        // a remote's own messages reach stderr
        let message = failure("remote: \u{1b}[2Jgone\r\nfatal: denied\n");
        assert!(!message.contains(['\u{1b}', '\r']), "{message:?}");
        assert!(message.ends_with("\nfatal: denied"), "{message:?}");
        // git may be killed before it says anything
        assert_eq!(failure(""), std::process::ExitStatus::default().to_string());
    }
    #[tokio::test]
    async fn fetches_the_requested_branch_only_when_it_is_a_branch() {
        let repo = repository();
        git(repo.path(), &["switch", "-c", "laptop"]).unwrap();
        commit(repo.path(), "laptop.toml", "[tools]\n");
        let laptop = git(repo.path(), &["rev-parse", "HEAD"]).unwrap();
        git(repo.path(), &["tag", "v1"]).unwrap();
        git(repo.path(), &["switch", "main"]).unwrap();
        let origin: String = repo.path().to_str().unwrap().into();

        let source = Source::fetch(origin.clone(), Some("laptop".into()))
            .await
            .unwrap();
        assert_eq!(source.revision, laptop);
        let target = tempfile::tempdir().unwrap();
        let dest = target.path().join("mise");
        install_source(&source, &dest, false).unwrap();
        assert_eq!(
            git(&dest, &["symbolic-ref", "--short", "HEAD"]).unwrap(),
            "laptop"
        );
        assert!(dest.join("laptop.toml").exists());
        // a tag that shares the branch's name does not hide the branch
        git(&dest, &["tag", "laptop"]).unwrap();
        install_source(&source, &dest, true).unwrap();

        // a checkout on another branch is refused, with or without --update,
        // and stays where it is
        let main = Source::fetch(origin.clone(), Some("main".into()))
            .await
            .unwrap();
        for update in [false, true] {
            let err = install_source(&main, &dest, update).err().unwrap();
            assert!(err.to_string().contains("switch it with git"), "{err}");
            assert_eq!(
                git(&dest, &["symbolic-ref", "HEAD"]).unwrap(),
                "refs/heads/laptop"
            );
        }
        // without ?ref=, the checkout's own branch is kept as before
        let default = Source::fetch(origin.clone(), None).await.unwrap();
        install_source(&default, &dest, false).unwrap();

        for git_ref in ["v1", "missing"] {
            let err = Source::fetch(origin.clone(), Some(git_ref.into()))
                .await
                .err()
                .unwrap();
            assert!(err.to_string().contains("is not a branch"), "{err}");
        }
    }
    #[tokio::test]
    async fn dry_run_previews_without_writing() {
        let repo = repository();
        let source = Source::fetch(repo.path().to_str().unwrap().into(), None)
            .await
            .unwrap();
        let target = tempfile::tempdir().unwrap();
        // a fresh destination, its parent missing too: neither is created
        let dest = target.path().join("missing").join("mise");
        preview_source(&source, &dest, false).unwrap();
        assert!(!dest.exists());
        assert!(!target.path().join("missing").exists());
        // an existing checkout is inspected, not moved
        let dest = target.path().join("mise");
        install_source(&source, &dest, false).unwrap();
        commit(
            repo.path(),
            "config.toml",
            "[settings]\nexperimental = true\n",
        );
        let next = Source::fetch(source.origin.clone(), None).await.unwrap();
        preview_source(&next, &dest, false).unwrap();
        preview_source(&next, &dest, true).unwrap();
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]).unwrap(), source.revision);
        // and nothing was fetched into it: the new revision is not there
        assert!(git(&dest, &["cat-file", "-e", &format!("{}^0", next.revision)]).is_err());
        std::fs::write(dest.join("config.toml"), "dirty").unwrap();
        assert!(preview_source(&next, &dest, true).is_err());
        // adoption is previewed without writing git metadata; a conflict
        // still refuses
        let adopt = tempfile::tempdir().unwrap();
        std::fs::write(adopt.path().join("config.local.toml"), "private").unwrap();
        std::fs::write(adopt.path().join("config.toml"), "conflict").unwrap();
        assert!(preview_source(&source, adopt.path(), false).is_err());
        std::fs::write(adopt.path().join("config.toml"), "[tools]\n").unwrap();
        preview_source(&source, adopt.path(), false).unwrap();
        assert!(!adopt.path().join(".git").exists());
        assert!(!adopt.path().join(".gitattributes").exists());
    }
    #[tokio::test]
    async fn pinned_install_and_safe_updates() {
        let repo = repository();
        let source = Source::fetch(repo.path().to_str().unwrap().into(), None)
            .await
            .unwrap();
        let target = tempfile::tempdir().unwrap();
        let dest = target.path().join("mise");
        install_source(&source, &dest, false).unwrap();
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]).unwrap(), source.revision);
        assert_eq!(
            git(&dest, &["remote", "get-url", "origin"]).unwrap(),
            source.origin
        );
        assert_eq!(
            git(
                &dest,
                &[
                    "for-each-ref",
                    "--format=%(upstream:short)",
                    &git(&dest, &["symbolic-ref", "HEAD"]).unwrap(),
                ]
            )
            .unwrap(),
            "origin/main"
        );
        std::fs::write(dest.join("config.local.toml"), "local").unwrap();
        commit(
            repo.path(),
            "config.toml",
            "[settings]\nexperimental = true\n",
        );
        let next = Source::fetch(source.origin.clone(), None).await.unwrap();
        install_source(&next, &dest, false).unwrap();
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]).unwrap(), source.revision);
        install_source(&next, &dest, true).unwrap();
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]).unwrap(), next.revision);
        assert_eq!(
            git(&dest, &["rev-parse", "refs/remotes/origin/main"]).unwrap(),
            next.revision
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("config.local.toml")).unwrap(),
            "local"
        );
        std::fs::write(dest.join("config.toml"), "dirty").unwrap();
        assert!(install_source(&next, &dest, true).is_err());
    }
    #[tokio::test]
    async fn adoption_preserves_files_and_rejects_conflicts() {
        let repo = repository();
        let source = Source::fetch(repo.path().to_str().unwrap().into(), None)
            .await
            .unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("config.local.toml"), "private").unwrap();
        std::fs::write(target.path().join("config.toml"), "conflict").unwrap();
        assert!(install_source(&source, target.path(), false).is_err());
        assert!(!target.path().join(".git").exists());
        std::fs::write(target.path().join("config.toml"), "[tools]\n").unwrap();
        install_source(&source, target.path(), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.path().join("config.local.toml")).unwrap(),
            "private"
        );
        git(
            target.path(),
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.invalid/other.git",
            ],
        )
        .unwrap();
        assert!(install_source(&source, target.path(), false).is_err());
    }
    #[tokio::test]
    async fn rejects_source_local_overrides_and_credential_urls() {
        let repo = repository();
        commit(repo.path(), "config.local.toml", "secret");
        let source = Source::fetch(repo.path().to_str().unwrap().into(), None)
            .await
            .unwrap();
        let target = tempfile::tempdir().unwrap();
        assert!(install_source(&source, &target.path().join("mise"), false).is_err());
        assert!(validate_origin("https://user:secret@github.com/jdx/mise").is_err());
        assert!(validate_origin("https://github.com/jdx/mise?token=secret").is_err());
        assert!(validate_origin("git@github.com:jdx/mise.git").is_ok());
        for origin in [
            "http://github.com/jdx/mise",
            "git://github.com/jdx/mise",
            "HTTP://example.com/repo",
            "ftp://example.com/repo",
            "ftps://example.com/repo",
            "helper://example.com/repo",
            "helper::repo",
            "custom_helper::repo",
            "https::https://example.com/repo",
        ] {
            assert!(validate_origin(origin).is_err());
        }
        for origin in [
            "https://github.com/jdx/mise",
            "ssh://git@github.com/jdx/mise.git",
            "git:repo",
            "git@[::1]:repo",
            "./local::repo",
            "file:///tmp/repo",
            "./repo",
        ] {
            assert!(validate_origin(origin).is_ok());
        }
    }

    #[tokio::test]
    async fn nested_adoption_preserves_siblings_and_rejects_local_overrides() {
        let repo = repository();
        std::fs::create_dir(repo.path().join("conf.d")).unwrap();
        commit(repo.path(), "conf.d/shared.toml", "[tools]\n");
        let target = tempfile::tempdir().unwrap();
        std::fs::create_dir(target.path().join("conf.d")).unwrap();
        std::fs::write(target.path().join("conf.d/private.local.toml"), "private").unwrap();
        let source = Source::fetch(repo.path().to_str().unwrap().into(), None)
            .await
            .unwrap();
        install_source(&source, target.path(), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.path().join("conf.d/private.local.toml")).unwrap(),
            "private"
        );
        assert!(target.path().join("conf.d/shared.toml").is_file());
        commit(repo.path(), "conf.d/config.local.toml", "secret");
        let source = Source::fetch(source.origin.clone(), None).await.unwrap();
        let fresh = tempfile::tempdir().unwrap();
        assert!(install_source(&source, &fresh.path().join("mise"), false).is_err());
        assert!(!fresh.path().join("mise").exists());
    }
}
