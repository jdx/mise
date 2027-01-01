use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fmt::Debug;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use duct::Expression;
use gix::{self};
use jdx_err::{Result, WrapErr, err};
use once_cell::sync::OnceCell;
use path_absolutize::Absolutize;
use xx::file;

use crate::cmd::CmdLineRunner;
use crate::env_diff::{EnvDiff, EnvMap};
use crate::file::touch_dir;
use crate::progress::SingleReport;
use mise_settings::Settings;

use std::ffi::OsString;

mod worktree_name;
pub use worktree_name::{WORKTREE_NAME_MAX_LENGTH, worktree_name};

pub struct Git {
    pub dir: PathBuf,
    pub repo: OnceCell<gix::Repository>,
}

macro_rules! git_cmd {
    // Leaves `core.autocrlf` to the repository's own config, for comparing the working tree.
    ( @worktree $dir:expr $(, $arg:expr )* $(,)? ) => {
        {
            let safe = format!("safe.directory={}", $dir.display());
            sanitize_git_env(cmd!("git", "-c", $crate::git::github_credential_config("github.com"), "-c", $crate::git::github_credential_config("github.com:443"), "-C", $dir, "-c", safe $(, $arg)*))
        }
    };
    ( $dir:expr $(, $arg:expr )* $(,)? ) => {
        {
            let safe = format!("safe.directory={}", $dir.display());
            sanitize_git_env(cmd!("git", "-c", $crate::git::github_credential_config("github.com"), "-c", $crate::git::github_credential_config("github.com:443"), "-C", $dir, "-c", safe, "-c", "core.autocrlf=false" $(, $arg)*))
        }
    }
}

macro_rules! git_cmd_read {
    ( $dir:expr $(, $arg:expr )* $(,)? ) => {
        {
            git_cmd!($dir $(, $arg)*).read().wrap_err_with(|| {
                let args = [$($arg,)*].join(" ");
                format!("git {args} failed")
            })
        }
    }
}

