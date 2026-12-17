use crate::config::settings::Settings;
use crate::file;
use crate::task::{Task, strip_extension};
use crate::tera::{contains_template_syntax, get_empty_tera, render_str};
use indexmap::{IndexMap, IndexSet};
use std::collections::BTreeSet;
use std::path::PathBuf;

fn resolved_task_file(task: &Task) -> Option<PathBuf> {
    let file = task.file.as_ref()?;
    let file_str = file.to_string_lossy().to_string();
    let rendered = if !task.file_from_discovery && contains_template_syntax(&file_str) {
        let mut tera = get_empty_tera();
        // Only config_root has source-stable semantics here. Task env/vars may
        // themselves be effectful templates, while the active Config context
        // may belong to a different config hierarchy and produce a false
        // source match.
        let mut tera_ctx = ::tera::Context::new();
        tera_ctx.insert(
            "config_root",
            &task
                .config_root
                .clone()
                .unwrap_or_default()
                .to_string_lossy(),
        );
        match render_str(&mut tera, &file_str, &tera_ctx) {
            Ok(rendered) => rendered,
            Err(err) => {
                // Deferred file templates may intentionally use exec() or
                // read_file(), which are evaluated later when the task's file
                // path is needed. Source comparison must never invoke those
                // functions merely to list tasks; conservatively treat an
                // unsupported dynamic path as a distinct source.
                debug!(
                    "failed to resolve task file for source comparison ({}): {err:#}",
                    task.name
                );
                return None;
            }
        }
    } else {
        file_str
    };
    let path = file::replace_path(&rendered);
    let path = if path.is_absolute() {
        path
    } else if let Some(root) = &task.config_root {
        root.join(path)
    } else {
        path
    };
    Some(file::desymlink_path(&path))
}

fn resolved_task_source(task: &Task) -> Option<PathBuf> {
    if task.file.is_some() {
        resolved_task_file(task)
    } else if task.config_source.as_os_str().is_empty() {
        None
    } else {
        Some(file::desymlink_path(&task.config_source))
    }
}

pub(super) fn tasks_have_same_source(left: &Task, right: &Task) -> bool {
    left.name == right.name
        && resolved_task_source(left)
            .zip(resolved_task_source(right))
            .is_some_and(|(left, right)| file::same_file(&left, &right))
}

