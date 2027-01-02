use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backend::{Backend, release_dates};
use crate::config::{Alias, Config, Settings, SettingsExt};
use crate::plugins::VERSION_REGEX;
use crate::semver::{split_version_prefix, version_sort_key};
use crate::toolset::{
    ConfigScope, ResolveOptions, ToolRequest, ToolVersion, Toolset, ToolsetBuilder, install_state,
};
use crate::{dirs, env, file};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, WrapErr};
use path_absolutize::Absolutize;
use versions::Versioning;

/// Rebuild runtime links for the toolset. `changed` holds the paths this command
/// installed into, removed from or was explicitly pointed at; see
/// [`leave_alone`].
pub async fn rebuild_for_toolset(
    config: &Arc<Config>,
    ts: &Toolset,
    changed: &[PathBuf],
) -> Result<()> {
    rebuild_for_backends(config, ts, ts.list_cached_and_current_backends(), changed).await
}

pub(crate) async fn rebuild_for_backends(
    config: &Arc<Config>,
    ts: &Toolset,
    backends: impl IntoIterator<Item = Arc<dyn Backend>>,
    changed: &[PathBuf],
) -> Result<()> {
    // Look at what the `global` links name before resolving what they should name, and drop
    // what was read before that. A version that is still the same install when the links are
    // removed was there for the resolution to see. One that another mise reinstalled
    // meanwhile may not have been, and is then not taken for one no longer selected.
    let rebuilds = backends
        .into_iter()
        .flat_map(|backend| {
            install_dirs_for(&backend)
                .into_iter()
                .map(move |installs_dir| {
                    let global_before = global_install(&backend, &installs_dir);
                    (backend.clone(), installs_dir, global_before)
                })
        })
        .collect_vec();
    install_state::reset_tools();
    let global = global_toolset(config, ConfigScope::GlobalOnly).await;
    // A shared dir belongs to the administrator: its `global` link follows the
    // system config alone, never the invoking user's global config.
    let system = if env::shared_install_dirs().is_empty() {
        None
    } else {
        global_toolset(config, ConfigScope::SystemOnly).await
    };
    let rebuilt = run_all_rebuilds(rebuilds, |(backend, installs_dir, global_before)| {
        let shared = !is_own_installs_dir(backend.ba(), &installs_dir);
        if shared && leave_alone(&installs_dir, changed) {
            return Ok(());
        }
        let global = if shared {
            system.as_ref()
        } else {
            global.as_ref()
        };
        rebuild_symlinks_in_dir(config, ts, global, &backend, &installs_dir, global_before)
            .wrap_err_with(|| {
                format!(
                    "failed to rebuild runtime symlinks for {} in {}",
                    backend.ba().short,
                    installs_dir.display()
                )
            })
    });
    // A link may now stand where a directory was, or the other way around.
    crate::toolset::install_state::forget_installed_checks();
    rebuilt
}

/// The tools global and system config select, resolved against what is
/// installed. It backs the `global` link, which names the version in use
/// outside any project, so project config and `MISE_*_VERSION` stay out of it.
/// `None` when it could not be built, or when `--no-config` skipped the config that
/// says what is selected, so the links already there are kept.
pub(crate) async fn global_toolset(config: &Arc<Config>, scope: ConfigScope) -> Option<Toolset> {
    if Settings::no_config() {
        debug!("skipping global runtime symlink, config is not loaded");
        return None;
    }
    let built = ToolsetBuilder::new()
        .with_scope(scope)
        .without_runtime_env()
        .build_unresolved(config);
    let mut global = match built {
        Ok(global) => global,
        Err(err) => {
            debug!("skipping global runtime symlink, global config did not load: {err:#}");
            return None;
        }
    };
    let opts = ResolveOptions {
        offline: true,
        ..ResolveOptions::without_lockfile_warnings()
    };
    if let Err(err) = global.resolve_with_opts(config, &opts).await {
        debug!("skipping global runtime symlink, global tools did not resolve: {err:#}");
        return None;
    }
    Some(global)
}

fn run_all_rebuilds<T>(
    rebuilds: impl IntoIterator<Item = T>,
    mut rebuild: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    let errors = rebuilds
        .into_iter()
        .filter_map(|item| rebuild(item).err())
        .collect_vec();
    if errors.is_empty() {
        return Ok(());
    }
    Err(jdx_err::err!(
        "{} runtime symlink repair(s) failed:\n{}",
        errors.len(),
        errors.iter().map(|err| format!("{err:#}")).join("\n")
    ))
}

/// Whether to skip a shared tool dir altogether, because this command changed nothing
/// there. The system installs dir is the exception: whoever can write it is its
/// administrator, and any command of theirs keeps its links up to date.
///
/// A dir in `shared_install_dirs` is only read, also when this user can write it. It can
/// be the installs dir of another setup, whose config selects what its links name. And
/// what this user sees in a dir they cannot write may differ from what its owner sees (an
/// install linking into a home only the owner can read), which is no reason to elevate
/// and rewrite it, or to fail the command.
///
/// One that is this user's own installs dir through a symlink was rebuilt as that.
fn leave_alone(installs_dir: &Path, changed: &[PathBuf]) -> bool {
    if installs_dir
        .parent()
        .is_some_and(|root| file::same_file(root, &dirs::INSTALLS))
    {
        return true;
    }
    !(is_system_installs_dir(installs_dir) && writable_by_us(installs_dir))
        && !any_within(changed, installs_dir)
}

/// What removing the installation at `install_path` changes, for the `changed` of a rebuild.
/// Call it before the removal: an identity-layout installation is beside the tool dirs, so
/// only its version links say which of them lose a version.
pub fn changed_by_removal(install_path: &Path) -> Vec<PathBuf> {
    use crate::install_layout::resolver;

    let mut changed = vec![install_path.to_path_buf()];
    if resolver::dir_name_of(install_path).is_some() {
        changed.extend(
            resolver::version_links(install_path)
                .into_iter()
                .map(|(link, _)| link),
        );
    }
    changed
}

/// The install paths of `versions` that an install wrote to, for the `changed` of a
/// rebuild. A version that was there already can come back from an install too. One in a
/// `shared_install_dirs` dir was, unless the command named that dir: nothing else installs
/// into it.
pub fn changed_by_install<'a>(versions: impl IntoIterator<Item = &'a ToolVersion>) -> Vec<PathBuf> {
    versions
        .into_iter()
        .filter_map(|tv| {
            let path = tv.install_path();
            (tv.install_path_is_explicit
                || env::install_path_category(&path) != env::InstallPathCategory::Shared)
                .then_some(path)
        })
        .collect()
}

/// Whether one of `paths` is in the tool dir `dir`. The two may spell a configured root
/// differently: `..` is cleaned from `--system` and `--shared` destinations, and one can
/// lead through a symlink. Only the root is resolved, since a path may be gone by now, and
/// a version can be a link to somewhere else.
fn any_within(paths: &[PathBuf], dir: &Path) -> bool {
    let clean = |p: &Path| {
        p.absolutize()
            .map_or_else(|_| p.to_path_buf(), |p| p.into_owned())
    };
    let dir = clean(dir);
    paths.iter().map(|path| clean(path)).any(|path| {
        path.starts_with(&dir)
            || path.ancestors().any(|tool_dir| {
                tool_dir.file_name() == dir.file_name()
                    && tool_dir
                        .parent()
                        .zip(dir.parent())
                        .is_some_and(|(a, b)| file::same_file(a, b))
            })
    })
}

