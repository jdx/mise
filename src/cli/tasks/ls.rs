use std::sync::Arc;

use crate::config::{self, Config, Settings};
use crate::dirs;
use crate::file;
use crate::file::display_rel_path;
use crate::task::task_fetcher::TaskFetcher;
use crate::task::task_list::find_non_executable_task_files;
use crate::task::{Task, remove_spec_commands};
use crate::ui::table::MiseTable;
use comfy_table::{Attribute, Cell, Row};
use itertools::Itertools;
use jdx_err::{Result, bail};
use serde_json::json;

/// List available tasks
///
/// Lists tasks from `[tasks]` in your config files and from task directories
/// such as `mise-tasks/`, `.mise-tasks/`, and `.mise/tasks/`, including global
/// tasks in `~/.config/mise/tasks/`. Tasks from parent directories and the
/// global config are included; a project task overrides a global task with the
/// same name. With `task.ls_global = false`, global tasks are listed only when
/// no project task is left to show. In a monorepo, `--all` also lists tasks
/// from sibling projects.
///
/// See https://mise.jdx.dev/tasks/task-discovery.html
#[derive(Debug, usage_rs::Args)]
#[usage(
    after_long_help = AFTER_LONG_HELP,
    example("mise tasks ls", help = "List tasks"),
    example("mise tasks ls --hidden", help = "Include hidden tasks"),
    example("mise tasks ls --all", help = "List tasks from every monorepo project"),
    example("mise tasks ls --tag lint", help = "List the tasks tagged \"lint\""),
    example(
        "mise tasks ls --name-only | fzf",
        help = "Pick a task name interactively"
    )
)]
pub(crate) struct TasksLs {
    /// Only show global tasks
    #[usage(short, long, overrides = ["local", "no_global", "include_global"], verbatim_doc_comment)]
    pub global: bool,

    /// Output in JSON format
    #[usage(short = 'J', long, verbatim_doc_comment)]
    pub json: bool,

    /// Deprecated alias for --no-global
    ///
    /// Removed in mise 2027.7.0.
    #[usage(short, long, overrides = ["global", "no_global", "include_global"], verbatim_doc_comment)]
    pub local: bool,

    /// Only show non-global tasks
    #[usage(long, overrides = ["global", "local", "include_global"], verbatim_doc_comment)]
    pub no_global: bool,

    /// Show global tasks alongside the project's tasks, even when
    /// `task.ls_global` is `false`
    #[usage(long, overrides = ["global", "local", "no_global"], verbatim_doc_comment)]
    pub include_global: bool,

    /// Show all columns
    #[usage(short = 'x', long, verbatim_doc_comment)]
    pub extended: bool,

    /// Include tasks from every project in the monorepo, not only the current
    /// directory's hierarchy
    #[usage(short, long)]
    pub all: bool,

    /// Display tasks for usage completion
    #[usage(long, hide = true)]
    pub complete: bool,

    /// The word being completed, so `--complete` offers only the spellings that fit it
    #[usage(long, hide = true, value_name = "WORD")]
    pub complete_word: Option<String>,

    /// Show hidden tasks
    #[usage(long, verbatim_doc_comment)]
    pub hidden: bool,

    /// Print only task names, one per line (for fzf and similar tools)
    #[usage(
        long,
        verbatim_doc_comment,
        conflicts = ["json", "extended", "usage"]
    )]
    pub name_only: bool,

    /// Only show tasks that have this tag; repeat to accept any of several
    #[usage(long, value_name = "TAG", verbatim_doc_comment)]
    pub tag: Vec<String>,

    /// Do not print the table header
    #[usage(long, alias = "no-headers", verbatim_doc_comment)]
    pub no_header: bool,

    /// Column to sort by (default: name)
    #[usage(long, value_name = "COLUMN", verbatim_doc_comment, value_enum)]
    pub sort: Option<SortColumn>,

    /// Sort direction (default: asc)
    #[usage(long, verbatim_doc_comment, value_enum)]
    pub sort_order: Option<SortOrder>,

    #[usage(long, hide = true)]
    pub usage: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum)]
