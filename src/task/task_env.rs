//! A task's template context, vars and env.

use super::Task;
use super::task_context_builder::TaskContextBuilder;
use crate::config::env_directive::{EnvDirective, EnvResolveOptions, EnvResults, ToolsFilter};
use crate::config::{self, Config, SettingsExt};
use crate::env;
use crate::env_diff::EnvMap;
use crate::path_env::PathEnv;
use crate::tera::contains_template_syntax;
use crate::toolset::{FullEnv, ProjectToolsOnly, Toolset, ToolsetBuilder};
use indexmap::IndexMap;
use jdx_err::Result;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock as Lazy;

/// A config file and the task's `mise_env`.
/// The config file, and for a `mise_env` task its selection and the directory read.
type CacheKey = (PathBuf, Option<(String, PathBuf)>);

static TASK_VARS_CACHE: Lazy<std::sync::Mutex<IndexMap<CacheKey, IndexMap<String, String>>>> =
    Lazy::new(|| std::sync::Mutex::new(IndexMap::new()));

static TASK_ENV_CACHE: Lazy<std::sync::Mutex<IndexMap<CacheKey, EnvMap>>> =
    Lazy::new(|| std::sync::Mutex::new(IndexMap::new()));

static TASK_TOOLSET_CACHE: Lazy<std::sync::Mutex<IndexMap<CacheKey, Arc<Toolset>>>> =
    Lazy::new(|| std::sync::Mutex::new(IndexMap::new()));

pub(crate) fn reset() {
    TASK_TOOLSET_CACHE.lock().unwrap().clear();
    crate::task::task_context_builder::reset_environment_views();
    TASK_VARS_CACHE.lock().unwrap().clear();
    TASK_ENV_CACHE.lock().unwrap().clear();
}

impl Task {
    pub(crate) async fn tera_ctx(&self, config: &Arc<Config>) -> Result<tera::Context> {
        self.build_tera_ctx(config, false).await
    }

    pub(crate) async fn tera_ctx_for_usage(&self, config: &Arc<Config>) -> Result<tera::Context> {
        self.build_tera_ctx(config, !self.raw_args).await
    }

    pub(crate) fn tera_ctx_for_usage_preflight(&self, config: &Config) -> tera::Context {
        let mut tera_ctx = config.tera_ctx.clone();
        tera_ctx.insert("env", &EnvMap::new());
        tera_ctx.insert("vars", &IndexMap::<String, String>::new());
        tera_ctx.insert(
            "config_root",
            &self.config_root.as_ref().map(|p| p.to_string_lossy()),
        );
        tera_ctx
    }

    async fn build_tera_ctx(
        &self,
        config: &Arc<Config>,
        sanitize_usage_env: bool,
    ) -> Result<tera::Context> {
        let ts = config.get_toolset().await?;
        let mut tera_ctx = ts.tera_ctx(config).await?.clone();
        if sanitize_usage_env {
            clear_usage_env_from_tera_ctx(&mut tera_ctx);
        }
        if let Some(envs) = self.environments() {
            envs.apply_to(&mut tera_ctx);
            if let Some(ts) = Box::pin(self.environment_toolset(config)).await? {
                tera_ctx.insert("tools", &ts.build_tools_tera_map(config));
            }
        }
        let mut vars = Box::pin(self.resolve_base_vars(config)).await?;
        // Insert base vars first so that task-level var templates can reference them
        // (e.g. a task var `foo = "{{vars.bar}}"` can read a config-level `bar`).
        tera_ctx.insert("vars", &vars);
        Box::pin(self.resolve_base_env(config, &mut tera_ctx)).await?;
        if sanitize_usage_env {
            // A task from another config hierarchy may replace the env map.
            clear_usage_env_from_tera_ctx(&mut tera_ctx);
        }
        vars.extend(self.resolve_task_vars(config, &tera_ctx).await?);
        // Re-insert with task-level vars merged in so callers see the final combined map,
        // with task-level values taking precedence over config-level ones.
        tera_ctx.insert("vars", &vars);
        tera_ctx.insert(
            "config_root",
            &self.config_root.as_ref().map(|p| p.to_string_lossy()),
        );
        Ok(tera_ctx)
    }