/// All install directories to consider for a backend: the backend's primary
/// installs_path plus any shared/system dirs that contain the tool.
fn install_dirs_for(backend: &Arc<dyn Backend>) -> Vec<PathBuf> {
    let ba = backend.ba();
    let mut dirs = vec![ba.installs_path().to_path_buf()];
    let tool_dir_name = ba.tool_dir_name();
    for shared_dir in env::shared_install_dirs() {
        let dir = shared_dir.join(&tool_dir_name);
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Whether `installs_dir` is this tool's dir in the user's own installs root.
/// `installs_path()` cannot say: install state points a tool installed only in
/// a shared dir at that shared dir.
fn is_own_installs_dir(ba: &crate::args::BackendArg, installs_dir: &Path) -> bool {
    installs_dir == dirs::INSTALLS.join(ba.tool_dir_name())
}

/// The tool dirs in the installs root `root`, which the command named, that a failed install
/// of `backends` may have taken a version from. Without those this user cannot write: a
/// failure is no reason to elevate.
pub(crate) fn changed_by_failure(root: &Path, backends: &[Arc<dyn Backend>]) -> Vec<PathBuf> {
    backends
        .iter()
        .map(|backend| root.join(backend.ba().tool_dir_name()))
        .filter(|dir| writable_by_us(dir))
        .collect()
}

/// Whether `installs_dir` is a tool's dir in the system installs dir.
fn is_system_installs_dir(installs_dir: &Path) -> bool {
    installs_dir.parent() == Some(Settings::get().system_installs_dir())
}

/// An identity install locks its hashed directory, not the version link it
/// writes here. Serialize that write with the check and publication of runtime
/// links, since a concrete version can also be another version's prefix.
pub(crate) fn lock_version_links(dir: &Path) -> Result<fslock::LockFile> {
    crate::lock_file::LockFile::new(&dir.join(".mise-version-links")).lock()
}

/// Publish version links before dependent installers run. Other installs can
/// still be writing into this directory, so leave pruning and replacement of
/// real directories to the end-of-batch rebuild.
///
/// A dir in `shared_install_dirs` only gets links when it is one of the `named` tool dirs,
/// which the command installs into.
pub(crate) fn publish_dependency_links(
    config: &Config,
    tv: &ToolVersion,
    named: &[PathBuf],
) -> Result<()> {
    let backend = tv.backend()?;
    for dir in install_dirs_for(&backend) {
        let may_link = is_own_installs_dir(backend.ba(), &dir)
            || writable_by_us(&dir) && (is_system_installs_dir(&dir) || any_within(named, &dir));
        if !may_link {
            continue;
        }
        let Some(target) = pin_target(&backend, tv, &dir) else {
            continue;
        };
        let Some(version) = target.file_name().and_then(|v| v.to_str()) else {
            continue;
        };
        let _version_links = lock_version_links(&dir)?;
        // A sibling may own a name before creating its directory. Take its
        // lock before selecting targets, without waiting on an install hook
        // that might itself be waiting on this process.
        let mut locks = IndexMap::new();
        for name in version_link_names(config, &backend, version) {
            if name != GLOBAL_LINK && !locks.contains_key(&name) {
                let lock = install_state::try_lock_install_path(&dir.join(&name))?;
                locks.insert(name, lock);
            }
        }
        // A different installed version may win the same prefix. Publish
        // exactly the target the normal rebuild would select.
        for (name, to) in list_symlinks_for_dir(config, None, None, &backend, &dir) {
            let Some(lock) = locks.get(&name) else {
                continue;
            };
            let path = dir.join(&name);
            if runtime_symlink_target(&path).as_ref() == Some(&to) && !is_text_file_alias(&path) {
                continue;
            }
            // A concrete sibling (e.g. 1.20 alongside 1.20.1) owns this
            // name even while it is creating its directory. It is not a
            // missing runtime link.
            if path.symlink_metadata().is_ok() && !is_runtime_symlink(&path) {
                continue;
            }
            if lock.is_none() {
                jdx_err::bail!("another install is updating {}", path.display());
            }
            write_runtime_link(&to, &path)?;
        }
    }
    install_state::forget_installed_checks();
    Ok(())
}

fn rebuild_symlinks_in_dir(
    config: &Config,
    ts: &Toolset,
    global: Option<&Toolset>,
    backend: &Arc<dyn Backend>,
    installs_dir: &Path,
    global_before: Option<InstallStamp>,
) -> Result<()> {
    if is_own_installs_dir(backend.ba(), installs_dir) {
        crate::install_layout::resolver::heal_links(backend.ba());
    }
    // Keep a concurrent rebuild from writing an older snapshot over links
    // just published for a dependent. Take this after catalog repair.
    let _version_links = lock_version_links(installs_dir)?;
    let concrete_installs = concrete_installs_in_dir(backend, installs_dir);
    let symlinks = list_symlinks_for_dir(config, Some(ts), global, backend, installs_dir);
    let default_alias = Alias::default();
    let aliases = &config
        .all_aliases
        .get(&backend.ba().short)
        .unwrap_or(&default_alias)
        .versions;
    let alias_names = configured_alias_names(aliases, installs_dir);
    #[cfg(unix)]
    if is_system_installs_dir(installs_dir) && crate::system_install::needs_elevation(installs_dir)
    {
        // The root helper only creates, retargets and removes symlinks, so the
        // pruning below is computed here and sent along with the desired links.
        let removable = || -> Result<Vec<PathBuf>> {
            Ok(stale_generated_symlinks(
                backend,
                installs_dir,
                &symlinks,
                &alias_names,
                global_before,
            )?
            .into_iter()
            .chain(missing_symlinks_in_dir(installs_dir)?)
            .unique()
            .collect())
        };
        // The locks are held until the helper is done with the links.
        let removable = lock_removable_links(installs_dir, &[], removable)?;
        let remove = removable
            .links
            .iter()
            .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().to_string()))
            .collect();
        // A real directory in a generated selector slot (`latest`, a version
        // prefix) that is not a concrete install is legacy stale state. Alias
        // names are excluded: an alias may point at a real directory.
        let namespace = generated_symlink_namespace(installs_dir);
        let replace = symlinks
            .iter()
            .filter(|(from, to)| {
                let path = installs_dir.join(from);
                namespace.contains(*from)
                    && !alias_names.contains(*from)
                    && path.is_dir()
                    && !is_runtime_symlink(&path)
                    && path
                        .file_name()
                        .zip(to.file_name())
                        .is_some_and(|(f, t)| f != t)
                    && !concrete_installs.contains(*from)
            })
            .map(|(from, _)| from.clone())
            .collect();
        return crate::system_install::links(
            installs_dir,
            symlinks
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            remove,
            replace,
        );
    }
    for (from, to) in &symlinks {
        let from_name = from.clone();
        let from = installs_dir.join(from);
        if from.exists() {
            if is_runtime_symlink(&from) {
                // Existing runtime symlink: only rewrite if the target changed.
                // A Windows text-file alias is rewritten as a real link.
                if runtime_symlink_target(&from).as_ref() == Some(to) && !is_text_file_alias(&from)
                {
                    continue;
                }
                // `make_dir_link` below replaces it, keeping the old link if the
                // new one cannot be made.
                trace!("Retargeting existing symlink: {}", from.display());
            } else if from
                .file_name()
                .zip(to.file_name())
                .is_some_and(|(f, t)| f != t)
                && !concrete_installs.contains(&from_name)
            {
                // Real (non-symlink) directory at a runtime-symlink slot —
                // legacy stale state from the 2026.4 regression. Replace it.
                trace!("Replacing stale runtime dir: {}", from.display());
                file::remove_all(&from)?;
            } else {
                continue;
            }
        }
        write_runtime_link(to, &from)?;
    }
    prune_stale_generated_symlinks(
        backend,
        installs_dir,
        &symlinks,
        &alias_names,
        global_before,
    )?;
    remove_missing_symlinks_in_dir(installs_dir)?;
    Ok(())
}

fn write_runtime_link(to: &Path, from: &Path) -> Result<()> {
    if let Err(err) = file::make_dir_link(to, from) {
        if cfg!(windows) {
            warn!(
                "could not create {} -> {}: {err:#}. The tool works through mise, but \
                     external programs cannot use this path; run `mise where` for the real \
                     install path.",
                from.display(),
                to.display()
            );
        } else {
            return Err(err);
        }
    }
    Ok(())
}

fn version_link_names(config: &Config, backend: &Arc<dyn Backend>, v: &str) -> Vec<String> {
    let mut names = generated_names_for(v);
    if let Some(aliases) = config.all_aliases.get(&backend.ba().short) {
        let (prefix, _) = split_version_prefix(v);
        for (from, to) in &aliases.versions {
            if !from.contains('/') && v.starts_with(to) {
                names.push(format!("{prefix}{from}"));
            }
        }
    }
    names
}

