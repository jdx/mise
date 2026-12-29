//! Project daemons: custom pitchfork definitions and embedded database presets.
pub mod container;
pub mod host;
#[macro_use]
mod macros;
#[cfg(test)]
mod declaration_tests;
#[cfg(test)]
mod test_host;

pub mod ports;
pub mod presets;
pub mod providers;
pub mod providers_nats;
pub mod prune;
pub mod runtime;
mod templates;
pub mod urls;

use host::ConfigMap;
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use mise_settings::Settings;
use path_absolutize::Absolutize;
use ports::{PortClaim, PortRequest};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Gate shared by `[daemons]` loading and by tasks that require daemons, so
/// both report the same requirement.
pub const EXPERIMENTAL: &str = "[daemons] requires experimental = true";

/// Set on a daemon that runs a task, so the `mise run` it starts does not start
/// daemons of its own and recurse.
pub const DAEMON_TASK_MARKER: &str = "MISE_DAEMON_TASK";

pub use mise_config::daemons::{DaemonSettings, Declaration, GroupDeclaration, GroupTable};

#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub source: PathBuf,
    pub root: PathBuf,
    /// Declared members, which may reference other groups in the same project.
    pub members: Vec<String>,
    /// Members expanded to daemon names declared in the same project root.
    pub daemons: Vec<String>,
}

/// What a bare name resolves to for a project; see [`DaemonSet::resolve_bare`].
pub enum BareName<'a> {
    /// A daemon this project or an ancestor declares. The caller qualifies it
    /// itself; what matters here is that the word is claimed, so no group of
    /// the same name elsewhere answers for it.
    Daemon,
    /// A group declared by this project or an ancestor, expanded per project.
    Group,
    /// A daemon reached with `project`, and the qualified ID it answers to.
    Import(&'a str),
    /// A `project` reference that could not be read, and why. Naming one is an
    /// error; a name some nearer declaration claims never reaches this.
    Unresolved(&'a str),
}

#[derive(Debug, Clone)]
pub struct Daemon {
    /// Name inside its own project; the key in the owning project's pitchfork config.
    pub name: String,
    pub source: PathBuf,
    pub root: PathBuf,
    pub table: toml::Table,
    pub preset: Option<String>,
    /// Resolved persistent storage for presets, independent of runtime state.
    pub data_dir: Option<PathBuf>,
    /// Task this daemon runs, when declared with `task = "..."`. Retained so
    /// the reference can be checked against the loaded task list, which is not
    /// available while configuration is still being parsed.
    pub task: Option<String>,
    pub tool: Option<(String, String)>,
    pub provider: Option<providers::Binding>,
    pub exports: IndexMap<String, String>,
    /// True when this daemon was declared by another project and pulled in with
    /// `project =`. Its tools and exported environment belong to that project.
    pub imported: bool,
    /// The resolved allocation for a `port = "auto"` daemon, persisted so it
    /// survives a later change to the slot derivation.
    pub port: Option<PortClaim>,
    /// A preset's named ports as resolved, by port name. Only those declared
    /// with `ports.<name> = { auto = true }` are marked auto; the rest are the
    /// numbers they ended up as, recorded for collision reporting.
    pub named_ports: IndexMap<String, PortClaim>,
    /// The hostname pitchfork's proxy routes to this daemon, unless it set
    /// `proxy = false`. Unlike the port it does not move between checkouts.
    pub host: Option<String>,
}

/// What a daemon run by another project root adds to the declaring project's
/// environment.
///
/// A `project =` reference adds `<NAME>_PORT` and `<NAME>_URL`, named after the
/// reference rather than the daemon it points at. The referenced daemon's own
/// exports stay in its project, because they would replace this project's
/// variables of the same name (a referenced database's `DATABASE_URL`, say).
/// A `main_checkout` daemon is this project's own declaration, so it adds
/// everything it would export if it ran here.
#[derive(Debug, Clone)]
pub struct Reference {
    /// The config file that declares the reference.
    pub source: PathBuf,
    /// Key of the imported daemon in `DaemonSet::daemons`.
    pub key: String,
    /// Every config file of the referenced project's hierarchy. The exported
    /// URL depends on inherited `[daemons_settings]`, so any of them can change it.
    pub inputs: Vec<PathBuf>,
    pub exports: IndexMap<String, String>,
    /// True for a `main_checkout = true` daemon declared in a linked worktree.
    pub main_checkout: bool,
}

#[derive(Debug, Default, Clone)]
pub struct DaemonSet {
    /// Keyed by local name for own daemons and by qualified ID for imported ones.
    pub daemons: IndexMap<String, Daemon>,
    /// Resolved pitchfork namespace for every project root in this set.
    pub namespaces: IndexMap<PathBuf, String>,
    /// For a project root whose namespace an ancestor's `[daemons_settings]`
    /// declares, that ancestor. pitchfork binds a namespace to one directory, so
    /// every root sharing it registers there. Roots absent from the map
    /// register their own directory.
    pub namespace_dirs: IndexMap<PathBuf, PathBuf>,
    /// (declaring root, local key) -> qualified ID for imported daemons, so a
    /// daemon renamed on the way in can still be selected by the name this
    /// project gave it.
    ///
    /// Keyed by root because the name is only meaningful in the project that
    /// chose it: another project may use the same word for a daemon of its own
    /// or for a group, and must not be answered with this project's import.
    pub aliases: IndexMap<(PathBuf, String), String>,
    /// Daemons that depend on an import which could not be resolved, mapping the
    /// daemon's key to the import's local key. Starting one would run it without
    /// something it declared it needs, so the command refuses instead.
    pub blocked: IndexMap<String, (String, String)>,
    /// Imports that could not be resolved, by local key.
    ///
    /// Daemons load on every command, so a sibling project that is missing or
    /// not trusted must not take `mise x`, `mise run` or the activation hook
    /// down with it. The failure is carried here and reported by `mise daemons`,
    /// which is the command that can act on it.
    pub import_errors: IndexMap<(PathBuf, String), String>,
    /// The `import_errors` of `main_checkout` daemons. Unlike a reference to
    /// another project, this project declares them.
    pub shared_errors: std::collections::BTreeSet<(PathBuf, String)>,
    /// Daemons a linked worktree nested in its main checkout would only inherit
    /// from that checkout, by declaring root and name. They are not loaded.
    pub skipped: std::collections::BTreeSet<(PathBuf, String)>,
    /// What each `project =` reference exports into the project that declares
    /// it, keyed by that project's root and the name it gave the reference.
    pub references: IndexMap<(PathBuf, String), Reference>,
    /// Group names are project scoped, so nested projects may each declare one
    /// with the same name. They stay in a root-aware list until `for_root`.
    pub groups: Vec<Group>,
    /// Hostname components per project root, including roots reached by import.
    pub labels: IndexMap<PathBuf, urls::RootLabels>,
}

impl Daemon {
    /// Whether this daemon asks to start with the shell. One that only comes
    /// along as a dependency of such a daemon does not.
    pub fn auto_starts(&self) -> bool {
        self.table
            .get("auto")
            .and_then(toml::Value::as_array)
            .is_some_and(|auto| auto.iter().any(|v| v.as_str() == Some("start")))
    }

    /// Stop advertising this daemon's hostname, because the proxy will not
    /// serve it to this daemon.
    ///
    /// Only what names the hostname goes. Deleting `<NAME>_URL` outright would
    /// take a preset's own connection string with it: a proxied `redis` preset
    /// publishes `REDIS_URL = redis://…`, which is not the derived URL and
    /// stays valid however the proxy routes.
    fn withdraw_host(&mut self) {
        let Some(host) = self.host.take() else {
            return;
        };
        self.exports.retain(|_, value| !value.contains(&host));
        urls::withdraw(&mut self.table);
    }
}

/// Validate a name that reaches pitchfork verbatim. Pitchfork rejects `--`
/// among other things, and these names land in filesystem paths under the
/// state directory.
fn validate_name(kind: &str, name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name.contains("..")
        || name.contains("--")
        || name.starts_with('-')
        || name.ends_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        bail!("invalid {kind} name {name:?}; use letters, numbers, '.', '_' or '-'");
    }
    Ok(())
}

/// A namespace reaches pitchfork verbatim and lands in filesystem paths under
/// the state directory, so it follows the same rules as a daemon name.
pub fn validate_namespace(namespace: &str) -> Result<()> {
    if validate_name("daemon", namespace).is_err() {
        bail!("invalid daemon namespace {namespace:?}; use letters, numbers, '.', '_' or '-'");
    }
    Ok(())
}

pub fn state_dir(root: &Path) -> PathBuf {
    mise_util::dirs::STATE
        .join("daemons")
        .join(mise_util::hash::hash_to_str(
            &root.canonicalize().unwrap_or_else(|_| root.to_path_buf()),
        ))
}

/// The lock serializing everything that touches one project's daemon state.
///
/// Deliberately a sibling of [`state_dir`] rather than a file inside it.
/// `mise daemons prune` deletes that directory, and a lock living inside the
/// directory being deleted cannot be held across the deletion: releasing it
/// first leaves a window for another process to write fresh state into the
/// doomed directory, and Windows refuses to delete a file whose handle is still
/// open. As a sibling it stays valid through the removal.
///
/// Takes the state directory, not the project root, because prune works on
/// state whose root no longer exists.
pub fn lock_file_for_state_dir(dir: &Path) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!("{name}.lock"))
}

/// Where mise versions before the lock moved out of the state directory
/// coordinate. Still taken alongside [`lock_file_for_state_dir`] so that a
/// daemon start from an older mise and a prune from this one continue to
/// exclude each other. Removable once no supported version locks this path.
pub fn legacy_lock_file_for_state_dir(dir: &Path) -> PathBuf {
    dir.join("project.lock")
}

/// Both locks guarding one project's daemon state, held together.
///
/// Acquired sibling first, then legacy, by everything that takes both, so they
/// cannot deadlock against each other. Released together, which is what lets
/// `mise daemons prune` delete state without any window for a `prepare()` to
/// write into it.
pub struct ProjectLock {
    _sibling: fslock::LockFile,
    _legacy: fslock::LockFile,
}

impl ProjectLock {
    /// Waits for both locks. Used by `prepare()`, which must not give up.
    pub(crate) fn acquire(root: &Path) -> Result<Self> {
        Self::acquire_for_state_dir(&state_dir(root))
    }

    /// Lock the same daemon state at cleanup even if the project path changed.
    pub fn acquire_for_state_dir(dir: &Path) -> Result<Self> {
        Ok(Self {
            _sibling: mise_util::lock_file::LockFile::at(&lock_file_for_state_dir(dir)).lock()?,
            _legacy: mise_util::lock_file::LockFile::at(&legacy_lock_file_for_state_dir(dir))
                .lock()?,
        })
    }

    /// Takes both locks or neither, without waiting. Used by prune, which skips
    /// state another process is using rather than blocking behind it.
    pub(crate) fn try_acquire(dir: &Path) -> Result<Option<Self>> {
        let Some(sibling) =
            mise_util::lock_file::LockFile::at(&lock_file_for_state_dir(dir)).try_lock()?
        else {
            return Ok(None);
        };
        let Some(legacy) =
            mise_util::lock_file::LockFile::at(&legacy_lock_file_for_state_dir(dir)).try_lock()?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            _sibling: sibling,
            _legacy: legacy,
        }))
    }
}

/// Which claimant of a contested hostname pitchfork still serves, by index,
/// or `None` when it serves none of them.
///
/// The claimants are not symmetric. A daemon this project only imported is
/// registered by the project that declares it, from that project's own
/// configuration, where nothing collides; mise rewrites that file whole and it
/// is not this project's to overrule. Mise withdraws every local claimant, so
/// exactly one imported claimant is left holding the hostname and pitchfork
/// serves it. Two or more imported claimants leave the proxy a contest it
/// refuses to settle, and none at all leave it nothing to route.
fn routed_claimant(imported: &[bool]) -> Option<usize> {
    let mut found = imported.iter().enumerate().filter(|(_, i)| **i);
    match (found.next(), found.next()) {
        (Some((only, _)), None) => Some(only),
        _ => None,
    }
}

/// `files` and the global files in `available`, highest precedence first. A file
/// in both keeps its place in `available`.
fn provider_files(files: &ConfigMap, available: &ConfigMap) -> ConfigMap {
    files
        .iter()
        .filter(|(path, _)| !available.contains_key(*path))
        .chain(
            available
                .iter()
                .filter(|(path, _)| files.contains_key(*path) || host::is_global_config(path)),
        )
        .map(|(path, cf)| (path.clone(), cf.clone()))
        .collect()
}

/// The templates the daemons of `files` can see. [`templates::Templates::expand`]
/// narrows them to each daemon's own project and parents, so all of `available`
/// goes in. A file outside `available`, such as a tracked config of another
/// project, brings the trusted config files of its own directory and parents.
fn templates_among(files: &ConfigMap, available: &ConfigMap) -> templates::Templates {
    let mut templates = templates::Templates::default();
    for cf in available.values().rev() {
        templates.add(cf.as_ref());
    }
    let mut seen: std::collections::HashSet<PathBuf> = available.keys().cloned().collect();
    for (path, cf) in files.iter().rev() {
        if seen.contains(path) {
            continue;
        }
        let extends = cf
            .daemon_declarations()
            .values()
            .any(|d| matches!(d, Declaration::Definition(table) if table.contains_key("extends")));
        if extends && !host::safe_mode() {
            let root = cf.project_root().unwrap_or_else(|| cf.config_root());
            let hierarchy = hierarchy_config_paths(&root).unwrap_or_else(|err| {
                debug!("daemon templates above {}: {err:#}", root.display());
                vec![]
            });
            // Lowest precedence first, so `files` keep their place among their neighbors.
            for other in hierarchy {
                if !seen.insert(other.clone()) {
                    continue;
                }
                if let Some(cf) = files.get(&other) {
                    templates.add(cf.as_ref());
                } else if other.extension().is_some_and(|ext| ext == "toml")
                    && host::is_path_trusted(&other)
                {
                    match host::parse_config_file(&other) {
                        Ok(cf) => templates.add(cf.as_ref()),
                        Err(err) => debug!("daemon templates in {}: {err:#}", other.display()),
                    }
                }
            }
        }
        if seen.insert(path.clone()) {
            templates.add(cf.as_ref());
        }
    }
    templates
}

pub fn load(files: &ConfigMap) -> Result<DaemonSet> {
    load_among(files, files)
}

/// [`load`] for `files` that are only part of a configuration, such as one tracked
/// config read on its own. Daemons come from `files` alone, but a shared server
/// is declared in global config, so the global files in `available` define the
/// providers they select too.
pub fn load_among(files: &ConfigMap, available: &ConfigMap) -> Result<DaemonSet> {
    load_from(files, available, None, &Default::default())
}

/// [`load_among`] without the declarations in `excluded`, by declaring root and
/// name. They are dropped before they are read, so an invalid one is not an error.
pub fn load_among_excluding(
    files: &ConfigMap,
    available: &ConfigMap,
    excluded: &std::collections::BTreeSet<(PathBuf, String)>,
) -> Result<DaemonSet> {
    load_from(files, available, None, excluded)
}

/// [`load`] for the whole configuration of `dir`. In a linked worktree nested
/// inside its main checkout, that checkout's configs are ancestors of `dir`, but
/// its daemons hold its data: only those declaring `main_checkout = true` are
/// shared, and the rest are left out.
pub fn load_for_dir(files: &ConfigMap, dir: &Path) -> Result<DaemonSet> {
    load_from(files, files, Some(dir), &Default::default())
}

/// The main checkout and linked worktree of `dir`, when the worktree is inside
/// the main checkout.
fn nested_worktree(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let checkout = mise_util::git::checkout_of(&dir);
    let canonical = |path: PathBuf| path.canonicalize().unwrap_or(path);
    let main = canonical(checkout.repository?);
    let worktree = canonical(checkout.worktree?);
    (worktree != main && worktree.starts_with(&main)).then_some((main, worktree))
}