pub(crate) enum SortColumn {
    Name,
    Alias,
    Description,
    Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum)]
pub(crate) enum SortOrder {
    Asc,
    Desc,
}

impl TasksLs {
    pub(super) fn merge(mut self, later: Self) -> Result<Self> {
        if later.global || later.local || later.no_global || later.include_global {
            self.global = later.global;
            self.local = later.local;
            self.no_global = later.no_global;
            self.include_global = later.include_global;
        }
        self.json |= later.json;
        self.extended |= later.extended;
        self.all |= later.all;
        self.complete |= later.complete;
        self.complete_word = later.complete_word.or(self.complete_word);
        self.hidden |= later.hidden;
        self.name_only |= later.name_only;
        self.no_header |= later.no_header;
        self.tag.extend(later.tag);
        self.sort = later.sort.or(self.sort);
        self.sort_order = later.sort_order.or(self.sort_order);
        self.usage |= later.usage;
        if self.name_only && (self.json || self.extended || self.usage) {
            bail!("--name-only cannot be used with --json, --extended, or --usage");
        }
        Ok(self)
    }

    pub(super) fn has_options(&self) -> bool {
        self.json || self.has_non_json_options()
    }

    pub(super) fn has_non_json_options(&self) -> bool {
        self.global
            || self.local
            || self.no_global
            || self.include_global
            || self.extended
            || self.all
            || self.complete
            || self.complete_word.is_some()
            || self.hidden
            || self.name_only
            || self.no_header
            || !self.tag.is_empty()
            || self.sort.is_some()
            || self.sort_order.is_some()
            || self.usage
    }

