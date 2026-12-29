use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use jdx_err::{Result, bail};

use crate::args::ToolArg;
use crate::cli::lock::Lock;
use crate::config::Config;
use crate::file::display_path;
use crate::lockfile::{self, Lockfile};
use crate::toolset::{InstallOptions, ResolveOptions, ToolVersion, Toolset};

/// Switch tools to the backend the registry now installs them from
///
/// When the registry moves a tool to another backend, mise keeps installing it
/// from the backend recorded in mise.lock and warns that the registry has a
/// newer one. This moves those lock entries to the registry's backend at the
/// same versions, relocks them to record the new backend's checksums and URLs,
/// and reinstalls installed versions so they come from the new backend.
///
/// A tool is left alone when the registry's backend is an `aqua:` recipe that
/// does not support this platform. Naming such a tool is an error, and nothing
/// is switched. Other backends and release assets are not checked.
///
/// It covers the lockfiles `mise lock` writes: the current project's, or the
/// global config's with `--global`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        r###"mise backends switch communique"###,
        help = r###"Move communique to the registry's current backend"###
    ),
    example(
        r###"mise backends switch --dry-run"###,
        help = r###"List every locked tool the registry now installs from another backend"###
    ),
    verbatim_doc_comment
)]
pub(super) struct BackendsSwitch {
    /// Tools to switch
    ///
    /// Defaults to every configured tool whose locked backend the registry
    /// has replaced. A version (`hk@1.58.1`) limits the switch to that version.
    #[usage(value_name = "TOOL@VERSION", verbatim_doc_comment)]
    tool: Vec<ToolArg>,

    /// Show what would switch without changing the lockfile or installs
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Switch tools in the global config's lockfile instead of the project's
    #[usage(long, short)]
    global: bool,
}

/// One tool's move in one lockfile.
struct Switch {
    short: String,
    from: String,
    lockfile: PathBuf,
    versions: BTreeSet<String>,
    /// The versions a request resolves to. The rest are stale entries, which
    /// are moved only so the relock resolves the tool on the new backend; the
    /// relock then prunes them.
    current: BTreeSet<String>,
}

impl BackendsSwitch {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let (switches, unsupported) = self.find_switches(&config).await?;
        if !unsupported.is_empty() {
            if !self.tool.is_empty() {
                bail!("cannot switch {}", unsupported.join(", "));
            }
            for tool in &unsupported {
                warn!("not switching {tool}");
            }
            if switches.is_empty() {
                return Ok(());
            }
        }
        if switches.is_empty() {
            let scope = if self.global { "global" } else { "project" };
            if self.tool.is_empty() {
                miseprintln!(
                    "every tool in the {scope} lockfile already uses the registry's backend"
                );
                return Ok(());
            }
            let tools = self.tool.iter().map(|t| t.to_string()).collect::<Vec<_>>();
            bail!(
                "{} not locked to a backend the registry has replaced in the {scope} lockfile",
                tools.join(", ")
            );
        }