/// Build symlinks for versions found in a specific install directory.
fn list_symlinks_for_dir(
    config: &Config,
    ts: Option<&Toolset>,
    global: Option<&Toolset>,
    backend: &Arc<dyn Backend>,
    installs_dir: &Path,
) -> IndexMap<String, PathBuf> {
    let mut symlinks = IndexMap::new();
    let rel_path = |x: &String| PathBuf::from(".").join(x.clone());
    for v in installed_versions_in_dir(backend, installs_dir) {
        if is_runtime_selector_label(&v) {
            continue;
        }
        for from in version_link_names(config, backend, &v) {
            symlinks.insert(from, rel_path(&v));
        }
    }
    if let Some(ts) = ts {
        for (b, tv) in ts.list_current_versions() {
            if b.ba() != backend.ba() {
                continue;
            }
            if !matches!(tv.request, ToolRequest::Sub { .. }) {
                continue;
            }
            let Some(from) = tv.runtime_pathname() else {
                continue;
            };
            if let Some(to) = pin_target(backend, &tv, installs_dir) {
                symlinks.insert(from, to);
            }
        }
    }
    // `global` is the version global config selects. A real directory by that
    // name is the user's and stays untouched.
    let global_link = installs_dir.join(GLOBAL_LINK);
    if std::fs::symlink_metadata(&global_link).is_err() || is_runtime_symlink(&global_link) {
        let shared = !is_own_installs_dir(backend.ba(), installs_dir);
        // A shared dir this process can neither write nor elevate for cannot
        // take a new target or a new link: writing would only fail the install.
        let frozen = shared && !can_modify(installs_dir);
        let to = match global {
            _ if frozen => runtime_symlink_target(&global_link),
            Some(global) => {
                let selected = global
                    .list_current_versions()
                    .into_iter()
                    .filter(|(b, _)| b.ba() == backend.ba())
                    .map(|(_, tv)| tv)
                    .collect_vec();
                let requested = global.list_versions_by_plugin().iter().any(|(b, tvl)| {
                    b.ba() == backend.ba() && tvl.os_supported_requests().next().is_some()
                });
                // A request that did not resolve, such as a channel looked up offline, does
                // not say that the link is wrong.
                let unresolved = global.list_versions_by_plugin().iter().any(|(b, tvl)| {
                    b.ba() == backend.ba() && tvl.versions.len() < tvl.requests.len()
                });
                selected
                    .iter()
                    .find_map(|tv| {
                        pin_target(backend, tv, installs_dir)
                            .or_else(|| shared.then(|| pin_in_dir(backend, tv, installs_dir))?)
                    })
                    // The system config can select a version that resolves to an
                    // install outside this shared dir, or fail to resolve at all;
                    // the administrator's link stays then. A tool it no longer
                    // selects loses the link, unless this user cannot write the
                    // dir: only someone who can may take it away.
                    .or_else(|| {
                        (unresolved || shared && (requested || !writable_by_us(installs_dir)))
                            .then(|| runtime_symlink_target(&global_link))
                            .flatten()
                    })
            }
            // Global config was skipped or could not be read: keep the link as it is.
            None => runtime_symlink_target(&global_link),
        };
        if let Some(to) = to {
            symlinks.insert(GLOBAL_LINK.to_string(), to);
        }
    }
    symlinks = symlinks
        .into_iter()
        .sorted_by_cached_key(|(k, _)| (version_sort_key(k), k.to_string()))
        .collect();
    symlinks
}

/// The link name for the version global config selects.
const GLOBAL_LINK: &str = "global";

/// Whether this process can modify `dir`: it can write there, or it may
/// elevate (`system_packages.sudo`) to do so. The privileged helper only
/// serves the system installs dir, so other shared dirs never count.
fn can_modify(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        writable_by_us(dir) || (Settings::get().system_packages.sudo && is_system_installs_dir(dir))
    }
    #[cfg(not(unix))]
    {
        writable_by_us(dir)
    }
}

/// Whether this process can modify `dir` without elevating.
fn writable_by_us(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        !crate::system_install::needs_elevation(dir)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        true
    }
}

/// The `./name` link target for `tv`'s copy inside a shared `installs_dir`,
/// even when `tv.install_path()` prefers a copy in the user's own dir.
fn pin_in_dir(
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    installs_dir: &Path,
) -> Option<PathBuf> {
    let install_path = tv.install_path();
    // An identity-layout install is one build among possibly several sharing a
    // version name, so a name here cannot say this dir holds the same build.
    if crate::install_layout::resolver::dir_name_of(&install_path).is_some() {
        return None;
    }
    // A legacy graph install keeps a suffix `tv_pathname` omits, but the
    // retained path names it, so try that basename first. A `path:` request names an arbitrary directory, whose basename says
    // nothing about this dir's installs.
    let retained = (!matches!(tv.request, ToolRequest::Path { .. }))
        .then(|| {
            install_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        })
        .flatten();
    retained
        .into_iter()
        .chain([tv.tv_pathname()])
        .find(|name| {
            installs_dir.join(name).is_dir() && !is_install_incomplete(backend, installs_dir, name)
        })
        .map(|name| PathBuf::from(".").join(name))
}

/// The `./name` link target naming `tv`'s install inside `installs_dir`, or
/// `None` when that install is not there or never finished.
fn pin_target(
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    installs_dir: &Path,
) -> Option<PathBuf> {
    let install_path = tv.install_path();
    // An identity-layout install is a hashed directory in the installs root;
    // the pin points at the version link beside it, which names the same
    // installation, never at the hash.
    if crate::install_layout::resolver::dir_name_of(&install_path).is_some() {
        let name = tv.tv_pathname();
        return (installs_dir == tv.ba().installs_path()
            && install_path.exists()
            && installs_dir.join(&name).exists()
            && !is_install_incomplete(backend, installs_dir, &name))
        .then(|| PathBuf::from(".").join(name));
    }
    if install_path.parent() != Some(installs_dir) || !install_path.exists() {
        return None;
    }
    let name = install_path.file_name()?;
    if is_install_incomplete(backend, installs_dir, &name.to_string_lossy()) {
        return None;
    }
    Some(PathBuf::from(".").join(name))
}

/// List real (non-symlink) installed versions in a specific directory.
fn installed_versions_in_dir(backend: &Arc<dyn Backend>, installs_dir: &Path) -> Vec<String> {
    let mut versions: Vec<String> = real_installs_in_dir(installs_dir)
        .into_iter()
        .filter(|v| !is_install_incomplete(backend, installs_dir, v))
        .filter(|v| {
            !VERSION_REGEX.is_match(v)
                && !release_dates::is_marked_prerelease(&installs_dir.join(v))
                && !backend.is_backend_prerelease(v)
        })
        .sorted_by_cached_key(|v| (version_sort_key(v), v.to_string()))
        .collect();
    // The last version wins each link name.
    if backend.orders_installed_by_release_date() {
        release_dates::sort_in_dir(installs_dir, &mut versions);
    }
    versions
}

/// Whether version dir `v` belongs to an install that never finished. The
/// marker is keyed by the tool's name, not by the install dir's basename, which
/// install state can map to a differently named directory.
///
/// An identity-layout version is a link, and its marker is keyed by the
/// installation the link names.
fn is_install_incomplete(backend: &Arc<dyn Backend>, installs_dir: &Path, v: &str) -> bool {
    let key = crate::install_layout::resolver::link_target(&installs_dir.join(v))
        .and_then(|install| install.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| v.to_string());
    install_state::is_incomplete(backend.ba(), &key)
}

/// Real install directories a rebuild must never replace with a selector
/// link. An interrupted install is not eligible for links, but its directory
/// still holds whatever the installer got to: a `1.1` that never finished must
/// not be wiped and turned into a link to a complete `1.1.0`. The marker alone
/// is enough: a directory mise was installing into is protected whatever its
/// name, even one in a selector slot like `latest`.
fn concrete_installs_in_dir(backend: &Arc<dyn Backend>, installs_dir: &Path) -> HashSet<String> {
    installed_versions_in_dir(backend, installs_dir)
        .into_iter()
        .filter(|v| is_concrete_install(v))
        .chain(real_installs_in_dir(installs_dir).into_iter().filter(|v| {
            // A pre-release the source marked takes no link, and may be named
            // like one.
            is_install_incomplete(backend, installs_dir, v)
                || release_dates::is_marked_prerelease(&installs_dir.join(v))
        }))
        .collect()
}

/// Every real (non-symlink) install directory, including the ones no longer
/// eligible for a runtime symlink. [`installed_versions_in_dir`] is the
/// eligible subset.
fn real_installs_in_dir(installs_dir: &Path) -> Vec<String> {
    if !installs_dir.is_dir() {
        return vec![];
    }
    file::dir_subdirs(installs_dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|v| !v.starts_with('.'))
        .filter(|v| !is_runtime_symlink(&installs_dir.join(v)))
        .collect()
}

