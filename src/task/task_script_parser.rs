use crate::config::{Config, Settings, SettingsExt};
use crate::env_diff::EnvMap;
use crate::request_exit;
use crate::shell::ShellType;
use crate::task::{Task, TaskTemplateExtras, parse_task_usage_field};
use crate::tera::{TeraEngine, contains_template_syntax, get_tera, render_str};
use eyre::{Context, Result};
use heck::ToSnakeCase;
use indexmap::IndexMap;
use itertools::Itertools;
use serde::de::DeserializeOwned;
use serde_json::{Value as JsonValue, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

type TeraSpecParsingResult = (
    TeraEngine,
    Arc<Mutex<HashMap<String, usize>>>,
    Arc<Mutex<Vec<usage::SpecArg>>>,
    Arc<Mutex<Vec<usage::SpecFlag>>>,
);

type TaskTemplateResult = std::result::Result<JsonValue, String>;

/// mtime of the marker recording that the task's work is done, if there is one.
///
/// Absent means mise has never seen this task up to date here, so there is no
/// baseline to compare against and every source is outstanding work.
fn last_success_time(marker: &Path) -> Option<SystemTime> {
    std::fs::metadata(marker).and_then(|m| m.modified()).ok()
}

/// Whether `path` was written at or after the baseline.
///
/// A file we cannot stat counts as changed. This is the deliberate direction to
/// err in: re-checking a file that did not change costs a little time, while
/// skipping one that did means the task silently does less than it should. The
/// reinstatement in `task_source_files` errs the same way when the baseline
/// accounts for nothing at all.
fn is_changed_since(path: &Path, baseline: SystemTime) -> bool {
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(modified) => modified >= baseline,
        Err(_) => true,
    }
}

pub(super) struct TaskScriptParser {
    dir: Option<PathBuf>,
    /// Vars and tools the run adds to the tera context
    extras: TaskTemplateExtras,
    /// Marker left by the task's last successful run, used by
    /// `task_source_files(only_changed=true)`. Stored as a path rather than a
    /// timestamp so a template that never asks for filtering costs no syscall.
    baseline: Option<PathBuf>,
    /// `mise run --shell`, which runs a script with no shebang when the task sets no `shell`.
    /// The template functions quote their values for the shell that reads the script, which
    /// [`rendered_script_shell`] picks.
    run_shell: Option<String>,
    /// Only the spec is wanted, so a `run` script that fails to render is skipped rather
    /// than reported: the run renders it again, with the task's tools installed.
    spec_only: bool,
}

impl TaskScriptParser {
    pub(super) fn new(dir: Option<PathBuf>) -> Self {
        TaskScriptParser {
            dir,
            extras: TaskTemplateExtras::default(),
            baseline: None,
            run_shell: None,
            spec_only: false,
        }
    }

    pub(super) fn with_spec_only(mut self, spec_only: bool) -> Self {
        self.spec_only = spec_only;
        self
    }

    pub(super) fn with_run_shell(mut self, shell: Option<String>) -> Self {
        self.run_shell = shell;
        self
    }

    pub(super) fn with_extras(mut self, extras: TaskTemplateExtras) -> Self {
        self.extras = extras;
        self
    }

    pub(super) fn with_baseline(mut self, baseline: PathBuf) -> Self {
        self.baseline = Some(baseline);
        self
    }

    fn get_tera(&self) -> TeraEngine {
        get_tera(self.dir.as_deref())
    }

    /// Inject the `tools` of the toolset the task runs with, its own `tools` included
    /// (#16234). Only the `run` scripts get them: the `usage` field renders without them,
    /// because its defaults also pick the task's dependencies, `sources` and `outputs`
    /// before those tools are installed, and every reader must get the same values.
    fn inject_tools(&self, tera_ctx: &mut tera::Context) {
        if let Some(tools) = &self.extras.tools {
            tera_ctx.insert("tools", tools);
        }
    }

    /// Inject vars from a monorepo task's config hierarchy into the tera context
    fn inject_vars(&self, tera_ctx: &mut tera::Context) {
        if let Some(extra_vars) = &self.extras.vars {
            // Merge extra_vars (base config-level vars from the config hierarchy) with any
            // vars already set in the context by task.tera_ctx() (which includes per-task
            // vars). Per-task vars take precedence over config-level vars.
            let existing: IndexMap<String, String> = tera_ctx
                .get("vars")
                .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
                .unwrap_or_default();
            let mut merged = extra_vars.clone();
            merged.extend(existing);
            tera_ctx.insert("vars", &merged);
        }
    }

    fn render_script_with_context(
        tera: &mut TeraEngine,
        script: &str,
        ctx: &tera::Context,
    ) -> Result<String> {
        render_str(tera, script.trim(), ctx)
            .map_err(Self::task_script_tera_error)
            .with_context(|| format!("Failed to render task script: {}", script))
    }

    fn task_script_tera_error(err: tera::Error) -> eyre::Report {
        match err.kind() {
            tera::ErrorKind::RenderingError(report) | tera::ErrorKind::SyntaxError(report) => {
                eyre::eyre!("{}", report.message())
            }
            _ => eyre::Report::new(err),
        }
    }

    fn render_usage_with_context(
        tera: &mut TeraEngine,
        usage: &str,
        ctx: &tera::Context,
    ) -> Result<String> {
        render_str(tera, usage.trim(), ctx)
            .with_context(|| format!("Failed to render task usage: {}", usage))
    }

    fn check_tera_args_deprecation(
        task_name: &str,
        args: &[usage::SpecArg],
        flags: &[usage::SpecFlag],
    ) {
        // Check if any args or flags were defined via Tera templates
        if args.is_empty() && flags.is_empty() {
            return;
        }

        deprecated_at!(
            "2026.5.0",
            "2027.5.0",
            "tera_template_task_args",
            "Task '{}' uses deprecated Tera template functions (arg(), option(), flag()) in run scripts. \
             Use the 'usage' field instead. See https://mise.jdx.dev/tasks/task-arguments.html",
            task_name
        );
    }

