use crate::config::{self, Config, SettingsExt};
use crate::file::display_path;
pub use crate::task::task_load_context::GlobalTasks;
use crate::task::{
    GetMatchingExt, Task, TaskLoadContext, extract_monorepo_path, is_workspace_project_task,
    name_from_path, resolve_task_pattern,
};
use crate::ui::ctrlc;
use crate::ui::{prompt, style};
use crate::{dirs, file};
use console::Term;
use demand::{DemandOption, MultiSelect, Select};
use eyre::{Result, bail, ensure, eyre};
use itertools::Itertools;
use path_absolutize::Absolutize;
use std::collections::{BTreeMap, HashSet};
use std::iter::once;
use std::path::PathBuf;
use std::sync::Arc;

use crate::fuzzy::{FuzzyMatcher, FuzzyPattern};

const MAX_AVAILABLE_TASKS_IN_ERROR: usize = 20;

/// Find non-executable files in task include directories.
/// These are files that likely should be tasks but are missing the executable bit.
/// Skips hidden files (e.g., .gitkeep, .DS_Store) to match load_tasks_includes behavior.
pub fn find_non_executable_task_files(includes: &[PathBuf], excludes: &[PathBuf]) -> Vec<PathBuf> {
    includes
        .iter()
        .filter(|d| d.is_dir())
        .flat_map(|d| {
            let root = d.clone();
            walkdir::WalkDir::new(d)
                .into_iter()
                // skip hidden directories, but allow the root itself to be hidden (e.g. .mise-tasks)
                .filter_entry(move |e| {
                    e.path() == root || !e.file_name().to_string_lossy().starts_with('.')
                })
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_type().is_file()
                        && !file::is_executable(e.path())
                        && !config::is_task_path_excluded(e.path(), excludes)
                })
                .map(|e| e.path().to_path_buf())
        })
        .collect()
}

/// Split a task spec into name and args
/// e.g., "task arg1 arg2" -> ("task", vec!["arg1", "arg2"])
pub fn split_task_spec(spec: &str) -> (&str, Vec<String>) {
    let mut parts = spec.split_whitespace();
    let name = parts.next().unwrap_or("");
    let args = parts.map(|s| s.to_string()).collect_vec();
    (name, args)
}

/// Validate that monorepo features are properly configured
fn validate_monorepo_setup(config: &Arc<Config>) -> Result<()> {
    // Check if a monorepo root is configured
    if !config.is_monorepo() {
        bail!(
            "Monorepo task paths (like `//path:task` or `:task`) require a monorepo root configuration.\n\
            \n\
            To set up monorepo support, add this to your root mise.toml:\n\
            {}\n\
            \n\
            mise then loads the tasks of each directory `config_roots` lists.\n\
            See {} for more information.",
            style::eyellow(
                "  monorepo_root = true\n\n  [monorepo]\n  config_roots = [\"packages/*\"]"
            ),
            style::eunderline("https://mise.jdx.dev/tasks/monorepo.html")
        );
    }

    Ok(())
}

/// Check if a name is similar to any known CLI subcommands
fn suggest_similar_commands(name: &str) -> Vec<String> {
    similar_commands(name, crate::frontend::subcommand_names())
}

/// Close spellings (a transposed or missing letter, like `lsit` for `list`) come first, then
/// commands that contain the typed letters in order. The frontend leaves hidden commands out:
/// their long names contain almost any short typo as a subsequence.
fn similar_commands(name: &str, commands: Vec<String>) -> Vec<String> {
    const MAX: usize = 3;
    let mut found = xx::suggest::similar_n_with_threshold(name, &commands, MAX, 0.8);

    let mut matcher = FuzzyMatcher::default();
    let pattern = FuzzyPattern::new(name);
    let fuzzy = commands
        .iter()
        .filter(|c| !found.contains(c))
        .filter_map(|c| matcher.score_pattern(c, &pattern).map(|score| (score, c)))
        .sorted_by_key(|(score, _)| std::cmp::Reverse(*score))
        .map(|(_, c)| c.clone());
    found.extend(fuzzy.take(MAX - found.len()));
    found
}

