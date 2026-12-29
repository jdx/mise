use crate::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use jdx_err::WrapErr;

use crate::{
    dirs, env,
    file::{self, display_path},
    git::{self, CloneOptions},
    hash,
    lock_file::LockFile,
    remote_source::{RemoteGitSource, RemoteSource},
};

use super::{TaskFileArtifact, TaskFileProvider};

#[derive(Debug)]
pub(super) struct RemoteTaskGitBuilder {
    store_path: PathBuf,
    use_cache: bool,
}

impl RemoteTaskGitBuilder {
    pub(super) fn new() -> Self {
        Self {
            store_path: env::temp_dir(),
            use_cache: false,
        }
    }

    pub(super) fn with_cache(mut self, use_cache: bool) -> Self {
        if use_cache {
            self.store_path = dirs::CACHE.join("remote-git-tasks-cache");
            self.use_cache = true;
        }
        self
    }

    pub(super) fn build(self) -> RemoteTaskGit {
        RemoteTaskGit {
            storage_path: self.store_path,
            is_cached: self.use_cache,
        }
    }
}

#[derive(Debug)]
pub(super) struct RemoteTaskGit {
    storage_path: PathBuf,
    is_cached: bool,
}

#[derive(Debug, Clone)]
struct GitRepoStructure {
    url_without_path: String,
    path: String,
    branch: Option<String>,
}

impl GitRepoStructure {
    pub(crate) fn new(url_without_path: &str, path: &str, branch: Option<String>) -> Self {
        Self {
            url_without_path: url_without_path.to_string(),
            path: path.to_string(),
            branch,
        }
    }
}

/// Ensure a remote task path resolves inside its Git checkout and points at a
/// regular file or directory.
pub(crate) fn validate_remote_git_path(
    checkout_root: &Path,
    path: &Path,
) -> Result<std::fs::Metadata> {
    let metadata = path.symlink_metadata()?;
    if !path
        .canonicalize()?
        .starts_with(checkout_root.canonicalize()?)
    {
        jdx_err::bail!(
            "remote task path escapes its Git checkout: {}",
            display_path(path)
        );
    }
    if metadata.file_type().is_file() || metadata.file_type().is_dir() {
        return Ok(metadata);
    }
    jdx_err::bail!(
        "remote task path is not a regular file or directory: {}",
        display_path(path)
    )
}

/// Reads the file `source` names from the checkout that every remote task and include of the
/// same repository and ref shares, cloning it first when needed. That checkout is never
/// refreshed, so `source` should be pinned to a commit.
pub(crate) fn read_cached_git_file(source: RemoteGitSource) -> Result<String> {
    let provider = RemoteTaskGitBuilder::new().with_cache(true).build();
    provider.read_shared_file(&source.into())
}

/// Tries `read` again for a moment while the file is missing, as it is while another process
/// puts a new checkout in place of the old one.
fn retry_not_found(mut read: impl FnMut() -> Result<String>) -> Result<String> {
    for _ in 0..5 {
        match read() {
            Err(err) if is_not_found(&err) => std::thread::sleep(Duration::from_millis(20)),
            result => return result,
        }
    }
    read()
}

fn is_not_found(err: &jdx_err::Report) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

/// Where [`RemoteTaskGit::replace_checkout`] keeps the old checkout meanwhile.
fn old_checkout_path(checkout: &Path) -> PathBuf {
    let mut old = checkout.as_os_str().to_os_string();
    old.push(".clone-old");
    PathBuf::from(old)
}

impl RemoteTaskGit {
    /// Unlike a task, the file is only read, so it is not made executable. Others may be using
    /// the checkout, so a path that is no good here never removes it.
    fn read_shared_file(&self, repo_structure: &GitRepoStructure) -> Result<String> {
        let checkout = self.storage_path.join(self.get_cache_key(repo_structure));
        let path = checkout.join(&repo_structure.path);
        // Held until the file is read, as another process may replace the checkout.
        let _lock = match Self::lock_checkout(&checkout) {
            Ok(lock) => lock,
            // A sandbox may only let mise read the cache. Only the lock holder may clone.
            Err(err) => return Self::read_unlocked(&checkout, &repo_structure.path, err),
        };
        if path.symlink_metadata().is_err() && !Self::is_complete(&checkout) {
            // The same commit has all that the old checkout had, so the new one is kept even
            // without the path. The next read then finds it complete.
            Self::clone_into_cache(repo_structure, &checkout, |_| Ok(()))?;
        }
        if path.symlink_metadata().is_err() {
            jdx_err::bail!(
                "{} does not exist in {} at {}",
                repo_structure.path,
                repo_structure.url_without_path,
                repo_structure.branch.as_deref().unwrap_or("HEAD")
            );
        }
        Self::read_from_checkout(&checkout, &path)
    }