    fn template_arg<T: DeserializeOwned>(
        args: &HashMap<String, JsonValue>,
        name: &str,
    ) -> std::result::Result<Option<T>, String> {
        args.get(name)
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| format!("invalid `{name}` argument: {e}"))
    }

    fn string_arg(
        args: &HashMap<String, JsonValue>,
        name: &str,
    ) -> std::result::Result<String, String> {
        Self::template_arg(args, name)?
            .ok_or_else(|| format!("missing required '{name}' parameter"))
    }

    fn lock_error(e: impl std::fmt::Display) -> String {
        format!("failed to lock: {e}")
    }

    fn register_template_function<F>(tera: &mut TeraEngine, name: &'static str, f: F)
    where
        F: Fn(&HashMap<String, JsonValue>) -> TaskTemplateResult + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        match tera {
            TeraEngine::V2(tera) => {
                let f = f.clone();
                tera.register_function(name, move |args: tera::Kwargs, _: &tera::State| {
                    let args = args.deserialize::<HashMap<String, JsonValue>>()?;
                    let value = f(&args).map_err(tera::Error::message)?;
                    tera::Value::try_from_serializable(&value)
                });
            }
            TeraEngine::V1(tera) => {
                tera.register_function(name, move |args: &HashMap<String, JsonValue>| {
                    f(args).map_err(tera1::Error::msg)
                });
            }
        }
    }

    fn register_task_source_files_function(&self, tera: &mut TeraEngine, task: &Task) {
        Self::register_template_function(tera, "task_source_files", {
            let glob_patterns = Arc::new(crate::task::task_source_checker::source_glob_patterns(
                &task.sources,
            ));
            // Anchor the matcher at the task directory. `is_source` handles
            // absolute paths outside this root by trusting the glob result,
            // so absolute outside-root patterns (e.g. workspace-root paths)
            // still flow through.
            let root = self
                .dir
                .clone()
                .or_else(|| crate::dirs::CWD.clone())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let matcher = Arc::new(crate::task::task_source_checker::build_source_matcher(
                &root,
                &root,
                &task.sources,
            ));
            let baseline = self.baseline.clone();

            move |args: &HashMap<String, JsonValue>| -> TaskTemplateResult {
                let only_changed = args
                    .get("only_changed")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                // Resolved once per call, and only when asked for. `None` means
                // every source counts as changed: either no filtering was
                // requested, or the task has never succeeded, in which case all
                // of its sources really are outstanding work.
                let changed_since = only_changed
                    .then(|| baseline.as_deref().and_then(last_success_time))
                    .flatten();

                if glob_patterns.is_empty() {
                    trace!(
                        "tera::render::resolve_task_sources `task_source_files` called in task with empty sources array"
                    );
                    return Ok(json!([]));
                };

                let mut resolved = Vec::with_capacity(glob_patterns.len());
                // A source held back by the baseline keeps its slot in
                // `resolved` while the loop runs, so declaration order survives
                // whichever way this ends; the slots are dropped afterwards only
                // if something else got through. See below the loop.
                let mut held_back: Vec<usize> = Vec::new();
                let mut any_changed = false;
                let escaped_root = glob::Pattern::escape(root.to_string_lossy().as_ref());

                for pattern in glob_patterns.iter() {
                    if contains_template_syntax(pattern) {
                        // Passed through verbatim rather than resolved, so the
                        // baseline never sees it. It is deliberately not counted
                        // as changed: it is no evidence that anything is
                        // outstanding, and counting it would suppress the
                        // reinstatement below and drop every real source from a
                        // run that could not account for a single one of them.
                        trace!(
                            "tera::render::resolve_task_sources including tera template string in resolved task sources: {pattern}"
                        );
                        resolved.push(pattern.clone());
                        continue;
                    }

                    let expanded_patterns =
                        crate::task::task_source_checker::expand_enumeration_patterns(pattern);
                    match expanded_patterns {
                        Err(error) => {
                            warn!(
                                "tera::render::resolve_task_sources including '{pattern}' in resolved task sources, ignoring glob parsing error: {error:#?}"
                            );
                            resolved.push(pattern.clone());
                        }
                        Ok(expanded_patterns) => {
                            let mut source_found = false;
                            let mut pattern_preserved = false;
                            for expanded_pattern in expanded_patterns {
                                let pattern_path = Path::new(&expanded_pattern);
                                let is_relative = pattern_path.is_relative();
                                let rooted_pattern = if is_relative {
                                    Path::new(&escaped_root)
                                        .join(pattern_path)
                                        .to_string_lossy()
                                        .to_string()
                                } else {
                                    expanded_pattern
                                };
                                let expanded = match crate::task::task_source_checker::glob_walk(
                                    Path::new(&rooted_pattern),
                                    true,
                                ) {
                                    Ok(expanded) => expanded,
                                    Err(error) => {
                                        warn!(
                                            "tera::render::resolve_task_sources including '{pattern}' in resolved task sources, ignoring glob parsing error: {error:#?}"
                                        );
                                        if !pattern_preserved {
                                            resolved.push(pattern.clone());
                                            pattern_preserved = true;
                                        }
                                        source_found = true;
                                        continue;
                                    }
                                };
                                for path in expanded {
                                    source_found = true;
                                    match path {
                                        Ok(entry) => {
                                            let path = entry.into_path();
                                            if !crate::task::task_source_checker::is_source(
                                                &matcher, &path,
                                            ) {
                                                trace!(
                                                    "tera::render::resolve_task_sources excluded '{}' due to !-pattern",
                                                    path.display()
                                                );
                                                continue;
                                            }
                                            let source = if is_relative {
                                                path.strip_prefix(&root).unwrap_or(&path)
                                            } else {
                                                &path
                                            };
                                            let source = source.display().to_string();
                                            if let Some(since) = changed_since
                                                && !is_changed_since(&path, since)
                                            {
                                                trace!(
                                                    "tera::render::resolve_task_sources holding back '{source}': unchanged since the last successful run"
                                                );
                                                held_back.push(resolved.len());
                                                resolved.push(source);
                                                continue;
                                            }
                                            trace!(
                                                "tera::render::resolve_task_sources resolved source from pattern '{pattern}': {source}"
                                            );
                                            any_changed = true;
                                            resolved.push(source);
                                        }
                                        Err(error) => {
                                            let source = error
                                                .path()
                                                .map(|path| path.display().to_string())
                                                .unwrap_or_else(|| "<unknown>".to_string());
                                            warn!(
                                                "tera::render::resolve_task_sources omitting '{source}' from resolved task sources due to: {error:#?}"
                                            );
                                        }
                                    }
                                }
                            }

                            if !source_found {
                                warn!(
                                    "tera::render::resolve_task_sources no source file(s) resolved for pattern: '{pattern}'"
                                );
                            }
                        }
                    }
                }

                // The held-back slots go only if something got through the
                // filter. If nothing did, the task is being rendered for a
                // reason the baseline cannot account for — forced, a dependency
                // did work, an output went missing while the sources stood still
                // — and a baseline that explains none of this run is not one to
                // filter by. Handing the task an empty list would have it
                // silently do nothing, so the held-back sources stay, in the
                // slots they were declared in.
                if any_changed {
                    // Back to front, so each removal leaves the earlier indices
                    // alone.
                    for idx in held_back.iter().rev() {
                        resolved.remove(*idx);
                    }
                } else if !held_back.is_empty() {
                    trace!(
                        "tera::render::resolve_task_sources nothing changed since the last successful run, reporting all {} source(s)",
                        held_back.len()
                    );
                }

                Ok(json!(resolved))
            }
        });
    }

    /// Render a file task's inherited `usage` (the one from a template it extends), which no
    /// other step renders for a file task. The script's own `#USAGE` lines are left alone.
    pub(crate) async fn render_inherited_usage(
        &self,
        config: &Arc<Config>,
        task: &Task,
        preflight: bool,
        env: Option<&EnvMap>,
    ) -> Result<String> {
        // A workspace default also fills `usage`, but it only fills what a task leaves unset,
        // and a file task's `#USAGE` lines already set it.
        if task.extends.is_none() {
            return Ok(String::new());
        }
        if !contains_template_syntax(&task.usage) {
            return Ok(task.usage.clone());
        }
        let (mut tera, _, _, _) = self.setup_tera_for_spec_parsing(task);
        let mut tera_ctx = if preflight {
            task.tera_ctx_for_usage_preflight(config)
        } else {
            task.tera_ctx_for_usage(config).await?
        };
        if let Some(env) = env {
            tera_ctx.insert("env", env);
        }
        // A malformed expression fails whatever the env is, so validation still catches it.
        tera.validate_template_syntax("__mise_inherited_usage", &task.usage)
            .map_err(Self::task_script_tera_error)
            .with_context(|| format!("Failed to render task usage: {}", task.usage))?;
        let rendered = Self::render_usage_with_context(&mut tera, &task.usage, &tera_ctx);
        // Without the resolved task env (help, validation, preflight), a template that reads it
        // cannot render. That must not take the task's own flags down with it.
        if env.is_none()
            && let Err(err) = &rendered
            && is_missing_env_field(&format!("{err:#}"))
        {
            warn!(
                "ignoring the usage task '{}' inherits from its template: {err:#}",
                task.name
            );
            return Ok(String::new());
        }
        rendered
    }

    fn setup_tera_for_spec_parsing(&self, task: &Task) -> TeraSpecParsingResult {
        let mut tera = self.get_tera();
        let arg_order = Arc::new(Mutex::new(HashMap::new()));
        let input_args = Arc::new(Mutex::new(vec![]));
        let input_flags = Arc::new(Mutex::new(vec![]));
        // override throw function to do nothing
        Self::register_template_function(&mut tera, "throw", move |_| Ok(JsonValue::Null));
        // render args, options, and flags as null
        // these functions are only used to collect the spec
        Self::register_template_function(&mut tera, "arg", {
            let input_args = input_args.clone();
            let arg_order = arg_order.clone();
            move |args| {
                let i = Self::template_arg::<usize>(args, "i")?
                    .unwrap_or(input_args.lock().map_err(Self::lock_error)?.len());

                let required = Self::template_arg::<bool>(args, "required")?.unwrap_or(true);
                let var = Self::template_arg::<bool>(args, "var")?.unwrap_or(false);
                let name = Self::template_arg::<String>(args, "name")?.unwrap_or(i.to_string());

                let mut arg_order = arg_order.lock().map_err(Self::lock_error)?;

                if arg_order.contains_key(&name) {
                    trace!("already seen {name}");
                    return Ok(json!(""));
                }
                arg_order.insert(name.clone(), i);

                let usage = Self::template_arg::<String>(args, "usage")?.unwrap_or_default();
                let help = Self::template_arg::<String>(args, "help")?;
                let help_long = Self::template_arg::<String>(args, "help_long")?;
                let help_md = Self::template_arg::<String>(args, "help_md")?;

                let var_min = Self::template_arg::<usize>(args, "var_min")?;
                let var_max = Self::template_arg::<usize>(args, "var_max")?;

                let hide = Self::template_arg::<bool>(args, "hide")?.unwrap_or(false);

                let default = Self::template_arg::<String>(args, "default")?
                    .map(|s| vec![s])
                    .unwrap_or_default();

                let choices = Self::template_arg::<Vec<String>>(args, "choices")?
                    .map(usage::SpecChoices::new);

                let env = Self::template_arg::<String>(args, "env")?;

                let help_first_line = match &help {
                    Some(h) => {
                        if h.is_empty() {
                            None
                        } else {
                            h.lines().next().map(|line| line.to_string())
                        }
                    }
                    None => None,
                };

                let mut arg = usage::SpecArg::builder().name(name.clone()).build();
                arg.usage = usage;
                arg.help_first_line = help_first_line;
                arg.help = help;
                arg.help_long = help_long;
                arg.help_md = help_md;
                arg.required = required;
                arg.var = var;
                arg.var_min = var_min;
                arg.var_max = var_max;
                arg.hide = hide;
                arg.default = default;
                arg.choices = choices;
                arg.env = env;
                arg.usage = arg.usage();

                input_args.lock().map_err(Self::lock_error)?.push(arg);
                Ok(json!(""))
            }
        });

        Self::register_template_function(&mut tera, "option", {
            let input_flags = input_flags.clone();
            move |args| {
                let name = Self::string_arg(args, "name")?;

                let short = Self::template_arg::<String>(args, "short")?
                    .map(|s| s.chars().collect())
                    .unwrap_or_default();

                let long = match Self::template_arg::<String>(args, "long")? {
                    Some(l) => l.split_whitespace().map(|s| s.to_string()).collect(),
                    None => vec![name.clone()],
                };

                let default = Self::template_arg::<String>(args, "default")?
                    .map(|s| vec![s])
                    .unwrap_or_default();

                let var = Self::template_arg::<bool>(args, "var")?.unwrap_or(false);

                let deprecated = Self::template_arg::<String>(args, "deprecated")?;
                let help = Self::template_arg::<String>(args, "help")?;
                let help_long = Self::template_arg::<String>(args, "help_long")?;
                let help_md = Self::template_arg::<String>(args, "help_md")?;

                let hide = Self::template_arg::<bool>(args, "hide")?.unwrap_or(false);

                let global = Self::template_arg::<bool>(args, "global")?.unwrap_or(false);

                let count = Self::template_arg::<bool>(args, "count")?.unwrap_or(false);

                let usage = Self::template_arg::<String>(args, "usage")?.unwrap_or_default();

                let required = Self::template_arg::<bool>(args, "required")?.unwrap_or(false);

                let negate = Self::template_arg::<String>(args, "negate")?;

                let choices = Self::template_arg::<Vec<String>>(args, "choices")?
                    .map(usage::SpecChoices::new);

                let env = Self::template_arg::<String>(args, "env")?;

                let help_first_line = match &help {
                    Some(h) => {
                        if h.is_empty() {
                            None
                        } else {
                            h.lines().next().map(|line| line.to_string())
                        }
                    }
                    None => None,
                };

                let mut flag = usage::SpecFlag::builder().name(name.clone()).build();
                flag.short = short;
                flag.long = long;
                flag.default = default;
                flag.var = var;
                flag.var_min = None;
                flag.var_max = None;
                flag.hide = hide;
                flag.global = global;
                flag.count = count;
                flag.deprecated = deprecated;
                flag.help_first_line = help_first_line;
                flag.help = help;
                flag.usage = usage;
                flag.help_long = help_long;
                flag.help_md = help_md;
                flag.required = required;
                flag.negate = negate;
                flag.env = env.clone();
                let mut value_arg = usage::SpecArg::builder().name(name.clone()).build();
                value_arg.var = var;
                value_arg.choices = choices;
                value_arg.env = env;
                flag.arg = Some(value_arg);
                flag.usage = flag.usage();

                input_flags.lock().map_err(Self::lock_error)?.push(flag);

                Ok(json!(""))
            }
        });

        Self::register_template_function(&mut tera, "flag", {
            let input_flags = input_flags.clone();
            move |args| {
                let name = Self::string_arg(args, "name")?;

                let short = Self::template_arg::<String>(args, "short")?
                    .map(|s| s.chars().collect())
                    .unwrap_or_default();

                let long = match Self::template_arg::<String>(args, "long")? {
                    Some(l) => l.split_whitespace().map(|s| s.to_string()).collect(),
                    None => vec![name.clone()],
                };

                let default = Self::template_arg::<String>(args, "default")?
                    .map(|s| vec![s])
                    .unwrap_or_default();

                let var = Self::template_arg::<bool>(args, "var")?.unwrap_or(false);

                let deprecated = Self::template_arg::<String>(args, "deprecated")?;
                let help = Self::template_arg::<String>(args, "help")?;
                let help_long = Self::template_arg::<String>(args, "help_long")?;
                let help_md = Self::template_arg::<String>(args, "help_md")?;

                let hide = Self::template_arg::<bool>(args, "hide")?.unwrap_or(false);

                let global = Self::template_arg::<bool>(args, "global")?.unwrap_or(false);

                let count = Self::template_arg::<bool>(args, "count")?.unwrap_or(false);

                let usage = Self::template_arg::<String>(args, "usage")?.unwrap_or_default();

                let required = Self::template_arg::<bool>(args, "required")?.unwrap_or(false);

                let negate = Self::template_arg::<String>(args, "negate")?;

                let choices = Self::template_arg::<Vec<String>>(args, "choices")?
                    .map(usage::SpecChoices::new);

                let env = Self::template_arg::<String>(args, "env")?;

                let help_first_line = match &help {
                    Some(h) => {
                        if h.is_empty() {
                            None
                        } else {
                            h.lines().next().map(|line| line.to_string())
                        }
                    }
                    None => None,
                };

                // Create SpecArg when any arg-level properties are set (choices, env)
                // This matches the behavior of option() which always creates SpecArg
                let arg = if choices.is_some() || env.is_some() {
                    Some({
                        let mut a = usage::SpecArg::builder().name(name.clone()).build();
                        a.var = var;
                        a.choices = choices;
                        a.env = env.clone();
                        a
                    })
                } else {
                    None
                };

                let mut flag = usage::SpecFlag::builder().name(name.clone()).build();
                flag.short = short;
                flag.long = long;
                flag.default = default;
                flag.var = var;
                flag.var_min = None;
                flag.var_max = None;
                flag.hide = hide;
                flag.global = global;
                flag.count = count;
                flag.deprecated = deprecated;
                flag.help_first_line = help_first_line;
                flag.help = help;
                flag.usage = usage;
                flag.help_long = help_long;
                flag.help_md = help_md;
                flag.required = required;
                flag.negate = negate;
                flag.env = env;
                flag.arg = arg;
                flag.usage = flag.usage();

                input_flags.lock().map_err(Self::lock_error)?.push(flag);

                Ok(json!(""))
            }
        });

        self.register_task_source_files_function(&mut tera, task);

        (tera, arg_order, input_args, input_flags)
    }

    pub(super) async fn parse_run_scripts_for_spec_only(
        &self,
        config: &Arc<Config>,
        task: &Task,
        scripts: &[String],
    ) -> Result<usage::Spec> {
        self.parse_run_scripts_for_spec_only_inner(config, task, scripts, false)
            .await
    }

    pub(super) async fn parse_run_scripts_for_preflight(
        &self,
        config: &Arc<Config>,
        task: &Task,
        scripts: &[String],
    ) -> Result<usage::Spec> {
        self.parse_run_scripts_for_spec_only_inner(config, task, scripts, true)
            .await
    }

    pub(crate) fn validate_template_syntax(&self, task: &Task, input: &str) -> Result<()> {
        let (mut tera, _, _, _) = self.setup_tera_for_spec_parsing(task);
        tera.validate_template_syntax("__mise_validate", input)
            .map_err(Self::task_script_tera_error)
    }

    async fn parse_run_scripts_for_spec_only_inner(
        &self,
        config: &Arc<Config>,
        task: &Task,
        scripts: &[String],
        preflight: bool,
    ) -> Result<usage::Spec> {
        // Preflight is part of a run, which is the consent to read what the spec includes.
        // Every other caller is looking at a task that may never have been trusted.
        let trusted = preflight || task.is_trusted(config).await;
        let usage_has_template = contains_template_syntax(&task.usage);
        let scripts_have_template = scripts
            .iter()
            .any(|script| contains_template_syntax(script));
        if !usage_has_template
            && (!scripts_have_template || Settings::get().task.disable_spec_from_run_scripts)
        {
            return parse_task_usage_field(&task.name, task.usage.trim(), trusted);
        }

        let (mut tera, arg_order, input_args, input_flags) = self.setup_tera_for_spec_parsing(task);
        let mut tera_ctx = if preflight {
            task.tera_ctx_for_usage_preflight(config)
        } else {
            task.tera_ctx_for_usage(config).await?
        };
        // First render the usage field to collect the spec
        let rendered_usage = if usage_has_template {
            Self::render_usage_with_context(&mut tera, &task.usage, &tera_ctx)?
        } else {
            task.usage.trim().to_string()
        };
        let spec_from_field: usage::Spec =
            parse_task_usage_field(&task.name, &rendered_usage, trusted)?;

        if Settings::get().task.disable_spec_from_run_scripts {
            return Ok(spec_from_field);
        }

        // Make the arg/flag names available as snake_case in the template context, using
        // default values from the spec (or sensible fallbacks when no default is provided).
        let usage_ctx = Self::make_usage_ctx_from_spec_defaults(&spec_from_field);
        tera_ctx.insert("usage", &usage_ctx);

        // Don't insert env for spec-only parsing to avoid expensive environment rendering
        // Render scripts to trigger spec collection via Tera template functions
        // (arg/option/flag), but discard the results. Ignore rendering errors since we only
        // care about collecting arg/flag definitions from the deprecated Tera syntax.
        if scripts_have_template {
            for script in scripts {
                if contains_template_syntax(script) {
                    let _ = Self::render_script_with_context(&mut tera, script, &tera_ctx);
                }
            }
        }
        let mut cmd = usage::SpecCommand::default();
        // TODO: ensure no gaps in args, e.g.: 1,2,3,4,5
        let arg_order = arg_order.lock().unwrap();
        cmd.args = input_args
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .sorted_by_key(|arg| {
                arg_order
                    .get(&arg.name)
                    .unwrap_or_else(|| panic!("missing arg order for {}", arg.name.as_str()))
            })
            .collect();
        cmd.flags = input_flags.lock().unwrap().clone();

        // Check for deprecated Tera template args usage
        Self::check_tera_args_deprecation(&task.name, &cmd.args, &cmd.flags);

        let mut spec = usage::Spec::default();
        spec.cmd = cmd;
        spec.merge(spec_from_field);

        Ok(spec)
    }

    pub(super) async fn parse_run_scripts(
        &self,
        config: &Arc<Config>,
        task: &Task,
        scripts: &[String],
        env: &EnvMap,
    ) -> Result<(Vec<String>, usage::Spec)> {
        let usage_has_template = contains_template_syntax(&task.usage);
        let scripts_have_template = scripts
            .iter()
            .any(|script| contains_template_syntax(script));
        if !usage_has_template && !scripts_have_template {
            let scripts = scripts.iter().map(|s| s.trim().to_string()).collect();
            return Ok((
                scripts,
                // running the task is the consent to read what its spec includes
                parse_task_usage_field(&task.name, task.usage.trim(), true)?,
            ));
        }

        let (mut tera, arg_order, input_args, input_flags) = self.setup_tera_for_spec_parsing(task);
        let mut tera_ctx = task.tera_ctx_for_usage(config).await?;
        self.inject_vars(&mut tera_ctx);
        tera_ctx.insert("env", &env);
        // First render the usage field to collect the spec and build a default
        // usage map, so that `{{ usage.* }}` references in run scripts do not
        // fail during this initial parsing phase (e.g. for inline tasks).
        let rendered_usage = if usage_has_template {
            Self::render_usage_with_context(&mut tera, &task.usage, &tera_ctx)?
        } else {
            task.usage.trim().to_string()
        };
        let spec_from_field: usage::Spec =
            parse_task_usage_field(&task.name, &rendered_usage, true)?;
        let usage_ctx = Self::make_usage_ctx_from_spec_defaults(&spec_from_field);
        tera_ctx.insert("usage", &usage_ctx);

        // `arg()`, `option()` and `flag()` defaults are read with the project's tools only,
        // like the `usage` field: they are also read before the task's tools are installed,
        // to pick its dependencies, `sources` and `outputs`, and every reader must get the
        // same values. When the task's tools differ from the project's, the scripts render
        // once with each: the declarations come from the render with the task's tools (the
        // branches the task runs), and the defaults from the one with the project's tools.
        let task_tools = self.extras.tools.as_ref().filter(|tools| {
            let mut with_task_tools = tera::Context::new();
            with_task_tools.insert("tools", tools);
            with_task_tools.get("tools") != tera_ctx.get("tools")
        });
        let render_all = |tera: &mut TeraEngine, tera_ctx: &tera::Context| {
            scripts
                .iter()
                .map(|s| {
                    if contains_template_syntax(s) {
                        Self::render_script_with_context(tera, s, tera_ctx)
                    } else {
                        Ok(s.trim().to_string())
                    }
                })
                .collect::<Result<Vec<String>>>()
        };

        // A spec-only render keeps no scripts, and a script that fails to render is left
        // for the run to report.
        let render_for_spec = |tera: &mut TeraEngine, tera_ctx: &tera::Context| {
            for s in scripts.iter().filter(|s| contains_template_syntax(s)) {
                if let Err(err) = Self::render_script_with_context(tera, s, tera_ctx) {
                    trace!(
                        "task {}: script not rendered for its spec: {err}",
                        task.name
                    );
                }
            }
        };

        let scripts = if let Some(task_tools) = task_tools {
            // Defaults with the project's tools; a script that cannot render without the
            // task's tools keeps the defaults of the render below.
            for s in scripts.iter().filter(|s| contains_template_syntax(s)) {
                if let Err(err) = Self::render_script_with_context(&mut tera, s, &tera_ctx) {
                    trace!(
                        "task {}: script not rendered with the project's tools: {err}",
                        task.name
                    );
                }
            }
            let project_args = std::mem::take(&mut *input_args.lock().unwrap());
            let project_flags = std::mem::take(&mut *input_flags.lock().unwrap());
            arg_order.lock().unwrap().clear();

            tera_ctx.insert("tools", task_tools);
            let (mut task_tera, task_arg_order, task_input_args, task_input_flags) =
                self.setup_tera_for_spec_parsing(task);
            let rendered = if self.spec_only {
                render_for_spec(&mut task_tera, &tera_ctx);
                vec![]
            } else {
                render_all(&mut task_tera, &tera_ctx)?
            };
            *arg_order.lock().unwrap() = std::mem::take(&mut *task_arg_order.lock().unwrap());
            let mut args = std::mem::take(&mut *task_input_args.lock().unwrap());
            for arg in &mut args {
                if let Some(p) = project_args.iter().find(|p| p.name == arg.name) {
                    arg.default = p.default.clone();
                }
            }
            let mut flags = std::mem::take(&mut *task_input_flags.lock().unwrap());
            for flag in &mut flags {
                if let Some(p) = project_flags.iter().find(|p| p.name == flag.name) {
                    flag.default = p.default.clone();
                }
            }
            *input_args.lock().unwrap() = args;
            *input_flags.lock().unwrap() = flags;
            rendered
        } else if self.spec_only {
            // Rendered only so that `arg()`, `option()` and `flag()` declare their args.
            render_for_spec(&mut tera, &tera_ctx);
            vec![]
        } else if scripts_have_template {
            render_all(&mut tera, &tera_ctx)?
        } else {
            scripts.iter().map(|s| s.trim().to_string()).collect()
        };
        let mut cmd = usage::SpecCommand::default();
        // TODO: ensure no gaps in args, e.g.: 1,2,3,4,5
        let arg_order = arg_order.lock().unwrap();
        cmd.args = input_args
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .sorted_by_key(|arg| {
                arg_order
                    .get(&arg.name)
                    .unwrap_or_else(|| panic!("missing arg order for {}", arg.name.as_str()))
            })
            .collect();
        cmd.flags = input_flags.lock().unwrap().clone();

        // Check for deprecated Tera template args usage
        Self::check_tera_args_deprecation(&task.name, &cmd.args, &cmd.flags);
        let mut spec = usage::Spec::default();
        spec.cmd = cmd;
        spec.merge(spec_from_field);

        Ok((scripts, spec))
    }

    pub(super) async fn parse_run_scripts_with_args(
        &self,
        config: &Arc<Config>,
        task: &Task,
        scripts: &[String],
        env: &EnvMap,
        args: &[String],
        spec: &usage::Spec,
    ) -> Result<Vec<String>> {
        let args = vec!["".to_string()]
            .into_iter()
            .chain(args.iter().cloned())
            .collect::<Vec<_>>();
        // Pass env vars to Parser so it can resolve env= defaults in usage specs
        // This is needed for monorepo tasks where child config env vars aren't in the process env
        let env_map: std::collections::HashMap<String, String> =
            env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let m = match usage::Parser::new(spec).with_env(env_map).parse(&args) {
            Ok(m) => m,
            Err(e) => {
                // just print exactly what usage returns so the error output isn't double-wrapped
                // this could be displaying help or a parse error
                eprintln!("{}", format!("{e}").trim_end());
                return Err(request_exit(1));
            }
        };

        let mut out: Vec<String> = vec![];
        for script in scripts {
            if !contains_template_syntax(script) {
                out.push(script.trim().to_string());
                continue;
            }
            // A template can render a shebang where the source has none, and then the shell the
            // source would run under, such as a `--shell` that cannot be parsed, is never used.
            // So it is quoted for as an unknown program, which leaves out only a value some shell
            // would quote, and its error is raised only if such a value had to go in.
            let shell = rendered_script_shell(script, task, self.run_shell.as_deref());
            let quoting = shell.as_ref().map_or(ArgQuoting::Unknown, ArgQuoting::of);
            // The values the template functions quoted for `shell`, checked once the script is
            // rendered and the shell that runs it is known.
            let quoted = Arc::new(Mutex::new(Vec::new()));
            let escape = {
                let quoted = quoted.clone();
                move |v: &usage::parse::ParseValue| {
                    quoted.lock().unwrap().push(v.clone());
                    quoting.escape(v)
                }
            };
            let mut tera = self.get_tera();
            self.register_task_source_files_function(&mut tera, task);
            Self::register_template_function(&mut tera, "arg", {
                {
                    let escape = escape.clone();
                    let usage_args = m.args.clone();
                    move |args| {
                        let seen_args = Arc::new(Mutex::new(HashSet::new()));
                        {
                            let mut seen_args = seen_args.lock().unwrap();
                            let i = Self::template_arg::<usize>(args, "i")?
                                .unwrap_or_else(|| seen_args.len());
                            let name = Self::template_arg::<String>(args, "name")?
                                .unwrap_or(i.to_string());
                            seen_args.insert(name.clone());
                            Ok(json!(
                                usage_args
                                    .iter()
                                    .find(|(arg, _)| arg.name == name)
                                    .map(|(_, value)| escape(value))
                                    .unwrap_or("".to_string())
                            ))
                        }
                    }
                }
            });
            let flag_func = {
                |default_value: String| {
                    let escape = escape.clone();
                    let usage_flags = m.flags.clone();
                    move |args: &HashMap<String, JsonValue>| {
                        let name = Self::string_arg(args, "name")?;
                        Ok(json!(
                            usage_flags
                                .iter()
                                .find(|(flag, _)| flag.name == name)
                                .map(|(_, value)| escape(value))
                                .unwrap_or(default_value.clone())
                        ))
                    }
                }
            };
            Self::register_template_function(&mut tera, "option", flag_func("".to_string()));
            Self::register_template_function(&mut tera, "flag", flag_func(false.to_string()));
            let mut tera_ctx = task.tera_ctx_for_usage(config).await?;
            self.inject_vars(&mut tera_ctx);
            self.inject_tools(&mut tera_ctx);
            tera_ctx.insert("env", &env);
            let usage_map = Self::make_usage_ctx(spec, &m);
            tera_ctx.insert("usage", &usage_map);
            let rendered = Self::render_script_with_context(&mut tera, script, &tera_ctx)?;
            // The values were quoted for the shell the source picks, before rendering. A
            // template can render a shebang where there was none, or change one, and the script
            // then runs under a shell that reads that quoting otherwise.
            let quoted = std::mem::take(&mut *quoted.lock().unwrap());
            if !quoted.is_empty() {
                let runs = rendered_script_shell(&rendered, task, self.run_shell.as_deref())?;
                let runs_quoting = ArgQuoting::of(&runs);
                if quoted.iter().any(|v| !quoting.reads_alike(runs_quoting, v)) {
                    let shell = shell?;
                    if let Some(unknown) = [&shell, &runs]
                        .into_iter()
                        .find(|shell| ArgQuoting::of(shell) == ArgQuoting::Unknown)
                    {
                        let (what, example) = if unknown.from_shebang {
                            ("shebang", "#!/usr/bin/env -S bash -e")
                        } else {
                            ("shell", "env bash -c")
                        };
                        eyre::bail!(
                            "task {}: mise cannot tell which program its {what} `{}` starts, so \
                             it cannot quote the values of arg(), option() and flag() for it. Name \
                             the program after `env` and its options, for example `{example}`.",
                            task.name,
                            unknown.words.join(" "),
                        );
                    }
                    eyre::bail!(
                        "task {}: its script renders to run under {}, but arg(), option() and \
                         flag() quoted their values for {}. Write the shebang without a template.",
                        task.name,
                        runs.name(),
                        shell.name(),
                    );
                }
            }
            out.push(rendered);
        }
        Ok(out)
    }

    /// Build the runtime template context, including typed fallbacks for omitted
    /// args/flags. The usage parser only returns supplied or explicitly defaulted
    /// values, but every template-rendering path needs the same declared keys.
    pub(crate) fn make_usage_ctx(
        spec: &usage::Spec,
        usage: &usage::parse::ParseOutput,
    ) -> HashMap<String, tera::Value> {
        let mut usage_ctx = Self::make_usage_ctx_from_spec_defaults(spec);
        // Initial rendering needs keys from every command. At runtime, defaults
        // from the selected command path must win over unselected siblings.
        for cmd in &usage.cmds {
            usage_ctx.extend(Self::make_usage_ctx_from_command_defaults(cmd));
        }

        // These values are not escaped or shell-quoted.
        let to_tera_value =
            |val: &usage::parse::ParseValue, variadic_string: bool| -> tera::Value {
                use tera::Value;
                use usage::parse::ParseValue::*;
                match val {
                    MultiBool(v) => Value::from(v.len()),
                    MultiString(v) => Value::from(v.to_vec()),
                    Bool(v) => Value::from(*v),
                    // usage-lib returns env-backed variadic values as String. Keep the
                    // structured usage map consistent with CLI and default values.
                    String(v) if variadic_string => Value::from(vec![v.clone()]),
                    String(v) => Value::from(v.clone()),
                }
            };

        // The names are converted to snake_case (hyphens become underscores).
        // For example, a flag like "--dry-run" becomes accessible as {{ usage.dry_run }}.
        for (arg, val) in &usage.args {
            let tera_val = to_tera_value(val, arg.var);
            usage_ctx.insert(arg.name.to_snake_case(), tera_val);
        }
        for (flag, val) in &usage.flags {
            let tera_val = to_tera_value(val, flag.var && flag.arg.is_some());
            usage_ctx.insert(flag.name.to_snake_case(), tera_val);
        }

        // expose selected subcommand as {{ usage.cmd }}
        if let Some(subcmd) = subcommand_name_from_parse(&usage.cmds) {
            usage_ctx.insert("cmd".to_string(), tera::Value::from(subcmd));
        }

        usage_ctx
    }

    /// Build a usage context hashmap from a `usage::Spec` using default values
    /// or sensible fallbacks. Recurses into subcommands so that `{{ usage.X }}`
    /// references don't error during the initial template render. At runtime,
    /// `make_usage_ctx` overlays these fallbacks with defaults from the selected
    /// command path and real parsed values.
    pub(super) fn make_usage_ctx_from_spec_defaults(
        spec: &usage::Spec,
    ) -> HashMap<String, tera::Value> {
        let mut usage_ctx: HashMap<String, tera::Value> = HashMap::new();

        fn collect_cmd_defaults(cmd: &usage::SpecCommand, ctx: &mut HashMap<String, tera::Value>) {
            for (name, value) in TaskScriptParser::make_usage_ctx_from_command_defaults(cmd) {
                ctx.entry(name).or_insert(value);
            }

            // SpecCommand::subcommands is an IndexMap, so iteration order is deterministic
            for subcmd in cmd.subcommands.values() {
                collect_cmd_defaults(subcmd, ctx);
            }
        }

        collect_cmd_defaults(&spec.cmd, &mut usage_ctx);

        if !spec.cmd.subcommands.is_empty() {
            usage_ctx.insert("cmd".to_string(), tera::Value::from(String::new()));
        }

        usage_ctx
    }

    fn make_usage_ctx_from_command_defaults(
        cmd: &usage::SpecCommand,
    ) -> HashMap<String, tera::Value> {
        let mut ctx = HashMap::new();
        for arg in &cmd.args {
            let name = arg.name.to_snake_case();
            let value = if arg.var {
                tera::Value::from(arg.default.clone())
            } else if let Some(default) = arg.default.first() {
                tera::Value::from(default.clone())
            } else {
                tera::Value::from(String::new())
            };
            ctx.entry(name).or_insert(value);
        }

        for flag in &cmd.flags {
            let name = flag.name.to_snake_case();
            let value = if flag.var {
                tera::Value::from(flag.default.clone())
            } else if flag.count {
                tera::Value::from(0)
            } else if flag.arg.is_some() {
                tera::Value::from(flag.default.first().cloned().unwrap_or_default())
            } else if let Some(default) = flag.default.first() {
                default
                    .parse::<bool>()
                    .map_or_else(|_| tera::Value::from(default.clone()), tera::Value::from)
            } else {
                tera::Value::from(false)
            };
            ctx.entry(name).or_insert(value);
        }
        ctx
    }
}