    /// The config hierarchy this task's templates read `vars` and `env` from, and the key
    /// to cache them by; `None` for the current config's.
    fn template_hierarchy(&self, config: &Config) -> Option<(CacheKey, PathBuf)> {
        if let Some(mise_env) = self.mise_env() {
            let dir = TaskContextBuilder::environment_dir(config, self)?;
            // one definition can be applied to several packages
            let selection = (mise_env.to_string(), dir.clone());
            return Some(((self.config_source.clone(), Some(selection)), dir));
        }
        let task_cf = self.cf(config)?;
        if task_cf.project_root() == config.project_root {
            return None;
        }
        let path = task_cf.get_path();
        Some((
            (path.to_path_buf(), None),
            path.parent().unwrap_or(path).to_path_buf(),
        ))
    }

    /// The tools of the config hierarchy a task with `mise_env` reads, for `{{ tools.* }}`.
    /// Without the task's own `tools`, which only its `run` scripts see.
    async fn environment_toolset(&self, config: &Arc<Config>) -> Result<Option<Arc<Toolset>>> {
        let Some((key, task_dir)) = self.template_hierarchy(config) else {
            return Ok(None);
        };
        if let Some(ts) = TASK_TOOLSET_CACHE.lock().unwrap().get(&key) {
            return Ok(Some(ts.clone()));
        }
        let view = Box::pin(TaskContextBuilder::environment_view(
            config, self, &task_dir,
        ))
        .await?;
        let (files, config) = match &view {
            // its aliases are the ones of the selected files
            Some(view) => (view.config_files.clone(), view),
            None => (
                Box::pin(TaskContextBuilder::load_hierarchy(config, self, &task_dir)).await?,
                config,
            ),
        };
        let ts = Arc::new(
            ToolsetBuilder::new()
                .with_config_files(files)
                .with_project_tools_only(match self.global {
                    true => ProjectToolsOnly::Off,
                    false => ProjectToolsOnly::FromConfig,
                })
                .build(config)
                .await?,
        );
        TASK_TOOLSET_CACHE.lock().unwrap().insert(key, ts.clone());
        Ok(Some(ts))
    }

    async fn resolve_base_vars(&self, config: &Arc<Config>) -> Result<IndexMap<String, String>> {
        let Some((key, task_dir)) = self.template_hierarchy(config) else {
            return Ok(config.vars.clone());
        };
        if let Some(vars) = TASK_VARS_CACHE.lock().unwrap().get(&key) {
            return Ok(vars.clone());
        }

        if let Some(view) = Box::pin(TaskContextBuilder::environment_view(
            config, self, &task_dir,
        ))
        .await?
        {
            return Ok(view.vars.clone());
        }
        let task_config_files =
            Box::pin(TaskContextBuilder::load_hierarchy(config, self, &task_dir)).await?;
        let vars_results =
            crate::config::resolve_vars_from_config_files(config, &task_config_files).await?;
        let vars: IndexMap<String, String> = vars_results
            .vars
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();
        config.add_var_redactions_excluding(
            vars_results.redactions.iter().cloned(),
            &vars.clone().into_iter().collect(),
            &vars_results.redaction_exclusions,
        );
        TASK_VARS_CACHE.lock().unwrap().insert(key, vars.clone());
        Ok(vars)
    }

