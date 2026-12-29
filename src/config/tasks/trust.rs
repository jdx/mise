use crate::config::config_file::{is_path_trusted, trust_check};
use crate::config::settings::{Settings, SettingsExt};
use crate::file::display_path;
use crate::task::{RunEntry, Task};
use crate::tera::contains_template_syntax;
use crate::{dirs, file};
use jdx_err::{Result, bail};
use path_absolutize::Absolutize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::includes::{collect_task_files, default_task_includes, is_user_global_task_dir};
use crate::config::discovery::{all_dirs_from, config_files_in_dir};
use crate::config::global_config::is_global_config;
use crate::config::monorepo::find_monorepo_root;
use crate::config::windows_share::leads_to_network_share;
use crate::config::{Config, ConfigMap, config_file, remote_include};

/// Whether the default task directory `path` exists. In safe mode one that leads to a network
/// share does not count, and is not looked at (see [`leads_to_network_share`]).
fn is_task_dir(path: &Path) -> bool {
    !(Settings::safe_mode() && leads_to_network_share(path)) && path.is_dir()
}

/// Whether `dir` is a project by its default task directories (`mise-tasks`, `.mise/tasks`, ...):
/// mise loads the tasks there with no config file, so a tree that holds only tasks is a project
/// too. The global task directories do not count, including those the global scope loads at
/// `MISE_GLOBAL_CONFIG_ROOT` such as `~/mise-tasks` ([`is_user_global_task_dir`]), and nor does a
/// directory that is part of another project's task path, such as the `.config` in
/// `.config/mise/tasks`.
pub(crate) fn holds_project_task_dir(dir: &Path) -> bool {
    default_task_includes()
        .iter()
        .map(|include| dir.join(include))
        .any(|task_dir| {
            is_task_dir(&task_dir)
                && !is_global_task_include_path(&task_dir)
                && !is_user_global_task_dir(&task_dir)
                && config_file::config_root::spelled_project(&task_dir.join("task")) == dir
        })
}

/// Whether a process that requires explicit trust would accept every file task in the default
/// task directories (`mise-tasks`, `.mise/tasks`, ...) from `start` up, leaving out the global
/// ones. A trusted config in the same directory vouches for them, as trust of the directory
/// does; otherwise each file needs trust of its own, which is how paranoid mode records it.
pub(crate) fn default_task_dirs_trusted_from(start: &Path) -> bool {
    all_dirs_from(start).unwrap_or_default().iter().all(|dir| {
        let task_dirs = default_task_includes()
            .iter()
            .map(|include| dir.join(include))
            .filter(|path| is_task_dir(path) && !is_global_task_include_path(path))
            .collect::<Vec<_>>();
        task_dirs.is_empty()
            || config_file::is_trusted(dir)
            || config_files_in_dir(dir)
                .iter()
                .any(|path| !is_global_config(path) && config_file::vouches_for_project(path))
            || task_dirs.iter().all(|task_dir| {
                // the files the task loader reads: TOML and executables
                collect_task_files(task_dir, &[]).is_ok_and(|files| {
                    files
                        .iter()
                        .filter(|file| {
                            file.extension().is_some_and(|ext| ext == "toml")
                                || file::is_executable(file)
                        })
                        .all(|file| is_path_trusted(file))
                })
            })
    })
}

/// Whether `dir` has any of the default task directories, global ones aside.
pub(crate) fn has_default_task_dir(dir: &Path) -> bool {
    default_task_includes()
        .iter()
        .map(|include| dir.join(include))
        .any(|path| {
            is_task_dir(&path)
                && !is_global_task_include_path(&path)
                && !is_user_global_task_dir(&path)
        })
}

/// Whether a loaded task comes from config the user trusts, by the rules the task loader uses:
/// global and system config are the user's own, a task from a remote include was named by a
/// config that had to be trusted, a trusted project config vouches for the task files of its
/// config root, and a task file can be trusted on its own. A task from a tasks-only
/// `mise.toml` or a bare `mise-tasks` directory nobody trusted is none of these: it loads
/// because it is inert until someone names it, as `mise run <task>` does.
///
/// Those exemptions are for the file that defines the task. Every other file that added to it
/// (`additional_config_sources`: a metadata overlay such as `env` or `depends`, a template) has
/// to be trusted on its own: a config folder fragment is a trust root of its own, so a
/// tasks-only one nobody trusted could otherwise change a trusted task's environment.
pub fn task_is_trusted(config: &Config, task: &Task) -> bool {
    let source_is_trusted = |path: &Path| {
        is_global_config(path) || is_global_task_include_path(path) || is_path_trusted(path)
    };
    let base_is_trusted = task.remote_include.is_some()
        || source_is_trusted(&task.config_source)
        || config.config_files.iter().any(|(path, cf)| {
            // the global config root is also the root of a project config placed directly in
            // `$HOME`, which it does not vouch for
            !is_global_config(path)
                && task.config_root.as_deref() == Some(cf.config_root().as_path())
                && config_file::vouches_for_project(path)
        });
    base_is_trusted
        && task
            .additional_config_sources
            .iter()
            .all(|path| source_is_trusted(path))
}