        let missing = Box::pin(self.switch(switches)).await?;
        if !missing.is_empty() {
            bail!(
                "did not switch {}: the entry is not in that lockfile yet (a legacy monorepo lockfile, for example); run `mise lock` first",
                missing.join(", ")
            );
        }
        Ok(())
    }

    /// Rewrite, relock, and reinstall the switches. Returns the switches whose
    /// entries were not found in their lockfile.
    async fn switch(&self, switches: Vec<Switch>) -> Result<Vec<String>> {
        let mut by_lockfile: BTreeMap<&PathBuf, Vec<&Switch>> = BTreeMap::new();
        for switch in &switches {
            by_lockfile
                .entry(&switch.lockfile)
                .or_default()
                .push(switch);
        }
        let mut switched: BTreeSet<(String, String)> = BTreeSet::new();
        // Tools whose stale entry was replaced, per lockfile: the relock picks
        // their version afresh, so reinstall whichever version that is.
        let mut relocked_tools: BTreeSet<(PathBuf, String)> = BTreeSet::new();
        let mut missing = vec![];
        // Each lockfile's switched tools and the platforms it covered before the
        // rewrite cleared the switched entries' artifacts.
        let mut relocks: Vec<(&PathBuf, BTreeSet<String>, Vec<String>)> = vec![];
        // Entries that had artifact data must get the new backend's back. A
        // stale entry has no version of its own to check: the tool as a whole
        // must have artifacts once the relock replaces it.
        let mut needs_platforms: Vec<(&PathBuf, String, Option<String>)> = vec![];
        // Restored if writing or relocking fails, so a failed switch never
        // leaves entries on the new backend without artifact data.
        let mut originals: Vec<(&PathBuf, Option<String>)> = vec![];
        let mut rewritten: Vec<(&PathBuf, Lockfile)> = vec![];
        for (path, switches) in &by_lockfile {
            let platforms = lockfile::determine_existing_platforms(path)?
                .iter()
                .map(|p| p.to_key())
                .collect::<Vec<_>>();
            let mut tools = BTreeSet::new();
            let mut lockfile = Lockfile::read(path)?;
            for switch in switches {
                let registry = crate::registry::REGISTRY.get(switch.short.as_str());
                let moved = lockfile.switch_backend(
                    &switch.short,
                    &switch.from,
                    &switch.versions,
                    |version| {
                        // Each version moves to the backend the registry picks
                        // for it; version-dependent backends can differ.
                        registry
                            .and_then(|tool| {
                                tool.backends_for_version(Some(version)).first().copied()
                            })
                            .map(str::to_string)
                            .filter(|backend| backend != &switch.from)
                    },
                );
                let not_moved = switch
                    .versions
                    .iter()
                    .filter(|v| !moved.iter().any(|(moved, _, _)| moved == *v))
                    .cloned()
                    .collect::<Vec<_>>();
                if !not_moved.is_empty() {
                    missing.push(format!(
                        "{}@{} in {}",
                        switch.short,
                        not_moved.join(", "),
                        display_path(path)
                    ));
                }
                let prefix = if self.dry_run {
                    "would switch"
                } else {
                    "switching"
                };
                let mut by_backend: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
                let mut stale: Vec<&str> = vec![];
                for (version, backend, had_platforms) in &moved {
                    if !switch.current.contains(version) {
                        stale.push(version);
                        if *had_platforms {
                            needs_platforms.push((path, switch.short.clone(), None));
                        }
                        continue;
                    }
                    by_backend.entry(backend).or_default().push(version);
                    if *had_platforms {
                        needs_platforms.push((path, switch.short.clone(), Some(version.clone())));
                    }
                }
                for (backend, versions) in by_backend {
                    info!(
                        "{prefix} {}@{} from {} to {backend} in {}",
                        switch.short,
                        versions.join(", "),
                        switch.from,
                        display_path(path)
                    );
                }
                if !stale.is_empty() {
                    relocked_tools.insert((path.to_path_buf(), switch.short.clone()));
                    // The relock prunes versions the config does not resolve
                    // to, so these end up replaced by the config's own version
                    // on the new backend.
                    info!(
                        "{} stale {}@{} ({}) in {}; the config resolves to another version, so the relock drops it",
                        if self.dry_run {
                            "would replace"
                        } else {
                            "replacing"
                        },
                        switch.short,
                        stale.join(", "),
                        switch.from,
                        display_path(path)
                    );
                }
                if !moved.is_empty() {
                    tools.insert(switch.short.clone());
                }
                switched.extend(
                    moved
                        .into_iter()
                        .filter(|(v, _, _)| switch.current.contains(v))
                        .map(|(v, _, _)| (switch.short.clone(), v)),
                );
            }
            // A lockfile where nothing moved is left alone: not rewritten,
            // relocked, or snapshotted.
            if tools.is_empty() {
                continue;
            }
            relocks.push((path, tools, platforms));
            if !self.dry_run {
                originals.push((path, crate::file::read_to_string(path).ok()));
                rewritten.push((path, lockfile));
            }
        }
        if self.dry_run || (switched.is_empty() && relocked_tools.is_empty()) {
            return Ok(missing);
        }

        // Snapshot each lockfile and its graph sidecar directory: a relock can
        // replace or prune sidecars, so restoring the lockfile text alone could
        // leave it pointing at files that are gone.
        let mut snapshots = originals
            .iter()
            .map(|(path, content)| Snapshot::take_all(path, content.clone()))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        snapshots.sort_by(|a, b| a.sidecars.cmp(&b.sidecars));
        let result = self
            .write_and_relock(rewritten, relocks, &needs_platforms)
            .await;
        if let Err(err) = result {
            // Attempt every restore and keep the original error. Parents
            // restore before the nested sidecar roots of local lockfiles.
            let failed = snapshots
                .into_iter()
                .filter_map(|snapshot| {
                    let path = display_path(&snapshot.lockfile);
                    snapshot.restore().err().map(|e| format!("{path}: {e}"))
                })
                .collect::<Vec<_>>();
            lockfile::invalidate_caches();
            if failed.is_empty() {
                return Err(err.wrap_err(
                    "could not switch to the new backend; restored the previous lockfiles",
                ));
            }
            return Err(err.wrap_err(format!(
                "could not switch to the new backend, and could not restore {}",
                failed.join(", ")
            )));
        }

        // The lockfiles are switched and complete at this point; a failed
        // reinstall only leaves installs from the old backend in place.
        if let Err(err) = self.reinstall(&switched, &relocked_tools).await {
            let tools = switched
                .iter()
                .map(|(short, version)| format!("{short}@{version}"))
                .chain(relocked_tools.iter().map(|(_, short)| short.clone()))
                .collect::<Vec<_>>()
                .join(" ");
            return Err(err.wrap_err(format!(
                "switched the lockfiles, but reinstalling from the new backend failed; run `mise install --force {tools}` to finish"
            )));
        }
        Ok(missing)
    }

    /// Write the rewritten lockfiles and relock them under the new backend,
    /// failing if an entry that had artifact data did not get the new one's.
    async fn write_and_relock(
        &self,
        rewritten: Vec<(&PathBuf, Lockfile)>,
        relocks: Vec<(&PathBuf, BTreeSet<String>, Vec<String>)>,
        needs_platforms: &[(&PathBuf, String, Option<String>)],
    ) -> Result<()> {
        for (path, lf) in rewritten {
            lf.write(path)?;
        }

        // The rewritten entries carry no artifact data yet. Relock each
        // lockfile on its own, for the platforms it already covered, to record
        // the new backend's checksums and URLs at those versions.
        lockfile::invalidate_caches();
        for (path, tools, platforms) in relocks {
            let tool = tools
                .iter()
                .map(|short| ToolArg::from_str(short))
                .collect::<Result<Vec<_>>>()?;
            // Boxed: the `mise lock` future is deep enough that laying it out
            // inline in this one overflows rustc's query depth on Windows.
            Box::pin(
                Lock {
                    platform: platforms,
                    lockfiles: Some(BTreeSet::from([path.clone()])),
                    ..self.lock(tool)
                }
                .run(),
            )
            .await?;
        }
        let missing = needs_platforms
            .iter()
            .filter(|(path, short, version)| {
                !Lockfile::read(path).is_ok_and(|lf| match version {
                    Some(version) => lf.has_platforms(short, version),
                    None => lf.tool_has_platforms(short),
                })
            })
            .map(|(_, short, version)| match version {
                Some(version) => format!("{short}@{version}"),
                None => short.clone(),
            })
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            bail!(
                "the new backend recorded no artifacts for {}",
                missing.join(", ")
            );
        }
        Ok(())
    }

    /// The `mise lock` run whose scope this command covers.
    fn lock(&self, tool: Vec<ToolArg>) -> Lock {
        Lock {
            tool,
            global: self.global,
            jobs: None,
            dry_run: false,
            platform: vec![],
            bump: false,
            json: false,
            local: false,
            minimum_release_age: None,
            upgrade: false,
            sidecars: false,
            check: false,
            verify: false,
            lockfiles: None,
            projects: Default::default(),
        }
    }

    fn selected(&self, short: &str, version: &str, locked: &str) -> bool {
        self.tool.is_empty()
            || self.tool.iter().any(|t| {
                let configured = crate::toolset::install_state::state_short(&t.ba.short);
                (configured == short || configured == locked)
                    && t.version.as_ref().is_none_or(|v| v == version)
            })
    }

    /// The versions each lockfile in this command's scope locks, resolved from
    /// every config source (mise.toml, idiomatic version files, .tool-versions)
    /// on its own, so a project tool cannot hide a global one with the same
    /// name. Each tool maps to its lockfile the way `mise lock` maps it.
    async fn scoped_versions(&self, config: &Arc<Config>) -> Result<Vec<(PathBuf, ToolVersion)>> {
        let targets: BTreeSet<PathBuf> = self
            .lock(vec![])
            .lockfile_targets(config)
            .into_keys()
            .collect();
        let mut versions = vec![];
        for cf in config.config_files.values() {
            let mut ts: Toolset = cf.to_tool_request_set()?.into();
            ts.resolve_with_opts(config, &ResolveOptions::default())
                .await?;
            for (_, tv) in ts.list_current_versions() {
                if let Some((lockfile, _)) =
                    lockfile::lockfile_path_for_tool_source(config, tv.request.source())
                    && let Some(target) = targets
                        .iter()
                        .find(|target| lockfile::same_file_path(target, &lockfile))
                {
                    versions.push((target.clone(), tv));
                }
            }
        }
        Ok(versions)
    }

    /// Every configured tool, or each named one, that a lock entry in this
    /// command's scope keeps on a backend the registry has replaced. Also
    /// returns why each tool whose new backend cannot install it here is left
    /// out.
    async fn find_switches(&self, config: &Arc<Config>) -> Result<(Vec<Switch>, Vec<String>)> {
        let mut switches: Vec<Switch> = vec![];
        let mut unsupported: BTreeMap<(PathBuf, String), String> = BTreeMap::new();
        for (lockfile, tv) in self.scoped_versions(config).await? {
            let short = tv.short().to_string();
            for (from, version, current) in self.superseded_entries(&lockfile, &tv)? {
                if !self.selected(&short, &version, &from) {
                    continue;
                }
                // The config resolves to `tv.version` here, whether the entry
                // is that version or a stale one the relock replaces with it.
                if let Some(reason) = unsupported_replacement(&short, &tv).await {
                    unsupported.insert(
                        (lockfile.clone(), short.clone()),
                        format!("{short}@{} {reason}", tv.version),
                    );
                    continue;
                }
                match switches
                    .iter_mut()
                    .find(|s| s.short == short && s.lockfile == lockfile && s.from == from)
                {
                    Some(switch) => {
                        if current {
                            switch.current.insert(version.clone());
                        }
                        switch.versions.insert(version);
                    }
                    None => switches.push(Switch {
                        short: short.clone(),
                        from,
                        lockfile: lockfile.clone(),
                        current: if current {
                            BTreeSet::from([version.clone()])
                        } else {
                            BTreeSet::new()
                        },
                        versions: BTreeSet::from([version]),
                    }),
                }
            }
        }
        // Another config's request for the same tool must not move it either.
        switches.retain(|s| !unsupported.contains_key(&(s.lockfile.clone(), s.short.clone())));
        Ok((switches, unsupported.into_values().collect()))
    }

    /// The backend and version of each lock entry in `lockfile` that keeps
    /// `tv`'s tool on a backend the registry has replaced.
    ///
    /// A request that resolved from the lockfile names its entry. One that did
    /// not (the entry's specifier no longer matches the config, say) still has
    /// its backend bound by the lockfile, and install keeps using that backend,
    /// so every entry recorded under it counts. The flag says whether an entry
    /// is the version the request resolves to.
    fn superseded_entries(
        &self,
        lockfile: &Path,
        tv: &ToolVersion,
    ) -> Result<Vec<(String, String, bool)>> {
        if tv.resolved_from_lockfile() {
            return Ok(tv
                .ba()
                .superseded_backend(&tv.version)
                .map(|(from, _)| (from, tv.version.clone(), true))
                .into_iter()
                .collect());
        }
        Ok(Lockfile::read(lockfile)?
            .locked_backends(tv.short())
            .into_iter()
            .filter(|(version, backend)| {
                tv.ba()
                    .superseded_backend(version)
                    .is_some_and(|(current, _)| &current == backend)
            })
            .map(|(version, backend)| {
                let current = version == tv.version;
                (backend, version, current)
            })
            .collect())
    }

    /// Reinstall the switched versions that are installed, from the new
    /// backend. In the legacy layout installs are keyed by tool and version, not
    /// backend, so an install from the old backend would otherwise keep
    /// satisfying the new lock entry. In the identity layout the new backend's
    /// installation is a different one, so a version is reinstalled when its
    /// version path (the old backend's install, or its version link) is there.
    async fn reinstall(
        &self,
        switched: &BTreeSet<(String, String)>,
        relocked_tools: &BTreeSet<(PathBuf, String)>,
    ) -> Result<()> {
        let mut config = Config::reset().await?;
        let mut requests = vec![];
        // Read once, and only if some switched version has no version path.
        let mut installations = None;
        for (lockfile, tv) in self.scoped_versions(&config).await? {
            if !switched.contains(&(tv.short().to_string(), tv.version.clone()))
                && !relocked_tools.contains(&(lockfile, tv.short().to_string()))
            {
                continue;
            }
            // The old backend's install may be in the user's root or in a shared
            // or system one, and may have no version link (Windows without
            // junctions), so its receipt is looked for too.
            let installed = tv.backend()?.is_version_installed(&config, &tv, false)
                || (crate::install_layout::resolver::enabled()
                    && (std::iter::once(crate::dirs::INSTALLS.to_path_buf())
                        .chain(crate::env::shared_install_dirs())
                        .any(|root| {
                            tv.ba()
                                .installs_path()
                                .file_name()
                                .is_some_and(|tool_dir| has_version_path(&root.join(tool_dir), &tv))
                        })
                        || installations
                            .get_or_insert_with(crate::install_layout::resolver::installations)
                            .iter()
                            .any(|i| {
                                i.version == layout_version(&tv)
                                    && i.requested_as.as_deref() == Some(tv.short())
                            })));
            if installed {
                requests.push(tv.request);
            }
        }
        if requests.is_empty() {
            return Ok(());
        }
        let opts = InstallOptions {
            reason: "backends switch".to_string(),
            force: true,
            ..Default::default()
        };
        let mut ts = config.get_toolset().await?.clone();
        // Boxed like the relock: installing locks the new versions, and that
        // future laid out inline overflows rustc's query depth on Windows.
        Box::pin(ts.install_all_versions(&mut config, requests, &opts)).await?;
        Ok(())
    }
}

