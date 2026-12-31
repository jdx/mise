use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock as Lazy, Mutex};

use path_absolutize::Absolutize;
use xx::regex;

use crate::config::{discovered_global_config, is_conf_d_folder_file, is_global_config};
use crate::env;

static CONFIG_ROOT_CACHE: Lazy<Mutex<HashMap<PathBuf, PathBuf>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// [`linked_project`] for each absolute path asked about. Every config's trust root is judged
/// through it, a dozen times or more for each config in one run of `hook-env`, and each answer
/// stats every directory above the file. Cleared with [`CONFIG_ROOT_CACHE`], which the answer
/// already depends on, whenever settings are reloaded.
///
/// An answer can go stale while the command runs, as when a directory is replaced by a link while
/// `mise edit` waits for the editor, so a check that guards a write or a trust approval asks
/// [`linked_project_uncached`] instead.
static LINKED_PROJECT_CACHE: Lazy<Mutex<HashMap<PathBuf, Option<PathBuf>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Every way of writing the global and system task directories, which [`linked_project`] holds
/// each path against. They depend on the links above the user's own config directories and not
/// on the path asked about, and working them out reads each directory above the two as a link,
/// so they are remembered and cleared with [`LINKED_PROJECT_CACHE`]. [`linked_project_uncached`]
/// works them out afresh, as it does everything else.
static GLOBAL_TASK_DIR_SPELLINGS: Mutex<Option<Arc<Vec<PathBuf>>>> = Mutex::new(None);

fn global_task_dir_spellings() -> Arc<Vec<PathBuf>> {
    GLOBAL_TASK_DIR_SPELLINGS
        .lock()
        .unwrap()
        .get_or_insert_with(|| Arc::new(crate::config::global_task_include_dir_spellings()))
        .clone()
}

pub(crate) fn reset() {
    CONFIG_ROOT_CACHE.lock().unwrap().clear();
    LINKED_PROJECT_CACHE.lock().unwrap().clear();
    *GLOBAL_TASK_DIR_SPELLINGS.lock().unwrap() = None;
}

/// The config file a template is being rendered for, made absolute but not
/// resolved. Absolute in every case a working directory can be established —
/// see the fallback chain below for the one that cannot.
///
/// Deliberately not desymlinked. Which of the two a caller wants depends on why
/// the file is a symlink: a shared config linked into `conf.d` wants where the
/// real file lives, and a config that merely sits behind a symlinked home wants
/// the path it was reached by. Templates choose with the filters mise already
/// has — `{{ config_source | canonicalize | dirname }}` for the first,
/// `{{ config_source | dirname }}` for the second — rather than mise choosing
/// for them here.
///
/// Returns a `String` rather than a `PathBuf` so a path that is not valid UTF-8
/// still renders: serde's `PathBuf` serializer fails such a path outright, which
/// would turn one odd byte in a directory name into a template error. Lossy is
/// the better failure here — the value is being handed to a text template.
pub(crate) fn config_source(path: &Path) -> String {
    // `absolutize` asks the OS for the working directory, so it fails when that
    // directory has gone away underneath the process. `dirs::CWD` was captured
    // at startup and still holds a usable base in that case; joining a relative
    // path onto it is absolute, and joining an absolute one returns it
    // unchanged, so the same step is right either way.
    //
    // If both are unavailable the path is returned as given. That is the only
    // case where the value can be relative, and it means the working directory
    // was already gone before mise started — returning something a template can
    // render still beats failing the render, which is why this degrades rather
    // than propagating an error.
    path.absolutize()
        .map(|p| p.to_path_buf())
        .ok()
        .or_else(|| crate::dirs::CWD.as_ref().map(|cwd| cwd.join(path)))
        .unwrap_or_else(|| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

/// The project a config was found in: its config root, or for a conf.d folder fragment the
/// directory that holds the `conf.d`.
///
/// A fragment's project comes from the directories the fragment is in. The `mise.toml` beside
/// its `conf.d` can be a link to global config, whose root is not the project.
fn enclosing_project(path: &Path) -> PathBuf {
    project_of_root(path, config_root(path))
}

/// [`enclosing_project`] for the config at `path` whose config root is `root`.
fn project_of_root(path: &Path, root: PathBuf) -> PathBuf {
    if let Some(owner) = crate::config::conf_d::project(path) {
        return owner;
    }
    if is_conf_d_folder_file(path)
        && let Some(conf_d) = root.parent()
    {
        return spelled_config_root(&conf_d.join("mise.toml"));
    }
    root
}

/// The project that holds a config root of its own: a conf.d folder, or `.config/mise` for
/// `.config/mise/mise.toml`. `None` for any other config and for global config.
///
/// Such a root is part of the project, so an ignore or untrust of the project covers it.
pub fn nested_root_project(path: &Path) -> Option<PathBuf> {
    if is_global_config(path) {
        return None;
    }
    let path = path.absolutize().ok()?.to_path_buf();
    // An installed Git folder belongs to its declaring project even
    // though its files are stored outside that project's directory.
    if let Some(project) = crate::config::conf_d::project(&path) {
        return Some(project);
    }
    let root = config_root(&path);
    let project = outer_project(&path);
    (project != root && root.starts_with(&project)).then_some(project)
}

/// The project directory a config belongs to: [`enclosing_project`], with `.config/mise` taken
/// back to the directory that holds `.config`.
fn outer_project(path: &Path) -> PathBuf {
    outside_config_dir(enclosing_project(path))
}

/// `project`, with `.config/mise` taken back to the directory that holds `.config`.
fn outside_config_dir(project: PathBuf) -> PathBuf {
    if project.ends_with(".config/mise")
        && let Some(outer) = project.parent().and_then(Path::parent)
    {
        return outer.to_path_buf();
    }
    project
}

/// The project whose directory holds `path` when `path` is global config only through a link,
/// such as a project's `mise.toml` linked to the global config: the project its components name,
/// as they would for any other file there. `None` for global config at its own path, for a real
/// file the global config dir links to (a dotfiles checkout, which is global config because the
/// user made it so), and for a file that is not global config.
///
/// [`config_root`] gives such a link the global root, the home directory, since global config is
/// trusted for what it resolves to. The project that holds the link is still the one a command
/// given that directory means.
pub fn linked_global_project(path: &Path) -> Option<PathBuf> {
    let path = path.absolutize().ok()?.to_path_buf();
    crate::config::is_project_link_to_global_config(&path).then(|| project_by_name(&path))
}

/// The project directory the absolute `path` names: [`outer_project`] from its components alone,
/// whatever file is there now.
///
/// A trust record holds its path as it was resolved when the record was written. The project
/// that owns the record is decided from that path: a link that has since replaced the file, to
/// global config or another checkout, does not move the record out of its project.
pub fn project_by_name(path: &Path) -> PathBuf {
    outside_config_dir(project_of_root(path, config_root_by_name(path)))
}

/// The config root the absolute `path` names: [`config_root`] from its components alone,
/// without the lookups that follow a link at the path, such as whether it now leads to global
/// config. [`project_by_name`] is the project that holds this root.
pub fn config_root_by_name(path: &Path) -> PathBuf {
    if is_conf_d_folder_file(path) {
        path.parent()
            .map_or_else(|| path.to_path_buf(), Path::to_path_buf)
    } else {
        spelled_config_root(path)
    }
}

/// The project a config was found in, when a symlink lies between that project's directory and
/// the config, the config itself included.
///
/// Such a link is content of the project, so it decides nothing about trust: a config reached
/// through it is trusted only when the project is, whatever the link leads to. Global and system
/// config are exempt, since the user placed them and any link in them.
///
/// A file that is not config, such as the script a task names, has no config root of its own:
/// [`linked_script_project`] decides it alone, so a script linked to another file in its project
/// is not linked out of it. Which one a file is, is guessed from its name here; a caller that
/// knows it holds a script asks [`linked_project_of_script`]. The global and system task
/// directories are the user's, as global config is, so a task file there is exempt too.
///
/// A `..` that goes up from a link in `path` as written counts too, attributed to the project
/// above that link (see [`link_left_through_parent_dir`]): making the path absolute drops the
/// `..` by name, so the components left would name a file other than the one the system opens.
pub fn linked_project(path: &Path) -> Option<PathBuf> {
    // A relative path is resolved against the working directory, so only absolute ones are
    // remembered.
    if !path.is_absolute() {
        return linked_project_uncached(path);
    }
    if let Some(cached) = LINKED_PROJECT_CACHE.lock().unwrap().get(path) {
        return cached.clone();
    }
    let project = linked_project_with(path, |path| {
        crate::config::path_is_spelled_among(path, &global_task_dir_spellings())
    });
    LINKED_PROJECT_CACHE
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), project.clone());
    project
}