async fn tasks_for_missing_task_error(
    config: &Config,
    name: &str,
) -> Result<(Arc<BTreeMap<String, Task>>, bool)> {
    // In monorepos, users usually need `tasks ls --all` after a miss. Load that
    // same view for the error so sibling package tasks can be suggested.
    if (name.starts_with("//") || config.is_monorepo())
        && let Ok(all_tasks) = config
            .tasks_with_context(Some(&TaskLoadContext::all()))
            .await
        && !all_tasks.is_empty()
    {
        return Ok((all_tasks, true));
    }

    let tasks = config.tasks().await?;
    Ok((tasks, false))
}

fn similar_tasks(name: &str, tasks: &BTreeMap<String, Task>) -> Vec<String> {
    let candidates = tasks
        .values()
        .filter(|t| !t.hide)
        .map(|t| t.display_name.clone())
        .unique()
        .collect_vec();
    xx::suggest::similar_n_with_threshold(name, &candidates, 5, 0.75)
}

fn append_available_tasks(
    err_msg: &mut String,
    tasks: &BTreeMap<String, Task>,
    showing_all_tasks: bool,
) {
    let visible_tasks = tasks
        .values()
        .filter(|t| !t.hide)
        .sorted_by(|a, b| a.display_name.cmp(&b.display_name))
        .unique_by(|t| t.display_name.clone())
        .collect_vec();
    if visible_tasks.is_empty() {
        return;
    }

    let listed_tasks = visible_tasks
        .iter()
        .take(MAX_AVAILABLE_TASKS_IN_ERROR)
        .collect_vec();
    let name_width = listed_tasks
        .iter()
        .map(|t| t.display_name.len())
        .chain(once("Name".len()))
        .max()
        .unwrap_or("Name".len());

    if showing_all_tasks {
        err_msg.push_str("\n\nAvailable tasks (`mise tasks ls --all`):");
    } else {
        err_msg.push_str("\n\nAvailable tasks:");
    }
    err_msg.push_str(&format!(
        "\n  {:name_width$}  Description",
        "Name",
        name_width = name_width
    ));
    for task in listed_tasks {
        let desc = task.description.lines().next().unwrap_or_default();
        err_msg.push_str(&format!(
            "\n  {:name_width$}  {}",
            task.display_name,
            desc,
            name_width = name_width
        ));
    }

    let remaining = visible_tasks
        .len()
        .saturating_sub(MAX_AVAILABLE_TASKS_IN_ERROR);
    if remaining > 0 {
        let noun = if remaining == 1 { "task" } else { "tasks" };
        err_msg.push_str(&format!(
            "\n  ... and {remaining} more {noun}. Run `mise tasks ls --all` to list all tasks."
        ));
    }
}

/// The first file in this directory's task folders that would be the task `name` if it were
/// executable
fn find_non_executable_task(config: &Arc<Config>, name: &str) -> Result<Option<PathBuf>> {
    let Some(cwd) = &*dirs::CWD else {
        return Ok(None);
    };
    let (task_dir, task_name) = if let Some(name) = name.strip_prefix("//") {
        let Some((scope, task_name)) = name.split_once(':') else {
            return Ok(None);
        };
        let Some(monorepo_root) = config
            .config_files
            .values()
            .find(|cf| cf.monorepo_root() == Some(true))
            .and_then(|cf| cf.project_root())
        else {
            return Ok(None);
        };
        (monorepo_root.join(scope), task_name)
    } else {
        (cwd.clone(), name.strip_prefix(':').unwrap_or(name))
    };
    let includes = config::task_includes_for_dir(&task_dir, &config.config_files)?;
    let excludes = config::task_excludes_for_dir(&task_dir, &config.config_files)?;
    Ok(includes.iter().find_map(|root| {
        find_non_executable_task_files(std::slice::from_ref(root), &excludes)
            .into_iter()
            .find(|path| {
                Task::new(path, root, &task_dir).is_ok_and(|task| task.is_match(task_name))
            })
    }))
}

