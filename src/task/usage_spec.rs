//! A task's usage spec, and the values its args give the spec's flags and args.

use super::render::{TaskTemplateExtras, in_task_template_scope};
use super::task_env::clear_usage_env;
use super::task_script_parser::{has_any_args_defined, has_any_usage_spec};
use super::usage_script::{
    TaskScript, parse_task_script_usage_checked, parse_task_script_usage_or_warn,
    usage_command_for_args,
};
use super::{Task, TaskRunPhase, task_executor, task_source_checker};
use crate::config::Config;
use crate::env;
use crate::env_diff::EnvMap;
use crate::task::task_script_parser::TaskScriptParser;
use eyre::Result;
use indexmap::IndexMap;
use itertools::Itertools;
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::Arc;

impl Task {
    /// True when mise should not run the usage parser against this task's
    /// args. Either the task opted in via `raw_args = true`, or the user
    /// passed `--help`/`-h` after `--` for an ad-hoc passthrough.
    ///
    /// The `--` separator is the boundary between mise parsing and task
    /// parsing, so task-side help flags remain literal task arguments.
    pub(crate) fn should_bypass_usage_parser(&self) -> bool {
        if self.raw_args {
            return true;
        }
        self.trailing_args
            .iter()
            .any(|a| a == "--help" || a == "-h")
    }

    /// Reconstruct the command-line separator the outer CLI consumed before populating
    /// `trailing_args` when the active usage command requires or preserves it.
    pub(crate) fn args_for_usage_parser(&self, spec: &usage::Spec, args: &[String]) -> Vec<String> {
        if self.trailing_args.is_empty() {
            return args.to_vec();
        }

        debug_assert!(
            args.ends_with(&self.trailing_args),
            "task trailing_args must be a suffix of the arguments passed to usage"
        );
        let Some(prefix) = args.strip_suffix(self.trailing_args.as_slice()) else {
            return args.to_vec();
        };
        debug_assert!(
            self.args.ends_with(&self.trailing_args),
            "task trailing_args must be a suffix of task args"
        );
        let Some(task_prefix) = self.args.strip_suffix(self.trailing_args.as_slice()) else {
            return args.to_vec();
        };
        if !usage_command_for_args(spec, task_prefix)
            .args
            .iter()
            .any(|arg| {
                matches!(
                    arg.double_dash,
                    usage::SpecDoubleDashChoices::Required | usage::SpecDoubleDashChoices::Preserve
                )
            })
        {
            return args.to_vec();
        }

        prefix
            .iter()
            .cloned()
            .chain(once("--".to_string()))
            .chain(self.trailing_args.iter().cloned())
            .collect()
    }

    fn populate_spec_metadata(&self, spec: &mut usage::Spec) {
        spec.name = self.display_name.clone();
        spec.bin = self.display_name.clone();
        if spec.cmd.help.is_none() {
            spec.cmd.help = Some(self.description.clone());
        }
        spec.cmd.name = self.display_name.clone();
        spec.cmd.aliases = self.aliases.clone();
        if spec.cmd.before_help.is_none()
            && spec.cmd.before_help_long.is_none()
            && !self.depends.is_empty()
        {
            spec.cmd.before_help_long =
                Some(format!("- Depends: {}", self.depends.iter().join(", ")));
        }
        spec.cmd.usage = spec.cmd.usage();
    }