/// Combine file tasks (auto-discovered executable scripts and included TOML
/// files) with inline `[tasks.*]` blocks.
///
/// `config_tasks` are collected in config-file precedence order (highest first).
/// When a name appears in both an executable script task and an inline block
/// with no command, the script stays as the base and the TOML block is overlaid
/// via [`Task::merge_toml_overlay`]. An inline block replaces a same-named task
/// from an included TOML file. When the same name appears in multiple inline blocks
/// (e.g. `mise.toml` and `mise.local.toml`), the highest-precedence block wins.
/// If that block has no command, it overlays the nearest lower-precedence
/// command-bearing block; definitions below that selected base are skipped.
/// When the same name appears in more than one file task (e.g. a local
/// `.mise/tasks` script and a same-named task from a `git::` include), the last
/// one wins. Callers load `file_tasks` in declared `task_config.includes`
/// order, so the later include in the list takes precedence — see
/// `load_tasks_in_dir`.
///
/// An executable file task's name keeps the script's extension (`hello.sh`), so
/// a block naming the extension-stripped form (`[tasks.hello]` for
/// `mise-tasks/hello.sh`) has no exact match. When such a block carries no
/// command and no dependencies of its own, it overlays the file task it names
/// rather than becoming a separate task — see `stripped_name_overlay_targets`.
///
/// A block naming a script exactly and declaring a command of its own replaces
/// it, rather than overlaying metadata onto a script that would still be what
/// runs. Like an included TOML task, a script only yields to a block from the
/// config whose `task_config.includes` selected it or a higher-precedence one;
/// a block below that still only overlays its metadata.
pub(super) fn merge_file_and_config_tasks(
    file_tasks: Vec<Task>,
    config_tasks: Vec<Task>,
) -> Vec<Task> {
    let mut by_name: IndexMap<String, Task> = IndexMap::new();
    for t in prefer_windows_file_task_siblings(file_tasks) {
        by_name.insert(t.name.clone(), t);
    }
    // Names an inline block gives a `run`/`run_windows`/`file` command to, each
    // with the highest precedence that names it. Such a name is a task in its
    // own right, so blocks carrying it layer onto that task rather than onto a
    // same-stem script.
    let mut inline_command_precedence: IndexMap<String, usize> = IndexMap::new();
    for t in config_tasks
        .iter()
        .filter(|t| !t.run.is_empty() || !t.run_windows.is_empty() || t.file.is_some())
    {
        let precedence = inline_command_precedence
            .entry(t.name.clone())
            .or_insert(t.config_precedence);
        *precedence = (*precedence).min(t.config_precedence);
    }
    let ScriptClaims {
        claimed: claimed_scripts,
        refused: refused_stems,
    } = claim_scripts_for_inline_commands(&mut by_name, &inline_command_precedence);
    // The block that overlays each file task, held until after the loop.
    //
    // A script takes only its highest-precedence definition: lower ones
    // contribute nothing, not even additive fields like `env` or `alias`
    // (#11103). `config_tasks` is ordered highest precedence first, so the
    // first block to claim a script keeps it, and because `[tasks.hello]` and
    // `[tasks."hello.sh"]` name one script they compete for that one slot
    // rather than both applying.
    let mut file_task_overlays: IndexMap<String, Task> = IndexMap::new();
    let mut seen_config_task_names = BTreeSet::new();
    let mut pending_inline_overlays: IndexMap<String, Vec<Task>> = IndexMap::new();
    for mut t in config_tasks {
        // A block spelling a script an inline command has claimed names a task
        // that no longer exists under that spelling, so read it as naming the
        // block that claimed it -- `[tasks."hello.sh"]` still configures what
        // `[tasks.hello] run = ...` now runs. That holds for a second command
        // too: two spellings of one script are one definition, so the lower one
        // loses the slot rather than standing up a task beside it.
        if !by_name.contains_key(&t.name)
            && let Some(owner) = claimed_scripts.get(&t.name).cloned()
        {
            // A stem can name several scripts, and a command may have claimed
            // only some of them. The rest are still scripts this block
            // configures, so decorate them before the block is read as naming
            // the claimant -- `[tasks.hello]` reaches `hello.js` as well as
            // whatever took `hello.sh` over. A command that reaches here lost
            // the slot, so it contributes nothing either way.
            if owner != t.name && t.run.is_empty() && t.run_windows.is_empty() && t.file.is_none() {
                for name in stripped_name_overlay_targets(&by_name, &t.name) {
                    file_task_overlays.entry(name).or_insert_with(|| t.clone());
                }
            }
            // A block that took a script over under the script's own name
            // (`[tasks."hello.sh"]`) stands in for that file task, so it is
            // listed by the same name the script was: `hello`.
            if owner == t.name && crate::task::strip_task_name_extension(&t.name) != t.name {
                t.name_from_file = true;
            }
            t.name = owner;
        }
        // `[tasks.hello]` and `[tasks."hello.sh"]` are two spellings of one
        // script, so a block naming a file task is an overlay on it whichever
        // spelling it used and whatever fields it carries. Resolving that here,
        // above the duplicate-name bookkeeping, is what lets every layer of
        // both spellings contribute instead of the second one being dropped as
        // a duplicate. Only a block with a command of its own is not an
        // overlay, and only a name some inline block gives a command to is a
        // task of its own that such blocks layer onto instead.
        if t.run.is_empty() && t.run_windows.is_empty() && t.file.is_none() {
            let targets = file_task_overlay_targets(
                &by_name,
                &t.name,
                &inline_command_precedence,
                &refused_stems,
            );
            if !targets.is_empty() {
                for name in targets {
                    file_task_overlays.entry(name).or_insert_with(|| t.clone());
                }
                continue;
            }
        }
        if !seen_config_task_names.insert(t.name.clone()) {
            // A block with only `depends` takes whichever role is left for it.
            // When a command-bearing block of the same name exists it is an
            // overlay on that command, which is the documented inline layering
            // rule and what `[tasks.x] depends` on top of a `[tasks.x] run` in
            // a lower config relies on. When no such block exists it is the
            // base instead: a dependency group runs, so dropping it here left
            // the name a commandless task that `mise run` matched and exited 0.
            let has_command = !t.run.is_empty() || !t.run_windows.is_empty() || t.file.is_some();
            let is_base = has_command
                || (task_has_executable_content(&t)
                    && !inline_command_precedence.contains_key(&t.name));
            if pending_inline_overlays.contains_key(&t.name) && is_base {
                let overlays = pending_inline_overlays
                    .shift_remove(&t.name)
                    .expect("pending inline overlays should be present");
                let mut base = t;
                for overlay in overlays.into_iter().rev() {
                    base.merge_toml_overlay(overlay);
                }
                by_name.insert(base.name.clone(), base);
            } else if let Some(overlays) = pending_inline_overlays.get_mut(&t.name) {
                overlays.push(t);
            }
            continue;
        }
        if let Some(existing) = by_name
            .get_mut(&t.name)
            .filter(|existing| existing.is_toml_include)
        {
            if t.config_precedence <= existing.config_precedence {
                if t.run.is_empty() && t.run_windows.is_empty() && t.file.is_none() {
                    existing.merge_toml_overlay(t);
                } else {
                    *existing = t;
                }
            }
        } else if let Some(existing) = by_name.get(&t.name) {
            // Only a command-bearing block that did not claim this script
            // reaches here, because the pre-pass took every script a block
            // outranks. What is left is a block from below the config whose
            // `task_config.includes` found the script, so it decorates rather
            // than takes over -- what a `conf.d` fragment layering onto a
            // script the config above it found relies on.
            if existing.file.is_some() {
                file_task_overlays.entry(t.name.clone()).or_insert(t);
            }
        } else if refused_stems.contains(&t.name) {
            // The command could not outrank the scripts its stem reaches, so it
            // decorates them, exactly as one written with a script's full name
            // does. Standing up a task here would shadow them under
            // `mise run <stem>` and undo the refusal.
            for name in stripped_name_overlay_targets(&by_name, &t.name) {
                file_task_overlays.entry(name).or_insert_with(|| t.clone());
            }
        } else {
            // No file task claimed this name above, so it is an inline task.
            // A block without a command is queued as an overlay for a
            // command-bearing definition further down the precedence order.
            let metadata_only = t.run.is_empty() && t.run_windows.is_empty() && t.file.is_none();
            if metadata_only {
                pending_inline_overlays
                    .entry(t.name.clone())
                    .or_default()
                    .push(t.clone());
            }
            by_name.insert(t.name.clone(), t);
        }
    }
    for (name, overlay) in file_task_overlays {
        if let Some(base) = by_name.get_mut(&name) {
            base.merge_toml_overlay(overlay);
        }
    }
    by_name.into_values().collect()
}