impl Git {
    pub fn new<P: AsRef<Path>>(dir: P) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            repo: OnceCell::new(),
        }
    }

    pub fn repo(&self) -> Result<&gix::Repository> {
        self.repo.get_or_try_init(|| {
            trace!("opening git repository via gix at {:?}", self.dir);
            gix::open(&self.dir)
                .wrap_err_with(|| format!("failed to open git repository at {:?}", self.dir))
                .inspect_err(|err| warn!("{err:#}"))
        })
    }

    /// The remote to fetch from. Clones made with `clone.defaultRemoteName`
    /// set (or by gix honoring it) have no `origin`, so fall back to the only
    /// remote the repo has.
    fn remote_name(&self) -> String {
        // Read through gix first so a lookup does not spawn a process.
        let remotes = match self.repo() {
            Ok(repo) => repo
                .remote_names()
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            Err(_) => git_cmd_read!(&self.dir, "remote").unwrap_or_default(),
        };
        pick_remote_name(&remotes)
    }

    pub fn is_repo(&self) -> bool {
        self.dir.join(".git").is_dir()
    }

    pub fn update(&self, gitref: Option<String>) -> Result<(String, String)> {
        match gitref {
            Some(gitref) => {
                let remote_ref_kind = self.remote_ref_kind(&gitref)?;
                if remote_ref_kind.is_none() && looks_like_abbreviated_sha(&gitref) {
                    return Err(err!(
                        "{gitref} is not a branch or tag on the remote, and abbreviated commit SHAs are not supported; use the full commit SHA"
                    ));
                }
                self.update_ref(gitref, remote_ref_kind)
            }
            None => self.update_ref(self.current_branch()?, None),
        }
    }

    pub fn update_tag(&self, gitref: String) -> Result<(String, String)> {
        self.update_ref(gitref, Some(RemoteRefKind::Tag))
    }

    fn remote_ref_kind(&self, gitref: &str) -> Result<Option<RemoteRefKind>> {
        if gitref.starts_with("refs/") || looks_like_sha(gitref) {
            return Ok(None);
        }

        let branch_ref = format!("refs/heads/{gitref}");
        let tag_ref = format!("refs/tags/{gitref}");
        let output = git_cmd_read!(
            &self.dir,
            "ls-remote",
            "--refs",
            &self.remote_name(),
            &branch_ref,
            &tag_ref
        )?;

        // Match git's usual disambiguation: a same-named branch wins over a
        // tag, while callers can select the tag with `refs/tags/<name>`.
        Ok(remote_ref_kind(&output, &branch_ref, &tag_ref))
    }

    /// Detached `git checkout --force <ref>` with no fetch. Used after `clone`
    /// when the caller asked to land on a specific SHA — the clone has already
    /// pulled all reachable objects, so a fetch with a `<sha>:<sha>` refspec
    /// would be redundant (and on servers without
    /// `uploadpack.allowReachableSHA1InWant`, would fail).
    fn checkout(&self, gitref: &str, disable_hooks: bool) -> Result<()> {
        validate_revision("revision", gitref)?;
        let target = checkout_target(gitref);
        let cmd = if disable_hooks {
            git_cmd!(
                &self.dir,
                NO_REPLACE_OBJECTS,
                "-c",
                "core.hooksPath=/dev/null",
                "checkout",
                "--force",
                &target
            )
        } else {
            git_cmd!(
                &self.dir,
                NO_REPLACE_OBJECTS,
                "-c",
                "advice.detachedHead=false",
                "-c",
                "advice.objectNameWarning=false",
                "checkout",
                "--force",
                &target,
            )
        };
        let res = cmd
            .stderr_to_stdout()
            .stdout_capture()
            .unchecked()
            .run()
            .map_err(|err| err!("git failed: {cmd:?} {err:#}"))?;
        if !res.status.success() {
            return Err(err!(
                "git failed: {cmd:?} {}",
                String::from_utf8_lossy(&res.stdout)
            ));
        }
        self.ensure_pinned_commit_checked_out(gitref)?;
        touch_dir(&self.dir)?;
        Ok(())
    }

    /// When `gitref` is a full commit SHA, fails unless `HEAD` is that commit.
    ///
    /// The remote names the refs in a clone, and git does not reject a branch
    /// or tag spelled like an object ID. 64 hex digits in a SHA-1 repository
    /// can only be such a ref, which the remote is free to move.
    ///
    /// `HEAD` names the commit, not the files git wrote: the checkout before
    /// this check passes [`NO_REPLACE_OBJECTS`] so that both are the pin's.
    fn ensure_pinned_commit_checked_out(&self, gitref: &str) -> Result<()> {
        if !looks_like_sha(gitref) {
            return Ok(());
        }
        let head = self.current_sha()?;
        if !head.eq_ignore_ascii_case(gitref) {
            return Err(err!(
                "{gitref} is not a commit in {}: git checked out {head}",
                self.dir.display()
            ));
        }
        Ok(())
    }

    fn update_ref(
        &self,
        gitref: String,
        remote_ref_kind: Option<RemoteRefKind>,
    ) -> Result<(String, String)> {
        debug!("updating {} to {}", self.dir.display(), gitref);
        let exec = |cmd: Expression| match cmd.stderr_to_stdout().stdout_capture().unchecked().run()
        {
            Ok(res) => {
                if res.status.success() {
                    Ok(())
                } else {
                    Err(err!(
                        "git failed: {cmd:?} {}",
                        String::from_utf8_lossy(&res.stdout)
                    ))
                }
            }
            Err(err) => Err(err!("git failed: {cmd:?} {err:#}")),
        };
        debug!("updating {} to {} with git", self.dir.display(), gitref);

        let qualified_ref = remote_ref_kind.map(|kind| qualify_remote_ref(&gitref, kind));
        let refspec = qualified_ref
            .as_ref()
            .map_or_else(|| format!("{gitref}:{gitref}"), |r| format!("{r}:{r}"));
        exec(git_cmd!(
            &self.dir,
            "fetch",
            "--prune",
            "--update-head-ok",
            &self.remote_name(),
            &refspec
        ))?;
        let prev_rev = self.current_sha()?;
        let checkout_ref = match (remote_ref_kind, qualified_ref.as_deref()) {
            (Some(RemoteRefKind::Tag), Some(tag_ref)) => tag_ref.to_string(),
            (None, _) => checkout_target(&gitref),
            _ => gitref.clone(),
        };
        exec(git_cmd!(
            &self.dir,
            NO_REPLACE_OBJECTS,
            "-c",
            "advice.detachedHead=false",
            "-c",
            "advice.objectNameWarning=false",
            "checkout",
            "--force",
            &checkout_ref
        ))?;
        if remote_ref_kind.is_none() {
            self.ensure_pinned_commit_checked_out(&gitref)?;
        }
        let post_rev = self.current_sha()?;
        touch_dir(&self.dir)?;

        Ok((prev_rev, post_rev))
    }

    pub fn clone(&self, url: &str, options: CloneOptions) -> Result<()> {
        if let Some(parent) = self.dir.parent() {
            file::mkdirp(parent)?;
        }
        // gix's `with_ref_name` and git CLI's `-b` only accept branch/tag names.
        // If the caller passed a commit SHA, clone without a ref and then
        // check out the SHA explicitly. gix in particular panics
        // ("we map by name only and have no object-id in refspec") if a SHA
        // is fed to `with_ref_name`.
        let sha_branch = options.branch.as_deref().filter(|b| looks_like_sha(b));
        let revision = options.revision.as_deref().or(sha_branch);
        let named_branch = options
            .branch
            .as_deref()
            .filter(|b| !looks_like_sha(b) && revision.is_none());
        // gix checks out the whole tree. Prefer Git for a partial checkout,
        // but keep the normal clone available on machines without Git.
        let only_path = options.only_path.as_deref().filter(|_| revision.is_none());
        let git_version = std::cell::LazyCell::new(get_git_version);
        if (Settings::get().libgit2 || Settings::get().gix)
            && std::env::var_os("MISE_GITHUB_RELAY_SOCKET").is_none()
            && (only_path.is_none() || git_version.is_err())
        {
            debug!("cloning {} to {} with gix", url, self.dir.display());
            self.clone_with_gix(url, named_branch)?;
            if let Some(revision) = revision {
                self.checkout(revision, options.disable_hooks)?;
            }
            return Ok(());
        }
        debug!("cloning {} to {} with git", url, self.dir.display());
        match &*git_version {
            Ok(version) => trace!("git version: {}", version),
            Err(err) => warn!(
                "failed to get git version: {:#}\n Git is required to use mise.",
                err
            ),
        }
        if let Some(pr) = &options.pr {
            // in order to prevent hiding potential password prompt, just disable the progress bar
            pr.abandon();
        }

        let mut cmd = sanitize_git_cmd_runner(
            CmdLineRunner::new("git")
                .arg("-c")
                .arg(github_credential_config("github.com"))
                .arg("-c")
                .arg(github_credential_config("github.com:443")),
        );
        if options.disable_hooks {
            cmd = cmd.args(["-c", "core.hooksPath=/dev/null"]);
        }
        cmd = cmd
            .arg("clone")
            .arg("-q")
            .arg("-o")
            .arg("origin")
            .arg("-c")
            .arg("core.autocrlf=false");
        // `--depth 1` is incompatible with checking out an arbitrary revision
        // later, so do a full clone when the caller supplied one.
        if revision.is_none() {
            cmd = cmd.arg("--depth").arg("1");
        }
        if options.disable_hooks {
            cmd = cmd.args(["-c", "core.hooksPath=/dev/null"]);
        }
        if only_path.is_some() {
            cmd = cmd.args(["--filter=blob:none", "--no-checkout"]);
        }

        if let Some(branch) = named_branch {
            cmd = cmd.args([
                "-b",
                branch,
                "--single-branch",
                "-c",
                "advice.detachedHead=false",
            ]);
        }

        cmd.arg("--").arg(url).arg(&self.dir).execute()?;

        if let Some(path) = only_path {
            let path = self.checkout_path(path)?;
            // Updating the sparse worktree in one pass lets Git fetch the
            // selected blobs and their parent attributes in a single batch.
            let info = self.dir.join(".git/info");
            file::mkdirp(&info)?;
            std::fs::write(info.join("sparse-checkout"), sparse_patterns(path)?)?;
            git_cmd!(
                &self.dir,
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.sparseCheckout=true",
                "-c",
                "core.sparseCheckoutCone=false",
                "read-tree",
                "-mu",
                "HEAD"
            )
            .run()?;
        }
        if let Some(revision) = revision {
            self.checkout(revision, options.disable_hooks)?;
        }
        Ok(())
    }

    // A pathspec cannot traverse a symlink or bring along its target. Use
    // the full checkout for linked directories and let the caller validate
    // the resolved path. ls-tree only reads trees, never the linked blobs.
    fn checkout_path<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        for component in path.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
            let entry = git_cmd!(
                &self.dir,
                "--literal-pathspecs",
                "ls-tree",
                "HEAD",
                "--",
                component
            )
            .read()?;
            if entry.starts_with("120000 ") {
                return Ok(Path::new("."));
            }
            // Git found this entry, so none of its parents can be links.
            if !entry.is_empty() {
                break;
            }
        }
        Ok(path)
    }

    fn clone_with_gix(&self, url: &str, ref_name: Option<&str>) -> Result<()> {
        let mut prepare_clone = gix::prepare_clone(url, &self.dir)?
            .with_in_memory_config_overrides([
                github_credential_config("github.com"),
                github_credential_config("github.com:443"),
            ]);
        if let Some(ref_name) = ref_name {
            prepare_clone = prepare_clone.with_ref_name(Some(ref_name))?;
        }
        let (mut prepare_checkout, _) = prepare_clone
            .fetch_then_checkout(gix::progress::Discard, &gix::interrupt::IS_INTERRUPTED)?;
        if let Some(ref_name) = ref_name
            && let Some(fetched) =
                gix_checkout_differs_from_fetch(prepare_checkout.repo(), ref_name)?
        {
            debug!("{ref_name} names both {fetched} and another ref; cloning {fetched}");
            // Dropping the unfinished clone removes it, so the retry starts empty.
            drop(prepare_checkout);
            return self.clone_with_gix(url, Some(&fetched));
        }
        prepare_checkout.main_worktree(gix::progress::Discard, &gix::interrupt::IS_INTERRUPTED)?;
        Ok(())
    }

    pub fn update_submodules(&self) -> Result<()> {
        debug!("updating submodules in {}", self.dir.display());

        let exec = |cmd: Expression| match cmd.stderr_to_stdout().stdout_capture().unchecked().run()
        {
            Ok(res) => {
                if res.status.success() {
                    Ok(())
                } else {
                    Err(err!(
                        "git failed: {cmd:?} {}",
                        String::from_utf8_lossy(&res.stdout)
                    ))
                }
            }
            Err(err) => Err(err!("git failed: {cmd:?} {err:#}")),
        };

        exec(
            git_cmd!(&self.dir, "submodule", "update", "--init", "--recursive")
                .env("GIT_TERMINAL_PROMPT", "0"),
        )?;

        Ok(())
    }

    pub fn current_branch(&self) -> Result<String> {
        let dir = &self.dir;
        if let Ok(repo) = self.repo() {
            let head = repo.head()?;
            let branch = head
                .referent_name()
                .map(|name| name.shorten().to_string())
                .unwrap_or_else(|| head.id().unwrap().to_string());
            debug!("current branch for {dir:?}: {branch}");
            return Ok(branch);
        }
        let branch = git_cmd_read!(&self.dir, "branch", "--show-current")?;
        debug!("current branch for {}: {}", self.dir.display(), branch);
        Ok(branch)
    }
    pub fn current_sha(&self) -> Result<String> {
        let dir = &self.dir;
        if let Ok(repo) = self.repo() {
            let head = repo.head()?;
            let sha = head
                .id()
                .ok_or_else(|| jdx_err::err!("repository {} has no commit at HEAD", dir.display()))?
                .to_string();
            debug!("current sha for {dir:?}: {sha}");
            return Ok(sha);
        }
        let sha = git_cmd_read!(&self.dir, "rev-parse", "HEAD")?;
        debug!("current sha for {}: {}", self.dir.display(), sha);
        Ok(sha)
    }

    pub fn current_sha_short(&self) -> Result<String> {
        let dir = &self.dir;
        if let Ok(repo) = self.repo() {
            let head = repo.head()?;
            let id = head.id().ok_or_else(|| {
                jdx_err::err!("repository {} has no commit at HEAD", dir.display())
            })?;
            let sha = id.to_string()[..7].to_string();
            debug!("current sha for {dir:?}: {sha}");
            return Ok(sha);
        }
        let sha = git_cmd_read!(&self.dir, "rev-parse", "--short", "HEAD")?;
        debug!("current sha for {dir:?}: {sha}");
        Ok(sha)
    }

    pub fn current_abbrev_ref(&self) -> Result<String> {
        let dir = &self.dir;
        if let Ok(repo) = self.repo() {
            let head = repo.head()?;
            let head = head.name().shorten().to_string();
            debug!("current abbrev ref for {dir:?}: {head}");
            return Ok(head);
        }
        let aref = git_cmd_read!(&self.dir, "rev-parse", "--abbrev-ref", "HEAD")?;
        debug!("current abbrev ref for {}: {}", self.dir.display(), aref);
        Ok(aref)
    }

    pub fn get_remote_url(&self) -> Option<String> {
        let dir = &self.dir;
        if !self.exists() {
            return None;
        }
        let remote_name = self.remote_name();
        if let Ok(repo) = self.repo()
            && let Ok(remote) = repo.find_remote(remote_name.as_str())
            && let Some(url) = remote.url(gix::remote::Direction::Fetch)
        {
            trace!("remote url for {dir:?}: {url}");
            return Some(url.to_string());
        }
        let res = git_cmd_read!(
            &self.dir,
            "config",
            "--get",
            &format!("remote.{remote_name}.url")
        );
        match res {
            Ok(url) => {
                debug!("remote url for {dir:?}: {url}");
                Some(url)
            }
            Err(err) => {
                warn!("failed to get remote url for {dir:?}: {err:#}");
                None
            }
        }
    }

    /// The remote's URL as the repository stores it, before any
    /// `url.<base>.insteadOf` rewrite.
    pub fn stored_remote_url(&self) -> Option<String> {
        let key = format!("remote.{}.url", self.remote_name());
        git_cmd_read!(&self.dir, "config", "--get", &key).ok()
    }

    /// The tags that name the checked out commit, from local refs.
    pub fn tags_at_head(&self) -> Result<Vec<String>> {
        // `column.tag` would put several names on one line
        let tags = git_cmd_read!(&self.dir, "tag", "--no-column", "--points-at", "HEAD")?;
        Ok(tags.lines().map(str::to_string).collect())
    }

    /// Fetches the tag `name` as the remote has it, in place of any local one.
    pub fn fetch_tag(&self, name: &str) -> Result<()> {
        let refspec = format!("+refs/tags/{name}:refs/tags/{name}");
        let cmd = git_cmd!(&self.dir, "fetch", &self.remote_name(), &refspec)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stderr_to_stdout()
            .stdout_capture()
            .unchecked();
        let res = cmd.run()?;
        if !res.status.success() {
            return Err(err!("git failed: {}", String::from_utf8_lossy(&res.stdout)));
        }
        Ok(())
    }

    /// Points the tag `name` at HEAD, in place of any tag of that name.
    pub fn tag_head(&self, name: &str) -> Result<()> {
        let reference = format!("refs/tags/{name}");
        git_cmd_read!(&self.dir, "update-ref", &reference, "HEAD")?;
        Ok(())
    }

    /// `url` as git would contact it, after `url.<base>.insteadOf` rewrites.
    /// Uses no network.
    pub fn rewritten_url(&self, url: &str) -> Result<String> {
        git_cmd_read!(&self.dir, "ls-remote", "--get-url", "--", url)
    }

    pub fn split_url_and_ref(url: &str) -> (String, Option<String>) {
        match url.split_once('#') {
            Some((url, _ref)) => (url.to_string(), Some(_ref.to_string())),
            None => (url.to_string(), None),
        }
    }

    /// Resolves `rev` to a commit SHA using only local objects and refs.
    /// Returns `None` when the repository has no such commit.
    pub fn resolve_commit(&self, rev: &str) -> Result<Option<String>> {
        validate_revision("revision", rev)?;
        let spec = peel_to_commit(rev);
        let output = git_cmd!(&self.dir, "rev-parse", "--verify", "--quiet", &spec)
            .stdout_capture()
            .stderr_null()
            .unchecked()
            .run()
            .wrap_err_with(|| format!("git rev-parse {spec} failed"))?;
        if !output.status.success() {
            return Ok(None);
        }
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!sha.is_empty()).then_some(sha))
    }

    pub fn remote_sha(&self, branch: &str) -> Result<Option<String>> {
        let output = git_cmd_read!(&self.dir, "ls-remote", &self.remote_name(), branch)?;
        Ok(output
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().next())
            .map(|sha| sha.to_string()))
    }

    pub fn exists(&self) -> bool {
        self.dir.join(".git").is_dir()
    }

    pub fn get_root() -> jdx_err::Result<PathBuf> {
        let cmd = cmd!("git", "rev-parse", "--show-toplevel");
        Ok(without_nix_libraries_in(cmd).read()?.trim().into())
    }

    /// Returns the object ID at `path` in `revision`, such as the commit a submodule's
    /// gitlink records, or `None` when the revision has nothing there.
    pub fn object_at(&self, revision: &str, path: &Path) -> Result<Option<String>> {
        validate_revision("revision", revision)?;
        let path = path
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let spec = format!("{revision}:{path}");
        let output = git_cmd!(&self.dir, "rev-parse", "--verify", "--quiet", &spec)
            .stdout_capture()
            .stderr_null()
            .unchecked()
            .run()
            .wrap_err_with(|| format!("git rev-parse {spec} failed"))?;
        if !output.status.success() {
            return Ok(None);
        }
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!id.is_empty()).then_some(id))
    }

    /// Whether files that the index lists are missing from the working tree.
    pub fn has_deleted_files(&self) -> Result<bool> {
        Ok(!git_cmd_read!(&self.dir, "ls-files", "--deleted")?.is_empty())
    }

    /// Returns the working tree of the repository that has `self.dir` as a submodule, or
    /// `None` when it is not one.
    pub fn superproject(&self) -> Result<Option<PathBuf>> {
        let output = git_cmd_read!(&self.dir, "rev-parse", "--show-superproject-working-tree")?;
        let output = output.trim_end_matches(['\r', '\n']);
        Ok((!output.is_empty()).then(|| output.into()))
    }

    /// Returns the paths of the submodules directly under `self.dir`, initialized or not,
    /// from `git submodule status`. Its state character compares with the staged gitlink,
    /// so it is ignored here; callers compare commits themselves.
    pub fn submodule_paths(&self) -> Result<Vec<PathBuf>> {
        let output = git_cmd_read!(&self.dir, "submodule", "status")?;
        Ok(output
            .lines()
            .filter_map(|line| {
                // `<state><sha> <path>` and, when Git can describe the commit, ` (<describe>)`.
                let (_, rest) = line.get(1..)?.split_once(' ')?;
                let path = match rest.rsplit_once(" (") {
                    Some((path, describe)) if describe.ends_with(')') => path,
                    _ => rest,
                };
                Some(PathBuf::from(path))
            })
            .collect())
    }

    /// Returns the root of the working tree that contains `self.dir`.
    pub fn toplevel(&self) -> Result<PathBuf> {
        Ok(git_cmd_read!(&self.dir, "rev-parse", "--show-toplevel")?
            .trim_end_matches(['\r', '\n'])
            .into())
    }

    /// Returns paths changed between the merge base of two revisions.
    ///
    /// Rename detection is disabled so moves report both the old and new path.
    /// Paths are relative to `self.dir`, and changes outside it are excluded.
    pub fn changed_paths(&self, base: &str, head: &str) -> Result<BTreeSet<PathBuf>> {
        validate_revisions(base, head)?;
        let range = format!("{base}...{head}");
        let output = git_cmd!(
            &self.dir,
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--relative",
            &range,
            "--",
            "."
        )
        .stdout_capture()
        .run()
        .wrap_err_with(|| format!("git diff for {range} failed"))?;
        parse_nul_paths(&output.stdout)
    }

    /// Returns paths that differ between two trees or commits, compared directly rather
    /// than from their merge base, so moving back to an ancestor reports what it undoes.
    ///
    /// Same path rules as [`Git::changed_paths`].
    pub fn diff_paths(&self, from: &str, to: &str) -> Result<BTreeSet<PathBuf>> {
        validate_revisions(from, to)?;
        let output = git_cmd!(
            &self.dir,
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--relative",
            from,
            to,
            "--",
            "."
        )
        .stdout_capture()
        .run()
        .wrap_err_with(|| format!("git diff {from} {to} failed"))?;
        parse_nul_paths(&output.stdout)
    }

    /// Returns tracked paths that differ between `HEAD` and the working tree,
    /// staged and unstaged alike.
    ///
    /// Same path rules as [`Git::changed_paths`].
    pub fn uncommitted_paths(&self) -> Result<BTreeSet<PathBuf>> {
        let output = git_cmd!(
            @worktree
            &self.dir,
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--relative",
            "HEAD",
            "--",
            "."
        )
        .stdout_capture()
        .run()
        .wrap_err("git diff for uncommitted changes failed")?;
        parse_nul_paths(&output.stdout)
    }

    /// Returns untracked paths that Git's ignore rules do not exclude.
    ///
    /// Paths are relative to `self.dir`, and paths outside it are excluded.
    pub fn untracked_paths(&self) -> Result<BTreeSet<PathBuf>> {
        let output = git_cmd!(
            &self.dir,
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            "."
        )
        .stdout_capture()
        .run()
        .wrap_err("git ls-files for untracked files failed")?;
        parse_nul_paths(&output.stdout)
    }

    /// Whether two revisions name the same commit.
    pub fn same_commit(&self, left: &str, right: &str) -> Result<bool> {
        Ok(self.commit_id(left)? == self.commit_id(right)?)
    }

    fn commit_id(&self, revision: &str) -> Result<String> {
        validate_revision("revision", revision)?;
        let spec = peel_to_commit(revision);
        Ok(git_cmd_read!(
            &self.dir,
            "rev-parse",
            "--verify",
            "--end-of-options",
            spec.as_str()
        )?
        .trim()
        .to_string())
    }

    /// Reads a UTF-8 file from the working tree, returning `None` when it does not exist.
    pub fn file_in_worktree(&self, path: &Path) -> Result<Option<String>> {
        match std::fs::read(self.dir.join(path)) {
            Ok(bytes) => {
                Ok(Some(String::from_utf8(bytes).wrap_err_with(|| {
                    format!("Working tree file {path:?} is not UTF-8")
                })?))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).wrap_err_with(|| format!("failed to read {path:?}")),
        }
    }

    /// Returns the merge base used by a triple-dot comparison.
    pub fn merge_base(&self, base: &str, head: &str) -> Result<String> {
        validate_revisions(base, head)?;
        Ok(git_cmd_read!(&self.dir, "merge-base", "--", base, head)?
            .trim()
            .to_string())
    }

    /// Reads a UTF-8 file at a Git revision, returning `None` when it does not exist there.
    pub fn file_at_revision(&self, revision: &str, path: &Path) -> Result<Option<String>> {
        validate_revision("revision", revision)?;
        let Some(path) = path.to_str() else {
            return Ok(None);
        };
        let object = format!("{revision}:{}", path.replace('\\', "/"));
        let output = git_cmd!(&self.dir, "show", "--no-textconv", &object)
            .stdout_capture()
            .stderr_capture()
            .unchecked()
            .run()
            .wrap_err_with(|| format!("git show for {object:?} failed"))?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8(output.stdout).wrap_err_with(
            || format!("Git file {path:?} at {revision:?} is not UTF-8"),
        )?))
    }

    pub fn get_path<P: AsRef<Path>>(path: P) -> jdx_err::Result<PathBuf> {
        let root = Self::get_root()?;
        let cmd = cmd!("git", "-C", &root, "rev-parse", "--git-path", path.as_ref());
        let path = without_nix_libraries_in(cmd).read()?;
        let path = PathBuf::from(path.trim());
        Ok(if path.is_absolute() {
            path
        } else {
            root.join(path)
        })
    }
}