static ONLY_TRUSTED_TASKS: AtomicBool = AtomicBool::new(false);

/// Makes the task executor refuse, from now on in this process, any task [`task_is_trusted`]
/// rejects. For a command that runs a task nobody named, such as `mise bootstrap`.
pub fn run_only_trusted_tasks() {
    ONLY_TRUSTED_TASKS.store(true, Ordering::Relaxed);
}

/// Whether the task executor refuses tasks from untrusted config: after
/// [`run_only_trusted_tasks`], and in a process that requires explicit trust, which has no typed
/// `mise run` behind it.
pub(crate) fn runs_only_trusted_tasks() -> bool {
    ONLY_TRUSTED_TASKS.load(Ordering::Relaxed) || config_file::requires_explicit_trust()
}

/// The first task that running `roots` would reach and that [`task_is_trusted`] rejects: a
/// root itself, a task in its `depends` or `depends_post` graph, or a task a `run` entry
/// names (`{ task = ... }` or `{ tasks = [...] }`), followed transitively. Names resolve
/// against every loaded task and a name matches every task it could mean, so an untrusted
/// task that could stand in for one of them counts as reached. This is the early answer, before
/// anything runs; a name only the executor can resolve, such as a templated `run` entry, is
/// checked when the executor schedules it (see [`runs_only_trusted_tasks`]). `skip_deps` is the
/// run's own: tasks a `run` entry starts are then followed without their dependencies, as the
/// executor starts them, and so are the roots.
pub async fn untrusted_task_reached(
    config: &Arc<Config>,
    roots: Vec<Task>,
    skip_deps: bool,
) -> Result<Option<Task>> {
    // A task reached with other arguments can depend on other tasks, so it counts again.
    let mut seen: HashSet<(String, Vec<String>)> = HashSet::new();
    let mut pending = roots;
    if skip_deps {
        for task in &mut pending {
            task.depends.clear();
            task.depends_post.clear();
            task.wait_for.clear();
        }
    }
    while !pending.is_empty() {
        let deps =
            crate::task::Deps::new_for_inspection(config, std::mem::take(&mut pending)).await?;
        for task in deps.all() {
            if !task_is_trusted(config, task) {
                return Ok(Some(task.clone()));
            }
            if !seen.insert((task.name.clone(), task.args.clone())) {
                continue;
            }
            // Resolved by the executor's own lookup, so the tasks found here are the ones it
            // would start, with the arguments it would give them.
            for entry in task.run() {
                // The executor renders a templated entry with the task's usage values and
                // environment before it looks the names up. Rendering it here the same way would
                // need that environment, so such an entry is left to the executor, which checks
                // the tasks it resolves before it schedules them or installs their tools.
                if crate::task::RunEntryExt::has_tera_template(entry) {
                    continue;
                }
                let (specs, entry_args) = match entry {
                    RunEntry::Script(_) | RunEntry::Parallel { .. } => (&[][..], None),
                    RunEntry::SingleTask { task, args, .. } => (
                        std::slice::from_ref(task),
                        (!args.is_empty()).then_some(args.as_slice()),
                    ),
                    RunEntry::TaskGroup { tasks } => (tasks.as_slice(), None),
                };
                for spec in specs {
                    let spec = crate::task::resolve_task_pattern(spec, Some(task));
                    // A name that does not resolve as written is left to the executor too.
                    if let Ok(tasks) = crate::task::task_executor::resolve_injected_tasks(
                        config,
                        &[spec],
                        entry_args,
                        skip_deps,
                    )
                    .await
                    {
                        pending.extend(tasks);
                    }
                }
            }
        }
    }
    Ok(None)
}

pub(crate) fn is_global_task_include_path(path: &Path) -> bool {
    global_task_include_dirs()
        .iter()
        .any(|dir| path_is_spelled_in_dir(path, dir))
}