pub fn has_any_args_defined(spec: &usage::Spec) -> bool {
    !spec.cmd.args.is_empty() || !spec.cmd.flags.is_empty() || !spec.cmd.subcommands.is_empty()
}

/// Check if the spec has any usage directives at all (args, flags, subcommands, or metadata
/// like long_about/before_help/after_help). Used to decide whether to show usage-based help
/// vs the generic task help.
///
/// Note: before_help_long is excluded because populate_spec_metadata()
/// sets it automatically for tasks with dependencies.
pub fn has_any_usage_spec(spec: &usage::Spec) -> bool {
    has_any_args_defined(spec)
        || spec.about.is_some()
        || spec.about_long.is_some()
        || spec.about_md.is_some()
        || spec.cmd.help_long.is_some()
        || spec.cmd.help_md.is_some()
        || spec.cmd.before_help.is_some()
        || spec.cmd.after_help.is_some()
        || spec.cmd.after_help_long.is_some()
        || !spec.cmd.examples.is_empty()
        || !spec.examples.is_empty()
}

/// Extract the selected subcommand name from parsed commands.
/// `cmds[0]` is the root command; subsequent entries are subcommands.
pub(super) fn subcommand_name_from_parse(cmds: &[usage::SpecCommand]) -> Option<String> {
    if cmds.len() > 1 {
        let names: Vec<String> = cmds.iter().skip(1).map(|c| c.name.clone()).collect();
        Some(names.join(" "))
    } else {
        None
    }
}