fn validate_revisions(base: &str, head: &str) -> Result<()> {
    validate_revision("base", base)?;
    validate_revision("head", head)
}

fn validate_revision(name: &str, revision: &str) -> Result<()> {
    if revision.is_empty() || revision.starts_with('-') || revision.contains('\0') {
        return Err(err!("invalid Git {name} revision {revision:?}"));
    }
    Ok(())
}

fn parse_nul_paths(stdout: &[u8]) -> Result<BTreeSet<PathBuf>> {
    stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(path_from_git_bytes)
        .collect()
}

fn path_from_git_bytes(path: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(path.to_vec()).into())
    }
    #[cfg(not(unix))]
    {
        Ok(String::from_utf8(path.to_vec())
            .wrap_err("Git returned a non-UTF-8 path")?
            .into())
    }
}

/// Command-local configuration: mise does not write credentials or the helper
/// into repository configuration. Existing Git helpers retain their own policy.
/// Git invokes the helper only when authentication is needed. The helper also
/// validates the protocol and host before resolving any credentials.
pub fn github_credential_config(host: &str) -> String {
    let executable = crate::env::MISE_BIN.to_string_lossy();
    #[cfg(windows)]
    let executable = std::borrow::Cow::Owned(executable.replace('\\', "/"));
    let executable = shell_escape::unix::escape(executable);
    format!("credential.https://{host}.helper=!{executable} token github --git-credential")
}

fn get_git_version() -> Result<String> {
    let version = without_nix_libraries_in(cmd!("git", "--version")).read()?;
    Ok(version.trim().into())
}

fn sanitize_git_env(cmd: Expression) -> Expression {
    let cmd = GIT_CONTEXT_ENV
        .iter()
        .fold(cmd, |cmd, env| cmd.env_remove(env));
    without_nix_libraries_in(cmd)
}

/// [without_nix_libraries] for an [Expression].
fn without_nix_libraries_in(cmd: Expression) -> Expression {
    match library_path_for_git() {
        Some(value) => cmd.env(LD_LIBRARY_PATH, value),
        None => cmd,
    }
}

pub fn sanitize_git_cmd_runner<'a>(cmd: CmdLineRunner<'a>) -> CmdLineRunner<'a> {
    let cmd = GIT_CONTEXT_ENV
        .iter()
        .fold(cmd, |cmd, env| cmd.env_remove(env));
    match library_path_for_git() {
        Some(value) => cmd.env(LD_LIBRARY_PATH, value),
        None => cmd,
    }
}

/// For a command that is `git`. For any other, use [clear_git_context].
pub fn sanitize_git_command(cmd: &mut std::process::Command) {
    clear_git_context(cmd);
    without_nix_libraries(cmd);
}

/// Start a command that isn't `git` itself, but can start it, so that its `git` finds the
/// repository from its folder. Its libraries stay, since the command can need them.
pub fn clear_git_context(cmd: &mut std::process::Command) {
    for env in GIT_CONTEXT_ENV {
        cmd.env_remove(env);
    }
}

const LD_LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

/// What `git` gets as `LD_LIBRARY_PATH` instead of mise's own value, if that has libraries to
/// leave out.
fn library_path_for_git() -> Option<String> {
    use crate::env::{__MISE_DIFF, HOME, MISE_DATA_DIR, PRISTINE_ENV};
    let value = std::env::var(LD_LIBRARY_PATH).ok()?;
    let custom = std::env::var_os("MISE_NIX_ROOT").map(PathBuf::from);
    let mut roots = vec![HOME.join(".mpkg"), MISE_DATA_DIR.join("nix")];
    roots.extend(custom.filter(|root| root.is_absolute()));
    roots.extend(roots.clone().iter().filter_map(|r| r.canonicalize().ok()));
    let before = library_path_before(&__MISE_DIFF, &PRISTINE_ENV);
    libraries_for_git(&value, before, &roots)
}

/// The value from before mise changed it. If the user added to it since, as with
/// `export LD_LIBRARY_PATH=/opt/lib:$LD_LIBRARY_PATH`, `pristine` still has what mise set.
fn library_path_before<'a>(diff: &'a EnvDiff, pristine: &'a EnvMap) -> &'a str {
    let env = match diff.new.contains_key(LD_LIBRARY_PATH) {
        true => diff.old.get(LD_LIBRARY_PATH),
        false => pristine.get(LD_LIBRARY_PATH),
    };
    env.map_or("", String::as_str)
}