    /// Fails with `lock_err` when the file is not there, as it takes the lock to fetch it.
    fn read_unlocked(checkout: &Path, path: &str, lock_err: jdx_err::Report) -> Result<String> {
        debug!(
            "reading {path} in {} without a lock: {lock_err:#}",
            display_path(checkout)
        );
        // Only the lock holder may put back what an interrupted replacement moved aside.
        let old = old_checkout_path(checkout);
        let read = || match Self::read_from_checkout(checkout, &checkout.join(path)) {
            Err(err) if is_not_found(&err) && !checkout.exists() => {
                Self::read_from_checkout(&old, &old.join(path))
            }
            result => result,
        };
        match retry_not_found(read) {
            Err(err) if is_not_found(&err) => Err(lock_err),
            result => result,
        }
    }

    /// Whether nothing is missing from the checkout, so that another clone of the same commit
    /// would be no different. Pruning the cache can remove single files.
    fn is_complete(checkout: &Path) -> bool {
        checkout.join(".git").join("index").exists()
            && matches!(git::Git::new(checkout).has_deleted_files(), Ok(false))
    }

    fn read_from_checkout(checkout: &Path, path: &Path) -> Result<String> {
        validate_remote_git_path(checkout, path)?;
        file::read_to_string(path)
    }

    /// Locks `checkout`, and puts back the one that an interrupted replacement moved aside.
    fn lock_checkout(checkout: &Path) -> Result<fslock::LockFile> {
        let lock = LockFile::new(checkout)
            .with_callback(|l| {
                debug!(
                    "waiting for lock on remote git task cache: {}",
                    display_path(l)
                );
            })
            .lock()?;
        let old = old_checkout_path(checkout);
        if !checkout.exists() && old.exists() {
            Self::restore_checkout(&old, checkout);
        }
        Ok(lock)
    }

    fn restore_checkout(old: &Path, checkout: &Path) {
        if let Err(err) = std::fs::rename(old, checkout) {
            debug!("failed to restore {}: {err:#}", display_path(old));
        }
    }

    /// Puts a fresh clone in place of `destination`, whose lock the caller holds. A clone that
    /// `check` refuses replaces nothing, so what is there keeps working for others.
    fn clone_into_cache(
        repo_structure: &GitRepoStructure,
        destination: &Path,
        check: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let mut tmp_destination = destination.as_os_str().to_os_string();
        tmp_destination.push(".clone-tmp");
        let tmp_destination = PathBuf::from(tmp_destination);
        if tmp_destination.exists() {
            crate::file::remove_all(&tmp_destination)?;
        }

        let result = Self::clone_to(repo_structure, &tmp_destination).and_then(|()| {
            check(&tmp_destination)?;
            Self::replace_checkout(&tmp_destination, destination).wrap_err_with(|| {
                format!(
                    "failed to move cloned repo into cache at {}",
                    display_path(destination)
                )
            })
        });
        if result.is_err() {
            let _ = crate::file::remove_all(&tmp_destination);
        }
        result
    }

    /// Moves `new` to `destination`. What was there is only removed once that has worked.
    fn replace_checkout(new: &Path, destination: &Path) -> Result<()> {
        if !destination.exists() {
            return Ok(std::fs::rename(new, destination)?);
        }
        let old = old_checkout_path(destination);
        if old.exists() {
            file::remove_all(&old)?;
        }
        std::fs::rename(destination, &old)?;
        if let Err(err) = std::fs::rename(new, destination) {
            Self::restore_checkout(&old, destination);
            return Err(err.into());
        }
        if let Err(err) = file::remove_all(&old) {
            debug!("failed to remove {}: {err:#}", display_path(&old));
        }
        Ok(())
    }