/// [`linked_project`], worked out afresh from the disk as it is now, for a check that guards a
/// write or a trust approval.
pub(crate) fn linked_project_uncached(path: &Path) -> Option<PathBuf> {
    linked_project_with(path, crate::config::is_global_task_include_path)
}

fn linked_project_with(
    path: &Path,
    is_global_task_include_path: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if is_global_config(path) || is_global_task_include_path(path) {
        return None;
    }
    if let Some((_, project)) = link_left_through_parent_dir(path) {
        return Some(project);
    }
    let written = path;
    let path = path.absolutize().ok()?.to_path_buf();
    if is_project_script(&path) {
        return script_link_project(written);
    }
    let project = outer_project(&path);
    path.ancestors()
        .take_while(|p| *p != project && p.starts_with(&project))
        .any(is_link)
        .then_some(project)
}

/// The project that holds `path`, a file that is not config, when a link between that project's
/// directory and the file, the file itself included, leads out of the project. A script reached
/// through such a link is the project's to change, as linked config is.
///
/// The projects are the directories above `path` as written, links not followed, that hold a
/// project config or a default task directory such as `mise-tasks`, nearest first, and the first one a link below it leads out of is the answer. A
/// project further up still counts when a nearer one has no such link: a project the link leads
/// into does not take the script from the project that holds the link, so a task cannot borrow
/// another project's trust by naming a script below a link to it. A link that is itself a
/// directory with config in it is not a project: it is a component of the project above it. A
/// project whose only config is global, such as the home directory, is exempt, as global config is.
fn linked_script_project(path: &Path) -> Option<PathBuf> {
    // Most paths have no link at all, so the directories are searched for config only when one
    // does.
    if !path.ancestors().any(is_link) {
        return None;
    }
    let mut links = vec![];
    for dir in path.ancestors() {
        if is_link(dir) {
            links.push(dir);
            continue;
        }
        if dir == path || !holds_script_project(dir) {
            continue;
        }
        let Ok(root) = dir.canonicalize() else {
            continue;
        };
        let leads_out = |link: &&Path| {
            !link
                .canonicalize()
                .is_ok_and(|target| target.starts_with(&root))
        };
        if links.iter().any(leads_out) {
            return Some(dir.to_path_buf());
        }
    }
    None
}

/// Whether `dir` is a project for [`linked_script_project`]: it holds a project config, or a
/// default task directory such as `mise-tasks`. A directory whose only config is global, such
/// as the home directory, is not one.
fn holds_script_project(dir: &Path) -> bool {
    crate::config::config_files_in_dir(dir)
        .iter()
        .any(|file| !is_global_config(file))
        || crate::config::holds_project_task_dir(dir)
}

/// [`linked_project`] for `path`, a file the caller knows is a script, such as the one a task
/// runs: its name does not make it config, so a dot-named script such as `.deploy` is judged
/// like any other script.
pub fn linked_project_of_script(path: &Path) -> Option<PathBuf> {
    if is_global_config(path) || crate::config::is_global_task_include_path(path) {
        return None;
    }
    script_link_project(path)
}

/// [`linked_script_project`] for `path` as written. A `..` that steps back out of a link
/// leaves where the link leads, as the filesystem resolves it, so the path made absolute,
/// which drops the link with the `..`, does not name the file a read opens. Such a path is
/// refused as reached through a link out of the project that holds the link, wherever the
/// link leads: the project [`link_left_through_parent_dir`] finds, as for config.
fn script_link_project(path: &Path) -> Option<PathBuf> {
    if let Some((_, project)) = link_left_through_parent_dir(path) {
        return Some(project);
    }
    linked_script_project(&path.absolutize().ok()?)
}

/// Whether the absolute `path` is a file such as a task's script, which [`linked_script_project`]
/// judges, rather than config: a file not named like config, or a file below a default task
/// directory such as `mise-tasks`, whose files are tasks whatever their names. A file with one
/// of mise's config names is config wherever it is. Files the user placed are judged as config,
/// as global config is: anything under the global or system config directory.
fn is_project_script(path: &Path) -> bool {
    let named_as_script = path
        .file_name()
        .is_some_and(|name| !names_project_config(&name.to_string_lossy()))
        && !super::looks_like_config_file(path);
    // `is_in_default_task_dir` comes first: it returns at once for the paths most configs have,
    // with no task directory name above them, while `has_own_config_filename` walks and globs
    // every directory above the file. Every config's trust root is judged here, many times a run.
    let task_in_task_dir =
        || is_in_default_task_dir(path) && !crate::config::has_own_config_filename(path);
    (named_as_script || task_in_task_dir())
        && ![&*crate::dirs::CONFIG, &*crate::dirs::SYSTEM_CONFIG]
            .iter()
            .any(|dir| path.starts_with(dir))
}

