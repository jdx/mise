//! The process-wide map of backends: building it, looking backends up, and resetting it.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use super::s3;
use super::{
    ABackend, BackendList, BackendMap, backend_type::BackendType,
    enablement::is_disabled_backend_type, postinstall::invalidate_postinstall_env,
};
use super::{
    aqua, asdf, cargo, conda, dotnet, gem, github, go, http, nix_backend, npm, packslip, pipx,
    spinel, spm, vfox,
};
use crate::args::BackendArg;
use crate::config::Settings;
use crate::file;
use crate::plugins::core::CORE_PLUGINS;
use crate::registry::{REGISTRY, tool_enabled};
use crate::toolset::{ToolVersionOptions, install_state};
use jdx_err::Result;

static TOOLS: Mutex<Option<Arc<BackendMap>>> = Mutex::new(None);
/// Whether TOOLS has been extended with every installed tool. Enumerating the
/// installs dir costs a readdir per tool plus stats per version, so it only
/// happens when a caller genuinely needs the full list ([`list`]).
static TOOLS_INCLUDE_INSTALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// The map [`load_tools`] seeded (core tools and registry entries with idiomatic
/// files). An installed tool takes precedence over these — it carries the
/// recorded install identity — but must not displace an entry [`get`] resolved
/// later, which may carry command-scoped options. Held as the seed map itself so
/// recording it costs one Arc clone rather than a copy of every short.
static TOOLS_SEEDED: Mutex<Option<Arc<BackendMap>>> = Mutex::new(None);

pub async fn load_tools() -> Result<Arc<BackendMap>> {
    if let Some(memo_tools) = TOOLS.lock().unwrap().clone() {
        return Ok(memo_tools);
    }
    let tools = build_tools().await?;
    // Two tasks can race past the memo check above and both build seed maps.
    // Committing unconditionally would let the loser replace a map list() may
    // already have extended with installed tools — and TOOLS_INCLUDE_INSTALLED
    // stays set, so those entries would never be restored. First publisher
    // wins; everyone else adopts the published map.
    {
        let mut cached = TOOLS.lock().unwrap();
        if let Some(existing) = cached.as_ref() {
            return Ok(existing.clone());
        }
        *TOOLS_SEEDED.lock().unwrap() = Some(tools.clone());
        *cached = Some(tools.clone());
    }
    time!("load_tools done");
    Ok(tools)
}

/// Build the seed map: core tools plus registry entries with idiomatic files.
async fn build_tools() -> Result<Arc<BackendMap>> {
    install_state::init().await?;
    time!("load_tools start");
    let core_tools = CORE_PLUGINS.values().cloned().collect::<Vec<ABackend>>();
    let mut tools = core_tools;
    // add tools with idiomatic files so they get parsed even if no versions are installed
    tools.extend(
        REGISTRY
            .values()
            .filter(|rt| !rt.idiomatic_files.is_empty() && rt.is_supported_os())
            .filter_map(|rt| arg_to_backend(rt.short.into())),
    );
    time!("load_tools core");
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    tools.retain(|backend| {
        tool_enabled(
            enable_tools.as_ref(),
            &disable_tools,
            &backend.id().to_string(),
        )
    });
    tools.retain(|backend| !is_disabled_backend_type(&backend.get_type()));

    let tools: BackendMap = tools
        .into_iter()
        .map(|backend| (backend.ba().short.clone(), backend))
        .collect();
    Ok(Arc::new(tools))
}

/// Whether an installed tool should displace the TOOLS entry for `short`.
///
/// `load_tools` collected core tools, then registry entries with idiomatic
/// files, then installed tools into one map — so an installed tool sharing a
/// short with a core/registry entry won, keeping its recorded install identity
/// (e.g. an asdf/vfox `node` install over core node). Now that installed tools
/// are added later, preserve that precedence over seeds while leaving entries
/// [`get`] resolved afterwards alone: those can carry command-scoped options.
fn installed_replaces<V>(seeded: &BTreeMap<String, V>, short: &str) -> bool {
    seeded.contains_key(short)
}