/// `value` without the folders of Nix packages that a flake shell or `[env]` added, or `None` if
/// it has none. The system's `git` can fail with their libraries. Those in `roots` are mise's own.
/// Others stay if they are in `before`, the value from before mise changed the environment.
fn libraries_for_git(value: &str, before: &str, roots: &[PathBuf]) -> Option<String> {
    // The loader of glibc takes both.
    let separators = [':', ';'];
    let is_added = |entry: &&str| {
        roots.iter().any(|root| Path::new(entry).starts_with(root))
            || (Path::new(entry).starts_with("/nix/store")
                && !before.split(separators).any(|b| b == *entry))
    };
    value.split(separators).find(is_added)?;
    // An empty entry is the current folder. A shell can leave one behind.
    let kept = (value.split(separators)).filter(|e| !e.is_empty() && !is_added(e));
    Some(kept.collect::<Vec<_>>().join(":"))
}

/// Start `git` without the libraries of a flake shell. [sanitize_git_command] does this, too.
pub fn without_nix_libraries(cmd: &mut std::process::Command) {
    if let Some(value) = library_path_for_git() {
        cmd.env(LD_LIBRARY_PATH, value);
    }
}

/// Prepares a Git command that needs no repository, such as `ls-remote <url>`
/// or `credential fill`. Git still looks for a repository from its working
/// directory upwards and obeys the config it finds there (`core.sshCommand`
/// and `credential.helper` are shell commands), and the directory mise runs in
/// may be a project the user has not trusted. Only the user's own and the
/// system Git configuration apply to the command.
pub fn detach_git_command(cmd: &mut std::process::Command) {
    cmd.current_dir(detached_git_dir());
    // An inherited GIT_DIR would select a repository again.
    sanitize_git_command(cmd);
}

/// The user's home directory, or the filesystem root when there is none.
pub(crate) fn detached_git_dir() -> &'static Path {
    let home: &'static Path = crate::env::HOME.as_path();
    if home.is_absolute() && home.is_dir() {
        home
    } else {
        Path::new(std::path::MAIN_SEPARATOR_STR)
    }
}

/// Reads `git ls-remote <options> -- <remote> <patterns>` for a remote given by
/// URL. The `--` keeps a remote that starts with `-` from being read as an
/// option (`--upload-pack=<cmd>` runs a command), and the command runs detached
/// from the current directory (see [`detach_git_command`]).
pub async fn ls_remote(options: &[&str], remote: &str, patterns: &[&str]) -> Result<String> {
    let mut cmd = tokio::process::Command::new("git");
    detach_git_command(cmd.as_std_mut());
    let args = ls_remote_args(options, remote, patterns);
    crate::cmd::cmd_read_async_command(cmd, "git", &args).await
}

/// The argument list for [`ls_remote`].
pub fn ls_remote_args<'a>(
    options: &[&'a str],
    remote: &'a str,
    patterns: &[&'a str],
) -> Vec<&'a str> {
    let mut args = vec!["ls-remote"];
    args.extend_from_slice(options);
    args.push("--");
    args.push(remote);
    args.extend_from_slice(patterns);
    args
}

const GIT_CONTEXT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteRefKind {
    Branch,
    Tag,
}

fn pick_remote_name(remotes: &str) -> String {
    let mut names = remotes.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = names.next();
    if first == Some("origin") || names.any(|n| n == "origin") {
        return "origin".to_string();
    }
    first.unwrap_or("origin").to_string()
}

fn qualify_remote_ref(gitref: &str, kind: RemoteRefKind) -> String {
    let prefix = match kind {
        RemoteRefKind::Branch => "refs/heads/",
        RemoteRefKind::Tag => "refs/tags/",
    };
    if gitref.starts_with(prefix) {
        gitref.to_string()
    } else {
        format!("{prefix}{gitref}")
    }
}

fn remote_ref_kind(output: &str, branch_ref: &str, tag_ref: &str) -> Option<RemoteRefKind> {
    let has_ref = |expected: &str| {
        output.lines().any(|line| {
            line.split_once(char::is_whitespace)
                .is_some_and(|(_, name)| name == expected)
        })
    };

    if has_ref(branch_ref) {
        Some(RemoteRefKind::Branch)
    } else if has_ref(tag_ref) {
        Some(RemoteRefKind::Tag)
    } else {
        None
    }
}

/// gix resolves a clone's short ref name twice. The fetch prefers
/// `refs/heads/<name>`, as `git clone --branch` does, and points HEAD at it,
/// but the checkout looks the name up again with tags first. When a branch and
/// a tag share the name and point at different commits, the worktree would get
/// the tag's files under the branch's HEAD. Returns the full name of the ref
/// the fetch chose when the checkout would read a different commit.
fn gix_checkout_differs_from_fetch(
    repo: &gix::Repository,
    ref_name: &str,
) -> Result<Option<String>> {
    let Some(fetched) = repo.head_name()? else {
        return Ok(None);
    };
    let fetched = fetched.as_bstr().to_string();
    if fetched == ref_name {
        return Ok(None);
    }
    let fetched_id = repo
        .find_reference(fetched.as_str())?
        .peel_to_id()?
        .detach();
    let checkout_id = repo.find_reference(ref_name)?.peel_to_id()?.detach();
    Ok((fetched_id != checkout_id).then_some(fetched))
}

/// Heuristic for whether a ref string is a commit SHA (full SHA-1 or SHA-256).
///
/// Branch and tag names that happen to be all-hex also match: git itself
/// accepts them (`git check-ref-format` does), so a remote can publish one.
/// Checking out a match therefore goes through `checkout_target` and
/// `ensure_pinned_commit_checked_out`. Abbreviated SHAs are intentionally not
/// matched — they are ambiguous with short branch names and need server-side
/// resolution before they can be checked out.
pub fn looks_like_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Git option for checking out a revision in a repository that mise cloned.
///
/// A `refs/replace/<id>` ref makes git read another object wherever `<id>` is
/// asked for, so a checkout of `<id>` writes that object's files and still
/// records `<id>` in `HEAD`. git does not fetch such refs by default, but the
/// remote names the refs in a clone: gix creates the ref the remote's `HEAD`
/// points at, under `refs/replace/` as well. The option is not part of
/// `git_cmd!`, which also runs in the user's own repositories, where replace
/// refs are the user's choice.
const NO_REPLACE_OBJECTS: &str = "--no-replace-objects";

/// The argument to hand `git checkout` for `gitref`.
///
/// `git checkout <name>` switches to a local branch called `<name>` before it
/// considers `<name>` as a commit, and the remote names the branch a clone
/// starts on. `^` cannot be part of a ref name, so git resolves the result
/// of [`peel_to_commit`] as a revision, where a full object ID wins over a
/// ref spelled the same way, and checks it out detached.
fn checkout_target(gitref: &str) -> String {
    if looks_like_sha(gitref) {
        peel_to_commit(gitref)
    } else {
        gitref.to_string()
    }
}

/// The revision naming the commit `rev` points at, peeling a tag, which
/// fails for a tree or a blob.
///
/// This is `<rev>^0` rather than the equivalent `<rev>^{commit}`: a native
/// Windows mise can run MSYS2's git, whose runtime brace-expands its
/// command-line arguments, so `^{commit}` would reach git as `^commit`.
/// No argument mise gives git may hold `{`, `}`, or a glob character.
pub fn peel_to_commit(rev: &str) -> String {
    format!("{rev}^0")
}