    /// For tasks belonging to a different config hierarchy than the current one
    /// (monorepo subproject tasks loaded from outside their directory), replace the
    /// `env` in the tera context with env resolved from the task's own config
    /// hierarchy, including the variables its daemons export. Otherwise templates like `{{env.FOO}}` in `sources`/`outputs`
    /// only see the caller's env and fail or render stale values
    /// (https://github.com/jdx/mise/discussions/10126).
    async fn resolve_base_env(
        &self,
        config: &Arc<Config>,
        tera_ctx: &mut tera::Context,
    ) -> Result<()> {
        if config::Settings::no_env() || config::Settings::get().no_env.unwrap_or(false) {
            return Ok(());
        }
        // Remote tasks use the full config hierarchy, not a task-local one
        if self.is_remote() && self.mise_env().is_none() {
            return Ok(());
        }
        // Global/system configs have no project root; their env is already in the
        // base context. Only tasks from a *different* project hierarchy, or with their
        // own `mise_env`, need this.
        if self.mise_env().is_none()
            && self
                .cf(config)
                .is_some_and(|cf| cf.project_root().is_none())
        {
            return Ok(());
        }
        let Some((key, task_dir)) = self.template_hierarchy(config) else {
            return Ok(());
        };
        if let Some(env) = TASK_ENV_CACHE.lock().unwrap().get(&key) {
            tera_ctx.insert("env", env);
            return Ok(());
        }

        let view = Box::pin(TaskContextBuilder::environment_view(
            config, self, &task_dir,
        ))
        .await?;
        let (mut env, results) = match (view, self.environments()) {
            // the view already resolved it
            (Some(view), Some(envs)) => (envs.base_env(), view.env_results().await?.clone()),
            _ => {
                let task_config_files =
                    Box::pin(TaskContextBuilder::load_hierarchy(config, self, &task_dir)).await?;
                let entries =
                    TaskContextBuilder::hierarchy_env_entries(&task_config_files, &task_dir, None)?;
                let env: EnvMap = env::PRISTINE_ENV.clone();
                let mut resolve_ctx = tera_ctx.clone();
                if let Some(root) = self
                    .cf(config)
                    .and_then(|cf| cf.project_root())
                    .or_else(|| self.config_root.clone())
                {
                    resolve_ctx.insert("config_root", &root.to_string_lossy());
                }
                let results = EnvResults::resolve(
                    config,
                    resolve_ctx,
                    &env,
                    entries,
                    EnvResolveOptions {
                        vars: false,
                        tools: ToolsFilter::NonToolsOnly,
                        warn_on_missing_required: false,
                    },
                )
                .await?;
                (env, results)
            }
        };
        crate::config::env_directive::extend_env(
            &mut env,
            results.env.iter().map(|(k, (v, _))| (k.clone(), v.clone())),
        );
        crate::config::env_directive::remove_unset(&mut env, &results.env_remove);
        crate::config::env_directive::add_caller_spellings(&mut env, &results.caller_env_keys);
        if !results.env_paths.is_empty() {
            let mut path_env = PathEnv::from_iter(env::split_paths(
                &env.get(&*env::PATH_KEY).cloned().unwrap_or_default(),
            ));
            for path in results.env_paths {
                path_env.add(path);
            }
            env.insert(env::PATH_KEY.to_string(), path_env.to_string());
        }
        if !results.redactions.is_empty() {
            config.add_redactions_excluding(
                results.redactions.iter().cloned(),
                &env,
                &results.redaction_exclusions,
            );
        }
        // A `mise_env` task's templates see what `mise -E` would give them, which includes the
        // tools' PATH and `tools = true` values
        if self.mise_env().is_some()
            && let Some(view) = Box::pin(TaskContextBuilder::environment_view(
                config, self, &task_dir,
            ))
            .await?
            && let Some(ts) = Box::pin(self.environment_toolset(config)).await?
        {
            env = Box::pin(ts.full_env(&view)).await?;
        }
        TASK_ENV_CACHE.lock().unwrap().insert(key, env.clone());
        tera_ctx.insert("env", &env);
        Ok(())
    }

