use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::config::Config;
use crate::duration;
use crate::file;
use crate::task::task_fetcher::TaskFetcher;
use crate::task::{
    Deps, GetMatchingExt, Task, TaskCycleError, TaskKey, TaskLoadContext, build_task_ref_map,
    extract_monorepo_path, resolve_task_pattern,
};
use crate::tera::contains_template_syntax;
use crate::ui::style;
use console::style as console_style;
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, err};
use serde::Serialize;

/// Check task definitions for errors
///
/// Checks each task for dependency cycles; references to tasks that do not
/// exist; `#USAGE` specs that do not parse; invalid `timeout` values; aliases
/// that more than one task uses; missing or non-executable file tasks; invalid
/// `dir` paths and templates; missing shell executables; invalid `sources` and
/// `outputs` globs; broken task references in `run` arrays, empty scripts, and
/// tasks with nothing to run; required `daemons` that no readable `[daemons]`
/// section declares; and `secrets` grants that conflict with the sandbox or
/// `[env]`, or, when the config is trusted, that name keys missing from the
/// secrets source.
///
/// Warns when a task's `run` uses POSIX-only syntax, such as `${VAR:-default}` or
/// single-quoted arguments, that Windows' default shell (`cmd`) does not
/// understand and the task has neither `run_windows` nor `shell`.
///
/// Exits 1 if any error is found, so you can run it in CI. Warnings are
/// reported but do not fail the command.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(r###"mise tasks validate"###, help = r###"Validate all tasks"###),
    example(
        r###"mise tasks validate build test"###,
        help = r###"Validate specific tasks"###
    ),
    example(
        r###"mise tasks validate --json"###,
        help = r###"Output results as JSON"###
    ),
    example(
        r###"mise tasks validate --errors-only"###,
        help = r###"Only show errors (skip warnings)"###
    )
)]
pub(super) struct TasksValidate {
    /// Tasks to validate (default: all tasks)
    pub tasks: Option<Vec<String>>,

    /// Only show errors (skip warnings)
    #[usage(long)]
    pub errors_only: bool,

    /// Output validation results in JSON format
    #[usage(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize)]
struct ValidationIssue {
    task: String,
    severity: Severity,
    category: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<String>,
}

#[derive(Debug, Serialize)]
struct ValidationResults {
    tasks_validated: usize,
    errors: usize,
    warnings: usize,
    issues: Vec<ValidationIssue>,
}

impl TasksValidate {
    pub(super) async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed();
        let config = Config::get().await?;

        // Resolve all remote task files before validation
        // so we can properly validate remote tasks and circular dependencies
        let mut resolved_tasks: Vec<Task> = config.tasks().await?.values().cloned().collect();
        // always no_cache=false as the command doesn't take no-cache argument
        // MISE_TASK_REMOTE_NO_CACHE env var is still respected if set.
        // Every task is fetched because selection, aliases and references can come from a
        // fetched file's `#MISE` header. With experimental off, `git::` task files stay
        // unfetched; a validated one gets a ValidationIssue instead of a warning, and an
        // unselected one is not mentioned.
        TaskFetcher::for_inspection(false)
            .without_warning()
            .fetch_tasks(&config, &mut resolved_tasks)
            .await?;
        let all_tasks: BTreeMap<String, Task> = resolved_tasks
            .into_iter()
            .map(|t| (t.name.clone(), t))
            .collect();

        // Filter tasks to validate
        let tasks = if let Some(ref task_names) = self.tasks {
            self.get_specific_tasks(&all_tasks, task_names).await?
        } else {
            self.get_all_tasks(&all_tasks)
        };

        // Keep reference discovery separate from task selection and other checks.
        let reference_tasks = Self::load_reference_tasks(&config, &tasks, &all_tasks).await?;

        // Run validation
        let mut issues = Vec::new();
        if let Err(err) = Deps::new_for_validation(&config, tasks.clone()).await {
            if let Some(cycle) = err.downcast_ref::<TaskCycleError>() {
                issues.extend(
                    self.find_additional_graph_issues(&config, &tasks, Some(cycle))
                        .await,
                );
            } else {
                let details = err.to_string();
                let additional_issues = self
                    .find_additional_graph_issues(&config, &tasks, None)
                    .await;
                let graph_error_is_represented = additional_issues.iter().any(|issue| {
                    issue.category == "dependency-graph-error"
                        && issue.details.as_deref() == Some(details.as_str())
                });
                if !graph_error_is_represented {
                    issues.push(graph_error_issue("task graph", details));
                }
                issues.extend(additional_issues);
            }
        }
        let secrets_cache = crate::secrets::TaskSecretsCache::default();
        for task in &tasks {
            issues.extend(
                self.validate_task(
                    task,
                    &all_tasks,
                    reference_tasks.as_deref(),
                    &config,
                    &secrets_cache,
                )
                .await,
            );
        }

        // Filter by severity if needed
        if self.errors_only {
            issues.retain(|i| i.severity == Severity::Error);
        }

        let results = ValidationResults {
            tasks_validated: tasks.len(),
            errors: issues
                .iter()
                .filter(|i| i.severity == Severity::Error)
                .count(),
            warnings: issues
                .iter()
                .filter(|i| i.severity == Severity::Warning)
                .count(),
            issues,
        };

        // Output results
        if self.json {
            self.output_json(&results)?;
        } else {
            self.output_human(&results)?;
        }