    pub(super) async fn run(self) -> Result<()> {
        use crate::task::TaskLoadContext;
        use crate::task::task_list::GlobalTasks;

        if self.local {
            crate::deprecated_at!(
                "2027.1.0",
                "2027.7.0",
                "cli.tasks-ls.local",
                "`mise tasks ls --local` is deprecated. Use `mise tasks ls --no-global` instead."
            );
        }

        let config = Config::get().await?;

        // Create context based on --all flag or when generating completions/usage specs
        // to ensure monorepo tasks (e.g., `//app:task`) are available for autocomplete.
        let no_global = self.local || self.no_global;
        let ctx = if self.complete || self.usage {
            // `mise run --global <TAB>` offers a global task that a project task shadows,
            // so these load the scope on its own rather than filter the merged tasks.
            let globals = if self.global {
                GlobalTasks::Only
            } else if no_global {
                GlobalTasks::Exclude
            } else {
                GlobalTasks::Include
            };
            Some(TaskLoadContext {
                globals,
                ..TaskLoadContext::all()
            })
        } else if self.all {
            Some(TaskLoadContext::all())
        } else {
            None
        };

        let all_tasks = config.tasks_with_context(ctx.as_ref()).await?;

        let tasks = all_tasks
            .values()
            .filter(|t| self.hidden || !t.hide)
            .filter(|t| !no_global || !t.global)
            .filter(|t| !self.global || t.global)
            .cloned()
            .sorted_by(|a, b| self.sort(a, b))
            .collect::<Vec<Task>>();

        // Resolve remote task files before any operation that may need them
        // always pass no_cache=false as the command doesn't take no-cache argument
        // MISE_TASK_REMOTE_NO_CACHE env var is still respected if set
        let fetcher = TaskFetcher::for_inspection(false);
        // Completion output goes to the shell, so only the human-facing modes warn. Completion
        // also runs on a Tab press, which fetches nothing an untrusted config names: those tasks
        // complete from their TOML metadata, as in safe mode.
        let fetcher = if self.complete || self.usage {
            fetcher.without_warning().skipping_untrusted()
        } else {
            fetcher
        };
        let mut hidden_global = 0;
        let tasks = if self.hides_global_by_default() {
            // The project's tasks are fetched and tag-filtered on their own, and the global ones
            // only when none of them is left to show, so a hidden global task whose remote file
            // cannot be downloaded never stops the project's listing.
            let (globals, mut project): (Vec<Task>, Vec<Task>) =
                tasks.into_iter().partition(|t| t.global);
            fetcher.fetch_tasks(&config, &mut project).await?;
            self.retain_tagged(&mut project);
            if project.is_empty() {
                let mut globals = globals;
                fetcher.fetch_tasks(&config, &mut globals).await?;
                self.retain_tagged(&mut globals);
                globals
            } else {
                // Not fetched, so a tag from a remote file's header does not count here.
                hidden_global = globals
                    .iter()
                    .filter(|t| self.tag.is_empty() || t.has_any_tag(&self.tag))
                    .count();
                project
            }
        } else {
            let mut tasks = tasks;
            fetcher.fetch_tasks(&config, &mut tasks).await?;
            self.retain_tagged(&mut tasks);
            tasks
        };

        // Warn about non-executable files only when there are truly no tasks at all
        // (not just filtered out by --hidden/--local/--global)
        if all_tasks.is_empty()
            && let Some(cwd) = &*dirs::CWD
        {
            let includes = config::task_includes_for_dir(cwd, &config.config_files)?;
            let excludes = config::task_excludes_for_dir(cwd, &config.config_files)?;
            // One file is enough to act on, and `make_executable_hint` is the only thing that
            // knows what "make it executable" means on this platform. Bound to a local because
            // under edition 2024 an `if let` scrutinee temporary is dropped before the body runs.
            let non_executable = find_non_executable_task_files(&includes, &excludes);
            if let Some(path) = non_executable.first() {
                warn!(
                    "no tasks found, but non-executable files exist in task directories.\nFiles must be executable to be detected as tasks. {}",
                    file::make_executable_hint(path)
                );
            }
        }

        if self.complete {
            return self.complete(&config, tasks);
        } else if self.usage {
            self.display_usage(&config, tasks).await?;
        } else if self.json {
            self.display_json(&config, tasks).await?;
        } else if self.name_only {
            self.display_name_only(tasks)?;
        } else {
            self.display(tasks)?;
            if hidden_global > 0 {
                info!(
                    "{hidden_global} global task{} hidden by task.ls_global, use --include-global to list them",
                    if hidden_global == 1 { "" } else { "s" }
                );
            }
        }
        Ok(())
    }

    /// Whether `task.ls_global = false` leaves global tasks out of this listing.
    ///
    /// A scope flag decides on its own, and completion and usage specs list every task the
    /// shell can run. With no project task to show, such as outside a project, the caller lists
    /// the global tasks anyway rather than an empty table.
    fn hides_global_by_default(&self) -> bool {
        !Settings::get().task.ls_global
            && !(self.global || self.local || self.no_global || self.include_global)
            && !(self.complete || self.usage)
    }

    /// Keeps the tasks `--tag` selects. Run it after the fetch, so a remote task's
    /// `#MISE tags` header counts.
    fn retain_tagged(&self, tasks: &mut Vec<Task>) {
        if !self.tag.is_empty() {
            tasks.retain(|t| t.has_any_tag(&self.tag));
        }
    }

    fn display_name_only(&self, tasks: Vec<Task>) -> Result<()> {
        for t in tasks {
            mise_util::stdoutln!("{}", t.display_name)?;
        }
        Ok(())
    }

    fn complete(&self, config: &Config, tasks: Vec<Task>) -> Result<()> {
        let current_root = current_root_prefix(config);
        let word = self.complete_word.as_deref().unwrap_or_default();
        for t in tasks {
            // One line per task: a line break in a description would start a candidate of
            // its own, and a name with a control character cannot be completed anyway.
            let description: String = t
                .description
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let description = description.replace(":", "\\:");
            let names = completion_names(current_root.as_deref(), &t, word);
            for name in names {
                if name.chars().any(char::is_control) {
                    continue;
                }
                let name = name.replace(":", "\\:");
                mise_util::stdoutln!("{name}:{description}")?;
            }
        }
        Ok(())
    }