fn load_from(
    files: &ConfigMap,
    available: &ConfigMap,
    dir: Option<&Path>,
    excluded: &std::collections::BTreeSet<(PathBuf, String)>,
) -> Result<DaemonSet> {
    let provider_files = provider_files(files, available);
    let templates = templates_among(files, available);
    let nested = dir.and_then(nested_worktree);
    // Names whose winning declaration `nested` does not inherit.
    let mut private = std::collections::BTreeSet::new();
    // Roots of the main checkout, which `nested` can only share daemons from.
    let mut inherited_roots = std::collections::BTreeSet::new();
    let mut declarations = IndexMap::new();
    let mut settings: IndexMap<PathBuf, DaemonSettings> = IndexMap::new();
    let mut group_declarations = IndexMap::new();
    // A nearer config replaces a same-name daemon outright, so the winning
    // declaration's root is not the only project that declared that name.
    let mut declared_in: IndexMap<String, Vec<PathBuf>> = IndexMap::new();
    for cf in files.values().rev() {
        let entries = cf.daemon_declarations();
        let file_settings = cf.daemon_settings();
        let groups = cf.daemon_group_declarations();
        // A file can carry only `[daemons_settings]`, which declares nothing.
        if entries.is_empty() && groups.is_empty() && file_settings.is_none() {
            continue;
        }
        if !Settings::get().experimental_enabled(&mise_config::experimental::DAEMONS) {
            if !entries.is_empty() || !groups.is_empty() {
                warn_once!("{EXPERIMENTAL}; ignoring daemon declarations");
            }
            continue;
        }
        if host::safe_mode() && !host::is_global_config(cf.get_path()) {
            continue;
        }
        let source = cf.get_path().to_path_buf();
        let project_root = cf.project_root();
        let root = project_root.clone().unwrap_or_else(|| cf.config_root());
        if let Some(file_settings) = file_settings {
            match &project_root {
                // Settings are inherited down a project tree, and a global
                // config's root is the home directory. Honouring one there would
                // hand every project on the machine the same namespace, which is
                // the one thing a namespace must never be. It would also be
                // invisible to another project importing from here, which reads
                // project configuration only.
                None => warn_once!(
                    "[daemons_settings] in {} is ignored; it belongs in a project configuration",
                    mise_util::file::display_path(cf.get_path())
                ),
                Some(project_root) => settings
                    .entry(project_root.clone())
                    .or_default()
                    .merge(file_settings),
            }
        }
        let inherited = !host::is_global_config(cf.get_path())
            && nested.as_ref().is_some_and(|(main, worktree)| {
                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                root.starts_with(main) && !root.starts_with(worktree)
            });
        if inherited {
            inherited_roots.insert(root.clone());
        }
        for (name, declaration) in entries {
            let roots = declared_in.entry(name.clone()).or_default();
            if !roots.contains(&root) {
                roots.push(root.clone());
            }
            // A `project` reference names another project, which is shared
            // wherever it is inherited.
            let leave_out = inherited
                && match &declaration {
                    // An invalid `main_checkout` is kept, to be rejected below
                    // only if no nearer declaration replaces it.
                    // The template it `extends` can set `main_checkout` too.
                    Declaration::Definition(table) => {
                        !table.contains_key("project")
                            && matches!(
                                templates.expand(&name, declaration.clone(), &root),
                                Ok(Declaration::Definition(expanded)) if matches!(
                                    expanded.get("main_checkout"),
                                    None | Some(toml::Value::Boolean(false))
                                )
                            )
                    }
                    Declaration::Preset(_) => true,
                };
            // Only the winning declaration decides, so a nearer config replaces
            // a farther one before anything is left out.
            if leave_out {
                private.insert(name.clone());
            } else {
                private.remove(&name);
            }
            declarations.insert(name, (declaration, source.clone(), root.clone()));
        }
        for (name, declaration) in groups {
            // Keyed by root so a child project's group never displaces a parent's.
            group_declarations.insert(
                (root.clone(), name),
                (declaration, source.clone(), root.clone()),
            );
        }
    }
    // Every inherited root declaring a left-out name, not only the winning one.
    let skipped = private
        .iter()
        .flat_map(|name| {
            declared_in
                .get(name)
                .into_iter()
                .flatten()
                .filter(|root| inherited_roots.contains(*root))
                .map(|root| (root.clone(), name.clone()))
        })
        .collect::<std::collections::BTreeSet<_>>();
    private.extend(
        declarations
            .iter()
            .filter(|(name, (_, _, root))| excluded.contains(&(root.clone(), (*name).clone())))
            .map(|(name, _)| name.clone()),
    );
    declarations.retain(|name, _| !private.contains(name));
    let provider_names = declarations
        .values()
        .filter_map(|(decl, _, _)| match decl {
            Declaration::Definition(table) => table
                .get("provider")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            Declaration::Preset(_) => None,
        })
        .collect();
    let providers = providers::load_selected(&provider_files, Some(&provider_names))?;
    let mut set = DaemonSet::default();
    // IDs of the `main_checkout` daemons the main checkout runs for this one.
    let mut shared = std::collections::BTreeSet::new();
    // Local name -> qualified ID, so `depends` can name an imported daemon short.
    // Keyed by the importing root: a name means an import only in the project
    // that declared it, and a daemon elsewhere may use the same word.
    let mut imported_ids: IndexMap<(PathBuf, String), String> = IndexMap::new();
    let mut state = LoadState::default();
    for (name, (declaration, source, root)) in declarations {
        validate_name("daemon", &name)?;
        let declaration = templates.expand(&name, declaration, &root)?;
        let spec = match &declaration {
            Declaration::Definition(table) if table.contains_key("project") => {
                Some(parse_import(&name, table.clone())?)
            }
            // Inherited from the main checkout, so only `main_checkout = true`
            // is left: share the daemon that checkout runs.
            Declaration::Definition(table)
                if inherited_roots.contains(&root) && wants_main_checkout(&name, table)? =>
            {
                Some(Import {
                    project: root.to_string_lossy().into_owned(),
                    remote_name: name.clone(),
                    main_checkout: true,
                })
            }
            Declaration::Definition(table) => main_checkout_import(&name, table, &root)?,
            Declaration::Preset(_) => None,
        };
        if let Some(spec) = spec {
            let (key, daemon, inputs) = match import(
                &name,
                &spec,
                &source,
                &root,
                &mut set.namespaces,
                &mut state,
                &templates,
            ) {
                Ok(imported) => imported,
                Err(err) => {
                    debug!("[daemons.{name}] import failed: {err:#}");
                    if spec.main_checkout {
                        set.shared_errors.insert((root.clone(), name.clone()));
                    }
                    set.import_errors
                        .insert((root.clone(), name), format!("{err:#}"));
                    continue;
                }
            };
            // Two imports can resolve to one qualified ID when their projects
            // share a namespace. Inserting the second would replace the first
            // and leave both local names pointing at the later project.
            if let Some(existing) = set.daemons.get(&key)
                && existing.root != daemon.root
            {
                bail!(
                    "daemon {key} is imported from both {} and {}; they share a namespace, so one of those projects needs its own [daemons_settings] namespace",
                    existing.root.display(),
                    daemon.root.display()
                );
            }
            imported_ids.insert((root.clone(), name.clone()), key.clone());
            set.references.insert(
                (root.clone(), name.clone()),
                Reference {
                    source: source.clone(),
                    key: key.clone(),
                    inputs,
                    // Filled in once every local daemon has claimed its names, so
                    // a reference never takes a variable from one declared later.
                    exports: IndexMap::new(),
                    main_checkout: spec.main_checkout,
                },
            );
            set.aliases.insert((root.clone(), name), key.clone());
            // A `project` reference can name a daemon that is also shared. The
            // shared build is the one that exports here, whichever comes first.
            if spec.main_checkout {
                shared.insert(key.clone());
                set.daemons.insert(key, daemon);
            } else if !shared.contains(&key) {
                set.daemons.insert(key, daemon);
            }
            continue;
        }
        if let Declaration::Definition(table) = &declaration
            && table.contains_key("provider")
        {
            let daemon = providers::binding(&providers, &name, table.clone(), source, root)?;
            set.daemons.insert(name, daemon);
            continue;
        }
        let settings = settings_for(&settings, &root);
        set.daemons.insert(
            name.clone(),
            build(
                &name,
                declaration,
                source,
                root,
                &settings,
                &mut state,
                false,
            )?,
        );
    }
    // Both collision checks below identify a daemon by its root and its name:
    // two projects whose directories share a basename derive one project label,
    // so the names alone do not tell them apart. The root is the canonical one,
    // which is what the hostname and the port were derived from, so the identity
    // and the value it guards cannot disagree about which directory is meant.
    let mut canonical: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut canonical_root = |root: &Path| -> PathBuf {
        canonical
            .entry(root.to_path_buf())
            .or_insert_with(|| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
            .clone()
    };
    // The proxy cannot route two daemons to one hostname, and pitchfork routes
    // neither side of a collision rather than choosing, so mise never
    // advertises one either. Checked once every daemon is built, because a
    // preset's hostname is resolved on its own path.
    // Gathered per hostname rather than pairwise: three claimants are settled
    // by all three together, and one warning names them all. Two declarations
    // reaching one directory by different paths are one claimant, which is why
    // identity is the canonical root and the name.
    let mut claimants: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen: BTreeMap<String, std::collections::BTreeSet<(PathBuf, String)>> = BTreeMap::new();
    for (key, daemon) in set.daemons.iter() {
        let Some(host) = daemon.host.clone() else {
            continue;
        };
        let ident = (canonical_root(&daemon.root), daemon.name.clone());
        if seen.entry(host.clone()).or_default().insert(ident) {
            claimants.entry(host).or_default().push(key.clone());
        }
    }
    for (host, keys) in &claimants {
        if keys.len() < 2 {
            continue;
        }
        let imported: Vec<bool> = keys.iter().map(|k| set.daemons[k].imported).collect();
        let where_each = keys
            .iter()
            .map(|k| {
                let daemon = &set.daemons[k];
                format!(
                    "{} in {}",
                    daemon.name,
                    mise_util::file::display_path(&daemon.root)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let winner = routed_claimant(&imported);
        match winner {
            Some(only) => warn_once!(
                "[daemons] {where_each} all resolve to {host}. {} is declared by the project it is imported from, which registers it from its own configuration, so pitchfork serves that one and the others get no URL. Give one of them a different proxy label, or set proxy = false on it.",
                set.daemons[&keys[only]].name
            ),
            None => warn_once!(
                "[daemons] {where_each} all resolve to {host}, so pitchfork routes none of them. Give one of them a different proxy label, or set proxy = false on it."
            ),
        }
        // Everyone the proxy will not serve, which is every claimant but the
        // one above. A local claimant is always among them: mise writes the
        // file that would claim the hostname, so it simply does not. An
        // imported claimant is there only when nothing is served at all,
        // because mise cannot stop the project declaring it from registering
        // it, but it must not advertise a URL that answers for no one either.
        state.withdrawn_hosts.extend(
            keys.iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != winner)
                .map(|(_, k)| k.clone()),
        );
    }
    // The first claimant of an ambiguous key or hostname kept it while it
    // looked unique; drop it now so neither side is handed the other's
    // endpoint, and so mise never advertises a hostname the proxy refuses.
    // Names two references fold onto stay among references: they must not
    // join `state.ambiguous`, which also strips local daemons' exports.
    let mut claimed: BTreeMap<String, String> = BTreeMap::new();
    let mut ambiguous_references = std::collections::BTreeSet::new();
    for ((_, name), reference) in set.references.iter_mut() {
        if !reference.main_checkout
            && let Some(daemon) = set.daemons.get(&reference.key)
        {
            reference.exports = reference_exports(
                name,
                daemon,
                state.withdrawn_hosts.contains(&reference.key),
                &state.keys,
                &mut claimed,
                &mut ambiguous_references,
            );
        }
    }
    for reference in set.references.values_mut() {
        reference
            .exports
            .retain(|var, _| !state.ambiguous.contains(var) && !ambiguous_references.contains(var));
    }
    for (key, daemon) in set.daemons.iter_mut() {
        daemon
            .exports
            .retain(|key, _| !state.ambiguous.contains(key));
        if state.withdrawn_hosts.contains(key) {
            daemon.withdraw_host();
            // Without a hostname the URL the daemon declares is the one that
            // serves, as it is for pitchfork. A name two daemons fold onto
            // stays unexported.
            if (!daemon.imported || shared.contains(key))
                && let Some(base) = env_var_base(&daemon.name)
                && state.keys.get(&base) == Some(&daemon.name)
                && !state.ambiguous.contains(&format!("{base}_URL"))
                && let Some(url) = urls::declared_url(&daemon.name, &daemon.table)
            {
                daemon.exports.entry(format!("{base}_URL")).or_insert(url);
            }
        }
    }
    // Two daemons in one project can resolve to one port: `auto` derives it
    // from the project root, so two presets of the same kind share a base, and
    // two explicit ports can simply be equal. Mise pins the number it resolved
    // and turns pitchfork's bumping off, so the second daemon would fail to
    // bind at start with nothing naming the first. Checked once every daemon is
    // built, because a preset's port is resolved on its own path.
    //
    // Keyed by the canonical root, because that is what the port was derived
    // from: two roots reaching one directory through different paths resolve to
    // one port, and comparing the paths as written would call them distinct.
    //
    // A preset's named ports take part when they are `auto`: the daemon asked
    // for a slot-derived number, so a clash with a sibling is a mistake in the
    // declarations. A named port left at its default or fixed by hand is not
    // compared, as before, so a config that loaded keeps loading.
    let mut claimed_ports: BTreeMap<(PathBuf, u16), Vec<PortUse<'_>>> = BTreeMap::new();
    for daemon in set.daemons.values() {
        let root = canonical_root(&daemon.root);
        let primary = daemon.port.map(|claim| PortUse {
            port: claim.port,
            daemon: &daemon.name,
            root: &daemon.root,
            what: "port".into(),
            kind: PortKind::Primary,
        });
        let named = daemon.named_ports.iter().map(|(key, claim)| PortUse {
            port: claim.port,
            daemon: &daemon.name,
            root: &daemon.root,
            what: format!("ports.{key}"),
            // A container (the only daemon besides a preset with named ports) lists
            // every port it publishes, fixed or allocated, and a fixed one clashing
            // with a sibling fails to bind just the same. Presets keep the old rule.
            kind: if claim.is_auto() || daemon.preset.is_none() {
                PortKind::AutoNamed
            } else {
                PortKind::PlainNamed
            },
        });
        for claimant in primary.into_iter().chain(named) {
            claimed_ports
                .entry((root.clone(), claimant.port))
                .or_default()
                .push(claimant);
        }
    }
    for ((_, port), claimants) in &claimed_ports {
        for (i, later) in claimants.iter().enumerate() {
            if let Some(earlier) = claimants[..i].iter().find(|e| e.conflicts_with(later)) {
                bail!(
                    "daemons {} ({}) and {} ({}) both use port {port} in {}; give one of them its own port, or a different `base` if it uses an automatic port",
                    earlier.daemon,
                    earlier.what,
                    later.daemon,
                    later.what,
                    later.root.display()
                );
            }
        }
    }
    // A container's `ports.http` is exported as `<NAME>_HTTP_PORT`, which is also the
    // primary port of a daemon called `<name>-http`. The two are collected by
    // different checks while loading, so compare the finished exports: a variable
    // two daemons would set to different ports is withheld from both.
    let mut exporters: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    // Whose exports reach this environment: its own daemons', and those of the
    // ones it declares and the main checkout runs.
    let here = |key: &String, d: &Daemon| !d.imported || shared.contains(key);
    for (_, daemon) in set
        .daemons
        .iter()
        .filter(|(key, d)| here(key, d) && d.preset.is_none())
    {
        for var in daemon.exports.keys().filter(|var| var.ends_with("_PORT")) {
            let owners = exporters.entry(var.clone()).or_default();
            if !owners.contains(&daemon.name.as_str()) {
                owners.push(&daemon.name);
            }
        }
    }
    let clashing: BTreeMap<String, Vec<String>> = exporters
        .into_iter()
        .filter(|(_, owners)| owners.len() > 1)
        .map(|(var, owners)| (var, owners.into_iter().map(str::to_owned).collect()))
        .collect();
    for (var, owners) in &clashing {
        warn_once!(
            "[daemons] {} would all export {var}, so none of them exports it. Rename one of them.",
            owners.join(", ")
        );
    }
    for (_, daemon) in set.daemons.iter_mut().filter(|(key, d)| here(key, d)) {
        daemon.exports.retain(|var, _| !clashing.contains_key(var));
    }
    // A preset's exports are its declared interface; `<NAME>_PORT` and
    // `<NAME>_URL` are a convenience derived from a name. When a custom
    // daemon's name lands on a preset's variable, such as a daemon called
    // `database` beside a Postgres preset, the convenience gives way rather
    // than silently replacing the endpoint the preset published.
    // An imported preset's exports belong to the project that declares it and
    // never reach this environment, so they cannot be what a local daemon would
    // replace; counting them would take a legitimate export away for a clash
    // that does not happen here.
    let preset_keys: std::collections::BTreeSet<String> = set
        .daemons
        .iter()
        .filter(|(key, d)| d.preset.is_some() && here(key, d))
        .flat_map(|(_, d)| d.exports.keys().cloned())
        .collect();
    for daemon in set.daemons.values_mut().filter(|d| d.preset.is_none()) {
        let name = daemon.name.clone();
        daemon.exports.retain(|key, _| {
            if preset_keys.contains(key) {
                warn_once!(
                    "[daemons] {name} would export {key}, which a preset already sets; the preset's value is kept. Rename {name} to get its own variable."
                );
                return false;
            }
            true
        });
    }
    // A variable this project's own daemons export is theirs. The reference's
    // `<NAME>_PORT` is a convenience derived from a name, like a custom
    // daemon's, so it gives way rather than replace what a daemon published.
    let local_vars: std::collections::BTreeSet<String> = set
        .daemons
        .iter()
        .filter(|(key, d)| here(key, d))
        .flat_map(|(_, d)| d.exports.keys().cloned())
        .collect();
    for ((_, name), reference) in set.references.iter_mut() {
        if reference.main_checkout {
            if let Some(daemon) = set.daemons.get(&reference.key) {
                reference.exports = daemon.exports.clone();
            }
            continue;
        }
        reference.exports.retain(|var, _| {
            if local_vars.contains(var) {
                warn_once!(
                    "[daemons] {name} would export {var}, which a daemon of this project already sets; that value is kept. Rename {name} to get its own variable."
                );
                return false;
            }
            true
        });
    }
    set.labels = state.labels;
    for root in set
        .daemons
        .values()
        .filter(|d| !d.imported)
        .map(|d| d.root.clone())
        .collect::<indexmap::IndexSet<_>>()
    {
        let resolved = settings_for(&settings, &root);
        let namespace = runtime::resolve_namespace(&root, Some(&resolved))?;
        if let Some(dir) = namespace_dir(&settings, &root, &namespace) {
            // Projects registered under one namespace have one hostname label.
            if settings_for(&settings, &dir).label != resolved.label {
                bail!(
                    "{} inherits its daemon namespace from {} but has another [daemons_settings] label; declare the label beside that namespace, or give this project its own namespace",
                    root.display(),
                    dir.display()
                );
            }
            set.namespace_dirs.insert(root.clone(), dir);
        }
        set.namespaces.insert(root, namespace);
    }
    // An inherited namespace is shared by every project beneath the config that
    // declares it, so two of them can name the same daemon and resolve to one
    // pitchfork ID. Say so instead of letting one silently shadow the other.
    let mut claimed: IndexMap<String, PathBuf> = IndexMap::new();
    for daemon in set.daemons.values() {
        let Some(namespace) = set.namespaces.get(&daemon.root) else {
            continue;
        };
        let id = format!("{namespace}/{}", daemon.name);
        if let Some(other) = claimed.insert(id.clone(), daemon.root.clone())
            && other != daemon.root
        {
            bail!(
                "daemon {id} is declared in both {} and {}; they share a namespace, so give one of them a different name or its own [daemons_settings] namespace",
                other.display(),
                daemon.root.display()
            );
        }
    }
    // Runs even with nothing imported, because it also rejects a `depends` this
    // project could not act on. An imported daemon's own `depends` is relative
    // to its project and is checked when that project loads.
    let failures = set.import_errors.clone();
    // Every daemon declared here rather than imported, with its namespace.
    let declared: Vec<(PathBuf, String, String)> = set
        .daemons
        .values()
        .filter(|d| !d.imported)
        .filter_map(|d| {
            let namespace = set.namespaces.get(&d.root)?;
            Some((d.root.clone(), d.name.clone(), namespace.clone()))
        })
        .collect();
    let mut blocked: IndexMap<String, (String, String)> = IndexMap::new();
    for (key, daemon) in set.daemons.iter_mut().filter(|(_, d)| !d.imported) {
        // What this daemon's project reaches by name beyond its own namespace:
        // its own imports, the ones it inherits, resolved or not, and the
        // daemons it inherits from a parent config that has another namespace.
        // Nearest declaration wins, so a working import here is unaffected by a
        // broken one of the same name further up, and vice versa.
        let mut reach: IndexMap<String, Result<String, String>> = IndexMap::new();
        for ancestor in daemon.root.ancestors() {
            // A nearer project's group claims the word, as in `resolve_bare`.
            let grouped = |name: &String| {
                daemon
                    .root
                    .ancestors()
                    .take_while(|nearer| *nearer != ancestor)
                    .any(|nearer| {
                        group_declarations.contains_key(&(nearer.to_path_buf(), name.clone()))
                    })
            };
            for ((root, name), id) in &imported_ids {
                if root.as_path() == ancestor && !grouped(name) {
                    reach.entry(name.clone()).or_insert_with(|| Ok(id.clone()));
                }
            }
            for ((root, name), err) in &failures {
                if root.as_path() == ancestor && !grouped(name) {
                    reach
                        .entry(name.clone())
                        .or_insert_with(|| Err(err.clone()));
                }
            }
            for (root, name, namespace) in &declared {
                if root.as_path() == ancestor
                    && set.namespaces.get(&daemon.root) != Some(namespace)
                    && !grouped(name)
                {
                    reach
                        .entry(name.clone())
                        .or_insert_with(|| Ok(format!("{namespace}/{name}")));
                }
            }
        }
        let imports: IndexMap<String, String> = reach
            .iter()
            .filter_map(|(name, id)| Some((name.clone(), id.as_ref().ok()?.clone())))
            .collect();
        let unresolved: IndexMap<String, String> = reach
            .iter()
            .filter_map(|(name, id)| Some((name.clone(), id.as_ref().err()?.clone())))
            .collect();
        if let Some(missing) = rewrite_depends(&mut daemon.table, &imports, &unresolved)? {
            let error = unresolved[&missing].clone();
            blocked.insert(key.clone(), (missing, error));
        }
    }
    set.blocked = blocked;
    load_groups(&mut set, group_declarations, &declared_in)?;
    // Groups still name what was left out, so drop those members, and a group
    // that lost them all. An emptied `default` stays, or a bare `start` would
    // take every daemon instead.
    set.groups.retain_mut(|group| {
        let declared = group.daemons.len();
        // By name, since a nearer config than the group's may have won.
        group.daemons.retain(|name| !private.contains(name));
        group.name == "default" || !group.daemons.is_empty() || declared == 0
    });
    set.skipped = skipped;
    Ok(set)
}

/// State shared across one `load`, so two daemons cannot claim one port slot or
/// one exported variable without it being noticed, and a project root's
/// hostname labels are derived once however many daemons it declares.
#[derive(Default)]
struct LoadState {
    /// Previously persisted allocations, read once per project root.
    claims: BTreeMap<PathBuf, BTreeMap<String, PortClaim>>,
    /// Port variables already taken, so two names cannot normalize onto one key.
    keys: BTreeMap<String, String>,
    /// Named-port variables a preset daemon exports, by the daemon that owns
    /// each, so two names that fold onto one stem cannot both claim it.
    port_vars: BTreeMap<String, String>,
    ambiguous: std::collections::BTreeSet<String>,
    /// Hostnames two daemons derived independently; neither keeps it.
    /// Keys of the daemons whose hostname this load takes away, which is every
    /// local claimant of a contested one. An imported claimant is absent: this
    /// project does not write the file that registers it.
    withdrawn_hosts: std::collections::BTreeSet<String>,

    /// Hostname components per project root, including roots reached by import.
    labels: IndexMap<PathBuf, urls::RootLabels>,
}

impl LoadState {
    fn labels(&mut self, root: &Path, settings: &DaemonSettings) -> Result<urls::RootLabels> {
        if let Some(labels) = self.labels.get(root) {
            return Ok(labels.clone());
        }
        let labels = urls::labels(root, settings)?;
        self.labels.insert(root.to_path_buf(), labels.clone());
        Ok(labels)
    }
}

/// How a resolved port was asked for, which decides what it is compared with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PortKind {
    /// The daemon's own `port`, compared with every other daemon's.
    Primary,
    /// A named port declared `{ auto = true }`, or any port a container publishes.
    AutoNamed,
    /// A named port left at the preset default or fixed by hand.
    PlainNamed,
}

struct PortUse<'a> {
    port: u16,
    daemon: &'a str,
    root: &'a Path,
    what: String,
    kind: PortKind,
}

impl PortUse<'_> {
    /// Two primary ports have always been compared; a named port is compared
    /// only when it was allocated, so a config whose default or hand-set named
    /// ports happen to overlap keeps loading, as it did before `auto` named ports.
    fn conflicts_with(&self, other: &Self) -> bool {
        self.daemon != other.daemon
            && ((self.kind == PortKind::Primary && other.kind == PortKind::Primary)
                || self.kind == PortKind::AutoNamed
                || other.kind == PortKind::AutoNamed)
    }
}