fn global_task_include_dirs() -> [PathBuf; 2] {
    [
        dirs::CONFIG.join("tasks"),
        dirs::SYSTEM_CONFIG.join("tasks"),
    ]
}

/// Every way of writing the global and system task directories ([`dir_spellings`]), for a caller
/// that asks [`path_is_spelled_among`] about one path after another. Working them out reads
/// every directory above each of the two as a link, which [`is_global_task_include_path`] does
/// again for each path.
pub(crate) fn global_task_include_dir_spellings() -> Vec<PathBuf> {
    global_task_include_dirs()
        .iter()
        .filter_map(|dir| dir.absolutize().ok())
        .flat_map(|dir| dir_spellings(&dir))
        .collect()
}

/// Whether `path`, as written, names something inside `dir`. Links on the way to `dir` itself are
/// followed, so `dir` reached under another spelling (a linked home or config directory) still
/// counts, but links in `path` below that are not: a project file that links into `dir` is still
/// the project's file.
///
/// A `..` that goes up from a link in `path` makes it name no directory: the system opens it
/// beside where the link leads, while its components, once the `..` is dropped by name, can spell
/// `dir`. A project's `linked/../../.config/mise/tasks` is not the global task directory.
pub(super) fn path_is_spelled_in_dir(path: &Path, dir: &Path) -> bool {
    let Some(path) = spelled_path(path) else {
        return false;
    };
    let Ok(dir) = dir.absolutize() else {
        return false;
    };
    dir_spellings(&dir)
        .iter()
        .any(|spelling| path.starts_with(spelling))
}

/// [`path_is_spelled_in_dir`] for a directory whose `spellings` the caller holds.
pub(crate) fn path_is_spelled_among(path: &Path, spellings: &[PathBuf]) -> bool {
    spelled_path(path)
        .is_some_and(|path| spellings.iter().any(|spelling| path.starts_with(spelling)))
}

/// `path` made absolute, unless a `..` in it goes up from a link, when its components do not
/// spell the file it names.
fn spelled_path(path: &Path) -> Option<PathBuf> {
    if !matches!(config_file::link_left_through_parent_dir(path), Ok(None)) {
        return None;
    }
    Some(path.absolutize().ok()?.to_path_buf())
}

/// The ways of writing `dir`: as given, with any set of the links on the way to it followed,
/// and fully resolved. Following only some of them matters as much as following all: on macOS
/// every temporary directory is below the `/var` -> `/private/var` link, so a linked home in one
/// is written `/var/.../real-home` as often as `/private/var/.../real-home`.
fn dir_spellings(dir: &Path) -> Vec<PathBuf> {
    // Bounds the walk for links that lead to each other.
    const MAX_SPELLINGS: usize = 64;
    let mut spellings = vec![dir.to_path_buf()];
    let mut next = 0;
    while next < spellings.len() && spellings.len() < MAX_SPELLINGS {
        let spelling = spellings[next].clone();
        next += 1;
        for ancestor in spelling.ancestors() {
            let is_link = ancestor
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink());
            let Some(target) = is_link.then(|| std::fs::read_link(ancestor).ok()).flatten() else {
                continue;
            };
            let target = match ancestor.parent() {
                Some(parent) if target.is_relative() => parent.join(target),
                _ => target,
            };
            let Ok(target) = target.absolutize() else {
                continue;
            };
            let rest = spelling.strip_prefix(ancestor).unwrap_or(Path::new(""));
            let followed = target.join(rest);
            if !spellings.contains(&followed) {
                spellings.push(followed);
            }
        }
    }
    if let Ok(resolved) = dir.canonicalize() {
        let resolved = dunce::simplified(&resolved).to_path_buf();
        if !spellings.contains(&resolved) {
            spellings.push(resolved);
        }
    }
    spellings
}

/// The first config or task source safe mode kept this process from reading, described for a
/// message.
static SAFE_MODE_SKIPPED_SOURCE: Mutex<Option<String>> = Mutex::new(None);

/// Records a source for [`safe_mode_skipped_source`], unless one already is.
pub(in crate::config) fn record_safe_mode_skip(what: impl FnOnce() -> String) {
    let mut skipped = SAFE_MODE_SKIPPED_SOURCE
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if skipped.is_none() {
        *skipped = Some(what());
    }
}