/// Why the registry's backend for `short` at `version` cannot install it on
/// this platform, if it is known not to.
async fn unsupported_replacement(short: &str, tv: &ToolVersion) -> Option<String> {
    let version = tv.version.as_str();
    let full = crate::registry::REGISTRY
        .get(short)?
        .backends_for_version(Some(version))
        .first()
        .copied()?;
    let reason = crate::backend::platform_unsupported_reason(
        short,
        full,
        version,
        // Without the old backend's registry defaults: the user's own options.
        Some(&tv.request.without_registry_options().options()),
    )
    .await?;
    Some(format!("to {full}: {reason}"))
}

/// A lockfile and its graph sidecar directory as they were before the switch.
struct Snapshot {
    lockfile: PathBuf,
    content: Option<String>,
    sidecars: PathBuf,
    sidecar_snapshot: SidecarSnapshot,
}

enum SidecarSnapshot {
    /// There was no sidecar directory, so remove anything the failed relock created.
    Missing,
    /// A linked root is external to this project and must remain untouched.
    Linked,
    /// Preserve an existing ordinary sidecar directory for rollback.
    Present(tempfile::TempDir),
}

impl Snapshot {
    /// Snapshots of a lockfile and of each sidecar directory a relock can
    /// change: the one its entries record, which a relock prunes, and the one
    /// this config mode chooses for a new lockfile, where a relock that drops
    /// every recorded graph writes. Only the first restores the lockfile text.
    fn take_all(lockfile: &Path, content: Option<String>) -> Result<Vec<Self>> {
        // A symlinked lockfile keeps its sidecars beside the target, where
        // reads and writes resolve it.
        let target = if lockfile.is_symlink() {
            std::fs::canonicalize(lockfile).unwrap_or_else(|_| lockfile.to_path_buf())
        } else {
            lockfile.to_path_buf()
        };
        let recorded = lockfile::recorded_sidecar_dir(&target);
        let default = lockfile::sidecar_root(&target);
        let mut snapshots = vec![Self::take(lockfile, &target, content, recorded)?];
        if snapshots[0].sidecars != default {
            snapshots.push(Self::take(lockfile, &target, None, default)?);
        }
        Ok(snapshots)
    }