/// Turn one declaration into a daemon owned by `root`.
fn build(
    name: &str,
    declaration: Declaration,
    source: PathBuf,
    root: PathBuf,
    settings: &DaemonSettings,
    state: &mut LoadState,
    imported: bool,
) -> Result<Daemon> {
    let (preset, version, mut table) = match declaration {
        Declaration::Preset(version) => (Some(name.to_string()), Some(version), toml::Table::new()),
        Declaration::Definition(mut table) => {
            let preset = take_string(&mut table, "preset")?;
            let version = take_string(&mut table, "version")?;
            (preset, version, table)
        }
    };
    let request = table
        .remove("port")
        .map(|value| ports::parse(name, value))
        .transpose()?;
    // `auto` resolution reuses the allocation recorded by the last start, so
    // a change to the slot derivation cannot move a running daemon's port.
    let persisted = if matches!(request, Some(PortRequest::Auto { .. })) {
        state
            .claims
            .entry(root.clone())
            .or_insert_with(|| {
                runtime::read_state(&root)
                    .map(|s| s.ports)
                    .unwrap_or_default()
            })
            .get(name)
            .copied()
    } else {
        None
    };
    // `init`, `task`, `args` and `main_checkout` are mise concepts; pitchfork
    // never sees them.
    wants_main_checkout(name, &table)?;
    table.remove("main_checkout");
    let mut init = take_init(&mut table, name)?;
    let task = take_string(&mut table, "task")?;
    let args = take_args(&mut table, name)?;
    // `image` makes this a container daemon: mise writes its `run` below.
    let container = container::take(name, &mut table)?;
    if container.is_some() {
        if preset.is_some() {
            bail!("[daemons.{name}] cannot combine image with preset");
        }
        if task.is_some() || table.contains_key("run") {
            bail!("[daemons.{name}] cannot combine image with run or task");
        }
    }
    if preset.is_some() {
        // Name the key actually present; `args` without `task` is a
        // different mistake from `preset` with `task`.
        if task.is_some() {
            bail!("[daemons.{name}] cannot combine preset with task");
        }
        if args.is_some() {
            bail!("[daemons.{name}] args requires task, which a preset cannot use");
        }
    }
    if let Some(preset) = preset {
        let version = version
            .ok_or_else(|| jdx_err::err!("[daemons.{name}] requires version with preset"))?;
        let claim = match request {
            Some(PortRequest::Passthrough(_)) => bail!(
                "[daemons.{name}].port must be an integer or \"auto\"; pitchfork's structured port is only available on custom daemons"
            ),
            Some(PortRequest::Fixed(port)) => Some(PortClaim::fixed(port)),
            Some(PortRequest::Auto { base, stride }) => Some(ports::resolve(
                name,
                &root,
                base,
                stride,
                Some(presets::default_port(&preset)?),
                persisted,
            )?),
            None => None,
        };
        let daemon = presets::expand(
            name,
            &preset,
            &version,
            table,
            presets::Extras {
                init: &init,
                port: claim,
                labels: &state.labels(&root, settings)?,
                imported,
            },
            &source,
            &root,
        )?;
        // An imported preset exports into the project that declares it, so its
        // variables cannot clash with anything here.
        if !imported {
            for var in presets::named_port_vars(name, &preset)? {
                // Two names that differ only by punctuation fold onto one stem.
                // Picking one would hand the other's port to whoever reads the
                // variable, so neither is exported and both still run.
                if let Some(other) = state.port_vars.insert(var.clone(), name.to_string())
                    && other != name
                {
                    warn_once!(
                        "[daemons] {other} and {name} both map to {var}; their names differ only by punctuation, so neither port is exported. Rename one of them."
                    );
                    state.ambiguous.insert(var);
                }
            }
        }
        return Ok(daemon);
    }
    if version.is_some() || table.contains_key("options") {
        bail!("[daemons.{name}] requires preset when specifying version or options");
    }
    if task.is_some() && table.contains_key("run") {
        bail!("[daemons.{name}] cannot set both run and task");
    }
    if args.is_some() && task.is_none() {
        bail!("[daemons.{name}] args requires task");
    }
    if let Some(task) = &task {
        if task.is_empty() {
            bail!("[daemons.{name}] task must not be empty");
        }
        let run = task_run(
            &mise_util::env::MISE_BIN.to_string_lossy(),
            task,
            &args.unwrap_or_default(),
            !init.is_empty(),
        );
        table.insert("run".into(), run);
        // The task runs through `mise run`, which would start this very
        // daemon again. This marker breaks that cycle in `tasks::start`
        // instead of `--skip-deps`, which would also have discarded the
        // task's own `depends`, leaving the daemon to supervise a stale
        // build.
        table
            .entry("env".to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(|| jdx_err::err!("[daemons.{name}] env must be a table"))?
            .insert(
                DAEMON_TASK_MARKER.into(),
                toml::Value::String("1".to_string()),
            );
        // Preserve an explicit opt-out before inserting the task's own `mise =
        // false` default: probes still need the project environment by default.
        if table.get("mise").and_then(toml::Value::as_bool) != Some(false) {
            presets::wrap_probe_commands(&mut table);
        }
        // mise is already the entry point, so pitchfork does not need
        // to wrap a bare task daemon in `mise x`. With `init` it does:
        // the setup steps and the task then share one shell inside the
        // project's tool environment, so a step can export a variable
        // or change directory for the ones after it, exactly as it can
        // for a daemon declared with `run`.
        if init.is_empty() {
            table
                .entry("mise".to_string())
                .or_insert(toml::Value::Boolean(false));
        }
    }
    // A task daemon's generated `run` may be an argv; one declared with `run` is a command line.
    if task.is_none()
        && container.is_none()
        && table.get("run").and_then(toml::Value::as_str).is_none()
    {
        bail!("[daemons.{name}] requires run, task, image, preset, or project");
    }
    let claim = match request {
        Some(PortRequest::Passthrough(_)) if container.is_some() => bail!(
            "[daemons.{name}].port must be an integer or {{ auto = true, base = <port> }}; pitchfork's structured port is not available on container daemons"
        ),
        Some(PortRequest::Passthrough(value)) => {
            table.insert("port".into(), value);
            None
        }
        Some(PortRequest::Fixed(port)) => Some(PortClaim::fixed(port)),
        Some(PortRequest::Auto { base, stride }) => {
            Some(ports::resolve(name, &root, base, stride, None, persisted)?)
        }
        None => None,
    };
    let mut data_dir = None;
    let container_ports;
    if let Some(container) = container {
        let namespace = runtime::resolve_namespace(&root, Some(settings))?;
        let env = table
            .get("env")
            .and_then(toml::Value::as_table)
            .map(|env| env.keys().cloned().collect())
            .unwrap_or_default();
        let runtime_env = table
            .get("env")
            .and_then(|env| env.get(container::RUNTIME_ENV))
            .and_then(toml::Value::as_str)
            .map(str::to_string);
        let built = container.build(container::Context {
            name,
            root: &root,
            namespace: &namespace,
            claim,
            env,
            runtime_env,
            default_data_dir: state_dir(&root).join("data").join(name),
            init: &init,
        })?;
        // The check a templated image gets in init uses a filter only `mise x` has,
        // and syntax Tera 1 lacks. Windows refuses such an image anyway.
        if !cfg!(windows) && container::needs_image_guard(&init, &built.template_vars) {
            let unsupported = if table.get("mise").and_then(toml::Value::as_bool) == Some(false) {
                Some("mise = false")
            } else if Settings::get().tera_v1 {
                Some("the tera_v1 setting")
            } else {
                None
            };
            if let Some(unsupported) = unsupported {
                bail!(
                    "[daemons.{name}].init: {{{{ image }}}} cannot be used with a templated image and {unsupported}"
                );
            }
        }
        container::render_init(name, &mut init, &built.template_vars)?;
        container::render_probes(name, &mut table, &built.template_vars)?;
        table.insert("run".into(), toml::Value::String(built.run));
        // pitchfork stops after 5s by default, in the middle of `<runtime> stop`.
        table
            .entry("stop_signal".to_string())
            .or_insert_with(container::stop_signal);
        data_dir = built.data_dir;
        container_ports = built.ports;
    } else {
        // A `run` or `task` daemon declares extra ports by name, like a container.
        container_ports = take_named_ports(name, &mut table, &root, claim)?;
        // pitchfork's own `port` table is forwarded untouched; the expected
        // ports below would replace it, dropping its other listeners and options.
        if !container_ports.is_empty() && claim.is_none() && table.contains_key("port") {
            bail!(
                "[daemons.{name}].ports cannot be combined with pitchfork's structured port; use an integer or {{ auto = true, base = <port> }} for port"
            );
        }
    }
    // Every published port is reserved, so a taken one fails the start by name.
    let expect: Vec<u16> = claim
        .iter()
        .map(|claim| claim.port)
        .chain(container_ports.values().map(|claim| claim.port))
        .collect();
    if !expect.is_empty() {
        table.insert("port".into(), expected_ports(&expect));
    }
    let proxy = urls::proxy_settings();
    let urls::Applied { host, .. } = urls::apply(
        name,
        &mut table,
        &state.labels(&root, settings)?,
        &proxy.tld,
    )?;
    // Without these a custom daemon's endpoint would reach pitchfork and
    // nothing else: `mise env` would export nothing, and the process
    // could only discover it through pitchfork's own injection.
    // An imported daemon exports into the project that declares it, never into
    // this one, so it must not claim a variable here: doing so would make a
    // local daemon of the same name look ambiguous and strip its exports.
    let mut exports = IndexMap::new();
    // The URL a daemon declares stands in when the proxy serves no hostname.
    // It is rendered only then: a hostname wins, and a template that only
    // pitchfork can render must not warn for a daemon the proxy serves.
    let declared = if host.is_none() {
        urls::declared_url(name, &table)
    } else {
        None
    };
    if !imported
        && (claim.is_some() || host.is_some() || declared.is_some())
        && let Some(base) = env_var_base(name)
    {
        match state.keys.insert(base.clone(), name.to_string()) {
            // Two names collapsing onto one key is ambiguous, and
            // picking a winner would hand somebody the wrong endpoint.
            // Neither is exported and both daemons still run, because
            // this convenience must not break a working project.
            Some(other) => {
                warn_once!(
                    "[daemons] {other} and {name} both map to {base}_PORT; their names differ only by punctuation, so neither endpoint is exported. Rename one of them."
                );
                state.ambiguous.insert(format!("{base}_PORT"));
                state.ambiguous.insert(format!("{base}_URL"));
            }
            None => {
                if let Some(c) = claim {
                    exports.insert(format!("{base}_PORT"), c.port.to_string());
                }
                if let Some(url) = host.as_ref().map(|host| proxy.url(host)).or(declared) {
                    exports.insert(format!("{base}_URL"), url);
                }
            }
        }
    }
    // A container's named ports are exported like a preset's, as
    // `<NAME>_<PORT>_PORT`.
    if !imported
        && !container_ports.is_empty()
        && let Some(base) = env_var_base(name)
    {
        for (key, port) in &container_ports {
            let var = presets::named_port_var(&base, key);
            if let Some(other) = state.port_vars.insert(var.clone(), name.to_string())
                && other != name
            {
                warn_once!(
                    "[daemons] {other} and {name} both map to {var}; their names differ only by punctuation, so neither port is exported. Rename one of them."
                );
                state.ambiguous.insert(var.clone());
            }
            exports.entry(var).or_insert_with(|| port.port.to_string());
        }
    }
    table
        .entry("mise".to_string())
        .or_insert(toml::Value::Boolean(true));
    if !init.is_empty() {
        let run = table["run"].as_str().unwrap().to_string();
        table.insert(
            "run".into(),
            toml::Value::String(presets::with_init(&init, &run)),
        );
    }
    Ok(Daemon {
        name: name.to_string(),
        source,
        root,
        table,
        preset: None,
        data_dir,
        task,
        tool: None,
        provider: None,
        exports,
        imported,
        port: claim,
        named_ports: container_ports,
        host,
    })
}

/// The ports a linked worktree's slot moves onto the number the primary
/// checkout uses for another of the daemon's ports, as (port, resolved number,
/// the other port). The slots come from the path, so this is a property of one
/// worktree: its app would bind the primary checkout's database port, and
/// starting both fails. It is only a warning, since the project still loads and
/// one worktree can override the daemon, but it is known before anything starts.
fn primary_collisions(
    slot: u16,
    primary: Option<PortClaim>,
    named: &IndexMap<String, PortClaim>,
) -> Vec<(String, u16, String)> {
    if slot == 0 {
        return Vec::new();
    }
    let ports: Vec<(String, PortClaim)> = primary
        .map(|claim| ("port".to_string(), claim))
        .into_iter()
        .chain(
            named
                .iter()
                .map(|(key, claim)| (format!("ports.{key}"), *claim)),
        )
        .filter(|(_, claim)| claim.is_auto())
        .collect();
    let mut found = Vec::new();
    for (what, claim) in &ports {
        if let Some((other, _)) = ports
            .iter()
            .find(|(other, other_claim)| other != what && other_claim.base == claim.port)
        {
            found.push((what.clone(), claim.port, other.clone()));
        }
    }
    found
}

/// The named `ports` of a `run` or `task` daemon. Unlike a preset there is no
/// default to fall back on, so an allocated port needs its own `base`. It moves
/// with the same slot as the primary port, so a worktree's ports never collide
/// with the primary checkout's.
fn take_named_ports(
    name: &str,
    table: &mut toml::Table,
    root: &Path,
    claim: Option<PortClaim>,
) -> Result<IndexMap<String, PortClaim>> {
    let mut named: IndexMap<String, PortClaim> = IndexMap::new();
    let Some(value) = table.remove("ports") else {
        return Ok(named);
    };
    let Some(declared) = value.as_table() else {
        bail!("[daemons.{name}].ports must be a table");
    };
    let slot = match claim {
        Some(claim) if claim.is_auto() => (claim.port - claim.base) / claim.stride,
        _ => ports::slot(root),
    };
    let mut seen: Vec<(&str, u16)> = claim.iter().map(|c| ("port", c.port)).collect();
    for (key, value) in declared {
        container::validate_port_name(name, key)?;
        // `http` and `http_port` are exported as the same variable.
        let var = presets::named_port_var("DAEMON", key);
        if let Some(other) = named
            .keys()
            .find(|other| presets::named_port_var("DAEMON", other) == var)
        {
            bail!(
                "[daemons.{name}].ports.{key} and ports.{other} are exported as the same variable; rename one of them"
            );
        }
        let resolved = match ports::parse_named(name, key, value)? {
            ports::NamedPortRequest::Fixed(port) => PortClaim::fixed(port),
            ports::NamedPortRequest::Auto { base, stride } => {
                let base = base.ok_or_else(|| {
                    jdx_err::err!(
                        "[daemons.{name}].ports.{key} needs base, the port the primary checkout uses"
                    )
                })?;
                ports::resolve_named(name, key, slot, Some(base), stride, base)?
            }
        };
        if let Some((other, _)) = seen.iter().find(|(_, port)| *port == resolved.port) {
            bail!(
                "[daemons.{name}].ports.{key} and {other} both resolve to port {}; give them different ports",
                resolved.port
            );
        }
        seen.push((key, resolved.port));
        named.insert(key.clone(), resolved);
    }
    for (what, port, other) in primary_collisions(slot, claim, &named) {
        warn_once!(
            "[daemons.{name}].{what} resolves to {port} in this worktree, the port the primary checkout uses for {other}; both cannot run at once. \
             Give them bases at least 512 ports apart (more with a larger stride), or move this worktree's ports in a gitignored mise.local.toml"
        );
    }
    Ok(named)
}

/// The `[daemons_settings]` that apply to a project root.
///
/// A root inherits the table from its ancestors, nearest declaration winning,
/// the same way a daemon declared in a parent configuration belongs to that
/// parent. Resolving this identically here and when a referenced project is
/// imported is what keeps one namespace from being computed for a daemon and a
/// different one from being registered for it.
fn settings_for(settings: &IndexMap<PathBuf, DaemonSettings>, root: &Path) -> DaemonSettings {
    let mut resolved = DaemonSettings::default();
    // Farthest ancestor first, so a nearer declaration overrides it.
    for ancestor in root.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if let Some(declared) = settings.get(ancestor) {
            resolved.merge(declared.clone());
        }
    }
    resolved
}

/// The ancestor of `root` that declares the namespace `root` inherits, if it
/// does inherit one.
///
/// None for a root that declares its own, for a declaration above the git
/// checkout, and for a namespace suffixed per worktree: the suffix is derived
/// from the root, so no other root shares it.
fn namespace_dir(
    settings: &IndexMap<PathBuf, DaemonSettings>,
    root: &Path,
    namespace: &str,
) -> Option<PathBuf> {
    let (dir, declared) = root.ancestors().find_map(|dir| {
        let declared = settings.get(dir)?.namespace.as_deref()?;
        Some((dir, declared))
    })?;
    // A directory above the git checkout is not part of the project the proxy
    // names, so such a registration stays with the root.
    // A submodule is part of the repository around it, which `checkout_of` knows.
    let checkout = mise_util::git::checkout_of(root);
    let checkout = checkout.worktree.or(checkout.repository);
    let inside = checkout.is_none_or(|checkout| dir.starts_with(checkout));
    (dir != root && inside && declared == namespace).then(|| dir.to_path_buf())
}

/// Refuse to start a daemon whose `depends` named an import that could not be
/// resolved. The dangling entry is dropped so nothing unresolvable is
/// registered, which is exactly why starting it anyway would run it without
/// something it declared.
///
/// Called with each view that can hold the answer, because no single one holds
/// all of it: the invoking project's merged configuration knows about imports
/// declared there, and each owning root's own configuration knows about the
/// imports that project declares.
pub fn ensure_not_blocked(
    set: &DaemonSet,
    starting: &DaemonSet,
    root: Option<&Path>,
) -> Result<()> {
    let Some((name, import)) = set.blocked.iter().find(|(name, _)| {
        set.daemons
            .get(*name)
            .is_some_and(|blocked| starting.contains(blocked))
    }) else {
        return Ok(());
    };
    let project = root
        .map(|root| format!(" in {}", mise_util::file::display_path(root)))
        .unwrap_or_default();
    let (import, error) = import;
    bail!("daemon {name:?}{project} depends on [daemons.{import}], which is unavailable: {error}");
}

/// Config files that apply to a directory, lowest precedence first.
///
/// A referenced project is later reloaded through its whole configuration
/// hierarchy when its daemons are prepared, so discovery has to walk the same
/// ancestors. Reading only the directory itself would miss a daemon or a
/// `[daemons_settings] namespace` inherited from a parent config, and mise would
/// then compute one daemon ID here and register a different one there.
fn hierarchy_config_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    // `all_dirs` yields the directory first and its ancestors after it; reverse
    // so the nearest config is read last and wins.
    for ancestor in mise_util::file::all_dirs(dir, host::ceiling_paths())?
        .into_iter()
        .rev()
    {
        // Honour the same ignore rules ordinary loading does, so a config the
        // user has told mise to skip is skipped here too rather than read and
        // reported as an error.
        if host::config_dir_is_ignored(&ancestor, false) {
            continue;
        }
        // Within one directory this helper lists the highest-precedence file
        // first, which is the opposite of the order wanted here. It also lists
        // `.tool-versions`. That one cannot carry [daemons], but the project is
        // later loaded with it, so it is kept here for the trust check.
        paths.extend(
            host::config_paths_in_dir(&ancestor)
                .into_iter()
                .rev()
                .filter(|path| !host::config_path_is_ignored(path, false)),
        );
    }
    // Two paths can reach one file through a symlinked prefix; reading it twice
    // would merge its settings onto themselves.
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(mise_util::file::desymlink_path(path)));
    Ok(paths)
}

/// Pull a daemon definition out of another project so it runs with that
/// project's root, state, and `mise x` environment rather than this one's.
/// What a `project =` declaration asks for, before anything is read from disk.
struct Import {
    project: String,
    remote_name: String,
    /// Written as `main_checkout = true` rather than `project =`.
    main_checkout: bool,
}

impl Import {
    /// The key that declares it, for error messages.
    fn key(&self) -> &'static str {
        if self.main_checkout {
            "main_checkout"
        } else {
            "project"
        }
    }
}

/// `main_checkout = true`: in a linked Git worktree, the daemon is the one the
/// same project declares in the repository's main checkout. None anywhere else,
/// where the daemon runs as declared.
fn main_checkout_import(name: &str, table: &toml::Table, root: &Path) -> Result<Option<Import>> {
    if !wants_main_checkout(name, table)? {
        return Ok(None);
    }
    if table.contains_key("provider") {
        bail!(
            "[daemons.{name}] cannot combine main_checkout with provider; give each checkout the same `resource` to share a database"
        );
    }
    if !mise_util::git::in_linked_worktree(root) {
        return Ok(None);
    }
    let checkout = mise_util::git::checkout_of(root);
    let (Some(main), Some(worktree)) = (checkout.repository, checkout.worktree) else {
        warn_once!(
            "[daemons.{name}] main_checkout: {} is in a worktree of a bare repository, which has no main checkout; running it for this worktree",
            mise_util::file::display_path(root)
        );
        return Ok(None);
    };
    let dir = main.join(root.strip_prefix(&worktree)?);
    Ok(Some(Import {
        project: dir.to_string_lossy().into_owned(),
        remote_name: name.to_string(),
        main_checkout: true,
    }))
}

fn wants_main_checkout(name: &str, table: &toml::Table) -> Result<bool> {
    match table.get("main_checkout") {
        None => Ok(false),
        Some(toml::Value::Boolean(value)) => Ok(*value),
        Some(_) => bail!("[daemons.{name}].main_checkout must be a boolean"),
    }
}

/// Check the declaration itself. This is this project's own configuration, so a
/// mistake here is fatal like any other config error; only what has to be read
/// from the other project is allowed to fail softly.
fn parse_import(local_name: &str, mut table: toml::Table) -> Result<Import> {
    let project = take_string(&mut table, "project")?
        .ok_or_else(|| jdx_err::err!("[daemons.{local_name}].project must be a string"))?;
    let remote_name = take_string(&mut table, "name")?.unwrap_or_else(|| local_name.to_string());
    validate_name("daemon", &remote_name)?;
    if let Some(unexpected) = table.keys().next() {
        bail!(
            "[daemons.{local_name}] declares {unexpected:?} alongside project; define the daemon in the referenced project instead"
        );
    }
    Ok(Import {
        project,
        remote_name,
        main_checkout: false,
    })
}

fn import(
    local_name: &str,
    spec: &Import,
    source: &Path,
    root: &Path,
    namespaces: &mut IndexMap<PathBuf, String>,
    state: &mut LoadState,
    templates: &templates::Templates,
) -> Result<(String, Daemon, Vec<PathBuf>)> {
    let Import {
        project,
        remote_name,
        main_checkout,
    } = spec;
    let key = spec.key();
    let remote_name = remote_name.as_str();
    let expanded = mise_util::file::replace_path(project);
    let dir = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    // Fold `..` before the path reaches an error message: a missing project is
    // the common case, and `/src/app/../mirror-pipeline` is not a path anyone
    // can act on. Absolutizing works on a path that does not exist yet.
    let dir = dir
        .absolutize()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| dir.clone());
    let dir = dir.canonicalize().unwrap_or(dir);
    if !dir.is_dir() {
        bail!(
            "[daemons.{local_name}].{key} expects a project directory at {}, which {}; check that project out there or point [daemons.{local_name}].{key} in {} at its directory",
            dir.display(),
            if dir.exists() {
                "is not a directory"
            } else {
                "does not exist"
            },
            mise_util::file::display_path(source)
        );
    }
    let paths = hierarchy_config_paths(&dir)?;
    let is_toml = |path: &Path| path.extension().is_some_and(|ext| ext == "toml");
    if !paths.iter().any(|path| is_toml(path)) {
        bail!(
            "[daemons.{local_name}].{key} expects a mise configuration in {}, which has none; add a mise.toml declaring [daemons.{remote_name}] there",
            dir.display()
        );
    }
    let mut found: Option<(Declaration, PathBuf, PathBuf)> = None;
    // Keyed by config root, exactly as `load` keys it, so the namespace resolves
    // the same way here as it will when this root is prepared.
    let mut settings: IndexMap<PathBuf, DaemonSettings> = IndexMap::new();
    let mut available: Vec<String> = Vec::new();
    let mut templates = templates.global();
    for path in &paths {
        // Require trust that already exists rather than letting the parse
        // establish it. `mise x`, `mise run`, `mise install`, `mise watch` and
        // `mise daemons start` mark the active config implicitly trusted, and
        // that branch would grant durable trust to whatever directory `project`
        // names, with no prompt, so a later `cd` into it would run its env,
        // hooks and templates. Safe mode makes config inert, so it needs no
        // trust of its own.
        if !host::safe_mode() && !host::is_path_trusted(path) {
            // The untrusted file can be an ancestor of the referenced project,
            // so name the root that actually needs trusting; trusting the
            // project directory would not cover it. Ask the same question
            // `is_path_trusted` does: under `paranoid` that is the file itself,
            // and naming its directory would send the user nowhere.
            let untrusted = host::config_trust_root(path);
            bail!(
                "[daemons.{local_name}].{key} needs {}, which is not trusted; run `mise trust {}` after reviewing it",
                mise_util::file::display_path(path),
                untrusted.display()
            );
        }
        // Only a TOML config can declare daemons; `.tool-versions` is checked
        // above because the project is loaded with it, and is not TOML.
        if !is_toml(path) {
            continue;
        }
        let cf = host::parse_config_file(path)?;
        templates.add(cf.as_ref());
        // Ask the same question `load` asks. `project_root` is the config root
        // narrowed to project scope, and the walk above reaches the home
        // directory, so a global config can appear in a referenced project's
        // ancestry. Honouring `[daemons_settings]` from one here while `load`
        // ignores it would hand every project that namespace through the back
        // door this project closed at the front.
        let project_root = cf.project_root();
        let remote_root = project_root
            .clone()
            .unwrap_or_else(|| host::config_root(path));
        if let Some(file_settings) = cf.daemon_settings()
            && let Some(project_root) = &project_root
        {
            settings
                .entry(project_root.clone())
                .or_default()
                .merge(file_settings);
        }
        for (name, declaration) in cf.daemon_declarations() {
            if !available.contains(&name) {
                available.push(name.clone());
            }
            if name == remote_name {
                found = Some((declaration, path.clone(), remote_root.clone()));
            }
        }
    }
    let Some((declaration, remote_source, remote_root)) = found else {
        bail!(
            "[daemons.{local_name}].{key} expects [daemons.{remote_name}] in {}, which declares {}",
            dir.display(),
            if available.is_empty() {
                "no daemons".to_string()
            } else {
                available.join(", ")
            }
        );
    };
    let declaration = templates.expand(remote_name, declaration, &remote_root)?;
    if let Declaration::Definition(table) = &declaration
        && table.contains_key("project")
    {
        bail!(
            "[daemons.{remote_name}] in {} is itself imported with project; reference the project that declares it",
            dir.display()
        );
    }
    let remote_settings = settings_for(&settings, &remote_root);
    if *main_checkout
        && let Declaration::Definition(table) = &declaration
        && table.contains_key("provider")
    {
        bail!(
            "[daemons.{remote_name}] in {} selects a provider, which main_checkout cannot share; give each checkout the same `resource` instead",
            dir.display()
        );
    }
    // A `main_checkout` daemon exports into this environment too, so it is built
    // as a local one and takes part in the same collision checks.
    let mut daemon = build(
        remote_name,
        declaration,
        remote_source,
        remote_root.clone(),
        &remote_settings,
        state,
        !*main_checkout,
    )?;
    daemon.imported = true;
    let namespace = runtime::resolve_namespace(&remote_root, Some(&remote_settings))?;
    let id = format!("{namespace}/{}", daemon.name);
    namespaces.insert(remote_root, namespace);
    Ok((id, daemon, paths))
}

/// The port and URL a reference exports, named after the reference.
///
/// Only those two cross over. Everything else the referenced daemon exports
/// belongs to its own project, and the names it chose could collide with this
/// one's. The reference name was chosen here, so it can only collide with
/// another name of this project, which the same checks catch as for a local
/// daemon.
fn reference_exports(
    name: &str,
    daemon: &Daemon,
    host_withdrawn: bool,
    local: &BTreeMap<String, String>,
    claimed: &mut BTreeMap<String, String>,
    ambiguous: &mut std::collections::BTreeSet<String>,
) -> IndexMap<String, String> {
    let mut exports = IndexMap::new();
    // The hostname goes unrouted when another daemon claimed it, and the URL
    // the daemon declares serves instead.
    let host = daemon.host.as_ref().filter(|_| !host_withdrawn);
    let declared = if host.is_none() {
        urls::declared_url(&daemon.name, &daemon.table)
    } else {
        None
    };
    if daemon.port.is_none() && host.is_none() && declared.is_none() {
        return exports;
    }
    let Some(base) = env_var_base(name) else {
        return exports;
    };
    // A local daemon already owns the variable, and keeps it.
    if let Some(other) = local.get(&base) {
        warn_once!(
            "[daemons] {other} and the reference {name} both map to {base}_PORT; the local daemon keeps it and the reference exports nothing. Rename one of them."
        );
        return exports;
    }
    if let Some(other) = claimed.insert(base.clone(), name.to_string()) {
        warn_once!(
            "[daemons] {other} and {name} both map to {base}_PORT; their names differ only by punctuation, so neither endpoint is exported. Rename one of them."
        );
        ambiguous.insert(format!("{base}_PORT"));
        ambiguous.insert(format!("{base}_URL"));
        return exports;
    }
    if let Some(claim) = daemon.port {
        exports.insert(format!("{base}_PORT"), claim.port.to_string());
    }
    if let Some(url) = host
        .map(|host| urls::proxy_settings().url(host))
        .or(declared)
    {
        exports.insert(format!("{base}_URL"), url);
    }
    exports
}

/// Rewrite short `depends` entries that name a daemon in another namespace,
/// imported or inherited. Pitchfork resolves bare names inside one namespace,
/// so such a dependency only works when it is written out in full.
///
/// A dependency on an import that could not be resolved is dropped rather than
/// written out, because there is no ID to write. Leaving the bare name would
/// register a definition naming a daemon pitchfork cannot resolve; the import
/// failure itself is reported separately, so the reason is not lost.
fn rewrite_depends(
    table: &mut toml::Table,
    imported: &IndexMap<String, String>,
    unresolved: &IndexMap<String, String>,
) -> Result<Option<String>> {
    let Some(depends) = table.get_mut("depends") else {
        return Ok(None);
    };
    // The name the project gave the reference rides along as `as`, so pitchfork
    // can offer the dependency to templates under it: `{{ daemons.search.url }}`
    // rather than the generated namespace. A name outside what `as` accepts
    // keeps the plain ID.
    let rewrite = |value: &mut toml::Value| {
        if let Some(name) = value.as_str()
            && let Some(id) = imported.get(name)
        {
            *value = if name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                toml::Value::Table(toml::Table::from_iter([
                    ("id".to_string(), toml::Value::String(id.clone())),
                    ("as".to_string(), toml::Value::String(name.to_string())),
                ]))
            } else {
                toml::Value::String(id.clone())
            };
        }
    };
    let dangling = |value: &toml::Value| {
        value
            .as_str()
            .filter(|name| unresolved.contains_key(*name))
            .map(str::to_string)
    };
    // A single name becomes a one-element list, the shape every reader of
    // `depends` handles for a rewritten entry.
    if let toml::Value::String(_) = depends {
        *depends = toml::Value::Array(vec![depends.clone()]);
    }
    let (missing, empty) = match depends {
        toml::Value::Array(entries) => {
            if entries.iter().any(|entry| entry.as_str().is_none()) {
                bail!("daemon depends must be a string or an array of strings");
            }
            let missing = entries.iter().find_map(dangling);
            entries.retain(|entry| dangling(entry).is_none());
            entries.iter_mut().for_each(rewrite);
            (missing, entries.is_empty())
        }
        _ => bail!("daemon depends must be a string or an array of strings"),
    };
    // Dropping the last entry leaves nothing to depend on, so drop the key too
    // rather than registering an empty list.
    if empty {
        table.remove("depends");
    }
    Ok(missing)
}