    /// Make fetched task files executable while leaving task include directories intact.
    fn prepare_remote_path(checkout_root: &Path, path: &Path) -> Result<()> {
        if validate_remote_git_path(checkout_root, path)?
            .file_type()
            .is_file()
        {
            file::make_executable(path)?;
        }
        Ok(())
    }

    fn prepare_cached_path(checkout_root: &Path, path: &Path) -> Result<()> {
        if let Err(err) = Self::prepare_remote_path(checkout_root, path) {
            if let Err(cleanup_err) = crate::file::remove_all(checkout_root) {
                warn!(
                    "failed to remove unusable remote Git task checkout {}: {cleanup_err:#}",
                    display_path(checkout_root)
                );
            }
            return Err(err);
        }
        Ok(())
    }

    fn get_cache_key(&self, repo_structure: &GitRepoStructure) -> String {
        // With the length of the URL, no other URL and ref give the same key.
        let key = match &repo_structure.branch {
            Some(branch) => {
                let url = &repo_structure.url_without_path;
                format!("{}\n{url}\n{branch}", url.len())
            }
            None => repo_structure.url_without_path.clone(),
        };
        hash::hash_sha256_to_str(&key)
    }

    fn get_repo_structure(&self, file: &str) -> GitRepoStructure {
        RemoteSource::parse_git(file)
            .map(|source| source.into())
            .unwrap()
    }

    fn unique_artifact_root(&self, cache_key: &str) -> Result<PathBuf> {
        file::create_dir_all(&self.storage_path)?;
        let temp_dir = tempfile::Builder::new()
            .prefix(&format!("{cache_key}-"))
            .tempdir_in(&self.storage_path)?;
        Ok(temp_dir.keep())
    }

    fn clone_to(repo_structure: &GitRepoStructure, destination: &PathBuf) -> Result<()> {
        let git_repo = git::Git::new(destination);
        let mut clone_options = CloneOptions::default();
        if let Some(branch) = &repo_structure.branch {
            trace!("Use specific branch {}", branch);
            clone_options = clone_options.branch(branch);
        }
        git_repo.clone(repo_structure.url_without_path.as_str(), clone_options)
    }

    fn fetch_to_destination(
        &self,
        repo_structure: &GitRepoStructure,
        destination: &Path,
        reuse_existing: bool,
    ) -> Result<PathBuf> {
        let repo_file_path = repo_structure.path.clone();
        let full_path = destination.join(&repo_file_path);

        debug!("Repo structure: {:?}", repo_structure);

        let _lock = match Self::lock_checkout(destination) {
            Ok(lock) => lock,
            // The lock is a file in the cache directory, which a sandbox may only let mise
            // read. A checkout that is already there can still be used.
            Err(err) if reuse_existing && full_path.exists() => {
                debug!(
                    "Using cached file without a lock ({err:#}): {:?}",
                    full_path
                );
                // Not `prepare_cached_path`: only the lock holder may remove the checkout.
                Self::prepare_remote_path(destination, &full_path)?;
                return Ok(full_path);
            }
            Err(err) => return Err(err),
        };

        if reuse_existing && full_path.exists() {
            debug!("Using cached file: {:?}", full_path);
            Self::prepare_cached_path(destination, &full_path)?;
            return Ok(full_path);
        }

        Self::clone_into_cache(repo_structure, destination, |clone| {
            validate_remote_git_path(clone, &clone.join(&repo_structure.path))
                .map(|_| ())
                .wrap_err_with(|| {
                    format!(
                        "cannot use {} from {}",
                        repo_structure.path, repo_structure.url_without_path
                    )
                })
        })?;
        Self::prepare_cached_path(destination, &full_path)?;
        Ok(full_path)
    }
}

impl From<RemoteGitSource> for GitRepoStructure {
    fn from(source: RemoteGitSource) -> Self {
        GitRepoStructure::new(&source.url, &source.path, source.git_ref)
    }
}

#[async_trait]
impl TaskFileProvider for RemoteTaskGit {
    fn is_match(&self, file: &str) -> bool {
        RemoteSource::parse_git(file).is_some()
    }

    async fn get_local_path(&self, file: &str) -> Result<PathBuf> {
        let repo_structure = self.get_repo_structure(file);
        let cache_key = self.get_cache_key(&repo_structure);
        let destination = self.storage_path.join(&cache_key);
        self.fetch_to_destination(&repo_structure, &destination, self.is_cached)
    }

