use crate::config::SettingsExt;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::config::config_file::config_trust_root;
use crate::config::{Settings, config_file, config_files_in_dir, is_global_config};
use crate::file::{display_path, remove_file};
use crate::toolset::{ResolveOptions, ToolsetBuilder};
use crate::ui::style::{self, display_path_escaped};
use crate::{backend, config, dirs, env, file};
use itertools::Itertools;
use jdx_err::{Result, bail};
use path_absolutize::Absolutize;
use std::sync::Arc;

/// Mark a config file as trusted
///
/// Trust lets mise load the parts of a config file that can run code or change
/// your environment. A mise command you type in a terminal, with stdin, stdout
/// and stderr all on it, trusts the project's config for you and says so, unless
/// paranoid mode's `config` category is on or the config belongs to another
/// account. Otherwise mise prompts, skips the file, or fails with an
/// untrusted-config error when it cannot prompt.
///
/// A file with no template syntax that contains only `min_version`, `[tools]`
/// entries with plain version strings (or arrays of them), and `[tasks]` in
/// which no task lists `secrets` does not need trust unless paranoid mode is on.
/// Commands that run project code (`mise run`, the `mise <task>` shorthand,
/// `mise install`, `mise exec`, `mise watch`, and
/// `mise daemons start|restart|register`) trust their active config
/// automatically.
///
/// In paranoid mode, `mise trust` with no path also trusts the env files and
/// scripts that config reads (`env._.file`, `env._.source` and the `env_file`
/// setting), which have trust of their own. Give a file's path to trust only
/// that file.
///
/// Trusting a config file in a repository's main checkout also trusts the same
/// path in its git worktrees. `--worktrees` trusts it in every checkout of the
/// repository instead, from any of them, which is how worktrees of a bare
/// repository share trust. Paranoid mode (https://mise.jdx.dev/paranoid.html)
/// turns off automatic and worktree trust and requires trust, tied to the
/// file's contents, for every config outside the global and system config.
/// See https://mise.jdx.dev/security.html#configuration-trust
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise trust"###,
        help = r###"Trust the nearest untrusted config in this directory or a parent, and in paranoid mode the env files it reads"###
    ),
    example(
        r###"mise trust ~/src/app/mise.toml"###,
        help = r###"Trust a specific file"###
    ),
    example(
        r###"mise trust --worktrees"###,
        help = r###"Trust the nearest config here in every worktree of this git repository"###
    ),
    example(
        r###"mise trust --show"###,
        help = r###"List configs here and above with their trust status"###
    )
)]
pub(crate) struct Trust {
    /// The config file whose trust status to change
    #[usage(value_hint = ValueHint::FilePath, verbatim_doc_comment)]
    config_file: Option<PathBuf>,

    /// Trust all config files in the current directory, its parents, and its subdirectories
    ///
    /// Subdirectories are walked respecting .gitignore, skipping hidden directories
    /// and common build and dependency directories (node_modules, vendor, target,
    /// dist, build).
    #[usage(long, short, conflicts = &["ignore", "untrust"])]
    all: bool,

    /// Do not trust this config and ignore it in the future
    #[usage(long, conflicts = "untrust")]
    ignore: bool,

    /// Show the trust status of config files in the current directory and its parents
    ///
    /// Does not trust or untrust any files.
    #[usage(long)]
    show: bool,

    /// Remove explicit trust for this config
    #[usage(long)]
    untrust: bool,

    /// Trust this config in every checkout of its git repository
    ///
    /// Covers the same path in the main checkout and in every linked worktree,
    /// including worktrees created later and worktrees of a bare repository.
    /// A config at another path in a worktree still needs its own trust. With
    /// `--untrust`, removes this grant. Not available in paranoid mode, which
    /// ties trust to each file's contents.
    #[usage(long, conflicts = &["all", "ignore", "show"])]
    worktrees: bool,

    /// The config filenames to look for, which in paranoid mode include the
    /// idiomatic version files that need trust there.
    #[usage(skip)]
    config_filenames: Vec<String>,
}

impl Trust {
    pub(crate) async fn run(mut self) -> Result<()> {
        // Only a command that looks for config itself needs the filenames, and
        // finding them loads the tool backends. Untrusting or ignoring a directory looks for
        // the project's configs, in paranoid mode its idiomatic version files among them.
        if self.show
            || self.all
            || self.config_file.is_none()
            || ((self.untrust || self.ignore) && !self.named_file())
        {
            self.config_filenames = config::trust_config_filenames().await;
        }
        if self.show {
            return self.show().await;
        }
        let mut descendants = vec![];
        if self.worktrees {
            self.worktrees()?;
            if self.untrust {
                return Ok(());
            }
        } else if self.untrust {
            return untrust_config_file(
                self.config_file()?,
                self.named_file(),
                self.named_dir(),
                &self.config_filenames,
            );
        } else if self.ignore {
            return self.ignore();
        } else if self.all {
            // Each is already a trust root, which `trust` would resolve again to a file in it.
            while self.trust_next_config()? {}
            // Env files need trust whether or not their project's config was already trusted.
            descendants = self.get_descendants();
            // Each found config is trusted by the root the scan checked, as the ancestor pass
            // does. Taking it as a file the user named would, with only `env_files` on, approve
            // one whose name only a `.miserc.toml` declares as an env file and leave its project
            // untrusted.
            for p in self.get_untrusted_descendants() {
                Self::trust_root(&config_trust_root(&p), &p)?;
            }
            Self::trust_env_files().await?;
            Self::trust_descendant_env_files(&descendants)?;
        } else if self.config_file.is_some() {
            self.trust().await?;
        } else {
            // With no path, trust what the project loads: its config and, in paranoid mode, the
            // env files and scripts that config reads.
            let config = self.trust_next_config()?;
            let env_files = Self::trust_env_files().await?;
            if !config && env_files == 0 {
                match untrusted_flake() {
                    Some(hint) => warn!("No untrusted config or environment files found. {hint}"),
                    None => warn!("No untrusted config or environment files found."),
                }
            }
        }
        let dir = match self.config_file.as_deref() {
            Some(_) => self.named_dir(),
            None => dirs::CWD.as_deref(),
        };
        crate::shims::register_trusted_configs(dir, || {
            let versions = config_file::enabled_registry_version_files();
            let files_in = |dir: &Path| {
                let mut files = config_files_in_dir(dir);
                files.extend(config::config_paths_in_dir_with_filenames(dir, &versions));
                files
            };
            let in_root = |path: &Path| {
                let Ok(path) = std::path::absolute(path) else {
                    return vec![];
                };
                let root = config_trust_root(&path);
                let mut files = files_in(&config_file::config_root::project_by_name(&path));
                files.insert(path);
                files
                    .into_iter()
                    .filter(|file| config_trust_root(file) == root)
                    .collect()
            };
            if let Some(dir) = self.named_dir() {
                return files_in(dir).into_iter().collect();
            }
            if let Some(path) = &self.config_file {
                // A named file can also be an env file or a task script.
                return if config::has_own_config_filename(path)
                    || versions.iter().any(|name| path.ends_with(name))
                {
                    in_root(path)
                } else {
                    vec![]
                };
            }
            let filenames = self
                .config_filenames
                .iter()
                .chain(&versions)
                .unique()
                .cloned()
                .collect_vec();
            let mut paths = config::load_config_paths(&filenames, false);
            // The descendant scan keeps just one representative per trust root.
            for path in descendants {
                paths.extend(in_root(&path));
            }
            paths
        })
        .await;
        Ok(())
    }

    pub(crate) fn clean() -> Result<()> {
        // The scan asks whether each entry's target exists, which can stall on an offline
        // network share, so it runs without the trust lock and only the removal holds it, asking
        // again for the entries the scan found stale and no others. Holding it there also keeps
        // the removal from taking the temporary file a trust write is about to rename over a
        // `.hash` sidecar. A state directory where the lock cannot be taken,
        // such as a read-only one, does not stop the prune: it leaves those files alone.
        let stale = Self::stale_in(&dirs::TRUSTED_CONFIGS)?;
        let lock = config_file::lock_trust_records()
            .inspect_err(|err| debug!("pruning trust records without the lock: {err}"));
        Self::remove_stale(stale, lock.is_ok())?;
        drop(lock);
        let stale = Self::stale_in(&dirs::IGNORED_CONFIGS)?;
        Self::remove_stale(stale, false)
    }

