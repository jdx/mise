//! Resolve before the first connection. Keep Git credentials and any
//! unselected team folders off the target, including during a dry run.
use super::{Package, declarations, git};
use crate::config::Settings;
use crate::system::{remote::RemoteHost, remote_repository::Source};
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use std::sync::Arc;
use tempfile::NamedTempFile;

pub(in crate::cli::bootstrap) async fn archives(
    hosts: &[&RemoteHost],
    repository: Option<&Source>,
    yes: bool,
) -> Result<IndexMap<String, Arc<NamedTempFile>>> {
    let mut archives = IndexMap::new();
    let mut fetches = git::Fetches::default();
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
        let temp = tempfile::tempdir()?;
        let mut package = Package::new(temp.path().to_owned(), false)?;
        for d in sources.values() {
            if !d.env.is_empty() && !d.env.iter().any(|s| envs.contains(s)) {
                continue;
            }
            if repository.is_some() && d.source.starts_with("git::file:") {
                bail!("a remote adoption cannot read local Git folders from the controller")
            }
            package.resolve(&mut fetches, &d.source, yes, false).await?;
        }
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
            bail!("could not archive conf.d folders for {}", host.name)
        }
        archives.insert(host.name.clone(), Arc::new(archive));
    }
    Ok(archives)
}