/// The shell that reads an inline run script once it is rendered, so the one whose quoting the
/// template functions must use. It is the shell `TaskExecutor::exec_script` starts for it:
///
/// - Rendering trims the script, so a `#!` after leading whitespace is a shebang. Such a script
///   is written to an executable file. The OS runs that file under its shebang on Unix, unless
///   `use_file_shell_for_executable_tasks` is set; then, and on Windows, where the OS cannot
///   start an extensionless script, mise picks a file shell as for a file task: the task's
///   `shell`, then the shebang, then the default file shell.
/// - Any other script runs under the task's `shell`, then `mise run --shell`, then the default
///   inline shell.
///
/// The fallback shells are read only when the script needs one, so a shebang script still runs
/// when a `--shell` it does not use cannot be parsed.
fn rendered_script_shell(
    script: &str,
    task: &Task,
    run_shell: Option<&str>,
) -> Result<ScriptShell> {
    let script = script.trim_start();
    let configured = |words| ScriptShell {
        words,
        from_shebang: false,
    };
    if !script.starts_with("#!") {
        return Ok(configured(match task.shell()? {
            Some(shell) => shell,
            None => super::task_executor::inline_shell(run_shell)?,
        }));
    }
    let shebang = ScriptShell {
        words: shell_from_shebang(script).unwrap_or_default(),
        from_shebang: true,
    };
    if cfg!(unix) && !Settings::get().use_file_shell_for_executable_tasks {
        return Ok(shebang);
    }
    match task.shell()? {
        Some(shell) => Ok(configured(shell)),
        None if !shebang.words.is_empty() => Ok(shebang),
        None => Ok(configured(Settings::get().default_file_shell()?)),
    }
}

/// A shell [`rendered_script_shell`] picks, and whether the script's shebang names it or the
/// task's `shell`, `mise run --shell` or a default shell setting does.
struct ScriptShell {
    words: Vec<String>,
    from_shebang: bool,
}

impl ScriptShell {
    /// The program, for an error message: the one `env` starts when mise can tell.
    fn name(&self) -> String {
        match self.command().and_then(|shell| shell.into_iter().next()) {
            Some(program) => program,
            None if self.words.is_empty() => "no shell".into(),
            None => self.words.join(" "),
        }
    }

    /// The command this shell runs: see [`resolve_env`].
    fn command(&self) -> Option<Vec<String>> {
        let words = if self.from_shebang {
            EnvWords::Shebang
        } else {
            EnvWords::Separate
        };
        resolve_env(&self.words, words)
    }
}

/// How the template functions quote a value for the shell that reads the script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArgQuoting {
    /// mise's built-in shell, which has no `\'` outside quotes.
    BuiltinShell,
    Fish,
    Posix,
    /// A shell whose quoting mise does not know, such as `cmd`: the value goes in as it is.
    Raw,
    /// A program mise cannot name, such as the one an `env` wrapper starts after options mise
    /// does not know. It may be a shell, so only a value no shell quotes goes in.
    Unknown,
}

impl ArgQuoting {
    /// Whether `v`, quoted for `self`, reads the same in a script that `other` runs. fish and
    /// POSIX shells read their own quoting, so the quoted text has to match. How a `Raw`
    /// interpreter, such as Tcl, reads quotes is unknown, so with one on either side only a value
    /// that neither side quotes, such as `true` or a plain word, is safe. An `Unknown` program
    /// may be any of them, so only a value that none of them quotes is.
    fn reads_alike(self, other: Self, v: &usage::parse::ParseValue) -> bool {
        if self == Self::Unknown || other == Self::Unknown {
            let plain = Self::unquoted(v);
            return [Self::BuiltinShell, Self::Fish, Self::Posix, Self::Raw]
                .into_iter()
                .all(|quoting| quoting.escape(v) == plain);
        }
        if self == other {
            return true;
        }
        let (quoted, other_quoted) = (self.escape(v), other.escape(v));
        if self == Self::Raw || other == Self::Raw {
            let plain = Self::unquoted(v);
            quoted == plain && other_quoted == plain
        } else {
            quoted == other_quoted
        }
    }

    /// The words of `v` joined with spaces and no quoting.
    fn unquoted(v: &usage::parse::ParseValue) -> String {
        match v {
            usage::parse::ParseValue::MultiString(values) => values.join(" "),
            _ => v.to_string(),
        }
    }

    /// The quoting for the program `shell` runs, which for an `env` wrapper is the one `env`
    /// starts.
    fn of(shell: &ScriptShell) -> Self {
        let Some(shell) = shell.command() else {
            return Self::Unknown;
        };
        // No shell runs the script then: the executor refuses a blank `--shell`, and the kernel
        // a blank shebang.
        let Some((program, args)) = shell.split_first() else {
            return Self::Raw;
        };
        if super::builtin_shell::is_builtin_shell(program, args) {
            return Self::BuiltinShell;
        }
        match program.parse() {
            Ok(ShellType::Fish) => Self::Fish,
            Ok(ShellType::Zsh | ShellType::Bash) => Self::Posix,
            // `dash`, `ksh` and `ash` are no `ShellType`, but they read POSIX quoting too.
            _ if crate::path::is_posix_shell_program(Path::new(program)) => Self::Posix,
            _ => Self::Raw,
        }
    }

    fn escape(self, v: &usage::parse::ParseValue) -> String {
        match (self, v) {
            // fish reads `\'` and `\\` inside single quotes as escapes, so POSIX quoting, which
            // is also how usage joins these, would let a value end its own string
            (Self::Fish, usage::parse::ParseValue::MultiString(values)) => values
                .iter()
                .map(|value| crate::shell::fish_escape(value.into()))
                .join(" "),
            // usage joins these with POSIX quoting, which writes a `'` as `\'`
            (Self::BuiltinShell, usage::parse::ParseValue::MultiString(values)) => {
                super::builtin_shell::join_args(values)
            }
            // these are already escaped
            (_, usage::parse::ParseValue::MultiString(_)) => v.to_string(),
            (Self::Fish, _) => crate::shell::fish_escape(v.to_string().into()).to_string(),
            (Self::Posix, _) => shell_words::quote(&v.to_string()).to_string(),
            (Self::BuiltinShell, _) => super::builtin_shell::join_args(&[v.to_string()]),
            (Self::Raw | Self::Unknown, _) => v.to_string(),
        }
    }
}

/// The words of the shebang on the first line of `script`: the program the kernel starts and
/// its arguments. The kernel skips blanks after `#!`.
fn shell_from_shebang(script: &str) -> Option<Vec<String>> {
    let words = script
        .lines()
        .next()?
        .strip_prefix("#!")?
        .split_whitespace()
        .map(str::to_string)
        .collect_vec();
    (!words.is_empty()).then_some(words)
}

/// The command `shell` runs: `shell` itself, or for an `env` wrapper, wherever `env` is
/// installed, the command `env` starts. `None` when mise cannot tell which program that is.
pub(super) fn resolve_env(shell: &[String], words: EnvWords) -> Option<Vec<String>> {
    let mut shell = shell.to_vec();
    while shell.first().is_some_and(|program| is_env(program)) {
        shell = env_command(&shell[1..], words)?;
    }
    Some(shell)
}

/// How `env` gets the words after it, which decides which of them it may read as more than
/// they say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EnvWords {
    /// Each word is an argument of its own, as mise starts a task `shell` or `mise run --shell`:
    /// only the string of an `-S` is split, so only it is read for [`ENV_SPLIT_STRING_SYNTAX`].
    /// `env COLOR='#fff' bash -c` sets `COLOR` to `#fff` and starts bash.
    Separate,
    /// The words of a shebang, which any of may be read that way (see
    /// [`ENV_SPLIT_STRING_SYNTAX`]).
    Shebang,
}

/// Whether no shell mise knows quotes `value`, so that a shell mise cannot name reads it as it
/// is: the rule [`ArgQuoting::Unknown`] holds the template functions to.
pub(super) fn no_shell_quotes(value: &str) -> bool {
    ArgQuoting::Unknown.reads_alike(
        ArgQuoting::Unknown,
        &usage::parse::ParseValue::String(value.to_string()),
    )
}

pub(super) fn is_env(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .is_some_and(|name| name == "env" || name == "env.exe")
}

/// The characters GNU `env` reads in a `-S` string as more than themselves: quotes, `\` escapes,
/// `${NAME}` and `#` comments. Linux hands `env` all the words of a shebang as one argument, which
/// `-S` splits, so any of the words may be read that way.
const ENV_SPLIT_STRING_SYNTAX: [char; 5] = ['\'', '"', '\\', '$', '#'];

/// The next of `env`'s words, or `None` when there is none or, in a shebang, `env` may read it as
/// more than it is.
fn next_env_word(words: &mut VecDeque<String>, how: EnvWords) -> Option<String> {
    words
        .pop_front()
        .filter(|word| how == EnvWords::Separate || !word.contains(ENV_SPLIT_STRING_SYNTAX))
}

/// The command `env` runs for `args`, read as GNU `env` reads them: options up to `--` or the
/// first word that is none, where `-S STRING` puts the words of `STRING` in its place; then
/// `NAME=value` settings; then the command. `None` when mise cannot tell which program that is:
/// there is none, `env` has an option mise does not know, or a word `env` splits (any word, in a
/// shebang) may mean more than it says.
fn env_command(args: &[String], how: EnvWords) -> Option<Vec<String>> {
    let mut words: VecDeque<String> = args.iter().cloned().collect();
    let mut options = true;
    loop {
        let word = next_env_word(&mut words, how)?;
        if options && word == "--" {
            options = false;
            continue;
        }
        if options && word.starts_with('-') && word != "-" {
            let split = match word.as_str() {
                "-S" | "--split-string" => Some(next_env_word(&mut words, how)?),
                _ => word
                    .strip_prefix("--split-string=")
                    .or_else(|| word.strip_prefix("-S"))
                    .map(str::to_string),
            };
            if let Some(split) = split {
                // `env` reads this string's quotes, escapes, `${NAME}` and comments
                if split.contains(ENV_SPLIT_STRING_SYNTAX) {
                    return None;
                }
                for word in split.split_whitespace().rev() {
                    words.push_front(word.to_string());
                }
                continue;
            }
            match word.as_str() {
                "-u" | "--unset" | "-C" | "--chdir" => {
                    next_env_word(&mut words, how)?;
                }
                "-i" | "--ignore-environment" | "-0" | "--null" | "-v" | "--debug" => {}
                _ if word.starts_with("--unset=") || word.starts_with("--chdir=") => {}
                _ if word.len() > 2 && (word.starts_with("-u") || word.starts_with("-C")) => {}
                _ => return None,
            }
            continue;
        }
        // `env -` is `env -i`.
        if options && word == "-" {
            options = false;
            continue;
        }
        options = false;
        // `NAME=value`
        if word.contains('=') {
            continue;
        }
        if word.is_empty() || word.starts_with('-') || word.contains(char::is_whitespace) {
            return None;
        }
        return Some(once(word).chain(words).collect());
    }
}