    fn populate_usage_about(&self, spec: &mut usage::Spec) {
        let has_usage_spec = has_any_args_defined(spec)
            || has_any_usage_spec(spec)
            || !self.usage.trim().is_empty()
            || !spec.cmd.usage.is_empty();
        if has_usage_spec
            && !self.description.is_empty()
            && spec.cmd.help.as_deref() == Some(self.description.as_str())
        {
            if spec.about.is_none() {
                spec.about = Some(
                    self.description
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            if spec.about_long.is_none() && self.description.contains('\n') {
                spec.about_long = Some(self.description.clone());
            }
        }
    }
    /// The task's usage spec and its rendered `run` scripts, rendered in the scope of
    /// [`Self::render`].
    pub(crate) async fn parse_usage_spec_with_vars(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
    ) -> Result<(usage::Spec, Vec<String>)> {
        let file = self.read_script_to_run(config).await?;
        self.parse_usage_spec_with_file(config, cwd, env, extras, file)
            .await
    }

    /// The script a `file` task runs, read, after the check that the run would not refuse it:
    /// a script the run would refuse is not read, nor is what its spec includes.
    async fn read_script_to_run(&self, config: &Arc<Config>) -> Result<Option<TaskScript>> {
        match self.file_path(config).await? {
            Some(path) => {
                self.ensure_linked_script_can_run(&path)?;
                Ok(Some(TaskScript::read(path)))
            }
            None => Ok(None),
        }
    }

    /// The task's usage spec, for reading its argument values. Its `run` scripts render only
    /// so that `arg()`, `option()` and `flag()` declare their args, and one that fails to
    /// render is left for the run to report: before the task runs (to render `sources`,
    /// `outputs` or dependencies) its own `tools` are not installed yet, so a script that
    /// reads `{{ tools.<name> }}` cannot render (#16234).
    pub(crate) async fn parse_usage_spec_for_values(
        &self,
        config: &Arc<Config>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
    ) -> Result<usage::Spec> {
        let file = self.read_script_to_run(config).await?;
        self.parse_usage_spec_for_values_from(config, env, extras, file)
            .await
    }

    /// [`Self::parse_usage_spec_for_values`] read from `file`, the script [`Self::file_path`]
    /// resolved and already read, for a caller that checked that text before the parse.
    async fn parse_usage_spec_for_values_from(
        &self,
        config: &Arc<Config>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
        file: Option<TaskScript>,
    ) -> Result<usage::Spec> {
        let parse = self.parse_usage_spec_with_file_unscoped(config, None, env, extras, file, true);
        Ok(in_task_template_scope(self.is_operators(), parse).await?.0)
    }

    /// [`Self::parse_usage_spec_with_vars`] with `file`, the script [`Self::file_path`]
    /// resolved and already read, for a caller that checked that text before the parse.
    pub(super) async fn parse_usage_spec_with_file(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
        file: Option<TaskScript>,
    ) -> Result<(usage::Spec, Vec<String>)> {
        let parse = self.parse_usage_spec_with_file_unscoped(config, cwd, env, extras, file, false);
        in_task_template_scope(self.is_operators(), parse).await
    }

    async fn parse_usage_spec_with_file_unscoped(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
        file: Option<TaskScript>,
        spec_only: bool,
    ) -> Result<(usage::Spec, Vec<String>)> {
        let mut env = env.clone();
        if !self.raw_args {
            clear_usage_env(&mut env);
        }
        let (mut spec, scripts) = if let Some(file) = file {
            let include_env = self.usage_include_env(config, &file.path);
            let inherited = TaskScriptParser::new(match cwd.clone() {
                Some(cwd) => Some(cwd),
                None => self.dir(config).await?,
            })
            .render_inherited_usage(config, self, false, Some(&env))
            .await?;
            (
                // running the task is the consent to read what its spec includes
                parse_task_script_usage_or_warn(&file, Some(&include_env), &inherited, true),
                vec![],
            )
        } else {
            let scripts_only = self.run_script_strings();
            let parser_dir = match cwd {
                Some(cwd) => Some(cwd),
                None => self.dir(config).await?,
            };
            let (scripts, spec) = self
                .make_script_parser(config, parser_dir, extras)
                .await
                .with_spec_only(spec_only)
                .parse_run_scripts(config, self, &scripts_only, &env)
                .await?;
            (spec, scripts)
        };
        self.populate_spec_metadata(&mut spec);
        self.populate_usage_about(&mut spec);
        Ok((spec, scripts))
    }

    /// Build the script parser for this task.
    ///
    /// The source baseline is resolved here rather than inside the parser
    /// because `task_source_files(only_changed=true)` needs the marker written
    /// under the task's *real* working directory, and only this layer has the
    /// config needed to determine it.
    pub(super) async fn make_script_parser(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        extras: TaskTemplateExtras,
    ) -> TaskScriptParser {
        let parser = TaskScriptParser::new(cwd);
        // Skipped for a task with no sources: `task_source_files()` returns an
        // empty array there regardless, and resolving the baseline would mean
        // a `task_cwd` call — and with it a possible `dir` template render —
        // that the task would not otherwise pay for.
        let parser = if self.sources.is_empty() {
            parser
        } else if self.run_phase == TaskRunPhase::Script {
            match &self.parallel_parent.source_baseline {
                Some(baseline) => parser.with_baseline(baseline.clone()),
                None => parser,
            }
        } else {
            match task_source_checker::source_baseline_path(self, config).await {
                Ok(Some(baseline)) => parser.with_baseline(baseline),
                Ok(None) => parser,
                Err(err) => {
                    // Without a baseline `only_changed` falls back to reporting
                    // every source, which is the safe direction.
                    trace!(
                        "could not resolve source baseline for task {}: {err:?}",
                        self.name
                    );
                    parser
                }
            }
        };
        parser.with_extras(extras)
    }

    /// Parse usage spec for display purposes without expensive environment rendering
    pub async fn parse_usage_spec_for_display(&self, config: &Arc<Config>) -> Result<usage::Spec> {
        Ok(self
            .parse_usage_spec_for_display_inner(config, false)
            .await?
            .0)
    }

    /// [`Self::parse_usage_spec_for_display`] read from `file`, the script
    /// [`Self::file_path`] already resolved, so a caller that trust-checked that path parses
    /// the same script rather than whatever the `file` template yields the second time.
    async fn parse_usage_spec_for_display_from(
        &self,
        config: &Arc<Config>,
        file: Option<TaskScript>,
    ) -> Result<usage::Spec> {
        Ok(self
            .parse_usage_spec_for_display_with_file(config, false, file)
            .await?
            .0)
    }

    /// [`Self::parse_usage_spec_for_display`], and whether the task is trusted to run the
    /// commands its spec names (`complete run=`, `mount`), decided for the script the spec was
    /// read from.
    pub async fn parse_usage_spec_for_completion(
        &self,
        config: &Arc<Config>,
    ) -> Result<(usage::Spec, bool)> {
        let (spec, trusted) = self
            .parse_usage_spec_for_display_inner(config, false)
            .await?;
        let trusted = match trusted {
            Some(trusted) => trusted,
            None => self.is_trusted(config).await,
        };
        Ok((spec, trusted))
    }

    /// Parse usage spec like [`Self::parse_usage_spec_for_display`], except that a file task
    /// whose `#USAGE` spec does not parse is an error rather than a warning and an empty spec.
    /// Checking the spec is what `mise tasks validate` is for.
    pub async fn parse_usage_spec_for_validation(
        &self,
        config: &Arc<Config>,
    ) -> Result<usage::Spec> {
        Ok(self
            .parse_usage_spec_for_display_inner(config, true)
            .await?
            .0)
    }

    /// The spec, and for a task with a `file`, whether the task is trusted to read that script.
    async fn parse_usage_spec_for_display_inner(
        &self,
        config: &Arc<Config>,
        strict: bool,
    ) -> Result<(usage::Spec, Option<bool>)> {
        let file = match self.read_script_for_inspection(config, strict).await {
            Ok(file) => file,
            // Like a broken spec: a `file` template that does not render must not break the
            // listing and completion of every other task. `mise tasks validate` reports it.
            Err(err) if !strict => {
                warn!("task {}: {err:#}", self.name);
                let mut spec = usage::Spec::default();
                self.populate_spec_metadata(&mut spec);
                self.populate_usage_about(&mut spec);
                return Ok((spec, None));
            }
            Err(err) => return Err(err),
        };
        self.parse_usage_spec_for_display_with_file(config, strict, file)
            .await
    }

    /// The script [`Self::file_path`] resolves to, read for a command that looks at the task
    /// without running it: listing, completion, `mise tasks info`, `mise tasks deps` and
    /// `mise tasks validate`. `None` for a task with no `file`.
    ///
    /// A script the run refuses ([`Self::ensure_linked_script_can_run`]) is not read for them
    /// either. With `strict`, as `mise tasks validate` checks the spec, the refusal is the
    /// error. Otherwise the task shows no usage spec, as a script with no `#USAGE` lines would.
    async fn read_script_for_inspection(
        &self,
        config: &Arc<Config>,
        strict: bool,
    ) -> Result<Option<TaskScript>> {
        let Some(path) = self.file_path(config).await? else {
            return Ok(None);
        };
        match self.ensure_linked_script_can_run(&path) {
            Ok(()) => Ok(Some(TaskScript::read(path))),
            Err(err) if strict => Err(err),
            Err(err) => {
                debug!("not reading the script of task {}: {err:#}", self.name);
                Ok(Some(TaskScript::refused(path)))
            }
        }
    }

    async fn parse_usage_spec_for_display_with_file(
        &self,
        config: &Arc<Config>,
        strict: bool,
        file: Option<TaskScript>,
    ) -> Result<(usage::Spec, Option<bool>)> {
        let parse = self.parse_usage_spec_for_display_with_file_unscoped(config, strict, file);
        in_task_template_scope(self.is_operators(), parse).await
    }

    async fn parse_usage_spec_for_display_with_file_unscoped(
        &self,
        config: &Arc<Config>,
        strict: bool,
        file: Option<TaskScript>,
    ) -> Result<(usage::Spec, Option<bool>)> {
        // The directory only feeds script parsing here. A broken `dir` template is reported
        // by `mise tasks validate` and when the task runs, so it does not fail the spec.
        let dir = self.dir(config).await.unwrap_or(None);
        let mut file_trusted = None;
        let mut spec = if let Some(file) = file {
            let env = self.usage_include_env(config, &file.path);
            let inherited = TaskScriptParser::new(dir.clone())
                .render_inherited_usage(config, self, false, None)
                .await?;
            // Listing, completing and validating a task are not consent to read the files
            // its spec names. The text checked is the text parsed.
            let trusted = self.is_trusted_to_read_script(config, &file);
            file_trusted = Some(trusted);
            if strict {
                parse_task_script_usage_checked(&file, Some(&env), &inherited, trusted)?
            } else {
                parse_task_script_usage_or_warn(&file, Some(&env), &inherited, trusted)
            }
        } else {
            let scripts_only = self.run_script_strings();
            let parsed = TaskScriptParser::new(dir)
                .parse_run_scripts_for_spec_only(config, self, &scripts_only)
                .await;
            match parsed {
                Ok(spec) => spec,
                // Like a file task's broken `#USAGE`: one bad spec must not break the
                // completion and docs of every other task.
                Err(err) if !strict => {
                    warn!("{err}");
                    usage::Spec::default()
                }
                Err(err) => return Err(err),
            }
        };
        self.populate_spec_metadata(&mut spec);
        self.populate_usage_about(&mut spec);
        Ok((spec, file_trusted))
    }

    /// Parse usage metadata without resolving task- or subproject-specific
    /// environment directives. This is used before the scheduler starts, where
    /// source/module hooks must not run ahead of task dependencies.
    pub(crate) async fn parse_usage_spec_for_preflight(
        &self,
        config: &Arc<Config>,
    ) -> Result<usage::Spec> {
        let parse = self.parse_usage_spec_for_preflight_unscoped(config);
        in_task_template_scope(self.is_operators(), parse).await
    }

    async fn parse_usage_spec_for_preflight_unscoped(
        &self,
        config: &Arc<Config>,
    ) -> Result<usage::Spec> {
        let mut spec = if let Some(file) = self.file_path_raw() {
            // a script the run would refuse is not read, nor is what its spec includes
            self.ensure_linked_script_can_run(&file)?;
            let env = self.usage_include_env(config, &file);
            let inherited = TaskScriptParser::new(self.config_root.clone())
                .render_inherited_usage(config, self, true, None)
                .await?;
            // preflight is part of the run
            let script = TaskScript::read(file);
            parse_task_script_usage_or_warn(&script, Some(&env), &inherited, true)
        } else {
            let scripts_only = self.run_script_strings();
            TaskScriptParser::new(self.config_root.clone())
                .parse_run_scripts_for_preflight(config, self, &scripts_only)
                .await?
        };
        self.populate_spec_metadata(&mut spec);
        self.populate_usage_about(&mut spec);
        Ok(spec)
    }

    fn usage_include_env(&self, config: &Config, file: &Path) -> EnvMap {
        let mut env = env::PRISTINE_ENV.clone();
        let path = task_executor::task_env_path;
        env.insert("MISE_TASK_FILE".to_string(), path(file));
        if let Some(dir) = file.parent() {
            env.insert("MISE_TASK_DIR".to_string(), path(dir));
        }
        if let Some(root) = &self.config_root {
            env.insert("MISE_CONFIG_ROOT".to_string(), path(root));
        }
        let project_root = if self.global || self.is_remote() {
            config.project_root.as_ref().or(self.config_root.as_ref())
        } else {
            self.config_root.as_ref().or(config.project_root.as_ref())
        };
        if let Some(root) = project_root {
            env.insert("MISE_PROJECT_ROOT".to_string(), path(root));
        }
        env
    }

    pub async fn render_markdown(&self, config: &Arc<Config>) -> Result<String> {
        let mut spec = self.parse_usage_spec_for_display(config).await?;
        if spec.about.is_some() && spec.cmd.help.as_deref() == Some(self.description.as_str()) {
            spec.cmd.help = None;
        }
        let ctx = usage::docs::markdown::MarkdownRenderer::new(spec)
            .with_replace_pre_with_code_fences(true)
            .with_header_level(2);
        Ok(ctx.render_spec()?)
    }
}

/// Parse a task's usage spec against its current args and return a map of named
/// arg/flag values preserving their Tera types (e.g., strings and booleans).
/// Used to provide `{{usage.*}}` context when rendering dependency templates.
pub async fn parse_usage_values_from_task(
    config: &Arc<Config>,
    task: &Task,
) -> Result<IndexMap<String, tera::Value>> {
    parse_usage_values(config, task, TaskTemplateExtras::default(), false).await
}

/// Like [`parse_usage_values_from_task`] for the templated `run` entries of a running task,
/// whose usage spec renders with the same `extras` as its scripts. A task that bypasses the
/// usage parser never uses its values, so a spec that fails to load yields none, while
/// toolset and environment errors still propagate.
pub(crate) async fn parse_usage_values_for_run_entries(
    config: &Arc<Config>,
    task: &Task,
    extras: TaskTemplateExtras,
) -> Result<IndexMap<String, tera::Value>> {
    parse_usage_values(config, task, extras, task.should_bypass_usage_parser()).await
}

/// Like [`parse_usage_values_from_task`] for a command that builds the dependency graph to
/// look at it, such as `mise tasks deps`. That is not the run that consents to reading the
/// files an untrusted task's spec names (see `refuse_usage_file_reads`), so such a task's
/// values come from the spec the listing commands parse, read from the script just checked,
/// and without the commands that parsing it would run (see [`remove_spec_commands`]).
pub async fn parse_usage_values_for_inspection(
    config: &Arc<Config>,
    task: &Task,
) -> Result<IndexMap<String, tera::Value>> {
    // Read once: the text whose trust is checked is the text either parse below reads.
    let file = task.read_script_for_inspection(config, false).await?;
    let trusted = match &file {
        Some(file) => task.is_trusted_to_read_script(config, file),
        None => task.is_trusted(config).await,
    };
    if trusted {
        let ts = config.get_toolset().await?;
        let env = ts.full_env(config).await?;
        let spec = task
            .parse_usage_spec_for_values_from(config, &env, TaskTemplateExtras::default(), file)
            .await?;
        return Ok(usage_values_from_spec(task, &spec));
    }
    let mut spec = task.parse_usage_spec_for_display_from(config, file).await?;
    remove_spec_commands(&mut spec.cmd);
    Ok(usage_values_from_spec(task, &spec))
}

async fn parse_usage_values(
    config: &Arc<Config>,
    task: &Task,
    extras: TaskTemplateExtras,
    tolerate_spec_error: bool,
) -> Result<IndexMap<String, tera::Value>> {
    let ts = config.get_toolset().await?;
    let env = ts.full_env(config).await?;
    let spec = match task.parse_usage_spec_for_values(config, &env, extras).await {
        Ok(parsed) => parsed,
        Err(err) if tolerate_spec_error => {
            trace!("Usage parser bypassed, spec failed to load: {err}");
            return Ok(IndexMap::new());
        }
        Err(err) => return Err(err),
    };
    Ok(usage_values_from_spec(task, &spec))
}

/// Strip from `cmd` everything completing or parsing one of its words would execute: `mount`,
/// `complete run=`, `complete delegate=` and `choices run=`, through every subcommand and
/// clause. A task that loaded without trust is inert until `mise run`, and pressing Tab or
/// looking at the task graph is not that. Names, help, flags and declared choices stay, so the
/// task still completes.
///
/// `choices env=` goes with them. It runs nothing, but it offers the words of a variable of the
/// user's environment as candidates, and an untrusted config does not get to read the
/// environment.
pub fn remove_spec_commands(cmd: &mut usage::SpecCommand) {
    let executes = |c: &usage::SpecComplete| c.run.is_some() || c.delegate.is_some();
    cmd.mounts.clear();
    cmd.complete.retain(|_, complete| !executes(complete));
    let clause = cmd.clause.as_mut().map(|c| (&mut c.args, &mut c.flags));
    for (args, flags) in std::iter::once((&mut cmd.args, &mut cmd.flags)).chain(clause) {
        let flag_args = flags.iter_mut().filter_map(|flag| flag.arg.as_mut());
        for arg in args.iter_mut().chain(flag_args) {
            arg.complete.take_if(|complete| executes(complete));
            if let Some(choices) = &mut arg.choices
                && (choices.run.is_some() || choices.env().is_some())
            {
                choices.run = None;
                choices.set_env(None);
                // Without them the declared values are no longer the whole set, and usage
                // rejects a `choices` that declares nothing at all.
                choices.strict = false;
                if choices.choices.is_empty() && choices.details.is_empty() {
                    arg.choices = None;
                }
            }
        }
    }
    for subcommand in cmd.subcommands.values_mut() {
        remove_spec_commands(subcommand);
    }
}

fn usage_values_from_spec(task: &Task, spec: &usage::Spec) -> IndexMap<String, tera::Value> {
    if spec.cmd.args.is_empty() && spec.cmd.flags.is_empty() && spec.cmd.subcommands.is_empty() {
        return IndexMap::new();
    }
    // A caller that runs no command ([`crate::tera::without_exec`]) binds the arguments
    // without the spec's commands either: a mount, or the `choices run=` that checks a value.
    let without_commands;
    let spec = match crate::tera::exec_refused() {
        Some(_) => {
            let mut inert = spec.clone();
            remove_spec_commands(&mut inert.cmd);
            without_commands = inert;
            &without_commands
        }
        None => spec,
    };
    // Build args list with empty first element (usage parser expects argv[0] to be the command)
    let args: Vec<String> = once(String::new())
        .chain(task.args_for_usage_parser(spec, &task.args))
        .collect();
    let po = match usage::Parser::new(spec).parse(&args) {
        Ok(po) => po,
        Err(e) => {
            debug!("usage parse failed for task '{}': {e}", task.name);
            return IndexMap::new();
        }
    };
    TaskScriptParser::make_usage_ctx(spec, &po)
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::config::Config;
    use crate::task::{RunEntry, Task};

    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn test_file_task_usage_expands_mise_config_root() {
        let dir = tempfile::tempdir().unwrap();
        let included = dir.path().join("shared.usage.kdl");
        let task = dir.path().join("build");
        std::fs::write(&included, "flagset \"shared\" {\n  flag \"--release\"\n}\n").unwrap();
        std::fs::write(
            &task,
            "#!/usr/bin/env bash\n#USAGE include file=\"$MISE_CONFIG_ROOT/shared.usage.kdl\"\n#USAGE use \"shared\"\n",
        )
        .unwrap();
        let task = Task {
            name: "build".to_string(),
            file: Some(PathBuf::from("build")),
            config_root: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let config = Config::get().await.unwrap();

        let spec = task.parse_usage_spec_for_display(&config).await.unwrap();

        assert_eq!(spec.cmd.flags.len(), 1);
        assert_eq!(spec.cmd.flags[0].long, ["release"]);
    }

    #[tokio::test]
    async fn test_usage_task_description_populates_help_metadata() {
        let config = Config::get().await.unwrap();
        let description = indoc::indoc! {"
            Format the changed files

            If you just want to check the files without automatically fixing them, use the check task.
        "}
        .trim()
        .to_string();
        let task = Task {
            name: "format".to_string(),
            display_name: "format".to_string(),
            description: description.clone(),
            usage: r#"arg "<file>""#.to_string(),
            run: vec![RunEntry::Script("echo {{ usage.file }}".to_string())],
            ..Default::default()
        };

        let spec = task.parse_usage_spec_for_display(&config).await.unwrap();

        assert_eq!(spec.about.as_deref(), Some("Format the changed files"));
        assert_eq!(spec.about_long.as_deref(), Some(description.as_str()));
        assert_eq!(spec.cmd.help.as_deref(), Some(description.as_str()));

        let help = usage::docs::cli::render_help(&spec, &spec.cmd, true);
        assert!(help.contains("Format the changed files"));
        assert!(help.contains("If you just want to check the files"));
    }
}