/// What safe mode kept this process from reading first, if anything: a task file outside its
/// project (see [`skip_task_file_outside`]), a remote task include, or an `include` of project
/// config. The tools and versions it names are then missing from what this process saw, so
/// nothing may be removed as unused. It is a phrase for a message, such as "the task file X,
/// which resolves outside its project" or "the remote task include `URL`".
pub fn safe_mode_skipped_source() -> Option<String> {
    SAFE_MODE_SKIPPED_SOURCE
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
}

/// Forgets the recorded source, for a test that checks what is recorded next. The caller holds
/// the settings lock.
#[cfg(all(test, windows))]
pub(crate) fn clear_safe_mode_skipped_source() {
    *SAFE_MODE_SKIPPED_SOURCE
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = None;
}

/// Records that safe mode skips `include`, a remote task include, when `bounds` says the
/// config that declared it is limited (see [`safe_mode_task_include_bounds`]). Code that
/// lists only local task files drops remote includes without fetching them, and must
/// still note that their tasks are unknown.
///
/// Remote includes are experimental, so without `experimental` the include loads in no mode and
/// safe mode hides nothing by skipping it: nothing is recorded.
pub(crate) fn note_remote_include_skipped(include: &str, bounds: Option<&[PathBuf]>) {
    if bounds.is_some() && Settings::get().experimental {
        record_safe_mode_skip(|| format!("the remote task include `{include}`"));
    }
}

/// The directories that, in safe mode, the task files reached through the task includes
/// of the project config at `dir` must resolve inside: `dir`, the checkout holding it,
/// and the monorepo it belongs to among `config_files`. A checkout or monorepo that is the
/// home directory or one above it does not count, since that holds the user's own files.
/// `None` means there is no limit: outside safe mode, or for global config (`is_global`).
pub(crate) fn safe_mode_task_include_bounds(
    dir: &Path,
    is_global: bool,
    config_files: &ConfigMap,
) -> Option<Vec<PathBuf>> {
    if is_global || !Settings::safe_mode() {
        return None;
    }
    let dir = task_include_bound_dir(dir);
    let mut bounds = vec![dir.clone()];
    if let Some(checkout) = dir.ancestors().find(|d| is_checkout(d))
        && holds_only_project_files(checkout)
    {
        bounds.push(checkout.to_path_buf());
    }
    if let Some(root) = find_monorepo_root(config_files) {
        let root = file::desymlink_path(&root);
        if dir.starts_with(&root) && holds_only_project_files(&root) {
            bounds.push(root);
        }
    }
    Some(bounds)
}

/// Whether safe mode keeps `path`, a file that the config file `config` names relative to
/// its root, from being read because it resolves outside the project, as for a task file
/// (see [`safe_mode_task_include_bounds`]). Always `false` outside safe mode and for
/// global config.
pub(crate) fn safe_mode_outside_project(
    path: &Path,
    config: &Path,
    config_files: &ConfigMap,
) -> bool {
    resolve_in_safe_mode(path, config, config_files).is_none()
}

/// `path` with its links resolved, or `None` when [`safe_mode_outside_project`]. A caller
/// that reads the file reads the result, so a link that changes after the check cannot lead
/// it elsewhere.
pub(crate) fn resolve_in_safe_mode(
    path: &Path,
    config: &Path,
    config_files: &ConfigMap,
) -> Option<PathBuf> {
    let root = config_file::config_root::config_root(config);
    let bounds = safe_mode_task_include_bounds(&root, is_global_config(config), config_files);
    resolve_within(path, bounds.as_deref())
}

/// `path` with its links resolved, or `None` when that is outside `bounds` (see
/// [`safe_mode_task_include_bounds`]; with none, nothing is outside). A path that leads to a
/// network share is outside, and is not resolved to find that out: Windows would contact the
/// server and sign in to it.
fn resolve_within(path: &Path, bounds: Option<&[PathBuf]>) -> Option<PathBuf> {
    let Some(bounds) = bounds else {
        return Some(file::desymlink_path(path));
    };
    if leads_to_network_share(path) {
        return None;
    }
    let resolved = file::desymlink_path(path);
    bounds
        .iter()
        .any(|bound| resolved.starts_with(bound))
        .then_some(resolved)
}

/// Whether `dir` holds a `.git`. One that leads to a network share counts without being followed:
/// looking further up for another could only widen the bounds.
fn is_checkout(dir: &Path) -> bool {
    let git = dir.join(".git");
    leads_to_network_share(&git) || git.exists()
}