    async fn resolve_task_vars(
        &self,
        config: &Arc<Config>,
        tera_ctx: &tera::Context,
    ) -> Result<IndexMap<String, String>> {
        if self.vars.0.is_empty() && self.overlay_vars.is_empty() {
            return Ok(IndexMap::new());
        }

        let mut directives: Vec<(EnvDirective, PathBuf)> = self
            .vars
            .0
            .iter()
            .cloned()
            .map(|directive| (directive, self.config_source.clone()))
            .collect();
        directives.extend(self.overlay_vars.iter().cloned());
        directives = bind_literal_vars_first(directives);
        let template_env: EnvMap = tera_ctx
            .get("env")
            .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
            .unwrap_or_else(|| env::PRISTINE_ENV.clone());
        let results = EnvResults::resolve(
            config,
            tera_ctx.clone(),
            &template_env,
            directives,
            EnvResolveOptions {
                vars: true,
                tools: ToolsFilter::NonToolsOnly,
                warn_on_missing_required: false,
            },
        )
        .await?;

        let vars: IndexMap<String, String> = results
            .vars
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();
        let mut redaction_vars: EnvMap = tera_ctx
            .get("vars")
            .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
            .unwrap_or_default();
        redaction_vars.extend(vars.clone());
        config.add_var_redactions_excluding(
            results.redactions.iter().cloned(),
            &redaction_vars,
            &results.redaction_exclusions,
        );
        Ok(vars)
    }

    /// Merge this task's own `vars` into the `vars` already in `tera_ctx`, so the task's
    /// `env` can read them with `{{ vars.X }}` the same way its `run` script does.
    pub(crate) async fn insert_task_vars(
        &self,
        config: &Arc<Config>,
        tera_ctx: &mut tera::Context,
    ) -> Result<()> {
        let task_vars = self.resolve_task_vars(config, tera_ctx).await?;
        if task_vars.is_empty() {
            return Ok(());
        }
        let mut vars: IndexMap<String, String> = tera_ctx
            .get("vars")
            .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
            .unwrap_or_default();
        vars.extend(task_vars);
        tera_ctx.insert("vars", &vars);
        Ok(())
    }

    /// Whether the task's own `vars` are plain text, which building its template context
    /// reads without evaluating anything.
    pub(crate) fn vars_are_literal(&self) -> bool {
        let vars = self.vars.0.iter().cloned();
        let overlay = self.overlay_vars.iter().map(|(d, _)| d.clone());
        // The `tools = true` ones are not part of the context.
        literal_directive_values(vars.chain(overlay).filter(|d| !d.options().tools)).is_some()
    }

