//! Rendering a task's templates: its fields at load, the deferred ones once usage args are known,
//! and its `run` scripts.

use super::task_dep::{TaskDep, TaskDepExt};
use super::task_env::clear_usage_env;
use super::task_script_parser::has_any_args_defined;
use super::task_sources::{TaskOutputs, TaskOutputsExt};
use super::tool_value::TaskToolValueExt;
use super::{Task, TaskRunPhase};
use crate::config::Config;
use crate::env_diff::EnvMap;
use crate::task::task_script_parser::TaskScriptParser;
use crate::tera::{TeraEngine, contains_template_syntax, get_tera, render_str};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, err};
use mise_config::task::{NamedLock, RunEntry, TaskDaemons, TaskLock, TaskToolValue};
use std::collections::HashMap;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What a run adds to a task's template context beyond [`Task::tera_ctx`], which only knows the
/// config's own toolset and vars.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskTemplateExtras {
    /// Vars resolved from the task's own config hierarchy (monorepo tasks).
    pub(crate) vars: Option<IndexMap<String, String>>,
    /// The `tools` map of the toolset the task runs with, which includes the task's own
    /// `tools`.
    pub(crate) tools: Option<Arc<HashMap<String, crate::toolset::ToolInfos>>>,
}

/// `future`, a render of a task's templates, in that task's scope: a task only the operator wrote
/// ([`Task::is_operators`]) keeps `env` and `vars` for its templates in safe mode, in its
/// metadata, its `run` scripts and its usage spec alike. Any other task's templates lose them,
/// even when it renders inside the trusted scope of the operator's work, such as one of their
/// tasks or tools. Boxed: held inline, the scope nests the render's future in that of every
/// caller, which then takes too deep a layout for the compiler to build.
pub(super) fn in_task_template_scope<'a, T: 'a>(
    operators: bool,
    future: impl std::future::Future<Output = T> + Send + 'a,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>> {
    Box::pin(crate::tera::with_templates_trusted(
        operators,
        Box::pin(future),
    ))
}

/// Rendering a run entry's templates needs mise's tera engine, so it lives here rather than on
/// the type in mise-config.
pub(crate) trait RunEntryExt {
    fn render(&self, tera: &mut TeraEngine, tera_ctx: &tera::Context) -> crate::Result<RunEntry>;
    fn has_tera_template(&self) -> bool;
}