/// The resolved directory that bounds the task includes of the config whose root is `dir`
/// in safe mode. That is `dir` itself while it resolves inside the project that holds it by
/// name, and the project otherwise: a `conf.d` folder that links outside the checkout keeps
/// its includes resolving in the folder, but the folder's target is not the project's.
fn task_include_bound_dir(dir: &Path) -> PathBuf {
    let project = file::desymlink_path(&config_file::config_root::spelled_project(
        &dir.join("mise.toml"),
    ));
    let resolved = file::desymlink_path(dir);
    if resolved.starts_with(&project) {
        resolved
    } else {
        project
    }
}

/// Whether `root`, the checkout or monorepo holding a project, can bound its task includes in
/// safe mode (see [`safe_mode_task_include_bounds`]): not the home directory or one above it,
/// which holds the user's own files. `root` is resolved, so `HOME` is compared resolved too.
fn holds_only_project_files(root: &Path) -> bool {
    !file::desymlink_path(&dirs::HOME).starts_with(root)
}

/// Whether safe mode keeps `path`, a task include or a file found below one, from being
/// read because it resolves outside `bounds` (see [`safe_mode_task_include_bounds`]).
/// Safe mode loads project config without trust, and an include can name any path:
/// `~/.cargo/credentials.toml`, an absolute path, `../..`, or a link the checkout ships.
/// Such a file is the user's, not the project's, and reading it as a task file would put
/// its text into a parse error or a task listing. The comparison is on resolved paths,
/// since `..` and a link both keep the project as a lexical prefix. A path that leads to a
/// network share is skipped without opening it, so callers ask this before they look at `path`.
pub fn skip_task_file_outside(path: &Path, bounds: Option<&[PathBuf]>) -> bool {
    if bounds.is_none() {
        return false;
    }
    // The global task directory is not exempt by how `path` is spelled: the global loader reads
    // it with no bounds, and a project include naming a link in it is a project include.
    if resolve_within(path, bounds).is_some() {
        return false;
    }
    let what = if leads_to_network_share(path) {
        "task include"
    } else if path.is_dir() {
        "task directory"
    } else {
        "task file"
    };
    record_safe_mode_skip(|| {
        format!(
            "the {what} {}, which resolves outside its project",
            display_path(path)
        )
    });
    warn_once!(
        "ignoring {what} {}: it resolves outside the project and safe mode (MISE_SAFE=1) is on; move it into the project to use it in safe mode",
        display_path(path)
    );
    true
}

pub(super) fn trust_check_task_include(path: &Path, require_trust: bool) -> Result<()> {
    if task_include_needs_trust(path, require_trust)? {
        trust_check(path)?;
    }
    Ok(())
}

/// Whether the task include `path` needs [`trust_check`] before it loads. Fails for a TOML task
/// file over the size limit, which the loader refuses anyway; refusing it here keeps the trust
/// check from reading it whole.
pub(super) fn task_include_needs_trust(path: &Path, require_trust: bool) -> Result<bool> {
    if path.extension().is_some_and(|e| e == "toml") {
        file::ensure_config_file_size(path)?;
    }
    Ok(require_trust && !is_global_task_include_path(path) && task_include_requires_trust(path))
}

/// Paranoid mode binds a project config's trust to its content, so a remote task file or task
/// include it names must be pinned the way a remote config include must be: the config's hash
/// then covers what is fetched. A source that can move is refused before anything is fetched.
/// Safe mode, where trust is not asked for, keeps its own rules.
pub(crate) fn ensure_remote_task_source_pinned(source: &str) -> Result<()> {
    if Settings::try_get().is_ok_and(|settings| settings.paranoid.config())
        && !Settings::safe_mode()
        && !remote_include::is_pinned(source)
    {
        bail!(
            "paranoid mode binds trust to content, so a remote task source must be a git:: URL \
             pinned to a commit sha or an oci:: reference pinned to a digest: {source}"
        );
    }
    Ok(())
}

/// A downloaded remote task file renders like a local one, so it needs the
/// trust of the config that names it under the same rule as a local include.
pub(crate) fn trust_check_remote_task_file(config_source: &Path, file: &Path) -> Result<()> {
    if remote_task_file_requires_trust(file) {
        config_file::trust_check_project(config_source)?;
    }
    Ok(())
}