/// The link names [`list_symlinks_for_dir`] derives from one install: the
/// dotted version prefixes (`1`, `1.3`) and `{prefix}latest`.
fn generated_names_for(v: &str) -> Vec<String> {
    let (prefix, version) = split_version_prefix(v);
    let Some(versions) = Versioning::new(&version) else {
        return vec![];
    };
    let mut names = vec![];
    let mut partial: Vec<String> = vec![];
    while versions.nth(partial.len()).is_some() && versions.nth(partial.len() + 1).is_some() {
        partial.push(versions.nth(partial.len()).unwrap().to_string());
        names.push(format!("{}{}", prefix, partial.join(".")));
    }
    names.push(format!("{prefix}latest"));
    names
}

/// Every name mise generates for the real installs in this directory.
///
/// Derived from all real installs, not just the eligible ones: a link is only
/// stale *because* its version stopped being eligible, so the version that
/// explains the name is by definition missing from the eligible set.
fn generated_symlink_namespace(installs_dir: &Path) -> HashSet<String> {
    real_installs_in_dir(installs_dir)
        .into_iter()
        .filter(|v| !is_runtime_selector_label(v))
        .flat_map(|v| generated_names_for(&v))
        .collect()
}

/// Link names configured aliases occupy, with and without each install's
/// version prefix (`lts` and `temurin-lts`). An alias may be named like a
/// version prefix, so these are excluded from pruning by name.
fn configured_alias_names(
    aliases: &IndexMap<String, String>,
    installs_dir: &Path,
) -> HashSet<String> {
    let prefixes = real_installs_in_dir(installs_dir)
        .into_iter()
        .map(|v| split_version_prefix(&v).0)
        .collect::<HashSet<_>>();
    aliases
        .keys()
        .flat_map(|from| {
            prefixes
                .iter()
                .map(move |prefix| format!("{prefix}{from}"))
                .chain(std::iter::once(from.clone()))
        })
        .collect()
}

/// Remove runtime symlinks mise generated that the current install state no
/// longer supports.
///
/// The rebuild loop is additive — it writes the links it wants, and
/// [`remove_missing_symlinks_in_dir`] only clears pointers whose target is
/// gone. A generated name whose target still exists on disk therefore survives
/// after it stops being eligible: interrupt an install and the `incomplete`
/// marker drops that version from the symlink set while `latest` and `1` keep
/// pointing into the half-installed directory.
///
/// A link is removed only when all of these hold:
/// - its name is one mise generates for a real install here,
/// - this rebuild did not ask for that name, and
/// - its target is not an install that is currently eligible for links.
///
/// A generated name holding a relative `./` link is mise's to manage, whoever
/// wrote it. There is no ownership marker, and none is implied: the rebuild
/// loop above already removes and repoints any such link whose target no longer
/// matches, without asking who put it there. What survives a prune is therefore
/// what survives a rewrite — a name mise does not generate (a configured alias,
/// `next`, any hand-picked label) or a link that is not in `./` form.
///
/// The one other writer of links here, a `Sub` request, is named
/// `sub-{sub}-{orig_version}` and so never occupies a generated name, which
/// keeps another directory's pin out of reach of a rebuild that does not know
/// about it.
///
/// Links to a version another mise is installing stay: it is ineligible only until
/// that install finishes.
fn prune_stale_generated_symlinks(
    backend: &Arc<dyn Backend>,
    installs_dir: &Path,
    desired: &IndexMap<String, PathBuf>,
    alias_names: &HashSet<String>,
    global_before: Option<InstallStamp>,
) -> Result<()> {
    let stale = lock_removable_links(installs_dir, &[], || {
        stale_generated_symlinks(backend, installs_dir, desired, alias_names, global_before)
    })?;
    for path in &stale.links {
        trace!("Removing stale runtime symlink: {}", path.display());
        file::remove_dir_link(path)?;
    }
    Ok(())
}

/// Tells one install of a version from a later one at the same path.
#[derive(Clone, Copy, Debug, PartialEq)]
struct InstallStamp {
    /// Unlike the other times, it cannot be set, so an unpacked archive does not repeat it.
    #[cfg(unix)]
    changed: (u64, i64, i64),
    #[cfg(not(unix))]
    changed: (Option<std::time::SystemTime>, Option<std::time::SystemTime>),
}

impl InstallStamp {
    fn of(dir: &Path) -> Option<Self> {
        let metadata = dir.metadata().ok().filter(|m| m.is_dir())?;
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            (metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
        };
        #[cfg(not(unix))]
        let changed = (metadata.created().ok(), metadata.modified().ok());
        Some(Self { changed })
    }
}

/// The install the `global` link names, if it is there and complete.
fn global_install(backend: &Arc<dyn Backend>, installs_dir: &Path) -> Option<InstallStamp> {
    let target = runtime_symlink_target(&installs_dir.join(GLOBAL_LINK))?;
    let v = target.file_name()?.to_string_lossy().to_string();
    InstallStamp::of(&installs_dir.join(&v))
        .filter(|_| !is_install_incomplete(backend, installs_dir, &v))
}

/// Generated symlinks that point at a version no longer eligible for them.
///
/// `global_before` is [`global_install`] from before the global config was resolved. If the
/// version was installed since, `desired` can lack `global` only because of that.
fn stale_generated_symlinks(
    backend: &Arc<dyn Backend>,
    installs_dir: &Path,
    desired: &IndexMap<String, PathBuf>,
    alias_names: &HashSet<String>,
    global_before: Option<InstallStamp>,
) -> Result<Vec<PathBuf>> {
    let mut stale = vec![];
    let global_link = installs_dir.join(GLOBAL_LINK);
    if !desired.contains_key(GLOBAL_LINK)
        && is_runtime_symlink(&global_link)
        && global_install(backend, installs_dir).is_none_or(|now| global_before == Some(now))
    {
        stale.push(global_link);
    }
    let namespace = generated_symlink_namespace(installs_dir);
    if namespace.is_empty() {
        return Ok(stale);
    }
    let eligible = installed_versions_in_dir(backend, installs_dir)
        .into_iter()
        .collect::<HashSet<_>>();
    for path in file::ls(installs_dir)? {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if desired.contains_key(&name) || alias_names.contains(&name) || !namespace.contains(&name)
        {
            continue;
        }
        if let Some(target) = runtime_symlink_target(&path)
            && let Some(target) = target.file_name().map(|t| t.to_string_lossy().to_string())
            && !eligible.contains(&target)
        {
            stale.push(path);
        }
    }
    Ok(stale)
}

fn is_concrete_install(v: &str) -> bool {
    let (_, version) = split_version_prefix(v);
    version.chars().any(|c| c.is_ascii_digit()) && Versioning::new(version).is_some()
}

fn is_runtime_selector_label(v: &str) -> bool {
    // A real `latest` directory is stale selector state. It must not suppress
    // rebuilding `latest` as a link to the concrete installed version. Numeric
    // prefixes remain eligible because they can be explicit user installs.
    v == "latest"
}

pub fn remove_missing_symlinks(backend: Arc<dyn Backend>) -> Result<()> {
    remove_missing_symlinks_in_dir(backend.ba().installs_path())?;
    Ok(())
}

/// Removes the runtime symlinks in `installs_dir` whose installation is gone. Keeps the
/// links to one that another mise is installing: it is missing only until that install
/// finishes. Returns whether none were kept.
pub(crate) fn remove_missing_symlinks_in_dir(installs_dir: &Path) -> Result<bool> {
    remove_missing_symlinks_in_dir_holding(installs_dir, &[])
}

/// [`remove_missing_symlinks_in_dir`] for a caller that holds the install locks of the
/// `held` paths, which cannot be taken a second time.
pub(crate) fn remove_missing_symlinks_in_dir_holding(
    installs_dir: &Path,
    held: &[&Path],
) -> Result<bool> {
    if !installs_dir.exists() {
        return Ok(true);
    }
    let removable =
        lock_removable_links(installs_dir, held, || missing_symlinks_in_dir(installs_dir))?;
    for path in &removable.links {
        trace!("Removing missing symlink: {}", path.display());
        file::remove_dir_link(path)?;
    }
    // remove install dir if empty (ignore metadata)
    file::remove_dir_ignore(installs_dir, vec![".mise.backend.json", ".mise.backend"])?;
    Ok(!removable.kept_any)
}