/// Whether the absolute `path` is, as written, below a default task directory, such as
/// `mise-tasks` or `.mise/tasks`, of the project that holds it: the nearest directory above it
/// with a project config or a default task directory of its own, links not counted, as for
/// [`linked_script_project`]. A directory higher up named like a task directory does not count,
/// so a project kept at `.../mise-tasks/proj` is not a task directory's files.
fn is_in_default_task_dir(path: &Path) -> bool {
    let includes = crate::config::default_task_includes();
    let named_like_one = |dir: &Path| includes.iter().any(|include| dir.ends_with(include));
    // Most paths have no such name above them, so projects are looked for only when one does.
    if !path.ancestors().skip(1).any(named_like_one) {
        return false;
    }
    path.ancestors()
        .skip(1)
        .find(|dir| !is_link(dir) && holds_script_project(dir))
        .and_then(|root| path.strip_prefix(root).ok())
        .is_some_and(|rel| includes.iter().any(|include| rel.starts_with(include)))
}

/// The link that a `..` in `path`, as written, goes up from, with the nearest project above
/// that link. `None` for global and system config, as for [`linked_project`], and when no `..`
/// follows a link.
///
/// The system resolves `link/..` to the directory above where the link leads, so such a path
/// names a file the project above the link chose through that link, whatever its components
/// spell. Neither trust mode approves it: the user is asked to replace the link or name the file
/// by its own path.
pub fn link_left_through_parent_dir(path: &Path) -> Option<(PathBuf, PathBuf)> {
    if is_global_config(path) {
        return None;
    }
    let link = super::link_left_through_parent_dir(path).ok().flatten()?;
    let named = project_by_name(&link.with_file_name("mise.toml"));
    let project = named
        .ancestors()
        .take_while(|dir| !crate::dirs::HOME.starts_with(dir))
        .map(|dir| project_by_name(&dir.join("mise.toml")))
        .find(|dir| is_project_dir(dir))
        .unwrap_or(named);
    Some((link, project))
}

/// Whether `path` is a link: a symlink, or on Windows a directory junction too. A junction needs
/// no administrator rights to make, `canonicalize` follows it like a symlink, and only some Rust
/// releases' `Path::is_symlink` reports it.
pub(crate) fn is_link(path: &Path) -> bool {
    path.is_symlink() || is_junction(path)
}

/// Whether `path` is a directory junction (`mklink /J`). `read_link` reads the two name-surrogate
/// reparse points, symlinks and junctions, and fails on the others, such as a cloud file's.
#[cfg(windows)]
fn is_junction(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    path.symlink_metadata()
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        && std::fs::read_link(path).is_ok()
}

#[cfg(not(windows))]
fn is_junction(_path: &Path) -> bool {
    false
}

/// [`linked_project`] for a lockfile, which sits beside the config that owns it: a link that the
/// config would be reached through also leads to its lockfile.
///
/// Every config that may own the lockfile is asked, and the outermost project wins. The project
/// is the boundary the lockfile's directory must resolve inside, so a candidate whose own root
/// is a linked directory must not narrow it to that directory.
///
/// A conf.d fragment is a candidate of its own: in a `.mise` directory with no `mise.toml`, the
/// root of a `mise.toml` there would be `.mise` itself, and a `config.toml` there may be global
/// config, so neither would see a `.mise` that links out of the project.
///
/// It guards a write, so each candidate is judged afresh ([`linked_project_uncached`]).
pub(crate) fn linked_lockfile_project(lockfile: &Path) -> Option<PathBuf> {
    let conf_d_fragment = lockfile.with_file_name("conf.d").join("fragment.toml");
    ["mise.toml", "config.toml"]
        .into_iter()
        .map(|name| lockfile.with_file_name(name))
        .chain([conf_d_fragment])
        .filter_map(|candidate| linked_project_uncached(&candidate))
        .min_by_key(|project| project.components().count())
}

/// Whether `filename` is a project config rather than a task or script: a dotfile such as
/// `.tool-versions` or an idiomatic version file, a `mise*.toml`, or a manifest a version can be
/// read from.
fn names_project_config(filename: &str) -> bool {
    filename.starts_with('.')
        || (filename.starts_with("mise") && filename.ends_with(".toml"))
        || matches!(
            filename,
            "package.json"
                | "go.mod"
                | "Gemfile"
                | "Pipfile"
                | "pyproject.toml"
                | "rust-toolchain.toml"
                | "global.json"
                | "deno.json"
                | "deno.jsonc"
        )
}

/// The project around the config at `path` when the project its name gives is a link or lies
/// below one, such as `sub/mise.toml` or `sub/inner/mise.toml` below a `sub` that links out of
/// the checkout: [`linked_project`] looks only below that directory, so the link above it is no
/// one's content. The project is the nearest directory above the link that is a project of its
/// own (see [`is_project_dir`]), and again the one above that while it is or lies below a link
/// too.
///
/// A link that no project holds, such as `~/src/proj` linked to `/data/proj`, is where the user
/// put the project, so the linked directory stays the project and `None` is returned. The home
/// directory and the directories above it are never such a project: global config makes the home
/// directory look like one. Global and system config are exempt, as for [`linked_project`].
pub(crate) fn project_around_linked_root(path: &Path) -> Option<PathBuf> {
    if is_global_config(path) {
        return None;
    }
    let path = path.absolutize().ok()?.to_path_buf();
    let below_home = |dir: &&Path| !crate::dirs::HOME.starts_with(dir);
    let mut project = outer_project(&path);
    let mut around = None;
    while let Some(link) = project
        .ancestors()
        .take_while(below_home)
        .find(|dir| is_link(dir))
    {
        let Some(enclosing) = link
            .ancestors()
            .skip(1)
            .take_while(below_home)
            .map(|dir| project_by_name(&dir.join("mise.toml")))
            .find(|dir| is_project_dir(dir))
        else {
            break;
        };
        project = enclosing.clone();
        around = Some(enclosing);
    }
    around
}