    fn display(&self, tasks: Vec<Task>) -> Result<()> {
        let mut table = MiseTable::new(
            self.no_header,
            if self.extended {
                &["Name", "Aliases", "Source", "Description"]
            } else {
                &["Name", "Description"]
            },
        );
        for task in tasks {
            table.add_row(self.task_to_row(&task));
        }
        table.print()
    }

    async fn display_usage(&self, config: &Arc<Config>, tasks: Vec<Task>) -> Result<()> {
        let mut usage = usage::Spec::default();
        let current_root = current_root_prefix(config);
        // Every task's own name, so an alias another task owns as a name is never offered
        // for the alias's task: a name wins when the task runs, and must when it completes.
        let task_names: std::collections::HashSet<String> = tasks
            .iter()
            .flat_map(|t| {
                let bare = current_root
                    .as_deref()
                    .and_then(|r| t.display_name.strip_prefix(r))
                    .map(str::to_string);
                std::iter::once(t.display_name.clone()).chain(bare)
            })
            .collect();
        for task in tasks {
            // Without experimental a `git::` file was not fetched, so its `#USAGE` header is
            // unknown; complete the task from its TOML metadata alone.
            let (mut task_spec, trusted) = match TaskFetcher::toml_only(&task) {
                Some(toml_only) => (
                    toml_only.parse_usage_spec_for_display(config).await?,
                    task.is_trusted(config).await,
                ),
                None => task.parse_usage_spec_for_completion(config).await?,
            };
            for (name, complete) in task_spec.complete {
                task_spec.cmd.complete.insert(name, complete);
            }
            // Completion runs the commands a spec names (`complete run=`, `mount`, ...) while
            // it parses the typed words. For a task nobody trusted, that is code from the
            // repository running before `mise run` was ever entered.
            if !trusted {
                remove_spec_commands(&mut task_spec.cmd);
            }
            // Absorb words the caller forwards to the task beyond what it declares, so
            // `mise run <task> -- --not-a-mise-flag` completes instead of erroring with
            // "unexpected word". This must NOT be spelled `-- ARGS_LAST`: jdx/usage#762
            // made an explicit `--` route the positional cursor onto the arg that declared
            // the separator, past earlier args, so a `--`-gated catch-all swallowed the
            // word being completed and `mise run <task> -- <TAB>` offered filenames
            // instead of the task's own choices. A plain trailing variadic takes the
            // overflow without hijacking `--`, and behaves the same on usage 4 and 5.
            task_spec.cmd.args.push(
                usage::SpecArgBuilder::new()
                    .name("ARGS")
                    .help("Arguments to pass to the tasks. Use \":::\" to separate tasks.")
                    .hide(true)
                    .var(true)
                    .build(),
            );
            let declared_aliases = task_spec.cmd.aliases.clone();
            let qualified: Vec<String> =
                match crate::task::extract_monorepo_path(&task.display_name) {
                    Some(path) => declared_aliases
                        .iter()
                        .map(|a| format!("//{}:{}", path, a))
                        .collect(),
                    None => vec![],
                };
            // An alias another task owns as a name is not offered for this one: a name wins
            // when the task runs, and must when it completes. Each full spelling is checked,
            // so `//apps/web:build` survives even though a root task is named `build`.
            let own_aliases: Vec<String> = declared_aliases
                .into_iter()
                .filter(|a| !task_names.contains(a))
                .collect();
            let prefixed_aliases: Vec<String> = qualified
                .into_iter()
                .filter(|a| !task_names.contains(a))
                .collect();
            // Aliases get no `:` form: they exist to save typing, and listing every spelling
            // of every alias crowds the candidates. `mise tasks ls` shows them.
            let shorthand = shorthand_names(current_root.as_deref(), &task);
            let bare = bare_names(current_root.as_deref(), &task);
            // The task's own names come first and its aliases last, so the primary name of a
            // command is never an alias that another task owns as its name.
            let spellings: Vec<String> = bare
                .iter()
                .chain(&shorthand)
                .chain(&own_aliases)
                .chain(&prefixed_aliases)
                .cloned()
                .collect();
            match self.complete_word.as_deref() {
                None => task_spec.cmd.aliases = spellings,
                Some(word) => {
                    // Every spelling still selects the task, so the words after it keep
                    // completing; only the ones that fit the typed word are offered.
                    let mut offered = completion_names(current_root.as_deref(), &task, word);
                    // An alias is offered under the prefix it is written with, so a path
                    // alias (`//apps/web:x`) follows `/` and a plain one the bare word.
                    let kind = |n: &str| match n.as_bytes().first() {
                        Some(b'/') => '/',
                        Some(b':') => ':',
                        _ => ' ',
                    };
                    let wanted = match word.as_bytes().first() {
                        Some(b'/') => '/',
                        Some(b':') => ':',
                        _ => ' ',
                    };
                    offered.extend(
                        own_aliases
                            .iter()
                            .chain(if wanted == '/' {
                                &prefixed_aliases[..]
                            } else {
                                &[]
                            })
                            .filter(|a| kind(a) == wanted)
                            .cloned(),
                    );
                    let all: Vec<String> = std::iter::once(task_spec.cmd.name.clone())
                        .chain(spellings)
                        .unique()
                        .collect();
                    let (shown, hidden): (Vec<_>, Vec<_>) =
                        all.into_iter().partition(|n| offered.contains(n));
                    match shown.split_first() {
                        Some((first, rest)) => {
                            task_spec.cmd.name = first.clone();
                            task_spec.cmd.aliases = rest.to_vec();
                        }
                        None => {
                            task_spec.cmd.aliases = vec![];
                            task_spec.cmd.hide = true;
                        }
                    }
                    task_spec.cmd.hidden_aliases = hidden;
                }
            }
            usage
                .cmd
                .subcommands
                .insert(task.display_name.clone(), task_spec.cmd);
        }
        miseprintln!("{}", usage.to_string());
        Ok(())
    }