/// Extend TOOLS with a backend for every installed tool and return the result.
/// Installed tools are otherwise loaded one at a time through [`get`];
/// enumerating callers need them all, which means a full installs-dir scan.
///
/// Returns the map read under the same lock that extended it, so a concurrent
/// [`reset`] cannot swap it out between the two. `None` means load_tools has
/// not run; the flag stays clear so a later call extends the map it publishes.
fn installed_tools() -> Option<Arc<BackendMap>> {
    let mut tools = TOOLS.lock().unwrap();
    let current = tools.clone()?;
    if TOOLS_INCLUDE_INSTALLED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Some(current);
    }
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    let seeded = TOOLS_SEEDED.lock().unwrap().clone().unwrap_or_default();
    let mut next = current.deref().clone();
    for backend in install_state::list_tools()
        .values()
        .filter(|ist| ist.full.is_some())
        .flat_map(|ist| arg_to_backend(ist.clone().into()))
    {
        if !tool_enabled(
            enable_tools.as_ref(),
            &disable_tools,
            &backend.id().to_string(),
        ) || is_disabled_backend_type(&backend.get_type())
        {
            continue;
        }
        let short = backend.ba().short.clone();
        if installed_replaces(&seeded, &short) {
            next.insert(short, backend);
        } else {
            next.entry(short).or_insert(backend);
        }
    }
    let next = Arc::new(next);
    *tools = Some(next.clone());
    Some(next)
}

pub fn list() -> BackendList {
    installed_tools()
        .map(|tools| tools.values().cloned().collect())
        .unwrap_or_default()
}

/// Installed tools that [`list`] leaves out because `enable_tools`, `disable_tools`,
/// `enable_backends` or `disable_backends` excludes them. Those settings narrow what one mise
/// process uses, often only through an environment variable or a config file, while the shims
/// directory serves every process; reshim lists these tools so that such a command does not
/// delete their shims.
pub(crate) fn list_installed_excluded_by_settings() -> BackendList {
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    if enable_tools.is_none()
        && disable_tools.is_empty()
        && settings.disable_backends.is_empty()
        && settings.enable_backends.is_empty()
    {
        return vec![];
    }
    install_state::list_tools()
        .values()
        .flat_map(|ist| {
            if ist.full.is_some() {
                let current = arg_to_backend(ist.clone().into());
                // A short name drops a disabled backend and resolves to a replacement,
                // which can look for the bins elsewhere. List the recorded backend too.
                let mut recorded = ist.clone();
                recorded.explicit_backend = true;
                let recorded = arg_to_backend(recorded.into()).filter(|recorded| {
                    let kind = recorded.get_type();
                    is_disabled_backend_type(&kind)
                        && current.as_ref().is_none_or(|c| c.get_type() != kind)
                });
                return [current, recorded];
            }
            // Without manifest metadata an install is listed only through the seed of
            // `build_tools`: a core tool, or a registry tool with idiomatic files.
            let seeded = CORE_PLUGINS.get(&ist.short).cloned().or_else(|| {
                REGISTRY
                    .get(ist.short.as_str())
                    .filter(|rt| !rt.idiomatic_files.is_empty() && rt.is_supported_os())
                    .and_then(|rt| arg_to_backend(rt.short.into()))
            });
            [seeded, None]
        })
        .flatten()
        .filter(|backend| {
            !tool_enabled(
                enable_tools.as_ref(),
                &disable_tools,
                &backend.id().to_string(),
            ) || is_disabled_backend_type(&backend.get_type())
        })
        .collect()
}

