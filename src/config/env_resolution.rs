use super::settings::{Settings, SettingsExt};
use crate::config::env_directive::venv::seen_venvs;
use crate::config::env_directive::{EnvResolveOptions, EnvResults, ToolsFilter};
use crate::daemons::glue::DaemonSetExt;
use crate::file::display_path;
use crate::toolset::env_cache::{
    CachedNonToolEnv, caller_values, compute_settings_hash, get_file_mtime,
};
use crate::{dirs, env, file};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::Result;
use std::env::join_paths;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use super::{
    Config, ConfigMap, EnvWithSources, config_file, env_directive, load_command_wrappers, settings,
};

impl Config {
    pub(crate) fn env_maybe(&self) -> Option<IndexMap<String, String>> {
        self.env_with_sources.get().map(|env| {
            env.iter()
                .map(|(k, (v, _))| (k.clone(), v.clone()))
                .collect()
        })
    }
    pub async fn env(self: &Arc<Self>) -> jdx_err::Result<IndexMap<String, String>> {
        Ok(self
            .env_with_sources()
            .await?
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect())
    }
    /// The tools-independent config env resolved now, bypassing every cache.
    ///
    /// [`Self::env`] memoizes into a process-wide `OnceCell`, which is right for
    /// a command that resolves the env once and then runs. It is wrong for a
    /// tool's `postinstall` hook: hooks run one after another inside a single
    /// install batch, an `[env]` value can read a file or command output that an
    /// earlier hook just changed, and the memo would hand every later hook the
    /// first one's snapshot. Which hook fills that memo is not even fixed —
    /// installs run in parallel, so it comes down to a race.
    ///
    /// So a hook resolves its own env and leaves the shared caches alone: it
    /// neither reads nor writes the memo or the on-disk `CachedNonToolEnv`, and
    /// a hook that changes an env input is visible to the hooks ordered after
    /// it. The cost is one resolution per tool that declares a hook.
    pub async fn env_uncached(self: &Arc<Self>) -> jdx_err::Result<IndexMap<String, String>> {
        Ok(self
            .load_env(false)
            .await?
            .env
            .into_iter()
            .map(|(k, (v, _))| (k, v))
            .collect())
    }

    pub async fn env_with_sources(self: &Arc<Self>) -> jdx_err::Result<&EnvWithSources> {
        self.env_with_sources
            .get_or_try_init(async || Ok(self.env_results().await?.env.clone()))
            .await
    }
    pub async fn env_results(self: &Arc<Self>) -> Result<&EnvResults> {
        self.env
            .get_or_try_init(|| async { self.load_env(true).await })
            .await
    }

    pub(crate) fn env_results_cached(&self) -> Option<&EnvResults> {
        self.env.get()
    }
    pub fn vars_results_cached(&self) -> Option<&EnvResults> {
        self.vars_results.get()
    }
    pub async fn path_dirs(self: &Arc<Self>) -> jdx_err::Result<&Vec<PathBuf>> {
        Ok(&self.env_results().await?.env_paths)
    }

    /// `_.path` entries declared with `position = "append"`
    pub async fn path_dirs_append(self: &Arc<Self>) -> jdx_err::Result<&Vec<PathBuf>> {
        Ok(&self.env_results().await?.env_paths_append)
    }