    fn take(
        lockfile: &Path,
        target: &Path,
        content: Option<String>,
        sidecars: PathBuf,
    ) -> Result<Self> {
        let sidecar_snapshot =
            if lockfile::symlink_below(target.parent().unwrap_or(Path::new(".")), &sidecars)
                .is_some()
            {
                SidecarSnapshot::Linked
            } else if sidecars.is_dir() {
                let copy = tempfile::tempdir()?;
                crate::file::copy_dir_all_preserve_symlinks(
                    &sidecars,
                    &copy.path().join("sidecars"),
                )?;
                SidecarSnapshot::Present(copy)
            } else {
                SidecarSnapshot::Missing
            };
        Ok(Self {
            lockfile: lockfile.to_path_buf(),
            content,
            sidecars,
            sidecar_snapshot,
        })
    }

    fn restore(self) -> Result<()> {
        // Restore the sidecars even when the lockfile text cannot be, and keep
        // the backup whenever either step fails.
        let lockfile_restored = match &self.content {
            Some(content) => crate::file::write(&self.lockfile, content),
            None => Ok(()),
        };
        let sidecars_restored = (|| -> Result<()> {
            match &self.sidecar_snapshot {
                SidecarSnapshot::Linked => Ok(()),
                SidecarSnapshot::Missing => self.remove_sidecars_if_present(),
                SidecarSnapshot::Present(copy) => {
                    self.remove_sidecars_if_present()?;
                    crate::file::copy_dir_all_preserve_symlinks(
                        &copy.path().join("sidecars"),
                        &self.sidecars,
                    )
                }
            }
        })();
        let err = match (lockfile_restored, sidecars_restored) {
            (Ok(()), Ok(())) => return Ok(()),
            (Err(err), Ok(())) | (Ok(()), Err(err)) => err,
            (Err(lockfile), Err(sidecars)) => lockfile.wrap_err(format!("{sidecars:#}")),
        };
        match self.sidecar_snapshot {
            // Keep the backup instead of letting the temp dir delete it.
            SidecarSnapshot::Present(copy) => Err(err.wrap_err(format!(
                "the previous sidecars are kept in {}",
                display_path(copy.keep().join("sidecars"))
            ))),
            SidecarSnapshot::Missing | SidecarSnapshot::Linked => Err(err),
        }
    }