/// Backends that can contribute version aliases.
///
/// Only core tools and asdf/vfox plugins override `get_aliases`; every other
/// backend returns the default empty map. Config loading calls this on every
/// invocation, so enumerating all installed tools here would put the full
/// installs-dir scan back on the hot path for entries that contribute nothing.
pub(crate) fn alias_backends() -> BackendList {
    // Reuse what load_tools already built rather than constructing backends:
    // building one is not cheap (registry lookup, path derivation), and this
    // runs during every config load. Core tools are already seeded there, so
    // only plugin-backed shorts that are absent need constructing.
    let seeded = TOOLS.lock().unwrap().clone().unwrap_or_default();
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    seeded
        .values()
        .cloned()
        .chain(
            install_state::try_list_plugins()
                .unwrap_or_default()
                .keys()
                .filter(|short| !seeded.contains_key(*short))
                .filter_map(|short| arg_to_backend(short.as_str().into())),
        )
        .filter(|backend| {
            tool_enabled(
                enable_tools.as_ref(),
                &disable_tools,
                &backend.id().to_string(),
            ) && !is_disabled_backend_type(&backend.get_type())
        })
        .collect()
}

pub fn get(ba: &BackendArg) -> Option<ABackend> {
    // Inline opts are command-scoped, so a short-name cache hit must not drop
    // the caller's BackendArg options.
    if ba.has_registry_version() {
        return arg_to_backend(ba.clone());
    }
    // The cached tool is the one the current directory's config chooses.
    if ba.project().is_some() {
        return arg_to_backend(ba.clone());
    }
    // An explicit backend that does not resolve, such as an unknown or removed
    // prefix, has no backend. The cached tool with the same short name is a
    // different backend, and answering with it would install the wrong tool
    // instead of letting `BackendArg::backend` report the selection.
    if ba.has_explicit_backend() {
        return arg_to_backend(ba.clone());
    }
    if ba.explicit_opts().is_some()
        && let Some(backend) = arg_to_backend(ba.clone())
    {
        return Some(backend);
    }

    let mut tools = TOOLS.lock().unwrap();
    let Some(tools_) = tools.as_ref() else {
        // load_tools has not run. Caching here would publish a map that
        // load_tools then adopts in place of the seed map.
        return arg_to_backend(ba.clone());
    };
    if let Some(backend) = tools_.get(&ba.short) {
        Some(backend.clone())
    } else if let Some(backend) = arg_to_backend(ba.clone()) {
        let mut tools_ = tools_.deref().clone();
        tools_.insert(ba.short.clone(), backend.clone());
        *tools = Some(Arc::new(tools_));
        Some(backend)
    } else {
        None
    }
}

pub(crate) fn remove(short: &str) {
    let mut tools = TOOLS.lock().unwrap();
    if let Some(current) = tools.as_ref() {
        let mut tools_ = current.deref().clone();
        tools_.remove(short);
        *tools = Some(Arc::new(tools_));
    }
}

/// [`Backend::platform_unsupported_reason`] for the backend `full` of the tool
/// `short`.
pub async fn platform_unsupported_reason(
    short: &str,
    full: &str,
    version: &str,
    request_options: Option<&ToolVersionOptions>,
) -> Option<String> {
    arg_to_backend(BackendArg::new(short.to_string(), Some(full.to_string())))?
        .platform_unsupported_reason(version, request_options)
        .await
}