/// Whether `dir` is a project: it holds config mise would load there, for any `MISE_ENV`, or it
/// was trusted itself. A directory that only holds other projects is neither.
fn is_project_dir(dir: &Path) -> bool {
    !crate::config::config_files_in_dir_for_any_env(dir).is_empty()
        || super::has_own_trust_record(dir)
}

pub fn config_root(path: &Path) -> PathBuf {
    let path = path
        .absolutize()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| path.to_path_buf());
    if let Some(cached) = CONFIG_ROOT_CACHE.lock().unwrap().get(&path).cloned() {
        return cached;
    }
    // Global config is trusted for what `path` resolves to, so where it was
    // discovered decides its root: a project's symlink to it must not make the
    // project's directory the root.
    let global = discovered_global_config(&path);
    // A folder fragment is its own root even in global config, so relative
    // paths and `{{ config_root }}` keep pointing inside the folder.
    let fragment = global.as_ref().unwrap_or(&path);
    if is_conf_d_folder_file(fragment) {
        let root = fragment.parent().unwrap().to_path_buf();
        CONFIG_ROOT_CACHE.lock().unwrap().insert(path, root.clone());
        return root;
    }
    if global.is_some() {
        let root = env::MISE_GLOBAL_CONFIG_ROOT.to_path_buf();
        CONFIG_ROOT_CACHE.lock().unwrap().insert(path, root.clone());
        return root;
    }
    let out = spelled_config_root(&path);
    CONFIG_ROOT_CACHE.lock().unwrap().insert(path, out.clone());
    out
}

/// The project directory a config at `path` would belong to by how `path` is spelled, as if it
/// were not global config: the directory that holds its `.config`, `.mise` or `mise` directory,
/// or for a `conf.d` entry, the one that holds that `conf.d`'s config directory.
pub fn spelled_project(path: &Path) -> PathBuf {
    let conf_d_owner = path
        .ancestors()
        .skip(1)
        .take(2)
        .find(|dir| dir.file_name().is_some_and(|name| name == "conf.d"))
        .and_then(Path::parent);
    let root = match conf_d_owner {
        Some(owner) => spelled_config_root(&owner.join("config.toml")),
        None => spelled_config_root(path),
    };
    if root.ends_with(".config/mise")
        && let Some(outer) = root.parent().and_then(Path::parent)
    {
        return outer.to_path_buf();
    }
    root
}