/// Whether `s` looks like a commit SHA shortened below its full length.
///
/// Only checked after the remote reports no branch or tag by that name, so a
/// hex-only branch name such as `cafe123` still resolves as a branch.
fn looks_like_abbreviated_sha(s: &str) -> bool {
    (7..40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

static OFF_LIMITS: OnceLock<OffLimits> = OnceLock::new();

struct OffLimits {
    /// Whether any path is off limits at all.
    active: fn() -> bool,
    includes: fn(&Path) -> bool,
}

/// Register which paths must not be looked at. A `.git`, and the files in it that name other
/// directories, can lead anywhere, and on Windows only asking whether a path on a network share
/// exists signs in to the server, which mise's safe mode rules out. `active` tells whether that
/// holds at all, and `includes` whether it does for a path.
pub fn set_off_limits(active: fn() -> bool, includes: fn(&Path) -> bool) {
    let _ = OFF_LIMITS.set(OffLimits { active, includes });
}

fn off_limits(path: &Path) -> bool {
    OFF_LIMITS.get().is_some_and(|off| (off.includes)(path))
}

/// Whether `dotgit` is a directory. One that must not be looked at counts as one: the checkout
/// is then a repository of its own, which borrows nothing from another.
fn is_git_dir(dotgit: &Path) -> bool {
    off_limits(dotgit) || dotgit.is_dir()
}

/// Whether `dir` holds a `.git`, also one that must not be looked at (see [`set_off_limits`]).
pub fn has_dot_git(dir: &Path) -> bool {
    let dotgit = dir.join(".git");
    off_limits(&dotgit) || dotgit.exists()
}

/// Whether git would look at a path that must not be looked at (see [`set_off_limits`]) when
/// run in `dir`: a `.git` there or above, the git directory a `.git` file names, or the one that
/// `commondir` names there. Also `true` when one of those files is there and mise cannot tell
/// what it names, since git may still follow it: it reads files that [`read_pointer_file`] finds
/// too long.
pub fn repository_is_off_limits(dir: &Path) -> bool {
    if !OFF_LIMITS.get().is_some_and(|off| (off.active)()) {
        return false;
    }
    // Git goes on to the folders above a `.git` that is no repository.
    dir.ancestors().any(|dir| {
        let dotgit = dir.join(".git");
        if off_limits(&dotgit) {
            return true;
        }
        if dotgit.is_dir() {
            return common_dir_is_off_limits(&dotgit);
        }
        if !is_there(&dotgit) {
            return false;
        }
        gitdir_pointer(&dotgit)
            .is_none_or(|gitdir| off_limits(&gitdir) || common_dir_is_off_limits(&gitdir))
    })
}

/// [`repository_is_off_limits`] for the directory that `commondir` names in `gitdir`, which may
/// be looked at.
fn common_dir_is_off_limits(gitdir: &Path) -> bool {
    let commondir = gitdir.join("commondir");
    if off_limits(&commondir) {
        return true;
    }
    match read_pointer_file(&commondir) {
        Some(common) => off_limits(&gitdir.join(common.trim())),
        None => is_there(&commondir),
    }
}

/// Whether something is at `path`, also a link that leads nowhere or what cannot be looked at.
fn is_there(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match path.symlink_metadata() {
        Ok(_) => true,
        Err(err) => !matches!(err.kind(), NotFound | NotADirectory),
    }
}

/// The git directory that `dotgit` is, or names. The caller has to check both before looking at
/// them.
fn gitdir_of(dotgit: PathBuf) -> Option<PathBuf> {
    if dotgit.is_dir() {
        Some(dotgit)
    } else {
        gitdir_pointer(&dotgit)
    }
}

/// Whether the repository of `dir` may be a sparse checkout, from its own config files and
/// without running git: they turn it on, include another file that could, or cannot be read. The
/// user's own config can turn it on too, so without a setting there, this goes by whether the index
/// says that a file was left out. Git looks at any path the
/// repository's config names, so this answers for one nobody has reviewed. The caller has to rule
/// out [`repository_is_off_limits`].
pub fn may_be_sparse_checkout(dir: &Path) -> bool {
    // `git -c` and its callers pass settings to git this way, which win over any config file.
    let env_config = ["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    may_be_sparse_checkout_with(dir, env_config)
}

/// [`may_be_sparse_checkout`], where `env_config` says that the environment has git config, so
/// that the repository's cannot rule it out.
fn may_be_sparse_checkout_with(dir: &Path, env_config: bool) -> bool {
    let Some(root) = dir.ancestors().find(|dir| has_dot_git(dir)) else {
        return false;
    };
    let Some(gitdir) = gitdir_of(root.join(".git")) else {
        return false;
    };
    let common = read_pointer_file(&gitdir.join("commondir"))
        .map_or_else(|| gitdir.clone(), |common| gitdir.join(common.trim()));
    let shared = SparseSetting::read(&common.join("config"));
    let own = SparseSetting::read(&gitdir.join("config.worktree"));
    let settings = [
        shared.sparse.filter(|sparse| *sparse || !env_config),
        // Without the extension git does not read this file, so it turns nothing off.
        own.sparse
            .filter(|sparse| *sparse || shared.worktree_config && !env_config),
    ];
    if settings == [None, None] {
        return index_may_leave_out_files(root, &gitdir, shared.object_hash);
    }
    settings.contains(&Some(true))
}

/// Whether the index in `gitdir` marks a file as left out of the checkout `root` that is not there,
/// or cannot be read. `hash` is the one the repository names its objects by.
fn index_may_leave_out_files(root: &Path, gitdir: &Path, hash: gix::hash::Kind) -> bool {
    use gix::index::{File, entry::Flags};
    use std::io::Read;
    /// Longer than the index of a repository with millions of files.
    const INDEX_LIMIT: u64 = 1024 * 1024 * 1024;
    // The entries of a split index are in another file, which these name. A folder that cannot be
    // listed may hold one, unless it is not there.
    let is_not_split = |entry: std::io::Result<std::fs::DirEntry>| {
        entry.is_ok_and(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with("sharedindex.")
        })
    };
    match std::fs::read_dir(gitdir) {
        Ok(mut entries) => {
            if !entries.all(is_not_split) {
                return true;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return true,
    }
    let path = gitdir.join("index");
    if off_limits(&path) {
        return true;
    }
    if !is_there(&path) {
        return false;
    }
    let Ok(mut file) = crate::file::open_regular_file(&path) else {
        return true;
    };
    let mut header = [0; 8];
    if file.read_exact(&mut header).is_err() {
        return true;
    }
    // The usual version, which cannot mark a file as left out.
    if &header == b"DIRC\0\0\0\x02" {
        return false;
    }
    if file.metadata().is_ok_and(|meta| meta.len() > INDEX_LIMIT) {
        return true;
    }
    let Ok(index) = File::at(path, hash, false, Default::default()) else {
        return true;
    };
    index.entries().iter().any(|entry| {
        // A sparse index has one entry for a folder of which every file is left out. The folder can
        // be there all the same, with files that git does not track.
        entry.flags.contains(Flags::SKIP_WORKTREE)
            && (entry.mode.is_sparse()
                // One marked by hand can still be there.
                || gix::path::from_bstr(entry.path(&index)).map_or(true, |path| {
                    let file = root.join(path);
                    off_limits(&file) || !is_there(&file)
                }))
    })
}

/// What one config file of a repository says about [`may_be_sparse_checkout`].
struct SparseSetting {
    /// `None` when it says nothing about it.
    sparse: Option<bool>,
    /// Whether it makes git read `config.worktree` too.
    worktree_config: bool,
    /// What the repository names its objects by, and so how its index is written.
    object_hash: gix::hash::Kind,
}

impl Default for SparseSetting {
    fn default() -> Self {
        Self {
            sparse: None,
            worktree_config: false,
            object_hash: gix::hash::Kind::Sha1,
        }
    }
}

impl SparseSetting {
    fn read(path: &Path) -> Self {
        use std::io::Read;
        /// Far longer than any repository's config.
        const CONFIG_LIMIT: u64 = 1024 * 1024;
        let unknown = Self {
            sparse: Some(true),
            ..Default::default()
        };
        if off_limits(path) {
            return unknown;
        }
        if !is_there(path) {
            return Self::default();
        }
        let mut contents = String::new();
        let Ok(file) = crate::file::open_regular_file(path) else {
            return unknown;
        };
        match file.take(CONFIG_LIMIT + 1).read_to_string(&mut contents) {
            Ok(length) if length as u64 <= CONFIG_LIMIT => {}
            _ => return unknown,
        }
        let Ok(config) = gix::config::File::try_from(contents.as_str()) else {
            return unknown;
        };
        let mut setting = Self::default();
        for section in config.sections() {
            let name = section.header().name().to_string();
            let is_on = |key: &str| {
                section.contains_value_name(key).then(|| {
                    section
                        .value(key)
                        .is_none_or(|value| !is_git_false(&value.to_string()))
                })
            };
            if name.eq_ignore_ascii_case("include") || name.eq_ignore_ascii_case("includeIf") {
                return unknown;
            }
            // `[core "x"]` is another setting.
            if section.header().subsection_name().is_some() {
                continue;
            }
            if name.eq_ignore_ascii_case("core")
                && let Some(on) = is_on("sparseCheckout")
            {
                if on {
                    return unknown;
                }
                setting.sparse = Some(false);
            }
            if name.eq_ignore_ascii_case("extensions") {
                if let Some(on) = is_on("worktreeConfig") {
                    setting.worktree_config = on;
                }
                if let Some(format) = section.value("objectFormat") {
                    // Git does not work in a repository with a format it does not know.
                    let Ok(hash) = format.to_string().parse() else {
                        return unknown;
                    };
                    setting.object_hash = hash;
                }
            }
        }
        setting
    }
}

/// Whether git reads the config value as false.
fn is_git_false(value: &str) -> bool {
    value.is_empty()
        || ["false", "no", "off", "0"]
            .iter()
            .any(|no| value.eq_ignore_ascii_case(no))
}

/// If `path` is inside a linked git worktree, returns the equivalent path in
/// the repository's main checkout, e.g. `/repo-wt/sub/mise.toml` →
/// `/repo/sub/mise.toml`. Returns None for paths in a main checkout, outside
/// any git repository, or in worktrees of a bare repository, and when the
/// equivalent leads out of the main checkout through a symlink.
///
/// Detection is filesystem-only (no git subprocess): a linked worktree root
/// contains a `.git` *file* pointing at `<main>/.git/worktrees/<name>`, whose
/// `gitdir` file points back at it.
pub fn main_checkout_equivalent(path: &Path) -> Option<PathBuf> {
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> =
        LazyLock::new(Default::default);
    for wt_root in path.ancestors() {
        let dotgit = wt_root.join(".git");
        if is_git_dir(&dotgit) {
            // A `.git` directory is either the main checkout or a nested
            // independent repository. Either way stop: a nested repo's
            // contents are not derived from the outer repo's history, so its
            // configs must keep their own trust records rather than
            // inheriting the outer main checkout's via path mapping.
            return None;
        }
        if dotgit.is_file() {
            // `.git` files are used by both linked worktrees and submodules.
            // Only a linked worktree resolves to a main checkout here; for
            // anything else (submodule, bare-repo worktree) keep walking up —
            // a submodule may itself live inside a linked worktree.
            let main_root = CACHE
                .lock()
                .unwrap()
                .entry(wt_root.to_path_buf())
                .or_insert_with(|| registered_main_checkout_root(&dotgit))
                .clone();
            if let Some(main_root) = main_root {
                let equiv = main_root.join(path.strip_prefix(wt_root).ok()?);
                // Callers stand `equiv` in for `path`, so it must be the main
                // checkout's own file. `main_root` is canonical, so an
                // existing `equiv` that canonicalizes to something else goes
                // through a symlink below it, which would let a hand-made
                // checkout borrow the trust of whatever the link names, such
                // as the global config or a project trusted earlier. A path
                // that does not exist in the main checkout still maps; the
                // caller refuses it on its own.
                if off_limits(&equiv) || equiv.canonicalize().is_ok_and(|real| real != equiv) {
                    return None;
                }
                return (equiv != path).then_some(equiv);
            }
        }
    }
    None
}

/// Where a path sits in a git repository: which checkout holds it, and which
/// repository that checkout belongs to.
///
/// Both are needed to name a working copy. The repository identifies the
/// project across all of its checkouts, and the linked worktree, when there is
/// one, distinguishes this copy from the others.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkout {
    /// The checkout that names the project: an ordinary checkout's own
    /// directory, or, for a linked worktree, the main checkout every worktree
    /// of the repository shares. None outside any git repository.
    ///
    /// A worktree of a bare repository names itself here, because a bare
    /// repository has no working tree to stand for the project and the
    /// directory holding it usually holds unrelated ones too. Pitchfork
    /// resolves it the same way, and a hostname the two disagreed about would
    /// be exported by mise and routed by nothing.
    pub repository: Option<PathBuf>,
    /// This linked worktree's own directory, when `path` is inside one.
    pub worktree: Option<PathBuf>,
}

/// Resolve `path`'s checkout without running git.
pub fn checkout_of(path: &Path) -> Checkout {
    for dir in path.ancestors() {
        let dotgit = dir.join(".git");
        if is_git_dir(&dotgit) {
            // The main checkout, or a nested independent repository; either way
            // the search stops rather than consulting an outer repository.
            return Checkout {
                repository: Some(dir.to_path_buf()),
                worktree: None,
            };
        }
        if !dotgit.is_file() {
            continue;
        }
        if worktree_gitdir(&dotgit).is_some() {
            // Without a main checkout there is nothing above this worktree to
            // name the project, so it stands on its own: one label, and no
            // worktree component to distinguish it from siblings it has none of.
            return match main_checkout_root(&dotgit) {
                Some(repository) => Checkout {
                    repository: Some(repository),
                    worktree: Some(dir.to_path_buf()),
                },
                None => Checkout {
                    repository: Some(dir.to_path_buf()),
                    worktree: None,
                },
            };
        }
        // A submodule belongs to whatever checkout contains it, so keep
        // walking: the same submodule in two worktrees is two working copies.
        // Any other `.git` file is an independent repository and ends the walk
        // exactly as a `.git` directory does.
        if !is_submodule_gitdir(&dotgit) {
            return Checkout {
                repository: Some(dir.to_path_buf()),
                worktree: None,
            };
        }
    }
    Checkout::default()
}

/// Number of worktree slots. Slot 0 is the primary checkout, so linked
/// worktrees draw from `1..WORKTREE_SLOTS`.
pub const WORKTREE_SLOTS: u16 = 512;

/// The slot for a project root: 0 unless it is in a linked worktree, otherwise
/// a stable value in `1..WORKTREE_SLOTS` derived from the canonical root path.
/// Daemon `port = "auto"` and the `worktree_slot` template filter share it.
pub fn worktree_slot(root: &Path) -> u16 {
    let root = resolve_checkout_path(root);
    if !in_linked_worktree(&root) {
        return 0;
    }
    hashed_worktree_slot(&root)
}

/// `path` as [`Path::canonicalize`] would give it if all of it existed, so
/// creating what is missing changes neither the checkout found for it nor its
/// spelling.
fn resolve_checkout_path(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    let Ok(path) = std::path::absolute(path) else {
        return path.to_path_buf();
    };
    resolve_missing_path(&path, MAX_LINKS)
}

/// Most links followed for one missing path, as many as Linux follows.
const MAX_LINKS: usize = 40;

/// [`resolve_checkout_path`] for an absolute path that cannot be canonicalized.
///
/// It goes one name at a time, because a `..` goes to the parent of the
/// directory a link names, a link can follow a `..` out of a missing directory,
/// and a link can name something that is missing itself.
fn resolve_missing_path(path: &Path, links: usize) -> PathBuf {
    let mut resolved = PathBuf::new();
    let mut components = path.components();
    while let Some(component) = components.next() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if let Ok(real) = resolved.canonicalize() {
                    resolved = real;
                } else if links > 0
                    && let Ok(target) = resolved.read_link()
                {
                    resolved.pop();
                    let path = resolved.join(target).join(components.as_path());
                    return resolve_missing_path(&path, links - 1);
                }
            }
            root => resolved.push(root),
        }
    }
    resolved
}