/// The daemon names and qualified IDs a table's `depends` refers to.
fn depends_names(table: &toml::Table) -> Vec<String> {
    let Some(depends) = table.get("depends") else {
        return Vec::new();
    };
    let entries: Vec<&toml::Value> = match depends {
        toml::Value::String(_) => vec![depends],
        toml::Value::Array(entries) => entries.iter().collect(),
        _ => Vec::new(),
    };
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            toml::Value::Table(table) => table.get("id").and_then(toml::Value::as_str),
            other => other.as_str(),
        })
        .map(str::to_string)
        .collect()
}

/// Whether any daemon's `depends` names a dependency, which only a pitchfork
/// that reads `{ id, as }` entries accepts.
pub fn names_dependencies(table: &toml::Table) -> bool {
    table
        .get("depends")
        .and_then(toml::Value::as_array)
        .is_some_and(|entries| entries.iter().any(toml::Value::is_table))
}

/// Replace each `{ id, as }` entry of `depends` with its plain ID, for a
/// pitchfork that predates `as`.
pub fn plain_depends(table: &mut toml::Table) {
    let Some(toml::Value::Array(entries)) = table.get_mut("depends") else {
        return;
    };
    for entry in entries {
        if let toml::Value::Table(named) = entry
            && let Some(id) = named.get("id").and_then(toml::Value::as_str)
        {
            *entry = toml::Value::String(id.to_string());
        }
    }
}

/// A daemon name folded into the stem of a shell variable, or None when it
/// cannot be one.
fn env_var_base(name: &str) -> Option<String> {
    // A shell cannot export a name starting with a digit: `export 9API_PORT=1`
    // is an invalid identifier and would break the whole activation, not just
    // that variable. Such a name was legal before these exports existed, so it
    // keeps working and only goes without the variables.
    //
    // Only a leading digit is disqualifying. Names are letters, digits, `.`,
    // `_` and `-`, and cannot lead with `-`, so every other first character
    // either is a letter or becomes the underscore that `.api` turns into
    // `_API_PORT`, which a shell accepts.
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        warn_once!(
            "[daemons] {name} starts with a digit, so its port and URL cannot be exported as shell variables; rename it to start with a letter to get them"
        );
        return None;
    }
    Some(
        name.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect(),
    )
}

/// Pitchfork's structured `port`, pinned to the port mise already rendered into
/// the daemon's command line and `[env]` exports.
pub fn expected_port(port: u16) -> toml::Value {
    expected_ports(&[port])
}

/// A preset may bind several listeners, so every port it claims is reserved.
pub fn expected_ports(ports: &[u16]) -> toml::Value {
    toml::Value::Table(toml::Table::from_iter([
        (
            "expect".into(),
            toml::Value::Array(
                ports
                    .iter()
                    .map(|port| toml::Value::Integer(i64::from(*port)))
                    .collect(),
            ),
        ),
        ("bump".into(), toml::Value::Boolean(false)),
    ]))
}

type GroupKey = (PathBuf, String);
type GroupDeclarations = IndexMap<GroupKey, (GroupDeclaration, PathBuf, PathBuf)>;

/// Groups are project scoped: every member resolves to a daemon declared under the
/// same project root, so a group can never select daemons outside the project.
fn load_groups(
    set: &mut DaemonSet,
    declarations: GroupDeclarations,
    declared_in: &IndexMap<String, Vec<PathBuf>>,
) -> Result<()> {
    let declares = |root: &Path, name: &str| {
        declared_in
            .get(name)
            .is_some_and(|roots| roots.iter().any(|r| r == root))
    };
    let mut groups: IndexMap<GroupKey, Group> = IndexMap::new();
    for (key, (declaration, source, root)) in declarations {
        let name = key.1.clone();
        validate_name("daemon group", &name)?;
        if declares(&root, &name) {
            bail!("[daemon_groups.{name}] conflicts with the daemon of the same name");
        }
        let members = declaration.members().to_vec();
        if members.is_empty() {
            bail!("[daemon_groups.{name}] requires at least one daemon or group");
        }
        groups.insert(
            key,
            Group {
                name,
                source,
                root,
                members,
                daemons: Vec::new(),
            },
        );
    }
    for key in groups.keys().cloned().collect::<Vec<_>>() {
        let daemons = expand_group(&groups, &key, &declares, &mut Vec::new())?;
        // A group becomes a pitchfork group in this project's generated
        // configuration, and its members are that project's daemons. A daemon
        // reached with `project` belongs to another project and is registered
        // in that project's configuration under its own namespace, so naming it
        // here would produce a group mise expands and the registered one does
        // not. Say so rather than silently dropping the member.
        let group_root = groups[&key].root.clone();
        if let Some(member) = daemons.iter().find(|member| {
            set.imported_in(&group_root, member) && !set.shared_in(&group_root, member)
        }) {
            let name = &groups[&key].name;
            bail!(
                "[daemon_groups.{name}] names {member:?}, which this project reaches with `project`; a group covers the daemons this project declares, so name the imported daemon directly or list it in `depends`"
            );
        }
        groups[&key].daemons = daemons;
    }
    set.groups = groups.into_values().collect();
    Ok(())
}

fn expand_group(
    groups: &IndexMap<GroupKey, Group>,
    key: &GroupKey,
    declares: &impl Fn(&Path, &str) -> bool,
    seen: &mut Vec<String>,
) -> Result<Vec<String>> {
    let name = &key.1;
    if seen.iter().any(|s| s == name) {
        seen.push(name.clone());
        bail!(
            "[daemon_groups.{name}] references itself: {}",
            seen.join(" -> ")
        );
    }
    seen.push(name.clone());
    let group = &groups[key];
    let mut expanded: Vec<String> = Vec::new();
    for member in &group.members {
        // Membership follows what this project declared, so a same-name daemon
        // redefined by a nearer config keeps the group valid. Selection is still
        // per root, so the group only ever reaches this project's own daemons.
        if declares(&group.root, member) {
            if !expanded.contains(member) {
                expanded.push(member.clone());
            }
            continue;
        }
        // Nested members resolve within the declaring project only.
        let nested = (group.root.clone(), member.clone());
        if groups.contains_key(&nested) {
            for daemon in expand_group(groups, &nested, declares, seen)? {
                if !expanded.contains(&daemon) {
                    expanded.push(daemon);
                }
            }
            continue;
        }
        bail!(
            "{}: [daemon_groups.{name}] member {member:?} is not a daemon or group declared for {}",
            group.source.display(),
            group.root.display()
        );
    }
    seen.pop();
    Ok(expanded)
}

/// Remove `init`, accepting one command or an ordered list of them.
fn take_init(table: &mut toml::Table, name: &str) -> Result<Vec<String>> {
    let Some(value) = table.remove("init") else {
        return Ok(vec![]);
    };
    let steps = match value {
        toml::Value::String(step) => vec![step],
        toml::Value::Array(steps) => steps
            .into_iter()
            .map(|step| match step {
                toml::Value::String(step) => Ok(step),
                _ => bail!("[daemons.{name}] init entries must be strings"),
            })
            .collect::<Result<Vec<_>>>()?,
        _ => bail!("[daemons.{name}] init must be a string or an array of strings"),
    };
    if steps.iter().any(|step| step.trim().is_empty()) {
        bail!("[daemons.{name}] init entries must not be empty");
    }
    Ok(steps)
}

fn take_args(table: &mut toml::Table, name: &str) -> Result<Option<Vec<String>>> {
    table
        .remove("args")
        .map(|value| match value {
            toml::Value::Array(args) => args
                .into_iter()
                .map(|arg| match arg {
                    toml::Value::String(arg) => Ok(arg),
                    _ => bail!("[daemons.{name}] args entries must be strings"),
                })
                .collect::<Result<Vec<_>>>(),
            _ => bail!("[daemons.{name}] args must be an array of strings"),
        })
        .transpose()
}

/// The `run` of a `task` daemon: `mise run <task> [-- args]`. Pitchfork starts an
/// argv without a shell, so it works whatever shell is configured, on Windows too.
/// `init` steps are shell commands to chain it onto, so with them it is a command line.
fn task_run(mise: &str, task: &str, args: &[String], after_init: bool) -> toml::Value {
    if after_init {
        // pitchfork's shell is cmd.exe by default on Windows.
        if cfg!(windows) {
            return toml::Value::String(cmd_task_command(mise, task, args));
        }
        let mut run = format!("exec {} run {}", presets::quote(mise), presets::quote(task));
        if !args.is_empty() {
            run.push_str(" --");
            for arg in args {
                run.push(' ');
                run.push_str(&presets::quote(arg));
            }
        }
        return toml::Value::String(run);
    }
    let mut argv = vec![mise.to_string(), "run".to_string(), task.to_string()];
    if !args.is_empty() {
        argv.push("--".to_string());
        argv.extend(args.iter().cloned());
    }
    toml::Value::Array(argv.into_iter().map(toml::Value::String).collect())
}

/// `mise run <task> [-- args]` as cmd.exe reads it: cmd has no `exec` and does not
/// treat `'` as a quote, so the program path is double-quoted and so is any
/// argument that needs it.
fn cmd_task_command(mise: &str, task: &str, args: &[String]) -> String {
    let mut run = format!(
        "{} run {}",
        presets::cmd_program(mise),
        mise_util::path::escape_arg_for_cmd_line(task)
    );
    if !args.is_empty() {
        run.push_str(" --");
        for arg in args {
            run.push(' ');
            run.push_str(&mise_util::path::escape_arg_for_cmd_line(arg));
        }
    }
    run
}

fn take_string(table: &mut toml::Table, key: &str) -> Result<Option<String>> {
    table
        .remove(key)
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| jdx_err::err!("daemon {key} must be a string"))
        })
        .transpose()
}

impl DaemonSet {
    pub fn roots(&self) -> Vec<PathBuf> {
        self.daemons
            .values()
            .map(|d| d.root.clone())
            .collect::<indexmap::IndexSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn for_root(&self, root: &Path) -> Self {
        let mut groups = self.shared_groups(root);
        let own: Vec<Group> = self
            .groups
            .iter()
            .filter(|g| g.root == root && !groups.iter().any(|s| s.name == g.name))
            .cloned()
            .collect();
        groups.extend(own);
        Self {
            daemons: self
                .daemons
                .iter()
                .filter(|(_, d)| d.root == root)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            namespaces: self
                .namespaces
                .iter()
                .filter(|(r, _)| r.as_path() == root)
                .map(|(r, n)| (r.clone(), n.clone()))
                .collect(),
            namespace_dirs: self
                .namespace_dirs
                .iter()
                .filter(|(r, _)| r.as_path() == root)
                .map(|(r, d)| (r.clone(), d.clone()))
                .collect(),
            aliases: self
                .aliases
                .iter()
                .filter(|((r, _), _)| r.as_path() == root)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            import_errors: self.import_errors.clone(),
            shared_errors: self.shared_errors.clone(),
            skipped: self.skipped.clone(),
            references: self
                .references
                .iter()
                // A reference an ancestor declared stays visible, since this
                // root's config inherits the ancestor's `[env]` templates.
                .filter(|((r, _), _)| root.starts_with(r))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            blocked: self.blocked.clone(),
            // Narrowed like `namespaces`, so an imported project's checkout
            // name cannot reach this root's generated file.
            labels: self
                .labels
                .iter()
                .filter(|(r, _)| r.as_path() == root)
                .map(|(r, l)| (r.clone(), l.clone()))
                .collect(),
            groups,
        }
    }

    /// Whether the name `root` reaches is a `main_checkout` daemon.
    fn shared_in(&self, root: &Path, name: &str) -> bool {
        root.ancestors()
            .find_map(|dir| self.references.get(&(dir.to_path_buf(), name.to_string())))
            .is_some_and(|reference| reference.main_checkout)
    }

    /// Whether the main checkout runs this daemon for a linked worktree that
    /// declares it with `main_checkout = true`.
    pub fn is_shared(&self, daemon: &Daemon) -> bool {
        self.references.values().any(|reference| {
            reference.main_checkout
                && self
                    .daemons
                    .get(&reference.key)
                    .is_some_and(|d| d.name == daemon.name && d.root == daemon.root)
        })
    }

    /// Whether `root` is a main checkout running a daemon for a linked
    /// worktree of this set. This set's view of that root is then partial: what
    /// the worktree redeclares for itself is missing from it.
    pub fn runs_shared(&self, root: &Path) -> bool {
        self.daemons
            .values()
            .any(|daemon| daemon.root == root && self.is_shared(daemon))
    }

    /// The groups of the worktree asking, as they apply to a main checkout it
    /// shares daemons with. Selection is per root, so without them
    /// `start <group>` would miss the shared members, and a bare `start` would
    /// ignore a `default` group. A worktree nested inside its main checkout also
    /// loads that checkout's groups, so the nearest group of a name wins.
    fn shared_groups(&self, root: &Path) -> Vec<Group> {
        let shared: Vec<(&Path, &str, &Daemon)> = self
            .references
            .iter()
            .filter(|(_, reference)| reference.main_checkout)
            .filter_map(|((declared_in, name), reference)| {
                let daemon = self.daemons.get(&reference.key)?;
                (daemon.root == root).then_some((declared_in.as_path(), name.as_str(), daemon))
            })
            .collect();
        let mut nearest: IndexMap<&str, &Group> = IndexMap::new();
        for group in &self.groups {
            if !shared
                .iter()
                .any(|(declared_in, ..)| declared_in.starts_with(&group.root))
            {
                continue;
            }
            let found = nearest.entry(group.name.as_str()).or_insert(group);
            if group.root.starts_with(&found.root) {
                *found = group;
            }
        }
        nearest
            .into_values()
            .map(|group| Group {
                root: root.to_path_buf(),
                // The shared members, and any of the main checkout's daemons
                // that a nested worktree inherits rather than redeclares.
                daemons: self
                    .daemons
                    .values()
                    .filter(|d| d.root == root)
                    .filter(|d| {
                        group.daemons.iter().any(|member| {
                            shared
                                .iter()
                                .any(|(_, name, daemon)| member == name && daemon.name == d.name)
                                || (!d.imported && *member == d.name)
                        })
                    })
                    .map(|d| d.name.clone())
                    .collect(),
                ..group.clone()
            })
            .collect()
    }

    /// The group named `name`. Call on a root-scoped set, where names are unique.
    pub fn group(&self, name: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.name == name)
    }

    /// Daemon names a declared group expands to, or None when `name` is not a group.
    pub fn expand(&self, name: &str) -> Option<&[String]> {
        self.group(name).map(|g| g.daemons.as_slice())
    }

    /// Resolve a local declaration or import alias to its qualified ID.
    /// A local name must not also select a same-named daemon from another root.
    pub fn resolve_alias(&self, name: &str) -> String {
        self.imported_as(name)
            .map(str::to_string)
            .or_else(|| {
                let daemon = self.daemons.get(name)?;
                let namespace = self.namespace_for(&daemon.root)?;
                Some(format!("{namespace}/{}", daemon.name))
            })
            .unwrap_or_else(|| name.to_string())
    }

    /// The qualified ID a name refers to when some project in this set imported
    /// a daemon under it. Callers holding a root-scoped set ask about that
    /// project alone, which is the question worth asking.
    pub(crate) fn imported_as(&self, name: &str) -> Option<&str> {
        self.aliases
            .iter()
            .find(|((_, key), _)| key == name)
            .map(|(_, id)| id.as_str())
    }