    /// Finds the entries whose target is gone, for [`Self::remove_stale`] to remove.
    ///
    /// Resolve first. Asking whether the *entry* exists answers the wrong question: mise records
    /// these as symlinks on unix and, since Windows symlinks need a privilege mise does not
    /// require, as plain files holding the path there (`file::make_symlink_or_file`). A plain file
    /// always exists no matter what it records, so on Windows this pruned nothing at all — while
    /// `mise prune --configs` says it removes "tracked and trusted configuration links that point
    /// to nonexistent configurations".
    ///
    /// `Tracker::clean_in` is the same shape, one line above the call to this in
    /// `Prune::prune_configs`. The one difference is deliberate: it asks `is_file()` because it
    /// records config files, and a trust root is a **directory**, so the same question here would
    /// delete every entry.
    ///
    /// Not everything in the directory is an entry. `config_file::trust` writes a `.hash` beside
    /// one in paranoid mode, with an `.env-file` marker for an env file it approves, and
    /// `mark_as_monorepo_root` writes a `.monorepo` marker; those hold a checksum or nothing at
    /// all, not a path, so they are skipped here and removed with the
    /// entry they belong to — the way `config_file::untrust` already removes them all together.
    ///
    /// Nor is the temporary file a trust write renames over a `.hash` sidecar; it is listed
    /// apart, for the removal to decide on.
    fn stale_in(dir: &Path) -> Result<Vec<Stale>> {
        let mut stale = vec![];
        if !dir.is_dir() {
            return Ok(stale);
        }
        for path in file::ls(dir)? {
            if is_trust_hash_in_writing(&path) {
                stale.push(Stale::HashInWriting(path));
                continue;
            }
            if is_trust_metadata(&path) {
                continue;
            }
            let Some(seen) = EntryStamp::of(&path)? else {
                continue; // gone since the listing
            };
            if target_is_gone(&path, &seen.target) {
                stale.push(Stale::Entry(path, Box::new(seen)));
            }
        }
        Ok(stale)
    }