/// The slot a canonical root hashes to, in `1..WORKTREE_SLOTS`. Two roots can
/// land on the same one, but a given root always gets the same slot.
pub fn hashed_worktree_slot(root: &Path) -> u16 {
    // The root, not the checkout, is hashed, so sibling projects in one
    // worktree stay distinct. hash_to_str also names the state directories.
    let hash = u64::from_str_radix(&crate::hash::hash_to_str(&root), 16).unwrap_or_default();
    1 + u16::try_from(hash % u64::from(WORKTREE_SLOTS - 1)).unwrap_or_default()
}

/// Whether `path` sits inside a linked git worktree.
///
/// Unlike [`main_checkout_equivalent`] this also accepts worktrees of a bare
/// repository. They have no main checkout to map onto, but they are still
/// distinct checkouts, which is what matters to a caller allocating a resource
/// per working copy rather than mapping a path.
pub fn in_linked_worktree(path: &Path) -> bool {
    linked_worktree_root(path).is_some()
}

/// The root of the linked worktree that `path` sits inside, if it is in one
/// (see [`in_linked_worktree`]).
fn linked_worktree_root(path: &Path) -> Option<&Path> {
    for wt_root in path.ancestors() {
        let dotgit = wt_root.join(".git");
        if is_git_dir(&dotgit) {
            // Main checkout or a nested independent repository; either way the
            // search stops rather than consulting an outer repository.
            return None;
        }
        if dotgit.is_file() {
            if worktree_gitdir(&dotgit).is_some() {
                return Some(wt_root);
            }
            // A submodule belongs to whatever checkout contains it, and the
            // same submodule in two worktrees is two working copies, so keep
            // walking. Any other `.git` file is an independent repository, so
            // stop exactly as a nested `.git` directory does.
            if !is_submodule_gitdir(&dotgit) {
                return None;
            }
        }
    }
    None
}

/// The private git dir of a linked worktree, or None when this `.git` file
/// belongs to a submodule or a `--separate-git-dir` clone.
///
/// Linked worktrees keep their private git dir at `<common>/worktrees/<name>`.
/// Submodule git dirs live under `modules/`, so the parent directory's name is
/// what distinguishes them; a path that merely contains a `worktrees` component
/// elsewhere is not a worktree.
fn worktree_gitdir(dotgit_file: &Path) -> Option<PathBuf> {
    let gitdir = read_gitdir(dotgit_file)?;
    if gitdir.parent()?.file_name() != Some(OsStr::new("worktrees")) {
        return None;
    }
    // The private dir must resolve a real `commondir`, so neither a stale
    // `gitdir:` nor a hand-made directory that merely sits under one named
    // `worktrees` is mistaken for a checkout.
    worktree_common_dir(&gitdir).is_some().then_some(gitdir)
}

/// The shared git dir a worktree's private dir points at, or None when
/// `commondir` is missing or does not name an existing directory.
///
/// For a worktree of an ordinary repository this is `<main>/.git`; for one of a
/// bare repository it is the bare repo itself.
fn worktree_common_dir(gitdir: &Path) -> Option<PathBuf> {
    let common = PathBuf::from(read_pointer_file(&gitdir.join("commondir"))?.trim());
    let common = if common.is_relative() {
        gitdir.join(common)
    } else {
        common
    };
    if off_limits(&common) {
        return None;
    }
    let common = common.canonicalize().ok()?;
    // git puts a worktree's private dir at `<common>/worktrees/<name>`, so the
    // pointer must lead back to the directory it sits under. Without this a
    // forged `commondir` could name an unrelated repository.
    if common != gitdir.parent()?.parent()?.canonicalize().ok()? {
        return None;
    }
    // `HEAD` marks a git common dir, present both in an ordinary `.git` and at
    // the top of a bare repository. Requiring it stops an arbitrary existing
    // directory from passing as the repository a worktree belongs to.
    has_head(&common).then_some(common)
}

/// Whether `dir` holds a `HEAD` file, as a git dir does. Not when that must not be looked at (see
/// [`set_off_limits`]).
fn has_head(dir: &Path) -> bool {
    let head = dir.join("HEAD");
    !off_limits(&head) && head.is_file()
}

/// Whether a `.git` file names a submodule's git dir.
///
/// git keeps a submodule's git dir at `<enclosing>/modules/<name>`, where the
/// enclosing dir is the superproject's git dir, or that superproject worktree's
/// private dir when the submodule sits inside a worktree. Requiring the path
/// before `modules` to be a git dir is what separates a real submodule from an
/// unrelated repository that merely has `modules` somewhere in its path.
fn is_submodule_gitdir(dotgit_file: &Path) -> bool {
    let Some(gitdir) = read_gitdir(dotgit_file) else {
        return false;
    };
    // A marker naming a git dir that is not there says nothing about what
    // encloses this directory, so it is not taken as a submodule.
    if !gitdir.is_dir() {
        return false;
    }
    // Every `modules` component is a candidate, not just the innermost. A
    // submodule whose path is itself `modules/foo` lands at
    // `.git/modules/modules/foo`, so stopping at the first match would inspect
    // the container `.git/modules` and wrongly conclude this is not a submodule.
    let mut dir = gitdir.as_path();
    while let Some(parent) = dir.parent() {
        if dir.file_name() == Some(OsStr::new("modules")) && has_head(parent) {
            return true;
        }
        dir = parent;
    }
    false
}

/// Longest pointer file read: any path git records is far shorter.
const POINTER_FILE_LIMIT: u64 = 16 * 1024;

/// The contents of one of git's pointer files (`.git`, `gitdir`, `commondir`),
/// each holding a single path. They are followed out of directories mise does
/// not control, where the name may be a pipe or a link to a device, so anything
/// other than a regular file of pointer size is skipped instead of read whole. So is one that
/// must not be looked at (see [`set_off_limits`]).
pub fn read_pointer_file(path: &Path) -> Option<String> {
    use std::io::Read;
    if off_limits(path) {
        return None;
    }
    let mut contents = String::new();
    crate::file::open_regular_file(path)
        .ok()?
        .take(POINTER_FILE_LIMIT + 1)
        .read_to_string(&mut contents)
        .ok()?;
    (contents.len() as u64 <= POINTER_FILE_LIMIT).then_some(contents)
}

/// The git dir a `.git` *file* names, resolved against that file's own
/// directory when the recorded path is relative. None when it must not be looked at (see
/// [`set_off_limits`]).
fn read_gitdir(dotgit_file: &Path) -> Option<PathBuf> {
    gitdir_pointer(dotgit_file).filter(|gitdir| !off_limits(gitdir))
}

/// The git dir a `.git` file names, which the caller has to check before looking at it.
fn gitdir_pointer(dotgit_file: &Path) -> Option<PathBuf> {
    let contents = read_pointer_file(dotgit_file)?;
    let gitdir = PathBuf::from(contents.strip_prefix("gitdir:")?.trim());
    Some(if gitdir.is_relative() {
        dotgit_file.parent()?.join(gitdir)
    } else {
        gitdir
    })
}

/// Whether this linked worktree's repository has other worktrees beside it.
///
/// Asked only of a checkout that names itself, where the hostname carries no
/// worktree component: a namespace such a checkout shares with a sibling then
/// resolves to one hostname for both, and each runs in its own process, so
/// neither load can see the other to report it. `false` for anything that is
/// not a linked worktree, which has no siblings by this definition.
pub fn has_sibling_worktrees(worktree_root: &Path) -> bool {
    let Some(gitdir) = worktree_gitdir(&worktree_root.join(".git")) else {
        return false;
    };
    // `worktree_gitdir` already established that this is `<common>/worktrees/
    // <name>`, so the parent holds one entry per worktree of the repository.
    let Some(registry) = gitdir.parent() else {
        return false;
    };
    std::fs::read_dir(registry)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            // Removing a worktree's directory leaves its entry here until
            // someone prunes it, and a checkout that no longer exists cannot
            // inherit a namespace. Git decides that by the `gitdir` pointer
            // still naming something, so this does too, rather than sending a
            // user off to change a namespace nothing else shares.
            let Some(pointer) = read_pointer_file(&entry.path().join("gitdir")) else {
                return false;
            };
            // `worktree.useRelativePaths` writes the pointer relative to the
            // entry holding it, as `commondir` and a worktree's own `.git` are
            // written. Resolving it against the process directory instead
            // would make every live worktree of such a repository look pruned.
            // Joining leaves an absolute one as it is.
            let pointer = entry.path().join(pointer.trim());
            !off_limits(&pointer) && pointer.exists()
        })
        .nth(1)
        .is_some()
}

/// Where the `.git` file of each linked worktree registered in an ordinary
/// checkout belongs, without running git, sorted. Listed whether or not anything
/// is there now.
pub fn registered_worktree_dot_gits(repository: &Path) -> Vec<PathBuf> {
    let registry = repository.join(".git").join("worktrees");
    if off_limits(&registry) {
        return vec![];
    }
    let mut dot_gits: Vec<PathBuf> = std::fs::read_dir(registry)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pointer = read_pointer_file(&entry.path().join("gitdir"))?;
            // Relative under `worktree.useRelativePaths`, to the entry itself.
            let dot_git = entry.path().join(pointer.trim());
            dot_git.absolutize().ok().map(|path| path.into_owned())
        })
        .filter(|dot_git| !off_limits(dot_git))
        .collect();
    dot_gits.sort();
    dot_gits
}

