//! Keep Git credentials and any
//! unselected team folders off the target, including during a dry run.
use super::{Declarations, Package, declarations, git};
use crate::config::Settings;
use crate::system::remote::{FolderSource, FolderState, RemoteHost};
use crate::system::remote_repository::Source;
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::sync::Mutex;

#[derive(Debug)]
struct HostFolders {
    sources: Declarations,
    envs: Vec<String>,
    fetches: Arc<Mutex<git::Fetches>>,
    yes: bool,
    update: bool,
}

pub(in crate::cli::bootstrap) fn archives(
    hosts: &[&RemoteHost],
    repository: Option<&Source>,
    yes: bool,
    update: bool,
) -> Result<IndexMap<String, Arc<dyn FolderSource>>> {
    let mut archives: IndexMap<String, Arc<dyn FolderSource>> = IndexMap::new();
    let fetches = Arc::new(Mutex::new(git::Fetches::default()));
    let adopted = tempfile::tempdir()?;
    if let Some(repo) = repository {
        repo.export_miserc(adopted.path())?;
    }
    for host in hosts {
        let dir = if repository.is_some() {
            adopted.path()
        } else {
            &host.source
        };
        let (sources, envs) = declarations(dir, repository.is_some(), host.mise_env.as_deref())?;
        if sources.is_empty() {
            continue;
        }
        Settings::get().ensure_experimental(mise_config::experimental::GIT_CONF_D.what)?;
        if repository.is_some() && sources.values().any(|d| d.source.starts_with("git::file:")) {
            bail!("a remote adoption cannot read local Git folders from the controller")
        }
        archives.insert(
            host.name.clone(),
            Arc::new(HostFolders {
                sources,
                envs,
                yes,
                update,
                fetches: fetches.clone(),
            }),
        );
    }
    Ok(archives)
}

// The target can report a platform, never ask for another inventory
// role or supply a repository URL for the controller to fetch.
fn platform_name(name: &str) -> bool {
    if matches!(
        name,
        "unix" | "alpine" | "arch" | "debian" | "fedora" | "suse" | "wsl"
    ) {
        return true;
    }
    let os = match name.split_once('-') {
        None => name,
        Some((
            os,
            "x64" | "x86" | "arm64" | "arm" | "riscv64" | "powerpc64" | "s390x" | "loongarch64",
        )) => os,
        Some(_) => return false,
    };
    matches!(
        os,
        "linux" | "macos" | "windows" | "freebsd" | "netbsd" | "openbsd" | "android"
    )
}

#[async_trait::async_trait]
impl FolderSource for HostFolders {
    async fn archive(&self, state: FolderState) -> Result<NamedTempFile> {
        let temp = tempfile::tempdir()?;
        let mut package = Package::new(temp.path().to_owned(), false)?;
        let mut fetches = self.fetches.lock().await;
        for (name, d) in &self.sources {
            if !self.update
                && state
                    .installed
                    .contains(&crate::config::conf_d::source_id(name, &d.source))
            {
                continue;
            }
            // Global environment sets on the target take precedence over
            // project sets. The host can narrow the selection, but cannot
            // cause a new private role to be sent without authorization.
            let platform = d
                .env
                .iter()
                .any(|s| platform_name(s) && state.platforms.contains(s));
            if !d.env.is_empty() && !platform {
                let mut active = d.env.iter().filter(|s| state.envs.contains(s)).peekable();
                let Some(role) = active.peek().copied() else {
                    continue;
                };
                if !active.any(|s| self.envs.contains(s)) {
                    bail!(
                        "the host selected conf.d/{name} through {role:?} outside the controller's selection; name the role explicitly with --remote-env {role}"
                    );
                }
            }
            package
                .resolve(&mut fetches, &d.source, self.yes, false)
                .await?;
        }
        drop(fetches);
        package.save()?;
        let archive = NamedTempFile::new()?;
        let status = std::process::Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .env("COPYFILE_DISABLE", "1")
            .args(["-czf", "-", "-C"])
            .arg(temp.path())
            .arg(".")
            .stdout(archive.reopen()?)
            .status()?;
        if !status.success() {
            bail!("could not archive conf.d folders")
        }
        Ok(archive)
    }
}