/// Whether a task carries anything that makes it run.
///
/// The same rule `mise tasks validate` reports a task for lacking, so a task
/// without it is the "no executable content" shape rather than one a metadata
/// overlay should defer to. `depends` and `depends_post` count because they put
/// their targets in the run; `wait_for` does not, since it only orders tasks
/// something else already scheduled (see `deps.rs`, which gives it no
/// `add_idx`). A block carrying nothing but `wait_for` is therefore metadata
/// and overlays a file task rather than shadowing it with a task that runs
/// nothing.
fn task_has_executable_content(task: &Task) -> bool {
    !task.run.is_empty()
        || !task.run_windows.is_empty()
        || task.file.is_some()
        || !task.depends.is_empty()
        || !task.depends_post.is_empty()
}

/// Take the scripts an inline command names out of the running.
///
/// A `[tasks.<name>]` block that declares a `run`, `run_windows` or `file` says
/// what `<name>` runs, so the discovered scripts that name reaches stop being
/// tasks of their own: `hello.sh` for `[tasks."hello.sh"]`, and every script
/// whose extension-stripped name is `hello` for `[tasks.hello]`. Both spellings
/// therefore do the same thing, which is the point — `mise tasks ls` shows the
/// stem and `mise run` takes it, so which spelling a config happened to use
/// should not change what runs.
///
/// A name reaches a script exactly as an overlay does: the script named exactly,
/// or, when there is none, every script sharing the stem. See
/// [`file_task_overlay_targets`].
///
/// A block only claims a script it outranks. The script is in the running
/// because some config's `task_config.includes` found it, so taking it over
/// needs that config's standing or better; below that the block decorates the
/// script instead, as it always has. Where several blocks name one script the
/// highest-precedence one claims it (#11103).
///
/// Returns the spellings that reached a claimed script mapped to the block that
/// claimed it — the script's own name and its stem — so a block written either
/// way still finds the task the script became, plus the names whose claim was
/// refused, which are not task names at all: see [`ScriptClaims`].
fn claim_scripts_for_inline_commands(
    by_name: &mut IndexMap<String, Task>,
    inline_command_precedence: &IndexMap<String, usize>,
) -> ScriptClaims {
    let is_script = |task: &Task| task.file.is_some() && !task.is_toml_include;
    let mut claimed: IndexMap<String, String> = IndexMap::new();
    // `config_tasks` arrives highest precedence first, so this map is in that
    // order too and the first block to reach a script is the one that keeps it.
    for (name, precedence) in inline_command_precedence {
        // A spelling an earlier, higher-precedence command already answers for
        // is not a task of its own -- it loses the single slot those two
        // spellings share -- so it claims nothing. Letting it claim a sibling
        // script would take that script away and leave nothing running it.
        if claimed.get(name).is_some_and(|owner| owner != name) {
            continue;
        }
        let outranks = |task: &Task| *precedence <= task.config_precedence;
        let targets = match by_name.get(name) {
            // An exact name claims that script and nothing else, the same way
            // it overlays only that script.
            Some(task) if is_script(task) && outranks(task) => vec![name.clone()],
            Some(_) => vec![],
            None => by_name
                .iter()
                .filter(|(key, task)| {
                    is_script(task)
                        && outranks(task)
                        && crate::task::strip_task_name_extension(key) == name.as_str()
                })
                .map(|(key, _)| key.clone())
                .collect(),
        };
        for target in targets {
            by_name.shift_remove(&target);
            // Both spellings that reached the script now reach its claimant.
            // Keeping the first is the same "highest precedence wins" the rest
            // of the merge uses, and matters when two scripts share a stem.
            let stem = crate::task::strip_task_name_extension(&target).to_string();
            claimed.insert(target, name.clone());
            claimed.entry(stem).or_insert_with(|| name.clone());
        }
    }
    // A stem whose scripts are all still here reached them and was refused, so
    // it is not a name a task can take: leaving a command under it would shadow
    // those scripts under `mise run <stem>` and undo the refusal. The full name
    // needs no such marking -- the script still holds it, so the merge finds it
    // by name and decorates.
    let refused = inline_command_precedence
        .keys()
        .filter(|name| {
            !by_name.contains_key(*name) && !stripped_name_overlay_targets(by_name, name).is_empty()
        })
        .cloned()
        .collect();
    ScriptClaims { claimed, refused }
}