/// The root of the config at the absolute `path` from its name and the directories it is in,
/// whatever file is there: [`config_root`] without its global config lookup.
fn spelled_config_root(path: &Path) -> PathBuf {
    let path = path.to_path_buf();
    let parts = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    let filename = parts.last().map(|p| p.as_str()).unwrap_or_default();
    let parent = parts
        .iter()
        .nth_back(1)
        .map(|p| p.as_str())
        .unwrap_or_default();
    let grandparent = parts
        .iter()
        .nth_back(2)
        .map(|p| p.as_str())
        .unwrap_or_default();
    let great_grandparent = parts
        .iter()
        .nth_back(3)
        .map(|p| p.as_str())
        .unwrap_or_default();
    // The filesystem root has no parent, so every step saturates there instead
    // of unwrapping: `config_root` is also handed a root it computed earlier
    // (`/` for `/mise.toml`) and a config nested under a directory named `mise`
    // directly below `/` climbs past it.
    let up = |p: PathBuf| p.parent().map(Path::to_path_buf).unwrap_or(p);
    let parent_path = || up(path.clone());
    let grandparent_path = || up(parent_path());
    let great_grandparent_path = || up(grandparent_path());
    let great_great_grandparent_path = || up(great_grandparent_path());
    let is_mise_dir = |d: &str| d == "mise" || d == ".mise";
    let is_config_filename = |f: &str| {
        f == "config.toml" || f == "config.local.toml" || regex!(r"config\..+\.toml").is_match(f)
    };
    // A file task grouped in a subdirectory (`mise-tasks/sub/nested`) belongs
    // to the same project as one directly in the task directory. Files that
    // are project configs rather than tasks (`mise.toml`, `.tool-versions`,
    // idiomatic version files) keep their own directory as the root, so a
    // project that merely lives below a directory called `tasks` is not folded
    // into the outer one. A `config.toml` here is a task include, not a
    // project config: the project-config spelling is handled above.
    let is_project_config = names_project_config(filename);
    let nested_task_root = || {
        if is_project_config {
            return None;
        }
        // Skip the file's own directory: the direct-child cases are below.
        let dirs = path.ancestors().skip(2).collect::<Vec<_>>();
        dirs.iter().find_map(|dir| {
            let name = dir.file_name()?.to_string_lossy();
            let above = dir.parent()?;
            let above_name = above.file_name().map(|n| n.to_string_lossy());
            if name == "mise-tasks" || name == ".mise-tasks" {
                dir.parent().map(Path::to_path_buf)
            } else if name == "tasks" && above_name.as_deref().is_some_and(is_mise_dir) {
                let base = above.parent()?;
                if base.file_name().is_some_and(|n| n == ".config") {
                    base.parent().map(Path::to_path_buf)
                } else {
                    Some(base.to_path_buf())
                }
            } else {
                None
            }
        })
    };
    // The directory above owns only what it reads from here, or what is not a config at all
    // (a task or a script). Any other config is loaded by a mise started in its own directory,
    // so trust for the directory above must not cover it.
    let is_task_dir = parent == "mise-tasks"
        || parent == ".mise-tasks"
        || (parent == "tasks" && is_mise_dir(grandparent));
    let is_mise_toml =
        filename == "mise.toml" || (filename.starts_with("mise.") && filename.ends_with(".toml"));
    let is_visible_toml = !filename.starts_with('.') && filename.ends_with(".toml");
    // A name chosen with `override_config_filenames` is read from here whatever it looks like
    let is_selected = env::MISE_OVERRIDE_CONFIG_FILENAMES.contains(filename);
    let own_dir_config = if is_task_dir {
        is_selected || is_mise_toml || (is_project_config && !is_visible_toml)
    } else if parent == "conf.d" && is_mise_dir(grandparent) {
        is_selected || (is_project_config && !is_visible_toml)
    } else if parent == ".config" {
        is_selected || (is_project_config && !(is_visible_toml && filename.starts_with("mise")))
    } else {
        // `.config/.mise` is not one of the config directories of the project above `.config`
        parent == ".mise" && grandparent == ".config"
    };
    if own_dir_config {
        parent_path()
    } else if parent == "mise-tasks" || parent == ".mise-tasks" {
        grandparent_path()
    } else if (parent == "tasks" || parent == "conf.d") && is_mise_dir(grandparent) {
        if great_grandparent == ".config" {
            great_great_grandparent_path()
        } else {
            great_grandparent_path()
        }
    } else if is_mise_dir(parent) && is_config_filename(filename) {
        if grandparent == ".config" {
            great_grandparent_path()
        } else {
            grandparent_path()
        }
    } else if parent == ".config" {
        grandparent_path()
    } else if let Some(root) = nested_task_root() {
        root
    } else {
        parent_path()
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    /// A template variable that is sometimes relative is a trap, so the path is
    /// absolutized even though it is not resolved.
    #[test]
    fn configs_the_directory_above_never_reads_keep_their_own_root() {
        for dir in [
            "mise-tasks",
            ".mise-tasks",
            "mise/tasks",
            ".mise/tasks",
            ".config/mise/tasks",
        ] {
            for name in [
                "mise.toml",
                "mise.local.toml",
                ".mise.toml",
                ".tool-versions",
                ".nvmrc",
            ] {
                let path = Path::new("/p").join(dir).join(name);
                assert_eq!(
                    spelled_config_root(&path),
                    path.parent().unwrap(),
                    "{path:?}"
                );
            }
            for name in ["build", "build.sh", "ci.toml"] {
                let path = Path::new("/p").join(dir).join(name);
                assert_eq!(spelled_config_root(&path), Path::new("/p"), "{path:?}");
            }
        }
        for path in [
            "/p/mise/conf.d/.mise.toml",
            "/p/.mise/conf.d/.tool-versions",
            "/p/.config/.mise.toml",
            "/p/.config/.nvmrc",
            "/p/.config/.mise/config.toml",
        ] {
            let path = Path::new(path);
            assert_eq!(
                spelled_config_root(path),
                path.parent().unwrap(),
                "{path:?}"
            );
        }
        for path in [
            "/p/mise/conf.d/mise.toml",
            "/p/.config/mise.toml",
            "/p/.config/mise.local.toml",
            "/p/.config/mise/config.toml",
            "/p/.config/mise/conf.d/ci.toml",
        ] {
            assert_eq!(
                spelled_config_root(Path::new(path)),
                Path::new("/p"),
                "{path}"
            );
        }
    }

    #[test]
    fn config_source_is_absolute() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            config_source(Path::new("mise.toml")),
            cwd.join("mise.toml").to_string_lossy()
        );
    }

    /// Not desymlinked, on purpose: `{{ config_source | canonicalize }}` asks
    /// for where the real file lives and plain `config_source` asks for the path
    /// it was reached by. Resolving here would take the second away.
    #[test]
    fn config_source_keeps_the_path_it_was_reached_by() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("shared").join("mise.team.toml");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        let conf_d = temp.path().join("conf.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        let link = conf_d.join("mise.team.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert_eq!(config_source(&link), link.to_string_lossy());
        assert_ne!(config_source(&link), real.to_string_lossy());
        // ...and the resolution the reporter wants is still one filter away.
        assert_eq!(
            std::fs::canonicalize(&link).unwrap(),
            std::fs::canonicalize(&real).unwrap()
        );
    }

    /// A conf.d folder and `.config/mise` are roots of their own, held by the project around them.
    #[test]
    fn a_nested_config_root_belongs_to_the_project_around_it() {
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("proj");
        for nested in [
            ".mise/conf.d/x/mise.local.toml",
            "mise/conf.d/x/mise.toml",
            ".config/mise/mise.local.toml",
            ".config/mise/mise.toml",
            ".config/mise/conf.d/x/mise.toml",
        ] {
            assert_eq!(
                nested_root_project(&p.join(nested)),
                Some(p.clone()),
                "{nested}"
            );
        }
        for own in [
            "mise.toml",
            ".mise/config.toml",
            ".config/mise.toml",
            "mise.local.toml",
        ] {
            assert_eq!(nested_root_project(&p.join(own)), None, "{own}");
        }
    }

    /// Any link between a project and its config makes the config the project's, whatever the
    /// link leads to.
    #[test]
    fn a_link_inside_a_project_ties_the_config_to_the_project() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let other = root.join("other");
        std::fs::create_dir_all(other.join("x")).unwrap();
        std::fs::write(other.join("mise.toml"), "").unwrap();
        std::fs::write(other.join("x/mise.toml"), "").unwrap();

        let plain = root.join("plain");
        std::fs::create_dir_all(plain.join(".mise/conf.d/x")).unwrap();
        std::fs::write(plain.join("mise.toml"), "").unwrap();
        std::fs::write(plain.join(".mise/conf.d/x/mise.toml"), "").unwrap();
        assert_eq!(linked_project(&plain.join("mise.toml")), None);
        assert_eq!(
            linked_project(&plain.join(".mise/conf.d/x/mise.toml")),
            None
        );
        // `..` with no link before it names what the system opens
        std::fs::create_dir_all(plain.join("sub")).unwrap();
        assert_eq!(linked_project(&plain.join("sub/../mise.toml")), None);
        // `..` after a link opens `other/mise.toml`: the project above the link is asked
        symlink(other.join("x"), plain.join("linked")).unwrap();
        assert_eq!(
            linked_project(&plain.join("linked/../mise.toml")),
            Some(plain.clone())
        );
        assert_eq!(
            link_left_through_parent_dir(&plain.join("linked/../mise.toml")),
            Some((plain.join("linked"), plain.clone()))
        );

        // a conf.d folder that is a link out of the project
        let folder = root.join("folder");
        std::fs::create_dir_all(folder.join(".mise/conf.d")).unwrap();
        symlink(other.join("x"), folder.join(".mise/conf.d/x")).unwrap();
        assert_eq!(
            linked_project(&folder.join(".mise/conf.d/x/mise.toml")),
            Some(folder.clone())
        );

        // conf.d itself is the link
        let conf_d = root.join("conf-d");
        std::fs::create_dir_all(conf_d.join(".mise")).unwrap();
        symlink(&other, conf_d.join(".mise/conf.d")).unwrap();
        assert_eq!(
            linked_project(&conf_d.join(".mise/conf.d/x/mise.toml")),
            Some(conf_d.clone())
        );

        // the config file is the link
        let file = root.join("file");
        std::fs::create_dir_all(&file).unwrap();
        symlink(other.join("mise.toml"), file.join("mise.toml")).unwrap();
        assert_eq!(linked_project(&file.join("mise.toml")), Some(file.clone()));

        // a project named `mise`, whose config root is its parent: a link to a sibling stays
        // inside that parent and still counts
        let w = root.join("w");
        std::fs::create_dir_all(w.join("mise")).unwrap();
        symlink(other.join("mise.toml"), w.join("mise/config.toml")).unwrap();
        assert_eq!(linked_project(&w.join("mise/config.toml")), Some(w.clone()));

        // `.config/mise/mise.toml` has `.config/mise` as its root, but a link at `.config` or
        // `.config/mise` still lies inside the project that holds `.config`
        for link in [".config", ".config/mise"] {
            let project = root.join(format!("dot-{}", link.replace('/', "-")));
            let link = project.join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&other, &link).unwrap();
            assert_eq!(
                linked_project(&project.join(".config/mise/mise.toml")),
                Some(project.clone()),
                "{}",
                link.display()
            );
        }
        let plain_config = root.join("plain-config");
        std::fs::create_dir_all(plain_config.join(".config/mise")).unwrap();
        assert_eq!(
            linked_project(&plain_config.join(".config/mise/mise.toml")),
            None
        );
    }

    /// A script has no config root of its own: it belongs to a directory above it, as written,
    /// with project config in it when a link on the way leads out of that directory.
    #[test]
    fn a_script_linked_out_of_a_project_belongs_to_the_project() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("dir")).unwrap();
        std::fs::write(outside.join("dir/run.sh"), "").unwrap();
        // a directory with config of its own is not the project when the project links to it
        std::fs::write(outside.join("dir/.test.mise.toml"), "").unwrap();

        let project = root.join("project");
        std::fs::create_dir_all(project.join("scripts/inside")).unwrap();
        std::fs::write(project.join(".test.mise.toml"), "").unwrap();
        std::fs::write(project.join("scripts/plain.sh"), "").unwrap();
        std::fs::write(project.join("scripts/inside/run.sh"), "").unwrap();
        symlink(outside.join("dir"), project.join("scripts/linked")).unwrap();
        symlink(outside.join("dir/run.sh"), project.join("scripts/file.sh")).unwrap();
        symlink(project.join("scripts/inside"), project.join("scripts/near")).unwrap();
        symlink(
            project.join("scripts/plain.sh"),
            project.join("scripts/alias.sh"),
        )
        .unwrap();

        assert_eq!(linked_project(&project.join("scripts/plain.sh")), None);
        assert_eq!(
            linked_project(&project.join("scripts/linked/run.sh")),
            Some(project.clone())
        );
        assert_eq!(
            linked_project(&project.join("scripts/file.sh")),
            Some(project.clone())
        );
        // a link that stays inside the project leaves the script where it was
        assert_eq!(linked_project(&project.join("scripts/near/run.sh")), None);
        assert_eq!(linked_project(&project.join("scripts/alias.sh")), None);
        // config is still judged by its own root
        assert_eq!(
            linked_project(&project.join("scripts/linked/mise.toml")),
            None
        );

        // a project the link leads into does not take the script from the project with the link
        std::fs::create_dir_all(outside.join("other/tasks")).unwrap();
        std::fs::write(outside.join("other/.test.mise.toml"), "").unwrap();
        std::fs::write(outside.join("other/tasks/run.sh"), "").unwrap();
        symlink(&outside, project.join("vendor")).unwrap();
        assert_eq!(
            linked_project(&project.join("vendor/other/tasks/run.sh")),
            Some(project.clone())
        );
        assert_eq!(linked_project(&outside.join("other/tasks/run.sh")), None);
        // a link to the project from above it is not inside any project
        symlink(&project, root.join("alias")).unwrap();
        assert_eq!(linked_project(&root.join("alias/scripts/plain.sh")), None);

        // a caller that knows it holds a script judges a dot-named one as a script, which its
        // name alone does not tell: below a link out of the project, or a link to a file in it
        std::fs::write(outside.join("dir/.hidden.sh"), "").unwrap();
        symlink(project.join("scripts/plain.sh"), project.join(".deploy")).unwrap();
        assert_eq!(
            linked_project_of_script(&project.join("scripts/linked/.hidden.sh")),
            Some(project.clone())
        );
        assert_eq!(linked_project_of_script(&project.join(".deploy")), None);
        assert_eq!(
            linked_project_of_script(&project.join("scripts/linked/run.sh")),
            Some(project.clone())
        );

        // a `..` after a link leaves where the link leads, not the directory holding it
        assert_eq!(
            linked_project(&project.join("scripts/linked/../dir/run.sh")),
            Some(project.clone())
        );
        assert_eq!(
            linked_project_of_script(&project.join("scripts/near/../plain.sh")),
            Some(project.clone())
        );
        assert_eq!(
            linked_project(&project.join("scripts/inside/../plain.sh")),
            None
        );

        // a file below a task directory is a script whatever its name
        std::fs::create_dir_all(project.join("mise-tasks")).unwrap();
        symlink(
            project.join("scripts/plain.sh"),
            project.join("mise-tasks/.deploy"),
        )
        .unwrap();
        symlink(outside.join("dir"), project.join("mise-tasks/linked")).unwrap();
        assert_eq!(linked_project(&project.join("mise-tasks/.deploy")), None);
        assert_eq!(
            linked_project(&project.join("mise-tasks/linked/.hidden.sh")),
            Some(project.clone())
        );

        // a task directory counts only below the project that holds it: a project kept in a
        // directory named like one is not that directory's files
        assert!(is_in_default_task_dir(&project.join("mise-tasks/.deploy")));
        let nested = root.join("mise-tasks/proj");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(".test.mise.toml"), "").unwrap();
        assert!(!is_in_default_task_dir(&nested.join(".hidden")));
        assert!(is_in_default_task_dir(&nested.join("mise-tasks/.hidden")));
    }

    #[test]
    fn a_lockfile_reached_through_a_link_in_a_project_belongs_to_it() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let other = root.join("other");
        std::fs::create_dir_all(other.join("mise")).unwrap();

        let plain = root.join("plain");
        std::fs::create_dir_all(plain.join(".config/mise")).unwrap();
        assert_eq!(linked_lockfile_project(&plain.join("mise.lock")), None);
        assert_eq!(
            linked_lockfile_project(&plain.join(".config/mise/mise.lock")),
            None
        );

        // `.config` is the link
        let dot_config = root.join("dot-config");
        std::fs::create_dir_all(&dot_config).unwrap();
        symlink(&other, dot_config.join(".config")).unwrap();
        assert_eq!(
            linked_lockfile_project(&dot_config.join(".config/mise.lock")),
            Some(dot_config.clone())
        );
        assert_eq!(
            linked_lockfile_project(&dot_config.join(".config/mise/mise.lock")),
            Some(dot_config.clone())
        );

        // `.mise` is the link
        let dot_mise = root.join("dot-mise");
        std::fs::create_dir_all(&dot_mise).unwrap();
        symlink(other.join("mise"), dot_mise.join(".mise")).unwrap();
        assert_eq!(
            linked_lockfile_project(&dot_mise.join(".mise/mise.lock")),
            Some(dot_mise.clone())
        );

        // `.mise` is the link, and the config inside what it leads to is a link too: the
        // boundary stays the project that holds `.mise`, not `.mise` itself
        let nested = root.join("nested");
        let shared = root.join("shared");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(other.join("real.toml"), "").unwrap();
        symlink(other.join("real.toml"), shared.join("mise.toml")).unwrap();
        symlink(other.join("real.toml"), shared.join("config.toml")).unwrap();
        symlink(&shared, nested.join(".mise")).unwrap();
        assert_eq!(
            linked_lockfile_project(&nested.join(".mise/mise.lock")),
            Some(nested.clone())
        );
    }

    /// A config whose root is a link out of the project, or a plain directory anywhere below one,
    /// belongs to the project that holds the link. A link no project holds leaves the config
    /// where it is.
    #[test]
    fn a_root_at_or_below_a_link_out_of_the_project_belongs_to_the_project_around_it() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("inner/deeper")).unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        // the name the unit tests load as `mise.toml`
        std::fs::write(project.join(".test.mise.toml"), "").unwrap();
        symlink(&outside, project.join("sub")).unwrap();

        for config in [
            "sub/mise.toml",
            "sub/inner/mise.toml",
            "sub/inner/deeper/mise.toml",
        ] {
            assert_eq!(
                project_around_linked_root(&project.join(config)),
                Some(project.clone()),
                "{config}"
            );
        }
        // a plain directory of the project with no link above it
        std::fs::create_dir_all(project.join("plain")).unwrap();
        assert_eq!(
            project_around_linked_root(&project.join("plain/mise.toml")),
            None
        );
        // a link that no project holds is where the user put the project
        let loose = root.join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        symlink(&outside, loose.join("sub")).unwrap();
        assert_eq!(
            project_around_linked_root(&loose.join("sub/inner/mise.toml")),
            None
        );
    }

    #[test]
    fn a_symlink_is_a_link_and_a_directory_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&dir, temp.path().join("link")).unwrap();
        assert!(is_link(&temp.path().join("link")));
        assert!(!is_link(&dir));
        assert!(!is_link(&temp.path().join("missing")));
    }

    /// A file task grouped in a subdirectory shares its project's root.
    #[test]
    fn nested_file_tasks_share_the_project_root() {
        for p in [
            "/foo/bar/mise-tasks/sub/nested",
            "/foo/bar/mise-tasks/a/b/nested",
            "/foo/bar/.mise-tasks/sub/nested",
            "/foo/bar/.mise/tasks/sub/nested",
            "/foo/bar/mise/tasks/sub/nested",
            "/foo/bar/.config/mise/tasks/sub/nested",
        ] {
            assert_eq!(config_root(Path::new(p)), Path::new("/foo/bar"), "{p}");
        }
        // Project configs below a directory named `tasks` are their own root,
        // while a `config.toml` task include is not.
        assert_eq!(
            config_root(Path::new("/foo/mise/tasks/proj/.tool-versions")),
            Path::new("/foo/mise/tasks/proj")
        );
        assert_eq!(
            config_root(Path::new("/foo/bar/mise-tasks/sub/config.toml")),
            Path::new("/foo/bar")
        );
        assert_eq!(
            config_root(Path::new("/foo/mise/tasks/proj/mise.toml")),
            Path::new("/foo/mise/tasks/proj")
        );
    }

    #[test]
    fn test_config_root() {
        for p in &[
            "/foo/bar/.config/mise/conf.d/config.toml",
            "/foo/bar/.config/mise/conf.d/foo.toml",
            "/foo/bar/.config/mise/config.local.toml",
            "/foo/bar/.config/mise/config.toml",
            "/foo/bar/.config/mise.local.toml",
            "/foo/bar/.config/mise.toml",
            "/foo/bar/.mise.env.toml",
            "/foo/bar/.mise.local.toml",
            "/foo/bar/.mise.toml",
            "/foo/bar/.mise/conf.d/config.toml",
            "/foo/bar/.mise/conf.d/foo.toml",
            "/foo/bar/.mise/config.local.toml",
            "/foo/bar/.mise/config.toml",
            "/foo/bar/.mise/tasks/build.toml",
            "/foo/bar/.tool-versions",
            "/foo/bar/mise.env.toml",
            "/foo/bar/mise.local.toml",
            "/foo/bar/mise.toml",
            "/foo/bar/mise/config.local.toml",
            "/foo/bar/mise/config.toml",
            "/foo/bar/mise/conf.d/config.toml",
            "/foo/bar/mise/conf.d/foo.toml",
            "/foo/bar/mise/tasks/build.toml",
            "/foo/bar/.config/mise/config.env.toml",
            "/foo/bar/.config/mise.env.toml",
            "/foo/bar/.config/mise/tasks/build.toml",
            "/foo/bar/.mise/config.env.toml",
            "/foo/bar/.mise.env.toml",
            "/foo/bar/.mise-tasks/build.toml",
            "/foo/bar/mise-tasks/build.toml",
        ] {
            println!("{p}");
            assert_eq!(config_root(Path::new(p)), PathBuf::from("/foo/bar"));
        }
    }

    #[test]
    fn test_config_root_at_filesystem_root() {
        for p in ["/mise.toml", "/.mise.toml", "/mise/config.toml", "/"] {
            assert_eq!(config_root(Path::new(p)), PathBuf::from("/"), "{p}");
        }
    }

    #[test]
    fn test_config_root_conf_d_folder() {
        for (p, root) in [
            (
                "/foo/bar/.mise/conf.d/git/mise.toml",
                "/foo/bar/.mise/conf.d/git",
            ),
            (
                "/foo/bar/mise/conf.d/git/mise.linux.toml",
                "/foo/bar/mise/conf.d/git",
            ),
            (
                "/foo/bar/.config/mise/conf.d/git/mise.local.toml",
                "/foo/bar/.config/mise/conf.d/git",
            ),
            // only mise.*.toml inside a visible folder is a folder fragment
            (
                "/foo/bar/.mise/conf.d/.git/mise.toml",
                "/foo/bar/.mise/conf.d/.git",
            ),
        ] {
            assert_eq!(config_root(Path::new(p)), PathBuf::from(root), "{p}");
        }
        assert!(crate::config::is_conf_d_folder_file(Path::new(
            "/foo/bar/.mise/conf.d/git/mise.linux.toml"
        )));
        assert!(!crate::config::is_conf_d_folder_file(Path::new(
            "/foo/bar/.mise/conf.d/.git/mise.toml"
        )));
        assert!(!crate::config::is_conf_d_folder_file(Path::new(
            "/foo/bar/.mise/conf.d/git/config.toml"
        )));
        // a project that happens to live under some other conf.d
        assert!(!crate::config::is_conf_d_folder_file(Path::new(
            "/etc/nginx/conf.d/site/mise.toml"
        )));
    }

    /// Global config is trusted through any path that resolves to it, so a
    /// project's link to it must not move its root into the project.
    #[test]
    fn test_config_root_conf_d_folder_link_to_global_config() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("mise").join("conf.d").join("git");
        std::fs::create_dir_all(&folder).unwrap();
        let link = folder.join("mise.toml");
        std::os::unix::fs::symlink(crate::config::global_config_path(), &link).unwrap();

        assert!(is_conf_d_folder_file(&link));
        assert_eq!(config_root(&link), *env::MISE_GLOBAL_CONFIG_ROOT);
    }

    /// A fragment belongs to the project that holds its `conf.d`, also when the `mise.toml`
    /// beside that `conf.d` is a link to global config.
    #[test]
    fn a_fragment_belongs_to_its_project_beside_a_link_to_global_config() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("proj");
        let conf_d = project.join(".mise").join("conf.d");
        std::fs::create_dir_all(conf_d.join("x")).unwrap();
        std::os::unix::fs::symlink(
            crate::config::global_config_path(),
            conf_d.join("mise.toml"),
        )
        .unwrap();
        let fragment = conf_d.join("x").join("mise.toml");
        std::fs::write(&fragment, "").unwrap();
        assert!(is_global_config(&conf_d.join("mise.toml")));

        assert_eq!(nested_root_project(&fragment), Some(project.clone()));
        std::fs::remove_file(&fragment).unwrap();
        std::fs::remove_dir(conf_d.join("x")).unwrap();
        std::os::unix::fs::symlink(temp.path(), conf_d.join("x")).unwrap();
        assert_eq!(linked_project(&fragment), Some(project));
    }

    #[test]
    fn test_config_root_mise_dir() {
        for p in &[
            "/foo/mise/.config/mise/conf.d/config.toml",
            "/foo/mise/.config/mise/conf.d/foo.toml",
            "/foo/mise/.config/mise/config.local.toml",
            "/foo/mise/.config/mise/config.toml",
            "/foo/mise/.config/mise.local.toml",
            "/foo/mise/.config/mise.toml",
            "/foo/mise/.mise.env.toml",
            "/foo/mise/.mise.local.toml",
            "/foo/mise/.mise.toml",
            "/foo/mise/.mise/conf.d/config.toml",
            "/foo/mise/.mise/conf.d/foo.toml",
            "/foo/mise/.mise/config.local.toml",
            "/foo/mise/.mise/config.toml",
            "/foo/mise/.mise/tasks/build.toml",
            "/foo/mise/.tool-versions",
            "/foo/mise/mise.env.toml",
            "/foo/mise/mise.local.toml",
            "/foo/mise/mise.toml",
            "/foo/mise/mise/config.local.toml",
            "/foo/mise/mise/config.toml",
            "/foo/mise/mise/conf.d/config.toml",
            "/foo/mise/mise/conf.d/foo.toml",
            "/foo/mise/mise/tasks/build.toml",
            "/foo/mise/.config/mise/config.env.toml",
            "/foo/mise/.config/mise.env.toml",
            "/foo/mise/.config/mise/tasks/build.toml",
            "/foo/mise/.mise/config.env.toml",
            "/foo/mise/.mise.env.toml",
            "/foo/mise/.mise-tasks/build.toml",
            "/foo/mise/mise-tasks/build.toml",
        ] {
            println!("{p}");
            assert_eq!(config_root(Path::new(p)), PathBuf::from("/foo/mise"));
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// `canonicalize` follows a junction, so a junction in a project counts as a link the way a
    /// symlink does, whether or not `Path::is_symlink` reports it, which varies between Rust
    /// releases.
    #[test]
    fn a_junction_is_a_link_and_a_directory_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("dir");
        let junction = temp.path().join("junction");
        std::fs::create_dir_all(&dir).unwrap();
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junction)
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert!(is_link(&junction));
        assert!(!is_link(&dir));

        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(project.join(".config"))
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert_eq!(
            linked_project(&project.join(".config/mise.toml")),
            Some(project.absolutize().unwrap().to_path_buf())
        );
    }
}