    pub(crate) async fn render_env(
        &self,
        config: &Arc<Config>,
        ts: &Toolset,
    ) -> Result<(
        EnvMap,
        Vec<(String, String)>,
        BTreeSet<String>,
        crate::task::task_context_builder::TaskEnvKeys,
    )> {
        let FullEnv {
            mut env,
            mut env_remove,
            keys: mut mise_keys,
            mut redaction_exclusions,
        } = ts.full_env_for_task(config).await?;
        let mut tera_ctx = ts.tera_ctx_without_env(config);
        let mut template_env = env.clone();
        ts.nixpkgs_fallbacks(config)
            .decide(&mut template_env, &mut env_remove.clone());
        tera_ctx.insert("env", &template_env);
        if let Some(root) = &config.project_root {
            tera_ctx.insert("config_root", &root.to_string_lossy());
        }
        self.insert_task_vars(config, &mut tera_ctx).await?;

        // Convert task env directives to (EnvDirective, PathBuf) pairs
        // Use the config file path as source for proper path resolution
        // Include inherited_env first (so task's own env can override it)
        // Append overlay entries last so TOML-block env overrides file task env
        // on key collision; each carries its own source path so directives like
        // `_.file = ".env"` resolve relative to the overlay's config file.
        // Values that use `{{ secrets.X }}` are left out: they are rendered just before
        // spawn, so they never reach the env map, the Tera context or any cache.
        let env_directives = self.render_env_directives();

        // Resolve environment directives using the same system as global env
        let env_results = EnvResults::resolve(
            config,
            tera_ctx.clone(),
            &env,
            env_directives,
            EnvResolveOptions {
                vars: false,
                tools: ToolsFilter::Both,
                warn_on_missing_required: false,
            },
        )
        .await?;
        // Register task-specific redactions with the global redactor
        // Include config-level redaction patterns so they also cover task-specific env vars
        let redact_keys = config
            .redaction_keys()
            .into_iter()
            .chain(env_results.redactions.iter().cloned());
        // Config-level exclusions are resolved separately from task env, so carry them over
        // here or a `redact = false` variable the task merely declares `required` would be
        // registered anyway. A task *assignment* still overrides the config-level exclusion, as
        // does a task's own `redact = true`.
        for key in env_results.env.keys().chain(&env_results.redactions) {
            crate::config::env_directive::remove_name(&mut redaction_exclusions, key);
        }
        redaction_exclusions.extend(env_results.redaction_exclusions.iter().cloned());
        config.add_redactions_excluding(
            redact_keys,
            &env_results.redactable_env(&env),
            &redaction_exclusions,
        );

        let rendered_defaults = env_results.rendered_defaults.clone();
        let task_env = env_results.env.into_iter().map(|(k, (v, _))| (k, v));
        for (key, _) in task_env.clone() {
            crate::config::env_directive::remove_name(&mut env_remove, &key);
            mise_keys.insert(key);
        }
        // Apply the resolved environment variables
        crate::config::env_directive::extend_env(&mut env, task_env.clone());

        // Remove environment variables that were explicitly unset
        crate::config::env_directive::remove_unset(&mut env, &env_results.env_remove);
        env_remove.extend(env_results.env_remove);
        crate::config::env_directive::add_caller_spellings(&mut env, &env_results.caller_env_keys);

        // Apply path additions from _.path directives. `env` holds the PATH the toolset built,
        // whose command wrappers stay ahead of the task's own directories.
        if !env_results.env_paths.is_empty() {
            let leading = ts
                .explicit_flake()
                .into_iter()
                .flat_map(|layer| layer.path())
                .collect::<Vec<_>>();
            let mut path_env = PathEnv::from_child_path_with_leading(
                env::split_paths(&env.get(&*env::PATH_KEY).cloned().unwrap_or_default()),
                leading,
            );
            for path in env_results.env_paths {
                path_env.add(path);
            }
            env.insert(env::PATH_KEY.to_string(), path_env.to_string());
        }

        Ok((
            env,
            task_env.collect(),
            env_remove,
            crate::task::task_context_builder::TaskEnvKeys {
                mise: mise_keys,
                rendered_defaults,
            },
        ))
    }
}