/// The directories of the linked worktrees registered in an ordinary checkout,
/// without running git, sorted. An entry whose directory or `.git` file is gone
/// is left out.
pub fn linked_worktrees(repository: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = registered_worktree_dot_gits(repository)
        .into_iter()
        .filter_map(|dotgit| {
            let dotgit = dotgit.canonicalize().ok()?;
            // A directory there makes it a checkout of its own.
            if !dotgit.is_file() {
                return None;
            }
            dotgit.parent().map(Path::to_path_buf)
        })
        .collect();
    dirs.sort();
    dirs
}

/// Resolves a linked worktree's `.git` file to the root of the main checkout.
///
/// Two questions share this answer: which working copy may share trust
/// records, and which checkout names the project for [`Checkout`]. Both refuse
/// a bare repository, having no working copy to point at. Trust asks through
/// [`registered_main_checkout_root`]: everything checked here is reached from
/// a `.git` file that whoever wrote the directory controls.
fn main_checkout_root(dotgit_file: &Path) -> Option<PathBuf> {
    let common = worktree_common_dir(&worktree_gitdir(dotgit_file)?)?;
    if common.file_name() == Some(OsStr::new(".git")) {
        common.parent().map(|p| p.to_path_buf())
    } else {
        None // bare repository — no main checkout to share trust with
    }
}

/// [`main_checkout_root`], but None unless the repository registered this very
/// directory as the worktree, which is what sharing trust records requires.
///
/// Anyone can write a `.git` file naming an existing `worktrees/<name>` entry
/// of somebody else's repository; only that repository can make the entry name
/// the directory back. git records the worktree's `.git` file in the entry's
/// `gitdir`, so a directory the entry does not point at is not that worktree,
/// whatever its `.git` file says.
fn registered_main_checkout_root(dotgit_file: &Path) -> Option<PathBuf> {
    registered_worktree_gitdir(dotgit_file)?;
    main_checkout_root(dotgit_file)
}

/// A checkout of a git repository: the repository's shared git dir, and a
/// path's place within the checkout that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepositoryPath {
    /// The canonical git dir every checkout of the repository shares: the
    /// main checkout's `.git`, or the bare repository itself.
    pub common_dir: PathBuf,
    /// The path relative to the root of the checkout holding it.
    pub relative: PathBuf,
}

/// Where a canonical `path` sits in a git repository, so the same path in
/// every checkout of that repository has one name: the main checkout and every
/// linked worktree, including worktrees of a bare repository.
///
/// None outside any git repository, and for a checkout that has no claim on
/// the repository it names. Only the repository can say which directories are
/// its checkouts: a main checkout's `.git` must be a real directory, not a
/// link to someone else's repository, and a linked worktree must be the one
/// its `worktrees/<name>` entry points back at (see
/// [`registered_worktree_gitdir`]). A copy of a checkout is therefore
/// never a checkout of the original repository.
///
/// Detection is filesystem-only, as in [`main_checkout_equivalent`], and a
/// submodule is passed over to the checkout that contains it in the same way.
pub fn repository_path(path: &Path) -> Option<RepositoryPath> {
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> =
        LazyLock::new(Default::default);
    for root in path.ancestors() {
        let dotgit = root.join(".git");
        let Ok(meta) = dotgit.symlink_metadata() else {
            continue;
        };
        let common_dir = if meta.is_dir() {
            // The main checkout, or a nested independent repository, which
            // is a repository of its own. Either way the walk ends here.
            CACHE
                .lock()
                .unwrap()
                .entry(root.to_path_buf())
                .or_insert_with(|| {
                    let common = dotgit.canonicalize().ok()?;
                    has_head(&common).then_some(common)
                })
                .clone()
        } else if meta.is_file() {
            if worktree_gitdir(&dotgit).is_some() {
                CACHE
                    .lock()
                    .unwrap()
                    .entry(root.to_path_buf())
                    .or_insert_with(|| worktree_common_dir(&registered_worktree_gitdir(&dotgit)?))
                    .clone()
            } else if is_submodule_gitdir(&dotgit) {
                // A submodule belongs to whatever checkout contains it.
                continue;
            } else {
                // A `--separate-git-dir` clone. Its `.git` file may name any
                // repository, and nothing there points back at it.
                None
            }
        } else {
            // A `.git` symlink may name any repository, so it names none.
            None
        };
        return Some(RepositoryPath {
            common_dir: common_dir?,
            relative: path.strip_prefix(root).ok()?.to_path_buf(),
        });
    }
    None
}

/// The private git dir of the linked worktree at this `.git` file's
/// directory, or None unless the repository registered this very directory as
/// that worktree.
///
/// Anyone can write a `.git` file naming an existing `worktrees/<name>` entry
/// of somebody else's repository; only that repository can make the entry name
/// the directory back.
fn registered_worktree_gitdir(dotgit_file: &Path) -> Option<PathBuf> {
    let gitdir = worktree_gitdir(dotgit_file)?;
    let pointer = PathBuf::from(read_pointer_file(&gitdir.join("gitdir"))?.trim());
    // `worktree.useRelativePaths` writes the pointer relative to the entry
    // holding it, as `commondir` is written.
    let pointer = if pointer.is_relative() {
        gitdir.join(pointer)
    } else {
        pointer
    };
    // The directories are compared rather than the files, so that a `.git`
    // symlinked to a real worktree's `.git` file does not pass for it.
    if pointer.file_name() != Some(OsStr::new(".git"))
        || off_limits(&pointer)
        || pointer.parent()?.canonicalize().ok()? != dotgit_file.parent()?.canonicalize().ok()?
    {
        return None;
    }
    Some(gitdir)
}

/// A git binary mise can run unattended for its own plumbing, or None.
///
/// On macOS `/usr/bin/git` is a shim that opens the Xcode Command Line Tools
/// installer dialog when the tools are absent, so it only counts once
/// `xcode-select -p` confirms an installation. Any other git on PATH
/// (Homebrew, MacPorts) is taken as-is.
pub fn plumbing_binary() -> Option<&'static Path> {
    static BIN: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
        // spawnable as-is: on Windows that is `git.exe`, which a plain
        // lookup of `git` does not find
        let git = crate::file::which_spawnable("git")?;
        if cfg!(target_os = "macos") && git == Path::new("/usr/bin/git") {
            let installed = std::process::Command::new("xcode-select")
                .arg("-p")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !installed {
                return None;
            }
        }
        Some(git)
    });
    BIN.as_deref()
}

/// The object format the user's Git gives a new repository, when their
/// configuration names one. A repository mise owns otherwise ignores the
/// user's configuration, but the format is the one setting it follows: Git
/// changes its own default by release, and `GIT_DEFAULT_HASH` reaches the
/// repository's `git init` directly.
fn default_object_format() -> Option<String> {
    if std::env::var_os("GIT_DEFAULT_HASH").is_some() {
        return None;
    }
    let mut cmd = std::process::Command::new(plumbing_binary()?);
    detach_git_command(&mut cmd);
    cmd.args(["config", "--get", "init.defaultObjectFormat"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let output = cmd.output().ok()?;
    let format = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !format.is_empty()).then_some(format)
}

/// One invocation of git plumbing against a [`GitPlumbing`] repository.
#[derive(Debug, Default)]
pub struct PlumbingCall<'a> {
    pub args: Vec<OsString>,
    /// Adds `--work-tree=<path>`.
    pub work_tree: Option<&'a Path>,
    /// Sets `GIT_INDEX_FILE` so the call never touches the repository's own
    /// index. Applied after [`sanitize_git_command`], which strips it.
    pub index_file: Option<&'a Path>,
    pub cwd: Option<&'a Path>,
    pub stdin: Option<&'a [u8]>,
    /// Environment overrides for a local plumbing invocation only.
    pub env: Vec<(OsString, OsString)>,
}

