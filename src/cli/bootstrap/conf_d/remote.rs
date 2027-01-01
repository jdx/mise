//! Keep Git credentials and any
//! unselected team folders off the target, including during a dry run.
use super::{Declarations, Package, declarations, git};
use crate::config::Settings;
use crate::system::remote::{
    FolderSource, FolderState, RemoteHost, archive_excludes, excluded_path,
};
use crate::system::remote_repository::Source;
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use std::path::Path;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::sync::Mutex;

#[derive(Debug)]
struct HostFolders {
    sources: Declarations,
    envs: Vec<String>,
    excludes: Option<ProjectExcludes>,
    preserve_local: bool,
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
        let files = super::manifests(repository.is_some());
        if !files.iter().any(|name| dir.join(name).exists()) {
            continue;
        }
        // --adopt sends the whole Git bundle. Only the project archive
        // honors inventory and command-line exclusions.
        let excludes = if repository.is_none() {
            Some(ProjectExcludes {
                globs: archive_excludes(&host.exclude)?,
                patterns: host.exclude.clone(),
            })
        } else {
            None
        };
        let filtered = excludes.as_ref().map(|e| e.manifests(files)).transpose()?;
        let (sources, envs) = declarations(
            dir,
            filtered.as_deref().unwrap_or(files),
            super::Discovery::Remote {
                names: host.mise_env.as_deref(),
            },
        )?;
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
                excludes,
                preserve_local: repository.is_some() && !dir.join("miserc.local.toml").exists(),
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

#[derive(Debug)]
struct ProjectExcludes {
    globs: globset::GlobSet,
    patterns: Vec<String>,
}

impl ProjectExcludes {
    fn manifests(&self, files: &[&'static str]) -> Result<Vec<&'static str>> {
        // Ask the same tar that sends the project which names survive.
        // Use empty files so excluded declarations are never read.
        let markers = tempfile::tempdir()?;
        for name in files {
            let path = markers.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::File::create(path)?;
        }
        let listing = filtered_listing(markers.path(), &self.patterns)?;
        Ok(files
            .iter()
            .copied()
            .filter(|name| listing.lines().any(|s| s.trim_start_matches("./") == *name))
            .collect())
    }

    // Do not silently truncate a pinned tree. Check both its Git paths
    // and the names under which the host would see the imported files.
    fn check_tree(&self, root: &Path, name: &str, source: &str) -> Result<()> {
        let git = git::parse(source)?;
        let mounts = super::PROJECT_FOLDERS.map(|folder| Path::new(folder).join(name));
        let mut entries = 0;
        for item in walkdir::WalkDir::new(root) {
            entries += 1;
            let item = item?;
            let relative = item.path().strip_prefix(root)?;
            if excluded_path(&self.globs, &Path::new(&git.path).join(relative))
                || mounts
                    .iter()
                    .any(|mount| excluded_path(&self.globs, &mount.join(relative)))
                || excluded_path(&self.globs, relative)
            {
                bail!(
                    "a remote exclusion would omit part of conf.d/{name}; cannot send an incomplete snapshot"
                );
            }
        }
        // The local tar is authoritative for platform-specific patterns.
        // Check its listing before adding the protocol metadata (e.g.
        // --exclude '*.json' must not remove pins.json). Git paths containing
        // newlines and links were already rejected at export.
        if filtered_listing(root, &self.patterns)?.lines().count() != entries {
            bail!("remote exclusions prevent sending a complete conf.d/{name} snapshot")
        }
        Ok(())
    }
}

fn filtered_listing(root: &Path, patterns: &[String]) -> Result<String> {
    let archive = NamedTempFile::new()?;
    let status = tar()
        .args(["-cf", "-"])
        .args(patterns.iter().map(|p| format!("--exclude={p}")))
        .arg("-C")
        .arg(root)
        .arg(".")
        .stdout(archive.reopen()?)
        .status()?;
    if !status.success() {
        bail!("could not check remote conf.d exclusions")
    }
    let listing = tar().args(["-tf", "-"]).stdin(archive.reopen()?).output()?;
    if !listing.status.success() {
        bail!("could not list remote conf.d archive")
    }
    Ok(String::from_utf8(listing.stdout)?)
}

fn tar() -> std::process::Command {
    let mut cmd = std::process::Command::new("tar");
    cmd.env_remove("TAR_OPTIONS").env("COPYFILE_DISABLE", "1");
    cmd
}

#[async_trait::async_trait]
impl FolderSource for HostFolders {
    async fn archive(&self, state: FolderState) -> Result<NamedTempFile> {
        let temp = tempfile::tempdir()?;
        let mut package = Package::new(temp.path().to_owned(), false)?;
        let mut fetches = self.fetches.lock().await;
        for (name, d) in &self.sources {
            // Intersect the controller's allowed sources with the host's
            // active checkout. Never accept a URL supplied by the host.
            let id = crate::config::conf_d::source_id(name, &d.source);
            if !state.selected.contains(&id) || (!self.update && state.installed.contains(&id)) {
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
                .resolve(&mut fetches, name, &d.source, self.yes, false)
                .await?;
            if let Some(excludes) = &self.excludes {
                excludes.check_tree(&package.tree(&d.source), name, &d.source)?;
            }
        }
        drop(fetches);
        package.save()?;
        if self.preserve_local {
            // Only a file absent from the adopted bundle can supply local
            // sources. A missing pin from a sent file must stay an error.
            std::fs::File::create(temp.path().join(super::PRESERVE_LOCAL))?;
        }
        let archive = NamedTempFile::new()?;
        let status = tar()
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