    /// What a bare name means to a project.
    ///
    /// A project inherits its ancestors' daemons and groups and may redefine
    /// them, so the nearest declaration wins. Within one project the two cannot
    /// collide: a group conflicting with a daemon of the same name there is
    /// rejected when configuration loads.
    pub fn resolve_bare(&self, root: &Path, name: &str) -> Option<BareName<'_>> {
        for ancestor in root.ancestors() {
            // A daemon declared here claims the word, so the walk stops: an
            // ancestor's group of the same name does not reach past a nearer
            // project's daemon, and neither does one in an unrelated project.
            if self
                .daemons
                .values()
                .any(|d| !d.imported && d.root == ancestor && d.name == name)
            {
                return Some(BareName::Daemon);
            }
            if self
                .groups
                .iter()
                .any(|g| g.root == ancestor && g.name == name)
            {
                return Some(BareName::Group);
            }
            let key = (ancestor.to_path_buf(), name.to_string());
            if let Some(id) = self.aliases.get(&key) {
                return Some(BareName::Import(id.as_str()));
            }
            if let Some(err) = self.import_errors.get(&key) {
                return Some(BareName::Unresolved(err.as_str()));
            }
        }
        None
    }

    /// Whether `root` reaches an import under this name, its own or inherited.
    pub(crate) fn imported_in(&self, root: &Path, name: &str) -> bool {
        matches!(self.resolve_bare(root, name), Some(BareName::Import(_)))
    }

    /// The pitchfork namespace for a project root, when this set declares daemons for it.
    pub fn namespace_for(&self, root: &Path) -> Option<&str> {
        self.namespaces.get(root).map(String::as_str)
    }

    /// The subset of this set that another set also names.
    ///
    /// Only for deciding what this invocation may act on or show. Never pass the
    /// result to `prepare`: a root's generated pitchfork config is rewritten
    /// whole, so registering a reduced set deletes that project's other daemons.
    pub fn restricted_to(&self, requested: &Self) -> Self {
        Self {
            daemons: self
                .daemons
                .iter()
                // Match the root too. A name alone is only unique within one
                // project, and nothing here promises both sets hold just one.
                .filter_map(|(k, v)| {
                    let asked = requested
                        .daemons
                        .values()
                        .find(|r| r.name == v.name && r.root == v.root)?;
                    let mut daemon = v.clone();
                    // The declaring project settled what is registered; the
                    // project asking settles what it advertises. It sees the
                    // other projects this one imports from, so it alone can
                    // tell that two of them claim one hostname and the proxy
                    // serves neither. Showing a URL from the narrower view
                    // would offer an endpoint that answers for no one.
                    if asked.host.is_none() {
                        daemon.withdraw_host();
                    }
                    Some((k.clone(), daemon))
                })
                .collect(),
            namespaces: self.namespaces.clone(),
            namespace_dirs: self.namespace_dirs.clone(),
            aliases: self.aliases.clone(),
            import_errors: self.import_errors.clone(),
            shared_errors: self.shared_errors.clone(),
            skipped: self.skipped.clone(),
            references: self.references.clone(),
            blocked: self.blocked.clone(),
            labels: self.labels.clone(),
            groups: self.groups.clone(),
        }
    }

    /// The daemons these names select, together with their dependency closure.
    /// Bare dependencies resolve within the declaring daemon's namespace;
    /// qualified dependencies can select another loaded project's daemon.
    pub fn with_dependencies(&self, names: &[String]) -> Self {
        let qualified = |d: &Daemon| match self.namespace_for(&d.root) {
            Some(namespace) => format!("{namespace}/{}", d.name),
            None => d.name.clone(),
        };
        let by_id: IndexMap<_, _> = self.daemons.values().map(|d| (qualified(d), d)).collect();
        let mut keep: indexmap::IndexSet<String> = by_id
            .iter()
            .filter(|(id, daemon)| {
                names.iter().any(|name| {
                    name == *id
                        // A bare name means the daemon that key refers to, not
                        // every daemon that happens to carry it: another project
                        // can have one of its own with the same name.
                        || self.daemons.get(name).is_some_and(|exact| {
                            exact.name == daemon.name && exact.root == daemon.root
                        })
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut queue: Vec<String> = keep.iter().cloned().collect();
        while let Some(id) = queue.pop() {
            let Some(daemon) = by_id.get(&id) else {
                continue;
            };
            for dependency in depends_names(&daemon.table) {
                let dependency = if dependency.contains('/') {
                    dependency
                } else if let Some(namespace) = self.namespace_for(&daemon.root) {
                    format!("{namespace}/{dependency}")
                } else {
                    dependency
                };
                if by_id.contains_key(&dependency) && keep.insert(dependency.clone()) {
                    queue.push(dependency);
                }
            }
        }
        Self {
            daemons: self
                .daemons
                .iter()
                .filter(|(_, d)| keep.contains(&qualified(d)))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            namespaces: self.namespaces.clone(),
            namespace_dirs: self.namespace_dirs.clone(),
            aliases: self.aliases.clone(),
            import_errors: self.import_errors.clone(),
            shared_errors: self.shared_errors.clone(),
            skipped: self.skipped.clone(),
            references: self.references.clone(),
            blocked: self.blocked.clone(),
            labels: self.labels.clone(),
            groups: self.groups.clone(),
        }
    }

    /// Whether this set holds that exact daemon, matched by owning project and
    /// name. A name alone is unique only within one project, so two projects can
    /// each have an `api` and only one of them is the daemon in question.
    pub fn contains(&self, daemon: &Daemon) -> bool {
        self.daemons
            .values()
            .any(|d| d.name == daemon.name && d.root == daemon.root)
    }

    /// Look a daemon up by the name it carries inside its own project. Imported
    /// daemons are keyed by qualified ID, so the map key is not always the name.
    pub fn find(&self, name: &str) -> Option<&Daemon> {
        self.daemons.values().find(|d| d.name == name)
    }

    /// The daemons pitchfork starts when a shell joins this project's session,
    /// together with everything they depend on. `auto` is passed through to the
    /// generated configuration and pitchfork acts on it, so mise mirrors the
    /// rule here to check a start it is about to hand over.
    pub fn auto_starting(&self) -> Self {
        let names: Vec<String> = self
            .daemons
            .iter()
            .filter(|(_, d)| d.auto_starts())
            .map(|(key, _)| key.clone())
            .collect();
        self.with_dependencies(&names)
    }

    pub fn auto(&self) -> bool {
        self.daemons.values().any(|d| {
            d.table
                .get("auto")
                .and_then(toml::Value::as_array)
                .is_some_and(|a| !a.is_empty())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn files(entries: &[(&str, &str)]) -> ConfigMap {
        entries
            .iter()
            .map(|(path, body)| {
                let path = PathBuf::from(path);
                let cf: Arc<dyn host::ConfigFileView> =
                    Arc::new(crate::test_host::DeclaredFile::parse(body, &path).unwrap());
                (path, cf)
            })
            .collect()
    }

    #[test]
    fn scoped_loads_see_the_templates_of_their_own_project_and_parents() {
        // A sibling config of the current project that is not itself being read.
        let available = files(&[
            (
                "/project/mise.local.toml",
                "[daemon_templates.base]\nrun = 'local'\n",
            ),
            ("/project/mise.toml", "[daemons.web]\nextends = 'base'\n"),
        ]);
        let scoped: ConfigMap = available
            .iter()
            .filter(|(path, _)| path.ends_with("mise.toml"))
            .map(|(path, cf)| (path.clone(), cf.clone()))
            .collect();
        let set = load_among(&scoped, &available).unwrap();
        assert!(
            set.daemons["web"].table["run"]
                .as_str()
                .unwrap()
                .contains("local")
        );

        // Another project's tracked config, read with nothing of its own loaded.
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            dir.path().join("mise.toml"),
            "[daemon_templates.base]\nrun = 'parent'\n",
        )
        .unwrap();
        let path = app.join("mise.toml");
        let tracked = files(&[(path.to_str().unwrap(), "[daemons.web]\nextends = 'base'\n")]);
        assert!(load_among(&tracked, &ConfigMap::new()).is_err());
        crate::test_host::trust(dir.path());
        let set = load_among(&tracked, &ConfigMap::new()).unwrap();
        assert!(
            set.daemons["web"].table["run"]
                .as_str()
                .unwrap()
                .contains("parent")
        );
    }

    #[test]
    fn preset_run_override_keeps_initialization() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\nrun = 'echo starting && exec postgres -D /data'\n",
        )]);
        let set = load(&config).unwrap();
        let run = set.daemons["db"].table["run"].as_str().unwrap();
        assert!(run.contains("daemons __init"));
        assert!(run.ends_with("&& echo starting && exec postgres -D /data"));
        let invalid = files(&[(
            "/project/mise.toml",
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\nrun = 42\n",
        )]);
        assert!(load(&invalid).is_err());
    }

    #[test]
    fn preset_tool_override_is_used_and_not_forwarded() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.cache]\npreset = 'redis'\nversion = '8'\ntool = 'github:example/redis'\n",
        )]);
        let set = load(&config).unwrap();
        assert_eq!(
            set.daemons["cache"].tool.as_ref().unwrap().0,
            "github:example/redis"
        );
        assert!(!set.daemons["cache"].table.contains_key("tool"));
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.cache]\npreset = 'redis'\nversion = '8'\ntool = 42\n",
        )]);
        assert!(
            load(&config)
                .unwrap_err()
                .to_string()
                .contains("tool must be a string")
        );
    }

    #[test]
    fn argv_probes_stay_argv_inside_the_tool_environment() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\ntask = 'dev'\nready_cmd = ['pg_isready', '-d', 'my db']\nhealth_cmd = { run = ['curl', '-f', 'http://127.0.0.1'], interval = '2s' }\n",
        )]);
        let set = load(&config).unwrap();
        let table = &set.daemons["api"].table;
        let mise = mise_util::env::MISE_BIN.to_string_lossy().into_owned();
        let argv = |args: &[&str]| {
            toml::Value::Array(
                [mise.as_str(), "x", "--"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .map(|arg| toml::Value::String(arg.into()))
                    .collect(),
            )
        };
        assert_eq!(table["ready_cmd"], argv(&["pg_isready", "-d", "my db"]));
        assert_eq!(
            table["health_cmd"]["run"],
            argv(&["curl", "-f", "http://127.0.0.1"])
        );
        assert_eq!(table["health_cmd"]["interval"].as_str(), Some("2s"));
    }

    #[test]
    fn task_probe_environment_respects_explicit_opt_out() {
        for opt_out in [false, true] {
            let source = format!(
                "[daemons.api]\ntask = 'dev'\nready_cmd = 'echo ready'\nhealth_cmd = {{ run = 'echo {{{{ env.FOO }}}}', interval = '2s' }}\n{}",
                if opt_out { "mise = false\n" } else { "" }
            );
            let config = files(&[("/project/mise.toml", &source)]);
            let set = load(&config).unwrap();
            let table = &set.daemons["api"].table;
            let expected = if opt_out {
                "echo ready".to_string()
            } else {
                presets::in_tool_env("echo ready")
            };
            assert_eq!(table["ready_cmd"].as_str(), Some(expected.as_str()));
            let expected = if opt_out {
                "echo {{ env.FOO }}".to_string()
            } else {
                presets::in_tool_env("echo {{ env.FOO }}")
            };
            assert_eq!(table["health_cmd"]["run"].as_str(), Some(expected.as_str()));
            assert_eq!(table["health_cmd"]["interval"].as_str(), Some("2s"));
        }
    }

    #[test]
    fn task_daemons_run_mise_without_a_mise_wrapper() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.core]\ntask = 'dev:core'\nargs = ['--port', \"it's 3000\"]\nready_port = 3000\n",
        )]);
        let set = load(&config).unwrap();
        let daemon = &set.daemons["core"];
        let mise = mise_util::env::MISE_BIN.to_string_lossy().into_owned();
        let argv = |args: &[&str]| {
            toml::Value::Array(
                std::iter::once(mise.as_str())
                    .chain(args.iter().copied())
                    .map(|arg| toml::Value::String(arg.into()))
                    .collect(),
            )
        };
        // An argv, which pitchfork starts without a shell: arguments reach the
        // task unquoted, on Windows as well as Unix.
        assert_eq!(
            daemon.table["run"],
            argv(&["run", "dev:core", "--", "--port", "it's 3000"])
        );
        // The task keeps its own `depends`; a marker in the daemon environment
        // is what stops the nested run from starting this daemon again.
        assert_eq!(daemon.table["env"][DAEMON_TASK_MARKER].as_str(), Some("1"));
        // mise is the entry point already, so pitchfork must not re-enter it.
        assert_eq!(daemon.table["mise"].as_bool(), Some(false));
        assert_eq!(daemon.task.as_deref(), Some("dev:core"));
        // Task plumbing stays in mise; pitchfork only sees its own keys.
        assert!(!daemon.table.contains_key("task"));
        assert!(!daemon.table.contains_key("args"));
        assert_eq!(daemon.table["ready_port"].as_integer(), Some(3000));
        // A task daemon with no args does not emit a dangling separator.
        let config = files(&[("/project/mise.toml", "[daemons.core]\ntask = 'dev'\n")]);
        assert_eq!(
            load(&config).unwrap().daemons["core"].table["run"],
            argv(&["run", "dev"])
        );
    }

    #[test]
    fn a_task_after_init_is_a_command_line_cmd_can_read() {
        let mise = r"C:\Program Files\mise\mise.exe";
        assert_eq!(
            cmd_task_command(mise, "dev:core", &[]),
            r#""C:\Program Files\mise\mise.exe" run dev:core"#
        );
        // Arguments cmd would split or interpret are double-quoted; `'` is not a quote there.
        let args = ["--port".to_string(), "it's 3000".into(), "a&b".into()];
        assert_eq!(
            cmd_task_command(mise, "dev", &args),
            r#""C:\Program Files\mise\mise.exe" run dev -- --port "it's 3000" "a&b""#
        );
        // A quote inside an argument must not end cmd's quoting, and `%VAR%` is not expanded.
        let args = [r#"a" & echo x & "b"#.to_string(), "%APPDATA%".into()];
        assert_eq!(
            cmd_task_command(mise, "dev", &args),
            r#""C:\Program Files\mise\mise.exe" run dev -- ^"a\^" ^& echo x ^& \^"b^" ^%APPDATA^%"#
        );
        // A `%` in the path itself is kept out of cmd's expansion as well.
        assert_eq!(
            cmd_task_command(r"C:\Users\%TEMP% x\mise.exe", "dev", &[]),
            r#""C:\Users\"^%"TEMP"^%" x\mise.exe" run dev"#
        );
    }

    #[test]
    fn conflicting_daemon_process_declarations_are_rejected() {
        for body in [
            "[daemons.core]\ntask = 'dev'\nrun = 'server'\n",
            "[daemons.core]\npreset = 'postgres'\nversion = '18'\ntask = 'dev'\n",
            "[daemons.core]\nargs = ['--port']\nrun = 'server'\n",
            "[daemons.core]\ntask = ''\n",
            "[daemons.core]\nready_port = 3000\n",
        ] {
            assert!(
                load(&files(&[("/project/mise.toml", body)])).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn conflict_errors_name_the_key_that_is_set() {
        // `args` without `task` is a different mistake from `preset` with
        // `task`, so the message must not blame a key the user never wrote.
        let err = load(&files(&[(
            "/project/mise.toml",
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\nargs = ['--flag']\n",
        )]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("args requires task"), "{err}");
        let err = load(&files(&[(
            "/project/mise.toml",
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\ntask = 'dev'\n",
        )]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("cannot combine preset with task"), "{err}");
    }

    #[test]
    fn init_steps_run_before_the_long_running_process() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\ninit = ['npm ci', 'npm run migrate']\nrun = 'exec npm start'\n",
        )]);
        let set = load(&config).unwrap();
        assert_eq!(
            set.daemons["api"].table["run"].as_str(),
            Some("npm ci && npm run migrate && exec npm start")
        );
        // A single string is the same as a one-entry list.
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\ninit = 'npm ci'\nrun = 'exec npm start'\n",
        )]);
        assert_eq!(
            load(&config).unwrap().daemons["api"].table["run"].as_str(),
            Some("npm ci && exec npm start")
        );
        // Preset initialization still comes first, before user setup.
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\ninit = 'echo ready'\n",
        )]);
        let run = load(&config).unwrap().daemons["db"].table["run"]
            .as_str()
            .unwrap()
            .to_string();
        let init = run.find(" daemons __init ").unwrap();
        assert!(init < run.find("echo ready").unwrap());
        // cmd.exe has no `exec`, so on Windows the server follows the steps directly.
        let server = if cfg!(windows) {
            "&& echo ready && postgres "
        } else {
            "&& echo ready && exec "
        };
        assert!(run.contains(server), "{run}");
        // A task daemon with init keeps pitchfork's `mise x` wrapper, so the
        // steps and the task share one shell that has the project's tools.
        let wrapped = files(&[(
            "/project/mise.toml",
            "[daemons.core]\ntask = 'dev'\ninit = ['npm ci', 'npm run migrate']\n",
        )]);
        let daemon = &load(&wrapped).unwrap().daemons["core"];
        let run = daemon.table["run"].as_str().unwrap().to_string();
        let mise = mise_util::env::MISE_BIN.to_string_lossy();
        // cmd.exe, pitchfork's shell on Windows, has no `exec` and no `'` quoting.
        let task = if cfg!(windows) {
            format!("\"{mise}\" run dev")
        } else {
            format!("exec {} run 'dev'", presets::quote(&mise))
        };
        assert_eq!(run, format!("npm ci && npm run migrate && {task}"));
        assert_eq!(daemon.table["mise"].as_bool(), Some(true));
        // An explicit `mise` value stays the user's call.
        let explicit = files(&[(
            "/project/mise.toml",
            "[daemons.core]\ntask = 'dev'\ninit = 'npm ci'\nmise = false\n",
        )]);
        assert_eq!(
            load(&explicit).unwrap().daemons["core"].table["mise"].as_bool(),
            Some(false)
        );
        // `init` is consumed by mise and never reaches pitchfork.
        assert!(
            !load(&config).unwrap().daemons["db"]
                .table
                .contains_key("init")
        );
        for body in [
            "[daemons.api]\ninit = 1\nrun = 'server'\n",
            "[daemons.api]\ninit = [1]\nrun = 'server'\n",
            "[daemons.api]\ninit = ' '\nrun = 'server'\n",
        ] {
            assert!(
                load(&files(&[("/project/mise.toml", body)])).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn custom_daemons_accept_integer_ports() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'server'\nport = 3000\n",
        )]);
        let set = load(&config).unwrap();
        assert_eq!(
            set.daemons["api"].table["port"]["expect"][0].as_integer(),
            Some(3000)
        );
    }

    #[test]
    #[cfg(unix)]
    fn container_daemons_are_custom_daemons_with_a_generated_run() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.crdb]\nimage = 'cockroachdb/cockroach:v25.1.0'\ncommand = 'start-single-node --insecure'\nport = { auto = true, base = 26257 }\nports.http = { container = 8080, auto = true, base = 27000 }\nready_cmd = '{{ runtime }} exec {{ container }} true'\nenv = { A = 'b' }\n",
        )]);
        let daemon = &load(&config).unwrap().daemons["crdb"];
        let table = &daemon.table;
        let run = table["run"].as_str().unwrap();
        assert!(run.contains("-p 127.0.0.1:26257:26257"), "{run}");
        assert!(run.contains("-p 127.0.0.1:27000:8080"), "{run}");
        assert!(run.contains(" -e A "), "{run}");
        assert!(run.contains("start-single-node --insecure"), "{run}");
        assert!(run.contains("name='mise-project-"), "{run}");
        // Reserved with pitchfork, and exported like a preset's ports.
        assert_eq!(table["port"]["expect"][0].as_integer(), Some(26257));
        assert_eq!(table["port"]["expect"][1].as_integer(), Some(27000));
        assert_eq!(daemon.exports["CRDB_PORT"], "26257");
        assert_eq!(daemon.exports["CRDB_HTTP_PORT"], "27000");
        // Container keys never reach pitchfork, and the probe knows the container.
        for key in ["image", "command", "ports", "runtime", "volumes"] {
            assert!(!table.contains_key(key), "{key}");
        }
        let ready = table["ready_cmd"].as_str().unwrap();
        assert!(ready.contains(" exec mise-project-"), "{ready}");
        assert_eq!(table["mise"].as_bool(), Some(true));
        // pitchfork waits longer than the runtime's own grace period before SIGKILL.
        assert_eq!(table["stop_signal"]["signal"].as_str(), Some("SIGTERM"));
        assert_eq!(table["stop_signal"]["timeout"].as_str(), Some("15s"));
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.db]\nimage = 'x'\nstop_signal = 'SIGINT'\n",
        )]);
        let set = load(&config).unwrap();
        assert_eq!(
            set.daemons["db"].table["stop_signal"].as_str(),
            Some("SIGINT")
        );
    }

    #[test]
    fn a_worktree_slot_that_lands_on_the_primarys_other_port_is_found() {
        let named = |app: u16, db: u16| {
            IndexMap::from([
                (
                    "app".to_string(),
                    PortClaim {
                        port: app,
                        base: 5173,
                        stride: 1,
                    },
                ),
                (
                    "db".to_string(),
                    PortClaim {
                        port: db,
                        base: 5432,
                        stride: 1,
                    },
                ),
            ])
        };
        // Slot 259: the app moves from 5173 to 5432, the primary's database port.
        assert_eq!(
            primary_collisions(259, None, &named(5432, 5691)),
            vec![("ports.app".to_string(), 5432, "ports.db".to_string())]
        );
        // Another slot is clear, and so is the primary checkout itself.
        assert!(primary_collisions(116, None, &named(5289, 5548)).is_empty());
        assert!(primary_collisions(0, None, &named(5173, 5432)).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn a_templated_image_that_init_checks_is_the_one_run_starts() {
        let daemon = |init: &str| {
            let text = format!("[daemons.db]\nimage = '{{{{ vars.img }}}}'\nport = 5432\n{init}");
            let set = load(&files(&[("/project/mise.toml", &text)])).unwrap();
            set.daemons["db"].table["run"].as_str().unwrap().to_string()
        };
        let run = daemon("init = 'docker pull {{ image }}'");
        assert!(run.contains("{{ __mise_image | quote }}"), "{run}");
        assert!(!run.contains("'{{ vars.img }}'"), "{run}");
        // With nothing to check, run reads the template as before.
        let run = daemon("");
        assert!(run.contains("'{{ vars.img }}'"), "{run}");

        let text = "[daemons.db]\nimage = 'x'\nports.__mise_image = 8080\n";
        assert!(load(&files(&[("/project/mise.toml", text)])).is_err());
    }

    #[test]
    fn container_named_ports_take_part_in_collision_checks() {
        let two = |second: &str| {
            format!(
                "[daemons.a]\nimage = 'x'\nports.http = {{ container = 80, auto = true, base = 27000 }}\n[daemons.b]\nimage = 'x'\n{second}"
            )
        };
        let err = load(&files(&[(
            "/project/mise.toml",
            &two("ports.http = { container = 80, auto = true, base = 27000 }\n"),
        )]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("both use port 27000"), "{err}");
        // A different base is fine.
        load(&files(&[(
            "/project/mise.toml",
            &two("ports.http = { container = 80, auto = true, base = 27100 }\n"),
        )]))
        .unwrap();
    }

    #[test]
    fn container_fixed_ports_are_checked_against_siblings_and_exports() {
        let err = load(&files(&[(
            "/project/mise.toml",
            "[daemons.a]\nrun = 'x'\nport = 5000\n[daemons.b]\nimage = 'x'\nports.http = 5000\n",
        )]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("both use port 5000"), "{err}");
        // `api`'s `http` port and `api-http`'s own port would both be API_HTTP_PORT.
        let set = load(&files(&[(
            "/project/mise.toml",
            "[daemons.api]\nimage = 'x'\nports.http = 8080\n[daemons.api-http]\nrun = 'x'\nport = 3000\n",
        )]))
        .unwrap();
        for daemon in set.daemons.values() {
            assert!(
                !daemon.exports.contains_key("API_HTTP_PORT"),
                "{}",
                daemon.name
            );
        }
    }

    #[test]
    fn container_daemons_do_not_combine_with_other_forms() {
        for body in [
            "[daemons.db]\nimage = 'x'\nrun = 'y'\n",
            "[daemons.db]\nimage = 'x'\ntask = 'y'\n",
            "[daemons.db]\nimage = 'x'\npreset = 'postgres'\nversion = '18'\n",
            "[daemons.db]\nrun = 'y'\nvolumes = ['a:b']\n",
            "[daemons.db]\nimage = 'x'\nport = 'auto'\n",
            "[daemons.db]\nimage = 'x'\nport = { expect = [1] }\n",
        ] {
            assert!(
                load(&files(&[("/project/mise.toml", body)])).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn container_daemons_get_their_own_ports_and_name_per_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("project");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        std::fs::write(primary.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let worktree = |name: &str| {
            let private = primary.join(".git").join("worktrees").join(name);
            std::fs::create_dir_all(&private).unwrap();
            std::fs::write(private.join("commondir"), "../..\n").unwrap();
            let root = tmp.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join(".git"),
                format!("gitdir: {}\n", private.display()),
            )
            .unwrap();
            root
        };
        let body = "[daemons.db]\nimage = 'postgres:18'\nport = { auto = true, base = 5432 }\nports.admin = { container = 9000, auto = true, base = 9000 }\n";
        let load_in = |root: &Path| {
            let path = root.join("mise.toml");
            let set = load(&files(&[(path.to_str().unwrap(), body)])).unwrap();
            set.daemons["db"].clone()
        };
        let main = load_in(&primary);
        assert_eq!(main.exports["DB_PORT"], "5432");
        assert_eq!(main.exports["DB_ADMIN_PORT"], "9000");
        let (a, b) = (worktree("wt-a"), worktree("wt-b"));
        let (da, db) = (load_in(&a), load_in(&b));
        let name = |d: &Daemon| {
            let run = d.table["run"].as_str().unwrap();
            run.lines()
                .find(|l| l.starts_with("name="))
                .unwrap()
                .to_string()
        };
        // A worktree's name carries its own root, so two checkouts never share a container.
        assert_ne!(name(&main), name(&da));
        assert_ne!(name(&da), name(&db));
        for d in [&da, &db] {
            let port: u16 = d.exports["DB_PORT"].parse().unwrap();
            let admin: u16 = d.exports["DB_ADMIN_PORT"].parse().unwrap();
            assert!(port > 5432 && admin > 9000);
            // The named port shares the primary's slot.
            assert_eq!(port - 5432, admin - 9000);
        }
    }

    /// A project whose daemons another project can import. The filename has to
    /// be one this build actually looks for; unit tests override the list.
    fn referenced_project(dir: &Path, body: &str) -> PathBuf {
        let path = untrusted_project(dir, body);
        // Importing requires trust that already exists. These fixtures stand in
        // for projects the developer has reviewed and trusted.
        crate::test_host::trust(dir);
        path
    }

    /// Every test that imports takes the settings lock. The paranoid-mode test
    /// changes a global setting, and under `paranoid` a fixture's directory-level
    /// trust no longer covers its config file, so an overlapping import would fail.
    fn import_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::test_host::IMPORT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What a reference exports, by the name the project gave it.
    fn reference<'a>(set: &'a DaemonSet, name: &str) -> &'a Reference {
        set.references
            .iter()
            .find(|((_, key), _)| key == name)
            .map(|(_, reference)| reference)
            .unwrap_or_else(|| panic!("no reference named {name}"))
    }

    /// The recorded failure for an import, by the name the project gave it.
    fn failure(set: &DaemonSet, name: &str) -> String {
        set.import_errors
            .iter()
            .find(|((_, key), _)| key == name)
            .map(|(_, err)| err.clone())
            .unwrap_or_else(|| panic!("no import failure recorded for {name:?}"))
    }

    /// A referenced project the developer has never trusted.
    fn untrusted_project(dir: &Path, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("mise.toml");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn referenced_daemon_may_be_renamed_locally() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(&mirror, "[daemons.worker]\nrun = 'exec worker'\n");
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.pipeline]\nproject = {}\nname = 'worker'\n",
                toml::Value::String(mirror.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        let daemon = set.daemons.values().next().unwrap();
        assert_eq!(daemon.name, "worker");
        assert!(daemon.imported);
        // The key this project chose still selects it on the command line.
        assert_eq!(
            set.resolve_alias("pipeline"),
            format!("{}/worker", set.namespace_for(&daemon.root).unwrap())
        );
        assert_eq!(set.resolve_alias("other"), "other");
    }

    #[test]
    fn missing_referenced_projects_name_the_path_and_the_setting() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let source = app.join("mise.toml");
        let config = files(&[(
            source.to_str().unwrap(),
            "[daemons.worker]\nproject = '../mirror-pipeline'\n",
        )]);
        let err = failure(&load(&config).unwrap(), "worker");
        assert!(err.contains(&tmp.path().join("mirror-pipeline").display().to_string()));
        assert!(err.contains("[daemons.worker].project"));

        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let config = files(&[(
            source.to_str().unwrap(),
            "[daemons.worker]\nproject = '../empty'\n",
        )]);
        assert!(failure(&load(&config).unwrap(), "worker").contains("mise configuration"));

        referenced_project(
            &tmp.path().join("other"),
            "[daemons.build]\nrun = 'exec build'\n",
        );
        let config = files(&[(
            source.to_str().unwrap(),
            "[daemons.worker]\nproject = '../other'\n",
        )]);
        let err = failure(&load(&config).unwrap(), "worker");
        assert!(err.contains("[daemons.worker]"), "{err}");
        assert!(err.contains("build"), "{err}");
    }

    #[test]
    fn roots_that_inherit_a_namespace_register_the_directory_declaring_it() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        let (api, own) = (repo.join("apps/api"), repo.join("apps/own"));
        std::fs::create_dir_all(&api).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        let config = files(&[
            (
                own.join("mise.toml").to_str().unwrap(),
                "[daemons_settings]\nnamespace = 'own'\n[daemons.job]\nrun = 'exec job'\n",
            ),
            (
                api.join("mise.toml").to_str().unwrap(),
                "[daemons.api]\nrun = 'exec api'\n",
            ),
            (
                repo.join("mise.toml").to_str().unwrap(),
                "[daemons_settings]\nnamespace = 'shop'\n[daemons.db]\nrun = 'exec db'\n",
            ),
        ]);
        let set = load(&config).unwrap();
        assert_eq!(set.namespace_dirs.get(&api), Some(&repo));
        // The declaring root and a root with its own namespace register
        // themselves.
        assert_eq!(set.namespace_dirs.get(&repo), None);
        assert_eq!(set.namespace_dirs.get(&own), None);
        assert_eq!(set.for_root(&api).namespace_dirs.get(&api), Some(&repo));
    }

    #[test]
    fn referenced_projects_inherit_daemons_and_namespaces_from_parent_configs() {
        let _serial = import_lock();
        // The referenced root is reloaded through its whole hierarchy when its
        // daemons are prepared, so discovery has to agree with that.
        let tmp = tempfile::tempdir().unwrap();
        let group = tmp.path().join("group");
        referenced_project(
            &group,
            "[daemons_settings]\nnamespace = 'shared'\n[daemons.worker]\nrun = 'exec worker'\n",
        );
        let mirror = group.join("mirror-pipeline");
        std::fs::create_dir_all(&mirror).unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.worker]\nproject = {}\n",
                toml::Value::String(mirror.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        // Both the daemon and the namespace come from the parent config.
        let daemon = &set.daemons["shared/worker"];
        assert!(daemon.imported);
        assert_eq!(daemon.root, group.canonicalize().unwrap());
        assert_eq!(
            set.namespace_for(&group.canonicalize().unwrap()),
            Some("shared")
        );
    }

    #[test]
    fn global_daemon_settings_do_not_capture_every_project() {
        // A global config's root is the home directory, so honouring a namespace
        // there would give every project on the machine the same one.
        let tmp = tempfile::tempdir().unwrap();
        let global = host::global_config_path();
        let config = files(&[
            (
                global.to_str().unwrap(),
                "[daemons_settings]\nnamespace = 'everything'\n",
            ),
            (
                tmp.path().join("app").join("mise.toml").to_str().unwrap(),
                "[daemons.api]\nrun = 'exec api'\n",
            ),
        ]);
        let set = load(&config).unwrap();
        let root = set.daemons["api"].root.clone();
        assert_ne!(set.namespace_for(&root), Some("everything"));
        assert_eq!(
            set.namespace_for(&root),
            Some(runtime::namespace(&root).unwrap().as_str())
        );
    }

    #[test]
    fn two_imports_cannot_claim_one_daemon_id() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["one", "two"] {
            referenced_project(
                &tmp.path().join(dir),
                "[daemons_settings]\nnamespace = 'shared'\n[daemons.worker]\nrun = 'exec worker'\n",
            );
        }
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.first]\nproject = '../one'\nname = 'worker'\n[daemons.second]\nproject = '../two'\nname = 'worker'\n",
        )]);
        let err = load(&config).unwrap_err().to_string();
        assert!(err.contains("shared/worker"), "{err}");
        assert!(err.contains("share a namespace"), "{err}");
    }

    #[test]
    fn depends_entries_must_be_strings() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'exec api'\ndepends = ['db', 3]\n",
        )]);
        assert!(
            load(&config)
                .unwrap_err()
                .to_string()
                .contains("array of strings")
        );
    }

    #[test]
    fn selecting_a_daemon_includes_what_it_depends_on() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'exec api'\ndepends = ['cache']\n[daemons.cache]\nrun = 'exec cache'\ndepends = ['db']\n[daemons.db]\nrun = 'exec db'\n[daemons.unrelated]\nrun = 'exec other'\n",
        )]);
        let set = load(&config).unwrap();
        let starting = set.with_dependencies(&["api".to_string()]);
        let mut names: Vec<_> = starting.daemons.values().map(|d| d.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["api", "cache", "db"]);
    }

    #[test]
    fn depends_reaches_daemons_inherited_from_a_parent_config() {
        // Lowest precedence last, as config discovery orders them.
        let config = files(&[
            (
                "/mono/sub/mise.toml",
                "[daemons.api]\nrun = 'exec api'\ndepends = ['db', 'cache']\n[daemons.cache]\nrun = 'exec cache'\n",
            ),
            (
                "/mono/mise.toml",
                "[daemons.db]\nrun = 'exec db'\n[daemons.web]\nrun = 'exec web'\ndepends = ['db']\n",
            ),
        ]);
        let set = load(&config).unwrap();
        let id = |name: &str| {
            let root = &set.daemons[name].root;
            format!("{}/{name}", set.namespace_for(root).unwrap())
        };
        let depends = set.daemons["api"].table["depends"].as_array().unwrap();
        assert_eq!(depends[0]["id"].as_str(), Some(id("db").as_str()));
        assert_eq!(depends[0]["as"].as_str(), Some("db"));
        assert_eq!(depends[1].as_str(), Some("cache"));
        // A daemon beside its dependency keeps the bare name.
        assert_eq!(set.daemons["web"].table["depends"][0].as_str(), Some("db"));
        let starting = set.with_dependencies(&["api".to_string()]);
        assert!(starting.daemons.contains_key("db"));
    }

    #[test]
    fn depends_does_not_reach_past_a_nearer_group_of_the_same_name() {
        let config = files(&[
            (
                "/mono/sub/mise.toml",
                "[daemons.api]\nrun = 'exec api'\ndepends = ['db']\n[daemons.cache]\nrun = 'exec cache'\n[daemon_groups]\ndb = ['cache']\n",
            ),
            ("/mono/mise.toml", "[daemons.db]\nrun = 'exec db'\n"),
        ]);
        let set = load(&config).unwrap();
        assert_eq!(set.daemons["api"].table["depends"][0].as_str(), Some("db"));
    }

    #[test]
    fn depends_does_not_reach_past_a_nearer_group_to_an_import() {
        let config = files(&[
            (
                "/mono/sub/mise.toml",
                "[daemons.api]\nrun = 'exec api'\ndepends = ['db']\n[daemons.cache]\nrun = 'exec cache'\n[daemon_groups]\ndb = ['cache']\n",
            ),
            ("/mono/mise.toml", "[daemons.db]\nproject = '/gone'\n"),
        ]);
        let set = load(&config).unwrap();
        assert_eq!(set.daemons["api"].table["depends"][0].as_str(), Some("db"));
        assert!(set.blocked.is_empty());
    }

    #[test]
    fn depends_stays_bare_under_a_shared_namespace() {
        let config = files(&[
            (
                "/mono/sub/mise.toml",
                "[daemons.api]\nrun = 'exec api'\ndepends = ['db']\n",
            ),
            (
                "/mono/mise.toml",
                "[daemons_settings]\nnamespace = 'mono'\n[daemons.db]\nrun = 'exec db'\n",
            ),
        ]);
        let set = load(&config).unwrap();
        assert_eq!(set.daemons["api"].table["depends"][0].as_str(), Some("db"));
    }

    #[test]
    fn qualified_selection_requires_the_daemons_namespace() {
        let config = files(&[(
            "/project/mise.toml",
            "[daemons_settings]\nnamespace = 'app'\n[daemons.worker]\nrun = 'exec worker'\n[daemons.api]\nrun = 'exec api'\n",
        )]);
        let set = load(&config).unwrap();
        let selected = set.with_dependencies(&["mirror/worker".into(), "api".into()]);
        assert!(selected.find("worker").is_none());
        assert!(selected.find("api").is_some());
        assert!(
            set.with_dependencies(&["app/worker".into()])
                .find("worker")
                .is_some()
        );
    }

    #[test]
    fn two_projects_cannot_claim_one_daemon_id() {
        let _serial = import_lock();
        // Fixed namespaces make this reachable: an import resolves to the same
        // namespace as a daemon declared here, and both want the same ID.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(
            &mirror,
            "[daemons_settings]\nnamespace = 'shared'\n[daemons.worker]\nrun = 'exec worker'\n",
        );
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons_settings]\nnamespace = 'shared'\n[daemons.worker]\nrun = 'exec local'\n[daemons.pipeline]\nproject = {}\nname = 'worker'\n",
                toml::Value::String(mirror.to_string_lossy().into_owned())
            ),
        )]);
        let err = load(&config).unwrap_err().to_string();
        assert!(err.contains("shared/worker"), "{err}");
        assert!(err.contains("share a namespace"), "{err}");
    }

    #[test]
    fn starting_a_daemon_whose_import_is_unavailable_is_refused() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.pipeline]\nproject = '../gone'\n[daemons.api]\nrun = 'exec api'\ndepends = ['pipeline']\n[daemons.web]\nrun = 'exec web'\n",
        )]);
        let set = load(&config).unwrap();
        // Starting the daemon that lost the dependency is refused, naming the
        // import and why it is unavailable.
        let err = ensure_not_blocked(&set, &set.with_dependencies(&["api".into()]), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("[daemons.pipeline]"), "{err}");
        assert!(err.contains("gone"), "{err}");
        // A daemon that never depended on it is unaffected.
        assert!(ensure_not_blocked(&set, &set.with_dependencies(&["web".into()]), None).is_ok());
        // The owning project is named when one is given, since the daemon can
        // belong to a project other than the one being run.
        let err = ensure_not_blocked(&set, &set.with_dependencies(&["api".into()]), Some(&app))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&app.display().to_string()), "{err}");
    }

    #[test]
    fn a_name_means_the_nearest_declaration_that_claims_it() {
        let _serial = import_lock();
        // A parent's `project` reference that cannot be read must not take the
        // word away from a group the child declares under it.
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let config = files(&[
            (
                child.join("mise.toml").to_str().unwrap(),
                "[daemons.api]\nrun = 'exec api'\n[daemon_groups]\nops = ['api']\n",
            ),
            (
                parent.join("mise.toml").to_str().unwrap(),
                "[daemons.ops]\nproject = '../gone'\n",
            ),
        ]);
        let set = load(&config).unwrap();
        // To the child the word is its group; to the parent it is the failure.
        assert!(matches!(
            set.resolve_bare(&child, "ops"),
            Some(BareName::Group)
        ));
        assert!(matches!(
            set.resolve_bare(&parent, "ops"),
            Some(BareName::Unresolved(_))
        ));
        assert_eq!(set.expand("ops"), Some(["api".to_string()].as_slice()));
    }

    #[test]
    fn a_nearer_failure_is_not_hidden_by_an_ancestor_that_resolved() {
        let _serial = import_lock();
        // The child redefines a word its parent imported successfully, and the
        // child's own reference cannot be read. The nearest declaration decides,
        // so the word means the failure and not the parent's daemon.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(
            &mirror,
            "[daemons_settings]\nnamespace = 'remote'\n[daemons.worker]\nrun = 'exec worker'\n",
        );
        let parent = tmp.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let config = files(&[
            (
                child.join("mise.toml").to_str().unwrap(),
                "[daemons.pipeline]\nproject = '../gone'\n",
            ),
            (
                parent.join("mise.toml").to_str().unwrap(),
                &format!(
                    "[daemons.pipeline]\nproject = {}\nname = 'worker'\n",
                    toml::Value::String(mirror.to_string_lossy().into_owned())
                ),
            ),
        ]);
        let set = load(&config).unwrap();
        assert!(matches!(
            set.resolve_bare(&child, "pipeline"),
            Some(BareName::Unresolved(_))
        ));
        assert!(!set.imported_in(&child, "pipeline"));
        // Nothing kept the parent's masked declaration, so no walk from any
        // root can answer the word with the daemon it would have imported.
        assert!(set.resolve_bare(&parent, "pipeline").is_none());
        assert!(set.imported_as("pipeline").is_none());
    }

    #[test]
    fn the_auto_lifecycle_checks_only_what_it_starts() {
        let _serial = import_lock();
        // The shell hook registers the whole project but pitchfork only starts
        // the `auto = ["start"]` daemons, so a blocked daemon nobody starts must
        // not take the project's automatic lifecycle down with it.
        let app = tempfile::tempdir().unwrap();
        let root = app.path().to_path_buf();
        let config = files(&[(
            root.join("mise.toml").to_str().unwrap(),
            "[daemons.api]\nrun = 'exec api'\nauto = ['start', 'stop']\ndepends = ['pipeline']\n\
             [daemons.manual]\nrun = 'exec manual'\ndepends = ['other']\n\
             [daemons.pipeline]\nproject = '../gone'\n[daemons.other]\nproject = '../gone'\n",
        )]);
        let set = load(&config).unwrap();
        let starting = set.auto_starting();
        assert!(starting.daemons.contains_key("api"));
        assert!(!starting.daemons.contains_key("manual"));
        let err = ensure_not_blocked(&set, &starting, Some(&root))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"api\""), "{err}");
        assert!(err.contains("[daemons.pipeline]"), "{err}");
        // Only the daemon nobody starts is blocked: the hook stays out of it.
        let config = files(&[(
            root.join("mise.toml").to_str().unwrap(),
            "[daemons.api]\nrun = 'exec api'\nauto = ['start']\n\
             [daemons.manual]\nrun = 'exec manual'\ndepends = ['other']\n\
             [daemons.other]\nproject = '../gone'\n",
        )]);
        let set = load(&config).unwrap();
        assert!(set.blocked.contains_key("manual"));
        assert!(ensure_not_blocked(&set, &set.auto_starting(), Some(&root)).is_ok());
    }

    #[test]
    fn a_broken_import_does_not_disturb_a_working_one() {
        let _serial = import_lock();
        // A project can reach one import that resolves and one that does not.
        // Each `depends` entry is answered by its own declaration.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(
            &mirror,
            "[daemons_settings]\nnamespace = 'remote'\n[daemons.worker]\nrun = 'exec worker'\n",
        );
        let parent = tmp.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let config = files(&[
            (
                child.join("mise.toml").to_str().unwrap(),
                "[daemons.api]\nrun = 'exec api'\ndepends = ['pipeline', 'absent']\n",
            ),
            (
                parent.join("mise.toml").to_str().unwrap(),
                &format!(
                    "[daemons.pipeline]\nproject = {}\nname = 'worker'\n[daemons.absent]\nproject = '../gone'\n",
                    toml::Value::String(mirror.to_string_lossy().into_owned())
                ),
            ),
        ]);
        let set = load(&config).unwrap();
        // The resolved one is rewritten to the ID it answers to; the unresolved
        // one is dropped, so nothing unresolvable reaches pitchfork.
        let depends = set.daemons["api"].table["depends"].as_array().unwrap();
        assert_eq!(depends.len(), 1);
        // The name the project gave the reference rides along, so a template
        // can say `daemons.pipeline`.
        assert_eq!(depends[0]["id"].as_str(), Some("remote/worker"));
        assert_eq!(depends[0]["as"].as_str(), Some("pipeline"));
        // Starting it is refused, naming the one that is unavailable.
        assert_eq!(
            set.blocked.get("api").map(|(name, _)| name.as_str()),
            Some("absent")
        );
        assert!(set.imported_in(&child, "pipeline"));
    }

    #[test]
    fn a_reference_exports_its_port_under_the_name_it_was_given() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let search = tmp.path().join("search");
        referenced_project(
            &search,
            "[daemons_settings]\nnamespace = 'remote'\n\
             [daemons.postgres]\npreset = 'postgres'\nversion = '18'\nport = 5433\n\
             [daemons.app]\nrun = 'exec search-api'\nport = 4100\ndepends = ['postgres']\n",
        );
        let shop = tmp.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let config = files(&[(
            shop.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.search]\nproject = {}\nname = 'app'\n\
                 [daemons.app]\nrun = 'exec shop'\nport = 3100\ndepends = ['search']\n",
                toml::Value::String(search.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        let reference = reference(&set, "search");
        // Named after the reference, not after the daemon it points at.
        assert_eq!(reference.exports["SEARCH_PORT"], "4100");
        assert!(!reference.exports.contains_key("APP_PORT"));
        // The referenced daemon's own exports and its dependencies' stay home,
        // and shop's own daemon keeps its variables.
        assert!(
            reference
                .exports
                .keys()
                .all(|var| var.starts_with("SEARCH_"))
        );
        assert_eq!(set.daemons["app"].exports["APP_PORT"], "3100");
        assert!(set.daemons["remote/app"].imported);
    }

    #[test]
    fn a_reference_gives_way_to_a_variable_a_local_daemon_exports() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let search = tmp.path().join("search");
        referenced_project(
            &search,
            "[daemons.app]\nrun = 'exec search-api'\nport = 4100\n",
        );
        let shop = tmp.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        // `search-api` and the reference `search_api` fold onto one variable.
        let config = files(&[(
            shop.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.search_api]\nproject = {}\nname = 'app'\n\
                 [daemons.search-api]\nrun = 'exec other'\nport = 3100\n",
                toml::Value::String(search.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        assert!(reference(&set, "search_api").exports.is_empty());
        // The local daemon keeps its variable, wherever it was declared.
        assert_eq!(set.daemons["search-api"].exports["SEARCH_API_PORT"], "3100");
    }

    #[test]
    fn a_reference_gives_way_to_a_presets_variable() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let search = tmp.path().join("search");
        referenced_project(&search, "[daemons.app]\nrun = 'exec s'\nport = 4100\n");
        let shop = tmp.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        // The postgres preset publishes DATABASE_URL under a name that does not
        // fold with the reference called `database`.
        let config = files(&[(
            shop.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.db]\npreset = 'postgres'\nversion = '18'\n\
                 [daemons.database]\nproject = {}\nname = 'app'\n",
                toml::Value::String(search.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        let exports = &reference(&set, "database").exports;
        assert!(!exports.contains_key("DATABASE_URL"), "{exports:?}");
        assert_eq!(exports["DATABASE_PORT"], "4100");
        assert!(set.daemons["db"].exports["DATABASE_URL"].starts_with("postgresql://"));
    }

    #[test]
    fn a_declared_url_is_exported_when_the_proxy_serves_no_hostname() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let load_body = |body: &str| {
            load(&files(&[(
                primary.join("mise.toml").to_str().unwrap(),
                &format!("[daemons_settings]\nnamespace = 'shop'\n{body}"),
            )]))
            .unwrap()
        };

        // The url renders with the port the daemon is configured for, as
        // pitchfork renders it, whichever way the port was declared.
        let set = load_body(
            "[daemons.api]\nrun = 'a'\nport = 4800\nproxy = false\n\
             url = 'http://127.0.0.1:{{ port }}'\n\
             [daemons.cache]\nrun = 'c'\nport = { auto = true, base = 6380 }\nproxy = false\n\
             url = 'redis://127.0.0.1:{{ ports[0] }}/0'\n\
             [daemons.queue]\nrun = 'q'\nport = { expect = [5672] }\nproxy = false\n\
             url = 'amqp://{{ name }}:{{ port }}'\n\
             [daemons.pair]\nrun = 'p'\nport = [4900, 4901]\nproxy = false\n\
             url = 'http://127.0.0.1:{{ ports[1] }}/{{ port }}'\n",
        );
        assert_eq!(
            set.daemons["pair"].exports["PAIR_URL"],
            "http://127.0.0.1:4901/4900"
        );
        assert_eq!(set.daemons["api"].exports["API_PORT"], "4800");
        assert_eq!(
            set.daemons["api"].exports["API_URL"],
            "http://127.0.0.1:4800"
        );
        assert_eq!(
            set.daemons["cache"].exports["CACHE_URL"],
            format!(
                "redis://127.0.0.1:{}/0",
                set.daemons["cache"].exports["CACHE_PORT"]
            )
        );
        assert_eq!(
            set.daemons["queue"].exports["QUEUE_URL"],
            "amqp://queue:5672"
        );
        // pitchfork still sees the template, to render it for its own consumers.
        assert_eq!(
            set.daemons["api"].table["url"].as_str(),
            Some("http://127.0.0.1:{{ port }}")
        );

        // A daemon with no port can still declare where it answers.
        let set = load_body("[daemons.remote]\nrun = 'r'\nurl = 'https://example.test/api'\n");
        assert_eq!(
            set.daemons["remote"].exports["REMOTE_URL"],
            "https://example.test/api"
        );
        assert!(!set.daemons["remote"].exports.contains_key("REMOTE_PORT"));

        // The proxy's hostname wins when it serves the daemon, as in pitchfork.
        let set = load_body(
            "[daemons.api]\nrun = 'a'\nport = 4800\nurl = 'http://127.0.0.1:{{ port }}'\n",
        );
        assert_eq!(
            set.daemons["api"].exports["API_URL"],
            "https://api.shop.localhost"
        );
        // A template only pitchfork can render is never rendered for a daemon
        // the proxy serves, so it cannot warn there.
        let set = load_body(
            "[daemons.api]\nrun = 'a'\nport = 4800\nurl = 'http://{{ namespace }}:{{ port }}'\n",
        );
        assert_eq!(
            set.daemons["api"].exports["API_URL"],
            "https://api.shop.localhost"
        );

        // Nothing is exported for a template mise cannot render, and the port
        // still is. The warning does not repeat the template.
        let set = load_body(
            "[daemons.api]\nrun = 'a'\nport = 4800\nproxy = false\nurl = 'http://{{ namespace }}:{{ port }}'\n",
        );
        assert_eq!(set.daemons["api"].exports["API_PORT"], "4800");
        assert!(!set.daemons["api"].exports.contains_key("API_URL"));
    }

    #[test]
    fn a_declared_url_serves_when_a_hostname_collision_withdraws_the_proxy_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        // `web` takes the label `api`, so the proxy routes neither daemon.
        let set = load(&files(&[(
            primary.join("mise.toml").to_str().unwrap(),
            "[daemons_settings]\nnamespace = 'shop'\n\
             [daemons.api]\nrun = 'a'\nport = 3000\nurl = 'http://127.0.0.1:{{ port }}'\n\
             [daemons.web]\nrun = 'b'\nport = 3001\nproxy = 'api'\n",
        )]))
        .unwrap();
        assert!(set.daemons["api"].host.is_none());
        assert_eq!(
            set.daemons["api"].exports["API_URL"],
            "http://127.0.0.1:3000"
        );
        assert!(!set.daemons["web"].exports.contains_key("WEB_URL"));
    }

    #[test]
    fn a_reference_exports_the_url_its_daemon_declares() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let search = tmp.path().join("search");
        referenced_project(
            &search,
            "[daemons.app]\nrun = 'exec search-api'\nport = 4100\nproxy = false\n\
             url = 'http://127.0.0.1:{{ port }}'\n",
        );
        let shop = tmp.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let config = files(&[(
            shop.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.search]\nproject = {}\nname = 'app'\n",
                toml::Value::String(search.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        let exports = &reference(&set, "search").exports;
        assert_eq!(exports["SEARCH_PORT"], "4100");
        assert_eq!(exports["SEARCH_URL"], "http://127.0.0.1:4100");
        // Only those two cross over, however the daemon was declared.
        assert_eq!(exports.len(), 2, "{exports:?}");
    }

    #[test]
    fn a_scalar_depends_on_a_reference_stays_readable() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let search = tmp.path().join("search");
        referenced_project(&search, "[daemons.app]\nrun = 'exec s'\nport = 4100\n");
        let shop = tmp.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let config = files(&[(
            shop.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.search]\nproject = {}\nname = 'app'\n\
                 [daemons.web]\nrun = 'exec w'\ndepends = 'search'\n",
                toml::Value::String(search.to_string_lossy().into_owned())
            ),
        )]);
        let set = load(&config).unwrap();
        let mut table = set.daemons["web"].table.clone();
        assert!(names_dependencies(&table));
        assert_eq!(depends_names(&table).len(), 1);
        assert!(
            set.with_dependencies(&["web".to_string()])
                .daemons
                .values()
                .any(|d| d.imported)
        );
        plain_depends(&mut table);
        assert!(table["depends"][0].is_str());
        // Both rendering modes: the name for a new pitchfork, the plain ID for
        // an older one.
        let state = runtime::State {
            namespace: "shop".into(),
            root: shop.clone(),
            ..Default::default()
        };
        let named = runtime::render(&set.for_root(&shop), &state, true).unwrap();
        let id = reference(&set, "search").key.clone();
        assert!(
            named.contains(&format!("id = \"{id}\"")) && named.contains("as = \"search\""),
            "{named}"
        );
        let plain = runtime::render(&set.for_root(&shop), &state, false).unwrap();
        assert!(
            plain.contains(&format!("depends = [\"{id}\"]")) && !plain.contains("as ="),
            "{plain}"
        );
    }

    #[test]
    fn plain_depends_drops_the_name_for_an_older_pitchfork() {
        let mut table: toml::Table =
            toml::from_str("depends = ['db', { id = 'remote/worker', as = 'pipeline' }]").unwrap();
        assert!(names_dependencies(&table));
        assert_eq!(depends_names(&table), ["db", "remote/worker"]);
        plain_depends(&mut table);
        assert!(!names_dependencies(&table));
        assert_eq!(table["depends"][1].as_str(), Some("remote/worker"));
    }

    #[test]
    fn a_child_reaches_an_import_its_parent_declared() {
        let _serial = import_lock();
        // Configuration is inherited, so a child may name a `project` reference
        // its parent declared; the rewritten dependency has to carry the ID the
        // daemon answers to, or pitchfork looks it up in the child's namespace.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(
            &mirror,
            "[daemons_settings]\nnamespace = 'remote'\n[daemons.worker]\nrun = 'exec worker'\n",
        );
        let parent = tmp.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let config = files(&[
            (
                child.join("mise.toml").to_str().unwrap(),
                "[daemons.api]\nrun = 'exec api'\ndepends = ['pipeline']\n",
            ),
            (
                parent.join("mise.toml").to_str().unwrap(),
                &format!(
                    "[daemons.pipeline]\nproject = {}\nname = 'worker'\n",
                    toml::Value::String(mirror.to_string_lossy().into_owned())
                ),
            ),
        ]);
        let set = load(&config).unwrap();
        assert_eq!(
            set.daemons["api"].table["depends"][0]["id"].as_str(),
            Some("remote/worker")
        );
        // The child reaches the inherited import by name on the command line too.
        assert!(set.imported_in(&child, "pipeline"));
    }

    #[test]
    fn an_import_belongs_to_the_project_that_declared_it() {
        let _serial = import_lock();
        // A parent imports `ops`; the child uses that word for a group of its
        // own. The parent's import must not answer for the child's name, and
        // the child's group must not be rejected as an imported member.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(&mirror, "[daemons.worker]\nrun = 'exec worker'\n");
        let parent = tmp.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let config = files(&[
            (
                child.join("mise.toml").to_str().unwrap(),
                "[daemons.api]\nrun = 'exec api'\n[daemon_groups]\nops = ['api']\n",
            ),
            (
                parent.join("mise.toml").to_str().unwrap(),
                &format!(
                    "[daemons.ops]\nproject = {}\nname = 'worker'\n",
                    toml::Value::String(mirror.to_string_lossy().into_owned())
                ),
            ),
        ]);
        // The child's group loads: the parent's import is not its member.
        let set = load(&config).unwrap();
        assert_eq!(set.expand("ops"), Some(["api".to_string()].as_slice()));
        // Each project is asked about its own name.
        assert!(set.imported_in(&parent, "ops"));
        assert!(!set.imported_in(&child, "ops"));
        // A bare name selects the daemon that key refers to, not every daemon
        // carrying it, so the child's `api` does not drag in a namesake.
        let starting = set.with_dependencies(&["api".to_string()]);
        assert_eq!(starting.daemons.len(), 1);
        assert_eq!(starting.daemons["api"].root, child);
    }

    #[test]
    fn a_group_cannot_name_a_daemon_reached_with_project() {
        let _serial = import_lock();
        // A group renders into this project's pitchfork configuration, where an
        // imported daemon has no definition, so accepting the member would
        // produce a group mise expands and the registered one does not.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(&mirror, "[daemons.worker]\nrun = 'exec worker'\n");
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.pipeline]\nproject = '../mirror'\nname = 'worker'\n[daemons.api]\nrun = 'exec api'\n[daemon_groups]\nweb = ['api', 'pipeline']\n",
        )]);
        let err = load(&config).unwrap_err().to_string();
        assert!(err.contains("[daemon_groups.web]"), "{err}");
        assert!(err.contains("pipeline"), "{err}");
        assert!(err.contains("depends"), "{err}");
        // A group naming only this project's own daemons still loads.
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.pipeline]\nproject = '../mirror'\nname = 'worker'\n[daemons.api]\nrun = 'exec api'\n[daemon_groups]\nweb = ['api']\n",
        )]);
        let set = load(&config).unwrap();
        assert_eq!(set.expand("web"), Some(["api".to_string()].as_slice()));
    }

    #[test]
    fn a_daemon_is_identified_by_its_project_not_just_its_name() {
        let _serial = import_lock();
        // Two projects can each declare `api`. Matching on the name alone made a
        // check about one of them fire for the other.
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(
            &mirror,
            "[daemons_settings]\nnamespace = 'remote'\n[daemons.api]\nrun = 'exec remote api'\n",
        );
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.remote_api]\nproject = '../mirror'\nname = 'api'\n[daemons.api]\nrun = 'exec local api'\n",
        )]);
        let set = load(&config).unwrap();
        let local = &set.daemons["api"];
        let imported = &set.daemons["remote/api"];
        assert_eq!(local.name, imported.name);
        assert_ne!(local.root, imported.root);
        // A set holding only one of them contains that one and not the other.
        let only_imported = set.with_dependencies(&["remote/api".into()]);
        assert!(only_imported.contains(imported));
        assert!(!only_imported.contains(local));
        // `find` cannot tell them apart, which is why `contains` exists.
        assert!(only_imported.find("api").is_some());
    }

    #[test]
    fn daemon_settings_merge_across_files_instead_of_replacing() {
        // A file that sets one key must not discard a namespace another file
        // established; other projects refer to the IDs it produces.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config = files(&[
            (
                root.join("mise.local.toml").to_str().unwrap(),
                "[daemons_settings]\nnamespace_per_worktree = false\n",
            ),
            (
                root.join("mise.toml").to_str().unwrap(),
                "[daemons_settings]\nnamespace = 'entiredb'\n[daemons.api]\nrun = 'exec api'\n",
            ),
        ]);
        let set = load(&config).unwrap();
        let declared = set.daemons["api"].root.clone();
        assert_eq!(set.namespace_for(&declared), Some("entiredb"));
        // The higher-precedence file still wins for the key it does set.
        let mut merged = DaemonSettings {
            namespace: Some("entiredb".into()),
            namespace_per_worktree: Some(true),
            ..Default::default()
        };
        merged.merge(DaemonSettings {
            namespace: None,
            namespace_per_worktree: Some(false),
            ..Default::default()
        });
        assert_eq!(merged.namespace.as_deref(), Some("entiredb"));
        assert!(!merged.namespace_per_worktree());
        assert!(DaemonSettings::default().namespace_per_worktree());
    }

    #[test]
    fn referenced_projects_cannot_be_chained_or_mixed_with_a_definition() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let far = tmp.path().join("far");
        referenced_project(&far, "[daemons.worker]\nrun = 'exec worker'\n");
        let middle = tmp.path().join("middle");
        referenced_project(
            &middle,
            &format!(
                "[daemons.worker]\nproject = {}\n",
                toml::Value::String(far.to_string_lossy().into_owned())
            ),
        );
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.worker]\nproject = '../middle'\n",
        )]);
        assert!(
            failure(&load(&config).unwrap(), "worker")
                .contains("reference the project that declares it")
        );
        let config = files(&[(
            app.join("mise.toml").to_str().unwrap(),
            "[daemons.worker]\nproject = '../far'\nrun = 'exec local'\n",
        )]);
        assert!(
            load(&config)
                .unwrap_err()
                .to_string()
                .contains("define the daemon in the referenced project")
        );
    }

    #[test]
    fn custom_daemons_export_named_ports() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mise.toml");
        let load_body = |body: &str| load(&files(&[(path.to_str().unwrap(), body)]));
        let set = load_body(
            "[daemons.stack]\nrun = 'docker compose up'\nports.app = { auto = true, base = 8080 }\nports.db = 5432\n",
        )
        .unwrap();
        let stack = &set.daemons["stack"];
        assert_eq!(stack.exports["STACK_APP_PORT"], "8080");
        assert_eq!(stack.exports["STACK_DB_PORT"], "5432");
        assert!(!stack.table.contains_key("ports"));
        assert_eq!(stack.table["port"]["expect"][0].as_integer(), Some(8080));

        let err = |body: &str| load_body(body).unwrap_err().to_string();
        assert!(err("[daemons.s]\nrun = 'x'\nports.app = { auto = true }").contains("needs base"));
        assert!(
            err("[daemons.s]\nrun = 'x'\nport = { expect = [3000] }\nports.admin = 9000")
                .contains("structured port")
        );
        assert!(
            err("[daemons.s]\nrun = 'x'\nport = 3000\nports.app = 3000")
                .contains("both resolve to port 3000")
        );
        assert!(
            err("[daemons.s]\nrun = 'x'\nports.app = 3000\nports.db = 3000")
                .contains("both resolve to port 3000")
        );
        assert!(
            err(
                "[daemons.s]\nrun = 'x'\nports.app = { auto = true, base = 3000 }\nports.db = 3000"
            )
            .contains("both resolve to port 3000")
        );
        assert!(
            err("[daemons.s]\nrun = 'x'\nports.app = 1\nports.app_port = 2")
                .contains("same variable")
        );
    }

    #[test]
    fn explicit_namespaces_are_validated() {
        for namespace in ["entiredb", "entire.db", "entire_db", "db-1"] {
            assert!(validate_namespace(namespace).is_ok(), "{namespace}");
        }
        for namespace in ["", ".", "..", "a--b", "-a", "a-", "a/b", "a b"] {
            assert!(validate_namespace(namespace).is_err(), "{namespace}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let config = files(&[(
            tmp.path().join("mise.toml").to_str().unwrap(),
            "[daemons_settings]\nnamespace = 'entire--db'\n[daemons.api]\nrun = 'exec api'\n",
        )]);
        assert!(
            load(&config)
                .unwrap_err()
                .to_string()
                .contains("invalid daemon namespace")
        );
    }

    #[test]
    fn explicit_namespace_replaces_the_hashed_default() {
        let tmp = tempfile::tempdir().unwrap();
        let config = files(&[(
            tmp.path().join("mise.toml").to_str().unwrap(),
            "[daemons_settings]\nnamespace = 'entiredb'\n[daemons.api]\nrun = 'exec api'\n",
        )]);
        let set = load(&config).unwrap();
        let root = set.daemons["api"].root.clone();
        assert_eq!(set.namespace_for(&root), Some("entiredb"));
    }

    #[test]
    fn auto_ports_separate_worktrees_but_leave_the_primary_checkout_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("project");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        let linked = tmp.path().join("worktree");
        std::fs::create_dir_all(&linked).unwrap();
        // A linked worktree's marker points into the main checkout's worktrees
        // directory, which carries a commondir pointer; that is what
        // distinguishes it from a submodule.
        let private = primary.join(".git").join("worktrees").join("worktree");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(primary.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();

        let body = "[daemons.db]\npreset = 'postgres'\nversion = '18'\nport = 'auto'\n[daemons.api]\nrun = 'server'\n[daemons.api.port]\nauto = true\nbase = 3000\n";
        let ports = |root: &Path| {
            let set = load(&files(&[(root.join("mise.toml").to_str().unwrap(), body)])).unwrap();
            (
                set.daemons["db"].port.unwrap().port,
                set.daemons["api"].port.unwrap().port,
            )
        };

        // The single well-known checkout keeps the well-known ports.
        assert_eq!(ports(&primary), (5432, 3000));
        let (db, api) = ports(&linked);
        assert!(db > 5432 && db <= 5432 + ports::SLOTS);
        assert!(api > 3000 && api <= 3000 + ports::SLOTS);
        // Same root, same ports; and the port reaches the exports and the command.
        assert_eq!(ports(&linked), (db, api));
        let set = load(&files(&[(
            linked.join("mise.toml").to_str().unwrap(),
            body,
        )]))
        .unwrap();
        assert_eq!(set.daemons["db"].exports["PGPORT"], db.to_string());
        assert!(set.daemons["db"].exports["DATABASE_URL"].contains(&format!(":{db}/")));
        assert!(
            set.daemons["db"].table["run"]
                .as_str()
                .unwrap()
                .contains(&format!("-p {db}"))
        );
        assert_eq!(
            set.daemons["api"].table["port"]["expect"][0].as_integer(),
            Some(i64::from(api))
        );
    }

    #[test]
    fn a_presets_named_ports_are_exported_and_collisions_withheld() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let load_body =
            |body: &str| load(&files(&[(root.join("mise.toml").to_str().unwrap(), body)])).unwrap();
        let set = load_body(
            "[daemons.crdb]\npreset = 'cockroachdb'\nversion = '26'\nports.http_port = 8081\n\
             [daemons.events]\npreset = 'nats'\nversion = '2'\n",
        );
        assert_eq!(set.daemons["crdb"].exports["CRDB_HTTP_PORT"], "8081");
        assert_eq!(set.daemons["events"].exports["EVENTS_MONITOR_PORT"], "8222");

        // Two names that fold onto one stem would hand one daemon the other's
        // port, so neither is exported and both still load.
        let set = load_body(
            "[daemons.db-a]\npreset = 'cockroachdb'\nversion = '26'\nport = 26257\n\
             [daemons.db_a]\npreset = 'cockroachdb'\nversion = '26'\nport = 26258\nports.http_port = 8081\n",
        );
        assert!(!set.daemons["db-a"].exports.contains_key("DB_A_HTTP_PORT"));
        assert!(!set.daemons["db_a"].exports.contains_key("DB_A_HTTP_PORT"));

        // A custom daemon whose `<NAME>_PORT` lands on a named port gives way,
        // as it does for any variable a preset sets.
        let set = load_body(
            "[daemons.crdb]\npreset = 'cockroachdb'\nversion = '26'\n\
             [daemons.crdb-http]\nrun = 'x'\nport = 3000\n",
        );
        assert_eq!(set.daemons["crdb"].exports["CRDB_HTTP_PORT"], "8080");
        assert!(
            !set.daemons["crdb-http"]
                .exports
                .contains_key("CRDB_HTTP_PORT")
        );
    }

    #[test]
    fn a_persisted_allocation_wins_over_a_fresh_derivation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("wt");
        std::fs::create_dir_all(&root).unwrap();
        let private = tmp.path().join(".git").join("worktrees").join("wt");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(
            tmp.path().join(".git").join("HEAD"),
            "ref: refs/heads/main\n",
        )
        .unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();

        let body = "[daemons.api]\nrun = 'server'\n[daemons.api.port]\nauto = true\nbase = 3000\n";
        let cfg = || files(&[(root.join("mise.toml").to_str().unwrap(), body)]);
        let derived = load(&cfg()).unwrap().daemons["api"].port.unwrap();
        assert_ne!(derived.port, 3000, "a worktree is offset");

        // A recorded claim for the same base and stride is what the next load
        // uses, so a started daemon cannot move when derivation changes.
        let state = runtime::State {
            root: root.clone(),
            ports: std::collections::BTreeMap::from([(
                "api".to_string(),
                PortClaim {
                    port: 3456,
                    base: 3000,
                    stride: 1,
                },
            )]),
            ..Default::default()
        };
        let dir = state_dir(&root);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("state.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        let set = load(&cfg()).unwrap();
        assert_eq!(set.daemons["api"].port.unwrap().port, 3456);
        assert_eq!(set.daemons["api"].exports["API_PORT"], "3456");
        assert_eq!(
            set.daemons["api"].table["port"]["expect"][0].as_integer(),
            Some(3456)
        );
    }

    #[test]
    fn invalid_auto_port_declarations_are_rejected() {
        // A custom daemon has no default port to offset.
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'server'\nport = 'auto'\n",
        )]);
        assert!(
            load(&config)
                .unwrap_err()
                .to_string()
                .contains("needs a base port")
        );
        // Presets do not take pitchfork's structured port.
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\n[daemons.db.port]\nexpect = [5432]\n",
        )]);
        assert!(load(&config).is_err());
        // Custom daemons still forward it verbatim.
        let config = files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'server'\n[daemons.api.port]\nexpect = [3000, 3001]\nbump = true\n",
        )]);
        let set = load(&config).unwrap();
        assert_eq!(
            set.daemons["api"].table["port"]["bump"].as_bool(),
            Some(true)
        );
        assert!(set.daemons["api"].port.is_none());
    }

    #[test]
    fn groups_expand_members_and_nested_groups() {
        let set = load(&files(&[(
            "/project/mise.toml",
            r#"
[daemons.postgres]
run = 'postgres'
[daemons.nats]
run = 'nats'
[daemons.core]
run = 'core'
[daemons.core2]
run = 'core2'
[daemons.node0]
run = 'node0'
[daemon_groups]
default = ["postgres", "nats", "core", "node0"]
two-cluster = ["default", "core2"]
[daemon_groups.explicit]
daemons = ["core", "core2"]
"#,
        )]))
        .unwrap();
        assert_eq!(
            set.group("default").unwrap().daemons,
            ["postgres", "nats", "core", "node0"]
        );
        // A nested group expands in place and members are deduplicated.
        assert_eq!(
            set.group("two-cluster").unwrap().daemons,
            ["postgres", "nats", "core", "node0", "core2"]
        );
        assert_eq!(set.group("explicit").unwrap().daemons, ["core", "core2"]);
        assert_eq!(set.expand("default").unwrap().len(), 4);
        assert!(set.expand("postgres").is_none());
        // Roots are absolutized, so derive them instead of hardcoding a path.
        let root = set.daemons["postgres"].root.clone();
        assert_eq!(set.for_root(&root).groups.len(), 3);
        assert!(set.for_root(root.parent().unwrap()).groups.is_empty());
    }

    #[test]
    fn groups_nest_more_than_one_level() {
        let set = load(&files(&[(
            "/project/mise.toml",
            r#"
[daemons.a]
run = 'a'
[daemons.b]
run = 'b'
[daemons.c]
run = 'c'
[daemon_groups]
one = ["a"]
two = ["one", "b"]
three = ["two", "c"]
"#,
        )]))
        .unwrap();
        assert_eq!(set.group("three").unwrap().daemons, ["a", "b", "c"]);
        // A cycle is still caught through three levels.
        let err = load(&files(&[(
            "/project/mise.toml",
            "[daemons.a]\nrun = 'a'\n[daemon_groups]\none = ['two']\ntwo = ['three']\nthree = ['one']\n",
        )]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("references itself"), "{err}");
    }

    #[test]
    fn same_group_name_in_two_projects_is_kept() {
        let set = load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'web'\n[daemon_groups]\ndefault = ['web']\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\ndefault = ['api']\n",
            ),
        ]))
        .unwrap();
        assert_eq!(set.groups.len(), 2);
        let child = set.daemons["web"].root.clone();
        let parent = set.daemons["api"].root.clone();
        assert_ne!(child, parent);
        assert_eq!(
            set.for_root(&child).group("default").unwrap().daemons,
            ["web"]
        );
        assert_eq!(
            set.for_root(&parent).group("default").unwrap().daemons,
            ["api"]
        );
    }

    #[test]
    fn a_child_overriding_a_daemon_keeps_the_parent_group_loadable() {
        // The child replaces the parent's postgres, which is documented behavior.
        // The parent's group still names a daemon the parent declared, so the
        // configuration has to keep loading.
        let set = load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.postgres]\nrun = 'child postgres'\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.postgres]\nrun = 'parent postgres'\n[daemons.api]\nrun = 'api'\n[daemon_groups]\ndefault = ['postgres', 'api']\n",
            ),
        ]))
        .unwrap();
        let parent = set.daemons["api"].root.clone();
        assert_eq!(
            set.for_root(&parent).group("default").unwrap().daemons,
            ["postgres", "api"]
        );
        // In this merged view, which supplies environment exports and tool requests,
        // the nearer definition wins and the name belongs to the child.
        assert_eq!(
            set.daemons["postgres"].table["run"].as_str(),
            Some("child postgres")
        );
        assert!(!set.for_root(&parent).daemons.contains_key("postgres"));
        // What each project registers and runs comes from its own hierarchy instead,
        // so the parent still has its own postgres and its group still names it.
        // e2e/cli/test_daemons covers that both start.
    }

    #[test]
    fn nested_group_references_stay_inside_one_project() {
        // `shared` exists only in the parent, so the child cannot reference it.
        let err = load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'web'\n[daemon_groups]\nall = ['web', 'shared']\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nshared = ['api']\n",
            ),
        ]))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("is not a daemon or group declared for"),
            "{err}"
        );
    }

    #[test]
    fn groups_are_scoped_to_one_project_root() {
        // A daemon declared by an outer project is not a valid member of an inner group.
        let err = load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nall = ['api', 'outer']\n",
            ),
            ("/parent/mise.toml", "[daemons.outer]\nrun = 'outer'\n"),
        ]))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("is not a daemon or group declared for"),
            "{err}"
        );
    }

    #[test]
    fn invalid_groups_are_rejected() {
        let cases = [
            (
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['missing']\n",
                "is not a daemon or group",
            ),
            (
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = []\n",
                "requires at least one daemon or group",
            ),
            (
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\napi = ['api']\n",
                "conflicts with the daemon of the same name",
            ),
            (
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['other']\nother = ['web']\n",
                "references itself",
            ),
            (
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['web']\n",
                "references itself",
            ),
            (
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\n'bad name' = ['api']\n",
                "invalid daemon group name",
            ),
        ];
        for (body, expected) in cases {
            let err = load(&files(&[("/project/mise.toml", body)]))
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{body:?} produced {err}");
        }
    }

    #[test]
    fn daemon_names_cannot_escape_persistent_data_directory() {
        for name in [".", "..", "../outside", "a/b", "a\\b"] {
            let config = files(&[(
                "/project/mise.toml",
                &format!(
                    "[daemons.{}]\npreset = 'postgres'\nversion = '18'",
                    toml::Value::String(name.into())
                ),
            )]);
            assert!(load(&config).is_err());
        }
    }

    /// Build a primary checkout and a linked worktree of it, as
    /// `git worktree add` leaves them.
    fn checkout_pair(tmp: &Path) -> (PathBuf, PathBuf) {
        let primary = tmp.join("shop");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        std::fs::write(primary.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let linked = tmp.join("shop-pr-42");
        std::fs::create_dir_all(&linked).unwrap();
        let private = primary.join(".git").join("worktrees").join("pr-42");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        (primary, linked)
    }

    #[test]
    fn a_nested_worktree_does_not_inherit_its_main_checkouts_daemons() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let (primary, _) = checkout_pair(&tmp);
        let nested = primary.join(".claude").join("worktrees").join("old");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            nested.join(".git"),
            format!(
                "gitdir: {}\n",
                primary
                    .join(".git")
                    .join("worktrees")
                    .join("pr-42")
                    .display()
            ),
        )
        .unwrap();
        let above = tmp.join("mise.toml");
        let main = primary.join("mise.toml");
        let config = files(&[
            (
                main.to_str().unwrap(),
                "[daemons.db]\nrun = 'db'\n[daemon_groups]\ndata = ['db']\n",
            ),
            (above.to_str().unwrap(), "[daemons.mail]\nrun = 'mail'\n"),
        ]);

        let set = load_for_dir(&config, &nested).unwrap();
        assert_eq!(set.daemons.keys().collect::<Vec<_>>(), ["mail"]);
        assert!(set.skipped.contains(&(primary.clone(), "db".to_string())));
        assert!(set.groups.is_empty());

        // An excluded declaration is never read, so it cannot fail the load.
        let invalid = files(&[(main.to_str().unwrap(), "[daemons.db]\nport = 1\n")]);
        assert!(load_among(&invalid, &invalid).is_err());
        let excluded = [(primary.clone(), "db".to_string())].into_iter().collect();
        let set = load_among_excluding(&invalid, &invalid, &excluded).unwrap();
        assert!(set.daemons.is_empty());

        let set = load_for_dir(&config, &primary).unwrap();
        assert_eq!(set.daemons.len(), 2);
        assert!(set.skipped.is_empty());
        assert_eq!(set.groups.len(), 1);

        // Only the declaration that wins has its `main_checkout` checked.
        let superseded = |nearer: &str| {
            let base = "[daemons.db]\nrun = 'db'\nmain_checkout = 'yes'\n";
            files(&[
                (nested.join("mise.toml").to_str().unwrap(), nearer),
                (main.to_str().unwrap(), base),
            ])
        };
        assert!(load_for_dir(&superseded(""), &nested).is_err());
        load_for_dir(&superseded("[daemons.db]\nrun = 'mine'\n"), &nested).unwrap();

        // The nearer declaration decides, in both directions.
        let local = primary.join("mise.local.toml");
        let layered = |base: &str, nearer: &str| {
            files(&[
                (local.to_str().unwrap(), nearer),
                (
                    main.to_str().unwrap(),
                    &format!("[daemons.db]\n{base}\n[daemon_groups]\ndefault = ['db']\n"),
                ),
                (above.to_str().unwrap(), "[daemons.mail]\nrun = 'mail'\n"),
            ])
        };
        let shared = "run = 'db'\nmain_checkout = true";
        let config = layered(shared, "[daemons.db]\nrun = 'mine'\n");
        let set = load_for_dir(&config, &nested).unwrap();
        assert_eq!(set.daemons.keys().collect::<Vec<_>>(), ["mail"]);
        // Emptied, `default` still stops a bare start from taking `mail`.
        assert!(set.group("default").is_some_and(|g| g.daemons.is_empty()));

        // A shared server is read back from the main checkout's files.
        let _lock = crate::test_host::IMPORT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::test_host::trust(&primary);
        std::fs::write(&main, "[daemons.db]\nrun = 'db'\n").unwrap();
        std::fs::write(&local, format!("[daemons.db]\n{shared}\n")).unwrap();
        let config = layered("run = 'db'", &format!("[daemons.db]\n{shared}\n"));
        let set = load_for_dir(&config, &nested).unwrap();
        assert!(set.import_errors.is_empty(), "{:?}", set.import_errors);
        assert!(set.daemons.values().any(|daemon| daemon.name == "db"));
        assert!(set.skipped.is_empty());
        assert_eq!(set.group("default").unwrap().daemons, ["db"]);

        // A template can be what sets `main_checkout`.
        let extends = "extends = 'shared'";
        let template = "[daemon_templates.shared]\nrun = 'db'\nmain_checkout = true\n";
        std::fs::write(&main, format!("{template}[daemons.db]\n{extends}\n")).unwrap();
        let config = files(&[(
            main.to_str().unwrap(),
            &format!("{template}[daemons.db]\n{extends}\n"),
        )]);
        let set = load_for_dir(&config, &nested).unwrap();
        assert!(set.import_errors.is_empty(), "{:?}", set.import_errors);
        assert!(set.daemons.values().any(|daemon| daemon.name == "db"));
        assert!(set.skipped.is_empty());

        // A group above the config that won loses the daemon too.
        let apps = primary.join("apps").join("mise.toml");
        let config = files(&[
            (apps.to_str().unwrap(), "[daemons.db]\nrun = 'apps'\n"),
            (
                main.to_str().unwrap(),
                "[daemons.db]\nrun = 'db'\n[daemon_groups]\ndata = ['db']\n",
            ),
        ]);
        let set = load_for_dir(&config, &nested).unwrap();
        assert!(set.groups.is_empty());
        assert_eq!(set.skipped.len(), 2);
    }

    #[test]
    fn a_hostname_names_the_daemon_the_checkout_and_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        let body =
            "[daemons_settings]\nnamespace = 'shop'\n[daemons.api]\nrun = 'server'\nport = 3000\n";
        let host = |root: &Path| {
            let set = load(&files(&[(root.join("mise.toml").to_str().unwrap(), body)])).unwrap();
            set.daemons["api"].host.clone()
        };
        // The primary checkout's daemons sit directly under the project. A
        // worktree component here would be a hostname pitchfork cannot route.
        assert_eq!(host(&primary).as_deref(), Some("api.shop.localhost"));
        // A linked worktree adds its own component, named after its directory.
        assert_eq!(
            host(&linked).as_deref(),
            Some("api.shop-pr-42.shop.localhost")
        );

        // Pitchfork reads `worktree_label` from the checkout's own pitchfork
        // configuration, so mise reads it from there too and the two agree.
        std::fs::write(linked.join("pitchfork.toml"), "worktree_label = 'pr-42'\n").unwrap();
        assert_eq!(host(&linked).as_deref(), Some("api.pr-42.shop.localhost"));

        // Without an explicit namespace the project is named after the primary
        // checkout's directory, which is the same from either checkout.
        let bare = "[daemons.api]\nrun = 'server'\nport = 3000\n";
        for root in [&primary, &linked] {
            let set = load(&files(&[(root.join("mise.toml").to_str().unwrap(), bare)])).unwrap();
            assert!(
                set.daemons["api"]
                    .host
                    .as_deref()
                    .unwrap()
                    .ends_with("shop.localhost"),
                "{:?}",
                set.daemons["api"].host
            );
        }
    }

    #[test]
    fn proxy_declarations_are_validated_and_forwarded() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let load_body = |body: &str| {
            load(&files(&[(
                primary.join("mise.toml").to_str().unwrap(),
                &format!("[daemons_settings]\nnamespace = 'shop'\n{body}"),
            )]))
        };
        let set = load_body(
            "[daemons.api]\nrun = 'server'\nport = 3000\nproxy = 'front'\nproxy_tls = 'passthrough'\n",
        )
        .unwrap();
        // Both keys reach pitchfork, with the label normalized to what mise
        // derived the URL from.
        let table = &set.daemons["api"].table;
        assert_eq!(table["proxy"].as_str(), Some("front"));
        assert_eq!(table["proxy_tls"].as_str(), Some("passthrough"));
        assert_eq!(
            load_body("[daemons.api]\nrun = 'server'\nport = 3000\nproxy = false\n")
                .unwrap()
                .daemons["api"]
                .table["proxy"]
                .as_bool(),
            Some(false)
        );
        // `proxy = true` turns routing back on for a daemon a preset opted out
        // of, which is how a Postgres preset is put behind an HTTP proxy.
        let set =
            load_body("[daemons.db]\npreset = 'postgres'\nversion = '18'\nproxy = true\n").unwrap();
        assert_eq!(set.daemons["db"].host.as_deref(), Some("db.shop.localhost"));
        for invalid in [
            "[daemons.api]\nrun = 'server'\nport = 3000\nproxy = 3000\n",
            "[daemons.api]\nrun = 'server'\nport = 3000\nproxy = 'Front'\n",
            "[daemons.api]\nrun = 'server'\nport = 3000\nproxy = 'front_end'\n",
            "[daemons.api]\nrun = 'server'\nport = 3000\nproxy_tls = 'reencrypt'\n",
            "[daemons.api]\nrun = 'server'\nport = 3000\nproxy = false\nproxy_tls = 'terminate'\n",
        ] {
            assert!(load_body(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn proxy_at_sign_takes_the_checkout_address() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        let body = "[daemons_settings]\nnamespace = 'shop'\n\
                    [daemons.web]\nrun = 'b'\nport = 3000\nproxy = '@'\n";
        for (dir, host) in [
            (&primary, "shop.localhost"),
            (&linked, "shop-pr-42.shop.localhost"),
        ] {
            let set = load(&files(&[(dir.join("mise.toml").to_str().unwrap(), body)])).unwrap();
            let web = &set.daemons["web"];
            assert_eq!(web.host.as_deref(), Some(host));
            assert_eq!(web.table["proxy"].as_str(), Some("@"));
            assert!(web.exports["WEB_URL"].contains(host), "{:?}", web.exports);
        }
        // Only one daemon can take the address.
        let set = load(&files(&[(
            primary.join("mise.toml").to_str().unwrap(),
            &format!("{body}[daemons.api]\nrun = 'a'\nport = 3001\nproxy = '@'\n"),
        )]))
        .unwrap();
        assert!(set.daemons.values().all(|daemon| daemon.host.is_none()));
    }

    #[test]
    fn two_daemons_cannot_share_one_hostname() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let load_body = |body: &str| {
            load(&files(&[(
                primary.join("mise.toml").to_str().unwrap(),
                &format!("[daemons_settings]\nnamespace = 'shop'\n{body}"),
            )]))
        };

        // Pitchfork routes neither side of a label collision rather than
        // choosing, so mise withholds both URLs instead of advertising an
        // endpoint the proxy refuses. Both daemons still run on their ports.
        for body in [
            // A declared label landing on another daemon's name.
            "[daemons.api]\nrun = 'a'\nport = 3000\n[daemons.web]\nrun = 'b'\nport = 3001\nproxy = 'api'\n",
            // The same, declared first.
            "[daemons.web]\nrun = 'b'\nport = 3001\nproxy = 'api'\n[daemons.api]\nrun = 'a'\nport = 3000\n",
            // Two names folding onto one label.
            "[daemons.web-ui]\nrun = 'a'\nport = 3000\n[daemons.web_ui]\nrun = 'b'\nport = 3001\n",
            // Two declarations naming one label.
            "[daemons.web]\nrun = 'b'\nport = 3001\nproxy = 'front'\n[daemons.api]\nrun = 'a'\nport = 3000\nproxy = 'front'\n",
        ] {
            let set = load_body(body).unwrap();
            for daemon in set.daemons.values() {
                assert!(daemon.host.is_none(), "{} in {body:?}", daemon.name);
                assert_eq!(daemon.table["proxy"].as_bool(), Some(false), "{body:?}");
                assert!(
                    !daemon.exports.keys().any(|key| key.ends_with("_URL")),
                    "{body:?}"
                );
            }
            // The ports are untouched; only the hostname is withheld.
            assert!(set.daemons.values().all(|d| d.port.is_some()), "{body:?}");
        }

        // A preset resolves its hostname on its own path, so it has to reach
        // the same check: `proxy = true` puts one back on the proxy, and its
        // name can land on another daemon's label like any other.
        let set = load_body(
            "[daemons.db]\npreset = 'postgres'\nversion = '18'\nproxy = true\n\
             [daemons.web]\nrun = 'b'\nport = 3001\nproxy = 'db'\n",
        )
        .unwrap();
        for name in ["db", "web"] {
            assert!(set.daemons[name].host.is_none(), "{name} kept a hostname");
            assert_eq!(set.daemons[name].table["proxy"].as_bool(), Some(false));
        }

        // Withdrawing a hostname takes only what names it. A proxied preset
        // publishes its own connection string, which stays valid however the
        // proxy routes, so it must survive the collision that costs the
        // hostname.
        let set = load_body(
            "[daemons.redis]\npreset = 'redis'\nversion = '8'\nproxy = true\n\
             [daemons.web]\nrun = 'b'\nport = 3001\nproxy = 'redis'\n",
        )
        .unwrap();
        assert!(set.daemons["redis"].host.is_none());
        assert!(
            set.daemons["redis"].exports["REDIS_URL"].starts_with("redis://"),
            "the preset's own connection string is not the withdrawn URL: {:?}",
            set.daemons["redis"].exports
        );

        // A project whose labels do not collide keeps both hostnames.
        let set = load_body(
            "[daemons.api]\nrun = 'a'\nport = 3000\n[daemons.web]\nrun = 'b'\nport = 3001\n",
        )
        .unwrap();
        assert_eq!(
            set.daemons["api"].host.as_deref(),
            Some("api.shop.localhost")
        );
        assert_eq!(
            set.daemons["web"].host.as_deref(),
            Some("web.shop.localhost")
        );
    }

    /// Two projects whose directories share a basename derive one project
    /// label, so a same-named daemon in each lands on one hostname. The names
    /// are identical, so only the roots tell the two claims apart.
    #[test]
    fn two_projects_sharing_a_directory_name_collide_on_hostname() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("one").join("api");
        std::fs::create_dir_all(mirror.join(".git")).unwrap();
        referenced_project(&mirror, "[daemons.web]\nrun = 'exec web'\nport = 3000\n");
        let root = tmp.path().join("two").join("api");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let set = load(&files(&[(
            root.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.web]\nrun = 'exec web'\nport = 3001\n\
                 [daemons.remote]\nproject = '{}'\nname = 'web'\n",
                mirror.display()
            ),
        )]))
        .unwrap();
        // Both are called `web` under a project called `api`. The local one
        // must not advertise the hostname, and exports no URL for it.
        assert!(set.daemons["web"].host.is_none());
        assert_eq!(set.daemons["web"].table["proxy"].as_bool(), Some(false));
        assert!(
            !set.daemons
                .values()
                .any(|d| d.exports.contains_key("WEB_URL"))
        );
        // The imported one keeps it. Its own project registers it from its own
        // configuration, where nothing collides, and mise rewrites that file
        // whole from that project's hierarchy rather than from this view. So
        // the proxy really does serve it, and clearing it here would leave
        // this state contradicting both the warning and the proxy.
        let imported = set.daemons.values().find(|d| d.imported).unwrap();
        assert_eq!(imported.host.as_deref(), Some("web.api.localhost"));
        assert_eq!(imported.table["proxy"].as_str(), Some("web"));
        // Ports are untouched either way.
        assert_eq!(set.daemons["web"].exports["WEB_PORT"], "3001");
    }

    /// Mise pins the port it resolves and turns pitchfork's bumping off, so
    /// two daemons handed one number would leave the second failing to bind
    /// with nothing naming the first.
    #[test]
    fn two_daemons_cannot_claim_one_port() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let load_body = |body: &str| {
            load(&files(&[(
                primary.join("mise.toml").to_str().unwrap(),
                body,
            )]))
        };
        for body in [
            // Two presets of one kind share a base, and `auto` derives the
            // offset from the project root, which both have in common.
            "[daemons.main]\npreset = 'postgres'\nversion = '18'\nport = 'auto'\n\
             [daemons.analytics]\npreset = 'postgres'\nversion = '18'\nport = 'auto'\n",
            // Two explicit ports can simply be equal.
            "[daemons.api]\nrun = 'a'\nport = 3000\n[daemons.web]\nrun = 'b'\nport = 3000\n",
            // As can two custom daemons given the same base.
            "[daemons.api]\nrun = 'a'\n[daemons.api.port]\nauto = true\nbase = 3000\n\
             [daemons.web]\nrun = 'b'\n[daemons.web.port]\nauto = true\nbase = 3000\n",
        ] {
            let err = load_body(body).unwrap_err().to_string();
            assert!(err.contains("both use port"), "{body:?} produced {err}");
        }
        // A root reached through a symlink is the same directory, so it takes
        // the same slot and the same port; comparing the paths as written
        // would call the two daemons distinct and let the clash through.
        #[cfg(unix)]
        {
            let link = tmp.path().join("linked");
            std::os::unix::fs::symlink(&primary, &link).unwrap();
            let err = load(&files(&[
                (
                    primary.join("mise.toml").to_str().unwrap(),
                    "[daemons.api]\nrun = 'a'\n[daemons.api.port]\nauto = true\nbase = 3000\n",
                ),
                (
                    link.join("mise.local.toml").to_str().unwrap(),
                    "[daemons.web]\nrun = 'b'\n[daemons.web.port]\nauto = true\nbase = 3000\n",
                ),
            ]))
            .unwrap_err()
            .to_string();
            assert!(err.contains("both use port 3000"), "{err}");
        }

        // Distinct bases are what makes a second instance work.
        let set = load_body(
            "[daemons.main]\npreset = 'postgres'\nversion = '18'\nport = 'auto'\n\
             [daemons.analytics]\npreset = 'postgres'\nversion = '18'\n\
             [daemons.analytics.port]\nauto = true\nbase = 5500\n",
        )
        .unwrap();
        assert_ne!(
            set.daemons["main"].port.unwrap().port,
            set.daemons["analytics"].port.unwrap().port
        );
    }

    /// An `auto` named port takes part in the same check as the primary ports:
    /// a sibling already holding the number it resolves to is named in the error.
    #[test]
    fn an_auto_named_port_cannot_land_on_a_sibling_port() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let load_body = |body: &str| {
            load(&files(&[(
                primary.join("mise.toml").to_str().unwrap(),
                body,
            )]))
        };
        // Distinct bases keep every port apart, and each export carries its own.
        let set = load_body(
            "[daemons.cockroach]\npreset = 'cockroachdb'\nversion = '26'\n\
             [daemons.cockroach.port]\nauto = true\nbase = 26258\n\
             [daemons.cockroach.ports]\nhttp_port = { auto = true, base = 27000 }\n\
             [daemons.nats]\npreset = 'nats'\nversion = '2'\n\
             [daemons.nats.port]\nauto = true\nbase = 4223\n\
             [daemons.nats.ports]\nmonitor_port = { auto = true, base = 28000 }\n",
        )
        .unwrap();
        assert_eq!(
            set.daemons["cockroach"].exports["COCKROACH_HTTP_PORT"],
            "27000"
        );
        assert_eq!(set.daemons["nats"].exports["NATS_MONITOR_PORT"], "28000");

        for (body, expected) in [
            // The same named base for two daemons of one project.
            (
                "[daemons.a]\npreset = 'cockroachdb'\nversion = '26'\nport = 26300\n\
                 [daemons.a.ports]\nhttp_port = { auto = true, base = 27000 }\n\
                 [daemons.b]\npreset = 'cockroachdb'\nversion = '26'\nport = 26301\n\
                 [daemons.b.ports]\nhttp_port = { auto = true, base = 27000 }\n",
                "both use port 27000",
            ),
            // An auto named port against another daemon's primary port.
            (
                "[daemons.a]\npreset = 'cockroachdb'\nversion = '26'\n\
                 [daemons.a.ports]\nhttp_port = { auto = true, base = 4222 }\n\
                 [daemons.b]\npreset = 'nats'\nversion = '2'\nport = 'auto'\n",
                "both use port 4222",
            ),
            // And against another daemon's fixed named port.
            (
                "[daemons.a]\npreset = 'cockroachdb'\nversion = '26'\n\
                 [daemons.a.ports]\nhttp_port = { auto = true, base = 9000 }\n\
                 [daemons.b]\npreset = 'nats'\nversion = '2'\nport = 4300\n\
                 [daemons.b.ports]\nmonitor_port = 9000\n",
                "both use port 9000",
            ),
        ] {
            let err = load_body(body).unwrap_err().to_string();
            assert!(err.contains(expected), "{body:?} produced {err}");
            assert!(err.contains("ports.http_port"), "{err}");
        }

        // Without an `auto` named port nothing changes: two cockroach daemons
        // that both keep the default http_port still load, as before.
        let set = load_body(
            "[daemons.a]\npreset = 'cockroachdb'\nversion = '26'\nport = 26300\n\
             [daemons.b]\npreset = 'cockroachdb'\nversion = '26'\nport = 26301\n",
        )
        .unwrap();
        assert_eq!(set.daemons["a"].exports["A_HTTP_PORT"], "8080");
        assert_eq!(set.daemons["b"].exports["B_HTTP_PORT"], "8080");
    }

    /// A group covers the daemons its project declares. Naming one reached
    /// with `project` is refused rather than silently dropped, because mise
    /// would expand a group the registered configuration does not.
    /// A daemon declared nearer claims its own name. An ancestor's group of the
    /// same word must not take it, or the daemon could not be started by the
    /// short name at all: a group selector never falls back to a daemon.
    #[test]
    fn a_nearer_daemon_outranks_an_ancestors_group_of_the_same_name() {
        let set = load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'child web'\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['api']\n",
            ),
        ]))
        .unwrap();
        // Derived, not spelled out: a root's own path is what the walk compares,
        // and it is not the string the config was written under.
        let child = set.daemons["web"].root.clone();
        let parent = set.daemons["api"].root.clone();
        assert!(
            child != parent && child.starts_with(&parent),
            "the two projects must be nested and distinct for this to mean anything: {child:?} under {parent:?}"
        );
        // From the child, `web` is its daemon, not the parent's group. The word
        // has to come back claimed, not merely unresolved, or a group of the
        // same name in any loaded project answers for it instead.
        assert!(matches!(
            set.resolve_bare(&child, "web"),
            Some(BareName::Daemon)
        ));
        // From the parent, the same word is still that project's group.
        assert!(matches!(
            set.resolve_bare(&parent, "web"),
            Some(BareName::Group)
        ));
    }

    #[test]
    fn a_group_cannot_name_an_imported_daemon() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        referenced_project(
            &mirror,
            "[daemons_settings]\nnamespace = 'mirror'\n[daemons.worker]\nrun = 'exec worker'\n",
        );
        let root = tmp.path().join("app");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let err = load(&files(&[(
            root.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons_settings]\nnamespace = 'app'\n\
                 [daemons.api]\nrun = 'exec api'\n\
                 [daemons.remote]\nproject = '{}'\nname = 'worker'\n\
                 [daemon_groups]\nstack = ['api', 'remote']\n",
                mirror.display()
            ),
        )]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("reaches with `project`"), "{err}");
    }

    #[test]
    fn a_presets_export_is_not_replaced_by_a_derived_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let set = load(&files(&[(
            primary.join("mise.toml").to_str().unwrap(),
            "[daemons_settings]\nnamespace = 'shop'\n\
             [daemons.db]\npreset = 'postgres'\nversion = '18'\n\
             [daemons.database]\nrun = 'gateway'\nport = 8080\n",
        )]))
        .unwrap();
        // The preset publishes DATABASE_URL; the daemon called `database` would
        // derive the same name for its hostname. The preset keeps it.
        assert!(
            set.daemons["db"].exports["DATABASE_URL"].starts_with("postgresql://"),
            "{:?}",
            set.daemons["db"].exports
        );
        assert!(!set.daemons["database"].exports.contains_key("DATABASE_URL"));
        // The daemon still runs and keeps its hostname; only the variable goes.
        assert_eq!(
            set.daemons["database"].host.as_deref(),
            Some("database.shop.localhost")
        );
    }

    /// A hostname collision has a winner only when exactly one side is
    /// imported: that project registers it from its own configuration, which
    /// this project neither sees nor rewrites on its behalf. Saying "pitchfork
    /// routes neither" there would describe a hostname that is in fact served.
    /// Two imported claimants leave pitchfork a contest it will not settle, so
    /// neither is served. Mise cannot stop either project from registering its
    /// own, but the project that can see both must not offer a URL for them.
    #[test]
    fn two_imported_claimants_leave_no_url_to_advertise() {
        let _serial = import_lock();
        let tmp = tempfile::tempdir().unwrap();
        for (dir, port) in [("one", 3000), ("two", 3001)] {
            let project = tmp.path().join(dir).join("api");
            std::fs::create_dir_all(project.join(".git")).unwrap();
            referenced_project(
                &project,
                &format!("[daemons.web]\nrun = 'exec web'\nport = {port}\n"),
            );
        }
        let root = tmp.path().join("app");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let set = load(&files(&[(
            root.join("mise.toml").to_str().unwrap(),
            &format!(
                "[daemons.first]\nproject = '{}'\nname = 'web'\n\
                 [daemons.second]\nproject = '{}'\nname = 'web'\n",
                tmp.path().join("one").join("api").display(),
                tmp.path().join("two").join("api").display(),
            ),
        )]))
        .unwrap();
        let imported: Vec<_> = set.daemons.values().filter(|d| d.imported).collect();
        assert_eq!(imported.len(), 2, "both imports must have resolved");
        for daemon in imported {
            assert!(daemon.host.is_none(), "{} kept a hostname", daemon.name);
        }

        // Each declaring project still registers its own, because its own
        // hierarchy is what writes that file and nothing collides there. The
        // importing project's view is what decides whether a URL is shown, so
        // it withdraws the hostname the narrower view still carries.
        let mut declared = set.clone();
        for daemon in declared.daemons.values_mut() {
            daemon.host = Some("web.api.localhost".into());
            daemon
                .exports
                .insert("WEB_URL".into(), "https://web.api.localhost".into());
        }
        let visible = declared.restricted_to(&set);
        assert_eq!(visible.daemons.len(), set.daemons.len());
        for daemon in visible.daemons.values() {
            assert!(daemon.host.is_none(), "{} still shows a URL", daemon.name);
            assert!(!daemon.exports.contains_key("WEB_URL"));
        }
    }

    #[test]
    fn only_a_lone_imported_side_keeps_a_collided_hostname() {
        assert_eq!(routed_claimant(&[false, false]), None);
        assert_eq!(routed_claimant(&[true, true]), None);
        assert_eq!(routed_claimant(&[true, false]), Some(0));
        // The same pair in the order the other daemon was declared first.
        assert_eq!(routed_claimant(&[false, true]), Some(1));
        // More than two claimants are settled together, not pairwise: the lone
        // imported one is served however many local ones stand against it, and
        // a second imported one leaves the proxy a contest again.
        assert_eq!(routed_claimant(&[false, false, true]), Some(2));
        assert_eq!(routed_claimant(&[true, false, true]), None);
    }

    #[test]
    fn database_presets_stay_off_the_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let set = load(&files(&[(
            primary.join("mise.toml").to_str().unwrap(),
            "[daemons_settings]\nnamespace = 'shop'\n[daemons]\npostgres = '18'\nredis = '8'\n",
        )]))
        .unwrap();
        for name in ["postgres", "redis"] {
            let daemon = &set.daemons[name];
            assert!(daemon.host.is_none(), "{name} is not an HTTP service");
            assert_eq!(daemon.table["proxy"].as_bool(), Some(false));
            assert!(
                !daemon
                    .exports
                    .values()
                    .any(|value| value.starts_with("http")),
                "{name} must not be handed a proxy URL"
            );
        }
        // A preset's own exports still reach the environment, including the one
        // whose name mise would otherwise have generated.
        assert!(set.daemons["postgres"].exports.contains_key("DATABASE_URL"));
        assert!(set.daemons["redis"].exports["REDIS_URL"].starts_with("redis://"));
    }

    #[test]
    fn inherited_namespace_registers_only_within_the_git_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().to_path_buf();
        let repo = outside.join("repo");
        let app = repo.join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        let declared_at = |dir: &Path| {
            let settings = DaemonSettings {
                namespace: Some("shop".into()),
                ..Default::default()
            };
            namespace_dir(
                &IndexMap::from([(dir.to_path_buf(), settings)]),
                &app,
                "shop",
            )
        };
        assert_eq!(declared_at(&repo), Some(repo.clone()));
        assert_eq!(declared_at(&outside), None);
        assert_eq!(declared_at(&app), None);
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".git/modules/app")).unwrap();
        std::fs::write(app.join(".git"), "gitdir: ../.git/modules/app\n").unwrap();
        assert_eq!(declared_at(&repo), Some(repo.clone()));
        // A separate git dir under some other `modules` directory is not a submodule.
        std::fs::create_dir_all(outside.join("modules/app.git")).unwrap();
        std::fs::write(app.join(".git"), "gitdir: ../../modules/app.git\n").unwrap();
        assert_eq!(declared_at(&repo), None);
    }
}