impl<'a> PlumbingCall<'a> {
    pub fn new<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            ..Default::default()
        }
    }

    pub fn work_tree(mut self, path: &'a Path) -> Self {
        self.work_tree = Some(path);
        self
    }

    pub fn index_file(mut self, path: &'a Path) -> Self {
        self.index_file = Some(path);
        self
    }

    pub fn stdin(mut self, bytes: &'a [u8]) -> Self {
        self.stdin = Some(bytes);
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

/// Runs git plumbing against a repository mise owns (a bare "shadow" repo),
/// isolated from the user's git configuration.
///
/// Every call ignores the system and global gitconfig, so `filter.*`
/// (git-crypt, LFS), `core.hooksPath`, `core.excludesFile`, aliases, and
/// credential helpers from the user's setup cannot act on mise's repository,
/// and defaults to a fixed committer identity. Only plumbing commands should be run
/// through it; porcelain (`commit`, `checkout`) would consult hooks.
#[derive(Debug)]
pub struct GitPlumbing {
    git_dir: PathBuf,
    disabled_hooks: std::sync::Mutex<Option<tempfile::TempDir>>,
}

impl GitPlumbing {
    pub fn new(git_dir: impl Into<PathBuf>) -> Self {
        Self {
            git_dir: git_dir.into(),
            disabled_hooks: std::sync::Mutex::new(None),
        }
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Whether the repository has been initialised.
    pub fn exists(&self) -> bool {
        self.git_dir.join("HEAD").is_file()
    }

    /// Creates the bare repository if needed. Idempotent.
    pub fn init_bare(&self) -> Result<()> {
        if self.exists() {
            return Ok(());
        }
        if let Some(parent) = self.git_dir.parent() {
            crate::file::create_dir_all(parent)?;
        }
        self.create_bare(default_object_format().as_deref())
    }

    /// The hash algorithm of the repository's objects: `sha1` or `sha256`.
    pub fn object_format(&self) -> Result<String> {
        self.output_str(PlumbingCall::new(["rev-parse", "--show-object-format"]))
    }

    /// Rewrites the repository in `object_format`, keeping every ref and the
    /// history behind it, and moves the original to `backup`. Returns each
    /// object's new id; see [`GitPlumbing::copy_into`] for `message`.
    /// `before_swap` runs once the copy is complete, before the original is
    /// replaced (to record the ids, say). The original is untouched if the
    /// copy or `before_swap` fails.
    pub fn convert_bare(
        &self,
        object_format: &str,
        backup: &Path,
        message: impl FnMut(&[u8], &ObjectMap) -> Vec<u8>,
        before_swap: impl FnOnce(&ObjectMap) -> Result<()>,
    ) -> Result<ObjectMap> {
        let parent = self
            .git_dir
            .parent()
            .ok_or_else(|| err!("a repository needs a parent directory"))?;
        if backup.exists() {
            jdx_err::bail!("{} already exists", crate::file::display_path(backup));
        }
        let staging = tempfile::tempdir_in(parent)?;
        let fresh = Self::new(staging.path().join("repo.git"));
        fresh.create_bare(Some(object_format))?;
        let map = self.copy_into(&fresh, message)?;
        before_swap(&map)?;
        std::fs::rename(&self.git_dir, backup)?;
        if let Err(err) = std::fs::rename(&fresh.git_dir, &self.git_dir) {
            std::fs::rename(backup, &self.git_dir)?;
            return Err(err.into());
        }
        Ok(map)
    }

    fn create_bare(&self, object_format: Option<&str>) -> Result<()> {
        let mut cmd = self.base_command()?;
        cmd.args(["init", "--bare", "--quiet"]);
        if let Some(object_format) = object_format {
            cmd.arg(format!("--object-format={object_format}"));
        }
        cmd.arg(&self.git_dir);
        run_plumbing(cmd, None)?;
        for (key, value) in [
            ("core.autocrlf", "false"),
            ("core.logAllRefUpdates", "false"),
            ("gc.auto", "0"),
            #[cfg(unix)]
            ("core.symlinks", "true"),
        ] {
            self.run(PlumbingCall::new(["config", key, value]))?;
        }
        Ok(())
    }

    /// Runs the call, failing on a non-zero exit with stderr in the error.
    pub fn run(&self, call: PlumbingCall<'_>) -> Result<()> {
        self.output(call).map(|_| ())
    }

    /// Runs the call and returns its stdout bytes.
    pub fn output(&self, call: PlumbingCall<'_>) -> Result<Vec<u8>> {
        let cmd = self.command(&call)?;
        run_plumbing(cmd, call.stdin)
    }

    /// Inspect a blob without buffering its full contents. Reap the reader
    /// after the prefix so large ordinary files need no encryption-size cap.
    pub fn blob_starts_with(&self, oid: &str, prefix: &[u8]) -> Result<bool> {
        use std::io::Read;
        use std::process::Stdio;
        let mut child = self
            .command(&PlumbingCall::new(["cat-file", "blob", oid]))?
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut bytes = Vec::new();
        // Keep the pipe open until Git has exited: dropping it before kill
        // can make a large blob emit a spurious broken-pipe error on stderr.
        let mut output = child
            .stdout
            .take()
            .expect("stdout was piped")
            .take(prefix.len() as u64);
        let read = output.read_to_end(&mut bytes);
        let complete = bytes.len() == prefix.len();
        if complete || read.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        read?;
        if !complete && !status.success() {
            jdx_err::bail!("failed to inspect Git blob {oid}");
        }
        Ok(bytes == prefix)
    }

    /// Runs the call and returns its full output without treating a non-zero
    /// exit as an error, for commands whose status carries meaning.
    pub fn output_unchecked(&self, call: PlumbingCall<'_>) -> Result<std::process::Output> {
        let cmd = self.command(&call)?;
        spawn_plumbing(cmd, call.stdin)
    }

    /// Runs the call with stdout and stderr inherited, for output that goes
    /// straight to the terminal (a patch can be as large as a snapshot), and
    /// returns its status without treating a non-zero exit as an error.
    pub fn status_inherited(&self, call: PlumbingCall<'_>) -> Result<std::process::ExitStatus> {
        let mut cmd = self.command(&call)?;
        cmd.stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .stdin(std::process::Stdio::null());
        cmd.status()
            .wrap_err_with(|| format!("failed to run {}", describe_plumbing(&cmd)))
    }

    /// Runs the call and returns its trimmed stdout.
    pub fn output_str(&self, call: PlumbingCall<'_>) -> Result<String> {
        let out = self.output(call)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// Runs a network command (`fetch`, `push`, `ls-remote`) against this
    /// repository with the user's normal git configuration: credential
    /// helpers, ssh settings, and URL rewrites apply, while hooks, filters,
    /// and aliases still cannot act on mise's repository because only
    /// plumbing runs here. Prompts are disabled when nobody is attending.
    pub fn network_output(&self, call: PlumbingCall<'_>) -> Result<std::process::Output> {
        jdx_err::ensure!(
            call.work_tree.is_none()
                && call.index_file.is_none()
                && call.stdin.is_none()
                && call.env.is_empty(),
            "network Git calls do not accept a work tree, alternate index, stdin, or environment overrides"
        );
        let git =
            plumbing_binary().ok_or_else(|| err!("no unattended git executable is available"))?;
        let mut cmd = std::process::Command::new(git);
        sanitize_git_command(&mut cmd);
        if !console::user_attended_stderr() {
            cmd.env("GIT_TERMINAL_PROMPT", "0");
        }
        cmd.args([
            "-c",
            &github_credential_config("github.com"),
            "-c",
            &github_credential_config("github.com:443"),
        ]);
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null());
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(&self.git_dir);
        cmd.arg(git_dir);
        // A private empty directory is an unambiguous hooks path on every
        // platform, unlike Unix null-device spellings on native Windows.
        let hooks = tempfile::tempdir()?;
        let mut hooks_config = OsString::from("core.hooksPath=");
        hooks_config.push(hooks.path());
        cmd.arg("-c")
            .arg(hooks_config)
            .args(["-c", "advice.fetchShowForcedUpdates=false"]);
        cmd.args(&call.args);
        if let Some(cwd) = call.cwd {
            cmd.current_dir(cwd);
        }
        spawn_plumbing(cmd, None)
    }

    fn base_command(&self) -> Result<std::process::Command> {
        let git =
            plumbing_binary().ok_or_else(|| err!("no unattended git executable is available"))?;
        let mut cmd = std::process::Command::new(git);
        sanitize_git_command(&mut cmd);
        // Internal object and ref operations must not inherit configuration
        // injected by the calling shell. Network commands intentionally keep
        // these variables for credential helpers and the GitHub relay.
        cmd.env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS");
        let mut hooks = self
            .disabled_hooks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if hooks.is_none() {
            *hooks = Some(tempfile::tempdir()?);
        }
        let mut hooks_config = OsString::from("core.hooksPath=");
        hooks_config.push(hooks.as_ref().expect("hooks directory initialized").path());
        cmd.arg("-c").arg(hooks_config);
        // Git for Windows maps the literal `/dev/null` to its null device;
        // its UCRT builds (arm64, and x64 since 2.56) reject `NUL` as a config path.
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_AUTHOR_NAME", "mise")
            .env("GIT_AUTHOR_EMAIL", "mise@localhost")
            .env("GIT_COMMITTER_NAME", "mise")
            .env("GIT_COMMITTER_EMAIL", "mise@localhost")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null());
        Ok(cmd)
    }

    fn command(&self, call: &PlumbingCall<'_>) -> Result<std::process::Command> {
        let mut cmd = self.base_command()?;
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(&self.git_dir);
        cmd.arg(git_dir);
        if let Some(work_tree) = call.work_tree {
            let mut arg = OsString::from("--work-tree=");
            arg.push(work_tree);
            cmd.arg(arg);
        }
        cmd.args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.quotePath=false",
            "-c",
            "advice.addEmbeddedRepo=false",
        ]);
        cmd.args(&call.args);
        if let Some(index) = call.index_file {
            cmd.env("GIT_INDEX_FILE", index);
        }
        if let Some(cwd) = call.cwd {
            cmd.current_dir(cwd);
        }
        for (key, value) in &call.env {
            cmd.env(key, value);
        }
        if call.stdin.is_some() {
            cmd.stdin(std::process::Stdio::piped());
        }
        Ok(cmd)
    }
}

fn describe_plumbing(cmd: &std::process::Command) -> String {
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    format!("git {}", args.join(" "))
}

fn spawn_plumbing(
    mut cmd: std::process::Command,
    stdin: Option<&[u8]>,
) -> Result<std::process::Output> {
    use std::io::Write;

    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .wrap_err_with(|| format!("failed to spawn {}", describe_plumbing(&cmd)))?;
    if let Some(bytes) = stdin {
        let mut pipe = child.stdin.take().expect("stdin was piped");
        // git may exit before reading everything (a bad pathspec, say); that
        // shows up in its status, so a broken pipe here is not the error.
        let _ = pipe.write_all(bytes);
        drop(pipe);
    }
    child
        .wait_with_output()
        .wrap_err_with(|| format!("failed to run {}", describe_plumbing(&cmd)))
}

fn run_plumbing(cmd: std::process::Command, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let describe = describe_plumbing(&cmd);
    let output = spawn_plumbing(cmd, stdin)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err!(
            "{describe} failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(output.stdout)
}

impl Debug for Git {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Git").field("dir", &self.dir).finish()
    }
}

// Non-cone sparse checkout uses gitignore syntax. Anchor each pattern
// at the root and escape glob characters in literal directory names.
fn sparse_patterns(path: &Path) -> Result<String> {
    let mut patterns = String::new();
    let mut prefix = String::from("/");
    for part in path.iter().filter(|part| *part != ".") {
        let name = part
            .to_str()
            .filter(|s| !s.contains(['\r', '\n']))
            .ok_or_else(|| err!("path cannot be represented by a sparse checkout pattern"))?;
        patterns.push_str(&prefix);
        patterns.push_str(".gitattributes\n");
        for ch in name.chars() {
            if matches!(ch, '*' | '?' | '[' | '\\') {
                prefix.push('\\');
            }
            prefix.push(ch);
        }
        prefix.push('/');
    }
    if prefix == "/" {
        return Ok("/*\n".into());
    }
    patterns.push_str(&prefix);
    patterns.push('\n');
    Ok(patterns)
}

#[derive(Clone, Default)]
pub struct CloneOptions<'a> {
    disable_hooks: bool,
    only_path: Option<PathBuf>,
    pr: Option<&'a dyn SingleReport>,
    branch: Option<String>,
    revision: Option<String>,
}

impl<'a> CloneOptions<'a> {
    /// Ignore configured hooks in disposable checkouts of package sources.
    pub fn disable_hooks(mut self) -> Self {
        self.disable_hooks = true;
        self
    }

    /// Limit a disposable checkout to this path when supported. Callers
    /// must also tolerate a full clone.
    pub fn only_path(mut self, path: &Path) -> Self {
        self.only_path = Some(path.components().collect());
        self
    }

    pub fn pr(mut self, pr: &'a dyn SingleReport) -> Self {
        self.pr = Some(pr);
        self
    }

    pub fn branch(mut self, branch: &str) -> Self {
        self.branch = Some(branch.to_string());
        self.revision = None;
        self
    }

    /// Clone the complete repository and check out a revision afterwards.
    ///
    /// Unlike `branch`, this accepts abbreviated commit IDs and avoids passing
    /// them to `git clone -b` or gix's ref-name-only clone API.
    pub fn revision(mut self, revision: &str) -> Self {
        self.branch = None;
        self.revision = Some(revision.to_string());
        self
    }
}

mod convert;
pub use convert::{ObjectMap, gitlink_id};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod plumbing_tests;