/// What [`claim_scripts_for_inline_commands`] worked out about the scripts each
/// inline command names.
struct ScriptClaims {
    /// Spellings that reached a claimed script, mapped to the block that
    /// claimed it.
    claimed: IndexMap<String, String>,
    /// Stems whose scripts the command could not outrank. A block of that name
    /// decorates those scripts rather than becoming a task beside them.
    refused: BTreeSet<String>,
}

/// The file tasks a `[tasks.<name>]` block overlays, under either spelling.
///
/// An exact name always wins: `[tasks."hello.sh"]` names that script and
/// nothing else. Otherwise the block may be naming a script by its stem, unless
/// an inline block somewhere gives that name a command, which makes it a task
/// of its own that the block layers onto instead.
fn file_task_overlay_targets(
    by_name: &IndexMap<String, Task>,
    name: &str,
    inline_command_precedence: &IndexMap<String, usize>,
    refused_stems: &BTreeSet<String>,
) -> Vec<String> {
    if let Some(existing) = by_name.get(name) {
        return if existing.file.is_some() && !existing.is_toml_include {
            vec![name.to_string()]
        } else {
            vec![]
        };
    }
    // A name some block gives a command to is a task of its own -- unless that
    // command was refused the scripts the name reaches, in which case no task
    // stands under it and the scripts are still what the name configures.
    if inline_command_precedence.contains_key(name) && !refused_stems.contains(name) {
        return vec![];
    }
    stripped_name_overlay_targets(by_name, name)
}