pub fn arg_to_backend(ba: BackendArg) -> Option<ABackend> {
    // `asdf:` selects a backend and names no tool in it. The plugin types assert a name.
    if ba.tool_name.trim().is_empty() {
        return None;
    }
    match ba.backend_type() {
        BackendType::Core => crate::plugins::core::get(&ba),
        BackendType::Aqua => Some(Arc::new(aqua::AquaBackend::from_arg(ba))),
        BackendType::Asdf => Some(Arc::new(asdf::AsdfBackend::from_arg(ba))),
        BackendType::Cargo => Some(Arc::new(cargo::CargoBackend::from_arg(ba))),
        BackendType::Conda => Some(Arc::new(conda::CondaBackend::from_arg(ba))),
        BackendType::Dotnet => Some(Arc::new(dotnet::DotnetBackend::from_arg(ba))),
        BackendType::Forgejo => Some(Arc::new(github::UnifiedGitBackend::from_arg(ba))),
        BackendType::Gem => Some(Arc::new(gem::GemBackend::from_arg(ba))),
        BackendType::Github => Some(Arc::new(github::UnifiedGitBackend::from_arg(ba))),
        BackendType::Gitlab => Some(Arc::new(github::UnifiedGitBackend::from_arg(ba))),
        BackendType::Go => Some(Arc::new(go::GoBackend::from_arg(ba))),
        BackendType::Nix => Some(Arc::new(nix_backend::NixBackend::from_arg(ba))),
        BackendType::Npm => Some(Arc::new(npm::NPMBackend::from_arg(ba))),
        BackendType::Packslip => Some(Arc::new(packslip::PackslipBackend::from_arg(ba))),
        BackendType::Pipx => Some(Arc::new(pipx::PIPXBackend::from_arg(ba))),
        BackendType::Spinel => Some(Arc::new(spinel::SpinelBackend::from_arg(ba))),
        BackendType::Spm => Some(Arc::new(spm::SPMBackend::from_arg(ba))),
        BackendType::Http => Some(Arc::new(http::HttpBackend::from_arg(ba))),
        BackendType::S3 => Some(Arc::new(s3::S3Backend::from_arg(ba))),
        BackendType::Vfox => Some(Arc::new(vfox::VfoxBackend::from_arg(ba, None))),
        BackendType::VfoxBackend(plugin_name) => {
            // The name is joined onto the plugins directory, where its Lua is loaded from.
            if !file::is_plain_file_name(&plugin_name) {
                warn_once!("{plugin_name} is not a valid plugin name");
                return None;
            }
            Some(Arc::new(vfox::VfoxBackend::from_arg(ba, Some(plugin_name))))
        }
        BackendType::Unknown => None,
    }
}

/// The backend that removes an installation which came from the backend `full`, for a tool
/// requested as `short`. The plugin of a `plugin:tool` backend can be uninstalled by now:
/// nothing can be installed from it, but what it installed can be removed without it.
pub(crate) fn backend_for_removal(short: &str, full: &str) -> Option<ABackend> {
    let ba = BackendArg::new(short.to_string(), Some(full.to_string()));
    arg_to_backend(ba.clone()).or_else(|| {
        let (plugin, _) = full.split_once(':')?;
        (BackendType::guess(full) == BackendType::Unknown && file::is_plain_file_name(plugin)).then(
            || -> ABackend { Arc::new(vfox::VfoxBackend::from_arg(ba, Some(plugin.to_string()))) },
        )
    })
}

/// The map [`load_tools`] made and what is known about it, taken out of use.
/// The default one has it made anew.
#[derive(Default)]
pub(crate) struct LoadedTools {
    tools: Option<Arc<BackendMap>>,
    seeded: Option<Arc<BackendMap>>,
    include_installed: bool,
}

/// Use `with` in place of the loaded tools, and return those. The map leaves out
/// the tools and backends the settings disable, so other settings need another.
pub(crate) fn swap_loaded_tools(with: LoadedTools) -> LoadedTools {
    let mut tools = TOOLS.lock().unwrap();
    let mut seeded = TOOLS_SEEDED.lock().unwrap();
    LoadedTools {
        tools: std::mem::replace(&mut *tools, with.tools),
        seeded: std::mem::replace(&mut *seeded, with.seeded),
        include_installed: TOOLS_INCLUDE_INSTALLED
            .swap(with.include_installed, std::sync::atomic::Ordering::SeqCst),
    }
}