/// Bind a task's literal vars before resolving the rest of them.
///
/// A task's vars are the concatenation of every layer that contributed one: a task template
/// named with `extends`, a workspace-root task default, a `[tasks.<name>]` overlay on a file
/// task, and the task's own table. Each directive renders against the vars resolved before it,
/// so a var written in one layer could not read a value a later layer supplied. Most visibly,
/// a var defined by a task template could not read the value the task passed it and silently
/// fell back to its `default()` instead.
///
/// Resolving the literal values up front removes that ordering dependence without changing
/// which value wins. A name is only hoisted when every directive that assigns it and actually
/// runs is a plain literal from the same config file; the last of those is the one that wins
/// today, and it still does, since it moves to the front and the copies it already overrode
/// are dropped with it. Sharing a config file matters because [`EnvResults::resolve`] drops
/// directives by their source in safe mode, so hoisting an assignment the resolver then drops
/// would delete the copies that would have run.
///
/// This reads the list the way [`Task::resolve_task_vars`] resolves it, with
/// [`ToolsFilter::NonToolsOnly`]: a `tools = true` directive never runs, so it neither wins a
/// name nor keeps a literal that does run from being hoisted past it.
fn bind_literal_vars_first(
    directives: Vec<(EnvDirective, PathBuf)>,
) -> Vec<(EnvDirective, PathBuf)> {
    /// The var this directive assigns, or `None` when it can assign names not known until it
    /// runs — a dotenv file, a sourced script, a module.
    fn assigned_name(directive: &EnvDirective) -> Option<&str> {
        match directive {
            EnvDirective::Val(k, _, _)
            | EnvDirective::Default(k, _, _)
            | EnvDirective::Rm(k, _)
            | EnvDirective::Required(k, _)
            | EnvDirective::Age { key: k, .. } => Some(k),
            EnvDirective::File(..)
            | EnvDirective::FileGroup(..)
            | EnvDirective::Path(..)
            | EnvDirective::Source(..)
            | EnvDirective::Module(..)
            | EnvDirective::PythonVenv { .. } => None,
        }
    }

    /// A directive [`ToolsFilter::NonToolsOnly`] discards, so nothing it says about a name
    /// counts: it is invisible to every rule below and stays where it is.
    fn never_runs(directive: &EnvDirective) -> bool {
        directive.options().tools
    }

    /// A value that renders to itself and records nothing else, so where it resolves cannot
    /// change what it produces. A redacted literal is excluded: dropping the copies it
    /// overrode would drop their redactions with them.
    fn is_plain_literal(directive: &EnvDirective) -> bool {
        matches!(
            directive,
            EnvDirective::Val(_, value, opts)
                if !contains_template_syntax(value) && opts.redact.is_none()
        )
    }

    let mut running = directives
        .iter()
        .filter(|(directive, _)| !never_runs(directive))
        .peekable();
    // One directive that assigns names we cannot see is enough to make any reordering
    // unsound: it could be the assignment that wins for a name we were about to hoist.
    if running
        .clone()
        .any(|(directive, _)| assigned_name(directive).is_none())
    {
        return directives;
    }
    // Nothing that runs can read a var, so the order the literals resolve in cannot matter.
    if running.all(|(directive, _)| is_plain_literal(directive)) {
        return directives;
    }

    // Per name, the literal to hoist and the file it came from, or `None` once anything
    // disqualifies the name.
    let mut winners: IndexMap<&str, Option<(usize, &Path)>> = IndexMap::new();
    for (i, (directive, source)) in directives.iter().enumerate() {
        if never_runs(directive) {
            continue;
        }
        let Some(name) = assigned_name(directive) else {
            continue;
        };
        let winner = match winners.get(name).copied() {
            None => is_plain_literal(directive).then_some((i, source.as_path())),
            Some(None) => None,
            Some(Some((_, first_source))) => (is_plain_literal(directive)
                && first_source == source.as_path())
            .then_some((i, source.as_path())),
        };
        winners.insert(name, winner);
    }
    let hoisted: HashSet<String> = winners
        .iter()
        .filter(|(_, winner)| winner.is_some())
        .map(|(name, _)| name.to_string())
        .collect();
    let prelude: Vec<(EnvDirective, PathBuf)> = winners
        .values()
        .flatten()
        .map(|&(i, _)| directives[i].clone())
        .collect();
    if prelude.is_empty() {
        return directives;
    }

    prelude
        .into_iter()
        .chain(directives.into_iter().filter(|(directive, _)| {
            never_runs(directive)
                || !assigned_name(directive).is_some_and(|name| hoisted.contains(name))
        }))
        .collect()
}

pub(crate) fn clear_usage_env(env: &mut EnvMap) {
    env.retain(|key, _| !is_usage_env_key(key));
}

fn clear_usage_env_from_tera_ctx(tera_ctx: &mut tera::Context) {
    let mut env: EnvMap = tera_ctx
        .get("env")
        .and_then(|value| serde::Deserialize::deserialize(value.clone()).ok())
        .unwrap_or_default();
    clear_usage_env(&mut env);
    tera_ctx.insert("env", &env);
}