/// Executable file tasks whose extension-stripped name is exactly `name`.
///
/// `mise run hello` already resolves `mise-tasks/hello.sh` this way, and more
/// than one script can share a stem (`hello.sh` and `hello.js` both run), so a
/// block naming the stem overlays every file task behind it.
///
/// The comparison is one-sided on purpose: the block's name is matched against
/// each file task's stripped name, never stripped itself. `[tasks."my.app"]`
/// therefore leaves `my.sh` alone, and `[tasks."hello.sh"]` does not reach
/// `hello.js`.
///
fn stripped_name_overlay_targets(by_name: &IndexMap<String, Task>, name: &str) -> Vec<String> {
    by_name
        .iter()
        .filter(|(key, task)| {
            task.file.is_some()
                && !task.is_toml_include
                && crate::task::strip_task_name_extension(key) == name
        })
        .map(|(key, _)| key.clone())
        .collect()
}

fn prefer_windows_file_task_siblings(file_tasks: Vec<Task>) -> Vec<Task> {
    if !cfg!(windows) {
        return file_tasks;
    }
    prefer_windows_file_task_siblings_inner(file_tasks)
}

/// On Windows, keep the native script when a task exists in both a POSIX and a Windows form.
///
/// File tasks have no way to branch on platform — `run_windows` is a TOML-task key and is rejected
/// in a file-task header — so writing the task twice, once per platform, is the only option
/// available. Both files then reduce to the same task name, because the name is the file stem, and
/// `mise run <name>` would run both.
///
/// The POSIX side is anything *not* carrying a Windows-native extension, which includes both
/// `build` and `build.sh`. Keying on "no extension at all" is what this used to do, and it stopped
/// being enough once shebang scripts became discoverable (#7941): `build.sh` is the shape people
/// actually write, and it was passing straight through.
fn prefer_windows_file_task_siblings_inner(file_tasks: Vec<Task>) -> Vec<Task> {
    let windows_exts = Settings::get()
        .windows_executable_extensions
        .iter()
        .map(|ext| ext.to_lowercase())
        .collect::<IndexSet<_>>();
    let is_windows_native = |task: &Task| {
        task.config_source
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| windows_exts.contains(&ext.to_lowercase()))
    };
    // Path and name with the extension dropped, so `build.sh` and `build.ps1` land on one key.
    // `with_extension("")` keeps the directory, which is what confines a pair to a single
    // task-file family instead of matching same-named tasks from unrelated directories.
    //
    // The name has to be stripped too: `name_from_path` keeps the extension, so a file task is
    // named `build.sh` and only `display_name` drops it. `strip_task_extension` removes just the
    // last one, so `build.release.sh` keys as `build.release` rather than `build`.
    let task_key = |task: &Task| {
        (
            task.config_source.with_extension(""),
            strip_task_extension(&task.name).to_string(),
        )
    };
    let posix_task_keys = file_tasks
        .iter()
        .filter(|task| !is_windows_native(task))
        .map(&task_key)
        .collect::<IndexSet<_>>();
    let mut windows_native_task_key_counts = IndexMap::new();
    for task in file_tasks.iter().filter(|task| is_windows_native(task)) {
        *windows_native_task_key_counts
            .entry(task_key(task))
            .or_insert(0) += 1;
    }
    // Exactly one, deliberately: with two Windows siblings there is no basis for choosing between
    // them, so everything is left alone rather than picking arbitrarily.
    let windows_takeover_keys = posix_task_keys
        .iter()
        .filter(|key| windows_native_task_key_counts.get(*key) == Some(&1))
        .cloned()
        .collect::<IndexSet<_>>();

    // The POSIX half is dropped and the Windows one is renamed to the bare stem, so `build.ps1`
    // becomes the `build` the POSIX file used to answer to. Without that the task would only be
    // reachable as `build.ps1`, which is not a name anyone wrote down.
    file_tasks
        .into_iter()
        .filter_map(|mut task| {
            let key = task_key(&task);
            if !is_windows_native(&task) {
                return if windows_takeover_keys.contains(&key) {
                    None
                } else {
                    Some(task)
                };
            }
            if windows_takeover_keys.contains(&key) {
                task.name = key.1;
            }
            Some(task)
        })
        .collect()
}

pub(super) fn strip_task_extension(name: &str) -> &str {
    if let Some((prefix, task_part)) = name.rsplit_once(':') {
        let task_without_ext = strip_extension(task_part);
        if task_without_ext == task_part {
            name
        } else {
            &name[..prefix.len() + 1 + task_without_ext.len()]
        }
    } else {
        strip_extension(name)
    }
}

#[cfg(all(test, unix))]
mod tests;