    /// Removes what [`Self::stale_in`] found: an entry, with its metadata, only if it and the
    /// metadata are still what the scan judged and its target is still gone. A `mise trust`
    /// since the scan replaces the record or, when the record already points at the right path,
    /// rewrites only its `.hash` and markers; either way the entry stays, as does one whose
    /// project has come back. Only these entries' targets are looked at again, not every
    /// entry's. `locked` says whether the caller holds
    /// `config_file::lock_trust_records`, which every write of a `.hash` sidecar holds from
    /// start to rename: with it, a temporary file still there is what a crash left behind and is
    /// removed; without it, it may be a write in progress and is left alone.
    fn remove_stale(stale: Vec<Stale>, locked: bool) -> Result<()> {
        for stale in stale {
            match stale {
                Stale::HashInWriting(path) => {
                    if locked {
                        remove_if_present(&path)?;
                    }
                }
                Stale::Entry(path, seen) => {
                    if EntryStamp::of(&path)?.as_ref() != Some(&*seen) {
                        debug!("keeping {}: changed since the scan", display_path(&path));
                        continue;
                    }
                    if !target_is_gone(&path, &seen.target) {
                        debug!("keeping {}: its target is back", display_path(&path));
                        continue;
                    }
                    remove_if_present(&path)?;
                    for ext in TRUST_METADATA_EXTENSIONS {
                        remove_if_present(&config_file::with_appended_extension(&path, ext))?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Something in a trust or ignore directory that [`Trust::clean`] means to remove.
enum Stale {
    /// An entry whose target is gone, as the scan saw it.
    Entry(PathBuf, Box<EntryStamp>),
    /// The temporary file of a `.hash` sidecar's write.
    HashInWriting(PathBuf),
}

/// What a trust entry was when the prune scanned it: the path it records, the record file
/// itself and the metadata beside it, so an entry rewritten since, even with the same path, is
/// told apart, as is one whose `.hash` or markers alone were. mise writes a record and a `.hash`
/// by renaming a new file over the old, which on unix gives it a new inode.
#[derive(Debug, PartialEq)]
struct EntryStamp {
    target: Option<PathBuf>,
    record: FileStamp,
    metadata: [Option<FileStamp>; TRUST_METADATA_EXTENSIONS.len()],
}

impl EntryStamp {
    /// The stamp of the entry at `path`, or `None` when there is none. Reads only the entry and
    /// its metadata, never its target.
    fn of(path: &Path) -> Result<Option<Self>> {
        let Some(record) = FileStamp::of(path)? else {
            return Ok(None);
        };
        let mut metadata = [None, None, None, None];
        for (stamp, ext) in metadata.iter_mut().zip(TRUST_METADATA_EXTENSIONS) {
            *stamp = FileStamp::of(&config_file::with_appended_extension(path, ext))?;
        }
        Ok(Some(Self {
            target: file::resolve_symlink(path)?,
            record,
            metadata,
        }))
    }
}

/// Which file is at a path, as far as its metadata tells, without following a link.
#[derive(Debug, PartialEq)]
struct FileStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: (u64, u64),
}

impl FileStamp {
    fn of(path: &Path) -> Result<Option<Self>> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        Ok(Some(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            inode,
        }))
    }
}

/// Whether `target`, the path the entry `entry` records, is gone, so the entry can be pruned.
/// `try_exists` rather than `exists`, which reports a metadata error — an offline network
/// share, a home directory that is not unlocked — as "not there". Keep the entry when the
/// answer is unknown: prune removes records, and losing trust for a project that does exist is
/// the costlier mistake.
fn target_is_gone(entry: &Path, target: &Option<PathBuf>) -> bool {
    match target {
        Some(target) => !target.try_exists().unwrap_or_else(|err| {
            debug!("keeping {}: {err}", display_path(entry));
            true
        }),
        None => true,
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => remove_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The suffixes `config_file` appends to a trust entry for the metadata that belongs to it.
const TRUST_METADATA_EXTENSIONS: [&str; 4] = [
    "hash",
    "monorepo",
    config_file::ENV_FILE_APPROVAL,
    config_file::FILE_APPROVAL,
];

/// Whether a file in the trust directory is the temporary file of a `.hash` sidecar's write.
fn is_trust_hash_in_writing(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(config_file::is_trust_hash_in_writing)
}

/// Whether a file in the trust directory is metadata for an entry rather than an entry itself.
fn is_trust_metadata(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            TRUST_METADATA_EXTENSIONS
                .iter()
                .any(|ext| name.ends_with(&format!(".{ext}")))
        })
}

/// The config `--ignore` and `--untrust` act on when no path is given: the nearest project
/// config among `filenames`, never global or system config. Trust does not apply to those, and
/// once no project config is left in the load list its first entry is the global one; ignoring
/// it would stop mise loading it, dropping every setting held there, including the global-only
/// `paranoid`. `filenames` comes from [`config::trust_config_filenames`], so in paranoid mode
/// this also finds the idiomatic version files `mise trust` trusts there.
fn nearest_local_config_file(filenames: &[String]) -> Option<PathBuf> {
    config::load_config_paths(filenames, false)
        .into_iter()
        .find(|p| !is_global_config(p))
}

/// How to trust the flake project around the current directory, if it has no trust yet. Plain
/// `mise trust` only trusts files that mise loads, and a flake is used only by commands for it.
fn untrusted_flake() -> Option<String> {
    #[cfg(nix_store)]
    if Settings::get().experimental && !Settings::get().paranoid.config() {
        let root = backend::nix_flake::untrusted_project()?;
        return Some(format!(
            "The flake project at {} is not trusted either. Review it, then {}",
            display_path_escaped(&root),
            config_file::project_dir_trust_hint(&root)
        ));
    }
    None
}

/// The trust roots `--ignore` and `--untrust` act on for `path`, whose own trust root is `cfr`.
/// The project's root comes first.
///
/// A file the user named stands only for its own root. Otherwise, given a directory or no path, a
/// project stands for the config roots nested in it, a conf.d folder or `.config/mise`, whichever
/// of its files was picked: the project's root and each nested root it holds now, including one
/// whose only configs are for another environment. That way a file the project ships in such a
/// folder cannot take the refusal for itself and leave the project trusted.
///
/// In paranoid mode, where each config is its own trust root, the project stands for each of
/// its configs on disk instead: those in its nested roots, those for any environment, and the
/// files in `filenames` there, such as idiomatic version files. A config reached through a link
/// inside the project is left out, even the one picked: paranoid mode refuses it whatever its
/// target's record says, and that record is the target's, so acting on it would revoke or ignore
/// the config in the checkout the link points to. So is a name that is not on disk, such as the
/// default name picked for a directory whose only config is an idiomatic version file. The list
/// is empty when nothing else is left.
///
/// A picked file that is global config stands only for itself, since its root is the home
/// directory and a sweep from there would reach the configs of another project. In paranoid
/// mode the sweep is per file, so it starts from the directory instead, as [`paranoid_project`]
/// finds it, and leaves the global files out, those of every environment: a directory whose
/// only config is global config itself still stands for that file.
fn refused_roots(
    path: &Path,
    cfr: &Path,
    named_file: bool,
    named_dir: Option<&Path>,
    filenames: &[String],
) -> Vec<PathBuf> {
    if named_file {
        return vec![cfr.to_path_buf()];
    }
    if Settings::get().paranoid.config() {
        let Some(project) = paranoid_project(path, named_dir) else {
            return vec![cfr.to_path_buf()];
        };
        let roots: Vec<PathBuf> = std::iter::once(cfr.to_path_buf())
            .chain(config::project_config_files(&project, filenames))
            .filter(|file| {
                file.is_file()
                    && !is_global_config(file)
                    && !config::is_global_config_for_any_env(file)
                    && config_file::config_root::linked_project(file).is_none()
                    && config_file::config_project(file) == project
            })
            .unique()
            .collect();
        // A directory whose only config is global config itself stands for that file, as it
        // would named.
        if roots.is_empty()
            && is_global_config(path)
            && config_file::config_root::linked_global_project(path).is_none()
        {
            return vec![cfr.to_path_buf()];
        }
        return roots;
    }
    if is_global_config(path) {
        return vec![cfr.to_path_buf()];
    }
    let mut roots = project_roots(path, cfr);
    let project = roots[0].clone();
    for file in config::config_files_in_dir_for_any_env(&project) {
        if !is_global_config(&file) {
            let root = config_trust_root(&file);
            if root.starts_with(&project) {
                roots.push(root);
            }
        }
    }
    roots.into_iter().unique().collect()
}

/// The project whose configs a paranoid untrust or ignore of a directory, or with no path, acts
/// on, from the file picked there. When that file is a project's link to global config, it is the
/// project that holds the link. When it is global config itself, such as the config in a dotfiles
/// checkout that the global config dir links to, it is `named_dir`, the directory the user named,
/// and no more: naming the global config dir must not reach the home directory's configs. Either
/// way the project's other configs are found whichever file was picked, and the sweep leaves the
/// global files out. `None` for global config picked with no directory named.
fn paranoid_project(path: &Path, named_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(project) = config_file::config_root::linked_global_project(path) {
        return Some(project);
    }
    if is_global_config(path) {
        return Some(named_dir?.absolutize().ok()?.to_path_buf());
    }
    Some(config_file::config_project(path))
}

/// The error for `mise trust --ignore` of global config, which trust does not apply to.
fn global_config_ignore_refused(path: &Path) -> jdx_err::Report {
    jdx_err::err!(
        "{} is global config, which cannot be ignored with `mise trust --ignore`. \
         Use the `ignored_config_paths` setting instead.",
        display_path_escaped(path)
    )
}

/// The project that `path` belongs to, then `cfr` when that is a root nested in it: the roots
/// that stand for the project itself, without the other roots nested in it.
fn project_roots(path: &Path, cfr: &Path) -> Vec<PathBuf> {
    let project =
        config_file::config_root::nested_root_project(path).unwrap_or_else(|| cfr.to_path_buf());
    [project, cfr.to_path_buf()].into_iter().unique().collect()
}

/// The nested roots of the project at `roots[0]` that have a trust record but are not in
/// `roots`, the roots [`refused_roots`] found from the configs on disk. A nested root whose
/// configs the checkout lacks, such as one another branch adds, keeps its record, so untrusting
/// the project removes it as well: otherwise the approval would outlive the project's and count
/// again once that branch is checked out. An ignore needs no such search, since the project's
/// ignore already covers the nested roots that arrive later.
fn recorded_nested_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let project = canonical(&roots[0]);
    let known: HashSet<PathBuf> = roots.iter().map(|root| canonical(root)).collect();
    config_file::trusted_paths_below(&project)
        .into_iter()
        .filter(|recorded| {
            // A record names a root, not a config in it, so ask where a config there would go:
            // the record is a nested root of the project when that root is the recorded path
            // itself and the project holds it. Both are decided from the recorded path's
            // components alone: a link that has since replaced the root must not take its record
            // out of the project, or the approval would outlive the project's and count again
            // once the directory comes back.
            let probe = recorded.join("mise.toml");
            !known.contains(recorded)
                && config_file::config_root::config_root_by_name(&probe) == *recorded
                && config_file::config_root::project_by_name(&probe) == project
        })
        .collect()
}

/// The trust root that `mise trust` records for `path`, which `--ignore` and `--untrust` act on.
/// A directory or no path stands for the project, whichever file in it the names in effect
/// pick: with only `env_files` on, a name that `.miserc.toml` added would otherwise make that
/// file its own root and leave the project's record in place.
fn cli_trust_root(path: &Path, named_file: bool) -> PathBuf {
    if named_file {
        config_file::trust_root_for_cli(path)
    } else {
        config_trust_root(path)
    }
}

/// Whether `mise trust` without a path or with `--all` has to act on the trust root `ctr`, which
/// loading would refuse. A config paranoid mode reaches through a link inside a project is
/// judged as loading judges it, by that project, whatever record its target has: when the
/// project is not trusted (`trusted_config_paths` can trust it), `mise trust` fails on it with
/// that reason instead of finishing as if nothing were left.
fn needs_trust(ctr: &Path) -> bool {
    if config_file::ensure_trust_can_approve(ctr).is_err() {
        !config_file::is_path_trusted(ctr)
    } else {
        !config_file::is_trusted(ctr)
    }
}

/// The ignored project that holds the root nested in it where `config` is, which `mise trust` of
/// that root has to lift as well: `--ignore` of a directory or with no path records the project
/// alone, and the project's ignore keeps the nested root refused whatever its own record says.
/// In paranoid mode each file is ignored by itself.
fn ignored_project(config: &Path) -> Option<PathBuf> {
    if Settings::get().paranoid.config() || !config_file::project_is_ignored(config) {
        return None;
    }
    config_file::config_root::nested_root_project(config)
}

/// Warns about each root an untrust or ignore acted on that `trusted_config_paths` still trusts.
/// A nested root can be listed there without its project. One inside a root already named is
/// covered by that warning.
///
/// The roots come resolved: a recorded one is given as its record holds it, since resolving it
/// again would follow a link that has since replaced it.
fn warn_trusted_via_settings(roots: &[PathBuf]) {
    let mut warned: Vec<PathBuf> = vec![];
    for root in roots {
        let root = root.clone();
        if warned.iter().any(|w| root.starts_with(w))
            || !Settings::get()
                .trusted_config_paths()
                .any(|p| root.starts_with(p))
        {
            continue;
        }
        warn!(
            "{} is trusted via settings so it will still be trusted.",
            display_path_escaped(&root)
        );
        warned.push(root);
    }
}

/// `named_dir` is the directory the user named, if they named one, which bounds a sweep started
/// from global config picked there (see [`paranoid_project`]).
pub(super) fn untrust_config_file(
    config_file: Option<PathBuf>,
    named_file: bool,
    named_dir: Option<&Path>,
    filenames: &[String],
) -> Result<()> {
    let path = match config_file {
        Some(filename) => filename,
        None => match nearest_local_config_file(filenames) {
            Some(path) => path,
            None => {
                warn!("No trusted config files found.");
                return Ok(());
            }
        },
    };
    let cfr = cli_trust_root(&path, named_file);
    let roots = refused_roots(&path, &cfr, named_file, named_dir, filenames);
    // An approval of a config the checkout lacks, such as one only another branch has, goes with
    // the project's, so it asks again when that branch brings the config back.
    let recorded: Vec<PathBuf> = if named_file {
        vec![]
    } else if Settings::get().paranoid.config() {
        paranoid_project(&path, named_dir)
            .map(|project| {
                config_file::trusted_configs_of_project(&project)
                    .into_iter()
                    .filter(|recorded| {
                        !roots
                            .iter()
                            .any(|root| root.canonicalize().is_ok_and(|root| root == *recorded))
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else if is_global_config(&path) {
        vec![]
    } else {
        // A config write records trust for the file it wrote, so those records go with the
        // project's as well.
        let mut recorded = recorded_nested_roots(&roots);
        if let Some(project) = roots.first() {
            // Only records of files: a directory below the project is a nested root, found
            // above, or a project of its own that keeps its trust.
            recorded.extend(
                config_file::trusted_configs_of_project(project)
                    .into_iter()
                    .filter(|recorded| !recorded.is_dir() || config_file::is_file_record(recorded)),
            );
        }
        recorded
            .into_iter()
            .filter(|recorded| {
                !roots
                    .iter()
                    .any(|root| root.canonicalize().is_ok_and(|root| root == *recorded))
            })
            .unique()
            .collect()
    };
    // In paranoid mode a project whose only configs are reached through links has none to revoke.
    if roots.is_empty() && recorded.is_empty() {
        warn!("No trusted config files found.");
        return Ok(());
    }
    for root in &roots {
        config_file::untrust(root)?;
    }
    // A record holds its path as it was resolved when it was written, and is revoked as it holds
    // it. Resolving it again would follow a link that has since replaced the config, to the record
    // of what the link leads to, which can be another checkout's.
    for identity in &recorded {
        config_file::untrust_recorded(identity)?;
    }
    // The file named may have a record of its own, from a config write or because `mise trust`
    // approved it as well as its root when only `env_files` is on. A config write's record is
    // left alone behind a link out of the project: it belongs to what the link leads to.
    if path.is_file()
        && path != cfr
        && !Settings::get().paranoid.config()
        && ((named_file && Settings::get().paranoid.env_files())
            || config_file::config_root::linked_project(&path).is_none())
    {
        config_file::untrust(&path)?;
    }
    let untrusted: Vec<PathBuf> = roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
        .chain(recorded)
        .collect();
    for root in &untrusted {
        info!("untrusted {}", display_path_escaped(root));
    }
    warn_trusted_via_settings(&untrusted);

    // Outside paranoid mode the project's root comes first and is on disk.
    if !Settings::get().paranoid.config()
        && let Some(cfr) = roots.first().and_then(|root| root.canonicalize().ok())
        && let Some(main_path) = crate::git::main_checkout_equivalent(&cfr)
        && config_file::is_trusted(&main_path)
    {
        warn!(
            "{} is a git worktree of {} which is trusted, so it will still be trusted. Untrust that path or use `mise trust --ignore`.",
            display_path_escaped(&cfr),
            display_path_escaped(&main_path)
        );
    }

    // A grant for every worktree is recorded on the root `mise trust --worktrees` picked, which can
    // be the project or one of its nested roots, so each root untrusted here is looked up.
    if !Settings::get().paranoid.config() {
        for root in roots
            .iter()
            .filter(|root| config_file::is_trusted_in_worktrees(root))
        {
            let root = root.canonicalize().unwrap_or_else(|_| root.clone());
            // The command names the root: without a path it would act on the nearest config, whose
            // root can be another one, such as a nested root left after the project's own config
            // was removed. The path is absolute, since a quoted `~` would not expand.
            warn!("{}", worktrees_grant_hint(&root, cfg!(windows)));
        }
    }

    Ok(())
}

/// The warning that `root` is still trusted through a grant for all worktrees, with the command
/// that removes the grant. Like [`script_target_hint`], the command quotes `root` with
/// [`shell_arg`] on Unix and, on Windows, only for the shell `MISE_SHELL` names; when no quoting
/// is known to be safe there, it names the path on its own, with control characters escaped.
fn worktrees_grant_hint(root: &Path, windows: bool) -> String {
    let argument = if windows {
        config_file::shell_path_argument(root)
    } else {
        Some(shell_arg(root))
    };
    let lead = format!(
        "{} is trusted in all worktrees of its git repository, so it will still be trusted.",
        display_path_escaped(root)
    );
    match argument {
        Some(arg) => {
            format!("{lead} Use `mise trust --untrust --worktrees {arg}` or `mise trust --ignore`.")
        }
        None => format!(
            "{lead} Run `mise trust --untrust --worktrees` with the path {}, quoted for your shell, or use `mise trust --ignore`.",
            style::escape_controls(&root.display().to_string())
        ),
    }
}

/// The hint that tells a user who named a link to a task script to approve its target instead.
/// On Unix the command quotes `target` for bash and zsh with [`shell_arg`]. On Windows, where
/// PowerShell and cmd.exe read those quotes differently, the path is quoted only for the shell
/// `MISE_SHELL` names, as the `mise untrust` hint does; when no quoting is known to be safe there,
/// the hint names the path on its own, with control characters escaped, and prints no command.
fn script_target_hint(target: &Path, windows: bool) -> String {
    let argument = if windows {
        config_file::shell_path_argument(target)
    } else {
        Some(shell_arg(target))
    };
    let lead = "If a task runs it as its script, approve the file it leads to instead:";
    match argument {
        Some(arg) => format!("{lead} `mise trust {arg}`"),
        None => format!(
            "{lead} run `mise trust` with the path {}, quoted for your shell.",
            style::escape_controls(&target.display().to_string())
        ),
    }
}

/// `path` as one argument for a command printed to the terminal, decoding back to the same path
/// when pasted. A plain path is single-quoted, so no part of it, such as a brace expression, is
/// expanded. A path with a control character or, on Unix, bytes that are not UTF-8 is written in
/// `$'...'` quoting with a `\xHH` escape for each such byte, which bash and zsh decode to the same
/// bytes in any locale. Either way the printed command stays terminal-safe.
fn shell_arg(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().into_owned().into_bytes();
    let plain = std::str::from_utf8(&bytes)
        .ok()
        .filter(|text| !text.chars().any(char::is_control));
    if let Some(text) = plain {
        return format!("'{}'", text.replace('\'', r"'\''"));
    }
    let mut quoted = String::from("$'");
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => quoted.push_str(r"\\"),
                '\'' => quoted.push_str(r"\'"),
                // Each UTF-8 byte gets its own `\xHH`: a `\u` escape decodes per locale, and bash
                // leaves it as text under `LC_ALL=C`.
                c if c.is_control() => {
                    for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                        quoted.push_str(&format!(r"\x{byte:02x}"));
                    }
                }
                c => quoted.push(c),
            }
        }
        for byte in chunk.invalid() {
            quoted.push_str(&format!(r"\x{byte:02x}"));
        }
    }
    quoted.push('\'');
    quoted
}

/// The config file a user-supplied path refers to, or `None` when none was given.
///
/// The path has to exist. Trusting is not done against the path as typed: it is resolved to a
/// trust root first, and `config_root` does that by counting path components, never by looking at
/// the filesystem. A path that is not there therefore used to resolve to its *parent*, and mise
/// would trust or untrust that instead — exit 0, `trusted <parent>`, and a typo silently granting
/// trust to a directory nobody named.
///
/// Existence is the whole check. A directory with no config file in it yet still resolves, since
/// its trust root is the directory itself and trusting a project before writing its `mise.toml`
/// is a real thing to want.
pub(super) fn resolve_config_file(config_file: Option<&PathBuf>) -> Result<Option<PathBuf>> {
    let Some(config_file) = config_file else {
        return Ok(None);
    };
    if !config_file.exists() {
        bail!(
            "Path does not exist: {}\n\
             mise resolves this to a trust root before recording anything, and that resolution is \
             lexical — a path that is not there would act on its parent directory instead.",
            display_path_escaped(config_file)
        );
    }
    // Resolving to a trust root drops a `..` by name, while the system resolves one that goes up
    // from a link beside where the link leads: the root would be another directory than the one
    // the path names. Refused in either mode, before a record is written or removed.
    config_file::refuse_config_through_parent_dir_out_of_link(config_file)?;
    Ok(Some(if config_file.is_dir() {
        config_files_in_dir(config_file)
            .last()
            .cloned()
            .unwrap_or(config_file.join(&*env::MISE_DEFAULT_CONFIG_FILENAME))
    } else {
        config_file.clone()
    }))
}

impl Trust {
    /// `--worktrees`: trust, or with `--untrust` stop trusting, a config's path in every checkout
    /// of its git repository.
    fn worktrees(&self) -> Result<()> {
        if Settings::get().paranoid.config() {
            bail!(
                "`mise trust --worktrees` is not available in paranoid mode, which ties trust to \
                 each config file's contents. Run `mise trust` in each worktree instead."
            );
        }
        // A config ignored here still counts: it is the one the user means, and
        // the grant for every worktree is separate from this checkout's ignore.
        let nearest = || {
            config::load_config_paths(&self.config_filenames, true)
                .into_iter()
                .find(|p| !is_global_config(p))
        };
        let path = match self.config_file()? {
            Some(filename) => filename,
            None => match nearest() {
                Some(path) => path,
                None => bail!("No config file found to trust."),
            },
        };
        if is_global_config(&path) {
            bail!(
                "{} is global config, which is always trusted.",
                display_path_escaped(&path)
            );
        }
        let root = match self.named_dir() {
            // A grant is recorded on the root it was made for, so naming that directory revokes
            // it, even when the config picked in it now belongs to a nested root.
            Some(dir) if self.untrust && config_file::is_trusted_in_worktrees(dir) => {
                dir.to_path_buf()
            }
            _ => config_trust_root(&path),
        };
        let shown = display_path_escaped(&root.canonicalize()?);
        if self.untrust {
            if config_file::untrust_in_worktrees(&root)? {
                info!("untrusted {shown} in all worktrees");
            } else {
                warn!("{shown} was not trusted in all worktrees.");
            }
            if config_file::is_trusted(&root) {
                warn!(
                    "{shown} is still trusted here. Run `mise trust --untrust` to remove that too."
                );
            }
            return Ok(());
        }
        let Some(repo) = config_file::trust_in_worktrees(&root)? else {
            bail!(
                "{shown} is not in a checkout of a git repository. Run `mise trust` without \
                 --worktrees to trust it here."
            );
        };
        info!(
            "trusted {shown} in all worktrees of {}",
            display_path_escaped(&repo)
        );
        Ok(())
    }

    fn ignore(&self) -> Result<()> {
        let path = match self.config_file()? {
            Some(filename) => filename,
            None => match nearest_local_config_file(&self.config_filenames) {
                Some(path) => path,
                None => {
                    warn!("No trusted config files found.");
                    return Ok(());
                }
            },
        };
        // Also when the user named the path: a symlink inside a project can resolve to the
        // global config, and outside paranoid mode its trust root is the home directory. In
        // paranoid mode a directory whose picked file is such a link stands for the project that
        // holds it, whose other configs are ignored.
        let paranoid = Settings::get().paranoid.config();
        let project = paranoid
            .then(|| paranoid_project(&path, self.named_dir()))
            .flatten();
        if is_global_config(&path) && (self.named_file() || project.is_none()) {
            return Err(global_config_ignore_refused(&path));
        }
        let cfr = cli_trust_root(&path, self.named_file());
        let roots = refused_roots(
            &path,
            &cfr,
            self.named_file(),
            self.named_dir(),
            &self.config_filenames,
        );
        // A directory whose only config is global config itself stands for that file.
        if roots.iter().any(|root| is_global_config(root)) {
            return Err(global_config_ignore_refused(&path));
        }
        if roots.is_empty() {
            warn!(
                "{} has no config of its own to ignore: paranoid mode refuses a config reached \
                 through a link in it whatever the link leads to.",
                display_path_escaped(
                    &project.unwrap_or_else(|| config_file::config_project(&path))
                )
            );
            return Ok(());
        }
        // The project's ignore covers every root nested in it, also one that arrives later
        // (`project_is_ignored`), so the nested roots get no ignore of their own, the one this
        // picked file is in included. That keeps the project's ignore apart from one the user
        // gave a nested root by naming its file: `mise trust` of the project lifts the first and
        // leaves the second, and a nested root the user approved counts again.
        let ignored = if self.named_file() || paranoid {
            roots.clone()
        } else {
            project_roots(&path, &cfr)[..1].to_vec()
        };
        for root in &ignored {
            config_file::add_ignored(root.clone())?;
        }
        // `mise trust` also approved the file itself when only `env_files` is on.
        if path.is_file()
            && path != cfr
            && Settings::get().paranoid.env_files()
            && !Settings::get().paranoid.config()
        {
            config_file::add_ignored(path.clone())?;
        }
        for root in &ignored {
            info!("ignored {}", display_path_escaped(&root.canonicalize()?));
        }
        let roots: Vec<PathBuf> = roots
            .iter()
            .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
            .collect();
        warn_trusted_via_settings(&roots);
        Ok(())
    }
    async fn trust(&self) -> Result<()> {
        let (path, found) = match self.config_file()? {
            // A directory is the project whichever file in it the names in effect pick.
            Some(filename) => (cli_trust_root(&filename, self.named_file()), filename),
            None => match self.get_next_untrusted() {
                Some(next) => next,
                None => {
                    warn!("No untrusted config files found.");
                    return Ok(());
                }
            },
        };
        // The config found is checked as written, as loading checks it: its trust root has lost
        // a `..` that goes up from a link.
        config_file::refuse_config_through_parent_dir_out_of_link(&found)?;
        // A task's script is judged as a script whatever its name, as its run is: a dot-named
        // link to a file in the project, such as `.deploy`, is not linked out, and a dot-named
        // script below a link out of the project is. Only paranoid mode refuses either.
        if Settings::get().paranoid.config()
            && self.named_file()
            && Self::is_task_script(&found).await
        {
            config_file::ensure_script_trust_can_approve(&path)?;
        } else if let Err(err) = config_file::ensure_trust_can_approve(&path) {
            return Err(self.with_script_target_hint(err, &path));
        }
        // Trusting a project lifts its ignore, which `--ignore` records on the project's root
        // even when the file picked here lives in a root nested in it.
        if !self.named_file()
            && !Settings::get().paranoid.config()
            && let Some(project) = config_file::config_root::nested_root_project(&found)
        {
            config_file::rm_ignored(project)?;
        }
        config_file::trust(&path)?;
        // With only `env_files` on, a file named like a config may be an env file. Its content
        // hash is checked on its own, so approve it as well as its directory.
        if let Some(file) = self.config_file()?
            && file.is_file()
            && file != path
            && Settings::get().paranoid.env_files()
            && !Settings::get().paranoid.config()
        {
            config_file::trust(&file)?;
        }
        let cfr = path.canonicalize()?;
        info!("trusted {}", display_path_escaped(&cfr));
        Ok(())
    }

    /// `err`, the refusal of `path` as linked config, with a second way out when `path` may be a
    /// script instead. A task whose `file` is a template is not matched to the file it renders
    /// to, so a dot-named link to a file in the project, such as `.deploy`, is judged as config
    /// by its name. The link leads nowhere outside the project, and a script is approved by the
    /// file it leads to, so naming that file approves the script the task runs.
    fn with_script_target_hint(&self, err: jdx_err::Report, path: &Path) -> jdx_err::Report {
        let in_project_link = self.named_file()
            && Settings::get().paranoid.config()
            && !config::has_own_config_filename(path)
            && config_file::ensure_script_trust_can_approve(path).is_ok();
        let written = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        match dunce::canonicalize(path) {
            Ok(target) if in_project_link && target.is_file() && target != written => {
                jdx_err::err!("{err}\n{}", script_target_hint(&target, cfg!(windows)))
            }
            _ => err,
        }
    }

    /// Whether `file`, a file the user named, is the script a task of the configs that load
    /// runs. Untrusted configs are skipped, so only a task that could run counts, and nothing is
    /// rendered (see [`config::is_declared_task_script`]).
    async fn is_task_script(file: &Path) -> bool {
        if !file.is_file() {
            return false;
        }
        let is_script = config::is_declared_task_script(file).await;
        debug!("{} is a task's script: {is_script}", display_path(file));
        is_script
    }

    /// Trusts the nearest untrusted config. Returns whether there was one.
    fn trust_next_config(&self) -> Result<bool> {
        let Some((root, config)) = self.get_next_untrusted() else {
            return Ok(false);
        };
        Self::trust_root(&root, &config)?;
        Ok(true)
    }

    /// Trusts the trust root `root` that a scan found untrusted through `config`, and says so.
    /// When `config` is in a root nested in an ignored project, this lifts the project's ignore,
    /// which `--ignore` records on the project alone, as naming the project's directory does.
    fn trust_root(root: &Path, config: &Path) -> Result<()> {
        config_file::refuse_config_through_parent_dir_out_of_link(config)?;
        config_file::ensure_trust_can_approve(root)?;
        if let Some(project) = ignored_project(config) {
            config_file::rm_ignored(project)?;
        }
        config_file::trust(root)?;
        info!("trusted {}", display_path_escaped(&root.canonicalize()?));
        Ok(())
    }

    /// In paranoid mode, trusts the env files and scripts the trusted configs read, which have
    /// trust of their own. Resolves the env the way `hook-env` does, so a file that is not yet
    /// trusted is recorded instead of failing, then trusts what was recorded. Configs that are
    /// not trusted are skipped, not loaded, so nothing of theirs runs and none of their files is
    /// trusted. A trusted file can name the next one, so this repeats until nothing new turns up.
    /// Returns how many it trusted.
    /// The env files of the projects `--all` just trusted below this directory. Discovery
    /// resolves one project at a time from the current directory, so run `mise trust` in each
    /// one. That child process does not recurse, since it is not `--all`.
    fn trust_descendant_env_files(configs: &[PathBuf]) -> Result<()> {
        if !Settings::get().paranoid.env_files() {
            return Ok(());
        }
        let exe = std::env::current_exe()?;
        for dir in configs
            .iter()
            .map(|p| config_file::config_root::config_root(p))
            .unique()
        {
            debug!("trusting env files in {}", display_path(&dir));
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("trust").current_dir(&dir);
            // `-E`/`--env` is not inherited by a child process, but `MISE_ENV` is, and the
            // environment-specific configs it selects can name env files too.
            cmd.envs(env::mise_env_for_child());
            let status = cmd.status()?;
            if !status.success() {
                warn!(
                    "could not trust env files in {}",
                    display_path_escaped(&dir)
                );
            }
        }
        Ok(())
    }

    async fn resolve_tools_env(config: &Arc<config::Config>) -> Result<()> {
        let ts = ToolsetBuilder::new()
            .with_resolve_options(ResolveOptions {
                offline: true,
                ..Default::default()
            })
            .build(config)
            .await?;
        ts.final_env(config).await?;
        Ok(())
    }

    async fn trust_env_files() -> Result<usize> {
        if !Settings::get().paranoid.env_files() {
            return Ok(0);
        }
        config_file::require_strict_trust();
        config::skip_untrusted_configs();
        let mut trusted = 0;
        // Each pass can only add files a previous pass revealed, so a small bound is enough and
        // keeps a cycle from looping.
        for _ in 0..5 {
            // The config was just trusted, but it can still fail to load for another reason, such
            // as a remote include that paranoid mode refuses, or a `required` variable that only
            // a skipped file supplies. That must not fail `mise trust`, and the files skipped
            // before the failure were still recorded, so keep going and trust those.
            match config::Config::reset().await {
                Ok(config) => {
                    if let Err(err) = config.env_uncached().await {
                        debug!("resolving env to find files to trust: {err:#}");
                    }
                    // Entries marked `tools = true` resolve after the tools do. Use the tools
                    // that are installed, as `hook-env` does, and never install anything here.
                    if let Err(err) = Self::resolve_tools_env(&config).await {
                        debug!("resolving tool env to find files to trust: {err:#}");
                    }
                }
                Err(err) => debug!("loading config to find files to trust: {err:#}"),
            }
            let pending = config_file::untrusted_env_files()
                .into_iter()
                .filter(|(path, declared_in)| {
                    path.is_file()
                        && !config_file::is_env_file_trusted(path)
                        && declared_in
                            .as_deref()
                            .is_none_or(config_file::is_path_trusted)
                })
                .map(|(path, _)| path)
                .unique()
                .collect::<Vec<_>>();
            if pending.is_empty() {
                break;
            }
            for path in pending {
                config_file::trust_env_file(&path)?;
                info!("trusted {}", display_path_escaped(&path.canonicalize()?));
                trusted += 1;
            }
        }
        Ok(trusted)
    }

    fn config_file(&self) -> Result<Option<PathBuf>> {
        resolve_config_file(self.config_file.as_ref())
    }

    /// Whether the user named a config file, rather than a directory or nothing.
    fn named_file(&self) -> bool {
        self.config_file.as_ref().is_some_and(|p| p.is_file())
    }

    /// The directory the user named, if they named one.
    fn named_dir(&self) -> Option<&Path> {
        self.config_file.as_deref().filter(|p| p.is_dir())
    }

    /// The nearest trust root that `mise trust` has to act on, with a config found in it.
    fn get_next_untrusted(&self) -> Option<(PathBuf, PathBuf)> {
        config::load_config_paths(&self.config_filenames, true)
            .into_iter()
            .filter(|p| !is_global_config(p))
            .map(|p| (config_trust_root(&p), p))
            .unique_by(|(ctr, _)| ctr.clone())
            .find(|(ctr, p)| needs_trust(ctr) || ignored_project(p).is_some())
    }

    /// Untrusted config files in subdirectories of the current directory.
    ///
    /// Walks respecting .gitignore, skipping hidden directories and common
    /// build/dependency directories so e.g. vendored configs in node_modules
    /// or vendor are not trusted. Returns one config file per untrusted trust
    /// root; `trust()` computes the trust root from each.
    fn get_untrusted_descendants(&self) -> Vec<PathBuf> {
        self.get_descendants()
            .into_iter()
            .filter(|p| needs_trust(&config_trust_root(p)) || ignored_project(p).is_some())
            .collect()
    }

    /// Config files in subdirectories of the current directory, one per trust root, whether or
    /// not they are trusted yet.
    ///
    /// Walks respecting .gitignore, skipping hidden directories and common
    /// build/dependency directories so e.g. vendored configs in node_modules
    /// or vendor are not included. `trust()` computes the trust root from each.
    fn get_descendants(&self) -> Vec<PathBuf> {
        const EXCLUDED_DIRS: &[&str] = &["node_modules", "vendor", "target", "dist", "build"];
        // Respect config discovery being disabled, matching load_config_paths
        // used by the ancestor-walk pass.
        if Settings::no_config() {
            return vec![];
        }
        // Use the live cwd (not the cached dirs::CWD) so this anchors to the
        // same directory as the ancestor-walk pass, which uses env::current_dir
        // via load_config_paths -> all_dirs. A `cd` setting applied during
        // settings load can move the process directory, and both passes must
        // agree on where "here" is.
        let Ok(cwd) = env::current_dir() else {
            return vec![];
        };
        let walker = ignore::WalkBuilder::new(&cwd)
            .hidden(true) // Skip hidden files/dirs
            .git_ignore(true) // Respect .gitignore
            .git_global(true) // Respect global .gitignore
            .git_exclude(true) // Respect .git/info/exclude
            .require_git(false) // Don't require a git repo
            .filter_entry(|e| {
                // Never exclude the walk root itself (depth 0), even if cwd is
                // named e.g. `build` or `vendor` — otherwise nothing is walked.
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                !EXCLUDED_DIRS.contains(&name.as_ref())
            })
            .build();
        let mut config_files = vec![];
        for entry in walker {
            let entry = match entry {
                Ok(e) => e,
                Err(err) => {
                    // Skip unreadable paths (permission denied, broken symlinks,
                    // etc.) so one bad directory doesn't abort the whole scan.
                    warn!("trust --all: skipping unreadable path: {err}");
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
                continue;
            }
            let dir = entry.path();
            if dir == cwd {
                continue; // already covered by the parent walk
            }
            for p in config::config_paths_in_dir_with_filenames(dir, &self.config_filenames) {
                if !is_global_config(&p) {
                    config_files.push(p);
                }
            }
        }
        // Keep one config file per trust root.
        let mut seen = HashSet::new();
        config_files
            .into_iter()
            .filter(|p| seen.insert(config_trust_root(p)))
            .collect()
    }

    async fn show(&self) -> Result<()> {
        let paths: Vec<PathBuf> = config::load_config_paths(&self.config_filenames, true)
            .into_iter()
            .filter(|p| !is_global_config(p))
            .collect();
        let trusted = paths
            .iter()
            .cloned()
            .unique_by(|p| config_trust_root(p))
            // The same check as loading: in paranoid mode a linked config's target record does
            // not count, and `trusted_config_paths` can trust the project that holds the link.
            // A root nested in an ignored project is ignored with it, whatever its own record.
            .map(|p| {
                let root = config_trust_root(&p);
                let trusted = if config_file::project_is_ignored(&p) {
                    config_file::is_path_trusted(&p)
                } else {
                    !needs_trust(&root)
                };
                (root, trusted)
            })
            .rev()
            .collect::<Vec<_>>();
        if trusted.is_empty() {
            info!("No trusted config files found.");
        }
        // Loading also reads enabled idiomatic version files, which need trust for some
        // versions. Without the backends that name them, nothing can be said about that.
        let loaded = match backend::load_tools().await {
            Ok(_) => Some(
                config::config_paths_in_load_order()
                    .await
                    .into_iter()
                    .filter(|p| !is_global_config(p))
                    .chain(paths.iter().cloned())
                    .unique()
                    .collect::<Vec<_>>(),
            ),
            Err(err) => {
                warn!("could not look for idiomatic version files: {err:#}");
                None
            }
        };
        for (root, trusted) in trusted {
            let dp = display_path_escaped(&root);
            if trusted {
                miseprintln!("{dp}: trusted");
            } else {
                // `mise trust` would change nothing about how such a config loads.
                let note = match &loaded {
                    Some(loaded) if config_file::root_loads_without_trust(&root, loaded).await => {
                        " (trust not needed)"
                    }
                    _ => "",
                };
                miseprintln!("{dp}: untrusted{note}");
                // A file in an untrusted root can be trusted by itself, as one mise wrote is.
                for file in paths.iter().filter(|p| {
                    **p != root && config_trust_root(p) == root && config_file::is_path_trusted(p)
                }) {
                    miseprintln!("{}: trusted", display_path_escaped(file));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_arg_keeps_the_path_literal() {
        assert_eq!(shell_arg(Path::new("/tmp/plain dir")), "'/tmp/plain dir'");
        assert_eq!(shell_arg(Path::new("/tmp/app{a,b}")), "'/tmp/app{a,b}'");
        assert_eq!(shell_arg(Path::new("/tmp/it's")), r"'/tmp/it'\''s'");
        assert_eq!(shell_arg(Path::new("/tmp/a\nb")), r"$'/tmp/a\x0ab'");
        assert_eq!(
            shell_arg(Path::new("/tmp/it's\\\u{1b}")),
            r"$'/tmp/it\'s\\\x1b'"
        );
        assert_eq!(shell_arg(Path::new("/tmp/\u{9b}")), r"$'/tmp/\xc2\x9b'");
    }

    #[test]
    fn script_target_hint_quotes_for_bash_on_unix() {
        assert_eq!(
            script_target_hint(Path::new("/work/it's here/build.sh"), false),
            "If a task runs it as its script, approve the file it leads to instead: \
             `mise trust '/work/it'\\''s here/build.sh'`"
        );
        let hint = script_target_hint(Path::new("/work/a\x1b[2Jb.sh"), false);
        assert!(
            hint.ends_with(r"`mise trust $'/work/a\x1b[2Jb.sh'`"),
            "{hint}"
        );
    }

    #[test]
    fn worktrees_grant_hint_quotes_for_bash_on_unix() {
        // Only the command is asserted: the path that opens the warning is shown the host's way.
        let hint = worktrees_grant_hint(Path::new("/work/it's here"), false);
        assert!(
            hint.contains(r"`mise trust --untrust --worktrees '/work/it'\''s here'`"),
            "{hint}"
        );
        let hint = worktrees_grant_hint(Path::new("/work/a\x1b[2Jb"), false);
        assert!(
            hint.contains(r"`mise trust --untrust --worktrees $'/work/a\x1b[2Jb'`"),
            "{hint}"
        );
        assert!(!hint.chars().any(char::is_control), "{hint:?}");
    }

    #[test]
    fn worktrees_grant_hint_names_the_path_alone_on_windows() {
        // A control character has no quoting that is safe in every Windows shell, whatever
        // `MISE_SHELL` names, so the hint prints the path escaped and no command to paste.
        let hint = worktrees_grant_hint(Path::new("C:\\work\\it's\x1b[2J & x"), true);
        assert!(
            hint.ends_with(
                "Run `mise trust --untrust --worktrees` with the path \
                 C:\\work\\it's\\u{1b}[2J & x, quoted for your shell, or use `mise trust --ignore`."
            ),
            "{hint}"
        );
        assert!(!hint.contains("--worktrees C:"), "{hint}");
        assert!(!hint.chars().any(char::is_control), "{hint:?}");
    }

    #[test]
    fn script_target_hint_names_the_path_alone_on_windows() {
        // A control character has no quoting that is safe in every Windows shell, whatever
        // `MISE_SHELL` names, so the hint prints the path escaped and no command to paste.
        let hint = script_target_hint(Path::new("C:\\work\\it's\x1b[2J & x.ps1"), true);
        assert_eq!(
            hint,
            "If a task runs it as its script, approve the file it leads to instead: run \
             `mise trust` with the path C:\\work\\it's\\u{1b}[2J & x.ps1, quoted for your shell."
        );
        assert!(!hint.chars().any(char::is_control), "{hint:?}");
    }

    #[cfg(unix)]
    #[test]
    fn shell_arg_keeps_bytes_that_are_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/a\xffb\xc3\xa9"));
        assert_eq!(shell_arg(path), r"$'/tmp/a\xffbé'");
    }

    #[test]
    fn a_path_that_does_not_exist_is_refused_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("mise.toml");
        std::fs::write(&existing, "").unwrap();

        // Control: the same call resolves rather than erroring when the path is there, so the
        // assertion below is about existence and not about a function that always fails.
        assert_eq!(
            resolve_config_file(Some(&existing)).unwrap(),
            Some(existing.clone())
        );

        let missing = dir.path().join("nope");
        let err = resolve_config_file(Some(&missing)).unwrap_err().to_string();
        // The path is the whole point of the message: what used to happen instead was that this
        // resolved to `dir` and mise trusted that, reporting success.
        assert!(
            err.contains("nope"),
            "the message has to name the path: {err}"
        );
    }

    #[test]
    fn a_directory_with_no_config_in_it_yet_still_resolves() {
        // The case the existence check must not break. Trusting a project before its `mise.toml`
        // exists is a real thing to want, and it works because the trust root is the directory —
        // which is exactly why "the path must exist" cannot be tightened to "the file must exist".
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve_config_file(Some(&dir.path().to_path_buf()))
            .unwrap()
            .unwrap();
        assert_eq!(resolved.parent(), Some(dir.path()));
    }

    #[test]
    fn no_argument_is_still_no_argument() {
        // `mise trust` with no path falls back to config discovery further up; this must stay a
        // `None` rather than becoming an error.
        assert_eq!(resolve_config_file(None).unwrap(), None);
    }

    /// Whether the directory entry is there, without following it.
    ///
    /// `Path::exists` answers about the *target*, and a unix entry is a symlink: once its target
    /// is deleted it reports `false` whether or not anything removed the entry. Every "was
    /// removed" assertion below would then pass on unix without testing what it names, leaving
    /// only Windows — where the entry is a plain file — actually checking anything.
    impl Trust {
        fn clean_in(dir: &Path, locked: bool) -> Result<()> {
            Self::remove_stale(Self::stale_in(dir)?, locked)
        }
    }

    fn entry_present(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }

    /// Entries go in through `file::make_symlink_or_file`, the same writer `config_file::trust`
    /// uses, so each platform is tested in the form it actually writes: a symlink on unix, a plain
    /// file holding the path on Windows. Going through it is what keeps this meaningful on both —
    /// the Windows form is the one that always `exists()` and so was never pruned.
    #[test]
    fn entries_are_pruned_by_what_they_point_at_not_by_their_own_existence() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();

        let live = tmp.path().join("live-project");
        std::fs::create_dir_all(&live).unwrap();
        let gone = tmp.path().join("gone-project");
        std::fs::create_dir_all(&gone).unwrap();

        file::make_symlink_or_file(&live, &store.join("live")).unwrap();
        file::make_symlink_or_file(&gone, &store.join("gone")).unwrap();
        std::fs::remove_dir_all(&gone).unwrap();

        Trust::clean_in(&store, true).unwrap();

        // The entry whose target is gone goes...
        assert!(
            !entry_present(&store.join("gone")),
            "an entry pointing at a deleted project has to be removed"
        );
        // ...and the one still pointing somewhere stays. Without this a `clean` that deleted
        // everything would pass just as well.
        assert!(
            entry_present(&store.join("live")),
            "an entry pointing at a live project has to survive"
        );
    }

    /// A trust root is a directory — `mise trust ./mise.toml` records the directory that contains
    /// it. Reusing `Tracker::clean_in`'s `is_file()` here would therefore delete every entry, so
    /// the difference is pinned rather than left to a comment.
    #[test]
    fn a_directory_target_counts_as_present() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        file::make_symlink_or_file(&project, &store.join("dir-target")).unwrap();
        Trust::clean_in(&store, true).unwrap();

        assert!(entry_present(&store.join("dir-target")));
    }

    #[test]
    fn a_store_that_was_never_created_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        Trust::clean_in(&tmp.path().join("never-made"), true).unwrap();
    }

    /// A trust entry can have two files beside it: `.hash`, the content-bound trust paranoid mode
    /// records, and `.monorepo`, the marker that lets descendants inherit trust. Neither holds a
    /// path — one holds a checksum and the other is empty — so resolving them as if they were
    /// entries made every `mise prune --configs` delete them while the project was still there.
    #[test]
    fn metadata_beside_a_live_entry_is_not_mistaken_for_one() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let live = tmp.path().join("live-project");
        std::fs::create_dir_all(&live).unwrap();

        let entry = store.join("live");
        file::make_symlink_or_file(&live, &entry).unwrap();
        let hash = config_file::with_appended_extension(&entry, "hash");
        std::fs::write(&hash, "0123456789abcdef").unwrap();
        let monorepo = config_file::with_appended_extension(&entry, "monorepo");
        std::fs::write(&monorepo, "").unwrap();

        Trust::clean_in(&store, true).unwrap();

        assert!(
            entry_present(&entry),
            "the entry itself still points somewhere"
        );
        assert!(
            entry_present(&hash),
            "a paranoid trust hash is not an entry"
        );
        assert!(
            entry_present(&monorepo),
            "a monorepo marker is not an entry"
        );
    }

    #[test]
    fn a_removed_entry_takes_its_metadata_with_it() {
        // The other side of the check above: skipping metadata must not turn it into litter that
        // outlives the entry it describes. `config_file::untrust` removes them all together.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let gone = tmp.path().join("gone-project");
        std::fs::create_dir_all(&gone).unwrap();

        let entry = store.join("gone");
        file::make_symlink_or_file(&gone, &entry).unwrap();
        let hash = config_file::with_appended_extension(&entry, "hash");
        std::fs::write(&hash, "0123456789abcdef").unwrap();
        let monorepo = config_file::with_appended_extension(&entry, "monorepo");
        std::fs::write(&monorepo, "").unwrap();
        std::fs::remove_dir_all(&gone).unwrap();

        Trust::clean_in(&store, true).unwrap();

        assert!(!entry_present(&entry));
        assert!(!entry_present(&hash));
        assert!(!entry_present(&monorepo));
    }

    /// The temporary file a trust write renames over a `.hash` sidecar holds a hash, not a path,
    /// so read as an entry it points nowhere. A prune without the trust lock may be racing that
    /// write and leaves it; one with the lock, which every such write holds until its rename,
    /// knows it was left by a crash and removes it.
    #[test]
    fn a_hash_being_written_is_pruned_only_under_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let live = tmp.path().join("live-project");
        std::fs::create_dir_all(&live).unwrap();
        // a record name, which ends in `-` and a digest, even with `.hash.` in it
        let entry = store.join(".config-x.hash.toml-0123abcd");
        file::make_symlink_or_file(&live, &entry).unwrap();
        let writing = store.join(".config-x.hash.toml-0123abcd.hash.Ab12Cd");
        std::fs::write(&writing, "0123456789abcdef").unwrap();

        Trust::clean_in(&store, false).unwrap();
        assert!(entry_present(&writing), "a write in progress is left alone");
        assert!(entry_present(&entry), "a record is not a write in progress");

        Trust::clean_in(&store, true).unwrap();
        assert!(!entry_present(&writing), "under the lock it is a leftover");
        assert!(entry_present(&entry));
    }

    /// The scan runs without the trust lock, so `mise trust` can replace an entry between the
    /// scan finding it stale and the removal. The replacement stays, whether it points somewhere
    /// else or rewrites the same path; an entry left as the scan saw it still goes.
    #[test]
    fn an_entry_replaced_after_the_scan_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let live = tmp.path().join("live-project");
        std::fs::create_dir_all(&live).unwrap();
        let gone = tmp.path().join("gone-project");
        for name in ["retargeted", "rewritten", "untouched"] {
            file::make_symlink_or_file(&gone, &store.join(name)).unwrap();
        }

        let stale = Trust::stale_in(&store).unwrap();
        assert_eq!(stale.len(), 3);
        file::make_symlink_or_file(&live, &store.join("retargeted")).unwrap();
        #[cfg(unix)]
        file::make_symlink_or_file(&gone, &store.join("rewritten")).unwrap();
        #[cfg(not(unix))]
        std::fs::remove_file(store.join("rewritten")).unwrap();
        Trust::remove_stale(stale, true).unwrap();

        assert!(entry_present(&store.join("retargeted")));
        #[cfg(unix)]
        assert!(entry_present(&store.join("rewritten")));
        assert!(!entry_present(&store.join("untouched")));
    }