/// Offer to make a non-executable file executable so it can run as the task `name`
async fn make_task_executable(
    config: &Arc<Config>,
    name: &str,
    task_context: Option<&TaskLoadContext>,
) -> Result<Option<Task>> {
    let Some(path) = find_non_executable_task(config, name)? else {
        return Ok(None);
    };

    // The prompt below is the only part Windows cannot use: `make_executable` does not change
    // whether Windows will run a file, so a "yes" would be taken and change nothing. The warning
    // itself is still wanted -- when the project has other tasks this is the only place that names
    // the file at all -- so on Windows it carries the remedy instead of handing off to a prompt.
    let windows_has_no_prompt = cfg!(windows);
    let remedy = if windows_has_no_prompt {
        // The stop matters: without it the path and the remedy run together into one unreadable
        // line -- `...\mise-tasks\build Add a shebang line to ...`.
        format!(". {}", file::make_executable_hint(&path))
    } else {
        String::new()
    };
    warn!(
        "no task {} found, but a non-executable file exists at {}{remedy}",
        style::ered(name),
        display_path(&path)
    );
    if windows_has_no_prompt {
        return Ok(None);
    }
    // A process that requires explicit trust has no typed `mise run` behind it, so nobody is
    // there to answer and its `yes` (`mise mcp` sets it to answer a task's `confirm`) is not the
    // user's answer. The file's trust is checked only once it loads as a task, after the mode
    // has changed, and a symlinked task directory can lead to a file outside the project.
    if config::config_file::requires_explicit_trust() {
        return Ok(None);
    }
    let confirmed = config::Settings::get().yes
        || prompt::confirm("Mark this file as executable to allow it to be run as a task?")?
            .is_yes();
    if !confirmed {
        return Ok(None);
    }

    file::make_executable(&path)?;
    info!("marked as executable");
    let all_tasks = config.reload_tasks_with_context(task_context).await?;
    let tasks_with_aliases = crate::task::build_task_ref_map(all_tasks.iter());
    let task = tasks_with_aliases
        .get_matching(name)?
        .into_iter()
        .next()
        .map(|task| (*task).clone());
    ensure!(
        task.is_some(),
        "task {} was not found after marking {} as executable",
        style::ered(name),
        display_path(&path)
    );
    Ok(task)
}

/// The error for a lookup limited by `--global` or `--no-global`. It searches only that
/// scope: [`err_no_task`] would suggest the very task the flag left out.
///
/// Unlike [`err_no_task`] it never changes a file's mode: which non-executable files belong
/// to the scope is only settled by loading them.
fn err_no_scoped_task(
    config: &Arc<Config>,
    name: &str,
    tasks: &BTreeMap<String, Task>,
    globals: GlobalTasks,
) -> Result<Option<Task>> {
    // Both of these are about project files, which `--global` does not look at.
    let mut non_executable = None;
    if globals == GlobalTasks::Exclude {
        if tasks.is_empty() {
            bail_if_untrusted_configs()?;
        }
        non_executable = find_non_executable_task(config, name)?;
    }
    let mut err_msg = format!("no {}task {} found", globals.qualifier(), style::ered(name));
    if let Some(path) = non_executable {
        // No command to run: for a global task file it would not help here.
        err_msg.push_str(&format!(
            "\n\nA non-executable file exists at {}. mise only loads project task files that are executable.",
            display_path(&path)
        ));
    }
    let similar = similar_tasks(name, tasks);
    if !similar.is_empty() {
        err_msg.push_str("\n\nDid you mean one of these?");
        for task_name in similar {
            err_msg.push_str(&format!("\n  - {task_name}"));
        }
    }
    bail!(err_msg)
}

/// Fail when a config file here was left unloaded for want of trust, so that its tasks are
/// not reported as missing
fn bail_if_untrusted_configs() -> Result<()> {
    use crate::config::config_file::is_path_trusted;
    use crate::config::{config_files_in_dir, is_tool_versions_file};

    let Some(cwd) = &*dirs::CWD else {
        return Ok(());
    };
    // In safe mode, config is inert and trust is not required, so there
    // are no untrusted configs to warn about.
    let safe_mode = config::Settings::safe_mode();
    let config_files = config_files_in_dir(cwd);
    let untrusted_configs: Vec<_> = config_files
        .iter()
        .filter(|p| !safe_mode && !is_tool_versions_file(p) && !is_path_trusted(p))
        .collect();

    if !untrusted_configs.is_empty() {
        let paths = untrusted_configs
            .iter()
            .map(display_path)
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "Config file(s) in {} are not trusted: {}\nTrust them with `mise trust`. See https://mise.jdx.dev/cli/trust.html for more information.",
            display_path(cwd),
            paths
        );
    }
    Ok(())
}