/// What [`lock_removable_links`] found.
struct RemovableLinks {
    links: Vec<PathBuf>,
    /// Whether links were left out because their version is in use. Whether they still lead
    /// nowhere does not say so: an unfinished install has its directory already.
    kept_any: bool,
    /// The locks that keep the versions the links name as they are.
    _target_locks: Vec<fslock::LockFile>,
}

/// The links `find` returns, less those to a version that another mise is installing or
/// removing, with the locks that keep it that way. `held` are the install paths whose
/// locks the caller has, which cannot be taken a second time.
fn lock_removable_links(
    installs_dir: &Path,
    held: &[&Path],
    find: impl Fn() -> Result<Vec<PathBuf>>,
) -> Result<RemovableLinks> {
    let mut locks = vec![];
    let mut kept_any = false;
    // Several links name one version, and its lock can be taken only once.
    let mut free: HashMap<PathBuf, bool> = HashMap::new();
    let installations = OnceCell::new();
    let mut links = find()?;
    links.retain(|link| {
        let unused = link_target_lock_paths(installs_dir, link, &installations)
            .into_iter()
            .filter(|path| !held.contains(&path.as_path()))
            .all(|path| {
                *free.entry(path).or_insert_with_key(|path| {
                    match install_state::try_lock_install_path(path) {
                        Ok(lock) => {
                            let taken = lock.is_some();
                            locks.extend(lock);
                            taken
                        }
                        Err(err) => {
                            debug!("could not lock {}: {err:#}", path.display());
                            false
                        }
                    }
                })
            });
        if !unused {
            kept_any = true;
            trace!("Keeping symlink in use: {}", link.display());
        }
        unused
    });
    if !links.is_empty() {
        // An install may have finished before its lock was taken here.
        let still = find()?.into_iter().collect::<HashSet<_>>();
        links.retain(|link| still.contains(link));
    }
    Ok(RemovableLinks {
        links,
        kept_any,
        _target_locks: locks,
    })
}

/// The install paths that an install of what `link` names locks. `installations` keeps
/// [`resolver::installations_by_name`](crate::install_layout::resolver::installations_by_name)
/// once a link needed it.
fn link_target_lock_paths(
    installs_dir: &Path,
    link: &Path,
    installations: &OnceCell<HashMap<String, Vec<PathBuf>>>,
) -> Vec<PathBuf> {
    use crate::install_layout::resolver;

    // The version slot: what an alias (`1.0`, `latest`) names, or the link itself when
    // it is the slot of an identity-layout installation.
    let slot = runtime_symlink_target(link)
        .map_or_else(|| link.to_path_buf(), |target| installs_dir.join(target));
    // An install in that layout locks its installation, not the version slot, and a
    // reinstall takes the slot away until it is done.
    let installed_at = if resolver::is_compat_link_shape(&slot) {
        resolver::linked_path(&slot).into_iter().collect()
    } else if slot.symlink_metadata().is_err()
        && installs_dir.parent().is_some_and(resolver::is_primary_root)
    {
        slot.file_name()
            .and_then(|name| {
                installations
                    .get_or_init(resolver::installations_by_name)
                    .get(&*name.to_string_lossy())
                    .cloned()
            })
            .unwrap_or_default()
    } else {
        vec![]
    };
    std::iter::once(slot).chain(installed_at).collect()
}

/// Runtime symlinks whose target no longer exists.
pub(crate) fn missing_symlinks_in_dir(installs_dir: &Path) -> Result<Vec<PathBuf>> {
    if !installs_dir.exists() {
        return Ok(vec![]);
    }
    let mut missing = vec![];
    for entry in std::fs::read_dir(installs_dir)? {
        let path = entry?.path();
        if is_missing_symlink(installs_dir, &path) {
            missing.push(path);
        }
    }
    Ok(missing)
}

/// Whether `path`, an entry of `installs_dir`, is a runtime symlink whose target no
/// longer exists.
fn is_missing_symlink(installs_dir: &Path, path: &Path) -> bool {
    use crate::install_layout::resolver;

    // A version link into the identity layout whose installation is gone.
    let names_no_installation = |slot: &Path| {
        resolver::is_compat_link_shape(slot)
            && resolver::link_target(slot).is_none()
            && !resolver::link_target_hidden(slot)
    };
    // On Windows runtime symlinks are regular files containing the relative
    // target, so `path.exists()` cannot detect a dangling pointer — resolve
    // the stored target and check that instead. On unix this is equivalent
    // to following the symlink. (#5260)
    if let Some(target) = runtime_symlink_target(path) {
        let slot = installs_dir.join(target);
        // A target this user may not look at is not known to be missing. One that
        // is such a version link itself goes in the same pass, and an alias left
        // for the next one would dangle until then.
        return matches!(slot.try_exists(), Ok(false)) || names_no_installation(&slot);
    }
    names_no_installation(path)
}

pub fn is_runtime_symlink(path: &Path) -> bool {
    runtime_symlink_target(path).is_some()
}

/// [`is_runtime_symlink`] for a directory entry whose own file type already
/// says it is a link (a symlink or, on Windows, a junction), so its target is
/// read once without looking at the path first.
pub fn is_runtime_link_entry(path: &Path) -> bool {
    std::fs::read_link(path)
        .ok()
        .and_then(|link| runtime_target_of(path, link))
        .is_some()
}

/// Returns the (relative) target a runtime symlink points to, or None if
/// `path` is not a runtime symlink.
fn runtime_symlink_target(path: &Path) -> Option<PathBuf> {
    let link = file::resolve_symlink(path).ok().flatten()?;
    runtime_target_of(path, link)
}

/// The runtime link `path`, read as `link`, written as `./name`; None when
/// `link` leads somewhere other than a sibling of `path`.
fn runtime_target_of(path: &Path, link: PathBuf) -> Option<PathBuf> {
    if link.starts_with("./") {
        return Some(link);
    }
    // A Windows junction records an absolute target; one that points at a
    // sibling directory is the same runtime link written as `./name`.
    if !cfg!(windows) {
        return None;
    }
    let (parent, name) = (link.parent()?, link.file_name()?);
    let dir = path.parent()?;
    // mise writes a junction's target with the spelling of the directory the
    // junction is in, so an identical spelling settles nearly every one without
    // opening anything. Any other spelling, even one differing only in case,
    // which a case-sensitive directory keeps apart, is settled by
    // canonicalizing both directories.
    let same = same_spelling(parent, dir)
        || std::fs::canonicalize(parent)
            .ok()
            .zip(std::fs::canonicalize(dir).ok())
            .is_some_and(|(a, b)| a == b);
    same.then(|| Path::new(".").join(name))
}

/// Whether two Windows paths are spelled the same, letter case included,
/// apart from separators, a trailing separator and the `\\?\` prefix that
/// reading a junction adds.
fn same_spelling(a: &Path, b: &Path) -> bool {
    let spelling = |p: &Path| {
        let text = p.to_string_lossy().replace('/', "\\");
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        text.trim_end_matches('\\').to_string()
    };
    spelling(a) == spelling(b)
}