/// Trust records hold paths in the form `canonicalize` gives them, which on Windows starts with
/// `\\?\`. `mise untrust` compares a record of a nested root with the roots worked out from it,
/// so those keep that form. Not unix-only, so `windows-unit` checks the prefix.
#[cfg(test)]
mod canonical_form_tests {
    use super::*;

    #[test]
    fn the_roots_of_a_canonical_path_keep_its_form() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap().join("proj");
        let nested_roots = [
            project.join(".config").join("mise"),
            project.join(".mise").join("conf.d").join("x"),
        ];
        for root in nested_roots {
            std::fs::create_dir_all(&root).unwrap();
            let probe = root.join("mise.toml");
            assert_eq!(config_root(&probe), root);
            assert_eq!(nested_root_project(&probe).as_ref(), Some(&project));
            assert_eq!(linked_project(&probe), None);
        }
    }
}

#[cfg(test)]
mod spelled_project_tests {
    use super::*;

    #[test]
    fn mise_dir_layouts_belong_to_the_parent() {
        for (config, project) in [
            ("/w/p/mise/config.toml", "/w/p"),
            ("/w/p/.mise/config.toml", "/w/p"),
            ("/w/p/mise/conf.d/a.toml", "/w/p"),
            ("/w/p/.config/mise/conf.d/a.toml", "/w/p"),
            ("/w/p/.config/mise/config.toml", "/w/p"),
            ("/w/tools/mise/mise.toml", "/w/tools/mise"),
        ] {
            assert_eq!(
                spelled_project(Path::new(config)),
                Path::new(project),
                "{config}"
            );
        }
    }
}