async fn err_no_task(
    config: &Arc<Config>,
    name: &str,
    task_context: Option<&TaskLoadContext>,
) -> Result<Option<Task>> {
    // Check early if the name looks like a mistyped CLI subcommand
    let similar_cmds = suggest_similar_commands(name);
    let (tasks_for_error, showing_all_tasks) = tasks_for_missing_task_error(config, name).await?;

    if tasks_for_error.is_empty() {
        bail_if_untrusted_configs()?;

        if let Some(task) = make_task_executable(config, name, task_context).await? {
            return Ok(Some(task));
        }

        // If the name matches a CLI subcommand closely, suggest that instead of
        // the confusing "no tasks defined" message. This comes after the non-executable task
        // check so a close command name does not hide a task file that can be made executable.
        if !similar_cmds.is_empty() {
            let mut err_msg = format!("unknown command: {}", style::ered(name));
            err_msg.push_str("\n\nDid you mean:");
            for cmd_name in &similar_cmds {
                err_msg.push_str(&format!("\n  mise {cmd_name}"));
            }
            bail!(err_msg);
        }

        // Check if there are non-executable files in task include directories
        if let Some(cwd) = &*dirs::CWD {
            let includes = config::task_includes_for_dir(cwd, &config.config_files)?;
            let excludes = config::task_excludes_for_dir(cwd, &config.config_files)?;
            let non_exec_files = find_non_executable_task_files(&includes, &excludes);
            // The remedy differs by platform and `make_executable_hint` is the only thing that
            // knows how, so it gets one file to name rather than the list. The count and the
            // directories below still say how much is affected.
            if let Some(first) = non_exec_files.first() {
                let dirs_with_files: Vec<String> = includes
                    .iter()
                    .filter(|d| d.is_dir())
                    .map(display_path)
                    .collect();
                bail!(
                    "no tasks defined in {}, but found {} non-executable file(s) in {}.\n\
                        Files must be executable to be detected as tasks.\n\
                        {}",
                    display_path(dirs::CWD.clone().unwrap_or_default()),
                    non_exec_files.len(),
                    dirs_with_files.join(", "),
                    file::make_executable_hint(first),
                );
            }
        }

        bail!(
            "no tasks defined in {}. Are you in a project directory?",
            display_path(dirs::CWD.clone().unwrap_or_default())
        );
    }
    if let Some(task) = make_task_executable(config, name, task_context).await? {
        return Ok(Some(task));
    }

    // Suggest similar tasks using fuzzy matching for monorepo tasks
    let mut err_msg = format!("no task {} found", style::ered(name));

    let similar = similar_tasks(name, &tasks_for_error);
    if !similar.is_empty() {
        err_msg.push_str("\n\nDid you mean one of these?");
        for task_name in similar {
            err_msg.push_str(&format!("\n  - {}", task_name));
        }
    }

    if !similar_cmds.is_empty() {
        err_msg.push_str("\n\nDid you mean the command:");
        for cmd_name in &similar_cmds {
            err_msg.push_str(&format!("\n  mise {cmd_name}"));
        }
    }

    append_available_tasks(&mut err_msg, &tasks_for_error, showing_all_tasks);

    bail!(err_msg);
}

/// How `mise run` opens its task picker
#[derive(Debug, Clone, Copy, Default)]
pub struct Picker {
    /// List the tasks from every project in the monorepo
    pub all: bool,
    /// Let the user check several tasks instead of choosing one
    pub multi: bool,
    pub globals: GlobalTasks,
}