    fn cached_path(&self, file: &str) -> Option<PathBuf> {
        if !self.is_cached {
            return None;
        }
        let repo_structure = self.get_repo_structure(file);
        let checkout = self.storage_path.join(self.get_cache_key(&repo_structure));
        let path = checkout.join(&repo_structure.path);
        validate_remote_git_path(&checkout, &path).ok()?;
        Some(path)
    }

    async fn get_local_artifact(&self, file: &str) -> Result<TaskFileArtifact> {
        if self.is_cached {
            return Ok(TaskFileArtifact::persistent(
                self.get_local_path(file).await?,
            ));
        }
        let repo_structure = self.get_repo_structure(file);
        let cache_key = self.get_cache_key(&repo_structure);
        let artifact_root = self.unique_artifact_root(&cache_key)?;
        let artifact = TaskFileArtifact::temporary(artifact_root.clone(), artifact_root.clone());
        Self::clone_to(&repo_structure, &artifact_root)?;
        let path = artifact_root.join(repo_structure.path);
        Self::prepare_remote_path(&artifact_root, &path)?;
        Ok(artifact.with_path(path))
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn parse_ssh(file: &str) -> Option<GitRepoStructure> {
        RemoteSource::parse_git_ssh(file).map(Into::into)
    }

    fn parse_https(file: &str) -> Option<GitRepoStructure> {
        RemoteSource::parse_git_https(file).map(Into::into)
    }

    #[test]
    fn test_unique_artifact_root_remains_reserved_for_clone() {
        let storage = tempfile::tempdir().unwrap();
        let provider = RemoteTaskGit {
            storage_path: storage.path().to_path_buf(),
            is_cached: false,
        };

        let artifact_root = provider.unique_artifact_root("cache-key").unwrap();

        assert!(artifact_root.is_dir());
        assert_eq!(std::fs::read_dir(&artifact_root).unwrap().count(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn test_prepare_remote_path_makes_non_executable_file_executable() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let task_file = temp_dir.path().join("task");
        fs::write(&task_file, "#!/usr/bin/env bash\necho ok\n").unwrap();
        fs::set_permissions(&task_file, fs::Permissions::from_mode(0o644)).unwrap();

        RemoteTaskGit::prepare_remote_path(temp_dir.path(), &task_file).unwrap();

        assert!(file::is_executable(&task_file));
    }

    #[test]
    #[cfg(unix)]
    fn test_prepare_remote_path_rejects_symlink_without_modifying_target() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp_dir = tempfile::tempdir().unwrap();
        let target = temp_dir.path().join("target");
        let task_file = temp_dir.path().join("task");
        fs::write(&target, "#!/usr/bin/env bash\necho ok\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, &task_file).unwrap();

        let error = RemoteTaskGit::prepare_remote_path(temp_dir.path(), &task_file).unwrap_err();

        assert!(error.to_string().contains("not a regular file"));
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn test_prepare_remote_path_allows_task_include_directory() {
        let temp_dir = tempfile::tempdir().unwrap();

        RemoteTaskGit::prepare_remote_path(temp_dir.path(), temp_dir.path()).unwrap();
    }

    #[test]
    fn test_prepare_remote_path_rejects_path_outside_checkout() {
        let temp_dir = tempfile::tempdir().unwrap();
        let checkout = temp_dir.path().join("checkout");
        let outside = temp_dir.path().join("outside-task");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(&outside, "#!/usr/bin/env bash\necho outside\n").unwrap();

        let escaped_path = checkout.join("..").join("outside-task");
        let error = RemoteTaskGit::prepare_remote_path(&checkout, &escaped_path).unwrap_err();

        assert!(error.to_string().contains("escapes its Git checkout"));
    }

    #[test]
    #[cfg(windows)]
    fn test_prepare_remote_path_rejects_windows_backslash_escape() {
        let temp_dir = tempfile::tempdir().unwrap();
        let checkout = temp_dir.path().join("checkout");
        let outside = temp_dir.path().join("outside-task");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(&outside, "echo outside\n").unwrap();

        let escaped_path = checkout.join(r"..\outside-task");
        let error = RemoteTaskGit::prepare_remote_path(&checkout, &escaped_path).unwrap_err();

        assert!(error.to_string().contains("escapes its Git checkout"));
    }

    #[test]
    #[cfg(unix)]
    fn test_prepare_remote_path_rejects_intermediate_symlink_escape() {
        use std::os::unix::fs::symlink;

        let checkout = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_task = outside.path().join("task");
        std::fs::write(&outside_task, "#!/usr/bin/env bash\necho outside\n").unwrap();
        symlink(outside.path(), checkout.path().join("linked-dir")).unwrap();

        let escaped_path = checkout.path().join("linked-dir/task");
        let error = RemoteTaskGit::prepare_remote_path(checkout.path(), &escaped_path).unwrap_err();

        assert!(error.to_string().contains("escapes its Git checkout"));
    }

    #[test]
    #[cfg(unix)]
    fn test_prepare_cached_path_removes_checkout_on_failure() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempfile::tempdir().unwrap();
        let destination = temp_dir.path().join("checkout");
        let task_file = destination.join("task");
        let target = temp_dir.path().join("target");
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(&target, "#!/usr/bin/env bash\necho ok\n").unwrap();
        symlink(&target, &task_file).unwrap();

        let error = RemoteTaskGit::prepare_cached_path(&destination, &task_file).unwrap_err();

        assert!(error.to_string().contains("escapes its Git checkout"));
        assert!(!destination.exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_shared_file_is_read_without_changing_the_checkout() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let storage = tempfile::tempdir().unwrap();
        let provider = RemoteTaskGit {
            storage_path: storage.path().to_path_buf(),
            is_cached: true,
        };
        // no such repository, so a clone fails
        let url = storage.path().join("missing.git").display().to_string();
        let source = |path: &str| GitRepoStructure::new(&url, path, None);
        let checkout = storage.path().join(provider.get_cache_key(&source("")));
        fs::create_dir(&checkout).unwrap();
        let config = checkout.join("base.toml");
        fs::write(&config, "[tools]\n").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();
        symlink(&config, checkout.join("link.toml")).unwrap();

        let read = |path: &str| provider.read_shared_file(&source(path));
        assert_eq!(read("base.toml").unwrap(), "[tools]\n");
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o444
        );
        // neither a link nor a missing file costs the others their checkout
        assert!(read("link.toml").is_err());
        assert!(read("missing.toml").is_err());
        assert_eq!(read("base.toml").unwrap(), "[tools]\n");
    }

    #[test]
    fn an_unlocked_read_waits_for_a_file_that_is_being_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base.toml");
        let mut reads = 0;
        let body = retry_not_found(|| {
            reads += 1;
            if reads == 3 {
                std::fs::write(&path, "[tools]\n")?;
            }
            RemoteTaskGit::read_from_checkout(dir.path(), &path)
        });
        assert_eq!(body.unwrap(), "[tools]\n");
        assert_eq!(reads, 3);

        // any other problem is reported at once
        let mut reads = 0;
        let result = retry_not_found(|| {
            reads += 1;
            jdx_err::bail!("not a regular file")
        });
        assert!(result.is_err());
        assert_eq!(reads, 1);
    }

    #[test]
    fn an_unlocked_read_uses_the_checkout_or_the_one_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("checkout");
        let old = old_checkout_path(&checkout);
        let read = || {
            RemoteTaskGit::read_unlocked(&checkout, "base.toml", jdx_err::err!("no lock"))
                .map_err(|err| err.to_string())
        };
        assert_eq!(read(), Err("no lock".to_string()));

        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("base.toml"), "old").unwrap();
        assert_eq!(read(), Ok("old".to_string()));
        assert!(old.is_dir(), "only the lock holder may move it");

        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(checkout.join("base.toml"), "new").unwrap();
        assert_eq!(read(), Ok("new".to_string()));
    }