        // Exit with error if there are errors
        if results.errors > 0 {
            return Err(err!("Validation failed with {} error(s)", results.errors));
        }

        Ok(())
    }

    async fn find_additional_graph_issues(
        &self,
        config: &Arc<Config>,
        tasks: &[Task],
        initial_cycle: Option<&TaskCycleError>,
    ) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let mut valid_tasks = Vec::new();
        let mut reported_cycles: HashSet<Vec<TaskKey>> = HashSet::new();
        let mut reported_error_details = HashSet::new();
        if let Some(cycle) = initial_cycle {
            push_cycle_issue(&mut issues, &mut reported_cycles, cycle);
        }
        for task in tasks {
            match Deps::new_for_validation(config, vec![task.clone()]).await {
                Ok(_) => valid_tasks.push(task.clone()),
                Err(err) => {
                    if let Some(cycle) = err.downcast_ref::<TaskCycleError>() {
                        push_cycle_issue(&mut issues, &mut reported_cycles, cycle);
                    } else {
                        let details = err.to_string();
                        reported_error_details.insert(details.clone());
                        issues.push(graph_error_issue(&task.name, details));
                    }
                }
            }
        }

        // A wait_for relationship only applies when both tasks are selected, so
        // retry the tasks whose individual graphs built successfully together.
        if valid_tasks.len() > 1
            && let Some(err) = Deps::new_for_validation(config, valid_tasks).await.err()
        {
            if let Some(cycle) = err.downcast_ref::<TaskCycleError>() {
                push_cycle_issue(&mut issues, &mut reported_cycles, cycle);
            } else {
                let details = err.to_string();
                if reported_error_details.insert(details.clone()) {
                    issues.push(graph_error_issue("task graph", details));
                }
            }
        }
        issues
    }

    fn get_all_tasks(&self, all_tasks: &BTreeMap<String, Task>) -> Vec<Task> {
        all_tasks.values().cloned().collect()
    }

    async fn get_specific_tasks(
        &self,
        all_tasks: &BTreeMap<String, Task>,
        task_names: &[String],
    ) -> Result<Vec<Task>> {
        let mut tasks = Vec::new();
        for name in task_names {
            // Check if task exists by name, display_name, or alias
            match all_tasks
                .get(name)
                .or_else(|| all_tasks.values().find(|t| &t.display_name == name))
                .or_else(|| {
                    all_tasks
                        .values()
                        .find(|t| t.aliases.contains(&name.to_string()))
                })
                .cloned()
            {
                Some(task) => tasks.push(task),
                None => {
                    return Err(err!(
                        "Task '{}' not found. Available tasks: {}",
                        name,
                        all_tasks.keys().map(style::ecyan).join(", ")
                    ));
                }
            }
        }
        Ok(tasks)
    }

    async fn validate_task(
        &self,
        task: &Task,
        all_tasks: &BTreeMap<String, Task>,
        reference_tasks: Option<&BTreeMap<String, Task>>,
        config: &Arc<Config>,
        secrets_cache: &crate::secrets::TaskSecretsCache,
    ) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // A remote file left unfetched (a `git::` file with experimental off, or any remote
        // file of project config in safe mode) can't be read, so its usage header and file
        // are not checked; the rest of the task's TOML still is.
        let unfetched = TaskFetcher::is_unfetched_remote_task(task);
        if TaskFetcher::is_unfetched_git_task(task) && !crate::config::Settings::get().experimental
        {
            issues.push(ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Warning,
                category: "experimental".to_string(),
                message: "Task file is a `git::` source, which is experimental; not fetched"
                    .to_string(),
                details: Some(
                    "Enable it with `mise settings experimental=true` to validate the file"
                        .to_string(),
                ),
            });
        } else if unfetched {
            issues.push(ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Warning,
                category: "safe_mode".to_string(),
                message:
                    "Task file is a remote source, which safe mode does not fetch; not validated"
                        .to_string(),
                details: Some(
                    "Run `mise tasks validate` without MISE_SAFE to validate the file".to_string(),
                ),
            });
        }

        // 1. Validate missing task references
        issues.extend(self.validate_missing_references(task, all_tasks, reference_tasks));

        // 1b. Validate required daemon references
        issues.extend(Self::validate_daemon_references(task, config).await);

        // 2. Validate usage spec parsing
        match TaskFetcher::toml_only(task) {
            Some(toml_only) => issues.extend(self.validate_usage_spec(&toml_only, config).await),
            None => issues.extend(self.validate_usage_spec(task, config).await),
        }

        // 3. Validate timeout format
        issues.extend(self.validate_timeout(task));

        // 4. Validate alias conflicts
        issues.extend(self.validate_aliases(task, all_tasks));

        // 5. Validate file existence
        if !unfetched {
            issues.extend(self.validate_file_existence(task));
        }

        // 6. Validate directory template
        issues.extend(self.validate_directory(task, config).await);

        // 7. Validate shell command
        issues.extend(self.validate_shell(task));

        // 8. Validate source globs
        issues.extend(self.validate_source_patterns(task));

        // 9. Validate output patterns
        issues.extend(self.validate_output_patterns(task));

        // 10. Validate run entries
        issues.extend(self.validate_run_entries(task, all_tasks, reference_tasks));

        // 11. Validate secret grants
        issues.extend(Self::validate_secret_references(task, config, secrets_cache).await);

        // 12. Warn about POSIX-only syntax that Windows' default shell does not understand
        issues.extend(Self::validate_windows_portability(task));

        issues
    }

    /// Load unresolved cross-project references together, preserving configuration errors.
    async fn load_reference_tasks(
        config: &Arc<Config>,
        tasks: &[Task],
        all_tasks: &BTreeMap<String, Task>,
    ) -> Result<Option<Arc<BTreeMap<String, Task>>>> {
        let mut patterns = Vec::new();
        for task in tasks {
            let dependencies = task
                .depends
                .iter()
                .chain(task.depends_post.iter())
                .chain(task.wait_for.iter())
                .filter(|dep| {
                    !dep.optional && !dep.task.is_empty() && !dep.task.contains(['*', '?'])
                })
                .map(|dep| dep.task.as_str());
            let run_references = task.run().iter().flat_map(|entry| {
                let names = match entry {
                    crate::task::RunEntry::Script(_) | crate::task::RunEntry::Parallel { .. } => {
                        &[][..]
                    }
                    crate::task::RunEntry::SingleTask { task, .. } => std::slice::from_ref(task),
                    crate::task::RunEntry::TaskGroup { tasks } => tasks.as_slice(),
                };
                names
                    .iter()
                    .map(|name| crate::task::task_list::split_task_spec(name).0)
            });
            for name in dependencies.chain(run_references) {
                let resolved = resolve_task_pattern(name, Some(task));
                if extract_monorepo_path(&resolved).is_some_and(|path| !path.is_empty())
                    && !Self::task_exists(all_tasks, name, task, None)
                {
                    patterns.push(resolved);
                }
            }
        }
        if patterns.is_empty() {
            return Ok(None);
        }
        let ctx = TaskLoadContext::from_patterns(patterns.iter().map(String::as_str));
        Ok(Some(config.tasks_with_context(Some(&ctx)).await?))
    }

    /// Check if a task exists by name, display_name, or alias.
    /// Monorepo-relative references are resolved the same way runtime task matching resolves them.
    fn task_exists(
        all_tasks: &BTreeMap<String, Task>,
        task_name: &str,
        parent: &Task,
        reference_tasks: Option<&BTreeMap<String, Task>>,
    ) -> bool {
        let resolved_name = resolve_task_pattern(task_name, Some(parent));
        let exists = |tasks: &BTreeMap<String, Task>| {
            let task_refs = build_task_ref_map(tasks.iter());
            task_refs
                .get_matching(&resolved_name)
                .is_ok_and(|matches| !matches.is_empty())
                || tasks.values().any(|t| t.display_name == resolved_name)
        };
        if exists(all_tasks) {
            return true;
        }

        // Only missing cross-project references may use the expanded catalog.
        // Ordinary and root-local references retain their original lookup scope.
        extract_monorepo_path(&resolved_name).is_some_and(|path| !path.is_empty())
            && reference_tasks.is_some_and(exists)
    }

    /// The checks `mise run` makes on a task's `secrets` that the task and config decide: the
    /// static ones, a sandbox that would drop a key, an `[env]` key that collides with one,
    /// and the source catalog when the source may be used (not in safe mode, every declaring
    /// file trusted). `mise run` flags (`--deny-env`, `--allow-env`) can still change the
    /// sandbox result there.
    async fn validate_secret_references(
        task: &Task,
        config: &Arc<Config>,
        cache: &crate::secrets::TaskSecretsCache,
    ) -> Vec<ValidationIssue> {
        if task.secret_names().is_empty() {
            return vec![];
        }
        let check = crate::secrets::check_task_secrets(config, task, cache).await;
        let mut issues = vec![];
        for problem in check.problems {
            let rendered = problem.render();
            let (message, details) = match rendered.split_once('\n') {
                Some((first, rest)) => (first.to_string(), Some(rest.trim().to_string())),
                None => (rendered, None),
            };
            issues.push(ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Error,
                category: "secrets".to_string(),
                message,
                details,
            });
        }
        if check.catalog_skipped {
            issues.push(ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Info,
                category: "secrets".to_string(),
                message: "secrets: catalog check skipped (safe mode or untrusted config)"
                    .to_string(),
                details: None,
            });
        }
        if check.fnox_missing {
            issues.push(ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Warning,
                category: "secrets".to_string(),
                message: "secrets: the fnox CLI was not found, so the task's secrets were not checked against it".to_string(),
                details: Some("add it with: mise use fnox".to_string()),
            });
        }
        issues
    }

    /// A `daemons` entry naming something no `[daemons]` section declares fails
    /// the run, so it belongs here with the other missing references. A name
    /// still holding a template is left alone; it is resolved per invocation.
    async fn validate_daemon_references(task: &Task, config: &Arc<Config>) -> Vec<ValidationIssue> {
        // `false` and an empty list request nothing, so a run never reads
        // `[daemons]` for this task and neither should validation: a malformed
        // section elsewhere must not fail a task that would run fine.
        if !crate::daemons::tasks::declares_daemons(task) {
            return vec![];
        }
        let Some(daemons) = &task.daemons else {
            return vec![];
        };
        // Resolve in the task's own project, the scope a run uses. In a
        // monorepo the daemon may be declared by a subproject, or a same-named
        // one in the caller's project may not be the one that would start.
        let invalid = |err: jdx_err::Report| {
            vec![ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Error,
                category: "invalid-daemon-config".to_string(),
                message: format!("cannot read [daemons] for this task: {err}"),
                details: Some("fix the [daemons] declarations this task depends on".to_string()),
            }]
        };
        // Resolve in the task's own project, the scope a run uses. In a
        // monorepo the daemon may be declared by a subproject, or a same-named
        // one in the caller's project may not be the one that would start.
        let scoped = match &task.config_root {
            Some(root) => crate::daemons::glue::config_for_root(config, root).await,
            None => Ok(config.clone()),
        };
        // A malformed declaration fails the run, so it has to fail validation
        // too rather than being reported as no issues at all.
        let scoped = match scoped {
            Ok(scoped) => scoped,
            Err(err) => return invalid(err),
        };
        let set = match scoped.daemons() {
            Ok(set) => set,
            Err(err) => return invalid(jdx_err::err!("{err}")),
        };
        daemons
            .names()
            .filter(|name| {
                !crate::tera::contains_template_syntax(name) && !set.daemons.contains_key(*name)
            })
            .map(|name| ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Error,
                category: "missing-daemon".to_string(),
                message: format!("requires daemon '{name}', which is not defined in [daemons]"),
                details: Some("declare it in [daemons] or remove it from this task".to_string()),
            })
            .collect()
    }

    fn validate_missing_references(
        &self,
        task: &Task,
        all_tasks: &BTreeMap<String, Task>,
        reference_tasks: Option<&BTreeMap<String, Task>>,
    ) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Check all dependency types
        let all_deps = task
            .depends
            .iter()
            .map(|d| ("depends", d))
            .chain(task.depends_post.iter().map(|d| ("depends_post", d)))
            .chain(task.wait_for.iter().map(|d| ("wait_for", d)));

        for (dep_type, dep) in all_deps {
            if dep.optional {
                // Graph construction above still validates the selector and reports matcher
                // errors. Only the later missing-reference check is skipped here.
                continue;
            }
            let dep_name = &dep.task;
            // A tag selects at run time, like a wildcard
            if dep_name.is_empty() {
                continue;
            }
            // Skip pattern wildcards for now (they're resolved at runtime)
            if dep_name.contains('*') || dep_name.contains('?') {
                continue;
            }

            // Check if task exists
            if !Self::task_exists(all_tasks, dep_name, task, reference_tasks) {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "missing-dependency".to_string(),
                    message: format!("Dependency '{}' not found", dep_name),
                    details: Some(format!(
                        "Referenced in '{}' but no matching task exists",
                        dep_type
                    )),
                });
            }
        }

        issues
    }

    async fn validate_usage_spec(&self, task: &Task, config: &Arc<Config>) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Try to parse the usage spec
        match task.parse_usage_spec_for_validation(config).await {
            Ok(_spec) => {
                // Successfully parsed
            }
            Err(e) => {
                // An unparseable spec is not fatal at runtime, but the task then runs with
                // its declared arguments silently ignored, so it fails validation.
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "usage-parse-error".to_string(),
                    message: "Failed to parse usage specification".to_string(),
                    details: Some(format!("{:#}", e)),
                });
            }
        }

        // If task has explicit usage field, validate it's not empty
        if !task.usage.is_empty() {
            // Check if usage contains common USAGE directive errors
            if task.usage.contains("#USAGE") || task.usage.contains("# USAGE") {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Warning,
                    category: "usage-directive".to_string(),
                    message: "Usage field contains directive markers".to_string(),
                    details: Some(
                        "The 'usage' field should contain the spec directly, not #USAGE directives"
                            .to_string(),
                    ),
                });
            }
        }

        issues
    }

    fn validate_timeout(&self, task: &Task) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        if let Some(ref timeout) = task.timeout {
            // Try to parse as duration
            if let Err(e) = duration::parse_duration(timeout) {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "invalid-timeout".to_string(),
                    message: format!("Invalid timeout format: '{}'", timeout),
                    details: Some(format!("Parse error: {}", e)),
                });
            }
        }

        issues
    }

    fn validate_aliases(
        &self,
        task: &Task,
        all_tasks: &BTreeMap<String, Task>,
    ) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Build a map of aliases to tasks
        let mut alias_map: HashMap<String, Vec<String>> = HashMap::new();
        for t in all_tasks.values() {
            for alias in &t.aliases {
                alias_map
                    .entry(alias.clone())
                    .or_default()
                    .push(t.name.clone());
            }
        }

        // Check for conflicts - only report once for the first task alphabetically
        for alias in &task.aliases {
            if let Some(tasks) = alias_map.get(alias)
                && tasks.len() > 1
            {
                // Only report the conflict for the first task (alphabetically) to avoid duplicates
                let mut sorted_tasks = tasks.clone();
                sorted_tasks.sort();
                if sorted_tasks[0] == task.name {
                    issues.push(ValidationIssue {
                        task: task.name.clone(),
                        severity: Severity::Error,
                        category: "alias-conflict".to_string(),
                        message: format!("Alias '{}' is used by multiple tasks", alias),
                        details: Some(format!("Tasks: {}", tasks.join(", "))),
                    });
                }
            }

            // Check if alias conflicts with a task name
            if all_tasks.contains_key(alias) {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "alias-conflict".to_string(),
                    message: format!("Alias '{}' conflicts with task name", alias),
                    details: Some(format!("A task named '{}' already exists", alias)),
                });
            }
        }

        issues
    }

    fn validate_file_existence(&self, task: &Task) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        if let Some(ref file) = task.file {
            if !file.exists() {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "missing-file".to_string(),
                    message: format!("Task file not found: {}", file::display_path(file)),
                    details: None,
                });
            } else if !file::is_executable(file) {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Warning,
                    category: "not-executable".to_string(),
                    message: format!("Task file is not executable: {}", file::display_path(file)),
                    details: Some(file::make_executable_hint(file)),
                });
            }
        }

        issues
    }

    async fn validate_directory(&self, task: &Task, config: &Arc<Config>) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        if let Some(ref dir) = task.dir {
            // Try to render the directory template
            if contains_template_syntax(dir) {
                // Contains template syntax - try to render it
                match task.dir(config).await {
                    Ok(rendered_dir) => {
                        if let Some(rendered) = rendered_dir
                            && !rendered.exists()
                        {
                            issues.push(ValidationIssue {
                                task: task.name.clone(),
                                severity: Severity::Warning,
                                category: "missing-directory".to_string(),
                                message: format!(
                                    "Task directory does not exist: {}",
                                    file::display_path(&rendered)
                                ),
                                details: Some(format!("Template: {}", dir)),
                            });
                        }
                    }
                    Err(e) => {
                        issues.push(ValidationIssue {
                            task: task.name.clone(),
                            severity: Severity::Error,
                            category: "invalid-directory-template".to_string(),
                            message: "Failed to render directory template".to_string(),
                            details: Some(format!("Template: {}, Error: {:#}", dir, e)),
                        });
                    }
                }
            } else {
                // Static path - check if it exists
                let dir_path = PathBuf::from(dir);
                if dir_path.is_absolute() && !dir_path.exists() {
                    issues.push(ValidationIssue {
                        task: task.name.clone(),
                        severity: Severity::Warning,
                        category: "missing-directory".to_string(),
                        message: format!("Task directory does not exist: {}", dir),
                        details: None,
                    });
                }
            }
        }

        issues
    }

    fn validate_shell(&self, task: &Task) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        if let Some(ref shell) = task.shell {
            // Parse shell command (could be "bash -c" or just "bash")
            let shell_parts: Vec<&str> = shell.split_whitespace().collect();
            if let Some(shell_cmd) = shell_parts.first() {
                // Check if it's an absolute path
                let shell_path = PathBuf::from(shell_cmd);
                if shell_path.is_absolute() && !shell_path.exists() {
                    issues.push(ValidationIssue {
                        task: task.name.clone(),
                        severity: Severity::Error,
                        category: "invalid-shell".to_string(),
                        message: format!("Shell command not found: {}", shell_cmd),
                        details: Some(format!("Full shell: {}", shell)),
                    });
                }
            }
        }

        issues
    }

    /// Warns when `run` relies on POSIX shell syntax that `cmd.exe` does not understand and the
    /// task gives Windows nothing else to run: no `run_windows` and no `shell`.
    fn validate_windows_portability(task: &Task) -> Vec<ValidationIssue> {
        // a blank `shell` is ignored at runtime, so the task still runs under cmd
        if task.shell.as_deref().is_some_and(|s| !s.trim().is_empty())
            || task.run_windows_declared
            || !task.run_windows.is_empty()
            || !windows_inline_shell_is_cmd()
        {
            return vec![];
        }
        let mut found: Vec<&'static str> = Vec::new();
        let mut check = |script: &str| {
            // A script with a shebang runs under its own interpreter, not the inline shell; the
            // runtime trims leading whitespace before it looks.
            if script.trim_start().starts_with("#!") {
                return;
            }
            for construct in posix_only_constructs(script) {
                if !found.contains(&construct) {
                    found.push(construct);
                }
            }
        };
        for entry in &task.run {
            match entry {
                crate::task::RunEntry::Script(script) => check(script),
                crate::task::RunEntry::Parallel { parallel } => {
                    parallel.iter().for_each(|script| check(script))
                }
                crate::task::RunEntry::SingleTask { .. }
                | crate::task::RunEntry::TaskGroup { .. } => {}
            }
        }
        if found.is_empty() {
            return vec![];
        }
        vec![ValidationIssue {
            task: task.name.clone(),
            severity: Severity::Warning,
            category: "windows-portability".to_string(),
            message: format!(
                "`run` uses {} that Windows' default shell (cmd) does not understand",
                found.join(" and ")
            ),
            details: Some(
                "Add `run_windows` or `shell`, or move the logic into the invoked program or a \
                 template such as {{ get_env(name=\"VAR\", default=\"value\") }}"
                    .to_string(),
            ),
        }]
    }

    fn validate_source_patterns(&self, task: &Task) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        let validate = |raw: &str, issues: &mut Vec<ValidationIssue>| {
            // Strip `!` prefix (negation) or `\!` escape before validating.
            let pattern = raw
                .strip_prefix('!')
                .or_else(|| raw.strip_prefix("\\!"))
                .unwrap_or(raw);
            if let Err(e) = globset::GlobBuilder::new(pattern).build() {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "invalid-glob-pattern".to_string(),
                    message: format!("Invalid source glob pattern: '{}'", raw),
                    details: Some(format!("{}", e)),
                });
            }
        };

        for source in &task.sources {
            validate(source, &mut issues);
        }

        issues
    }

    fn validate_output_patterns(&self, task: &Task) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Validate output patterns if they exist
        let paths = task.outputs.patterns();
        for path in paths {
            // Try to compile as glob pattern
            if let Err(e) = globset::GlobBuilder::new(&path).build() {
                issues.push(ValidationIssue {
                    task: task.name.clone(),
                    severity: Severity::Error,
                    category: "invalid-glob-pattern".to_string(),
                    message: format!("Invalid output glob pattern: '{}'", path),
                    details: Some(format!("{}", e)),
                });
            }
        }

        issues
    }

    fn validate_run_entries(
        &self,
        task: &Task,
        all_tasks: &BTreeMap<String, Task>,
        reference_tasks: Option<&BTreeMap<String, Task>>,
    ) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Validate run entries
        for entry in task.run() {
            match entry {
                crate::task::RunEntry::Script(script) => {
                    // Check if script is empty
                    if script.trim().is_empty() {
                        issues.push(ValidationIssue {
                            task: task.name.clone(),
                            severity: Severity::Warning,
                            category: "empty-script".to_string(),
                            message: "Task contains empty script entry".to_string(),
                            details: None,
                        });
                    }
                }
                crate::task::RunEntry::Parallel { parallel } => {
                    if parallel.is_empty() || parallel.iter().any(|s| s.trim().is_empty()) {
                        issues.push(ValidationIssue {
                            task: task.name.clone(),
                            severity: Severity::Warning,
                            category: "empty-script".to_string(),
                            message: "Task contains an empty parallel script entry".to_string(),
                            details: None,
                        });
                    }
                }
                crate::task::RunEntry::SingleTask {
                    task: task_name, ..
                } => {
                    // Strip inline arguments before checking existence, matching runtime behavior
                    let (name, _) = crate::task::task_list::split_task_spec(task_name);
                    if !Self::task_exists(all_tasks, name, task, reference_tasks) {
                        issues.push(ValidationIssue {
                            task: task.name.clone(),
                            severity: Severity::Error,
                            category: "missing-task-reference".to_string(),
                            message: format!("Task '{}' referenced in run entry not found", name),
                            details: None,
                        });
                    }
                }
                crate::task::RunEntry::TaskGroup { tasks } => {
                    // Strip inline arguments before checking existence, matching runtime behavior
                    for task_name in tasks {
                        let (name, _) = crate::task::task_list::split_task_spec(task_name);
                        if !Self::task_exists(all_tasks, name, task, reference_tasks) {
                            issues.push(ValidationIssue {
                                task: task.name.clone(),
                                severity: Severity::Error,
                                category: "missing-task-reference".to_string(),
                                message: format!("Task '{}' in task group not found", name),
                                details: Some("Referenced in parallel task group".to_string()),
                            });
                        }
                    }
                }
            }
        }

        // Check if task has no run entries and no file
        // Allow tasks with dependencies but no run entries (meta/group tasks), and tasks whose
        // only job is to start daemons
        // Check both platforms' commands, not just this one's: an empty `run_windows` beside a
        // `run` skips the task on Windows, and a `run_windows` alone skips it everywhere else
        if task.run.is_empty()
            && task.run_windows.is_empty()
            && task.file.is_none()
            && task.depends.is_empty()
            && task.depends_post.is_empty()
            && !crate::daemons::tasks::declares_daemons(task)
        {
            issues.push(ValidationIssue {
                task: task.name.clone(),
                severity: Severity::Error,
                category: "no-execution".to_string(),
                message: "Task has no executable content".to_string(),
                details: Some(
                    "Task must have either 'run', 'run_windows', 'file', 'depends', or 'daemons' \
                     defined"
                        .to_string(),
                ),
            });
        }

        issues
    }

    fn output_json(&self, results: &ValidationResults) -> Result<()> {
        let json = serde_json::to_string_pretty(results)?;
        miseprintln!("{}", json);
        Ok(())
    }

    fn output_human(&self, results: &ValidationResults) -> Result<()> {
        if results.issues.is_empty() {
            miseprintln!(
                "{}",
                console_style(format!(
                    "✓ All {} task(s) validated successfully",
                    results.tasks_validated
                ))
                .green()
            );
            return Ok(());
        }

        // Group issues by task
        let mut issues_by_task: IndexMap<String, Vec<&ValidationIssue>> = IndexMap::new();
        for issue in &results.issues {
            issues_by_task
                .entry(issue.task.clone())
                .or_insert_with(Vec::new)
                .push(issue);
        }

        // Print summary
        miseprintln!(
            "\n{} task(s) validated with {} issue(s):\n",
            console_style(results.tasks_validated).bold(),
            console_style(results.errors + results.warnings).bold()
        );

        if results.errors > 0 {
            miseprintln!(
                "  {} {}",
                console_style("✗").red().bold(),
                console_style(format!("{} error(s)", results.errors))
                    .red()
                    .bold()
            );
        }
        if results.warnings > 0 {
            miseprintln!(
                "  {} {}",
                console_style("⚠").yellow().bold(),
                console_style(format!("{} warning(s)", results.warnings))
                    .yellow()
                    .bold()
            );
        }

        miseprintln!();

        // Print issues grouped by task
        for (task_name, task_issues) in issues_by_task {
            miseprintln!(
                "{} {}",
                console_style("Task:").bold(),
                console_style(&task_name).cyan()
            );

            for issue in task_issues {
                let severity_icon = match issue.severity {
                    Severity::Error => console_style("✗").red().bold(),
                    Severity::Warning => console_style("⚠").yellow().bold(),
                    Severity::Info => console_style("ℹ").cyan().bold(),
                };

                miseprintln!(
                    "  {} {} [{}]",
                    severity_icon,
                    console_style(&issue.message).bold(),
                    console_style(&issue.category).dim()
                );

                if let Some(ref details) = issue.details {
                    for line in details.lines() {
                        miseprintln!("      {}", console_style(line).dim());
                    }
                }
            }

            miseprintln!();
        }

        Ok(())
    }
}