/// Load the tasks a picker offers from the scope `globals` names
async fn picker_tasks(config: &Arc<Config>, picker: Picker) -> Result<Arc<BTreeMap<String, Task>>> {
    let ctx = TaskLoadContext {
        load_all: picker.all,
        globals: picker.globals,
        ..Default::default()
    };
    let tasks = config.tasks_with_context(Some(&ctx)).await?;
    let which = picker.globals.qualifier();
    ensure!(
        !tasks.is_empty(),
        "no {which}tasks defined. see {url}",
        url = style::eunderline("https://mise.jdx.dev/tasks/")
    );
    ensure!(
        tasks.values().any(|t| !t.hide),
        "no {which}tasks to pick from; every task is hidden"
    );
    Ok(tasks)
}

/// Prompt the user to check several tasks to run, for `mise run --multi`
async fn prompt_for_tasks(config: &Arc<Config>, picker: Picker) -> Result<Vec<Task>> {
    ensure!(
        !mise_util::env::prompts_disabled()
            && console::user_attended_stderr()
            && std::io::IsTerminal::is_terminal(&std::io::stdin()),
        "--multi requires an interactive terminal"
    );
    let tasks = picker_tasks(config, picker).await?;
    let theme = crate::ui::theme::get_theme();
    let visible = tasks.values().filter(|t| !t.hide).collect_vec();
    let mut s = MultiSelect::new("Tasks")
        .description("Select the tasks to run")
        .min(1)
        .filtering(true)
        .filterable(true)
        .theme(&theme);
    // Two tasks can share a display name (`hello.sh` and `hello.js`); the checklist shows their
    // full names then, so what you check is what runs.
    let display_counts = visible.iter().map(|t| &t.display_name).counts();
    for t in visible {
        // Truncate description to first line only, like tasks ls does
        let desc = t.description.lines().next().unwrap_or_default();
        let label = if display_counts[&t.display_name] > 1 {
            &t.name
        } else {
            &t.display_name
        };
        s = s.option(DemandOption::new(&t.name).label(label).description(desc));
    }
    ctrlc::show_cursor_after_ctrl_c();
    match s.run() {
        Ok(names) => names
            .into_iter()
            .map(|name| match tasks.get(name) {
                Some(task) => Ok(task.clone()),
                None => bail!("no tasks {} found", style::ered(name)),
            })
            .collect(),
        Err(err) => {
            Term::stderr().show_cursor()?;
            Err(eyre!(err))
        }
    }
}

/// Prompt the user to select a task interactively
async fn prompt_for_task(config: &Arc<Config>, picker: Picker) -> Result<Task> {
    ensure!(
        !mise_util::env::prompts_disabled(),
        "no task specified, and `prompt` is disabled so mise cannot ask for one"
    );
    let tasks = picker_tasks(config, picker).await?;
    let theme = crate::ui::theme::get_theme();
    let mut s = Select::new("Tasks")
        .description("Select a task to run")
        .filtering(true)
        .filterable(true)
        .theme(&theme);
    for t in tasks.values().filter(|t| !t.hide) {
        // Truncate description to first line only, like tasks ls does
        let desc = t.description.lines().next().unwrap_or_default();
        s = s.option(
            DemandOption::new(&t.name)
                .label(&t.display_name)
                .description(desc),
        );
    }
    ctrlc::show_cursor_after_ctrl_c();
    match s.run() {
        Ok(name) => match tasks.get(name) {
            Some(task) => Ok(task.clone()),
            None => bail!("no tasks {} found", style::ered(name)),
        },
        Err(err) => {
            Term::stderr().show_cursor()?;
            Err(eyre!(err))
        }
    }
}