/// Whether a render error is a template reading a field of `env` that the context lacks.
fn is_missing_env_field(err: &str) -> bool {
    err.contains("is not defined") && (err.contains("env.") || err.contains("env["))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    /// A `mise run --shell` that cannot be split into words on any platform. Windows reads single
    /// quotes as part of a word, so only an unmatched double quote fails everywhere.
    const UNPARSABLE_SHELL: &str = "\"";

    fn tera_v1() -> crate::test::SettingsGuard {
        let guard = crate::test::SettingsGuard::lock();
        Settings::override_with(|settings| settings.tera_v1 = Some(true)).unwrap();
        guard
    }

    #[tokio::test]
    async fn test_task_parse_arg() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec!["echo {{ arg(i=0, name='foo') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let arg0 = spec.cmd.args.first().unwrap();
        assert_eq!(arg0.name, "foo");

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &["abc".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo abc"]);
    }

    #[tokio::test]
    async fn test_task_parse_arg_quotes_for_the_shell_that_runs_the_script() {
        let _guard = crate::test::SettingsGuard::lock();
        let config = Config::get().await.unwrap();
        let script = "echo {{ arg(i=0, name='foo') }}";
        let value = [r"\'; touch injected #".to_string()];
        let fish_quoted = r"echo '\\\'; touch injected #'";
        let posix_quoted = r"echo '\'\''; touch injected #'";
        // The default inline shell is `cmd /c` on Windows, which reads no quoting the template
        // functions know, so they insert the value as it is there.
        let default_quoted = if cfg!(windows) {
            r"echo \'; touch injected #"
        } else {
            posix_quoted
        };
        let bash = "#!/usr/bin/env bash\n";
        let fish = "#!/usr/bin/env fish\n";
        // The rule is `rendered_script_shell`'s. (task shell, `mise run --shell`,
        // `use_file_shell_for_executable_tasks`, script prefix, expected)
        let cases = [
            (None, None, false, "", default_quoted),
            (None, Some("fish -c"), false, "", fish_quoted),
            (Some("bash -c"), Some("fish -c"), false, "", posix_quoted),
            (None, Some("fish -c"), false, bash, posix_quoted),
            // Rendering trims the script, so this is a shebang too.
            (
                None,
                Some("fish -c"),
                false,
                " \n#!/bin/bash\n",
                posix_quoted,
            ),
            (Some("bash -e"), None, true, fish, posix_quoted),
            (Some("fish"), None, true, bash, fish_quoted),
            (Some("dash"), None, true, bash, posix_quoted),
            (None, Some("fish -c"), true, bash, posix_quoted),
            // A `--shell` the script does not use is not read.
            (None, Some(UNPARSABLE_SHELL), false, bash, posix_quoted),
        ];
        for (task_shell, run_shell, file_shell, prefix, expected) in cases {
            Settings::override_with(|settings| {
                settings.use_file_shell_for_executable_tasks = Some(file_shell);
            })
            .unwrap();
            let task = Task {
                shell: task_shell.map(str::to_string),
                ..Default::default()
            };
            let scripts = vec![format!("{prefix}{script}")];
            let parser = TaskScriptParser::new(None).with_run_shell(run_shell.map(str::to_string));
            let (_, spec) = parser
                .parse_run_scripts(&config, &task, &scripts, &Default::default())
                .await
                .unwrap();
            let parsed = parser
                .parse_run_scripts_with_args(
                    &config,
                    &task,
                    &scripts,
                    &Default::default(),
                    &value,
                    &spec,
                )
                .await
                .unwrap();
            assert_eq!(
                parsed,
                vec![format!("{}{expected}", prefix.trim_start())],
                "task shell {task_shell:?}, --shell {run_shell:?}, file shell {file_shell}, \
                 prefix {prefix:?}"
            );
        }
        // A blank `--shell` names no shell; the executor refuses it rather than this panicking.
        let task = Task::default();
        let scripts = vec![script.to_string()];
        let parser = TaskScriptParser::new(None).with_run_shell(Some(" ".into()));
        let (_, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &value,
                &spec,
            )
            .await
            .unwrap();
    }

    /// The template functions quote for the shell the source picks, before rendering, so a
    /// shebang that only rendering makes, or changes, would run the script under a shell that
    /// reads that quoting otherwise.
    #[tokio::test]
    async fn test_task_parse_arg_refuses_a_shebang_that_changes_the_quoting() {
        let _guard = crate::test::SettingsGuard::lock();
        Settings::override_with(|settings| {
            settings.use_file_shell_for_executable_tasks = Some(false);
        })
        .unwrap();
        let config = Config::get().await.unwrap();
        let arg = "echo {{ arg(i=0, name='foo') }}";
        let value = [r"\'; touch injected #".to_string()];
        let rendered_bash = format!("{{{{ '#!/usr/bin/env bash' }}}}\n{arg}");
        let templated_bash = format!("#!/usr/bin/env {{{{ 'bash' }}}}\n{arg}");
        let static_bash = format!("#!/usr/bin/env bash\n{arg}");
        let rendered_bash_flag = "{{ '#!/usr/bin/env bash' }}\necho {{ flag(name='force') }}";
        let word = ["hello".to_string()];
        let force = ["--force".to_string()];
        let var_arg = "{{ arg(name='words', var=true) }}";
        let rendered_tcl = format!("{{{{ '#!/usr/bin/env tclsh' }}}}\nputs {var_arg}");
        let rendered_bash_words = format!("{{{{ '#!/usr/bin/env bash' }}}}\necho {var_arg}");
        let spaced = ["a b".to_string(), "c".to_string()];
        let words = ["a".to_string(), "c".to_string()];
        // (task shell, `mise run --shell`, script, args, refused)
        let cases: [(_, _, String, &[String], _); 14] = [
            // A `--shell` that cannot be parsed is not read for a script that renders a shebang,
            // where a value that no shell quotes goes in as it is.
            (
                None,
                Some(UNPARSABLE_SHELL),
                rendered_bash.clone(),
                &word,
                false,
            ),
            (
                None,
                Some(UNPARSABLE_SHELL),
                "{{ '#!/usr/bin/env bash' }}\necho hi".into(),
                &[],
                false,
            ),
            (None, Some("fish -c"), rendered_bash.clone(), &value, true),
            (
                Some("fish -c"),
                None,
                rendered_bash.clone(),
                &value,
                cfg!(unix),
            ),
            (None, Some("fish -c"), templated_bash.clone(), &value, true),
            // The same quoting either way.
            (Some("bash -c"), None, rendered_bash.clone(), &value, false),
            (None, Some("fish -c"), static_bash, &value, false),
            // No value was quoted.
            (
                None,
                Some("fish -c"),
                "{{ '#!/usr/bin/env bash' }}\necho hi".into(),
                &[],
                false,
            ),
            // A boolean flag and a plain word read the same in every shell.
            (
                None,
                Some("fish -c"),
                rendered_bash_flag.into(),
                &force,
                false,
            ),
            (None, Some("fish -c"), rendered_bash_flag.into(), &[], false),
            (None, Some("fish -c"), rendered_bash.clone(), &word, false),
            // fish and POSIX quote `a b` alike, so switching between them keeps it whole.
            (None, Some("fish -c"), rendered_bash_words, &spaced, false),
            // Tcl does not read those quotes, but takes plain words as they are.
            (None, Some("bash -c"), rendered_tcl.clone(), &spaced, true),
            (None, Some("bash -c"), rendered_tcl, &words, false),
        ];
        for (task_shell, run_shell, script, args, refused) in cases {
            let task = Task {
                name: "t".into(),
                shell: task_shell.map(str::to_string),
                ..Default::default()
            };
            let scripts = vec![script.clone()];
            let parser = TaskScriptParser::new(None).with_run_shell(run_shell.map(str::to_string));
            let (_, spec) = parser
                .parse_run_scripts(&config, &task, &scripts, &Default::default())
                .await
                .unwrap();
            let parsed = parser
                .parse_run_scripts_with_args(
                    &config,
                    &task,
                    &scripts,
                    &Default::default(),
                    args,
                    &spec,
                )
                .await;
            let case = format!("task shell {task_shell:?}, --shell {run_shell:?}, {script:?}");
            match parsed {
                Err(err) if refused => {
                    assert!(
                        format!("{err:#}").contains("Write the shebang"),
                        "{case}: {err:#}"
                    )
                }
                Err(err) => panic!("{case}: {err:#}"),
                Ok(parsed) => {
                    assert!(!refused, "{case}: {parsed:?}");
                    assert!(parsed[0].starts_with("#!/usr/bin/env "), "{case}");
                }
            }
        }
        // A value some shell quotes needs the shell the source picks, so that `--shell` is read
        // then, and its error is the one mise reports.
        let task = Task {
            name: "t".into(),
            ..Default::default()
        };
        let scripts = vec![rendered_bash];
        let parser = TaskScriptParser::new(None).with_run_shell(Some(UNPARSABLE_SHELL.into()));
        let (_, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        let err = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &value,
                &spec,
            )
            .await
            .unwrap_err();
        let parse_err = crate::path::split_shell_command(UNPARSABLE_SHELL).unwrap_err();
        assert!(
            format!("{err:#}").contains(&parse_err.to_string()),
            "{err:#}"
        );
    }

    #[test]
    fn test_shell_from_shebang_looks_past_env() {
        let words = |words: &str| Some(words.split(' ').map(str::to_string).collect_vec());
        // (shebang, the command it runs, or None when mise cannot tell which program `env` starts)
        for (shebang, expected) in [
            ("#!/usr/bin/env bash -e", words("bash -e")),
            ("#! /usr/bin/env bash -e", words("bash -e")),
            ("#!/usr/bin/env -S bash -e", words("bash -e")),
            ("#!/usr/bin/env -Sbash -e", words("bash -e")),
            ("#!/usr/bin/env -Sbash", words("bash")),
            ("#!/usr/bin/env --split-string=bash", words("bash")),
            ("#!/usr/bin/env --split-string bash", words("bash")),
            ("#!/usr/bin/env --split-string= bash", words("bash")),
            ("#!/usr/bin/env -S-i bash", words("bash")),
            ("#!/usr/bin/env -SFOO=1 bash", words("bash")),
            ("#!/usr/bin/env -u FOO bash", words("bash")),
            ("#!/usr/bin/env --unset FOO bash", words("bash")),
            ("#!/usr/bin/env -uFOO --unset=BAR bash", words("bash")),
            ("#!/usr/bin/env -C /tmp bash", words("bash")),
            ("#!/usr/bin/env --chdir=/tmp -i bash", words("bash")),
            ("#!/usr/bin/env -u X -C /tmp FOO=1 bash", words("bash")),
            ("#!/usr/bin/env -- bash", words("bash")),
            ("#!/usr/bin/env -- FOO=1 bash", words("bash")),
            ("#!/usr/bin/env -i -- bash", words("bash")),
            ("#!/usr/bin/env - bash", words("bash")),
            ("#!/usr/bin/env env bash", words("bash")),
            ("#!/bin/env -S -u FOO X=1 bash -e", words("bash -e")),
            ("#!\t/bin/bash -e", words("/bin/bash -e")),
            ("#!/usr/local/bin/tclsh", words("/usr/local/bin/tclsh")),
            ("#!/usr/bin/env", None),
            ("#!/usr/bin/env -S", None),
            ("#!/usr/bin/env -u", None),
            ("#!/usr/bin/env --frobnicate bash", None),
            ("#!/usr/bin/env -iS bash", None),
            // Options end at the first setting, so `-i` is the command.
            ("#!/usr/bin/env FOO=1 -i bash", None),
            ("#!/usr/bin/env -- -i bash", None),
            // `env -S` reads quotes, escapes, `${NAME}` and comments, which mise does not.
            ("#!/usr/bin/env -S 'FOO=1 bash'", None),
            ("#!/usr/bin/env -S -i FOO=a\\_bash tclsh", None),
            ("#!/usr/bin/env -S ${SHELL}", None),
            ("#!/usr/bin/env -S #bash tclsh", None),
        ] {
            let shell = shell_from_shebang(shebang).unwrap();
            assert_eq!(
                resolve_env(&shell, EnvWords::Shebang),
                expected,
                "{shebang}"
            );
        }
        assert_eq!(shell_from_shebang("echo hi"), None);
        assert_eq!(shell_from_shebang("#! "), None);
        let bare_env = ScriptShell {
            words: vec!["/usr/bin/env".to_string()],
            from_shebang: true,
        };
        assert_eq!(ArgQuoting::of(&bare_env), ArgQuoting::Unknown);
    }

    /// When mise starts `env` with each word as its own argument, `env` reads quotes, escapes,
    /// `${NAME}` and comments only in an `-S` string, so a setting can hold them.
    #[test]
    fn test_resolve_env_reads_split_syntax_only_where_env_splits() {
        let words = |words: &[&str]| words.iter().map(|w| w.to_string()).collect_vec();
        let bash = Some(words(&["bash", "-c"]));
        for (shell, separate, shebang) in [
            (
                words(&["env", "COLOR=#fff", "bash", "-c"]),
                bash.clone(),
                None,
            ),
            (
                words(&["env", "A=$HOME", "B=a\\b", "bash", "-c"]),
                bash.clone(),
                None,
            ),
            (
                words(&["env", "-u", "#x", "bash", "-c"]),
                bash.clone(),
                None,
            ),
            (
                words(&["env", "-S", "COLOR=x bash", "-c"]),
                bash.clone(),
                bash.clone(),
            ),
            (words(&["env", "-S", "COLOR=#fff bash", "-c"]), None, None),
            (words(&["env", "-SCOLOR=$X", "bash", "-c"]), None, None),
            (
                words(&["env", "--split-string=#", "bash", "-c"]),
                None,
                None,
            ),
        ] {
            assert_eq!(
                resolve_env(&shell, EnvWords::Separate),
                separate,
                "{shell:?}"
            );
            assert_eq!(resolve_env(&shell, EnvWords::Shebang), shebang, "{shell:?}");
        }
    }

    /// Every way to spell `env` before a shell either quotes `arg()` values for that shell or
    /// refuses them, in a shebang and in a task `shell` or `mise run --shell`. None inserts the
    /// value as it is.
    #[tokio::test]
    async fn test_task_parse_arg_never_inserts_raw_for_an_env_shell() {
        let _guard = crate::test::SettingsGuard::lock();
        Settings::override_with(|settings| {
            settings.use_file_shell_for_executable_tasks = Some(false);
        })
        .unwrap();
        let config = Config::get().await.unwrap();
        let payload = "ok; touch injected #";
        // (what follows `env`, whether a shebang quotes the value, whether a shell does)
        let env_args = [
            ("-S-i bash", true, true),
            ("-SFOO=1 bash", true, true),
            ("-- FOO=1 bash", true, true),
            // In a shebang `env -S` reads the quotes, which mise refuses. In a shell, mise's
            // splitter reads them: on Windows it groups only double quotes and keeps single ones.
            ("-S 'FOO=1 bash'", false, !cfg!(windows)),
            ("-S \"FOO=1 bash\"", false, true),
            ("-Sbash", true, true),
            // mise hands `env` the setting as one literal word; a shebang may be split by `-S`.
            ("COLOR='#fff' bash", false, true),
            ("-i -- bash", true, true),
            ("-u X -C /tmp FOO=1 bash", true, true),
            ("bash", true, true),
            ("FOO=1 -i bash", false, false),
            ("--frobnicate bash", false, false),
        ];
        // (shebang, task `shell`, `mise run --shell`, whether the value is quoted)
        let mut cases = vec![];
        for (args, in_shebang, in_shell) in env_args {
            cases.push((
                Some(format!("#!/usr/bin/env {args}")),
                None,
                None,
                in_shebang,
            ));
            let shell = format!("env {args} -c");
            cases.push((None, Some(shell.clone()), None, in_shell));
            cases.push((None, None, Some(shell), in_shell));
        }
        for (shebang, task_shell, run_shell, quotes) in cases {
            let case = format!("{shebang:?} {task_shell:?} {run_shell:?}");
            let from_shebang = shebang.is_some();
            let task = Task {
                name: "t".into(),
                shell: task_shell,
                ..Default::default()
            };
            let shebang = shebang.map(|s| format!("{s}\n")).unwrap_or_default();
            let scripts = vec![format!("{shebang}echo {{{{ arg(name='foo') }}}}")];
            let parser = TaskScriptParser::new(None).with_run_shell(run_shell);
            let (_, spec) = parser
                .parse_run_scripts(&config, &task, &scripts, &Default::default())
                .await
                .unwrap();
            let parsed = parser
                .parse_run_scripts_with_args(
                    &config,
                    &task,
                    &scripts,
                    &Default::default(),
                    &[payload.to_string()],
                    &spec,
                )
                .await;
            match parsed {
                Ok(parsed) if quotes => assert_eq!(
                    parsed[0],
                    format!("{shebang}echo 'ok; touch injected #'"),
                    "{case}"
                ),
                Err(err) if !quotes => {
                    let what = if from_shebang { "shebang" } else { "shell" };
                    let err = format!("{err:#}");
                    assert!(
                        err.contains(&format!("cannot tell which program its {what} `")),
                        "{case}: {err}"
                    );
                }
                parsed => panic!("{case}: {parsed:?}"),
            }
        }
    }

    /// The values are quoted for the shell `env` starts, however the shebang spells it. When mise
    /// cannot tell which program that is, a value that needs quoting is refused.
    #[tokio::test]
    async fn test_task_parse_arg_quotes_for_the_shell_env_starts() {
        let _guard = crate::test::SettingsGuard::lock();
        Settings::override_with(|settings| {
            settings.use_file_shell_for_executable_tasks = Some(false);
        })
        .unwrap();
        let config = Config::get().await.unwrap();
        let task = Task {
            name: "t".into(),
            ..Default::default()
        };
        let payload = "ok; touch injected #";
        let quoted = Some("'ok; touch injected #'");
        // (shebang, value, what goes in, or None when the task is refused)
        for (shebang, value, expected) in [
            ("#! /usr/bin/env bash", payload, quoted),
            ("#!/bin/env bash", payload, quoted),
            ("#!/usr/bin/env -S bash -e", payload, quoted),
            ("#!/usr/bin/env -Sbash -e", payload, quoted),
            ("#!/usr/bin/env -Sbash", payload, quoted),
            ("#!/usr/bin/env --split-string=bash", payload, quoted),
            ("#!/usr/bin/env -u FOO bash", payload, quoted),
            ("#!/usr/bin/env -C /tmp bash", payload, quoted),
            ("#!/usr/bin/env --frobnicate bash", payload, None),
            ("#!/usr/bin/env", payload, None),
            ("#!/usr/bin/env --frobnicate bash", "ok", Some("ok")),
        ] {
            let value = [value.to_string()];
            let scripts = vec![format!("{shebang}\necho {{{{ arg(name='foo') }}}}")];
            let parser = TaskScriptParser::new(None);
            let (_, spec) = parser
                .parse_run_scripts(&config, &task, &scripts, &Default::default())
                .await
                .unwrap();
            let parsed = parser
                .parse_run_scripts_with_args(
                    &config,
                    &task,
                    &scripts,
                    &Default::default(),
                    &value,
                    &spec,
                )
                .await;
            match (parsed, expected) {
                (Ok(parsed), Some(expected)) => {
                    assert_eq!(
                        parsed[0],
                        format!("{shebang}\necho {expected}"),
                        "{shebang}"
                    )
                }
                (Err(err), None) => assert!(
                    format!("{err:#}").contains("cannot tell which program"),
                    "{shebang}: {err:#}"
                ),
                (parsed, _) => panic!("{shebang} with {value:?}: {parsed:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_task_parse_arg_rejects_negative_numeric_arguments() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);

        for argument in ["i", "var_min", "var_max"] {
            let scripts = vec![format!("echo {{{{ arg(name='foo', {argument}=-1) }}}}")];
            let error = parser
                .parse_run_scripts(&config, &task, &scripts, &Default::default())
                .await
                .unwrap_err();

            let message = format!("{error:#}");
            assert!(
                message.contains(&format!("invalid `{argument}` argument")),
                "unexpected error for {argument}: {message}"
            );
        }

        let scripts = vec!["echo {{ arg(i=-1) }}".to_string()];
        let error = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &[],
                &usage::Spec::default(),
            )
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("invalid `i` argument"),
            "unexpected rendering error: {message}"
        );
    }

    #[tokio::test]
    async fn test_task_parse_multi_use_arg() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec![
            "echo {{ arg(name='foo') }}; echo {{ arg(name='bar') }}; echo {{ arg(name='foo') }}"
                .to_string(),
        ];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo ; echo ; echo "]);
        let arg0 = spec.cmd.args.first().unwrap();
        let arg1 = spec.cmd.args.get(1).unwrap();
        assert_eq!(arg0.name, "foo");
        assert_eq!(arg1.name, "bar");
        assert_eq!(spec.cmd.args.len(), 2);

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &["abc".to_string(), "def".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo abc; echo def; echo abc"]);
    }

    #[tokio::test]
    async fn test_task_parse_arg_var() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec!["echo {{ arg(var=true) }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let arg0 = spec.cmd.args.first().unwrap();
        assert_eq!(arg0.name, "0");

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &["abc".to_string(), "def".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo abc def"]);
    }

    #[tokio::test]
    async fn test_task_parse_flag() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec!["echo {{ flag(name='foo') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let flag = spec.cmd.flags.iter().find(|f| &f.name == "foo").unwrap();
        assert_eq!(&flag.name, "foo");

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &["--foo".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo true"]);

        let scripts = vec!["echo {{ flag(name='foo') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let parsed_scripts = parser
            .parse_run_scripts_with_args(&config, &task, &scripts, &Default::default(), &[], &spec)
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo false"]);
    }

    #[tokio::test]
    async fn test_task_parse_option() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec!["echo {{ option(name='foo') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let option = spec.cmd.flags.iter().find(|f| &f.name == "foo").unwrap();
        assert_eq!(&option.name, "foo");

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &["--foo".to_string(), "abc".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo abc"]);

        let parsed_scripts = parser
            .parse_run_scripts_with_args(&config, &task, &scripts, &Default::default(), &[], &spec)
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
    }

    #[tokio::test]
    async fn test_task_nested_template() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts =
            vec!["echo {% if flag(name=env.FLAG_NAME) == 'true' %}TRUE{% endif %}".to_string()];
        let env = EnvMap::from_iter(vec![("FLAG_NAME".to_string(), "foo".to_string())]);
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &env)
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let flag = spec.cmd.flags.first().unwrap();
        assert_eq!(&flag.name, "foo");

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &env,
                &["--foo".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo TRUE"]);
    }

    #[tokio::test]
    async fn test_task_parse_empty_help() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);

        // Test with empty help string for arg
        let scripts = vec!["echo {{ arg(name='foo', help='') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let arg = spec.cmd.args.first().unwrap();
        assert_eq!(arg.name, "foo");
        assert_eq!(arg.help, Some("".to_string()));
        assert_eq!(arg.help_first_line, None);

        // Test with empty help string for option
        let scripts = vec!["echo {{ option(name='bar', help='') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let option = spec.cmd.flags.iter().find(|f| &f.name == "bar").unwrap();
        assert_eq!(&option.name, "bar");
        assert_eq!(option.help, Some("".to_string()));
        assert_eq!(option.help_first_line, None);

        // Test with empty help string for flag
        let scripts = vec!["echo {{ flag(name='baz', help='') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let flag = spec.cmd.flags.iter().find(|f| &f.name == "baz").unwrap();
        assert_eq!(&flag.name, "baz");
        assert_eq!(flag.help, Some("".to_string()));
        assert_eq!(flag.help_first_line, None);
    }

    #[tokio::test]
    async fn test_task_parse_option_env() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec!["echo {{ option(name='profile', env='BUILD_PROFILE') }}".to_string()];
        let (parsed_scripts, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo "]);
        let option = spec
            .cmd
            .flags
            .iter()
            .find(|f| &f.name == "profile")
            .unwrap();
        assert_eq!(&option.name, "profile");
        assert_eq!(option.env, Some("BUILD_PROFILE".to_string()));
        // Verify the nested SpecArg also has the env field set
        let arg = option.arg.as_ref().unwrap();
        assert_eq!(arg.env, Some("BUILD_PROFILE".to_string()));
    }

    #[tokio::test]
    async fn test_task_template_tera_contrib_helpers() {
        let config = Config::get().await.unwrap();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec!["echo {{ now() | date(format='%Y') }}".to_string()];
        let (parsed_scripts, _) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        let year = parsed_scripts[0].strip_prefix("echo ").unwrap();
        assert_eq!(year.len(), 4);
        assert!(year.chars().all(|c| c.is_ascii_digit()));
    }

    #[tokio::test]
    async fn test_task_template_uses_tera_v1_when_enabled() {
        let config = Config::get().await.unwrap();
        let _guard = tera_v1();
        let task = Task::default();
        let parser = TaskScriptParser::new(None);
        let scripts = vec![
            "{% macro greet(name) %}hi {{ name }}{% endmacro %}echo {{ self::greet(name=arg(name='name', default='mise')) }} {{ now(timestamp=true) }}"
                .to_string(),
        ];
        let (_, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        let parsed_scripts = parser
            .parse_run_scripts_with_args(&config, &task, &scripts, &Default::default(), &[], &spec)
            .await
            .unwrap();
        let (greeting, timestamp) = parsed_scripts[0].rsplit_once(' ').unwrap();
        assert_eq!(greeting, "echo hi mise");
        assert!(timestamp.chars().all(|c| c.is_ascii_digit()));
    }

    #[tokio::test]
    async fn test_task_parse_task_source_files() {
        // A source that reaches the filesystem comes back with the platform separator, so its
        // expectation has to follow. A source containing template syntax never reaches the
        // filesystem -- it is passed through verbatim, keeping whatever the user wrote -- so
        // `native` must not be applied to it, or the expectation rewrites a template instead
        // of a path.
        fn native(expected: &str) -> String {
            match cfg!(windows) {
                true => expected.replace('/', "\\"),
                false => expected.to_string(),
            }
        }

        let cases: Vec<(&[&str], &str, String)> = vec![
            (&[], "echo {{ task_source_files() }}", native("echo []")),
            (
                &["**/filetask"],
                "echo {{ task_source_files() | first }}",
                native("echo .mise/tasks/filetask"), // created by constructor in `src/test.rs`, guaranteed to exist
            ),
            (
                &["nonexistent/*.xyz"],
                "echo {{ task_source_files() }}",
                native("echo []"),
            ),
            (
                &["../.test-tool-versions"],
                "echo {{ task_source_files() | first }}",
                native("echo ../.test-tool-versions"),
            ),
            (
                &[concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")],
                "echo {{ task_source_files() | first }}",
                native(concat!("echo ", env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")),
            ),
            (
                &["{{ env.HOME }}/file.txt", "src/*.rs"],
                "echo {{ task_source_files() | first }}",
                "echo {{ env.HOME }}/file.txt".to_string(),
            ),
            (
                &["[invalid"],
                "echo {{ task_source_files() | first }}",
                native("echo [invalid"),
            ),
            (
                &[
                    concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"),
                ],
                "{% for file in task_source_files() %}echo {{ file }}; {% endfor %}",
                native(concat!(
                    "echo ",
                    env!("CARGO_MANIFEST_DIR"),
                    "/Cargo.toml; echo ",
                    env!("CARGO_MANIFEST_DIR"),
                    "/README.md; ",
                )),
            ),
            // `!` excludes a previously matched file
            (
                &["**/filetask", "!**/filetask"],
                "echo {{ task_source_files() }}",
                native("echo []"),
            ),
        ];

        for (sources, template, expected) in &cases {
            let (sources, template) = (*sources, *template);

            let (mut task, scripts, parser, config) = (
                Task::default(),
                vec![template.into()],
                TaskScriptParser::new(None),
                Config::get().await.unwrap(),
            );

            task.sources = sources.iter().map(ToString::to_string).collect();

            let (parsed, _) = parser
                .parse_run_scripts(&config, &task, &scripts, &Default::default())
                .await
                .unwrap();

            assert_eq!(parsed, vec![expected.clone()]);
        }
    }

    #[tokio::test]
    async fn test_task_source_files_resolves_relative_to_parser_dir() {
        let config = Config::get().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project[1]");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("input.txt"), "test").unwrap();
        std::fs::write(root.join("config.txt"), "test").unwrap();
        let task = Task {
            sources: vec!["{input,config}.txt".to_string(), "!config.txt".to_string()],
            ..Default::default()
        };
        let parser = TaskScriptParser::new(Some(root));
        let scripts = vec!["echo {{ task_source_files() | join(sep=' ') }}".to_string()];

        let (parsed, _) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();

        assert_eq!(parsed, vec!["echo input.txt"]);
    }

    /// `only_changed=true` compares each source against the marker mise writes
    /// when a task's work is done. These tests place that marker by hand and
    /// drive the parser directly, so the comparison is exercised without
    /// running a task.
    struct ChangedSinceFixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        marker: PathBuf,
        task: Task,
    }

    /// Two sources, one written before the last successful run and one after.
    fn changed_since_fixture() -> ChangedSinceFixture {
        // Fixed timestamps rather than `now`, so the test does not depend on
        // filesystem timestamp granularity or on how long it takes to run.
        const BASELINE: i64 = 1_700_000_000;

        fn set_mtime(path: &Path, secs: i64) {
            let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs.unsigned_abs());
            crate::file::set_times(path, None, Some(mtime)).unwrap();
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let marker = root.join("last-success");

        for (name, mtime) in [("stale.txt", BASELINE - 60), ("fresh.txt", BASELINE + 60)] {
            let path = root.join(name);
            std::fs::write(&path, "x").unwrap();
            set_mtime(&path, mtime);
        }
        std::fs::write(&marker, "source-hash").unwrap();
        set_mtime(&marker, BASELINE);

        ChangedSinceFixture {
            _temp: temp,
            root,
            marker,
            // Listed as literal patterns so the resolved order follows the
            // declaration order and does not depend on directory iteration.
            task: Task {
                sources: vec!["stale.txt".to_string(), "fresh.txt".to_string()],
                ..Default::default()
            },
        }
    }

    async fn render_sources(parser: TaskScriptParser, task: &Task, template: &str) -> String {
        let config = Config::get().await.unwrap();
        let scripts = vec![template.to_string()];
        let (parsed, _) = parser
            .parse_run_scripts(&config, task, &scripts, &Default::default())
            .await
            .unwrap();
        parsed.into_iter().next().unwrap()
    }

    const ONLY_CHANGED: &str = "echo {{ task_source_files(only_changed=true) | join(sep=' ') }}";
    const ALL_SOURCES: &str = "echo {{ task_source_files() | join(sep=' ') }}";

    #[tokio::test]
    async fn only_changed_returns_the_sources_touched_since_the_last_success() {
        let f = changed_since_fixture();
        let parser = TaskScriptParser::new(Some(f.root.clone())).with_baseline(f.marker.clone());

        let rendered = render_sources(parser, &f.task, ONLY_CHANGED).await;

        assert_eq!(rendered, "echo fresh.txt");
    }

    #[tokio::test]
    async fn only_changed_reports_every_source_when_the_task_has_never_succeeded() {
        let f = changed_since_fixture();
        // A task that has not completed successfully has no marker, and every
        // one of its sources is still outstanding work.
        let parser = TaskScriptParser::new(Some(f.root.clone()))
            .with_baseline(f.root.join("no-such-marker"));

        let rendered = render_sources(parser, &f.task, ONLY_CHANGED).await;

        assert_eq!(rendered, "echo stale.txt fresh.txt");
    }

    /// A task can run for a reason the baseline knows nothing about — `--force`,
    /// a dependency that did work, an output deleted while the sources stood
    /// still. Filtering then leaves nothing, and a task handed no files does
    /// none of the work it was run to do, so the whole set goes back in.
    #[tokio::test]
    async fn only_changed_reports_every_source_when_the_baseline_explains_none_of_them() {
        let f = changed_since_fixture();
        // Written after both sources, so neither counts as outstanding.
        let after_both =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + 120);
        crate::file::set_times(&f.marker, None, Some(after_both)).unwrap();
        let parser = TaskScriptParser::new(Some(f.root.clone())).with_baseline(f.marker.clone());

        let rendered = render_sources(parser, &f.task, ONLY_CHANGED).await;

        assert_eq!(rendered, "echo stale.txt fresh.txt");
    }

    /// A source still holding template syntax is passed through verbatim rather
    /// than resolved, so the baseline never measures it. It is not a changed
    /// source — counting it as one would suppress the reinstatement and hand a
    /// `--force` run a single unrendered string in place of every file it asked
    /// for.
    ///
    /// It is also the only thing that can sit between two held-back sources, so
    /// this is where declaration order is at stake: reinstating by appending put
    /// the pass-through in front of files declared before it.
    #[tokio::test]
    async fn a_pass_through_source_does_not_stand_in_for_a_changed_one() {
        let f = changed_since_fixture();
        let after_both =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + 120);
        crate::file::set_times(&f.marker, None, Some(after_both)).unwrap();
        let task = Task {
            sources: vec![
                "stale.txt".to_string(),
                "{{ config_root }}/generated.txt".to_string(),
                "fresh.txt".to_string(),
            ],
            ..Default::default()
        };
        let parser = TaskScriptParser::new(Some(f.root.clone())).with_baseline(f.marker.clone());

        let rendered = render_sources(parser, &task, ONLY_CHANGED).await;

        assert_eq!(
            rendered,
            "echo stale.txt {{ config_root }}/generated.txt fresh.txt"
        );
    }

    /// And the other way round: when something does get through, the held-back
    /// slots come out without disturbing what is left.
    #[tokio::test]
    async fn dropping_held_back_sources_leaves_the_rest_in_order() {
        let f = changed_since_fixture();
        let task = Task {
            sources: vec![
                "stale.txt".to_string(),
                "{{ config_root }}/generated.txt".to_string(),
                "fresh.txt".to_string(),
            ],
            ..Default::default()
        };
        let parser = TaskScriptParser::new(Some(f.root.clone())).with_baseline(f.marker.clone());

        let rendered = render_sources(parser, &task, ONLY_CHANGED).await;

        assert_eq!(rendered, "echo {{ config_root }}/generated.txt fresh.txt");
    }

    #[tokio::test]
    async fn a_call_without_only_changed_is_unaffected_by_the_baseline() {
        let f = changed_since_fixture();
        let parser = TaskScriptParser::new(Some(f.root.clone())).with_baseline(f.marker.clone());

        let rendered = render_sources(parser, &f.task, ALL_SOURCES).await;

        assert_eq!(rendered, "echo stale.txt fresh.txt");
    }

    #[tokio::test]
    async fn test_task_source_files_preserves_invalid_brace_glob_once() {
        let config = Config::get().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let task = Task {
            sources: vec!["{a,b}/[invalid".to_string()],
            ..Default::default()
        };
        let parser = TaskScriptParser::new(Some(temp.path().to_path_buf()));
        let scripts = vec!["echo {{ task_source_files() | join(sep=' ') }}".to_string()];

        let (parsed, _) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();

        assert_eq!(parsed, vec!["echo {a,b}/[invalid"]);
    }

    #[tokio::test]
    async fn test_task_source_files_with_usage_args() {
        let config = Config::get().await.unwrap();
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let task = Task {
            usage: r#"arg "[files]" var=#true"#.to_string(),
            sources: vec![source.to_string_lossy().to_string()],
            ..Default::default()
        };
        let parser = TaskScriptParser::new(None);
        let scripts = vec![
            "{% if usage.files %}echo {{ usage.files | join(sep=' ') }}{% else %}echo {{ task_source_files() | join(sep=' ') }}{% endif %}".to_string(),
        ];
        let (_, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();

        let parsed = parser
            .parse_run_scripts_with_args(&config, &task, &scripts, &Default::default(), &[], &spec)
            .await
            .unwrap();
        assert_eq!(parsed, vec![format!("echo {}", source.display())]);

        let parsed = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &["mise.toml".to_string()],
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed, vec!["echo mise.toml"]);
    }

    #[tokio::test]
    async fn test_task_usage_hashmap() {
        let task = Task::default();
        let parser = TaskScriptParser::new(None);

        // Manually construct a spec with one arg ("foo") and one flag ("bar")
        // so this test does not rely on run-script parsing.
        let mut cmd = usage::SpecCommand::default();
        cmd.args.push(usage::SpecArg::builder().name("foo").build());
        // Ensure the flag is recognized as `--bar` by the usage parser
        cmd.flags
            .push(usage::SpecFlag::builder().name("bar").long("bar").build());
        let mut spec = usage::Spec::default();
        spec.cmd = cmd;

        let config = Config::get().await.unwrap();

        // Now test that the usage hashmap is accessible in templates when values are provided
        let scripts_with_usage = vec!["echo arg:{{ usage.foo }} flag:{{ usage.bar }}".to_string()];

        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts_with_usage,
                &Default::default(),
                &["test_value".to_string(), "--bar".to_string()],
                &spec,
            )
            .await
            .unwrap();

        // The usage hashmap should contain the parsed values
        // For a string arg, it should be "test_value"
        // For a bool flag, it should be "true"
        assert_eq!(parsed_scripts, vec!["echo arg:test_value flag:true"]);

        // Test without the flag – usage.foo should still be available, but usage.bar
        // should be undefined (accessing it in the template would error), so we only
        // reference usage.foo here.
        let scripts_with_usage_arg_only = vec!["echo arg:{{ usage.foo }}".to_string()];
        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts_with_usage_arg_only,
                &Default::default(),
                &["test_value2".to_string()],
                &spec,
            )
            .await
            .unwrap();

        assert_eq!(parsed_scripts, vec!["echo arg:test_value2"]);

        // flag defaults to false when not provided
        let scripts_with_missing_flag = vec!["echo flag:{{ usage.bar }}".to_string()];
        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts_with_missing_flag,
                &Default::default(),
                &["only_arg_value".to_string()], // no --bar flag provided
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(parsed_scripts, vec!["echo flag:false"]);
    }

    #[tokio::test]
    async fn test_task_usage_multistring() {
        let task = Task::default();
        let parser = TaskScriptParser::new(None);

        // Manually construct a spec with a var=true arg so usage-lib will produce a MultiString value
        let mut cmd = usage::SpecCommand::default();
        cmd.args
            .push(usage::SpecArg::builder().name("tags").var(true).build());
        let mut spec = usage::Spec::default();
        spec.cmd = cmd;

        let config = Config::get().await.unwrap();

        // The script only uses the usage map, it does not rely on run-script parsing to build the spec
        let scripts_with_usage = vec![
            "echo count={{ usage.tags | length }} first={{ usage.tags[0] }} second={{ usage.tags[1] }}"
                .to_string(),
        ];
        let parsed_scripts = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts_with_usage,
                &Default::default(),
                &["one".to_string(), "two".to_string()],
                &spec,
            )
            .await
            .unwrap();

        assert_eq!(
            parsed_scripts,
            vec!["echo count=2 first=one second=two"],
            "expected MultiString arg to be exposed as an array in the usage map"
        );
    }

    /// Parse a usage spec and render a template with the given args.
    async fn render_usage(usage_kdl: &str, template: &str, args: &[&str]) -> String {
        let config = Config::get().await.unwrap();
        let task = Task {
            usage: usage_kdl.to_string(),
            ..Default::default()
        };
        let parser = TaskScriptParser::new(None);
        let scripts = vec![template.to_string()];
        let (_, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, &Default::default())
            .await
            .unwrap();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let parsed = parser
            .parse_run_scripts_with_args(
                &config,
                &task,
                &scripts,
                &Default::default(),
                &args,
                &spec,
            )
            .await
            .unwrap();
        parsed.into_iter().next().unwrap()
    }

    /// Same as `render_usage` but with a custom env map.
    async fn render_usage_with_env(
        usage_kdl: &str,
        template: &str,
        args: &[&str],
        env: &EnvMap,
    ) -> String {
        let config = Config::get().await.unwrap();
        let task = Task {
            usage: usage_kdl.to_string(),
            ..Default::default()
        };
        let parser = TaskScriptParser::new(None);
        let scripts = vec![template.to_string()];
        let (_, spec) = parser
            .parse_run_scripts(&config, &task, &scripts, env)
            .await
            .unwrap();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parser
            .parse_run_scripts_with_args(&config, &task, &scripts, env, &args, &spec)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    }

    #[tokio::test]
    async fn test_usage_arg_renders() {
        // Required arg
        assert_eq!(
            render_usage(r#"arg "<file>""#, "echo {{ usage.file }}", &["test.txt"]).await,
            "echo test.txt"
        );
        // Multiple args
        assert_eq!(
            render_usage(
                "arg \"<src>\"\narg \"<dst>\"",
                "echo {{ usage.src }} {{ usage.dst }}",
                &["a", "b"]
            )
            .await,
            "echo a b"
        );
        // Default value
        assert_eq!(
            render_usage(
                r#"arg "<file>" default="f.txt""#,
                "echo {{ usage.file }}",
                &[]
            )
            .await,
            "echo f.txt"
        );
        assert_eq!(
            render_usage(
                r#"arg "<file>" default="f.txt""#,
                "echo {{ usage.file }}",
                &["o.txt"]
            )
            .await,
            "echo o.txt"
        );
        // Variadic
        assert_eq!(
            render_usage(
                r#"arg "<file>" var=#true"#,
                "echo {{ usage.file | join(sep=' ') }}",
                &["a", "b", "c"]
            )
            .await,
            "echo a b c"
        );
        // Double-dash required
        assert_eq!(
            render_usage(
                r#"arg "<file>" double_dash="required""#,
                "echo {{ usage.file }}",
                &["--", "f.txt"]
            )
            .await,
            "echo f.txt"
        );
    }

    #[tokio::test]
    async fn test_usage_arg_defaults_for_unprovided() {
        // Optional arg defaults to empty string (not an error)
        assert_eq!(
            render_usage(r#"arg "[file]""#, "echo '{{ usage.file }}'", &[]).await,
            "echo ''"
        );
        assert_eq!(
            render_usage(r#"arg "[file]""#, "echo '{{ usage.file }}'", &["x"]).await,
            "echo 'x'"
        );
        // Variadic optional defaults to empty array
        assert_eq!(
            render_usage(
                r#"arg "[file]" var=#true"#,
                "echo {{ usage.file | length }}",
                &[]
            )
            .await,
            "echo 0"
        );
    }

    #[tokio::test]
    async fn test_usage_arg_env() {
        let env = EnvMap::from_iter(vec![("MY_FILE".to_string(), "env.txt".to_string())]);
        assert_eq!(
            render_usage_with_env(
                r#"arg "<file>" env="MY_FILE""#,
                "echo {{ usage.file }}",
                &[],
                &env
            )
            .await,
            "echo env.txt"
        );
    }

    #[tokio::test]
    async fn test_usage_variadic_arg_env() {
        let env = EnvMap::from_iter(vec![("NODENAMES".to_string(), "foo bar baz".to_string())]);
        let usage = r#"arg "<nodenames>" var=#true env="NODENAMES""#;
        let template = "echo {{ usage.nodenames | length }}:{{ usage.nodenames | join(sep='::') }}";

        assert_eq!(
            render_usage_with_env(usage, template, &[], &env).await,
            "echo 1:foo bar baz"
        );
        assert_eq!(
            render_usage_with_env(usage, template, &["one", "two"], &env).await,
            "echo 2:one::two"
        );

        let spec: usage::Spec = usage.parse().unwrap();
        let env_map = HashMap::from_iter(env);
        let parsed = usage::Parser::new(&spec)
            .with_env(env_map)
            .parse(&[String::new()])
            .unwrap();
        let usage_ctx = TaskScriptParser::make_usage_ctx(&spec, &parsed);
        assert_eq!(
            usage_ctx["nodenames"].as_array().unwrap()[0],
            tera::Value::from("foo bar baz")
        );
    }

    #[test]
    fn test_usage_ctx_omitted_values() {
        let spec: usage::Spec = r#"
arg "[filter]"
arg "[files]" var=#true
flag "--release"
flag "--output-file <file>"
flag "-v --verbose" count=#true
flag "--tag <tag>" var=#true
"#
        .parse()
        .unwrap();
        let parsed = usage::Parser::new(&spec).parse(&[String::new()]).unwrap();
        let ctx = TaskScriptParser::make_usage_ctx(&spec, &parsed);

        assert_eq!(ctx["filter"], tera::Value::from(""));
        assert!(ctx["files"].as_array().unwrap().is_empty());
        assert_eq!(ctx["release"], tera::Value::from(false));
        assert_eq!(ctx["output_file"], tera::Value::from(""));
        assert_eq!(ctx["verbose"], tera::Value::from(0));
        assert!(ctx["tag"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_usage_ctx_selected_subcommand_defaults() {
        let spec: usage::Spec = r#"
flag "--global"
cmd "publish" {
    flag "--release" default=#true
    flag "--output <file>" default="dist"
    flag "--tag <tag>" var=#true default="stable"
    arg "[filter]" default="all"
}
cmd "check" {
    alias "c"
    flag "--release"
    flag "--output <file>"
    flag "--tag <tag>" var=#true
    arg "[filter]"
}
"#
        .parse()
        .unwrap();
        for name in ["check", "c"] {
            let parsed = usage::Parser::new(&spec)
                .parse(&[String::new(), name.to_string()])
                .unwrap();
            let ctx = TaskScriptParser::make_usage_ctx(&spec, &parsed);
            assert_eq!(ctx["global"], tera::Value::from(false));
            assert_eq!(ctx["release"], tera::Value::from(false));
            assert_eq!(ctx["output"], tera::Value::from(""));
            assert!(ctx["tag"].as_array().unwrap().is_empty());
            assert_eq!(ctx["filter"], tera::Value::from(""));
        }
    }

    #[test]
    fn test_usage_ctx_nested_subcommand_fallback_types() {
        let spec: usage::Spec = r#"
cmd "parent" {
    flag "--mode"
    cmd "first" {
        flag "--mode <mode>" default="release"
    }
    cmd "second" {
        flag "--mode" count=#true
    }
}
"#
        .parse()
        .unwrap();
        for (args, expected) in [
            (vec!["", "parent"], tera::Value::from(false)),
            (vec!["", "parent", "first"], tera::Value::from("release")),
            (vec!["", "parent", "second"], tera::Value::from(0)),
            (vec!["", "parent", "second", "--mode"], tera::Value::from(1)),
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            let parsed = usage::Parser::new(&spec).parse(&args).unwrap();
            let ctx = TaskScriptParser::make_usage_ctx(&spec, &parsed);
            assert_eq!(ctx["mode"], expected);
        }
    }

    #[tokio::test]
    async fn test_usage_flag_renders() {
        // Short + long with value
        assert_eq!(
            render_usage(
                r#"flag "-u --user <user>""#,
                "echo {{ usage.user }}",
                &["--user", "alice"]
            )
            .await,
            "echo alice"
        );
        assert_eq!(
            render_usage(
                r#"flag "-u --user <user>""#,
                "echo {{ usage.user }}",
                &["-u", "bob"]
            )
            .await,
            "echo bob"
        );
        // Value flags use a string placeholder during the initial template render.
        assert_eq!(
            render_usage(
                r#"flag "-f --file <file>""#,
                "echo {{ usage.file | dirname }}",
                &["--file", "data/cmp.csv"]
            )
            .await,
            "echo data"
        );
        // Default value
        assert_eq!(
            render_usage(
                r#"flag "--file <file>" default="f.txt""#,
                "echo {{ usage.file }}",
                &[]
            )
            .await,
            "echo f.txt"
        );
        // Boolean default true
        assert_eq!(
            render_usage(
                r#"flag "--color" default=#true"#,
                "echo {{ usage.color }}",
                &[]
            )
            .await,
            "echo true"
        );
        // Choices
        assert_eq!(
            render_usage(
                "flag \"--shell <shell>\" {\n    choices \"bash\" \"zsh\" \"fish\"\n}",
                "echo {{ usage.shell }}",
                &["--shell", "zsh"]
            )
            .await,
            "echo zsh"
        );
        // Variadic flag
        assert_eq!(
            render_usage(
                r#"flag "--include <pattern>" var=#true"#,
                "echo {{ usage.include | join(sep=',') }}",
                &["--include", "*.rs", "--include", "*.toml"]
            )
            .await,
            "echo *.rs,*.toml"
        );
        // Negate flag
        assert_eq!(
            render_usage(
                r#"flag "--color" negate="--no-color" default=#true"#,
                "echo {{ usage.color }}",
                &[]
            )
            .await,
            "echo true"
        );
        assert_eq!(
            render_usage(
                r#"flag "--color" negate="--no-color" default=#true"#,
                "echo {{ usage.color }}",
                &["--no-color"]
            )
            .await,
            "echo false"
        );
        // Hyphenated -> snake_case
        assert_eq!(
            render_usage(
                r#"flag "--dry-run""#,
                "echo {{ usage.dry_run }}",
                &["--dry-run"]
            )
            .await,
            "echo true"
        );
    }

    #[tokio::test]
    async fn test_usage_variadic_flag_env() {
        let env = EnvMap::from_iter(vec![("TAGS".to_string(), "foo bar".to_string())]);
        assert_eq!(
            render_usage_with_env(
                r#"flag "--tag <tag>" var=#true env="TAGS""#,
                "echo {{ usage.tag | length }}:{{ usage.tag | join(sep='::') }}",
                &[],
                &env,
            )
            .await,
            "echo 1:foo bar"
        );
    }

    #[tokio::test]
    async fn test_usage_flag_defaults_for_unprovided() {
        // Boolean flag defaults to false (not an error)
        assert_eq!(
            render_usage(
                r#"flag "-f --force""#,
                "echo {{ usage.force }}",
                &["--force"]
            )
            .await,
            "echo true"
        );
        assert_eq!(
            render_usage(r#"flag "-f --force""#, "echo {{ usage.force }}", &[]).await,
            "echo false"
        );
        // Count flag defaults to 0
        assert_eq!(
            render_usage(
                r#"flag "-v --verbose" count=#true"#,
                "echo {{ usage.verbose }}",
                &["-vvv"]
            )
            .await,
            "echo 3"
        );
    }

    #[tokio::test]
    async fn test_usage_cmd_renders() {
        let spec = "cmd \"install\" {\n    arg \"<package>\"\n    flag \"--force\"\n}\ncmd \"remove\" {\n    arg \"<package>\"\n}";
        // Subcommand routing
        assert_eq!(
            render_usage(
                spec,
                "echo {{ usage.cmd }} {{ usage.package }} {{ usage.force }}",
                &["install", "foo", "--force"]
            )
            .await,
            "echo install foo true"
        );
        // Different subcommand
        let spec2 =
            "cmd \"build\" {\n    arg \"<target>\"\n}\ncmd \"test\" {\n    arg \"<target>\"\n}";
        assert_eq!(
            render_usage(
                spec2,
                "echo {{ usage.cmd }}:{{ usage.target }}",
                &["test", "all"]
            )
            .await,
            "echo test:all"
        );
        assert_eq!(
            render_usage(
                spec2,
                "echo {{ usage.cmd }}:{{ usage.target }}",
                &["build", "release"]
            )
            .await,
            "echo build:release"
        );
        // No subcommand selected — cmd defaults to empty
        let spec3 = "arg \"<name>\"\ncmd \"sub\" {\n    arg \"<x>\"\n}";
        assert_eq!(
            render_usage(
                spec3,
                "echo cmd={{ usage.cmd }} name={{ usage.name }}",
                &["hello"]
            )
            .await,
            "echo cmd= name=hello"
        );
    }

    #[tokio::test]
    async fn test_usage_combined() {
        let spec = "arg \"<src>\"\narg \"[dst]\" default=\"out.txt\"\nflag \"-f --force\"\nflag \"-v --verbose\" count=#true\nflag \"--mode <mode>\" {\n    choices \"copy\" \"move\" \"link\"\n}";
        assert_eq!(
            render_usage(
                spec,
                "echo {{ usage.src }} {{ usage.dst }} {{ usage.force }} {{ usage.mode }}",
                &["input.txt", "--force", "--mode", "copy"]
            )
            .await,
            "echo input.txt out.txt true copy"
        );
    }

    #[tokio::test]
    async fn test_usage_script_directives() {
        fn parse_script_from_str(script: &str) -> usage::Spec {
            use std::io::Write;
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(script.as_bytes()).unwrap();
            tmp.flush().unwrap();
            usage::Spec::parse_script(tmp.path()).unwrap()
        }
        // Flag + arg from #USAGE directives
        let spec = parse_script_from_str(
            "#!/usr/bin/env bash\n#USAGE flag \"--user <user>\"\n#USAGE arg \"<file>\"\necho hello\n",
        );
        assert_eq!(spec.cmd.flags[0].name, "user");
        assert_eq!(spec.cmd.args[0].name, "file");
        // Multi-line KDL with choices
        let spec = parse_script_from_str(
            "#!/usr/bin/env bash\n#USAGE flag \"--shell <shell>\" {\n#USAGE     choices \"bash\" \"zsh\" \"fish\"\n#USAGE }\necho hello\n",
        );
        assert_eq!(
            spec.cmd.flags[0]
                .arg
                .as_ref()
                .unwrap()
                .choices
                .as_ref()
                .unwrap()
                .choices,
            vec!["bash", "zsh", "fish"]
        );
    }

    #[tokio::test]
    async fn test_usage_empty_and_spec_only() {
        // Empty spec
        let config = Config::get().await.unwrap();
        let task = Task {
            usage: "".to_string(),
            ..Default::default()
        };
        let parser = TaskScriptParser::new(None);
        let (parsed, spec) = parser
            .parse_run_scripts(
                &config,
                &task,
                &["echo hello".to_string()],
                &Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(parsed, vec!["echo hello"]);
        assert!(spec.cmd.args.is_empty() && spec.cmd.flags.is_empty());
        // Spec-only parsing
        let task = Task {
            usage: "arg \"<file>\"\nflag \"--verbose\"".to_string(),
            ..Default::default()
        };
        let spec = parser
            .parse_run_scripts_for_spec_only(&config, &task, &["echo {{ usage.file }}".to_string()])
            .await
            .unwrap();
        assert_eq!(spec.cmd.args.len(), 1);
        assert_eq!(spec.cmd.flags.len(), 1);
    }

    #[tokio::test]
    async fn test_usage_example_directives() {
        fn parse_script_from_str(script: &str) -> usage::Spec {
            use std::io::Write;
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(script.as_bytes()).unwrap();
            tmp.flush().unwrap();
            usage::Spec::parse_script(tmp.path()).unwrap()
        }

        // Examples from #USAGE directives are parsed into spec.examples
        let spec = parse_script_from_str(
            "#!/usr/bin/env bash\n#USAGE flag \"--name <name>\"\n#USAGE example \"mycli --name world\" header=\"Basic usage\"\necho hello\n",
        );
        assert_eq!(spec.examples.len(), 1);
        assert_eq!(spec.examples[0].code, "mycli --name world");
        assert_eq!(spec.examples[0].header, Some("Basic usage".to_string()));

        // has_any_usage_spec recognizes examples
        assert!(has_any_usage_spec(&spec));

        // Examples render in help output
        let help = usage::docs::cli::render_help(&spec, &spec.cmd, true);
        assert!(
            help.contains("Examples:"),
            "help should contain Examples section"
        );
        assert!(
            help.contains("Basic usage:"),
            "help should contain example header"
        );
        assert!(
            help.contains("$ mycli --name world"),
            "help should contain example command"
        );
    }

    #[tokio::test]
    async fn test_usage_examples_survive_task_script_parser() {
        // Verify examples from the task.usage field survive through
        // TaskScriptParser::parse_run_scripts (the merge/processing pipeline)
        let config = Config::get().await.unwrap();
        let task = Task {
            usage: "flag \"--name <name>\"\nexample \"mycli --name world\" header=\"Basic usage\""
                .to_string(),
            ..Default::default()
        };
        let parser = TaskScriptParser::new(None);
        let (_scripts, spec) = parser
            .parse_run_scripts(
                &config,
                &task,
                &["echo hello".to_string()],
                &Default::default(),
            )
            .await
            .unwrap();

        // Examples should survive the merge into the final spec
        assert_eq!(
            spec.examples.len(),
            1,
            "examples should survive TaskScriptParser pipeline"
        );
        assert_eq!(spec.examples[0].code, "mycli --name world");
        assert_eq!(spec.examples[0].header, Some("Basic usage".to_string()));

        // And render in help output
        let help = usage::docs::cli::render_help(&spec, &spec.cmd, true);
        assert!(
            help.contains("Examples:"),
            "help should contain Examples section"
        );
    }

    #[test]
    fn test_has_any_usage_spec_examples_only() {
        // A script with only examples (no flags or args) should be recognized
        // as having usage directives. This exercises the spec.examples check in
        // has_any_usage_spec (distinct from spec.cmd.examples).
        fn parse_script_from_str(script: &str) -> usage::Spec {
            use std::io::Write;
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(script.as_bytes()).unwrap();
            tmp.flush().unwrap();
            usage::Spec::parse_script(tmp.path()).unwrap()
        }

        let spec = parse_script_from_str(
            "#!/usr/bin/env bash\n#USAGE example \"mycli hello\" header=\"Greet\"\necho hi\n",
        );
        assert_eq!(spec.examples.len(), 1);
        assert!(
            has_any_usage_spec(&spec),
            "spec with only examples should be recognized as having usage"
        );
    }
}