    /// A project that comes back between the scan and the removal keeps its entry, and so does
    /// one `mise trust` approved again meanwhile: the record already pointed at the right path,
    /// so the trust rewrote only the `.hash` beside it.
    #[test]
    fn an_entry_whose_target_or_approval_changed_after_the_scan_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let restored = tmp.path().join("restored-project");
        let reapproved = tmp.path().join("reapproved-project");
        for name in ["restored", "reapproved"] {
            let entry = store.join(name);
            let target = tmp.path().join(format!("{name}-project"));
            file::make_symlink_or_file(&target, &entry).unwrap();
            let hash = config_file::with_appended_extension(&entry, "hash");
            std::fs::write(hash, "0f").unwrap();
        }
        let reapproved_hash =
            config_file::with_appended_extension(&store.join("reapproved"), "hash");

        let stale = Trust::stale_in(&store).unwrap();
        assert_eq!(stale.len(), 2);
        std::fs::create_dir_all(&restored).unwrap();
        // as `write_trust_hash` writes it: a new file renamed over the old one
        let new_hash = store.join(".reapproved.hash.Ab12Cd");
        std::fs::write(&new_hash, "1e1e").unwrap();
        std::fs::rename(&new_hash, &reapproved_hash).unwrap();
        Trust::remove_stale(stale, true).unwrap();