/// A pre-junction Windows alias: a regular file holding the target path.
fn is_text_file_alias(path: &Path) -> bool {
    cfg!(windows) && path.is_file() && !path.is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::make_symlink_or_file;
    use std::fs;

    fn npm_test_backend() -> Arc<dyn Backend> {
        Arc::new(crate::backend::npm::test_backend("happy", None, None))
    }

    #[test]
    fn same_spelling_ignores_only_prefix_and_separators() {
        let dir = Path::new(r"C:\Users\me\AppData\Local\mise\installs\node");
        for same in [
            r"\\?\C:\Users\me\AppData\Local\mise\installs\node",
            r"C:\Users\me\AppData\Local\mise\installs\node\",
            "C:/Users/me/AppData/Local/mise/installs/node",
        ] {
            assert!(same_spelling(Path::new(same), dir), "{same}");
        }
        // Left to canonicalize: a case-sensitive directory keeps these apart.
        for other in [
            r"C:\Users\me\AppData\Local\mise\installs\Node",
            r"C:\Users\me\AppData\Local\mise\installs\node2",
            r"\\?\UNC\server\share\installs\node",
        ] {
            assert!(!same_spelling(Path::new(other), dir), "{other}");
        }
    }

    /// A backend whose name no other test shares. The incomplete marker lives
    /// in the cache dir every test process shares, keyed by the tool's name, so
    /// a fixed name would leak one test's marker into another.
    fn unique_backend(temp_dir: &tempfile::TempDir) -> Arc<dyn Backend> {
        let suffix = temp_dir.path().file_name().unwrap().to_string_lossy();
        Arc::new(crate::backend::npm::test_backend(
            &format!("happy{suffix}"),
            None,
            None,
        ))
    }

    /// Removes the marker [`interrupted_install`] wrote when the test ends.
    struct InterruptedInstall(Arc<crate::args::BackendArg>, String);

    impl Drop for InterruptedInstall {
        fn drop(&mut self) {
            let _ = install_state::clear_incomplete_marker(&self.0, &self.1);
        }
    }

    /// Leaves version `v` of `backend` the way an interrupted install does:
    /// the incomplete marker is still in place.
    fn interrupted_install(backend: &Arc<dyn Backend>, v: &str) -> Result<InterruptedInstall> {
        install_state::mark_incomplete(backend.ba(), v, &backend.ba().installs_path().join(v))?;
        Ok(InterruptedInstall(backend.ba().clone(), v.to_string()))
    }

    #[test]
    fn any_within_ignores_how_a_root_is_spelled() {
        let paths = [PathBuf::from("/opt/mise/installs/rust")];
        assert!(any_within(
            &paths,
            Path::new("/opt/other/../mise/installs/rust")
        ));
        assert!(!any_within(&paths, Path::new("/opt/mise/installs/ruby")));
    }

    #[cfg(unix)]
    #[test]
    fn any_within_follows_a_root_that_is_a_symlink() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (real, link) = (temp.path().join("real"), temp.path().join("link"));
        std::fs::create_dir_all(real.join("rust"))?;
        std::os::unix::fs::symlink(&real, &link)?;
        for (root, other) in [(&real, &link), (&link, &real)] {
            // The version is gone, as after an uninstall.
            let paths = [root.join("rust").join("1.0.0")];
            assert!(any_within(&paths, &other.join("rust")));
            assert!(!any_within(&paths, &other.join("ruby")));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_symlinks_in_dir_keeps_links_to_installations_it_may_not_see() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let tool_dir = root.path().join("tool");
        let home = root.path().join("home");
        fs::create_dir_all(&tool_dir)?;
        fs::create_dir_all(home.join("install"))?;
        make_symlink_or_file(&home.join("install"), &root.path().join("tool-abcdefgh"))?;
        let slot = tool_dir.join("1.0.0");
        make_symlink_or_file(Path::new("../tool-abcdefgh"), &slot)?;

        fs::set_permissions(&home, fs::Permissions::from_mode(0o000))?;
        // Root can look anyway.
        let hidden = home.join("install").try_exists().is_err();
        let missing = missing_symlinks_in_dir(&tool_dir);
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755))?;
        if hidden {
            assert_eq!(missing?, Vec::<PathBuf>::new());
        }

        fs::remove_dir(home.join("install"))?;
        assert_eq!(missing_symlinks_in_dir(&tool_dir)?, vec![slot]);
        Ok(())
    }

    #[test]
    fn run_all_rebuilds_attempts_every_item() {
        let mut attempted = vec![];
        let err = run_all_rebuilds([1, 2, 3], |item| {
            attempted.push(item);
            if item == 1 || item == 3 {
                jdx_err::bail!("repair {item} failed");
            }
            Ok(())
        })
        .unwrap_err();

        assert_eq!(attempted, [1, 2, 3]);
        let message = format!("{err:#}");
        assert!(message.contains("repair 1 failed"));
        assert!(message.contains("repair 3 failed"));
    }

    // https://github.com/jdx/mise/discussions/5260 — on Windows runtime
    // symlinks are regular files containing the target, so dangling pointers
    // were never detected as missing.
    #[test]
    fn remove_missing_symlinks_in_dir_removes_dangling_pointers() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dangling-links-test");
        fs::create_dir_all(installs_dir.join("1.0.0"))?;
        // valid pointer -> concrete install
        make_symlink_or_file(Path::new("./1.0.0"), &installs_dir.join("1"))?;
        // dangling pointer -> version that no longer exists
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("2"))?;

        remove_missing_symlinks_in_dir(&installs_dir)?;

        // a dangling unix symlink still has metadata even though `exists()` is
        // false, so this asserts actual removal on both platforms
        assert!(fs::symlink_metadata(installs_dir.join("2")).is_err());
        // concrete install and valid pointer retained
        assert!(installs_dir.join("1.0.0").is_dir());
        assert!(is_runtime_symlink(&installs_dir.join("1")));
        Ok(())
    }

    #[test]
    fn remove_missing_symlinks_in_dir_keeps_links_to_a_version_being_installed() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let tool = format!("sibling-links-test-{}", std::process::id());
        let installs_dir = temp_dir.path().join("installs").join(&tool);
        fs::create_dir_all(&installs_dir)?;
        make_symlink_or_file(Path::new("./1.0.0"), &installs_dir.join("1"))?;
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("2"))?;
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("latest"))?;
        let links = || {
            ["1", "2", "latest"]
                .into_iter()
                .filter(|name| fs::symlink_metadata(installs_dir.join(name)).is_ok())
                .collect_vec()
        };

        // Another mise is reinstalling 2.0.0.
        let ba = crate::args::BackendArg::from(tool.as_str());
        let installing = install_state::lock_tool_version(&ba, "2.0.0")?;
        remove_missing_symlinks_in_dir(&installs_dir)?;
        assert_eq!(links(), ["2", "latest"]);

        // This process holds that lock itself, having removed 2.0.0.
        remove_missing_symlinks_in_dir_holding(&installs_dir, &[&installs_dir.join("2.0.0")])?;
        assert!(!installs_dir.exists());
        drop(installing);

        // The install failed, so nothing is coming back.
        fs::create_dir_all(&installs_dir)?;
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("2"))?;
        remove_missing_symlinks_in_dir(&installs_dir)?;
        assert!(!installs_dir.exists());
        Ok(())
    }

    /// A reinstall in the identity layout forgets the receipt first, so its version link
    /// and the aliases that go through it look missing until it is done.
    #[test]
    fn remove_missing_symlinks_in_dir_keeps_links_to_an_installation_being_installed() -> Result<()>
    {
        use crate::install_layout::resolver;

        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir
            .path()
            .join("installs")
            .join("installation-links-test");
        fs::create_dir_all(&installs_dir)?;
        let installation =
            dirs::INSTALL_STORE.join(format!("links-{}-abcdefgh", std::process::id()));
        file::make_dir_link(&installation, &installs_dir.join("1.0.0"))?;
        make_symlink_or_file(Path::new("./1.0.0"), &installs_dir.join("latest"))?;

        let installing = resolver::try_lock_install(&installation)?.expect("nothing else holds it");
        remove_missing_symlinks_in_dir(&installs_dir)?;
        assert!(fs::symlink_metadata(installs_dir.join("1.0.0")).is_ok());
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_ok());
        drop(installing);

        remove_missing_symlinks_in_dir(&installs_dir)?;
        assert!(!installs_dir.exists());
        Ok(())
    }

    /// A removal that failed partway leaves the directory without a receipt. The alias
    /// still resolves through the version link then, but not once that link is removed.
    #[test]
    fn remove_missing_symlinks_in_dir_removes_aliases_along_with_their_version_link() -> Result<()>
    {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("half-removed-test");
        fs::create_dir_all(&installs_dir)?;
        let installation =
            dirs::INSTALL_STORE.join(format!("half-{}-abcdefgh", std::process::id()));
        fs::create_dir_all(&installation)?;
        file::make_dir_link(&installation, &installs_dir.join("1.0.0"))?;
        make_symlink_or_file(Path::new("./1.0.0"), &installs_dir.join("1.0"))?;

        remove_missing_symlinks_in_dir(&installs_dir)?;
        fs::remove_dir_all(&installation)?;
        assert!(!installs_dir.exists());
        Ok(())
    }

    /// A reinstall in the identity layout takes the version link away until it is done, so
    /// the aliases name a slot that says nothing about the installation being installed.
    #[test]
    fn remove_missing_symlinks_in_dir_keeps_aliases_of_a_version_link_that_is_gone() -> Result<()> {
        use crate::install_layout::{catalog::Catalog, identity::InstallIdentity, resolver};

        let version = format!("1.0.{}", std::process::id());
        let catalog = Catalog::new(dirs::INSTALLS.to_path_buf());
        let record = catalog.allocate(&InstallIdentity {
            backend: "aqua:test/alias-links".into(),
            version: version.clone(),
            platform: "linux-x64".into(),
            ..Default::default()
        })?;
        let installs_dir = dirs::INSTALLS.join(format!("alias-links-test-{}", std::process::id()));
        fs::create_dir_all(&installs_dir)?;
        let target = PathBuf::from(".").join(&version);
        make_symlink_or_file(&target, &installs_dir.join("1.0"))?;
        make_symlink_or_file(&target, &installs_dir.join("latest"))?;

        let installing = resolver::try_lock_install(&catalog.install_dir(&record))?
            .expect("nothing else holds it");
        assert!(!remove_missing_symlinks_in_dir(&installs_dir)?);
        assert!(fs::symlink_metadata(installs_dir.join("1.0")).is_ok());
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_ok());
        drop(installing);

        assert!(remove_missing_symlinks_in_dir(&installs_dir)?);
        assert!(!installs_dir.exists());
        Ok(())
    }

    /// An install that has its directory can still fail, so a link left alone for it counts
    /// as kept although it no longer dangles.
    #[test]
    fn lock_removable_links_reports_a_link_kept_for_an_install_that_has_its_directory() -> Result<()>
    {
        let temp_dir = tempfile::tempdir()?;
        let backend = unique_backend(&temp_dir);
        let installs_dir = backend.ba().installs_path().to_path_buf();
        fs::create_dir_all(&installs_dir)?;
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("2"))?;
        let sweep = || {
            lock_removable_links(&installs_dir, &[], || {
                let missing = missing_symlinks_in_dir(&installs_dir);
                fs::create_dir_all(installs_dir.join("2.0.0"))?;
                missing
            })
        };

        let _installing = install_state::lock_tool_version(backend.ba(), "2.0.0")?;
        let removable = sweep()?;
        assert!(removable.links.is_empty());
        assert!(removable.kept_any);
        assert!(missing_symlinks_in_dir(&installs_dir)?.is_empty());
        fs::remove_dir_all(&installs_dir)?;
        Ok(())
    }

    /// While 2.0.0 is reinstalled its directory may be there again but incomplete, so
    /// nothing asks for links to it, `global` included.
    #[test]
    fn prune_stale_generated_symlinks_keeps_links_to_a_version_being_installed() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let backend = unique_backend(&temp_dir);
        let installs_dir = backend.ba().installs_path().to_path_buf();
        fs::create_dir_all(installs_dir.join("2.0.0"))?;
        let names = ["2", "2.0", "global", "latest"];
        for name in names {
            make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join(name))?;
        }
        let links = || {
            names
                .into_iter()
                .filter(|name| fs::symlink_metadata(installs_dir.join(name)).is_ok())
                .collect_vec()
        };
        let prune = || {
            prune_stale_generated_symlinks(
                &backend,
                &installs_dir,
                &IndexMap::new(),
                &HashSet::new(),
                global_install(&backend, &installs_dir),
            )
        };

        let interrupted = interrupted_install(&backend, "2.0.0")?;
        let installing = install_state::lock_tool_version(backend.ba(), "2.0.0")?;
        prune()?;
        assert_eq!(links(), names);

        // The install failed.
        drop(installing);
        prune()?;
        assert!(links().is_empty());
        drop(interrupted);
        fs::remove_dir_all(&installs_dir)?;
        Ok(())
    }

    /// `global` is not one of the wanted links, but only because 2.0.0 was being installed
    /// when they were worked out. That install finished before the lock was taken.
    #[test]
    fn stale_generated_symlinks_keeps_global_to_a_version_installed_since() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let backend = unique_backend(&temp_dir);
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let install = installs_dir.join("2.0.0");
        fs::create_dir_all(&install)?;
        let global = installs_dir.join(GLOBAL_LINK);
        make_symlink_or_file(Path::new("./2.0.0"), &global)?;
        let stale = |before| {
            stale_generated_symlinks(
                &backend,
                &installs_dir,
                &IndexMap::new(),
                &HashSet::new(),
                before,
            )
        };

        assert!(stale(None)?.is_empty());
        let before = global_install(&backend, &installs_dir);
        assert!(before.is_some());
        // It was installed all along, so `global` is just no longer wanted.
        assert_eq!(stale(before)?, std::slice::from_ref(&global));

        // It was ready before, and reinstalled since.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::remove_dir(&install)?;
        fs::create_dir(&install)?;
        assert!(stale(before)?.is_empty());

        // It is gone.
        fs::remove_dir(&install)?;
        assert_eq!(stale(before)?, [global]);
        Ok(())
    }

    #[test]
    fn installed_versions_in_dir_skips_backend_prereleases() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("npm-happy");
        fs::create_dir_all(installs_dir.join("1.2.4"))?;
        fs::create_dir_all(installs_dir.join("1.3.1-3"))?;
        let backend = npm_test_backend();

        assert_eq!(
            installed_versions_in_dir(&backend, &installs_dir),
            ["1.2.4"]
        );
        Ok(())
    }

    #[test]
    fn remove_missing_symlinks_in_dir_removes_dir_when_only_dangling_pointers_remain() -> Result<()>
    {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir
            .path()
            .join("installs")
            .join("only-dangling-links-test");
        fs::create_dir_all(&installs_dir)?;
        fs::write(installs_dir.join(".mise.backend.json"), "{}")?;
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("2"))?;
        make_symlink_or_file(Path::new("./2.0.0"), &installs_dir.join("latest"))?;

        remove_missing_symlinks_in_dir(&installs_dir)?;

        // all pointers were dangling -> whole dir removed (metadata ignored)
        assert!(!installs_dir.exists());
        Ok(())
    }

    /// `latest`/`2` keep pointing into a half-installed directory: the
    /// `incomplete` marker drops 2.1.0 from the symlink set, but the directory
    /// is still there so the links are not dangling.
    #[test]
    fn prune_stale_generated_symlinks_removes_links_into_ineligible_installs() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        let _interrupted = interrupted_install(&backend, "2.1.0")?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("2"))?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("2.1"))?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("latest"))?;

        prune_stale_generated_symlinks(
            &backend,
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            global_install(&backend, &installs_dir),
        )?;

        assert!(fs::symlink_metadata(installs_dir.join("2")).is_err());
        assert!(fs::symlink_metadata(installs_dir.join("2.1")).is_err());
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_err());
        // the install itself is never touched
        assert!(installs_dir.join("2.1.0").is_dir());
        Ok(())
    }

    /// An interrupted `1.1` sits in the slot a complete `1.1.0` generates a
    /// `1.1` link for; it is no longer eligible, but it must stay protected.
    #[test]
    fn concrete_installs_in_dir_protects_interrupted_installs() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("1.1.0"))?;
        fs::create_dir_all(installs_dir.join("1.1"))?;
        fs::create_dir_all(installs_dir.join("latest"))?;
        let _interrupted = interrupted_install(&backend, "1.1")?;
        let _interrupted_latest = interrupted_install(&backend, "latest")?;

        assert_eq!(
            installed_versions_in_dir(&backend, &installs_dir),
            ["1.1.0"]
        );
        assert_eq!(
            concrete_installs_in_dir(&backend, &installs_dir),
            HashSet::from(["1.1", "1.1.0", "latest"].map(String::from))
        );
        Ok(())
    }

    /// `1.3.1-3` carries no channel tag, so only the backend knows it is a
    /// pre-release and that links an older mise wrote into it are stale.
    #[test]
    fn prune_stale_generated_symlinks_removes_links_into_backend_prereleases() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("npm-happy");
        fs::create_dir_all(installs_dir.join("1.2.4"))?;
        fs::create_dir_all(installs_dir.join("1.3.1-3"))?;
        make_symlink_or_file(Path::new("./1.2.4"), &installs_dir.join("1.2"))?;
        make_symlink_or_file(Path::new("./1.3.1-3"), &installs_dir.join("1.3"))?;
        make_symlink_or_file(Path::new("./1.3.1-3"), &installs_dir.join("latest"))?;
        make_symlink_or_file(Path::new("./1.3.1-3"), &installs_dir.join("next"))?;

        prune_stale_generated_symlinks(
            &npm_test_backend(),
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            None,
        )?;

        assert!(fs::symlink_metadata(installs_dir.join("1.3")).is_err());
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_err());
        assert!(is_runtime_symlink(&installs_dir.join("1.2")));
        assert!(is_runtime_symlink(&installs_dir.join("next")));
        assert!(installs_dir.join("1.3.1-3").is_dir());
        Ok(())
    }

    #[test]
    fn prune_stale_generated_symlinks_keeps_links_to_eligible_installs() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("2"))?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("latest"))?;

        prune_stale_generated_symlinks(
            &npm_test_backend(),
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            None,
        )?;

        assert!(is_runtime_symlink(&installs_dir.join("2")));
        assert!(is_runtime_symlink(&installs_dir.join("latest")));
        Ok(())
    }

    /// Only names mise derives from an install are pruned; `next` is someone
    /// else's, even though it points at the same ineligible version.
    #[test]
    fn prune_stale_generated_symlinks_keeps_names_it_does_not_generate() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        let _interrupted = interrupted_install(&backend, "2.1.0")?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("next"))?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("latest"))?;

        prune_stale_generated_symlinks(
            &backend,
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            global_install(&backend, &installs_dir),
        )?;

        assert!(is_runtime_symlink(&installs_dir.join("next")));
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_err());
        Ok(())
    }

    #[test]
    fn prune_stale_generated_symlinks_keeps_names_this_rebuild_asked_for() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        let _interrupted = interrupted_install(&backend, "2.1.0")?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("latest"))?;
        let desired = IndexMap::from([("latest".to_string(), PathBuf::from("./2.1.0"))]);

        prune_stale_generated_symlinks(&backend, &installs_dir, &desired, &HashSet::new(), None)?;

        assert!(is_runtime_symlink(&installs_dir.join("latest")));
        Ok(())
    }

    /// An alias may be named like a version prefix mise also generates.
    #[test]
    fn prune_stale_generated_symlinks_keeps_configured_aliases() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        let _interrupted = interrupted_install(&backend, "2.1.0")?;
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("2"))?;
        let aliases = IndexMap::from([("2".to_string(), "2.1.0".to_string())]);

        prune_stale_generated_symlinks(
            &backend,
            &installs_dir,
            &IndexMap::new(),
            &configured_alias_names(&aliases, &installs_dir),
            global_install(&backend, &installs_dir),
        )?;

        assert!(is_runtime_symlink(&installs_dir.join("2")));
        Ok(())
    }

    #[test]
    fn configured_alias_names_covers_prefixed_installs() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("java");
        fs::create_dir_all(installs_dir.join("temurin-21.0.1"))?;
        let aliases = IndexMap::from([("lts".to_string(), "temurin-21".to_string())]);

        let names = configured_alias_names(&aliases, &installs_dir);

        assert!(names.contains("temurin-lts"));
        assert!(names.contains("lts"));
        Ok(())
    }

    /// The namespace has to come from every real install, including the ones
    /// that are no longer eligible — that is the only thing tying a stale name
    /// back to mise.
    #[test]
    fn generated_symlink_namespace_covers_ineligible_installs() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        let _interrupted = interrupted_install(&backend, "2.1.0")?;

        let namespace = generated_symlink_namespace(&installs_dir);

        assert!(installed_versions_in_dir(&backend, &installs_dir).is_empty());
        assert!(namespace.contains("2"));
        assert!(namespace.contains("2.1"));
        assert!(namespace.contains("latest"));
        Ok(())
    }

    /// A relative link in a generated name is mise's to manage whoever wrote
    /// it, matching what `rebuild_symlinks_in_dir` already does when it
    /// repoints one. A name mise does not generate, or a link that is not in
    /// `./` form, is left alone.
    #[test]
    fn prune_stale_generated_symlinks_claims_generated_names_whoever_wrote_them() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("2.1.0"))?;
        let _interrupted = interrupted_install(&backend, "2.1.0")?;
        // hand-made, but occupying a name mise generates
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("latest"))?;
        // hand-made, name mise never generates
        make_symlink_or_file(Path::new("./2.1.0"), &installs_dir.join("mine"))?;
        // generated name, but not a `./` link, so not mise's to touch
        make_symlink_or_file(&temp_dir.path().join("elsewhere"), &installs_dir.join("2"))?;

        prune_stale_generated_symlinks(
            &backend,
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            global_install(&backend, &installs_dir),
        )?;

        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_err());
        assert!(is_runtime_symlink(&installs_dir.join("mine")));
        assert!(fs::symlink_metadata(installs_dir.join("2")).is_ok());
        Ok(())
    }

    /// A `Sub` request is the only other writer of links in this directory, and
    /// it is only in `desired` while the toolset that asked for it is loaded.
    /// Its `sub-…` name is outside the generated namespace, so a rebuild from
    /// an unrelated directory cannot drop another directory's pin.
    #[test]
    fn prune_stale_generated_symlinks_keeps_sub_request_pins() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("19.0.0"))?;
        let _interrupted = interrupted_install(&backend, "19.0.0")?;
        // `node@sub-1:20` resolving to 19.0.0, pinned from some other directory
        make_symlink_or_file(Path::new("./19.0.0"), &installs_dir.join("sub-1-20"))?;
        make_symlink_or_file(Path::new("./19.0.0"), &installs_dir.join("latest"))?;

        prune_stale_generated_symlinks(
            &backend,
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            global_install(&backend, &installs_dir),
        )?;

        assert!(is_runtime_symlink(&installs_dir.join("sub-1-20")));
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_err());
        Ok(())
    }

    #[test]
    fn generated_names_for_never_produces_a_sub_request_pathname() {
        // `ToolRequest::Sub::version()` is always `sub-{sub}:{orig_version}`,
        // which `runtime_pathname` turns into `sub-{sub}-{orig_version}`.
        for v in ["19.0.0", "20.1.0", "temurin-21.0.1"] {
            assert!(
                !generated_names_for(v).iter().any(|n| n.starts_with("sub-")),
                "{v} generated a name that could collide with a Sub pin"
            );
        }
    }

    #[test]
    fn generated_names_for_matches_the_names_the_rebuild_writes() {
        assert_eq!(generated_names_for("1.3.1"), ["1", "1.3", "latest"]);
        assert_eq!(
            generated_names_for("temurin-21.0.1"),
            ["temurin-21", "temurin-21.0", "temurin-latest"]
        );
    }

    /// The links `rebuild_symlinks_in_dir` writes now: real symlinks on unix and
    /// junctions on Windows. They must be recognised as runtime links, excluded
    /// from the real installs, pruned when stale and removed once their target
    /// is gone.
    #[test]
    fn dir_links_are_runtime_links_that_are_pruned_and_cleaned_up() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let installs_dir = temp_dir.path().join("installs").join("dummy");
        let backend = unique_backend(&temp_dir);
        fs::create_dir_all(installs_dir.join("1.2.4"))?;
        fs::create_dir_all(installs_dir.join("1.3.1-3"))?;
        let _interrupted = interrupted_install(&backend, "1.3.1-3")?;
        file::make_dir_link(Path::new("./1.2.4"), &installs_dir.join("1.2"))?;
        file::make_dir_link(Path::new("./1.3.1-3"), &installs_dir.join("1.3"))?;
        file::make_dir_link(Path::new("./1.2.4"), &installs_dir.join("latest"))?;

        // Recognised, and never mistaken for an installed version.
        assert!(is_runtime_symlink(&installs_dir.join("1.2")));
        assert_eq!(
            runtime_symlink_target(&installs_dir.join("1.2")),
            Some(PathBuf::from("./1.2.4"))
        );
        assert_eq!(
            real_installs_in_dir(&installs_dir)
                .into_iter()
                .collect::<HashSet<_>>(),
            HashSet::from(["1.2.4".to_string(), "1.3.1-3".to_string()])
        );

        // A link into an ineligible (incomplete) install is stale and removed;
        // the others stay.
        prune_stale_generated_symlinks(
            &backend,
            &installs_dir,
            &IndexMap::new(),
            &HashSet::new(),
            global_install(&backend, &installs_dir),
        )?;
        assert!(fs::symlink_metadata(installs_dir.join("1.3")).is_err());
        assert!(is_runtime_symlink(&installs_dir.join("1.2")));
        assert!(is_runtime_symlink(&installs_dir.join("latest")));
        assert!(installs_dir.join("1.3.1-3").is_dir(), "target must survive");

        // A link whose target was deleted is cleaned up without touching others.
        fs::remove_dir_all(installs_dir.join("1.2.4"))?;
        remove_missing_symlinks_in_dir(&installs_dir)?;
        assert!(fs::symlink_metadata(installs_dir.join("1.2")).is_err());
        assert!(fs::symlink_metadata(installs_dir.join("latest")).is_err());
        assert!(installs_dir.join("1.3.1-3").is_dir());
        Ok(())
    }
}