/// [`task_include_requires_trust`], reading the file the way the remote loader
/// does: only its `#MISE` headers render, even when its name ends in `.toml`,
/// so a template elsewhere in the script needs no trust.
fn remote_task_file_requires_trust(path: &Path) -> bool {
    if Settings::try_get().is_ok_and(|settings| settings.paranoid.config()) {
        return true;
    }
    let Ok(body) = file::read_config_to_string(path) else {
        return true;
    };
    crate::task::header_has_decoded_template(&body) || crate::task::header_declares_secrets(&body)
}

/// Template-free task files are inert at load time: TOML and `#MISE` headers
/// are only parsed, and the scripts themselves only run on an explicit
/// `mise run`. Templates are what can execute code while tasks load (via
/// exec() etc. when task fields render), so only files containing template
/// syntax need trust. Paranoid mode keeps requiring trust for everything.
fn task_include_requires_trust(path: &Path) -> bool {
    // A process that requires explicit trust has no typed `mise run` behind it,
    // so nothing has consented to the scripts either.
    if Settings::try_get().is_ok_and(|settings| settings.paranoid.config())
        || config_file::requires_explicit_trust()
    {
        return true;
    }
    // Bounded: a file too large to scan needs trust like one that cannot be read.
    let Ok(body) = file::read_config_to_string(path) else {
        // can't read it — fall back to requiring trust
        return true;
    };
    // literal delimiters, plus escaped ones (e.g. `{{`) that decode to
    // templates after TOML parsing and would render at load time
    contains_template_syntax(&body)
        || crate::task::file_has_decoded_template(path, &body)
        || crate::task::file_declares_secrets(path, &body)
}

#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn test_path_is_spelled_in_dir_does_not_follow_links_into_it() -> Result<()> {
        let tmp = TempDir::new()?;
        assert_path_spellings(tmp.path())?;
        // A link above everything, as macOS has in `/var` -> `/private/var` for every temp
        // directory: paths written below it still name the same files.
        let real_root = tmp.path().join("real-root");
        fs::create_dir_all(&real_root)?;
        std::os::unix::fs::symlink(&real_root, tmp.path().join("linked-root"))?;
        assert_path_spellings(&tmp.path().join("linked-root"))
    }

    #[cfg(unix)]
    fn assert_path_spellings(root: &Path) -> Result<()> {
        use std::os::unix::fs::symlink;
        let real_home = root.join("real-home");
        let dotfiles = root.join("dotfiles");
        fs::create_dir_all(real_home.join(".config"))?;
        fs::create_dir_all(dotfiles.join("mise/tasks/setup"))?;
        File::create(dotfiles.join("mise/tasks/build"))?;
        symlink(dotfiles.join("mise"), real_home.join(".config/mise"))?;
        let home = root.join("home");
        symlink(&real_home, &home)?;
        let tasks = home.join(".config/mise/tasks");

        // the global directory under each of its spellings
        for spelling in [
            tasks.clone(),
            real_home.join(".config/mise/tasks"),
            dotfiles.join("mise/tasks"),
        ] {
            assert!(
                path_is_spelled_in_dir(&spelling.join("build"), &tasks),
                "{}",
                spelling.display()
            );
        }

        let project = root.join("project");
        fs::create_dir_all(project.join("mise-tasks"))?;
        fs::create_dir_all(project.join(".mise"))?;
        symlink(tasks.join("build"), project.join("mise-tasks/bootstrap"))?;
        symlink(tasks.join("setup"), project.join(".mise/tasks"))?;
        symlink(&tasks, project.join("mise-tasks/all"))?;
        symlink(home.join(".config/mise"), project.join("config"))?;
        for linked in [
            project.join("mise-tasks/bootstrap"),
            project.join(".mise/tasks/bootstrap"),
            project.join("mise-tasks/all/build"),
            project.join("config/tasks/build"),
        ] {
            assert!(
                !path_is_spelled_in_dir(&linked, &tasks),
                "{}",
                linked.display()
            );
        }

        // A `..` that goes up from a link: the system opens it beside where the link leads, here a
        // directory of the project's, though its components without the `..` spell the global one.
        fs::create_dir_all(project.join("a/b"))?;
        fs::create_dir_all(real_home.join("proj"))?;
        symlink(project.join("a/b"), real_home.join("proj/linked"))?;
        let through_link = home.join("proj/linked/../../.config/mise/tasks/build");
        assert!(!path_is_spelled_in_dir(&through_link, &tasks));
        // Without a link, `..` is resolved by name as the system resolves it.
        assert!(path_is_spelled_in_dir(
            &home.join("proj/../.config/mise/tasks/build"),
            &tasks
        ));
        Ok(())
    }
}