    #[test]
    fn an_interrupted_replacement_is_undone() {
        let storage = tempfile::tempdir().unwrap();
        let provider = RemoteTaskGit {
            storage_path: storage.path().to_path_buf(),
            is_cached: true,
        };
        let source = GitRepoStructure::new("missing.git", "base.toml", None);
        let checkout = storage.path().join(provider.get_cache_key(&source));
        let old = old_checkout_path(&checkout);
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("base.toml"), "[tools]\n").unwrap();

        assert_eq!(provider.read_shared_file(&source).unwrap(), "[tools]\n");
        assert!(checkout.is_dir());
        assert!(!old.exists());
    }

    #[test]
    fn a_failed_replacement_keeps_the_old_checkout() {
        let storage = tempfile::tempdir().unwrap();
        let path = |name: &str| storage.path().join(name);
        let checkout = path("checkout");
        for (dir, body) in [(&checkout, "old"), (&path("new"), "new")] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("file"), body).unwrap();
        }
        let body = || std::fs::read_to_string(checkout.join("file")).unwrap();

        assert!(RemoteTaskGit::replace_checkout(&path("missing"), &checkout).is_err());
        assert_eq!(body(), "old");
        RemoteTaskGit::replace_checkout(&path("new"), &checkout).unwrap();
        assert_eq!(body(), "new");
        assert_eq!(std::fs::read_dir(storage.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_ref_and_the_end_of_a_url_give_different_cache_keys() {
        let provider = RemoteTaskGitBuilder::new().build();
        let key = |url: &str| provider.get_cache_key(&parse_https(url).unwrap());
        let url = "git::https://dev.azure.com/org/project/_git/platform";
        assert_ne!(
            key(&format!("{url}//base.toml?ref=0123abc")),
            key(&format!("{url}0123abc//base.toml"))
        );
    }

    #[test]
    fn test_valid_parse_ssh() {
        let test_cases = vec![
            "git::ssh://git@github.com/myorg/example.git//myfile?ref=v1.0.0",
            "git::ssh://git@github.com/myorg/example.git//terraform/myfile?ref=master",
            "git::ssh://git@git.acme.com:1222/myorg/example.git//terraform/myfile?ref=master",
            "git::ssh://git@myserver.com/example.git//terraform/myfile",
            "git::ssh://user@myserver.com/example.git//myfile?ref=master",
            "git::ssh://myserver.com/example.git//myfile?ref=master",
            "git::ssh://git@dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
            "git::ssh://git@dev.azure/org/project/_git/example//terraform/myfile?ref=master",
            "git::ssh://git@dev.azure:1222/org/project/_git/example//terraform/myfile?ref=master",
            "git::ssh://git@dev.azure/org/project/_git/example//terraform/myfile",
            "git::ssh://user@dev.azure/org/project/_git/example//myfile?ref=master",
            "git::ssh://dev.azure/org/project/_git/example//myfile?ref=master",
            "git::git@ssh.dev.azure.com:v3/org/project/example//myfile?ref=v1.0.0",
            "git::git@ssh.dev.azure.com:v3/org/project/example//terraform/myfile?ref=master",
            "git::git@ssh.dev.azure.com:v3/org/project/example//terraform/myfile",
        ];

        for url in test_cases {
            assert!(parse_ssh(url).is_some(), "Failed for: {}", url);
        }
    }

    #[test]
    fn test_invalid_parse_ssh() {
        let test_cases = vec![
            "git::ssh://user@myserver.com/example.git?ref=master",
            "git::ssh://user@myserver.com/example.git",
            "git::https://github.com/myorg/example.git//myfile?ref=v1.0.0",
            "git::ssh://user@dev.azure/org/project/_git/example?ref=master",
            "git::ssh://user@dev.azure/org/project/_git/example",
            "git::git@ssh.dev.azure.com:v3/org/project/example?ref=master",
            "git::git@ssh.dev.azure.com:v3/org/project/example",
            "git::https://dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
        ];

        for url in test_cases {
            assert!(parse_ssh(url).is_none(), "Should fail for: {}", url);
        }
    }

    #[test]
    fn test_valid_parse_https() {
        let test_cases = vec![
            "git::https://github.com/myorg/example.git//myfile?ref=v1.0.0",
            "git::https://github.com/myorg/example.git//terraform/myfile?ref=master",
            "git::https://git.acme.com:8080/myorg/example.git//terraform/myfile?ref=master",
            "git::https://myserver.com/example.git//terraform/myfile",
            "git::https://myserver.com/example.git//myfile?ref=master",
            "git::http://localhost:8080/repo.git//xtasks/lint/remote-task", // HTTP support for local testing
            "git::https://dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
            "git::https://dev.azure/org/project/_git/example//terraform/myfile?ref=master",
            "git::https://dev.azure:8080/org/project/_git/example//terraform/myfile?ref=master",
            "git::https://dev.azure/org/project/_git/example//terraform/myfile",
            "git::https://dev.azure/org/project/_git/example//myfile?ref=master",
            "git::http://localhost:8080/org/project/_git/example//xtasks/lint/remote-task", // HTTP support for local testing
        ];

        for url in test_cases {
            assert!(parse_https(url).is_some(), "Failed for: {}", url);
        }
    }

    #[test]
    fn test_invalid_parse_https() {
        let test_cases = vec![
            "git::https://myserver.com/example.git?ref=master",
            "git::https://user@myserver.com/example.git",
            "git::ssh://git@github.com/myorg/example.git//myfile?ref=v1.0.0",
            "git::https://dev.azure/org/project/_git/example?ref=master",
            "git::https://user@dev.azure/org/project/_git/example",
            "git::ssh://git@dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
            "git::git@ssh.dev.azure.com:v3/org/project/example//myfile?ref=v1.0.0",
        ];

        for url in test_cases {
            assert!(parse_https(url).is_none(), "Should fail for: {}", url);
        }
    }

    #[test]
    fn test_extract_ssh_url_information() {
        let test_cases: Vec<(&str, &str, &str, Option<String>)> = vec![
            (
                "git::ssh://git@github.com/myorg/example.git//myfile?ref=v1.0.0",
                "ssh://git@github.com/myorg/example.git",
                "myfile",
                Some("v1.0.0".to_string()),
            ),
            (
                "git::ssh://git@github.com/myorg/example.git//terraform/myfile?ref=master",
                "ssh://git@github.com/myorg/example.git",
                "terraform/myfile",
                Some("master".to_string()),
            ),
            (
                "git::ssh://git@myserver.com/example.git//terraform/myfile",
                "ssh://git@myserver.com/example.git",
                "terraform/myfile",
                None,
            ),
            (
                "git::ssh://git@dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
                "ssh://git@dev.azure/org/project/_git/example",
                "myfile",
                Some("v1.0.0".to_string()),
            ),
            (
                "git::ssh://git@dev.azure/org/project/_git/example//terraform/myfile?ref=master",
                "ssh://git@dev.azure/org/project/_git/example",
                "terraform/myfile",
                Some("master".to_string()),
            ),
            (
                "git::ssh://git@dev.azure/org/project/_git/example//terraform/myfile",
                "ssh://git@dev.azure/org/project/_git/example",
                "terraform/myfile",
                None,
            ),
            (
                "git::git@ssh.dev.azure.com:v3/org/project/example//myfile?ref=v1.0.0",
                "git@ssh.dev.azure.com:v3/org/project/example",
                "myfile",
                Some("v1.0.0".to_string()),
            ),
            (
                "git::git@ssh.dev.azure.com:v3/org/project/example//terraform/myfile?ref=master",
                "git@ssh.dev.azure.com:v3/org/project/example",
                "terraform/myfile",
                Some("master".to_string()),
            ),
            (
                "git::git@ssh.dev.azure.com:v3/org/project/example//terraform/myfile",
                "git@ssh.dev.azure.com:v3/org/project/example",
                "terraform/myfile",
                None,
            ),
        ];

        for (url, expected_repo, expected_path, expected_branch) in test_cases {
            let repo = parse_ssh(url).unwrap();
            assert_eq!(expected_repo, repo.url_without_path);
            assert_eq!(expected_path, repo.path);
            assert_eq!(expected_branch, repo.branch);
        }
    }

    #[test]
    fn test_extract_https_url_information() {
        let test_cases: Vec<(&str, &str, &str, Option<String>)> = vec![
            (
                "git::https://github.com/myorg/example.git//myfile?ref=v1.0.0",
                "https://github.com/myorg/example.git",
                "myfile",
                Some("v1.0.0".to_string()),
            ),
            (
                "git::https://github.com/myorg/example.git//terraform/myfile?ref=master",
                "https://github.com/myorg/example.git",
                "terraform/myfile",
                Some("master".to_string()),
            ),
            (
                "git::https://myserver.com/example.git//terraform/myfile",
                "https://myserver.com/example.git",
                "terraform/myfile",
                None,
            ),
            (
                "git::https://dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
                "https://dev.azure/org/project/_git/example",
                "myfile",
                Some("v1.0.0".to_string()),
            ),
            (
                "git::https://dev.azure/org/project/_git/example//terraform/myfile?ref=master",
                "https://dev.azure/org/project/_git/example",
                "terraform/myfile",
                Some("master".to_string()),
            ),
            (
                "git::https://dev.azure/org/project/_git/example//terraform/myfile",
                "https://dev.azure/org/project/_git/example",
                "terraform/myfile",
                None,
            ),
        ];

        for (url, expected_repo, expected_path, expected_branch) in test_cases {
            let repo = parse_https(url).unwrap();
            assert_eq!(expected_repo, repo.url_without_path);
            assert_eq!(expected_path, repo.path);
            assert_eq!(expected_branch, repo.branch);
        }
    }

    #[test]
    fn test_compare_ssh_get_cache_key() {
        let remote_task_git = RemoteTaskGitBuilder::new().build();

        let test_cases = vec![
            (
                "git::ssh://git@github.com/myorg/example.git//myfile?ref=v1.0.0",
                "git::ssh://git@github.com/myorg/example.git//myfile?ref=v2.0.0",
                false,
            ),
            (
                "git::ssh://git@github.com/myorg/example.git//myfile?ref=v1.0.0",
                "git::ssh://user@myserver.com/example.git//myfile?ref=master",
                false,
            ),
            (
                "git::ssh://git@dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
                "git::ssh://git@dev.azure/org/project/_git/example//myfile?ref=v2.0.0",
                false,
            ),
            (
                "git::ssh://git@github.com/example.git//myfile?ref=v1.0.0",
                "git::ssh://git@github.com/example.git//subfolder/mysecondfile?ref=v1.0.0",
                true,
            ),
            (
                "git::ssh://git@github.com/myorg/example.git//myfile?ref=v1.0.0",
                "git::ssh://git@github.com/myorg/example.git//subfolder/mysecondfile?ref=v1.0.0",
                true,
            ),
            (
                "git::ssh://git@dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
                "git::ssh://git@dev.azure/org/project/_git/example//subfolder/mysecondfile?ref=v1.0.0",
                true,
            ),
        ];

        for (first_url, second_url, expected) in test_cases {
            let first_repo = parse_ssh(first_url).unwrap();
            let second_repo = parse_ssh(second_url).unwrap();
            let first_cache_key = remote_task_git.get_cache_key(&first_repo);
            let second_cache_key = remote_task_git.get_cache_key(&second_repo);
            assert_eq!(expected, first_cache_key == second_cache_key);
        }
    }

    #[test]
    fn test_compare_https_get_cache_key() {
        let remote_task_git = RemoteTaskGitBuilder::new().build();

        let test_cases = vec![
            (
                "git::https://github.com/myorg/example.git//myfile?ref=v1.0.0",
                "git::https://github.com/myorg/example.git//myfile?ref=v2.0.0",
                false,
            ),
            (
                "git::https://github.com/myorg/example.git//myfile?ref=v1.0.0",
                "git::https://bitbucket.com/myorg/example.git//myfile?ref=v1.0.0",
                false,
            ),
            (
                "git::https://dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
                "git::https://dev.azure/org/project/_git/example//myfile?ref=v2.0.0",
                false,
            ),
            (
                "git::https://github.com/myorg/example.git//myfile?ref=v1.0.0",
                "git::https://github.com/myorg/example.git//subfolder/myfile?ref=v1.0.0",
                true,
            ),
            (
                "git::https://github.com/example.git//myfile?ref=v1.0.0",
                "git::https://github.com/example.git//subfolder/myfile?ref=v1.0.0",
                true,
            ),
            (
                "git::https://dev.azure/org/project/_git/example//myfile?ref=v1.0.0",
                "git::https://dev.azure/org/project/_git/example//subfolder/myfile?ref=v1.0.0",
                true,
            ),
        ];

        for (first_url, second_url, expected) in test_cases {
            let first_repo = parse_https(first_url).unwrap();
            let second_repo = parse_https(second_url).unwrap();
            let first_cache_key = remote_task_git.get_cache_key(&first_repo);
            let second_cache_key = remote_task_git.get_cache_key(&second_repo);
            assert_eq!(expected, first_cache_key == second_cache_key);
        }
    }
}