impl RunEntryExt for RunEntry {
    fn render(&self, tera: &mut TeraEngine, tera_ctx: &tera::Context) -> crate::Result<Self> {
        match self {
            // Each parallel script renders in the copy of the task that runs it, as a script
            // entry does in the task itself, so the entry is not rendered here.
            RunEntry::Script(_) | RunEntry::Parallel { .. } => Ok(self.clone()),
            RunEntry::SingleTask { task, args, env } => {
                let task = if contains_template_syntax(task) {
                    render_str(tera, task, tera_ctx)?
                } else {
                    task.clone()
                };
                let args = args
                    .iter()
                    .map(|a| {
                        if contains_template_syntax(a) {
                            render_str(tera, a, tera_ctx)
                        } else {
                            Ok(a.clone())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let env = env
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            k.clone(),
                            if contains_template_syntax(v) {
                                render_str(tera, v, tera_ctx)?
                            } else {
                                v.clone()
                            },
                        ))
                    })
                    .collect::<Result<IndexMap<_, _>, tera::Error>>()?;
                Ok(RunEntry::SingleTask { task, args, env })
            }
            RunEntry::TaskGroup { tasks } => {
                let tasks = tasks
                    .iter()
                    .map(|t| {
                        if contains_template_syntax(t) {
                            render_str(tera, t, tera_ctx)
                        } else {
                            Ok(t.clone())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(RunEntry::TaskGroup { tasks })
            }
        }
    }

    fn has_tera_template(&self) -> bool {
        match self {
            RunEntry::Script(_) | RunEntry::Parallel { .. } => false,
            RunEntry::SingleTask { task, args, env } => {
                contains_template_syntax(task)
                    || args.iter().any(|a| contains_template_syntax(a))
                    || env.values().any(|v| contains_template_syntax(v))
            }
            RunEntry::TaskGroup { tasks } => tasks.iter().any(|t| contains_template_syntax(t)),
        }
    }
}

impl Task {
    pub(crate) fn validate_template_syntax_for_preflight(&self, input: &str) -> Result<()> {
        TaskScriptParser::new(self.config_root.clone()).validate_template_syntax(self, input)
    }

    /// The task's `run` scripts rendered with `args`, in the scope of [`Self::render`].
    /// `run_shell` is `mise run --shell`, which runs a script with no shebang when the task sets
    /// no `shell`; the template functions quote their values for the shell that reads the script.
    pub(crate) async fn render_run_scripts_with_args(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        args: &[String],
        env: &EnvMap,
        extras: TaskTemplateExtras,
        run_shell: Option<String>,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let render =
            self.render_run_scripts_with_args_unscoped(config, cwd, args, env, extras, run_shell);
        in_task_template_scope(self.is_operators(), render).await
    }

    async fn render_run_scripts_with_args_unscoped(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        args: &[String],
        env: &EnvMap,
        extras: TaskTemplateExtras,
        run_shell: Option<String>,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let parsed = self
            .parse_usage_spec_with_vars(config, cwd.clone(), env, extras.clone())
            .await;
        let (spec, scripts) = match parsed {
            Ok(parsed) => parsed,
            // A task that bypasses the usage parser never uses its spec, so a broken one
            // (a missing `include`, a parse error) must not keep the task from running.
            Err(err) if self.should_bypass_usage_parser() => {
                let mut without_usage = self.clone();
                without_usage.usage = String::new();
                let fallback = without_usage
                    .parse_usage_spec_with_vars(config, cwd.clone(), env, extras.clone())
                    .await
                    .map_err(|retry_err| {
                        err!("{retry_err}\n\nthe task's usage spec also failed to load:\n{err}")
                    })?;
                warn!("{err}");
                fallback
            }
            Err(err) => return Err(err),
        };
        // Skip the usage parser entirely when the task opts into raw arg
        // passthrough, or when the user explicitly asked for `--help`/`-h`
        // to reach the underlying command via `mise run task -- --help`.
        // Without this bypass the usage crate intercepts `--help` even after
        // `--`, which breaks proxy tasks that wrap tools with their own
        // argument parsers.
        if !self.should_bypass_usage_parser() && has_any_args_defined(&spec) {
            let mut env = env.clone();
            clear_usage_env(&mut env);
            let args = self.args_for_usage_parser(&spec, args);
            let parser_dir = match cwd {
                Some(cwd) => Some(cwd),
                None => self.dir(config).await?,
            };
            let scripts_only = self.run_script_strings();
            let scripts = self
                .make_script_parser(config, parser_dir, extras)
                .await
                .with_run_shell(run_shell)
                .parse_run_scripts_with_args(config, self, &scripts_only, &env, &args, &spec)
                .await?;
            Ok(scripts.into_iter().map(|s| (s, vec![])).collect())
        } else {
            let script_count = self.run_script_strings().len();
            Ok(scripts
                .iter()
                .enumerate()
                .map(|(i, script)| {
                    // only pass args to the last script if no formal args are defined,
                    // and never to a `{ parallel = [...] }` script
                    match i == script_count - 1 && self.run_phase != TaskRunPhase::Script {
                        true => (script.clone(), args.iter().cloned().collect_vec()),
                        false => (script.clone(), vec![]),
                    }
                })
                .collect())
        }
    }

    fn has_render_templates(&self) -> bool {
        fn path_contains_template(path: &Path) -> bool {
            path.to_str().is_some_and(contains_template_syntax)
        }

        let deps_have_template = |deps: &[TaskDep]| {
            deps.iter().any(|dep| {
                contains_template_syntax(&dep.task)
                    || dep.args.iter().any(|arg| contains_template_syntax(arg))
                    || dep
                        .env
                        .values()
                        .any(|value| contains_template_syntax(value))
            })
        };
        let tools_have_template = self.tools.values().any(TaskToolValue::has_template);

        self.aliases.iter().any(|s| contains_template_syntax(s))
            || contains_template_syntax(&self.description)
            || self.sources.iter().any(|s| contains_template_syntax(s))
            || self.shard.iter().any(|s| contains_template_syntax(s))
            || self.outputs.has_tera_template()
            || daemons_have_template(self.daemons.as_ref())
            || deps_have_template(&self.depends)
            || deps_have_template(&self.depends_post)
            || deps_have_template(&self.wait_for)
            || self
                .dir
                .as_ref()
                .is_some_and(|s| contains_template_syntax(s))
            || self
                .shell
                .as_ref()
                .is_some_and(|s| contains_template_syntax(s))
            || self
                .timeout
                .as_ref()
                .is_some_and(|s| contains_template_syntax(s))
            || self.allow_read.iter().any(|p| path_contains_template(p))
            || self.allow_write.iter().any(|p| path_contains_template(p))
            || matches!(&self.lock, Some(TaskLock::Names(names)) if names.iter().any(|n| contains_template_syntax(&n.name)))
            || self.allow_unix.iter().any(|p| path_contains_template(p))
            || tools_have_template
    }

    fn store_raw_render_inputs(&mut self) {
        if !self.sources.is_empty() && self.outputs.is_empty() {
            self.outputs = TaskOutputs::Auto;
        }
        self.raw_sources = Some(self.sources.clone());
        self.raw_outputs = self.outputs.raw_templates_without_env();
        // Save unrendered dependency templates so they can be re-rendered later
        // with parent task args available (for passing args to dependencies).
        self.depends_raw = Some(self.depends.clone());
        self.depends_post_raw = Some(self.depends_post.clone());
        self.wait_for_raw = Some(self.wait_for.clone());
    }

    fn parse_plain_depends(&mut self) -> Result<()> {
        for d in &mut self.depends {
            d.parse_shell_style_env()?;
        }
        for d in &mut self.depends_post {
            d.parse_shell_style_env()?;
        }
        for d in &mut self.wait_for {
            d.parse_shell_style_env()?;
        }
        Ok(())
    }

    pub(crate) async fn render(&mut self, config: &Arc<Config>, config_root: &Path) -> Result<()> {
        let operators = self.is_operators();
        in_task_template_scope(operators, self.render_fields(config, config_root)).await
    }

    async fn render_fields(&mut self, config: &Arc<Config>, config_root: &Path) -> Result<()> {
        if !self.has_render_templates() {
            self.store_raw_render_inputs();
            self.parse_plain_depends()?;
            return Ok(());
        }

        let mut tera = get_tera(Some(config_root));
        let tera_ctx = self.tera_ctx(config).await?;
        self.store_raw_render_inputs();
        self.raw_path_env = tera_ctx
            .get("env")
            .and_then(|value| serde::Deserialize::deserialize(value.clone()).ok());
        if self.has_usage_runtime_templates() {
            self.loaded_tera_ctx = Some(Arc::new(tera_ctx.clone()));
        }
        for a in &mut self.aliases {
            if contains_template_syntax(a) {
                *a = render_str(&mut tera, a, &tera_ctx)?;
            }
        }

        if contains_template_syntax(&self.description) {
            self.description = render_str(&mut tera, &self.description, &tera_ctx)?;
        }
        for s in self.sources.iter_mut().chain(self.shard.iter_mut()) {
            if contains_template_syntax(s) && !tera_template_has_usage_ref(s) {
                *s = render_str(&mut tera, s, &tera_ctx)?;
            }
        }
        self.raw_outputs = self.outputs.render(&mut tera, &tera_ctx, true)?;
        // Render deps that don't contain {{usage.*}} references. Deps with usage
        // references are deferred until render_runtime_templates_with_usage() is called with
        // the actual arg values from CLI or parent dependency.
        let mut refused = vec![];
        render_task_deps(&mut self.depends, &mut tera, &tera_ctx, true, &mut refused)?;
        render_task_deps(
            &mut self.depends_post,
            &mut tera,
            &tera_ctx,
            true,
            &mut refused,
        )?;
        render_task_deps(&mut self.wait_for, &mut tera, &tera_ctx, true, &mut refused)?;
        self.exec_refused_deps = refused;
        render_task_daemons(self.daemons.as_mut(), &mut tera, &tera_ctx, true)?;
        // A broken `dir` template only affects this task. Leave it unrendered so it is
        // reported where the task is used (`Task::dir`) or by `mise tasks validate`,
        // instead of failing every task command.
        if let Some(dir) = &mut self.dir
            && !self.dir_rendered
            && contains_template_syntax(dir)
            && let Ok(rendered) = render_str(&mut tera, dir, &tera_ctx)
        {
            let raw = std::mem::replace(dir, rendered);
            self.set_raw_dir(Some(raw.into()));
            self.dir_rendered = true;
        }
        if let Some(shell) = &mut self.shell
            && contains_template_syntax(shell)
        {
            *shell = render_str(&mut tera, shell, &tera_ctx)?;
        }
        if let Some(timeout) = &mut self.timeout
            && contains_template_syntax(timeout)
        {
            *timeout = render_str(&mut tera, timeout, &tera_ctx)?;
        }
        if let Some(TaskLock::Names(names)) = &mut self.lock {
            // Render and check every name before storing any, so a failure leaves the lock as
            // it was for a caller that keeps the task.
            let mut rendered_names = Vec::with_capacity(names.len());
            for lock in names.iter() {
                if contains_template_syntax(&lock.name) {
                    let rendered = render_str(&mut tera, &lock.name, &tera_ctx)?;
                    TaskLock::validate_name(&rendered).map_err(|e| err!("{}: {e}", self.name))?;
                    rendered_names.push(NamedLock {
                        name: rendered,
                        ..lock.clone()
                    });
                } else {
                    rendered_names.push(lock.clone());
                }
            }
            *names = rendered_names;
        }
        let mut render_sandbox_paths = |paths: &mut Vec<PathBuf>| -> Result<()> {
            let mut rendered = Vec::with_capacity(paths.len());
            for p in paths.drain(..) {
                if let Some(path) = p.to_str()
                    && contains_template_syntax(path)
                {
                    let path = render_str(&mut tera, path, &tera_ctx)?;
                    if !path.trim().is_empty() {
                        rendered.push(PathBuf::from(path));
                    }
                } else {
                    rendered.push(p);
                }
            }
            *paths = rendered;
            Ok(())
        };
        // An allow list implies its deny, also when every entry renders to
        // nothing: an unset optional path allows no path, it does not lift
        // the restriction.
        self.deny_read |= !self.allow_read.is_empty();
        self.deny_write |= !self.allow_write.is_empty();
        self.deny_unix |= !self.allow_unix.is_empty();
        // Tilde expansion is applied later when task and CLI sandbox paths are normalized.
        render_sandbox_paths(&mut self.allow_read)?;
        render_sandbox_paths(&mut self.allow_write)?;
        render_sandbox_paths(&mut self.allow_unix)?;
        let operators = self.is_operators();
        for (name, tool) in &mut self.tools {
            let written = tool.written_for_platform();
            tool.render_templates(&mut tera, &tera_ctx)?;
            let options = tool.platform_options(written, config_root, &tera_ctx, operators);
            if let Some(options) = options {
                self.platform_tool_options.insert(name.clone(), options);
            }
        }
        Ok(())
    }

    /// Re-render runtime templates with usage args/flags from this task invocation.
    /// Sources and outputs must be resolved before freshness/cache checks, while
    /// dependencies must be resolved before constructing the execution graph.
    pub fn has_usage_runtime_templates(&self) -> bool {
        let has_usage_deps = |raw: &Option<Vec<TaskDep>>| {
            raw.as_ref()
                .is_some_and(|deps| deps.iter().any(dep_has_usage_ref))
        };
        self.raw_sources.as_ref().is_some_and(|sources| {
            sources
                .iter()
                .any(|source| tera_template_has_usage_ref(source))
        }) || self.raw_outputs.templates.as_ref().is_some_and(|outputs| {
            outputs
                .iter()
                .any(|output| tera_template_has_usage_ref(output))
        }) || self.shard.iter().any(|s| tera_template_has_usage_ref(s))
            || has_usage_deps(&self.depends_raw)
            || has_usage_deps(&self.depends_post_raw)
            || has_usage_deps(&self.wait_for_raw)
            || self
                .daemons
                .as_ref()
                .is_some_and(|d| d.names().any(tera_template_has_usage_ref))
    }

    pub async fn render_runtime_templates_with_usage(
        &mut self,
        config: &Arc<Config>,
        usage_values: &IndexMap<String, tera::Value>,
    ) -> Result<()> {
        // In the same scope as `render`, for the templates deferred until its usage args are
        // known.
        let operators = self.is_operators();
        in_task_template_scope(operators, self.render_usage_fields(config, usage_values)).await
    }

    async fn render_usage_fields(
        &mut self,
        config: &Arc<Config>,
        usage_values: &IndexMap<String, tera::Value>,
    ) -> Result<()> {
        if usage_values.is_empty() {
            return Ok(());
        }
        let has_usage_sources = self.raw_sources.as_ref().is_some_and(|sources| {
            sources
                .iter()
                .any(|source| tera_template_has_usage_ref(source))
        });
        let has_usage_outputs = self.raw_outputs.templates.as_ref().is_some_and(|outputs| {
            outputs
                .iter()
                .any(|output| tera_template_has_usage_ref(output))
        });
        let has_usage_shard = self.shard.iter().any(|s| tera_template_has_usage_ref(s));
        if !self.has_usage_runtime_templates() {
            return Ok(());
        }
        let config_root = self.config_root.clone().unwrap_or_default();
        let mut tera = get_tera(Some(&config_root));
        // A caller that runs no command gets the context the task loaded with, rather than
        // have its `vars` and `env` evaluated again, which could run their `exec()` twice.
        let mut tera_ctx = match (crate::tera::exec_refused(), &self.loaded_tera_ctx) {
            (Some(_), Some(loaded)) => tera::Context::clone(loaded),
            // With no context to reuse, building one would evaluate the task's `vars`, and
            // a script they source would run: the templates stay as they were written.
            (Some(_), None) if !self.vars_are_literal() => return Ok(()),
            _ => match self.tera_ctx(config).await {
                Ok(ctx) => ctx,
                // No context to render with: the templates stay as they were written.
                Err(err) if exec_was_refused(&err) => return Ok(()),
                Err(err) => return Err(err),
            },
        };
        if (has_usage_sources || has_usage_outputs || has_usage_shard)
            && let Some(env) = &self.raw_path_env
        {
            tera_ctx.insert("env", env);
        }
        // Insert usage values into the tera context so templates like
        // {{usage.app}} resolve to the actual CLI arg value.
        tera_ctx.insert("usage", usage_values);
        // A template that calls `exec()` where no command runs stays as it was written.
        let mut render = |template: &String| -> Result<String> {
            if !contains_template_syntax(template) {
                return Ok(template.clone());
            }
            match render_str(&mut tera, template, &tera_ctx) {
                Ok(rendered) => Ok(rendered),
                Err(err) if exec_was_refused(&err) => Ok(template.clone()),
                Err(err) => Err(err.into()),
            }
        };

        if has_usage_sources && let Some(raw) = &self.raw_sources {
            self.sources = raw.iter().map(&mut render).collect::<Result<Vec<_>>>()?;
            if let Some(upstream) = &mut self.upstream_sources {
                upstream.unexpanded = self.sources.clone();
            }
            // Boxed, here and below: inline it overflows the stack of nested task runs.
            Box::pin(self.expand_upstream_sources(config)).await?;
        }
        if has_usage_outputs && let Some(raw) = &self.raw_outputs.templates {
            let files = raw.iter().map(&mut render).collect::<Result<Vec<_>>>()?;
            self.outputs = TaskOutputs::Files(files);
        }
        // The first pass left a `shard` pattern that refers to `usage` as written; it is
        // rendered in place now that the arguments are known.
        for pattern in &mut self.shard {
            if tera_template_has_usage_ref(pattern) {
                *pattern = render(pattern)?;
            }
        }

        let mut refused = vec![];
        // Re-render from raw templates (not from already-rendered values).
        // Only restore from raw if the field is non-empty — skip_deps clears
        // depends/depends_post/wait_for and we must not undo that.
        if !self.depends.is_empty()
            && let Some(raw) = &self.depends_raw
        {
            self.depends = raw.clone();
            render_task_deps(&mut self.depends, &mut tera, &tera_ctx, false, &mut refused)?;
        }
        if !self.depends_post.is_empty()
            && let Some(raw) = &self.depends_post_raw
        {
            self.depends_post = raw.clone();
            render_task_deps(
                &mut self.depends_post,
                &mut tera,
                &tera_ctx,
                false,
                &mut refused,
            )?;
        }
        if !self.wait_for.is_empty()
            && let Some(raw) = &self.wait_for_raw
        {
            self.wait_for = raw.clone();
            render_task_deps(
                &mut self.wait_for,
                &mut tera,
                &tera_ctx,
                false,
                &mut refused,
            )?;
        }
        self.exec_refused_deps = refused;
        // Daemon names are plain strings, so the first pass left a name holding
        // a usage reference literal and this one renders it in place; there is
        // no parsed form to restore from.
        render_task_daemons(self.daemons.as_mut(), &mut tera, &tera_ctx, false)?;
        Ok(())
    }
}

/// Check if a TaskDep contains Tera `usage` references that need deferred rendering.
pub(crate) fn dep_has_usage_ref(dep: &TaskDep) -> bool {
    tera_template_has_usage_ref(&dep.task)
        || dep.args.iter().any(|a| tera_template_has_usage_ref(a))
        || dep.env.values().any(|v| tera_template_has_usage_ref(v))
}

fn daemons_have_template(daemons: Option<&TaskDaemons>) -> bool {
    daemons.is_some_and(|d| d.names().any(contains_template_syntax))
}

/// Render the daemon names a task requires. `skip_usage` defers a name holding
/// a `{{usage.*}}` reference to the pass that has the argument values.
fn render_task_daemons(
    daemons: Option<&mut TaskDaemons>,
    tera: &mut TeraEngine,
    ctx: &tera::Context,
    skip_usage: bool,
) -> Result<()> {
    let Some(daemons) = daemons else {
        return Ok(());
    };
    for name in daemons.names_mut() {
        if !contains_template_syntax(name) || (skip_usage && tera_template_has_usage_ref(name)) {
            continue;
        }
        match render_str(tera, name, ctx) {
            Ok(rendered) => *name = rendered,
            // Kept as it was written when it calls `exec()` where no command runs.
            Err(err) if exec_was_refused(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn render_task_deps(
    deps: &mut Vec<TaskDep>,
    tera: &mut TeraEngine,
    tera_ctx: &tera::Context,
    defer_usage: bool,
    refused: &mut Vec<TaskDep>,
) -> Result<()> {
    let mut rendered = Vec::with_capacity(deps.len());
    for mut dep in std::mem::take(deps) {
        if defer_usage && dep_has_usage_ref(&dep) {
            rendered.push(dep);
            continue;
        }
        // Kept as it was written when it calls `exec()` where no command runs.
        let raw = crate::tera::exec_refused().map(|_| dep.clone());
        match (dep.render(tera, tera_ctx), raw) {
            (Ok(true), _) => rendered.push(dep),
            (Ok(false), _) => {}
            (Err(err), Some(raw)) if exec_was_refused(&err) => {
                refused.push(raw.clone());
                rendered.push(raw);
            }
            (Err(err), _) => return Err(err),
        }
    }
    *deps = rendered;
    Ok(())
}

/// Whether `err` is the `exec()` that a caller which runs no command refused
/// ([`crate::tera::without_exec`]).
pub(crate) fn exec_was_refused(err: &(impl std::fmt::Debug + std::fmt::Display)) -> bool {
    crate::tera::exec_refused()
        .is_some_and(|why| format!("{err:#}").contains(why) || format!("{err:?}").contains(why))
}

pub(crate) fn tera_template_has_usage_ref(s: &str) -> bool {
    const TAGS: [(&str, &str); 2] = [("{{", "}}"), ("{%", "%}")];
    for (open, close) in TAGS {
        let mut rest = s;
        while let Some(start) = rest.find(open) {
            rest = &rest[start + open.len()..];
            let Some(end) = rest.find(close) else {
                break;
            };
            if tera_tag_has_usage_ref(&rest[..end]) {
                return true;
            }
            rest = &rest[end + close.len()..];
        }
    }
    false
}

fn tera_tag_has_usage_ref(tag: &str) -> bool {
    ["usage.", "usage["].iter().any(|needle| {
        tag.match_indices(needle).any(|(idx, _)| {
            tag[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
        })
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::config::Config;
    use crate::task::Task;

    use pretty_assertions::assert_eq;

    use super::tera_tag_has_usage_ref;
    use super::tera_template_has_usage_ref;

    #[test]
    fn test_tera_template_has_usage_ref() {
        assert!(tera_template_has_usage_ref("{{ usage.app }}"));
        assert!(tera_template_has_usage_ref(
            "{%- if usage.run_post -%}post{%- endif -%}"
        ));
        assert!(tera_template_has_usage_ref("{{ usage['app'] }}"));
        assert!(!tera_template_has_usage_ref(
            "{{ env.DEPLOY_ENV }} usage.docs"
        ));
        assert!(!tera_template_has_usage_ref("{{ config.usage.something }}"));
        assert!(!tera_template_has_usage_ref("{# usage.app #}"));
        assert!(tera_tag_has_usage_ref("if(usage.run_post)"));
        assert!(!tera_tag_has_usage_ref("ifusage.run_post"));
    }

    #[tokio::test]
    async fn test_render_sandbox_allow_paths() {
        let config = Config::get().await.unwrap();
        let mut task = Task {
            allow_read: vec![Path::new("{{ env.HOME }}/read").into()],
            allow_write: vec![
                Path::new("{{ \"\" }}").into(),
                Path::new("{{ env.HOME }}/write").into(),
            ],
            ..Default::default()
        };

        task.render(&config, Path::new(".")).await.unwrap();

        assert_eq!(task.allow_read, vec![crate::env::HOME.join("read")]);
        assert_eq!(task.allow_write, vec![crate::env::HOME.join("write")]);
    }

    #[tokio::test]
    async fn test_render_allow_unix_templates() {
        let config = Config::get().await.unwrap();
        let mut task = Task {
            allow_unix: vec![Path::new("{{ env.HOME }}/agent.sock").into()],
            ..Default::default()
        };

        task.render(&config, Path::new(".")).await.unwrap();

        assert_eq!(task.allow_unix, vec![crate::env::HOME.join("agent.sock")]);
        assert!(task.deny_unix);
    }

    /// A list whose only entry renders to nothing allows no path; it must not
    /// turn the write restriction off.
    #[tokio::test]
    async fn test_render_sandbox_allow_paths_keeps_deny_when_all_render_empty() {
        let config = Config::get().await.unwrap();
        let mut task = Task {
            allow_write: vec![Path::new("{{ \"\" }}").into()],
            ..Default::default()
        };

        task.render(&config, Path::new(".")).await.unwrap();

        assert!(task.allow_write.is_empty());
        assert!(task.deny_write);
        assert!(!task.deny_read);
    }

    /// A project task's templates render untrusted even inside the trusted scope of the
    /// operator's work, such as an operator task or tool that renders it, and an operator task's
    /// keep their trust.
    #[tokio::test]
    async fn test_project_task_templates_are_untrusted_inside_trusted_work() {
        use super::in_task_template_scope;
        use crate::tera::{in_trusted_templates, with_trusted_templates};

        let (project, operators) = with_trusted_templates(async {
            (
                in_task_template_scope(false, async { in_trusted_templates() }).await,
                in_task_template_scope(true, async { in_trusted_templates() }).await,
            )
        })
        .await;
        assert!(!project);
        assert!(operators);
        assert!(in_task_template_scope(true, async { in_trusted_templates() }).await);
        assert!(!in_task_template_scope(false, async { in_trusted_templates() }).await);
    }

    #[tokio::test]
    async fn test_task_render_detects_nested_tool_option_templates() {
        use indexmap::IndexMap;

        use crate::task::Task;

        use crate::task::TaskToolValue;

        use crate::config::Config;
        use crate::task::TaskToolValueMap;

        let config = Config::get().await.unwrap();
        let nested_options = |value| {
            let mut platform = toml::map::Map::new();
            platform.insert("bin".to_string(), toml::Value::String(value));
            let mut platforms = toml::map::Map::new();
            platforms.insert("linux-x64".to_string(), toml::Value::Table(platform));
            IndexMap::from([("platforms".to_string(), toml::Value::Table(platforms))])
        };

        let mut task = Task {
            tools: IndexMap::from([(
                "http:hello".to_string(),
                TaskToolValue::Map(TaskToolValueMap {
                    version: "1.0.0".to_string(),
                    opts: nested_options("{{ env.HOME }}-bin".to_string()),
                }),
            )]),
            ..Default::default()
        };
        task.render(&config, Path::new(".")).await.unwrap();

        let TaskToolValue::Map(tool) = task.tools.get("http:hello").unwrap() else {
            panic!("expected mapped task tool value");
        };
        let expected = format!("{}-bin", crate::env::HOME.display());
        assert_eq!(
            tool.opts["platforms"]["linux-x64"]["bin"].as_str(),
            Some(expected.as_str())
        );

        let mut invalid_task = Task {
            tools: IndexMap::from([(
                "http:hello".to_string(),
                TaskToolValue::Map(TaskToolValueMap {
                    version: "1.0.0".to_string(),
                    opts: nested_options("{{".to_string()),
                }),
            )]),
            ..Default::default()
        };
        assert!(invalid_task.render(&config, Path::new(".")).await.is_err());
    }
}