    async fn display_json(&self, config: &Arc<Config>, tasks: Vec<Task>) -> Result<()> {
        let mut array_items: Vec<serde_json::Value> = Vec::with_capacity(tasks.len());
        // Reading history is best effort: a missing or unreadable record is no history.
        let history: std::collections::HashMap<String, _> =
            crate::task::task_history::TaskHistory::for_config(config)
                .summaries(None)
                .unwrap_or_default()
                .into_iter()
                .map(|summary| (summary.task.clone(), summary))
                .collect();
        for task in tasks {
            // Report the resolved dir (including any inherited task_config.dir)
            // so consumers see the directory the task will actually run in.
            let resolved_dir = match task.dir(config).await {
                Ok(dir) => dir.map(|p| p.to_string_lossy().to_string()),
                Err(err) => {
                    warn!("{err:#}");
                    None
                }
            };
            let env_strs: Vec<String> = task
                .env
                .0
                .iter()
                .chain(task.overlay_env.iter().map(|(d, _)| d))
                .map(|d| d.to_string())
                .collect();
            array_items.push(json!({
                "name": task.display_name,
                "aliases": task.aliases,
                "tags": task.tags,
                "description": task.description,
                "source": task.config_source.to_string_lossy(),
                "config_sources": task
                    .config_sources()
                    .iter()
                    .map(|source| source.to_string_lossy())
                    .collect::<Vec<_>>(),
                "depends": task.depends,
                "daemons": task.daemons,
                "secrets": task.secret_names(),
                "depends_post": task.depends_post,
                "wait_for": task.wait_for,
                "env": env_strs,
                "dir": resolved_dir,
                "hide": task.hide,
                "global": task.global,
                "raw": task.raw,
                "interactive": task.interactive,
                "sources": task.sources,
                "outputs": task.outputs,
                "cache": task.cache.clone().unwrap_or_default(),
                "shell": task.shell,
                "skip_if": task.skip_if,
                "mise_env": task.mise_env_as_written(),
                "lock": task.lock,
                "retry": task.retry,
                "quiet": task.quiet,
                "silent": task.silent,
                "tools": task.tools,
                "usage": task.usage,
                "timeout": task.timeout,
                "run": task.run(),
                "args": task.args,
                "file": task.file.as_ref().map(|p| p.to_string_lossy()),
                "history": history.get(&task.name),
            }));
        }
        miseprintln!("{}", serde_json::to_string_pretty(&array_items)?);
        Ok(())
    }