    fn remove_sidecars_if_present(&self) -> Result<()> {
        match std::fs::symlink_metadata(&self.sidecars) {
            Ok(_) => crate::file::remove_all(&self.sidecars),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// `tv`'s version as installations and version paths name it (`ref-main` for
/// `ref:main`).
fn layout_version(tv: &ToolVersion) -> String {
    crate::install_layout::resolver::identity_scope(tv)
        .map(|(_, version)| version)
        .unwrap_or_else(|| tv.version.replace([':', '/'], "-"))
}

/// Whether the tool directory `tool_dir` has a version path for `tv`'s version,
/// as the backend before the switch named it. That is `tv`'s own path name, or
/// the version with the private dependency-graph suffix an aube or uv install
/// adds (`1.0.0~aube~…`), which only one of the two backends may carry.
fn has_version_path(tool_dir: &Path, tv: &ToolVersion) -> bool {
    let version = layout_version(tv);
    if tool_dir.join(tv.tv_pathname()).exists() || tool_dir.join(&version).exists() {
        return true;
    }
    let suffixed = format!("{version}~");
    std::fs::read_dir(tool_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&suffixed))
                && entry.path().exists()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The snapshot of a lockfile with no recorded graphs, whose recorded and
    /// default sidecar directories are the same.
    fn take_one(lockfile: &Path) -> Snapshot {
        let mut snapshots = Snapshot::take_all(lockfile, None).unwrap();
        assert_eq!(snapshots.len(), 1);
        snapshots.pop().unwrap()
    }

    #[test]
    fn snapshot_restore_removes_sidecars_when_none_existed() {
        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("project/mise.lock");
        std::fs::create_dir_all(lockfile.parent().unwrap()).unwrap();
        let sidecars = lockfile::sidecar_root(&lockfile);
        let snapshot = take_one(&lockfile);
        assert!(!sidecars.exists());

        std::fs::create_dir_all(&sidecars).unwrap();
        std::fs::write(sidecars.join("partial"), "new sidecar").unwrap();
        snapshot.restore().unwrap();

        assert!(!sidecars.exists());
    }

    #[test]
    fn snapshot_restore_preserves_an_empty_sidecar_directory() {
        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("project/mise.lock");
        std::fs::create_dir_all(lockfile.parent().unwrap()).unwrap();
        let sidecars = lockfile::sidecar_root(&lockfile);
        std::fs::create_dir_all(&sidecars).unwrap();
        let snapshot = take_one(&lockfile);

        std::fs::write(sidecars.join("partial"), "new sidecar").unwrap();
        snapshot.restore().unwrap();

        assert!(sidecars.is_dir());
        assert_eq!(std::fs::read_dir(&sidecars).unwrap().count(), 0);
    }

    #[test]
    fn snapshot_restore_keeps_graphs_in_the_layout_the_lockfile_records() {
        // A lockfile written as the global config dir keeps its graphs in
        // `locks/`, which a project relock prunes; rollback must restore them.
        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("project/mise.lock");
        let graph = temp.path().join("project/locks/npm-fixture/1.0.0");
        std::fs::create_dir_all(&graph).unwrap();
        std::fs::write(graph.join("aube-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        std::fs::write(graph.join("package.json"), "{}").unwrap();
        let content = format!(
            "[[tools.\"npm:fixture\"]]\nversion = \"1.0.0\"\naube = {{ path = \"locks/npm-fixture/1.0.0\", digest = \"sha256:{}\" }}\n",
            "0".repeat(64)
        );
        std::fs::write(&lockfile, &content).unwrap();
        assert_ne!(
            lockfile::sidecar_root(&lockfile),
            graph.parent().unwrap().parent().unwrap()
        );
        let snapshots = Snapshot::take_all(&lockfile, Some(content.clone())).unwrap();
        let roots: Vec<_> = snapshots.iter().map(|s| s.sidecars.clone()).collect();
        assert_eq!(
            roots,
            [
                temp.path().join("project/locks"),
                lockfile::sidecar_root(&lockfile)
            ]
        );

        // The relock pruned the recorded graph and wrote a new one where a
        // lockfile with no recorded graphs keeps them.
        std::fs::remove_dir_all(temp.path().join("project/locks")).unwrap();
        std::fs::create_dir_all(lockfile::sidecar_root(&lockfile).join("npm-fixture/2.0.0"))
            .unwrap();
        std::fs::write(&lockfile, "").unwrap();
        for snapshot in snapshots {
            snapshot.restore().unwrap();
        }
        assert!(!lockfile::sidecar_root(&lockfile).exists());

        assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), content);
        assert_eq!(
            std::fs::read_to_string(graph.join("aube-lock.yaml")).unwrap(),
            "lockfileVersion: '9.0'\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_restore_leaves_a_linked_sidecar_root_untouched() {
        for link_sidecars_root in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let lockfile = temp.path().join("project/mise.lock");
            std::fs::create_dir_all(lockfile.parent().unwrap()).unwrap();
            let sidecars = lockfile::sidecar_root(&lockfile);
            let external = temp.path().join("external");
            let linked_path = if link_sidecars_root {
                &sidecars
            } else {
                sidecars.parent().unwrap()
            };
            let external_sidecars = if link_sidecars_root {
                external.clone()
            } else {
                external.join("locks")
            };
            std::fs::create_dir_all(&external_sidecars).unwrap();
            std::fs::write(external_sidecars.join("keep"), "external data").unwrap();
            std::fs::create_dir_all(linked_path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&external, linked_path).unwrap();
            let snapshot = take_one(&lockfile);

            snapshot.restore().unwrap();

            assert!(
                std::fs::symlink_metadata(linked_path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read_link(linked_path).unwrap(), external);
            assert_eq!(
                std::fs::read_to_string(external_sidecars.join("keep")).unwrap(),
                "external data"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_restore_leaves_a_dangling_sidecar_link_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("project/mise.lock");
        std::fs::create_dir_all(lockfile.parent().unwrap()).unwrap();
        let sidecars = lockfile::sidecar_root(&lockfile);
        std::fs::create_dir_all(sidecars.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(temp.path().join("missing"), &sidecars).unwrap();
        let snapshot = take_one(&lockfile);

        snapshot.restore().unwrap();

        assert!(
            std::fs::symlink_metadata(&sidecars)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&sidecars).unwrap(),
            temp.path().join("missing")
        );
    }
}