pub async fn reset() -> Result<()> {
    install_state::reset();
    invalidate_postinstall_env();
    // Build the new map before replacing the old one. Clearing TOOLS first left
    // a window, while the rebuild ran, in which a concurrent list() or get()
    // found no map at all and panicked (#14238).
    let tools = build_tools().await?;
    let mut cached = TOOLS.lock().unwrap();
    *TOOLS_SEEDED.lock().unwrap() = Some(tools.clone());
    TOOLS_INCLUDE_INSTALLED.store(false, std::sync::atomic::Ordering::SeqCst);
    *cached = Some(tools);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;

    use std::sync::Arc;

    #[test]
    fn test_installed_replaces_seed_but_not_later_entry() {
        // Only key presence matters, so this stands in for the seeded BackendMap.
        let seeded: BTreeMap<String, ()> = [("node".to_string(), ())].into_iter().collect();
        // A core/registry seed yields to the installed tool's recorded identity.
        assert!(installed_replaces(&seeded, "node"));
        // An entry `get` resolved after load_tools may carry command-scoped
        // options, so it is left alone.
        assert!(!installed_replaces(&seeded, "mytool"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_list_and_get_survive_concurrent_reset() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        const READERS: usize = 4;
        // reset() rebuilds the shared cache from the current settings.
        let _settings = crate::test::SettingsGuard::lock();
        load_tools().await.unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        // Hold the resets until every reader is running, so the readers cannot
        // all start after the loop has finished and pass without reading.
        let ready = Arc::new(std::sync::Barrier::new(READERS + 1));
        let readers = (0..READERS)
            .map(|_| {
                let (stop, reads, ready) = (stop.clone(), reads.clone(), ready.clone());
                std::thread::spawn(move || {
                    let ba = BackendArg::from("node");
                    ready.wait();
                    while !stop.load(Ordering::SeqCst) {
                        list();
                        get(&ba);
                        reads.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect::<Vec<_>>();
        tokio::task::block_in_place(|| ready.wait());
        for _ in 0..200 {
            reset().await.unwrap();
        }
        let reads_during_reset = reads.load(Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        for reader in readers {
            reader.join().expect("reader panicked during reset");
        }
        assert!(reads_during_reset > 0, "no reader ran while resetting");
    }

    #[tokio::test]
    async fn test_get_does_not_answer_an_unresolved_explicit_backend_from_the_cache() {
        let _settings = crate::test::SettingsGuard::lock();
        load_tools().await.unwrap();
        // The core tool is cached under its short name.
        assert!(get(&BackendArg::from("node")).is_some());
        let ba = BackendArg::new("node".to_string(), Some("bogus:owner/repo".to_string()));
        assert!(ba.has_explicit_backend());
        assert!(
            get(&ba).is_none(),
            "an explicit backend that does not resolve got the cached core node"
        );
        let Err(err) = ba.backend() else {
            panic!("an unresolved backend has no backend");
        };
        assert_eq!(
            err.to_string(),
            "node is set to backend 'bogus:owner/repo', which mise could not resolve"
        );
        // The message must not repeat URL credentials.
        let ba = BackendArg::new(
            "node".to_string(),
            Some("bogus:https://user:hunter2@example.com/tool".to_string()),
        );
        let Err(err) = ba.backend() else {
            panic!("an unresolved backend has no backend");
        };
        let msg = err.to_string();
        assert!(msg.contains("example.com/tool"), "{msg}");
        assert!(!msg.contains("hunter2"), "{msg}");
    }

    #[tokio::test]
    async fn test_unresolved_explicit_backend_does_not_take_the_short_names_plugin() {
        let _settings = crate::test::SettingsGuard::lock();
        load_tools().await.unwrap();
        // `tiny` is an installed asdf plugin, which the plain short resolves to.
        assert_eq!(BackendArg::from("tiny").backend_type(), BackendType::Asdf);
        let ba = BackendArg::new("tiny".to_string(), Some("bogus:owner/repo".to_string()));
        assert_eq!(ba.backend_type(), BackendType::Unknown);
        assert!(get(&ba).is_none());
    }
}