    fn sort(&self, a: &Task, b: &Task) -> std::cmp::Ordering {
        let cmp = match self.sort.unwrap_or(SortColumn::Name) {
            SortColumn::Alias => a.aliases.join(", ").cmp(&b.aliases.join(", ")),
            SortColumn::Description => a.description.cmp(&b.description),
            SortColumn::Source => a.config_source.cmp(&b.config_source),
            _ => a.name.cmp(&b.name),
        };

        match self.sort_order.unwrap_or(SortOrder::Asc) {
            SortOrder::Desc => cmp.reverse(),
            _ => cmp,
        }
    }

    fn task_to_row(&self, task: &Task) -> Row {
        let mut row = vec![Cell::new(&task.display_name).add_attribute(Attribute::Bold)];
        if self.extended {
            row.push(Cell::new(task.aliases.join(", ")));
            row.push(Cell::new(
                task.config_sources()
                    .iter()
                    .map(display_rel_path)
                    .join(", "),
            ));
        }
        row.push(Cell::new(&task.description).add_attribute(Attribute::Dim));
        row.into()
    }
}

/// The name prefix of the current config root's tasks, e.g. `//:` or `//apps/web:`, which
/// `:task` stands for. `None` outside a monorepo, where `:task` names nothing.
fn current_root_prefix(config: &Config) -> Option<String> {
    crate::task::expand_colon_task_syntax(":", config).ok()
}

/// The spellings of `task` to offer while `word` is being completed.
///
/// A task of the current config root has several spellings that run the same task (`test`,
/// `:test`, `//:test`), so offering all of them buries the list in duplicates. The prefix the
/// user typed says which one they want: `/` or `//` the absolute path, `:` the name qualified for the
/// current root, anything else (including nothing) the shortest name. A task of another config
/// root has no shorter spelling, so it keeps its `//` path.
fn completion_names(current_root: Option<&str>, task: &Task, word: &str) -> Vec<String> {
    let display = || task.display_name.clone();
    // A lone `/` is on its way to `//`, so it asks for the absolute path too.
    let names = if word.starts_with('/') {
        vec![display()]
    } else if word.starts_with(':') {
        shorthand_names(current_root, task)
    } else {
        let mut names = bare_names(current_root, task);
        // A task with no bare name is only reachable under its display name. One with a bare
        // name offers its display name (`node:web#build`) only once the typed word starts it:
        // for an empty word the shortest name is the one spelling.
        if names.is_empty()
            || (!task.display_name.starts_with("//")
                && !word.is_empty()
                && task.display_name.starts_with(word))
        {
            names.insert(0, display());
        }
        names
    };
    names.into_iter().unique().collect()
}

/// The `:name` spellings of a task of the current config root.
///
/// A task outside the root's own namespace (an inferred `node:web#build`) has no shorthand from
/// its display name, but `:build` expands to the same `//apps/web:build` as `build` does, so it
/// takes one for each bare name it is reachable by.
fn shorthand_names(current_root: Option<&str>, task: &Task) -> Vec<String> {
    match shorthand_name(current_root, task) {
        Some(name) => vec![name],
        None => bare_names(current_root, task)
            .into_iter()
            .map(|n| format!(":{n}"))
            .collect(),
    }
}