    /// Resolve the tools-independent config env.
    ///
    /// `use_cache` is false for a caller that needs the env as it is *now*
    /// rather than as it was when something else first asked — see
    /// [`Self::env_uncached`]. It suppresses both the process-wide memo (the
    /// caller reaches this directly, not through the `OnceCell`) and the
    /// on-disk `CachedNonToolEnv`, in either direction.
    pub(super) async fn load_env(self: &Arc<Self>, use_cache: bool) -> Result<EnvResults> {
        let dotenv = self
            .dir_view
            .clone()
            .unwrap_or_else(settings::DirView::current);
        if Settings::no_env() || dotenv.no_env {
            return Ok(EnvResults::default());
        }
        time!("load_env start");
        // `mise oci` lets `[oci.env]` satisfy `required`, so what it resolves must not
        // be cached for a command that enforces it.
        // `{{ vars.X }}` renders vars into the env, so a var that is decrypted or redacted
        // (see `EnvResults::has_uncacheable`) taints every env value that may use it. Vars
        // are loaded with the config, so a missing result is not expected; if it is, assume
        // the worst.
        let vars_uncacheable = self
            .vars_results_cached()
            .is_none_or(|vars| vars.has_uncacheable);
        let cache_enabled = use_cache
            && CachedNonToolEnv::is_enabled()
            && !vars_uncacheable
            && !env_directive::is_oci_env_satisfying_required();
        let cache_key = if cache_enabled {
            // Included fragments are inputs too: editing one changes the env
            // without touching the file that includes it.
            let config_files: Vec<(PathBuf, u64)> = self
                .config_files
                .iter()
                .flat_map(|(p, cf)| std::iter::once(p.clone()).chain(cf.included_paths()))
                .chain(self.referenced_config_paths())
                .chain(self.daemon_label_paths())
                .map(|p| {
                    let mtime = get_file_mtime(&p).unwrap_or(0);
                    (p, mtime)
                })
                .collect();
            let settings_hash = compute_settings_hash();
            let base_path = join_paths(env::PATH.iter())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            Some(CachedNonToolEnv::compute_cache_key(
                &config_files,
                &settings_hash,
                &base_path,
            ))
        } else {
            None
        };
        if let Some(cache_key) = cache_key.as_ref()
            && let Some(cached) = CachedNonToolEnv::load(cache_key)?
        {
            let mut env_results = EnvResults {
                env: cached.env.clone(),
                vars: Default::default(),
                env_remove: cached.env_remove.clone(),
                env_files: cached.env_files.clone(),
                env_paths: cached.env_paths.clone(),
                env_paths_append: cached.env_paths_append.clone(),
                env_scripts: cached.env_scripts.clone(),
                redactions: cached.redactions.clone(),
                redaction_exclusions: cached.redaction_exclusions.clone(),
                caller_env_keys: cached.caller_env_keys.clone(),
                rendered_defaults: Default::default(),
                tool_add_paths: Vec::new(),
                tool_add_paths_below: Vec::new(),
                watch_files: cached.watch_files.clone(),
                has_uncacheable: false,
                from_cache: true,
                go_of_files: Vec::new(),
                go_undecrypted: Vec::new(),
            };
            // Keep only explicit wrappers in the non-tool environment. Tool-derived
            // wrappers are selected later, after sourced env and tool templates resolve.
            env_results
                .env_paths
                .retain(|path| path != &*dirs::COMMAND_WRAPPERS);
            if !load_command_wrappers(&self.config_files, std::iter::empty())?.is_empty() {
                env_results
                    .env_paths
                    .insert(0, dirs::COMMAND_WRAPPERS.clone());
            }
            let redact_keys = self
                .redaction_keys()
                .into_iter()
                .chain(env_results.redactions.clone())
                .collect_vec();
            self.add_redactions_excluding(
                redact_keys,
                &env_results.redactable_env(&env::PRISTINE_ENV),
                &env_results.redaction_exclusions,
            );
            if log::log_enabled!(log::Level::Trace) {
                trace!("{env_results:#?}");
            }
            // A log file at trace must not take the short form away from a terminal at debug.
            if env::term_log_level() < log::LevelFilter::Trace && !env_results.is_empty() {
                debug!("{env_results:?}");
            }
            trace!("env_cache: using cached non-tool env results");
            return Ok(env_results);
        }
        let mut entries = self.daemons()?.env_entries();
        let explicit_entries: Vec<_> = self
            .config_files
            .iter()
            .rev()
            .map(|(source, cf)| {
                cf.env_entries()
                    .map(|ee| ee.into_iter().map(|e| (e, source.clone())))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        entries.extend(explicit_entries);
        // trace!("load_env: entries: {:#?}", entries);
        let mut env_results = EnvResults::resolve(
            self,
            self.tera_ctx.clone(),
            &dotenv.base_env(),
            entries,
            EnvResolveOptions {
                vars: false,
                tools: ToolsFilter::NonToolsOnly,
                warn_on_missing_required: *env::WARN_ON_MISSING_REQUIRED_ENV
                    || dotenv.tolerate_missing_required,
            },
        )
        .await?;
        if !load_command_wrappers(&self.config_files, std::iter::empty())?.is_empty() {
            env_results
                .env_paths
                .insert(0, dirs::COMMAND_WRAPPERS.clone());
        }
        for env_file in dotenv.files {
            if env_results.env_files.contains(&env_file) {
                continue;
            }
            // An absolute entry names one file the operator chose, which safe mode keeps. A
            // relative one is searched for upward from the working directory, so it can be a
            // file a repository supplies.
            let named = dotenv
                .names
                .iter()
                .any(|name| name.is_absolute() && *name == env_file);
            let allowed = if named {
                config_file::named_env_file_trust_check(&env_file, None)?
            } else {
                config_file::env_file_trust_check(&env_file)?
            };
            if !allowed {
                // Trusting the file later changes nothing the cache key sees. A file that is not
                // there has nothing to trust.
                if env_file.exists() {
                    env_results.has_uncacheable = true;
                }
                continue;
            }
            debug!("env_file: {}", display_path(&env_file));
            match std::fs::read(&env_file) {
                Ok(bytes) => {
                    env_results.env_files.push(env_file.clone());
                    match file::decode_text(&bytes) {
                        Ok(content) => {
                            // Keep the assignments that precede a syntax error, like a
                            // line-by-line loader would, and name the file cut short.
                            let (items, err) = mise_dotenv::parse_partial(
                                &content,
                                true,
                                mise_util::env::vars_without_inherited_secrets(),
                            );
                            env_results
                                .note_go_settings(&env_file, items.iter().map(|(k, v)| (k, v)));
                            for (k, v) in items {
                                env_results.assign_env(k, v, env_file.clone());
                            }
                            if let Some(err) = err {
                                warn!(
                                    "env_file: stopped reading {}: {err}",
                                    display_path(&env_file)
                                );
                            }
                        }
                        Err(err) => {
                            warn!("env_file: ignoring {}: {err:#}", display_path(&env_file))
                        }
                    }
                }
                Err(err) => trace!("env_file: {err}"),
            }
        }
        let redact_keys = self
            .redaction_keys()
            .into_iter()
            .chain(env_results.redactions.clone())
            .collect_vec();
        self.add_redactions_excluding(
            redact_keys,
            &env_results.redactable_env(&env::PRISTINE_ENV),
            &env_results.redaction_exclusions,
        );
        env_results.has_uncacheable |= vars_uncacheable;
        if cache_enabled && env_results.has_uncacheable {
            debug!(
                "env_cache: not caching the non-tool env: it has decrypted or redacted values \
                 (see env_cache_redacted) or a directive that is not cacheable"
            );
        }
        if cache_enabled
            && !env_results.has_uncacheable
            && let Some(cache_key) = cache_key
        {
            let mut watch_files = env_results.watch_files.clone();
            watch_files.extend(env_results.env_files.clone());
            watch_files.extend(env_results.env_scripts.clone());
            let watch_file_mtimes: Vec<u64> = watch_files
                .iter()
                .map(|p| get_file_mtime(p).unwrap_or(0))
                .collect();
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let cached = CachedNonToolEnv {
                env: env_results.env.clone(),
                env_remove: env_results.env_remove.clone(),
                env_files: env_results.env_files.clone(),
                env_paths: env_results.env_paths.clone(),
                env_paths_append: env_results.env_paths_append.clone(),
                env_scripts: env_results.env_scripts.clone(),
                redactions: env_results.redactions.clone(),
                redaction_exclusions: env_results.redaction_exclusions.clone(),
                caller_env_keys: env_results.caller_env_keys.clone(),
                caller_values: caller_values(
                    env_results.env.keys().chain(&env_results.caller_env_keys),
                    &env::PRISTINE_ENV,
                ),
                watch_files,
                watch_file_mtimes,
                venvs: seen_venvs(),
                created_at: now,
                mise_version: env!("CARGO_PKG_VERSION").to_string(),
                cache_key_debug: cache_key.clone(),
            };
            if let Err(e) = cached.save(&cache_key) {
                debug!("env_cache: failed to save non-tool env cache: {}", e);
            }
        }
        if log::log_enabled!(log::Level::Trace) {
            trace!("{env_results:#?}");
        }
        // A log file at trace must not take the short form away from a terminal at debug.
        if env::term_log_level() < log::LevelFilter::Trace && !env_results.is_empty() {
            debug!("{env_results:?}");
        }
        Ok(env_results)
    }
}

pub(crate) async fn resolve_vars_from_config_files(
    config: &Arc<Config>,
    config_files: &ConfigMap,
) -> Result<EnvResults> {
    let entries = config_files
        .iter()
        .rev()
        .map(|(source, cf)| {
            cf.vars_entries()
                .map(|ee| ee.into_iter().map(|e| (e, source.clone())))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();

    let base_env = match &config.dir_view {
        Some(view) => view.base_env(),
        None => env::PRISTINE_ENV.clone(),
    };
    EnvResults::resolve(
        config,
        config.tera_ctx.clone(),
        &base_env,
        entries,
        EnvResolveOptions {
            vars: true,
            tools: ToolsFilter::NonToolsOnly,
            // A view of another directory tolerates a required var that only
            // the current one supplies, keeping the vars that do resolve.
            warn_on_missing_required: config
                .dir_view
                .as_ref()
                .is_some_and(|view| view.tolerate_missing_required),
        },
    )
    .await
}

pub(super) async fn load_vars(config: &Arc<Config>) -> Result<EnvResults> {
    time!("load_vars start");
    let vars_results = resolve_vars_from_config_files(config, &config.config_files).await?;
    time!("load_vars done");
    if log::log_enabled!(log::Level::Trace) {
        trace!("{vars_results:#?}");
    }
    // A log file at trace must not take the short form away from a terminal at debug.
    if env::term_log_level() < log::LevelFilter::Trace && !vars_results.is_empty() {
        debug!("{vars_results:?}");
    }
    Ok(vars_results)
}