pub(crate) fn is_usage_env_key(key: &str) -> bool {
    #[cfg(windows)]
    {
        key.get(.."usage_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("usage_"))
    }
    #[cfg(not(windows))]
    {
        key.starts_with("usage_")
    }
}

pub(crate) fn env_contains_key(env: &EnvMap, key: &str) -> bool {
    #[cfg(windows)]
    {
        env.keys()
            .any(|candidate| candidate.eq_ignore_ascii_case(key))
    }
    #[cfg(not(windows))]
    {
        env.contains_key(key)
    }
}

/// The values of `directives`, when they can be read off the declarations: each is a plain
/// `KEY = "text"`. `None` for anything mise has to evaluate (a template, a `$VAR`, a file, a
/// script), which can run commands.
pub(crate) fn literal_directive_values(
    directives: impl IntoIterator<Item = EnvDirective>,
) -> Option<Vec<(String, String)>> {
    use crate::config::env_directive::Rendered;
    directives
        .into_iter()
        .map(|directive| match directive {
            EnvDirective::Val(key, value, options)
                if !value.contains('$')
                    && (options.rendered != Rendered::No || !contains_template_syntax(&value)) =>
            {
                Some((key, value))
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::clear_usage_env;
    use super::env_contains_key;

    mod literal_var_binding {
        use super::super::bind_literal_vars_first;
        use crate::config::env_directive::{EnvDirective, EnvDirectiveOptions};
        use std::path::PathBuf;

        fn val(key: &str, value: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::Val(key.into(), value.into(), Default::default()),
                PathBuf::from("mise.toml"),
            )
        }

        fn redacted(key: &str, value: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::Val(
                    key.into(),
                    value.into(),
                    EnvDirectiveOptions {
                        redact: Some(true),
                        ..Default::default()
                    },
                ),
                PathBuf::from("mise.toml"),
            )
        }

        fn tools(key: &str, value: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::Val(
                    key.into(),
                    value.into(),
                    EnvDirectiveOptions {
                        tools: true,
                        ..Default::default()
                    },
                ),
                PathBuf::from("mise.toml"),
            )
        }

        fn from(source: &str, directive: (EnvDirective, PathBuf)) -> (EnvDirective, PathBuf) {
            (directive.0, PathBuf::from(source))
        }

        fn file(path: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::File(path.into(), Default::default()),
                PathBuf::from("mise.toml"),
            )
        }

        fn order(directives: Vec<(EnvDirective, PathBuf)>) -> Vec<String> {
            bind_literal_vars_first(directives)
                .into_iter()
                .map(|(directive, _)| directive.to_string())
                .collect()
        }

        /// The reported shape: a task template's var reads a value the task supplies, which
        /// the task declares after it. Fails before the fix, where `wrap` renders first and
        /// takes the `default()` branch.
        #[test]
        fn a_literal_binds_before_the_var_that_reads_it() {
            assert_eq!(
                order(vec![val("wrap", "--opt={{vars.opt}}"), val("opt", "task")]),
                ["opt=task", "wrap=--opt={{vars.opt}}"]
            );
        }

        /// A task overriding a template's literal default: only the winning assignment is
        /// hoisted, so the template's own copy cannot clobber it again part way through.
        #[test]
        fn only_the_last_literal_for_a_name_survives() {
            assert_eq!(
                order(vec![
                    val("name", "template"),
                    val("greeting", "hello {{vars.name}}"),
                    val("name", "task"),
                ]),
                ["name=task", "greeting=hello {{vars.name}}"]
            );
        }

        /// The inverse direction stays intact: a templated var is never moved, so it still
        /// resolves after whatever it reads.
        #[test]
        fn a_templated_value_keeps_its_place() {
            assert_eq!(
                order(vec![val("base", "/opt"), val("path", "{{vars.base}}/bin")]),
                ["base=/opt", "path={{vars.base}}/bin"]
            );
        }

        /// A name a `default` directive also assigns keeps its declaration order, since
        /// `default` reads what resolved before it and hoisting would change its answer.
        #[test]
        fn a_name_a_default_assigns_is_left_alone() {
            assert_eq!(
                order(vec![
                    val("mode", ""),
                    val("cmd", "run --{{vars.mode}}"),
                    (
                        EnvDirective::Default("mode".into(), "fast".into(), Default::default()),
                        PathBuf::from("mise.toml"),
                    ),
                ]),
                ["mode=", "cmd=run --{{vars.mode}}", "mode default=fast"]
            );
        }

        /// A redacted literal is left where it is: hoisting it would drop the redaction that
        /// the copies it overrode registered.
        #[test]
        fn a_redacted_literal_is_left_alone() {
            assert_eq!(
                order(vec![
                    redacted("token", "secret"),
                    val("arg", "--token={{vars.token}}"),
                ]),
                ["token=secret", "arg=--token={{vars.token}}"]
            );
        }

        /// `resolve_task_vars` resolves with `NonToolsOnly`, so a `tools = true` value never
        /// runs and cannot win the name. Hoisting it would delete the copies that do run.
        #[test]
        fn a_tools_value_never_wins_a_name() {
            assert_eq!(
                order(vec![
                    val("mode", "template"),
                    val("cmd", "run --{{vars.mode}}"),
                    tools("mode", "tool"),
                ]),
                ["mode=template", "cmd=run --{{vars.mode}}", "mode=tool"]
            );
        }

        /// For the same reason it is not a competitor either: a literal that does run is
        /// still hoisted past it.
        #[test]
        fn a_tools_value_does_not_block_a_hoist() {
            assert_eq!(
                order(vec![
                    tools("mode", "tool"),
                    val("cmd", "run --{{vars.mode}}"),
                    val("mode", "task"),
                ]),
                ["mode=task", "mode=tool", "cmd=run --{{vars.mode}}"]
            );
        }

        /// Safe mode drops directives by the config file they came from, so a name assigned
        /// from two files keeps its order rather than risk hoisting the one that is dropped.
        #[test]
        fn a_name_assigned_from_two_files_is_left_alone() {
            assert_eq!(
                order(vec![
                    val("mode", "base"),
                    val("cmd", "run --{{vars.mode}}"),
                    from("overlay.toml", val("mode", "overlay")),
                ]),
                ["mode=base", "cmd=run --{{vars.mode}}", "mode=overlay"]
            );
        }

        /// A dotenv file can assign any name, so nothing moves past it.
        #[test]
        fn a_dotenv_file_stops_every_hoist() {
            assert_eq!(
                order(vec![
                    val("cmd", "run --{{vars.mode}}"),
                    file(".env"),
                    val("mode", "fast"),
                ]),
                [
                    "cmd=run --{{vars.mode}}".to_string(),
                    format!("_.file = \"{}\"", crate::file::display_path(".env")),
                    "mode=fast".to_string(),
                ]
            );
        }

        /// Nothing to gain when no value can read another, so the list is handed back as is.
        #[test]
        fn a_list_of_only_literals_is_untouched() {
            assert_eq!(order(vec![val("a", "1"), val("b", "2")]), ["a=1", "b=2"]);
        }
    }

    #[test]
    fn test_clear_usage_env_uses_platform_key_semantics() {
        let mut env = [
            ("usage_model".to_string(), "lower".to_string()),
            ("USAGE_TARGET".to_string(), "upper".to_string()),
            ("OTHER".to_string(), "keep".to_string()),
        ]
        .into_iter()
        .collect();

        assert!(env_contains_key(&env, "usage_model"));
        #[cfg(windows)]
        assert!(env_contains_key(&env, "Usage_Model"));

        clear_usage_env(&mut env);

        assert!(!env.contains_key("usage_model"));
        #[cfg(windows)]
        assert!(!env.contains_key("USAGE_TARGET"));
        #[cfg(not(windows))]
        assert_eq!(env.get("USAGE_TARGET").map(String::as_str), Some("upper"));
        assert_eq!(env.get("OTHER").map(String::as_str), Some("keep"));
    }
}