/// `:task` for a task of the current config root.
///
/// It runs the same task as its `//` name, but completion needs it as a candidate of its own:
/// a shell only offers candidates that extend the word being completed, so without one
/// `mise :bu<TAB>` matched nothing and fell back to completing file paths.
fn shorthand_name(current_root: Option<&str>, task: &Task) -> Option<String> {
    let name = task.display_name.strip_prefix(current_root?)?;
    Some(format!(":{name}"))
}

/// The bare names of a task of the current config root.
///
/// `mise run test` resolves to `//:test`, so `mise run te<TAB>` has to offer `test`: a shell
/// only offers candidates that extend the word being completed. A task whose display name is
/// not under the root (an inferred `node:web#build`) is still reached through a root-qualified
/// alias (`//apps/web:build`), so those give a bare name too.
fn bare_names(current_root: Option<&str>, task: &Task) -> Vec<String> {
    let Some(root) = current_root else {
        return vec![];
    };
    // A task of a sibling root (`//apps/api:x`) may carry an alias qualified with this root, but
    // running that spelling loads only this root's scope and its parents, so it is not found.
    let own_aliases = match task.display_name.strip_prefix("//") {
        None => true,
        Some(rest) => {
            let task_root = rest.split_once(':').map_or(rest, |(path, _)| path);
            let root_path = root.trim_start_matches("//").trim_end_matches(':');
            task_root.is_empty()
                || root_path == task_root
                || root_path.starts_with(&format!("{task_root}/"))
        }
    };
    let aliases: &[String] = if own_aliases { &task.aliases } else { &[] };
    let mut names: Vec<String> = std::iter::once(&task.display_name)
        .chain(aliases)
        .filter_map(|n| n.strip_prefix(root))
        // `node:web#build` is a workspace identity the resolver does not expand.
        .filter(|n| !n.is_empty() && !crate::task::is_workspace_project_task(n))
        .map(str::to_string)
        .collect();
    names.dedup();
    names
}

// TODO: fill this out

static AFTER_LONG_HELP: &str = color_print::cstr!(
    r###"<bold><underline>Deprecation:</underline></bold>

The `-l` and `--local` flags are deprecated in favor of `--no-global`. mise warns about
them from 2027.1.0 and removes them in 2027.7.0."###
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_spec_commands_leaves_nothing_to_execute() {
        let mut spec: usage::Spec = r#"
cmd "task" {
    mount run="touch mount"
    arg "<named>"
    complete "named" run="touch named"
    arg "<delegated>"
    complete "delegated" delegate="git"
    arg "<typed>"
    complete "typed" type="dir"
    arg "<inline>" {
        complete run="touch inline"
    }
    arg "<only-run>" {
        choices run="touch only-run"
    }
    arg "<only-env>" {
        choices env="SECRET"
    }
    flag "--flag <value>" {
        choices "declared" run="touch choices"
    }
    flag "--env-flag <value>" {
        choices "listed" env="SECRET"
    }
    cmd "sub" {
        mount run="touch sub-mount"
        clause "step" separator="and" {
            flag "--clause-flag <value>" {
                complete run="touch clause-flag"
            }
            arg "<clause-arg>" {
                choices run="touch clause-arg"
            }
        }
    }
}
"#
        .parse()
        .unwrap();
        remove_spec_commands(&mut spec.cmd);
        let kdl = spec.to_string();
        for executed in ["mount", "run=", "delegate=", "touch"] {
            assert!(!kdl.contains(executed), "{executed} is left in:\n{kdl}");
        }
        // nor anything that reads the user's environment
        assert!(!kdl.contains("SECRET"), "env= is left in:\n{kdl}");
        for kept in [
            "type=dir",
            "declared",
            "--clause-flag",
            "<clause-arg>",
            "<only-run>",
            "<only-env>",
            "listed",
        ] {
            assert!(kdl.contains(kept), "{kept} is missing from:\n{kdl}");
        }
        kdl.parse::<usage::Spec>().unwrap();
    }
}