        assert!(entry_present(&store.join("restored")));
        assert!(entry_present(&config_file::with_appended_extension(
            &store.join("restored"),
            "hash"
        )));
        assert!(entry_present(&store.join("reapproved")));
        assert_eq!(std::fs::read_to_string(&reapproved_hash).unwrap(), "1e1e");
        assert!(
            !reapproved.exists(),
            "kept for its approval, not its target"
        );
    }

    /// A temporary hash file seen by the scan, which runs without the lock, may be a write that
    /// renames it away before the removal takes the lock; the removal then finds nothing to do.
    #[test]
    fn a_hash_write_finished_after_the_scan_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("trusted-configs");
        std::fs::create_dir_all(&store).unwrap();
        let writing = store.join(".a-b-0f.hash.Ab12Cd");
        std::fs::write(&writing, "0f").unwrap();

        let stale = Trust::stale_in(&store).unwrap();
        std::fs::rename(&writing, store.join("a-b-0f.hash")).unwrap();
        Trust::remove_stale(stale, true).unwrap();
        assert!(entry_present(&store.join("a-b-0f.hash")));
    }

    #[test]
    fn only_the_temporary_name_of_a_hash_write_is_taken_for_one() {
        for name in [".a-b-0f.hash.Ab12Cd", ".0f.hash.x9"] {
            assert!(config_file::is_trust_hash_in_writing(name), "{name}");
        }
        for name in [
            ".config-x.hash.toml-0f",
            ".config-x-0f.hash",
            "a-b-0f.hash.Ab12Cd",
            ".a-b-0f.monorepo.Ab12Cd",
            ".a-b-0f.hash.",
            ".a-b-0f.hash.tmp.12.0",
        ] {
            assert!(!config_file::is_trust_hash_in_writing(name), "{name}");
        }
    }
}