/// The file a task argument names, when it is one. `mise run` runs an existing file given as
/// any of these as an ad-hoc task instead of looking up a task:
/// - ./path/to/script
/// - ~/path/to/script
/// - /path/to/script
/// - ../path/to/script
/// - C:\path\to\script
/// - .\path\to\script
pub fn script_path_arg(t: &str) -> Option<PathBuf> {
    // A path starting with "//" on Windows will be treated as a UNC path by
    // PathBuf, but "//" in UNIX will be collapsed to "/" by PathBuf.
    // Checking a nonexistent UNC path for Windows will incur a large
    // hiccup (~2.8s) due to Windows trying to resolve the UNC path.
    let t = t
        .strip_prefix("//")
        .map(|s| format!("/{s}"))
        .unwrap_or_else(|| t.to_string());
    let arg_re = xx::regex!(r#"^((\.*|~)(/|\\)|\w:\\)"#);
    let path = PathBuf::from(&t);
    (arg_re.is_match(&t) && path.exists()).then_some(path)
}

/// Get a list of tasks to run from command-line arguments
/// Handles task patterns, monorepo paths, and interactive selection
pub async fn get_task_lists(
    config: &Arc<Config>,
    args: &[String],
    prompt: bool,
    only: bool,
    picker: Option<Picker>,
    globals: GlobalTasks,
) -> Result<Vec<Task>> {
    if let Some(picker) = picker {
        let mut tasks = if picker.multi {
            prompt_for_tasks(config, picker).await?
        } else {
            vec![prompt_for_task(config, picker).await?]
        };
        if only {
            for task in &mut tasks {
                task.depends.clear();
                task.depends_post.clear();
                task.wait_for.clear();
            }
        }
        return Ok(tasks);
    }

    let args = args
        .iter()
        .map(|s| vec![s.to_string()])
        .coalesce(|a, b| {
            if b == vec![":::".to_string()] {
                Err((a, b))
            } else if a == vec![":::".to_string()] {
                Ok(b)
            } else {
                Ok(a.into_iter().chain(b).collect_vec())
            }
        })
        .flat_map(|args| args.split_first().map(|(t, a)| (t.clone(), a.to_vec())))
        .collect::<Vec<_>>();

    // Determine the appropriate task loading context based on patterns
    // For monorepo patterns, we need to load tasks from the relevant parts of the monorepo
    let task_context = if args.is_empty() {
        None
    } else {
        // Collect all monorepo patterns
        let monorepo_patterns: Vec<&str> = args
            .iter()
            .filter_map(|(t, _)| {
                if t.starts_with("//")
                    || t.contains("...")
                    || t.starts_with(':')
                    || is_workspace_project_task(t)
                {
                    Some(t.as_str())
                } else {
                    None
                }
            })
            .collect();

        if monorepo_patterns.is_empty() {
            None
        } else {
            // Validate monorepo setup before attempting to load tasks
            validate_monorepo_setup(config)?;

            // Merge all path hints from the patterns into a single context
            Some(TaskLoadContext::from_patterns(
                monorepo_patterns.into_iter(),
            ))
        }
    };

    let mut tasks = vec![];
    for (t, args) in args {
        // `mise mcp` passes a client's task name here, which must not become a script to run,
        // even if a file by that path appears after the server checked the name.
        if !*crate::env::MISE_TASK_NAMES_ONLY
            && let Some(path) = script_path_arg(&t)
        {
            let config_root = config
                .project_root
                .clone()
                .or_else(|| dirs::CWD.clone())
                .unwrap_or_default();
            // A task resolves a relative file against its config root, but this path is
            // relative to where mise was run, so make it absolute. The name still comes
            // from the path as typed.
            let abs_path = path.absolutize()?;
            let mut task =
                Task::from_path(config, &abs_path, &PathBuf::new(), &config_root).await?;
            task.name = name_from_path(PathBuf::new(), &path)?;
            // Keep the requested script, but use the package declarations
            // and identity that discovery locked, including TOML overlays.
            if !task.packages.is_empty()
                || config::Settings::get()
                    .experimental_enabled(&mise_config::experimental::PACKAGES)
            {
                let mut context = TaskLoadContext {
                    globals,
                    ..Default::default()
                };
                if let Some(root) = config.monorepo_root()
                    && let Ok(relative) = abs_path.strip_prefix(root)
                {
                    context
                        .path_hints
                        .push(relative.to_string_lossy().into_owned());
                }
                let tasks = match config.tasks_with_context(Some(&context)).await {
                    Ok(tasks) => Some(tasks),
                    Err(err)
                        if task.packages.is_empty()
                            && !err.is::<crate::config::TaskPackagesDiscovered>()
                            && !crate::packages::declares_task_packages(config)
                            && !child_config_may_declare_packages(config, &abs_path) =>
                    {
                        warn!("cannot check unrelated task includes for package overlays: {err:#}");
                        None
                    }
                    Err(err) => return Err(err),
                };
                let mut scripts = tasks
                    .iter()
                    .flat_map(|tasks| tasks.values())
                    .filter(|t| t.is_file_task());
                // Prefer the named path. A symlink alias can otherwise
                // identify a script outside the task include directory.
                let owner = scripts
                    .clone()
                    .find(|t| t.file.as_deref() == Some(abs_path.as_ref()))
                    .or_else(|| {
                        let target = abs_path.canonicalize().ok()?;
                        scripts.find(|t| {
                            t.file.as_ref().is_some_and(|path| {
                                path.canonicalize().as_ref().ok() == Some(&target)
                            })
                        })
                    });
                if let Some(owner) = owner
                    && !owner.packages.is_empty()
                {
                    task.name.clone_from(&owner.name);
                    task.config_root.clone_from(&owner.config_root);
                    task.global = owner.global;
                    task.packages.clone_from(&owner.packages);
                    task.package_environment
                        .clone_from(&owner.package_environment);
                    task.package_overlay_path
                        .clone_from(&owner.package_overlay_path);
                }
            }
            return Ok(vec![task.with_args(args)]);
        }
        // Expand :task pattern to match tasks in current directory's config root
        let original_name = t.clone();
        let t = crate::task::expand_colon_task_syntax(&t, config)?;

        // Load tasks with the appropriate context
        // If the task was expanded to monorepo syntax (e.g., bare "build" -> "//packages/foo:build"),
        // we need to create a context from the expanded name to load tasks from that location
        let mut effective_context = if task_context.is_some() {
            task_context.clone()
        } else if t.starts_with("//") {
            // Task was expanded to monorepo syntax, create context from the expanded name
            Some(TaskLoadContext::from_pattern(&t))
        } else {
            None
        };

        if globals != GlobalTasks::Include {
            effective_context.get_or_insert_default().globals = globals;
        }

        let all_tasks = if let Some(ref ctx) = effective_context {
            config.tasks_with_context(Some(ctx)).await?
        } else {
            config.tasks().await?
        };

        let tasks_with_aliases = crate::task::build_task_ref_map(all_tasks.iter());

        let mut cur_tasks = tasks_with_aliases
            .get_matching(&t)?
            .into_iter()
            .cloned()
            .collect_vec();
        // If the task name was auto-expanded to monorepo syntax (e.g., "hello" -> "//:hello")
        // but no monorepo task matched, fall back to the original bare name to find global tasks
        if cur_tasks.is_empty()
            && t != original_name
            && !original_name.starts_with("//")
            && !original_name.starts_with(':')
        {
            cur_tasks = tasks_with_aliases
                .get_matching(&original_name)?
                .into_iter()
                .cloned()
                .collect_vec();
        }
        if cur_tasks.is_empty() {
            // Check if this is a "default" task (either plain "default" or monorepo syntax like "//:default")
            // For monorepo tasks, ensure it starts with "//" and has exactly one ":" before "default"
            // This matches "//:default" and "//subfolder:default" but not "//subfolder:task-group:default"
            let is_default_task = t == "default" || {
                t.starts_with("//") && t.ends_with(":default") && t[2..].matches(':').count() == 1
            };
            let prompts = is_default_task && prompt && console::user_attended_stderr();
            if !prompts {
                let found = if globals == GlobalTasks::Include {
                    err_no_task(config, &t, effective_context.as_ref()).await?
                } else {
                    err_no_scoped_task(config, &t, &all_tasks, globals)?
                };
                if let Some(task) = found {
                    tasks.push(task.with_args(args));
                    continue;
                }
            }
            let picker = Picker {
                globals,
                ..Default::default()
            };
            tasks.push(prompt_for_task(config, picker).await?);
        } else {
            cur_tasks
                .into_iter()
                .map(|t| t.clone().with_args(args.to_vec()))
                .for_each(|t| tasks.push(t));
        }
    }
    if only {
        for task in &mut tasks {
            task.depends.clear();
            task.depends_post.clear();
            task.wait_for.clear();
        }
    }
    Ok(tasks)
}

/// Resolve all dependencies for a list of tasks
/// Iteratively discovers path hints by loading tasks and their dependencies
pub async fn resolve_depends(config: &Arc<Config>, tasks: Vec<Task>) -> Result<Vec<Task>> {
    // Iteratively discover all path hints by loading tasks and their dependencies
    // This handles chains like: //A:B -> :C -> :D -> //E:F where we need to discover E
    let mut all_path_hints = HashSet::new();
    let mut tasks_to_process: Vec<Task> = tasks.clone();
    let mut processed_tasks = HashSet::new();

    // Iteratively discover paths until no new paths are found
    while !tasks_to_process.is_empty() {
        // Extract path hints from current batch of tasks
        let new_hints: Vec<String> = tasks_to_process
            .iter()
            .filter_map(|t| extract_monorepo_path(&t.name))
            .chain(tasks_to_process.iter().flat_map(|t| {
                t.depends
                    .iter()
                    .chain(t.wait_for.iter())
                    .chain(t.depends_post.iter())
                    .map(|td| resolve_task_pattern(&td.task, Some(t)))
                    .filter_map(|resolved| extract_monorepo_path(&resolved))
            }))
            .collect();

        // Check if we found any new paths
        let mut had_new_hints = false;
        for h in &new_hints {
            if all_path_hints.insert(h.clone()) {
                had_new_hints = true;
            }
        }
        if !had_new_hints {
            break;
        }

        // Load tasks with current path hints to discover dependencies
        let ctx = Some(TaskLoadContext {
            path_hints: all_path_hints.iter().cloned().collect(),
            load_all: false,
            ..Default::default()
        });

        let loaded_tasks = config.tasks_with_context(ctx.as_ref()).await?;

        // Find new tasks that haven't been processed yet
        tasks_to_process = loaded_tasks
            .values()
            .filter(|t| processed_tasks.insert(t.name.clone()))
            .cloned()
            .collect();
    }

    // Now load all tasks with the complete set of path hints
    let ctx = if !all_path_hints.is_empty() {
        Some(TaskLoadContext {
            path_hints: all_path_hints.into_iter().collect(),
            load_all: false,
            ..Default::default()
        })
    } else {
        None
    };

    let all_tasks = config.tasks_with_context(ctx.as_ref()).await?;

    tasks
        .into_iter()
        .map(|t| {
            // As the run graph does, a dependency with a `matrix` is each of its cells.
            let depends = crate::task::task_matrix::expand_all(t.all_depends(&all_tasks)?)?;
            Ok(once(t).chain(depends).collect::<Vec<_>>())
        })
        .flatten_ok()
        .collect()
}

/// Check whether any config file between `script` and the monorepo root (not
/// already loaded into `config.config_files`) may declare task packages.
/// Fails closed (returns `true`) if a candidate config cannot be read.
fn child_config_may_declare_packages(config: &Config, script: &std::path::Path) -> bool {
    let Some(root) = config.monorepo_root() else {
        return false;
    };
    let Some(start) = script.parent() else {
        return false;
    };
    if !start.starts_with(&root) {
        return false;
    }
    for dir in start.ancestors().take_while(|d| d.starts_with(&root)) {
        for cfg in crate::config::config_paths_in_dir(dir) {
            if config.config_files.contains_key(&cfg) {
                continue;
            }
            match crate::file::read_config_to_string(&cfg) {
                Ok(content) => {
                    if crate::task::file_may_declare_packages(&cfg, &content) {
                        return true;
                    }
                }
                Err(_) => return true,
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transposed_command_suggests_the_real_command() {
        let commands = ["list", "ls", "install", "use"].map(String::from).to_vec();
        let found = similar_commands("lsit", commands);
        assert_eq!(found.first().map(String::as_str), Some("list"), "{found:?}");
    }

    // A miss asks the CLI frontend for similar subcommand names. The library's own tests have
    // no CLI, so this also checks that their stand-in frontend is registered.
    #[tokio::test]
    async fn a_missing_task_is_an_error() {
        let config = Config::get().await.unwrap();
        let err = get_task_lists(
            &config,
            &["no-such-task".to_string()],
            false,
            false,
            None,
            GlobalTasks::Include,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no-such-task"), "{err}");
    }
}