/// Whether inline commands run under `cmd` on Windows, as they do by default.
fn windows_inline_shell_is_cmd() -> bool {
    let settings = crate::config::Settings::get();
    let args = settings.windows_default_inline_shell_args.trim();
    let Some(program) = args.split_whitespace().next() else {
        // an empty setting falls back to the default, `cmd /c`
        return true;
    };
    let program = program.trim_matches('"').replace('\\', "/");
    let program = program.rsplit('/').next().unwrap_or_default();
    program.eq_ignore_ascii_case("cmd") || program.eq_ignore_ascii_case("cmd.exe")
}

/// Masks Tera syntax, which is rendered before the shell sees the script: an expression becomes
/// a placeholder word, and statements and comments disappear. The body of a block statement
/// (`if`, `for`, `set`, ...) is dropped too, since whether it renders is only known at run time,
/// and a `raw` body stays as written. The flag says a dropped part could add or remove a double
/// quote, so which text is quoted is unknown.
fn mask_templates(script: &str) -> (String, bool) {
    const BLOCKS: [&str; 5] = ["if", "for", "macro", "block", "filter"];
    let mut out = String::with_capacity(script.len());
    let mut rest = script;
    let mut depth = 0usize;
    let mut quotes_unknown = false;
    'outer: while !rest.is_empty() {
        for (open, close) in [("{{", "}}"), ("{%", "%}"), ("{#", "#}")] {
            if let Some(after) = rest.strip_prefix(open)
                && let Some(end) = after.find(close)
            {
                let mut next = &after[end + close.len()..];
                match open {
                    "{{" if depth == 0 => out.push('x'),
                    "{{" => quotes_unknown = true,
                    "{%" => {
                        let tag = after[..end].trim_matches(['-', '+', ' ', '\t', '\n', '\r']);
                        let name = tag.split_whitespace().next().unwrap_or_default();
                        if name == "raw" {
                            let (body, after_raw) = split_raw_body(next);
                            if depth == 0 {
                                out.push_str(body);
                            } else {
                                quotes_unknown |= body.contains('"');
                            }
                            next = after_raw;
                        } else if BLOCKS.contains(&name) || (name == "set" && !tag.contains('=')) {
                            depth += 1;
                        } else if name
                            .strip_prefix("end")
                            .is_some_and(|n| n == "set" || BLOCKS.contains(&n))
                        {
                            depth = depth.saturating_sub(1);
                        }
                    }
                    _ => {}
                }
                rest = next;
                continue 'outer;
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        if depth == 0 {
            out.push(c);
        } else if c == '"' {
            quotes_unknown = true;
        }
        rest = &rest[c.len_utf8()..];
    }
    (out, quotes_unknown)
}

/// Splits the text after `{% raw %}` into the body and what follows `{% endraw %}`.
fn split_raw_body(text: &str) -> (&str, &str) {
    let mut from = 0;
    while let Some(start) = text[from..].find("{%").map(|i| from + i) {
        // look for the close after the open, so `{%}` is not read as a whole tag
        if let Some(end) = text[start + 2..].find("%}").map(|i| start + 2 + i) {
            let tag = text[start + 2..end].trim_matches(['-', '+', ' ', '\t', '\n', '\r']);
            if tag == "endraw" {
                return (&text[..start], &text[end + 2..]);
            }
            from = end + 2;
        } else {
            break;
        }
    }
    (text, "")
}

/// The POSIX-only constructs in a script that `cmd.exe` does not interpret.
fn posix_only_constructs(script: &str) -> Vec<&'static str> {
    const PARAMETER_EXPANSION: &str = "POSIX parameter expansion (`${VAR:-default}`)";
    const SINGLE_QUOTES: &str = "single-quoted arguments (`'...'`)";
    let (masked, quotes_unknown) = mask_templates(script);
    let chars: Vec<char> = masked.chars().collect();
    let mut found = Vec::new();
    let mut in_double = false;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            // a backslash escapes the next character, so `\\"` ends nothing
            '\\' => i += 1,
            '"' => in_double = !in_double,
            '$' if chars.get(i + 1) == Some(&'{')
                && !found.contains(&PARAMETER_EXPANSION)
                && is_parameter_expansion(&chars[i + 2..]) =>
            {
                found.push(PARAMETER_EXPANSION);
            }
            // Inside double quotes a `'` is a literal character for cmd and for the program,
            // so only a `'` that opens a word outside them is a delimiter the shell would strip.
            // Nothing in a single-quoted span is expanded, so it is skipped whole.
            '\'' if !in_double
                && !quotes_unknown
                && (i == 0 || chars[i - 1].is_whitespace() || chars[i - 1] == '=') =>
            {
                if let Some(close) = chars[i + 1..].iter().position(|&c| c == '\'') {
                    let end = i + 1 + close;
                    if chars.get(end + 1).is_none_or(|c| {
                        c.is_whitespace() || matches!(c, '&' | '|' | ';' | '<' | '>' | ')')
                    }) {
                        if !found.contains(&SINGLE_QUOTES) {
                            found.push(SINGLE_QUOTES);
                        }
                        i = end;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    found
}

/// Whether `rest`, the text after `${`, is `NAME:-`, `NAME:+`, `NAME:?` or `NAME:=`.
fn is_parameter_expansion(rest: &[char]) -> bool {
    let name_len = rest
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
        .count();
    name_len > 0
        && !rest[0].is_ascii_digit()
        && rest.get(name_len) == Some(&':')
        && matches!(rest.get(name_len + 1), Some('-' | '+' | '?' | '='))
}

fn cycle_issue(path: &[String]) -> ValidationIssue {
    let task = path
        .first()
        .map(String::as_str)
        .unwrap_or("task graph")
        .to_string();
    ValidationIssue {
        task,
        severity: Severity::Error,
        category: "circular-dependency".to_string(),
        message: "Circular dependency detected".to_string(),
        details: Some(format!(
            "circular dependency detected: {}",
            path.iter().join(" -> ")
        )),
    }
}

fn push_cycle_issue(
    issues: &mut Vec<ValidationIssue>,
    reported_cycles: &mut HashSet<Vec<TaskKey>>,
    cycle: &TaskCycleError,
) {
    for (path, keys) in cycle.paths().iter().zip(cycle.keys()) {
        if reported_cycles.insert(canonical_cycle(keys)) {
            issues.push(cycle_issue(path));
        }
    }
}

fn canonical_cycle<T: Clone + Ord>(path: &[T]) -> Vec<T> {
    let path = if path.len() > 1 && path.first() == path.last() {
        &path[..path.len() - 1]
    } else {
        path
    };
    (0..path.len())
        .map(|offset| {
            path.iter()
                .cycle()
                .skip(offset)
                .take(path.len())
                .cloned()
                .collect::<Vec<_>>()
        })
        .min()
        .unwrap_or_default()
}

fn graph_error_issue(task: &str, details: String) -> ValidationIssue {
    ValidationIssue {
        task: task.to_string(),
        severity: Severity::Error,
        category: "dependency-graph-error".to_string(),
        message: "Failed to build task dependency graph".to_string(),
        details: Some(details),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_key(name: &str, value: &str) -> TaskKey {
        (
            name.to_string(),
            Vec::new(),
            vec![("TARGET".to_string(), value.to_string())],
            crate::task::TaskRunPhase::Normal,
            false,
        )
    }

    #[test]
    fn posix_only_constructs_are_found() {
        let single = "single-quoted arguments (`'...'`)";
        let expansion = "POSIX parameter expansion (`${VAR:-default}`)";
        for script in [
            "run --mode ${MODE:-auto}",
            "echo ${A:+yes}",
            "echo ${A:?missing}",
            "echo ${A:=x}",
            "echo ${MODE:-auto} {% if false %}x{% endif %}",
            "echo {% raw %}${A:-b}{% if %}{% endraw %}",
            "echo {% raw %}{%}{% endraw %} ${A:-b}",
        ] {
            assert_eq!(posix_only_constructs(script), vec![expansion], "{script}");
        }
        for script in [
            "python3 -c 'import sys; print(sys.argv[1:])' ok",
            "echo 'hi'",
            "FOO='a b' cmd",
        ] {
            assert_eq!(posix_only_constructs(script), vec![single], "{script}");
        }
        assert_eq!(
            posix_only_constructs("echo 'a' ${B:-c}"),
            vec![single, expansion]
        );
        for script in [
            "python -c 'print(1)'&&echo done",
            "python -c 'print(1)'; echo done",
            "echo 'a'|more",
            "echo '${A:-b}'",
            "echo 'a'>out.txt",
            r#"echo "\\" 'hi'"#,
        ] {
            assert_eq!(posix_only_constructs(script), vec![single], "{script}");
        }
    }

    #[test]
    fn portable_scripts_are_not_flagged() {
        for script in [
            "echo hello",
            "echo $HOME ${HOME} %HOME%",
            r#"python -c "print('hi')""#,
            "echo it's fine",
            "echo don't 'quote",
            r#"echo \"it's\" 'x"#,
            "echo {{ 'hello' }} {% if true %}x{% endif %} {# 'c' {% if %} #}",
            "python -c {% if true %}\"{% endif %}print( 'hi' ){% if true %}\"{% endif %}",
            "python -c {% if true %}{{ '\"' }}{% endif %}print( 'hi' ){% if true %}{{ '\"' }}{% endif %}",
            "echo {% set x %}'a' ${B:-c}{% endset %}ok {{ x }}",
            "echo {% if false %}'hi'{% endif %} {% for a in b %}{% if c %}'x'{% endif %}'y'{% endfor %}",
            "echo ${1:-x} ${#VAR} {{ get_env(name=\"A\", default=\"b\") }}",
        ] {
            assert!(posix_only_constructs(script).is_empty(), "{script}");
        }
    }

    #[test]
    fn cycle_identity_includes_environment_values() {
        let red = vec![
            task_key("build", "red"),
            task_key("test", "red"),
            task_key("build", "red"),
        ];
        let blue = vec![
            task_key("build", "blue"),
            task_key("test", "blue"),
            task_key("build", "blue"),
        ];

        assert_ne!(canonical_cycle(&red), canonical_cycle(&blue));
    }
}
