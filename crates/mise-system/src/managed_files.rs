pub use mise_config::managed_files::{
    Acl, AclAccess, ManagedDirectoryTomlConfig, ManagedFileTomlConfig, OnChange,
};
use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use std::collections::HashSet;

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail, err};
use path_absolutize::Absolutize;
use serde::{Deserialize, Serialize};

use crate::host::{Config, ConfigMap};
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};

pub use mise_bootstrap::ManagedFilePhase;

pub use mise_bootstrap::ManagedState;

#[cfg(windows)]
mod windows;

#[derive(Clone, Debug)]
pub struct ManagedFileRequest {
    pub phase: ManagedFilePhase,
    pub path: PathBuf,
    pub content: Option<String>,
    pub owner: Option<String>,
    pub group: Option<String>,
    /// `None` only for a metadata-only file that leaves its mode unmanaged.
    pub mode: Option<u32>,
    /// The complete access list on Windows, where `group` and `mode` are not used.
    pub acl: Option<Acl>,
    pub state: ManagedState,
    pub replace: bool,
    pub notify: Vec<String>,
    /// Commands to run after an apply that changed the entry.
    pub on_change: OnChange,
    pub origin: ResourceOrigin,
    /// A `remove_empty` template rendered to whitespace only, so the declared
    /// present file is removed instead.
    rendered_empty: bool,
    /// Set when `content` is the body of a marked block inside the file
    /// rather than the whole file.
    block: Option<BlockEdit>,
    inspection: Option<PathInspection>,
}

/// `on_change` of the entry at `path`, without empty commands.
fn without_empty_commands(path: &Path, mut on_change: OnChange) -> OnChange {
    on_change.commands.retain_mut(|command| {
        *command = command.trim().to_string();
        if command.is_empty() {
            warn!("{}: empty on_change command, ignoring it", path.display());
        }
        !command.is_empty()
    });
    on_change
}

/// The marker comments of a `block` entry, which `content` fills.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct BlockEdit {
    id: String,
    comment: String,
}

#[derive(Clone, Debug)]
pub struct ManagedDirectoryRequest {
    pub phase: ManagedFilePhase,
    pub path: PathBuf,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub mode: u32,
    /// The complete access list on Windows, where `group` and `mode` are not used.
    pub acl: Option<Acl>,
    pub state: ManagedState,
    pub recursive: bool,
    pub replace: bool,
    pub notify: Vec<String>,
    pub on_change: OnChange,
    pub origin: ResourceOrigin,
    inspection: Option<PathInspection>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum PrivilegedAction {
    WriteFile {
        path: PathBuf,
        content: String,
        owner: Option<String>,
        group: Option<String>,
        mode: u32,
        #[serde(default)]
        acl: Option<Acl>,
        replace: bool,
    },
    /// Put a marked block in a file mise does not own: read the file, splice
    /// the block in, and write it back, keeping the owner and mode it has
    /// unless they are declared. A missing file is created.
    EditBlock {
        path: PathBuf,
        block: BlockEdit,
        body: String,
        owner: Option<String>,
        group: Option<String>,
        mode: Option<u32>,
        #[serde(default)]
        acl: Option<Acl>,
    },
    RemoveFile {
        path: PathBuf,
    },
    /// Change an existing regular file's ownership or mode without touching
    /// its content or replacing its inode.
    SetFileMetadata {
        path: PathBuf,
        owner: Option<String>,
        group: Option<String>,
        mode: Option<u32>,
        #[serde(default)]
        acl: Option<Acl>,
    },
    CreateDirectory {
        path: PathBuf,
        owner: Option<String>,
        group: Option<String>,
        mode: u32,
        #[serde(default)]
        acl: Option<Acl>,
        replace: bool,
    },
    RemoveDirectory {
        path: PathBuf,
        recursive: bool,
    },
    /// Write machine-wide macOS preferences, the ones in /Library/Preferences.
    WriteSystemPreferences {
        domain: String,
        values: Vec<crate::defaults::SystemPreference>,
    },
    /// Change macOS power settings with `pmset -a`.
    SetPower {
        settings: Vec<crate::power::PowerSetting>,
    },
    /// Turn Spotlight indexing on or off for every mounted volume with
    /// `mdutil -a -i`.
    SetSpotlightIndexing {
        enabled: bool,
    },
    /// Set the machine's hostname, and its `127.0.1.1` line in `/etc/hosts` on Linux.
    SetHostname {
        hostname: String,
    },
    /// Set the machine's timezone.
    SetTimezone {
        timezone: String,
    },
}

/// The current state of a resource that only root can inspect, in a plan
/// that may not ask for a password.
pub const NEEDS_SUDO: &str = if cfg!(windows) {
    "unknown (needs administrator)"
} else {
    "unknown (needs sudo)"
};

/// How a dry run marks a change the current user cannot make.
const WITH_ELEVATION: &str = if cfg!(windows) {
    "as administrator"
} else {
    "with sudo"
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct PrivilegedPlan {
    pub actions: Vec<PrivilegedAction>,
}

#[derive(Clone, Debug, Default)]
pub struct ApplyReport {
    pub notified_services: super::services::ServiceNotifications,
    /// The entries with `on_change` that the apply changed, or would change.
    pub(crate) changed: Vec<crate::on_change::Entry>,
    /// The id this apply recorded them under.
    pub(crate) recorded: Option<String>,
    /// The prompt was declined, so nothing changed.
    pub(crate) declined: bool,
    /// The entries with `on_change` whose target this apply reported and left.
    pub(crate) skipped: Vec<crate::on_change::Entry>,
}

impl ApplyReport {
    fn skip_on_change(&mut self, path: &Path, origin: &ResourceOrigin) {
        self.skipped
            .push(crate::on_change::Entry::new(&origin.config, path));
    }

    fn note_on_change(&mut self, path: &Path, origin: &ResourceOrigin, on_change: &OnChange) {
        if !on_change.commands.is_empty() {
            self.changed
                .push(crate::on_change::Entry::new(&origin.config, path));
        }
    }
}

/// The entries with `on_change` that an apply would change, and those whose
/// target it would report and leave, without previewing anything else.
pub(crate) fn preview_on_change(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
) -> Result<ApplyReport> {
    let mut report = ApplyReport::default();
    for directory in directories {
        if directory.plan()?.action.is_change() {
            report.note_on_change(&directory.path, &directory.origin, &directory.on_change);
        }
    }
    for file in files {
        if file.is_metadata_only()
            && (file.is_missing_metadata_only_target() || file.refusal().is_some())
        {
            report.skip_on_change(&file.path, &file.origin);
        } else if file.plan()?.action.is_change() {
            report.note_on_change(&file.path, &file.origin, &file.on_change);
        }
    }
    Ok(report)
}

pub fn pending_notifications(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
) -> Result<super::services::ServiceNotifications> {
    let mut notifications = super::services::ServiceNotifications::default();
    for directory in directories {
        if matches!(
            directory.plan()?.action,
            ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove
        ) {
            notifications.notify_directory(&directory.path, &directory.notify);
        }
    }
    for file in files {
        if matches!(
            file.plan()?.action,
            ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove
        ) {
            notifications.notify_file(&file.path, &file.notify);
        }
    }
    Ok(notifications)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PrivilegedInspectionPlan {
    paths: Vec<PrivilegedPathInspection>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PrivilegedPathInspection {
    path: PathBuf,
    expected_content: Option<String>,
    /// When set, `expected_content` is the body of this block, and the file
    /// matches when splicing it in changes nothing.
    #[serde(default)]
    block: Option<BlockEdit>,
    owner: Option<String>,
    group: Option<String>,
    mode: Option<u32>,
    #[serde(default)]
    acl: Option<Acl>,
    check_metadata: bool,
    /// Whether a change made as root must reach the path without following
    /// untrusted parent symlinks; see [`untrusted_parent_symlink`].
    #[serde(default)]
    check_parent_symlinks: bool,
    /// Whether this is a `[bootstrap.directories]` entry rather than a file.
    #[serde(default)]
    directory: bool,
    /// Whether a directory removal is recursive, which always runs as root.
    #[serde(default)]
    recursive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum PathInspection {
    Missing,
    Present {
        kind: ManagedPathKind,
        current: String,
        metadata_matches: bool,
        content_matches: Option<bool>,
    },
    /// The change is made as root, and reaching the path crosses a symlink in
    /// a directory another user can write. Root does not follow it, so
    /// nothing past it is read or changed.
    UntrustedParent {
        symlink: PathBuf,
    },
    /// Only root can read the path, and this run may not ask for a password
    /// (`mise bootstrap plan --unprivileged`). Never produced by the helper.
    NeedsElevation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ManagedPathKind {
    File,
    Directory,
    Symlink,
    Other,
}

pub fn requests_from_config(
    config: &Config,
    secrets: &super::secrets::SecretValues,
) -> Result<(Vec<ManagedFileRequest>, Vec<ManagedDirectoryRequest>)> {
    let (mut files, mut directories) = prepare_requests_from_config(config, secrets)?;
    inspect_requests(&mut files, &mut directories)?;
    Ok((files, directories))
}

pub fn status_requests_from_config(
    config: &Config,
    secrets: &super::secrets::SecretValues,
) -> Result<(
    Vec<ManagedFileRequest>,
    Vec<ManagedDirectoryRequest>,
    Vec<ResourcePlan>,
)> {
    let (mut files, mut directories, unavailable) =
        prepare_status_requests_from_config(config, secrets)?;
    inspect_paths(&mut files, &mut directories)?;
    Ok((files, directories, unavailable))
}

/// Like [`prepare_requests_from_config`], but a template that needs an
/// unavailable secret is returned as an `unknown` resource instead of failing.
/// For previews, which change nothing.
pub fn prepare_status_requests_from_config(
    config: &Config,
    secrets: &super::secrets::SecretValues,
) -> Result<(
    Vec<ManagedFileRequest>,
    Vec<ManagedDirectoryRequest>,
    Vec<ResourcePlan>,
)> {
    let mut files = vec![];
    let mut unavailable = vec![];
    // entries left unrendered, whose declarations are still validated
    let mut uninspected = vec![];
    let mut directories = directories_from_config(config)?;
    for (path, (file, base, origin)) in merged_files_from_config(config)? {
        let state = file.state;
        let phase = file.phase;
        let (owner, group) = (file.owner.clone(), file.group.clone());
        match ManagedFileRequest::from_toml(
            config,
            path.clone(),
            file,
            &base,
            origin.clone(),
            secrets,
        ) {
            Ok(file) => files.push(file),
            Err(error) if super::secrets::is_unavailable(&error) => {
                // the entry skips the principal checks of the files step
                validate_numeric_ids("file", &path, owner.as_deref(), group.as_deref())?;
                unavailable.push(
                    ResourcePlan::new(
                        ResourceId::new("file", path.to_string_lossy().into_owned()),
                        "not inspected: required secret unavailable",
                        "template rendered",
                        ResourceAction::Unknown,
                    )
                    .with_origin(origin)
                    .with_file_phase(phase),
                );
                uninspected.push((path, state, phase));
            }
            Err(error) => return Err(error),
        }
    }
    ignore_unsupported_account_principals(config, &mut files, &mut directories);
    let layout = files
        .iter()
        .map(declared_layout)
        .chain(
            uninspected
                .iter()
                .map(|(path, state, phase)| (path.as_path(), *state, *phase)),
        )
        .collect::<Vec<_>>();
    validate_layout(&layout, &directories)?;
    Ok((files, directories, unavailable))
}

pub fn prepare_requests_from_config(
    config: &Config,
    secrets: &super::secrets::SecretValues,
) -> Result<(Vec<ManagedFileRequest>, Vec<ManagedDirectoryRequest>)> {
    let mut files = files_from_config(config, secrets)?;
    let mut directories = directories_from_config(config)?;
    ignore_unsupported_account_principals(config, &mut files, &mut directories);
    validate_requests(&files, &directories)?;
    Ok((files, directories))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn ignore_unsupported_account_principals(
    _config: &Config,
    _files: &mut [ManagedFileRequest],
    _directories: &mut [ManagedDirectoryRequest],
) {
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn ignore_unsupported_account_principals(
    config: &Config,
    files: &mut [ManagedFileRequest],
    directories: &mut [ManagedDirectoryRequest],
) {
    let mut users = HashSet::new();
    let mut groups = HashSet::new();
    for cf in config.config_files().values() {
        if let Some(bootstrap) = cf.bootstrap_config() {
            users.extend(bootstrap.users.into_keys());
            groups.extend(bootstrap.groups.into_keys());
        }
    }
    clear_ignored_principals(files, directories, &users, &groups);
}

#[cfg(any(not(any(target_os = "linux", target_os = "macos", windows)), test))]
fn clear_ignored_principals(
    files: &mut [ManagedFileRequest],
    directories: &mut [ManagedDirectoryRequest],
    users: &std::collections::HashSet<String>,
    groups: &std::collections::HashSet<String>,
) {
    for (kind, path, owner, group) in files
        .iter_mut()
        .map(|request| {
            (
                "file",
                request.path.as_path(),
                &mut request.owner,
                &mut request.group,
            )
        })
        .chain(directories.iter_mut().map(|request| {
            (
                "directory",
                request.path.as_path(),
                &mut request.owner,
                &mut request.group,
            )
        }))
    {
        if owner.as_ref().is_some_and(|owner| users.contains(owner)) {
            warn!(
                "ignoring owner '{}' for managed {kind} '{}' because this platform does not support [bootstrap.users]",
                owner.as_deref().expect("matching owner is present"),
                path.display()
            );
            *owner = None;
        }
        if group.as_ref().is_some_and(|group| groups.contains(group)) {
            warn!(
                "ignoring group '{}' for managed {kind} '{}' because this platform does not support [bootstrap.groups]",
                group.as_deref().expect("matching group is present"),
                path.display()
            );
            *group = None;
        }
    }
}

pub fn inspect_requests(
    files: &mut [ManagedFileRequest],
    directories: &mut [ManagedDirectoryRequest],
) -> Result<()> {
    inspect_paths(files, directories)
}

fn files_from_config(
    config: &Config,
    secrets: &super::secrets::SecretValues,
) -> Result<Vec<ManagedFileRequest>> {
    merged_files_from_config(config)?
        .into_iter()
        .map(|(path, (file, base, origin))| {
            ManagedFileRequest::from_toml(config, path, file, &base, origin, secrets)
        })
        .collect()
}

/// Whether a `[bootstrap.files]` entry is rendered as a template.
pub fn has_template_files(config: &Config) -> Result<bool> {
    Ok(merged_files_from_config(config)?
        .values()
        .any(|(file, _, _)| file.template))
}

/// The targets that `skip = true` leaves out of the files and of the
/// directories.
pub(crate) fn skipped_targets(
    config: &Config,
) -> Result<(
    std::collections::HashSet<PathBuf>,
    std::collections::HashSet<PathBuf>,
)> {
    let mut files = std::collections::HashSet::new();
    let mut directories = std::collections::HashSet::new();
    for config_files in config.bootstrap_config_maps() {
        files.extend(
            merged_files_from_config_files(&config_files)?
                .into_iter()
                .filter(|(_, (file, _, _))| file.skip)
                .map(|(path, _)| path),
        );
        directories.extend(
            directories_from_config_files(&config_files)?
                .into_iter()
                .filter(|(_, (directory, _))| directory.skip)
                .map(|(path, _)| path),
        );
    }
    Ok((files, directories))
}

fn merged_files_from_config(
    config: &Config,
) -> Result<IndexMap<PathBuf, (ManagedFileTomlConfig, PathBuf, ResourceOrigin)>> {
    let mut composed: IndexMap<PathBuf, (ManagedFileTomlConfig, PathBuf, ResourceOrigin)> =
        IndexMap::new();
    for config_files in config.bootstrap_config_maps() {
        for (path, declaration) in merged_files_from_config_files(&config_files)? {
            if declaration.0.skip {
                continue;
            }
            if let Some(existing) = composed.get(&path) {
                if managed_file_declarations_match(existing, &declaration) {
                    continue;
                }
                bail!(
                    "conflicting managed file declarations for {}\n\n  first:\n    {}\n\n  second:\n    {}",
                    path.display(),
                    existing.2.conflict_description(),
                    declaration.2.conflict_description(),
                );
            }
            composed.insert(path, declaration);
        }
    }
    // nothing is reloaded or restarted for a skipped service
    let skipped = super::services_common::skipped_service_names(config);
    for (file, _, _) in composed.values_mut() {
        file.notify.retain(|service| !skipped.contains(service));
    }
    Ok(composed)
}

/// Returns whether sibling declarations produce the same managed file.
fn managed_file_declarations_match(
    first: &(ManagedFileTomlConfig, PathBuf, ResourceOrigin),
    second: &(ManagedFileTomlConfig, PathBuf, ResourceOrigin),
) -> bool {
    first.0 == second.0
        && first.2.source == second.2.source
        && (!first.0.template || first.1 == second.1)
}

/// Merges managed files within one config hierarchy using normal precedence.
fn merged_files_from_config_files(
    config_files: &ConfigMap,
) -> Result<IndexMap<PathBuf, (ManagedFileTomlConfig, PathBuf, ResourceOrigin)>> {
    let mut merged = IndexMap::new();
    // Config files are ordered from highest to lowest precedence. Preserve the
    // first declaration of a target so a parent or global layer cannot replace
    // the nearer project declaration.
    for cf in config_files.values() {
        if let Some(bootstrap) = cf.bootstrap_config() {
            let mut layer_paths = IndexMap::new();
            let base = cf
                .get_path()
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let origin = ResourceOrigin {
                config: cf.get_path().to_path_buf(),
                config_root: cf.config_root(),
                environment: crate::host::environments_for_config_path(cf.get_path()),
                source: None,
            };
            for (path, mut file) in bootstrap.files {
                // skip before any validation: a path meant for another OS may not
                // even be absolute here
                if !os_matches(&file.os) {
                    continue;
                }
                // the selector has done its job; overlapping selectors from
                // different hierarchies must not read as conflicting declarations
                file.os.clear();
                let target = absolute_target(&path)?;
                if let Some(previous) = layer_paths.insert(target.clone(), path.clone()) {
                    bail!(
                        "managed file paths '{previous}' and '{path}' normalize to the same target '{}'",
                        target.display()
                    );
                }
                let mut file_origin = origin.clone();
                file_origin.source = file
                    .source
                    .as_deref()
                    .map(|source| resolve_source_path(&base, source));
                merged
                    .entry(target)
                    .or_insert_with(|| (file, base.clone(), file_origin));
            }
        }
    }
    Ok(merged)
}

/// Whether an entry's `os` selectors match this machine; no selectors match everywhere.
fn os_matches(selectors: &[String]) -> bool {
    selectors.is_empty()
        || selectors
            .iter()
            .any(|entry| mise_util::platform::os_selector_matches(entry))
}

fn directories_from_config(config: &Config) -> Result<Vec<ManagedDirectoryRequest>> {
    let mut composed: IndexMap<PathBuf, (ManagedDirectoryTomlConfig, ResourceOrigin)> =
        IndexMap::new();
    for config_files in config.bootstrap_config_maps() {
        for (path, declaration) in directories_from_config_files(&config_files)? {
            if declaration.0.skip {
                continue;
            }
            if let Some(existing) = composed.get(&path) {
                if existing.0 == declaration.0 {
                    continue;
                }
                bail!(
                    "conflicting managed directory declarations for {}\n\n  first:\n    {}\n\n  second:\n    {}",
                    path.display(),
                    existing.1.conflict_description(),
                    declaration.1.conflict_description(),
                );
            }
            composed.insert(path, declaration);
        }
    }
    let skipped = super::services_common::skipped_service_names(config);
    composed
        .into_iter()
        .map(|(path, (mut config, origin))| {
            config.notify.retain(|service| !skipped.contains(service));
            ManagedDirectoryRequest::from_toml(path, config, origin)
        })
        .collect()
}

/// Merges managed directories within one config hierarchy using normal precedence.
fn directories_from_config_files(
    config_files: &ConfigMap,
) -> Result<IndexMap<PathBuf, (ManagedDirectoryTomlConfig, ResourceOrigin)>> {
    let mut merged = IndexMap::new();
    for cf in config_files.values() {
        if let Some(bootstrap) = cf.bootstrap_config() {
            let origin = ResourceOrigin {
                config: cf.get_path().to_path_buf(),
                config_root: cf.config_root(),
                environment: crate::host::environments_for_config_path(cf.get_path()),
                source: None,
            };
            let mut layer_paths = IndexMap::new();
            for (path, mut directory) in bootstrap.directories {
                // skip before any validation: a path meant for another OS may not
                // even be absolute here
                if !os_matches(&directory.os) {
                    continue;
                }
                // the selector has done its job; overlapping selectors from
                // different hierarchies must not read as conflicting declarations
                directory.os.clear();
                let target = absolute_target(&path)?;
                if let Some(previous) = layer_paths.insert(target.clone(), path.clone()) {
                    bail!(
                        "managed directory paths '{previous}' and '{path}' normalize to the same target '{}'",
                        target.display()
                    );
                }
                merged
                    .entry(target)
                    .or_insert_with(|| (directory, origin.clone()));
            }
        }
    }
    Ok(merged)
}

fn validate_requests(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
) -> Result<()> {
    let files = files.iter().map(declared_layout).collect::<Vec<_>>();
    validate_layout(&files, directories)
}

/// Where a file entry is declared to be and when it is applied, which is known
/// without rendering it.
type DeclaredFile<'a> = (&'a Path, ManagedState, ManagedFilePhase);

fn declared_layout(file: &ManagedFileRequest) -> DeclaredFile<'_> {
    (&file.path, file.declared_state(), file.phase)
}

fn validate_layout(
    files: &[DeclaredFile<'_>],
    directories: &[ManagedDirectoryRequest],
) -> Result<()> {
    let directory_states = directories
        .iter()
        .map(|directory| (directory.path.as_path(), directory.state))
        .collect::<std::collections::HashMap<_, _>>();
    for &(path, state, _) in files {
        if directory_states.contains_key(path) {
            bail!(
                "managed system path '{}' is declared as both a file and a directory",
                path.display()
            );
        }
        validate_present_ancestors(path, state, &directory_states)?;
    }
    for directory in directories {
        validate_present_ancestors(&directory.path, directory.state, &directory_states)?;
    }
    for (path, state, phase) in files.iter().copied().chain(
        directories
            .iter()
            .map(|dir| (dir.path.as_path(), dir.state, dir.phase)),
    ) {
        for parent in directories
            .iter()
            .filter(|dir| path != dir.path && path.starts_with(&dir.path))
        {
            let invalid = match (state, parent.state) {
                (ManagedState::Present, ManagedState::Present) => {
                    phase == ManagedFilePhase::PrePackages
                        && parent.phase == ManagedFilePhase::PostPackages
                }
                (ManagedState::Absent, ManagedState::Absent) => {
                    phase == ManagedFilePhase::PostPackages
                        && parent.phase == ManagedFilePhase::PrePackages
                }
                _ => false,
            };
            if invalid {
                bail!(
                    "managed path '{}' ({}) conflicts with ancestor '{}' ({}): parent directories must be created before children and removed after children; adjust their phase declarations",
                    path.display(),
                    phase.as_str(),
                    parent.path.display(),
                    parent.phase.as_str()
                );
            }
        }
    }
    Ok(())
}

fn validate_present_ancestors(
    path: &Path,
    state: ManagedState,
    directory_states: &std::collections::HashMap<&Path, ManagedState>,
) -> Result<()> {
    if state != ManagedState::Present {
        return Ok(());
    }
    if let Some(parent) = path
        .ancestors()
        .skip(1)
        .find(|parent| directory_states.get(parent) == Some(&ManagedState::Absent))
    {
        bail!(
            "managed path '{}' cannot be present while managed ancestor '{}' is absent",
            path.display(),
            parent.display()
        );
    }
    Ok(())
}

impl ManagedFileRequest {
    /// A file another bootstrap section declares, such as `[bootstrap.ssh]`, with the content
    /// it computed. With `block_id`, `content` is the body of that marked block.
    pub(crate) fn generated(
        path: PathBuf,
        content: String,
        owner: Option<String>,
        group: Option<String>,
        mode: Option<u32>,
        block_id: Option<&str>,
        origin: ResourceOrigin,
    ) -> Self {
        let block = block_id.map(|id| BlockEdit {
            id: id.to_string(),
            comment: crate::edits::infer_comment(&path).to_string(),
        });
        Self {
            phase: ManagedFilePhase::PostPackages,
            mode: mode.or((block.is_none()).then_some(DEFAULT_FILE_MODE)),
            path,
            content: Some(content),
            owner,
            group,
            acl: None,
            state: ManagedState::Present,
            replace: false,
            notify: vec![],
            on_change: Default::default(),
            origin,
            rendered_empty: false,
            block,
            inspection: None,
        }
    }

    fn from_toml(
        root_config: &Config,
        path: PathBuf,
        mut config: ManagedFileTomlConfig,
        base: &Path,
        origin: ResourceOrigin,
        secrets: &super::secrets::SecretValues,
    ) -> Result<Self> {
        let block = block_edit(&path, &mut config)?;
        let metadata_only = block.is_none()
            && config.state == ManagedState::Present
            && config.source.is_none()
            && config.content.is_none();
        if metadata_only {
            validate_metadata_only(&path, &config)?;
        }
        if config.state == ManagedState::Present {
            validate_platform_permissions(
                "files",
                &path,
                config.mode.is_some(),
                config.group.is_some(),
                config.acl.as_ref(),
            )?;
        }
        let owner = nonempty("owner", config.owner)?;
        let group = nonempty("group", config.group)?;
        let mode = if metadata_only || block.is_some() {
            // A block leaves the mode of an existing file alone unless one
            // is declared; a file it creates gets the default at apply.
            config
                .mode
                .as_deref()
                .map(parse_explicit_mode)
                .transpose()?
        } else {
            Some(parse_mode(config.mode.as_deref(), DEFAULT_FILE_MODE)?)
        };
        if config.remove_empty && !config.template {
            bail!(
                "[bootstrap.files].\"{}\": remove_empty requires template = true",
                path.display()
            );
        }
        if config.remove_empty && config.state == ManagedState::Absent {
            bail!(
                "[bootstrap.files].\"{}\": remove_empty applies only to present files",
                path.display()
            );
        }
        let mut content = match (config.source, config.content, config.state) {
            (Some(_), Some(_), _) => {
                bail!(
                    "[bootstrap.files].\"{}\": source and content are mutually exclusive",
                    path.display()
                )
            }
            (Some(source), None, ManagedState::Present) => {
                let source = resolve_source_path(base, &source);
                Some(fs::read_to_string(&source).wrap_err_with(|| {
                    format!(
                        "[bootstrap.files].\"{}\": failed to read source {}",
                        path.display(),
                        source.display()
                    )
                })?)
            }
            (None, Some(content), ManagedState::Present) => Some(content),
            (None, None, _) => None,
            (_, _, ManagedState::Absent) => bail!(
                "[bootstrap.files].\"{}\": absent files must not declare source or content",
                path.display()
            ),
        };
        if config.template {
            let rendered = content
                .as_deref()
                .map(|content| {
                    secrets.render(
                        root_config,
                        content,
                        base,
                        &path,
                        &origin.config,
                        config.repeat.as_ref(),
                    )
                })
                .transpose()
                .wrap_err_with(|| {
                    format!(
                        "[bootstrap.files].\"{}\": failed to render template",
                        path.display()
                    )
                })?;
            content = rendered;
        }
        let rendered_empty = config.remove_empty
            && content
                .as_deref()
                .is_some_and(|content| content.trim().is_empty());
        let state = if rendered_empty {
            content = None;
            ManagedState::Absent
        } else {
            config.state
        };
        Ok(Self {
            path: path.clone(),
            content,
            phase: config.phase,
            owner,
            group,
            mode,
            acl: config.acl,
            state,
            replace: config.replace,
            notify: config.notify,
            on_change: without_empty_commands(&path, config.on_change),
            origin,
            rendered_empty,
            block,
            inspection: None,
        })
    }

    /// Whether this entry manages only an existing file's ownership or mode,
    /// leaving its content, and whether it exists at all, to something else.
    pub(crate) fn is_metadata_only(&self) -> bool {
        self.state == ManagedState::Present && self.content.is_none()
    }

    /// Whether this entry keeps a marked block in a file something else owns.
    pub(crate) fn is_block(&self) -> bool {
        self.block.is_some()
    }

    /// Why apply cannot make this change, if it cannot. Status, dry-run, and
    /// apply all use this, so they agree on what apply will do.
    fn refusal(&self) -> Option<String> {
        match self.inspection.as_ref()? {
            PathInspection::UntrustedParent { symlink } => Some(untrusted_parent_reason(symlink)),
            PathInspection::Present { kind, .. }
                if self.is_metadata_only() && *kind != ManagedPathKind::File =>
            {
                Some("only existing regular files are managed without source or content".into())
            }
            _ => None,
        }
    }

    /// A metadata-only target that does not exist is skipped, not created:
    /// mise has no content to create it with.
    fn is_missing_metadata_only_target(&self) -> bool {
        self.is_metadata_only() && matches!(self.inspection, Some(PathInspection::Missing))
    }

    /// Whether this file is being removed because its template rendered empty.
    pub(crate) fn rendered_empty(&self) -> bool {
        self.rendered_empty
    }

    /// The state the configuration declares, before an empty render turns a
    /// present file into a removal. Structural rules such as parent ordering
    /// hold for the declaration, so they do not depend on what renders.
    fn declared_state(&self) -> ManagedState {
        if self.rendered_empty {
            ManagedState::Present
        } else {
            self.state
        }
    }

    pub fn plan(&self) -> Result<ResourcePlan> {
        let plan = plan_file(self)?;
        let needs_sudo = plan.action.is_change() && self.needs_sudo()?;
        Ok(plan
            .with_origin(self.origin.clone())
            .with_file_phase(self.phase)
            .with_needs_sudo(needs_sudo))
    }

    #[cfg(unix)]
    fn batch_change(&self, plan: &ResourcePlan) -> Result<BatchChange> {
        let removes = plan.action == ResourceAction::Remove;
        Ok(BatchChange {
            path: self.path.clone(),
            creates: plan.action == ResourceAction::Create,
            creates_directory: false,
            updates_directory: false,
            directory_mode: 0,
            parent_access: parent_access(false, !removes && !self.is_metadata_only(), removes),
            directory: false,
            needs_sudo: plan.needs_sudo,
            needs_sudo_in_new_directory: declared_identity_needs_privilege(
                self.owner.as_deref(),
                self.group.as_deref(),
                self.mode,
                false,
            )?,
            needs_sudo_in_own_directory: self.needs_sudo_in_own_directory(plan.action)?,
        })
    }

    /// What [`change_runs_elevated`] decides once the parent is a directory
    /// the user owns and can read, write and search: only the identity the
    /// entry declares and the entry itself count.
    #[cfg(unix)]
    fn needs_sudo_in_own_directory(&self, action: ResourceAction) -> Result<bool> {
        // A directory's owner may remove any entry in it.
        if action == ResourceAction::Remove {
            return Ok(false);
        }
        let (owner, group) = (self.owner.as_deref(), self.group.as_deref());
        if declared_identity_needs_privilege(owner, group, self.mode, false)? {
            return Ok(true);
        }
        let entry = match own_directory_entry(&self.path) {
            Ok(Some(entry)) => entry,
            Ok(None) => return Ok(false),
            // A parent the user may read but not search now still lists its
            // entries: a missing one is created as above; root inspects any
            // other.
            Err(error) if is_permission_denied(&error) => {
                return Ok(listed_in_parent(&self.path) != Some(false));
            }
            Err(error) => return Err(error),
        };
        let uid = nix::unistd::geteuid().as_raw();
        Ok(if self.is_metadata_only() {
            entry.kind == ManagedPathKind::File && entry.uid != uid
        } else {
            entry.kind != ManagedPathKind::File
                || ((owner.is_some() || group.is_some()) && entry.uid != uid)
                || (self.block.is_some()
                    && group.is_none()
                    && keeps_a_group_the_user_lacks(&self.path)?)
        })
    }

    #[cfg(windows)]
    fn batch_change(&self, plan: &ResourcePlan) -> Result<BatchChange> {
        Ok(BatchChange {
            request: self.inspection_request(),
            inspection: self.inspection.clone().unwrap_or(PathInspection::Missing),
            needs_sudo: plan.needs_sudo,
        })
    }

    fn inspection_request(&self) -> PrivilegedPathInspection {
        PrivilegedPathInspection {
            path: self.path.clone(),
            // Absent and metadata-only files have no content to compare.
            expected_content: self.content.clone(),
            block: self.block.clone(),
            owner: self.owner.clone(),
            group: self.group.clone(),
            mode: self.mode,
            acl: self.acl.clone(),
            check_metadata: self.state == ManagedState::Present,
            check_parent_symlinks: true,
            directory: false,
            recursive: false,
        }
    }

    /// Whether apply makes this entry's change through sudo rather than as
    /// the current user. See [`change_needs_sudo`].
    fn needs_sudo(&self) -> Result<bool> {
        match &self.inspection {
            Some(inspection) => change_needs_sudo(&self.inspection_request(), inspection),
            None => Ok(false),
        }
    }

    /// Fail for a target this user may not read, which only a preview leaves uninspected on
    /// Unix.
    fn refuse_uninspected(&self) -> Result<()> {
        refuse_uninspected(self.inspection.as_ref(), &self.path)
    }

    fn operation(&self) -> Result<Option<PrivilegedAction>> {
        match self.plan()?.action {
            ResourceAction::Noop => return Ok(None),
            ResourceAction::Unknown => {
                self.refuse_uninspected()?;
                if let Some(reason) = self.refusal() {
                    bail!(
                        "refusing to {} {}: {reason}",
                        match self.state {
                            ManagedState::Absent => "remove file",
                            ManagedState::Present if self.is_metadata_only() => {
                                "set permissions on"
                            }
                            ManagedState::Present => "write file",
                        },
                        self.path.display()
                    )
                }
                if self.state == ManagedState::Absent {
                    bail!(
                        "refusing to remove directory {} as a file; declare it in [bootstrap.directories]",
                        self.path.display()
                    )
                }
                if self.block.is_some() {
                    bail!(
                        "refusing to edit non-file path {}; a block needs a regular file",
                        self.path.display()
                    )
                }
                bail!(
                    "refusing to replace non-file path {}; set replace = true to allow replacement",
                    self.path.display()
                )
            }
            _ => {}
        }
        Ok(Some(match (self.state, &self.content, &self.block) {
            (ManagedState::Present, Some(body), Some(block)) => PrivilegedAction::EditBlock {
                path: self.path.clone(),
                block: block.clone(),
                body: body.clone(),
                owner: self.owner.clone(),
                group: self.group.clone(),
                mode: self.mode,
                acl: self.acl.clone(),
            },
            (ManagedState::Present, Some(content), None) => PrivilegedAction::WriteFile {
                path: self.path.clone(),
                content: content.clone(),
                owner: self.owner.clone(),
                group: self.group.clone(),
                mode: self.mode.unwrap_or(DEFAULT_FILE_MODE),
                acl: self.acl.clone(),
                replace: self.replace,
            },
            (ManagedState::Present, None, _) => PrivilegedAction::SetFileMetadata {
                path: self.path.clone(),
                owner: self.owner.clone(),
                group: self.group.clone(),
                mode: self.mode,
                acl: self.acl.clone(),
            },
            (ManagedState::Absent, _, _) => PrivilegedAction::RemoveFile {
                path: self.path.clone(),
            },
        }))
    }
}

const DEFAULT_FILE_MODE: u32 = 0o644;

/// Refuse the permission keys this platform has no equivalent for. Ignoring one could leave a
/// file open that the config closes.
fn validate_platform_permissions(
    section: &str,
    path: &Path,
    mode: bool,
    group: bool,
    acl: Option<&Acl>,
) -> Result<()> {
    let label = format!("[bootstrap.{section}].\"{}\"", path.display());
    if acl.is_some_and(Acl::is_empty) {
        bail!("{label}: acl must name at least one account");
    }
    if acl.is_some() && !cfg!(windows) {
        bail!(
            "{label}: acl works only on Windows; set mode, owner, and group, or os = \"windows\" for a Windows path"
        );
    }
    for (declared, key) in [(mode, "mode"), (group, "group")] {
        if declared && cfg!(windows) {
            bail!(
                "{label}: Windows has no {key}; list the accounts that may access it in acl, or set os = \"unix\""
            );
        }
    }
    Ok(())
}

/// Check a `block` entry and turn its body into the entry's content, so the
/// rest of the file pipeline sees a file with content to compare and write.
fn block_edit(path: &Path, config: &mut ManagedFileTomlConfig) -> Result<Option<BlockEdit>> {
    let label = format!("[bootstrap.files].\"{}\"", path.display());
    let Some(body) = config.block.take() else {
        if config.id.is_some() {
            bail!("{label}: id requires block");
        }
        return Ok(None);
    };
    let Some(id) = config.id.take() else {
        bail!("{label}: block requires id");
    };
    if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("{label}: id must be a non-empty name without whitespace");
    }
    if config.source.is_some() || config.content.is_some() {
        bail!("{label}: block cannot be combined with source or content");
    }
    if config.state == ManagedState::Absent {
        bail!("{label}: block cannot be used with state = \"absent\"");
    }
    if config.replace || config.remove_empty {
        bail!("{label}: block cannot be combined with replace or remove_empty");
    }
    config.content = Some(body);
    Ok(Some(BlockEdit {
        id,
        comment: crate::edits::infer_comment(path).to_string(),
    }))
}

/// A present entry without `source` or `content` manages only the metadata it
/// declares, so it must declare some, and must not ask for anything that
/// would write or replace the file.
fn validate_metadata_only(path: &Path, config: &ManagedFileTomlConfig) -> Result<()> {
    if config.mode.is_none()
        && config.owner.is_none()
        && config.group.is_none()
        && config.acl.is_none()
    {
        bail!(
            "[bootstrap.files].\"{}\": present files require source, content, or at least one of mode, owner, group, or acl",
            path.display()
        );
    }
    // remove_empty also requires template, but say what is actually missing.
    for (enabled, key) in [
        (config.template, "template"),
        (config.remove_empty, "remove_empty"),
    ] {
        if enabled {
            bail!(
                "[bootstrap.files].\"{}\": {key} requires source or content",
                path.display()
            );
        }
    }
    if config.replace {
        bail!(
            "[bootstrap.files].\"{}\": replace requires source or content; a file whose content mise does not manage is never replaced",
            path.display()
        );
    }
    Ok(())
}

fn resolve_source_path(base: &Path, source: &str) -> PathBuf {
    let source = if source.starts_with("~/") {
        mise_util::file::replace_path(source)
    } else {
        PathBuf::from(source)
    };
    if source.is_absolute() {
        source
    } else {
        base.join(source)
    }
}

impl ManagedDirectoryRequest {
    /// Whether applying it puts a directory in the place of a link or file.
    fn replaces_other_type(&self) -> bool {
        self.state == ManagedState::Present
            && self.replace
            && matches!(
                &self.inspection,
                Some(PathInspection::Present { kind, .. }) if *kind != ManagedPathKind::Directory
            )
    }

    /// A directory another bootstrap section needs, such as `~/.ssh` for `[bootstrap.ssh]`.
    pub(crate) fn generated(
        path: PathBuf,
        owner: Option<String>,
        group: Option<String>,
        mode: u32,
        origin: ResourceOrigin,
    ) -> Self {
        Self {
            path,
            phase: ManagedFilePhase::PostPackages,
            owner,
            group,
            mode,
            acl: None,
            state: ManagedState::Present,
            recursive: false,
            replace: false,
            notify: vec![],
            on_change: Default::default(),
            origin,
            inspection: None,
        }
    }

    fn from_toml(
        path: PathBuf,
        config: ManagedDirectoryTomlConfig,
        origin: ResourceOrigin,
    ) -> Result<Self> {
        if config.state == ManagedState::Present && config.recursive {
            bail!(
                "[bootstrap.directories].\"{}\": recursive is only valid with state = \"absent\"",
                path.display()
            );
        }
        if config.state == ManagedState::Present {
            validate_platform_permissions(
                "directories",
                &path,
                config.mode.is_some(),
                config.group.is_some(),
                config.acl.as_ref(),
            )?;
        }
        Ok(Self {
            path: path.clone(),
            phase: config.phase,
            owner: nonempty("owner", config.owner)?,
            group: nonempty("group", config.group)?,
            mode: parse_mode(config.mode.as_deref(), 0o755)?,
            acl: config.acl,
            state: config.state,
            recursive: config.recursive,
            replace: config.replace,
            notify: config.notify,
            on_change: without_empty_commands(&path, config.on_change),
            origin,
            inspection: None,
        })
    }

    pub fn plan(&self) -> Result<ResourcePlan> {
        let plan = plan_directory(self)?;
        let needs_sudo = plan.action.is_change() && self.needs_sudo()?;
        Ok(plan
            .with_origin(self.origin.clone())
            .with_file_phase(self.phase)
            .with_needs_sudo(needs_sudo))
    }

    #[cfg(unix)]
    fn batch_change(&self, plan: &ResourcePlan) -> Result<BatchChange> {
        let creates = plan.action == ResourceAction::Create;
        let present = self.state == ManagedState::Present;
        Ok(BatchChange {
            path: self.path.clone(),
            creates,
            creates_directory: creates && present,
            updates_directory: plan.action == ResourceAction::Update && present,
            directory_mode: self.mode,
            parent_access: parent_access(true, false, plan.action != ResourceAction::Update),
            directory: true,
            needs_sudo: plan.needs_sudo,
            needs_sudo_in_new_directory: declared_identity_needs_privilege(
                self.owner.as_deref(),
                self.group.as_deref(),
                Some(self.mode),
                true,
            )?,
            needs_sudo_in_own_directory: self.needs_sudo_in_own_directory()?,
        })
    }

    /// What [`directory_change_needs_sudo`] decides once the parent is a
    /// directory the user owns and can read, write and search.
    #[cfg(unix)]
    fn needs_sudo_in_own_directory(&self) -> Result<bool> {
        // A recursive removal always runs as root; see
        // `requires_preemptive_elevation`.
        if self.state != ManagedState::Present {
            return Ok(self.recursive);
        }
        let (owner, group) = (self.owner.as_deref(), self.group.as_deref());
        if declared_identity_needs_privilege(owner, group, Some(self.mode), true)? {
            return Ok(true);
        }
        let entry = match own_directory_entry(&self.path) {
            Ok(Some(entry)) => entry,
            Ok(None) => return Ok(false),
            // A parent the user may read but not search now still lists its
            // entries: a missing one is created as above; root inspects any
            // other.
            Err(error) if is_permission_denied(&error) => {
                return Ok(listed_in_parent(&self.path) != Some(false));
            }
            Err(error) => return Err(error),
        };
        // Apply opens the directory for reading before changing it.
        Ok(entry.kind != ManagedPathKind::Directory
            || entry.uid != nix::unistd::geteuid().as_raw()
            || entry.mode & 0o400 == 0)
    }

    #[cfg(windows)]
    fn batch_change(&self, plan: &ResourcePlan) -> Result<BatchChange> {
        Ok(BatchChange {
            request: self.inspection_request(),
            inspection: self.inspection.clone().unwrap_or(PathInspection::Missing),
            needs_sudo: plan.needs_sudo,
        })
    }

    fn inspection_request(&self) -> PrivilegedPathInspection {
        PrivilegedPathInspection {
            path: self.path.clone(),
            expected_content: None,
            block: None,
            owner: self.owner.clone(),
            group: self.group.clone(),
            mode: Some(self.mode),
            acl: self.acl.clone(),
            check_metadata: self.state == ManagedState::Present,
            check_parent_symlinks: true,
            directory: true,
            recursive: self.recursive,
        }
    }

    /// Whether apply makes this entry's change through sudo rather than as
    /// the current user. See [`change_needs_sudo`].
    fn needs_sudo(&self) -> Result<bool> {
        match &self.inspection {
            Some(inspection) => change_needs_sudo(&self.inspection_request(), inspection),
            None => Ok(false),
        }
    }

    fn operation(&self) -> Result<Option<PrivilegedAction>> {
        let action = self.plan()?.action;
        refuse_uninspected(self.inspection.as_ref(), &self.path)?;
        if action == ResourceAction::Unknown
            && let Some(PathInspection::UntrustedParent { symlink }) = &self.inspection
        {
            bail!(
                "refusing to {} {}: {}",
                match self.state {
                    ManagedState::Absent => "remove directory",
                    ManagedState::Present => "create directory",
                },
                self.path.display(),
                untrusted_parent_reason(symlink)
            );
        }
        match action {
            ResourceAction::Noop => return Ok(None),
            ResourceAction::Unknown if self.state == ManagedState::Absent => bail!(
                "refusing to remove non-directory path {} as a directory; declare it in [bootstrap.files]",
                self.path.display()
            ),
            ResourceAction::Unknown => bail!(
                "refusing to replace non-directory path {}; set replace = true to allow replacement",
                self.path.display()
            ),
            _ => {}
        }
        Ok(Some(match self.state {
            ManagedState::Present => PrivilegedAction::CreateDirectory {
                path: self.path.clone(),
                owner: self.owner.clone(),
                group: self.group.clone(),
                mode: self.mode,
                acl: self.acl.clone(),
                replace: self.replace,
            },
            ManagedState::Absent => PrivilegedAction::RemoveDirectory {
                path: self.path.clone(),
                recursive: self.recursive,
            },
        }))
    }
}

impl PrivilegedPlan {
    /// Apply actions as the current user until elevation is required. Actions
    /// that could mutate state before reporting a permission error are sent to
    /// the privileged helper without first attempting them. Everything from
    /// that action on goes to the helper, in order, since a later action may
    /// depend on it in ways its path does not show (a parent it creates, or a
    /// symlinked spelling of one).
    fn apply_until_elevation_required(self) -> Result<Self> {
        let mut actions = self.actions.into_iter();
        while let Some(action) = actions.next() {
            if action.requires_preemptive_elevation()? {
                return Ok(Self {
                    actions: std::iter::once(action).chain(actions).collect(),
                });
            }
            match action.apply() {
                Ok(()) => {}
                Err(error) if is_permission_denied(&error) => {
                    return Ok(Self {
                        actions: std::iter::once(action).chain(actions).collect(),
                    });
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Self::default())
    }
}

#[cfg(unix)]
/// One change of a batch, as [`runs_with_sudo`] sees it.
#[derive(Clone, Debug)]
struct BatchChange {
    path: PathBuf,
    /// The change creates the path.
    creates: bool,
    /// The change creates a directory.
    creates_directory: bool,
    /// The change sets the metadata of a directory that exists.
    updates_directory: bool,
    /// The mode the directory has after the change.
    directory_mode: u32,
    /// The permission bits apply needs on the parent directory to make the
    /// change; see [`parent_access`].
    parent_access: u32,
    /// The change is to a directory, which apply reaches with the directory
    /// walk.
    directory: bool,
    /// Whether the change needs sudo, judged by what is on disk now.
    needs_sudo: bool,
    /// Whether it needs sudo once its parent is a directory the user
    /// created; see [`declared_identity_needs_privilege`].
    needs_sudo_in_new_directory: bool,
    /// Whether it needs sudo once its parent is a directory the user owns
    /// and can read, write and search, judging only the entry itself.
    needs_sudo_in_own_directory: bool,
}

#[cfg(unix)]
/// Which of one batch's changes, in apply order, go through sudo: the first
/// that needs it and every change after it, which
/// [`PrivilegedPlan::apply_until_elevation_required`] sends to the privileged
/// helper with it. A change inside a directory an earlier change creates or
/// changes as the user is judged as apply will see it, with that directory
/// as the earlier change leaves it.
fn runs_with_sudo(changes: &[BatchChange]) -> Vec<bool> {
    if is_root() {
        return vec![false; changes.len()];
    }
    let mut directories: Vec<PlannedDirectory<&Path>> = vec![];
    let mut elevated = false;
    changes
        .iter()
        .map(|change| {
            elevated |= match planned_parent(&change.path, &directories) {
                // A mode that keeps its owner out leaves the change to root.
                Some(parent) if !parent.allows(change.parent_access, change.directory) => true,
                // Nothing exists yet inside a directory the batch creates.
                Some(parent) if parent.created && change.creates => {
                    change.needs_sudo_in_new_directory
                }
                // The user's own parent, as an earlier change leaves it, which
                // may open up what it denies now.
                Some(parent) if parent.is_parent => change.needs_sudo_in_own_directory,
                _ => change.needs_sudo,
            };
            if !elevated && (change.creates_directory || change.updates_directory) {
                directories.push(PlannedDirectory {
                    path: &change.path,
                    mode: change.directory_mode,
                    created: change.creates_directory,
                });
            }
            elevated
        })
        .collect()
}

/// One change of a batch, as [`runs_with_sudo`] sees it.
#[cfg(windows)]
struct BatchChange {
    request: PrivilegedPathInspection,
    inspection: PathInspection,
    /// Whether this user is refused the change, judged by what is on disk now.
    needs_sudo: bool,
}

/// Which of one batch's changes this user is refused, and every change after the first of them.
/// Each is judged with the directories that earlier changes create, and with the access lists
/// they set.
#[cfg(windows)]
fn runs_with_sudo(changes: &[BatchChange]) -> Vec<bool> {
    if crate::windows_security::is_elevated() {
        return vec![false; changes.len()];
    }
    let mut planned = windows::PlannedDirectories::default();
    let mut refused = false;
    changes
        .iter()
        .map(|change| {
            refused |=
                windows::change_needs_elevation(&change.request, &change.inspection, &planned)
                    .unwrap_or_else(|error| {
                        debug!("cannot predict a change in its batch: {error}");
                        change.needs_sudo
                    });
            planned.add(&change.request, &change.inspection);
            refused
        })
        .collect()
}

#[cfg(unix)]
/// A directory an earlier change in the batch creates or changes as the
/// user, as that change leaves it.
#[derive(Clone, Copy, Debug)]
struct PlannedDirectory<P> {
    path: P,
    mode: u32,
    /// The change creates it, so it is the user's.
    created: bool,
}

#[cfg(unix)]
/// The deepest of `directories` above a path, from [`planned_parent`].
#[derive(Clone, Copy, Debug)]
struct PlannedParent {
    mode: u32,
    created: bool,
    /// It is the path's parent itself. Otherwise apply passes through it,
    /// and the directories it creates along the way get the default mode
    /// (see [`implicit_directory_mode`]).
    is_parent: bool,
    /// The next directory down toward the path is missing now, so creating
    /// a directory there creates it inside this one.
    missing_below: bool,
}

#[cfg(unix)]
impl PlannedParent {
    /// Whether its owner can make a change that needs `access` on the
    /// parent directory, for a directory when `directory`.
    fn allows(&self, access: u32, directory: bool) -> bool {
        let grants = |mode: u32, needed: u32| mode & needed == needed;
        if self.is_parent {
            return grants(self.mode, access);
        }
        let walk = if directory { walk_access() } else { 0o100 };
        if !self.missing_below {
            return grants(self.mode, walk);
        }
        // The directories between are created now, inside this one, with
        // the default mode; the last of them is the parent.
        grants(self.mode, walk_access() | 0o200)
            && grants(implicit_directory_mode(), walk_access() | 0o200 | access)
    }
}

#[cfg(unix)]
/// The mode a directory gets when apply creates it along the way to another:
/// `0777` less the umask. Linux reports the umask without changing it;
/// elsewhere mise assumes it leaves the owner's bits, as nearly all do.
fn implicit_directory_mode() -> u32 {
    let umask = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Umask:"))
                .and_then(|umask| u32::from_str_radix(umask.trim(), 8).ok())
        })
        .unwrap_or(0o022);
    0o777 & !umask
}

#[cfg(unix)]
/// The deepest of `directories` above `path`, if any.
fn planned_parent<P: AsRef<Path>>(
    path: &Path,
    directories: &[PlannedDirectory<P>],
) -> Option<PlannedParent> {
    directories
        .iter()
        .filter(|directory| {
            let directory = directory.path.as_ref();
            path != directory && path.starts_with(directory)
        })
        .max_by_key(|directory| directory.path.as_ref().components().count())
        .map(|directory| {
            let directory_path = directory.path.as_ref();
            let below = path
                .strip_prefix(directory_path)
                .ok()
                .and_then(|rest| rest.components().next())
                .map(|next| directory_path.join(next));
            PlannedParent {
                mode: directory.mode,
                created: directory.created,
                is_parent: path.parent() == Some(directory_path),
                missing_below: directory.created
                    || below.is_some_and(|below| match fs::symlink_metadata(&below) {
                        Ok(_) => false,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                        // Hidden by a parent the user cannot search now:
                        // missing unless it lists it.
                        Err(_) => listed_in_parent(&below) != Some(true),
                    }),
            }
        })
}

#[cfg(unix)]
/// The permission bits the owner needs on a parent directory for apply to
/// change an entry in it: write to add or remove one, read too for a file
/// write, which opens the parent to sync it, and search, plus what the
/// directory walk needs for a directory (see [`walk_access`]).
fn parent_access(directory: bool, write: bool, adds_or_removes: bool) -> u32 {
    let search = if directory { walk_access() } else { 0o100 };
    let write = if write { 0o600 } else { 0 };
    let add = if adds_or_removes { 0o200 } else { 0 };
    search | write | add
}

#[cfg(unix)]
/// The permission bits [`open_or_create_directory_tree`] needs on each
/// directory it passes: search on Linux, where it opens them with `O_PATH`,
/// and read too elsewhere, where it opens them for reading.
fn walk_access() -> u32 {
    if cfg!(target_os = "linux") {
        0o100
    } else {
        0o500
    }
}

/// How the files and directories a plan describes are applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyBatches {
    /// All at once, as `mise bootstrap files apply` does.
    One,
    /// One batch per [`ManagedFilePhase`], as `mise bootstrap` does.
    PerPhase,
}

/// The plans of `files` and `directories`, in that order, with each change
/// marked that apply makes through sudo, counting the changes that follow one
/// into the privileged batch (see [`runs_with_sudo`]).
pub fn plans(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    batches: ApplyBatches,
) -> Result<(Vec<ResourcePlan>, Vec<ResourcePlan>)> {
    let mut file_plans = files
        .iter()
        .map(ManagedFileRequest::plan)
        .collect::<Result<Vec<_>>>()?;
    let mut directory_plans = directories
        .iter()
        .map(ManagedDirectoryRequest::plan)
        .collect::<Result<Vec<_>>>()?;
    let phases = match batches {
        ApplyBatches::One => vec![None],
        ApplyBatches::PerPhase => vec![
            Some(ManagedFilePhase::PrePackages),
            Some(ManagedFilePhase::PostPackages),
        ],
    };
    for phase in phases {
        let in_batch =
            |entry_phase: ManagedFilePhase| phase.is_none_or(|phase| phase == entry_phase);
        // Apply order: present directories from the top down, files, then
        // absent directories from the bottom up.
        let mut present = (0..directories.len())
            .filter(|&index| {
                directories[index].state == ManagedState::Present
                    && in_batch(directories[index].phase)
            })
            .collect::<Vec<_>>();
        present.sort_by_key(|&index| directories[index].path.components().count());
        let mut absent = (0..directories.len())
            .filter(|&index| {
                directories[index].state == ManagedState::Absent
                    && in_batch(directories[index].phase)
            })
            .collect::<Vec<_>>();
        absent
            .sort_by_key(|&index| std::cmp::Reverse(directories[index].path.components().count()));
        let entries = present
            .into_iter()
            .map(Err)
            .chain(
                (0..files.len())
                    .filter(|&index| in_batch(files[index].phase))
                    .map(Ok),
            )
            .chain(absent.into_iter().map(Err))
            .filter(|entry| match *entry {
                Ok(index) => file_plans[index].action.is_change(),
                Err(index) => directory_plans[index].action.is_change(),
            })
            .collect::<Vec<_>>();
        let changes = entries
            .iter()
            .map(|entry| match *entry {
                Ok(index) => files[index].batch_change(&file_plans[index]),
                Err(index) => directories[index].batch_change(&directory_plans[index]),
            })
            .collect::<Result<Vec<_>>>()?;
        let runs = runs_with_sudo(&changes);
        for (entry, needs_sudo) in entries.into_iter().zip(runs) {
            match entry {
                Ok(index) => file_plans[index].needs_sudo = needs_sudo,
                Err(index) => directory_plans[index].needs_sudo = needs_sudo,
            }
        }
    }
    Ok((file_plans, directory_plans))
}

/// Whether [`apply_with_accounts`] changes anything.
#[derive(Clone, Copy, Debug)]
pub enum ApplyMode<'a> {
    Apply,
    DryRun {
        /// Files a preview could not inspect, listed beside its changes
        not_inspected: &'a [ResourcePlan],
    },
}

impl<'a> ApplyMode<'a> {
    pub fn new(dry_run: bool, not_inspected: &'a [ResourcePlan]) -> Self {
        if dry_run {
            Self::DryRun { not_inspected }
        } else {
            Self::Apply
        }
    }
}

pub fn apply_with_accounts(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
    missing_principals: MissingPrincipals,
    mode: ApplyMode,
    yes: bool,
) -> Result<ApplyReport> {
    check_principals(
        files,
        directories,
        accounts,
        allow_pending_accounts,
        missing_principals,
    )?;
    let (dry_run, not_inspected) = match mode {
        ApplyMode::Apply => (false, &[][..]),
        ApplyMode::DryRun { not_inspected } => (true, not_inspected),
    };
    apply_labeled(
        files,
        directories,
        "system files",
        not_inspected,
        dry_run,
        yes,
        true,
    )
}

/// Apply files and directories, naming them `label` in the prompt and the
/// summary. With `elevate` false, a change mise cannot make as the current
/// user is an error instead of a step through the privileged helper, so the
/// files stay owned by that user.
pub(crate) fn apply_labeled(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    label: &str,
    not_inspected: &[ResourcePlan],
    dry_run: bool,
    yes: bool,
    elevate: bool,
) -> Result<ApplyReport> {
    let mut plan = PrivilegedPlan::default();
    // Whether each of the plan's actions goes through sudo, for a dry run
    let mut needs_sudo = vec![];
    let mut report = ApplyReport::default();
    let mut unknown = vec![];
    let mut present_directories = directories
        .iter()
        .filter(|request| request.state == ManagedState::Present)
        .collect::<Vec<_>>();
    present_directories.sort_by_key(|request| request.path.components().count());
    for directory in present_directories {
        let resource = directory.plan()?;
        if dry_run && resource.action == ResourceAction::Unknown {
            unknown.push(resource);
            continue;
        }
        if let Some(action) = directory.operation()? {
            plan.actions.push(action);
            needs_sudo.push(directory.batch_change(&resource)?);
            report
                .notified_services
                .notify_directory(&directory.path, &directory.notify);
            report.note_on_change(&directory.path, &directory.origin, &directory.on_change);
        }
    }
    for file in files {
        if file.is_missing_metadata_only_target() {
            warn!(
                "not setting permissions on {}: it is absent; its content is not managed by mise",
                file.path.display()
            );
            report.skip_on_change(&file.path, &file.origin);
            continue;
        }
        let resource = file.plan()?;
        if dry_run && resource.action == ResourceAction::Unknown {
            // the real apply leaves this target alone, so preview no command
            if file.is_metadata_only() && file.refusal().is_some() {
                report.skip_on_change(&file.path, &file.origin);
            }
            unknown.push(resource);
            continue;
        }
        // Nothing in this entry can make such a target manageable, since it
        // never replaces its target, so it is reported and left, not an error.
        if resource.action == ResourceAction::Unknown
            && file.is_metadata_only()
            && let Some(reason) = file.refusal()
        {
            warn!(
                "not setting permissions on {}: {reason}",
                file.path.display()
            );
            report.skip_on_change(&file.path, &file.origin);
            continue;
        }
        if let Some(action) = file.operation()? {
            plan.actions.push(action);
            needs_sudo.push(file.batch_change(&resource)?);
            report
                .notified_services
                .notify_file(&file.path, &file.notify);
            report.note_on_change(&file.path, &file.origin, &file.on_change);
        }
    }
    let mut absent_directories = directories
        .iter()
        .filter(|request| request.state == ManagedState::Absent)
        .collect::<Vec<_>>();
    absent_directories.sort_by_key(|request| std::cmp::Reverse(request.path.components().count()));
    for directory in absent_directories {
        let resource = directory.plan()?;
        if dry_run && resource.action == ResourceAction::Unknown {
            unknown.push(resource);
            continue;
        }
        if let Some(action) = directory.operation()? {
            plan.actions.push(action);
            needs_sudo.push(directory.batch_change(&resource)?);
            report
                .notified_services
                .notify_directory(&directory.path, &directory.notify);
            report.note_on_change(&directory.path, &directory.origin, &directory.on_change);
        }
    }
    let predicted_sudo = runs_with_sudo(&needs_sudo);
    if dry_run {
        for (action, needs_sudo) in plan.actions.iter().zip(predicted_sudo) {
            let description = action.description();
            if needs_sudo && elevate {
                miseprintln!("would {description} ({WITH_ELEVATION})");
            } else {
                miseprintln!("would {description}");
            }
        }
        for resource in &unknown {
            warn!(
                "would not change {}: current {}, desired {} (manual action required)",
                resource.id, resource.current, resource.desired
            );
        }
        for resource in not_inspected {
            warn!("would not change {}: {}", resource.id, resource.current);
        }
        if plan.actions.is_empty() && unknown.is_empty() && not_inspected.is_empty() {
            info!("{label}: already converged");
        }
        return Ok(report);
    }
    if plan.actions.is_empty() {
        info!("{label}: already converged");
        return Ok(report);
    }
    if mise_ui::prompt::should_ask(yes)
        && !mise_ui::prompt::confirm(format!("{label}: apply {} change(s)?", plan.actions.len()))?
            .is_yes()
    {
        info!("{label}: skipped");
        return Ok(ApplyReport {
            declined: true,
            ..Default::default()
        });
    }
    // Written down before any file changes: once a file that notifies a
    // service matches, a later run has nothing to notify, so a run that stops
    // before its services stage would lose the reload. A failed write keeps
    // the record too, since part of the plan may already be applied. The
    // record stays locked until the files are written, so a services apply
    // running meanwhile reloads with the new files, not the old ones.
    #[cfg(any(target_os = "linux", windows))]
    let _recorded = crate::pending_reloads::record(
        &crate::pending_reloads::default_path(),
        &report.notified_services,
    );
    // the same for `on_change` commands
    let on_change = crate::on_change::record(&crate::on_change::default_path(), &report.changed)?;
    report.recorded = on_change.id.clone();
    let change_count = plan.actions.len();
    if elevate {
        plan.run_predicted(&predicted_sudo)?;
    } else if let Some(action) = plan.apply_until_elevation_required()?.actions.first() {
        bail!(
            "{label}: cannot {} as the current user; fix its owner or permissions and run the apply again",
            action.description()
        );
    }
    info!("{label}: applied {change_count} change(s)");
    Ok(report)
}

impl PrivilegedPlan {
    /// Apply the plan, as the current user until a change needs root, and the
    /// rest through the privileged helper.
    pub(crate) fn run(self) -> Result<()> {
        self.run_predicted(&[])
    }

    /// [`Self::run`], given what plans predict for each action
    /// ([`runs_with_sudo`]), which also knows the changes that need sudo only
    /// because the user is refused once they are tried.
    #[cfg(unix)]
    pub(crate) fn run_predicted(self, predicted_sudo: &[bool]) -> Result<()> {
        // When a change is known to need root, find out whether the
        // privileged helper will run before changing anything as the user: a
        // file written first and a refusal after it would leave the file
        // changed without the services it notifies ever being told.
        if !is_root() && self.needs_root_after_user_changes(predicted_sudo)? {
            let (program, args) = helper_command()?;
            let nothing = serde_json::to_vec(&PrivilegedPlan::default())?;
            crate::sudo::ensure_helper_elevation_available(&program, &args, &nothing)?;
        }
        let privileged_plan = self.apply_until_elevation_required()?;
        if privileged_plan.actions.is_empty() {
            return Ok(());
        }
        let input = serde_json::to_vec(&privileged_plan)?;
        let (program, args) = helper_command()?;
        crate::sudo::run_with_input(&program, &args, &input)
    }

    /// [`Self::run`], given which actions plans predict this user is refused. Then nothing is
    /// changed: Windows has no `sudo` to retry them with.
    #[cfg(windows)]
    pub(crate) fn run_predicted(self, predicted_refusals: &[bool]) -> Result<()> {
        let refused = self
            .actions
            .iter()
            .zip(predicted_refusals)
            .find_map(|(action, refused)| refused.then_some(action));
        if let Some(action) = refused {
            bail!(
                "cannot {}: {}",
                action.description(),
                crate::windows_security::ELEVATION_HINT
            );
        }
        for action in &self.actions {
            action
                .apply()
                .map_err(|error| windows::explain_refusal(error, &action.description()))?;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl PrivilegedPlan {
    /// Whether some action is known to need root after an earlier one would
    /// change something as the user. With nothing before it, the helper run
    /// is the first thing that happens anyway.
    fn needs_root_after_user_changes(&self, predicted_sudo: &[bool]) -> Result<bool> {
        let mut directories = vec![];
        for (index, action) in self.actions.iter().enumerate() {
            if predicted_sudo.get(index).copied().unwrap_or(false)
                || action.requires_preemptive_elevation_after(&directories)?
            {
                return Ok(index > 0);
            }
            if let PrivilegedAction::CreateDirectory { path, mode, .. } = action {
                directories.push(PlannedDirectory {
                    path: path.clone(),
                    mode: *mode,
                    created: fs::symlink_metadata(path).is_err(),
                });
            }
        }
        Ok(false)
    }
}

/// The command [`PrivilegedPlan::run`] elevates to apply its plan.
#[cfg(unix)]
fn helper_command() -> Result<(String, Vec<String>)> {
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    let args = [
        "--no-config",
        "--no-env",
        "--no-hooks",
        "bootstrap",
        "__apply-system-plan",
    ]
    .map(str::to_string)
    .to_vec();
    Ok((executable, args))
}

/// A system file whose content mise renders itself, such as a LaunchDaemon
/// plist. It is inspected and written like a `[bootstrap.files]` entry, through
/// the same privileged helper, which runs only when the file has to change.
#[derive(Clone, Debug)]
pub(crate) struct SystemFile {
    request: ManagedFileRequest,
}

impl SystemFile {
    pub(crate) fn new(path: PathBuf, content: String, owner: &str, group: &str, mode: u32) -> Self {
        Self {
            request: ManagedFileRequest {
                phase: ManagedFilePhase::default(),
                path,
                content: Some(content),
                owner: Some(owner.to_string()),
                group: Some(group.to_string()),
                mode: Some(mode),
                acl: None,
                state: ManagedState::Present,
                replace: false,
                notify: vec![],
                on_change: Default::default(),
                origin: ResourceOrigin {
                    config: PathBuf::new(),
                    config_root: PathBuf::new(),
                    environment: vec![],
                    source: None,
                },
                rendered_empty: false,
                block: None,
                inspection: None,
            },
        }
    }

    /// Compare the file on disk with its content, owner, group, and mode:
    /// `Noop` when they match, `Create` when it is missing, `Update` when it
    /// differs, and `Unknown` when something other than a regular file is there.
    pub(crate) fn inspect(&mut self) -> Result<ResourceAction> {
        inspect_paths(std::slice::from_mut(&mut self.request), &mut [])?;
        Ok(self.request.plan()?.action)
    }

    /// Fail with the reason if the write would be refused, such as a
    /// directory at the path, without changing anything.
    pub(crate) fn check_writable(&mut self) -> Result<()> {
        if self.request.inspection.is_none() {
            self.inspect()?;
        }
        self.request.operation().map(|_| ())
    }

    /// Write the file if [`Self::inspect`] found it different. Returns whether
    /// anything changed.
    pub(crate) fn write(&mut self) -> Result<bool> {
        if self.request.inspection.is_none() {
            self.inspect()?;
        }
        let Some(action) = self.request.operation()? else {
            return Ok(false);
        };
        PrivilegedPlan {
            actions: vec![action],
        }
        .run()?;
        Ok(true)
    }
}

/// How a step treats an owner or group that no `[bootstrap.users]` or
/// `[bootstrap.groups]` entry declares and that the system does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingPrincipals {
    /// The entry cannot be applied: refuse the step.
    Fail,
    /// A dry run skipped a step that runs before this one and may create the
    /// account (system packages or a hook). Warn and plan the change anyway.
    MayBeCreatedEarlier,
}

/// Whether a plan requires every owner and group to exist now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedPrincipals {
    /// `mise bootstrap plan`: the plan is of the system as it is.
    MustExist,
    /// A preview inside `mise bootstrap`, whose files step checks them after
    /// the steps before it.
    CheckedByFilesStep,
}

pub fn validate_principals(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<()> {
    match missing_principals(files, directories, accounts, allow_pending_accounts)?
        .into_iter()
        .next()
    {
        Some(missing) => bail!("{missing}"),
        None => Ok(()),
    }
}

/// Refuse owners and groups that name a `[bootstrap.users]` or
/// `[bootstrap.groups]` entry that is absent or cannot be converged, before
/// any step runs. Whether other names exist is left to the files step.
pub fn validate_account_principals(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<()> {
    missing_principals(files, directories, accounts, allow_pending_accounts).map(|_| ())
}

/// An all-digit owner or group that no account can have is never made usable
/// by an earlier step, so it fails even a dry run.
#[cfg(unix)]
fn validate_numeric_ids(
    kind: &str,
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
) -> Result<()> {
    if let Some(owner) = owner
        && is_numeric_id(owner)
        && numeric_id(owner).is_none()
    {
        bail!(
            "owner '{owner}' of managed {kind} {} is not a usable UID",
            path.display()
        );
    }
    if let Some(group) = group
        && is_numeric_id(group)
        && numeric_id(group).is_none()
    {
        bail!(
            "group '{group}' of managed {kind} {} is not a usable GID",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_numeric_ids(
    _kind: &str,
    _path: &Path,
    _owner: Option<&str>,
    _group: Option<&str>,
) -> Result<()> {
    Ok(())
}

/// The owners and groups that managed entries name but that neither the
/// system nor a pending bootstrap account provides, one message each. A
/// bootstrap account that is absent or cannot be converged is an error.
#[cfg(unix)]
fn missing_principals(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<Vec<String>> {
    let mut missing = vec![];
    for (kind, path, owner, group) in files
        .iter()
        .filter(|request| request.state == ManagedState::Present)
        .map(|request| {
            (
                "file",
                &request.path,
                request.owner.as_deref(),
                request.group.as_deref(),
            )
        })
        .chain(
            directories
                .iter()
                .filter(|request| request.state == ManagedState::Present)
                .map(|request| {
                    (
                        "directory",
                        &request.path,
                        request.owner.as_deref(),
                        request.group.as_deref(),
                    )
                }),
        )
    {
        validate_numeric_ids(kind, path, owner, group)?;
        if let Some(owner) = owner
            && user_must_exist(
                "managed system files require owner",
                owner,
                accounts,
                allow_pending_accounts,
            )?
            && lookup_user(owner)?.is_none()
        {
            missing.push(format!(
                "user '{owner}' does not exist; managed {kind} {} names it as its owner",
                path.display()
            ));
        }
        if let Some(group) = group
            && group_must_exist(
                "managed system files require group",
                group,
                accounts,
                allow_pending_accounts,
            )?
            && lookup_group(group)?.is_none()
        {
            missing.push(format!(
                "group '{group}' does not exist; managed {kind} {} names it as its group",
                path.display()
            ));
        }
    }
    Ok(missing)
}

fn check_principals(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
    missing: MissingPrincipals,
) -> Result<()> {
    match missing {
        MissingPrincipals::Fail => {
            validate_principals(files, directories, accounts, allow_pending_accounts)
        }
        MissingPrincipals::MayBeCreatedEarlier => {
            for message in missing_principals(files, directories, accounts, allow_pending_accounts)?
            {
                warn!(
                    "{message}; this dry run did not run the system packages or hooks before this step, which a real run needs to create it"
                );
            }
            Ok(())
        }
    }
}

/// Check that the account `name` exists, or, with `allow_pending_accounts`,
/// that `[bootstrap.users]` declares it and this run can create it. `needs`
/// begins the error, such as "LaunchDaemon 'x' runs as user". The name must
/// be an account name: an all-digit value is refused.
#[cfg(unix)]
pub(crate) fn validate_user(
    needs: &str,
    name: &str,
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<()> {
    // launchd reads UserName and GroupName as names, so unlike a file owner
    // an all-digit value is not taken as a numeric ID.
    if is_numeric_id(name) {
        bail!("{needs} '{name}', but that is a numeric ID and an account name is needed");
    }
    if user_must_exist(needs, name, accounts, allow_pending_accounts)? {
        resolve_user(name)
            .map(|_| ())
            .wrap_err_with(|| format!("{needs} '{name}'"))?;
    }
    Ok(())
}

/// Whether the user `name` has to exist already: false when, with
/// `allow_pending_accounts`, `[bootstrap.users]` declares it and this run can
/// create it. A bootstrap user that is absent or cannot be converged is an
/// error that begins with `needs`.
#[cfg(unix)]
fn user_must_exist(
    needs: &str,
    name: &str,
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<bool> {
    match accounts.and_then(|accounts| accounts.users.iter().find(|request| request.name == name)) {
        Some(request) if request.state == super::accounts::AccountState::Absent => {
            bail!("{needs} '{name}', but that bootstrap user is absent")
        }
        Some(request)
            if allow_pending_accounts && request.plan().action == ResourceAction::Unknown =>
        {
            bail!("{needs} '{name}', but that bootstrap user cannot be safely converged")
        }
        Some(_) if allow_pending_accounts => Ok(false),
        Some(_) | None => Ok(true),
    }
}

/// [`validate_user`] for a group in `[bootstrap.groups]`.
#[cfg(unix)]
pub(crate) fn validate_group(
    needs: &str,
    name: &str,
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<()> {
    // launchd reads UserName and GroupName as names, so unlike a file owner
    // an all-digit value is not taken as a numeric ID.
    if is_numeric_id(name) {
        bail!("{needs} '{name}', but that is a numeric ID and an account name is needed");
    }
    if group_must_exist(needs, name, accounts, allow_pending_accounts)? {
        resolve_group(name)
            .map(|_| ())
            .wrap_err_with(|| format!("{needs} '{name}'"))?;
    }
    Ok(())
}

/// Whether the group `name` has to exist already: false when, with
/// `allow_pending_accounts`, `[bootstrap.groups]` declares it and this run can
/// create it. A bootstrap group that is absent or cannot be converged is an
/// error that begins with `needs`.
#[cfg(unix)]
fn group_must_exist(
    needs: &str,
    name: &str,
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<bool> {
    match accounts.and_then(|accounts| accounts.groups.iter().find(|request| request.name == name))
    {
        Some(request) if request.state == super::accounts::AccountState::Absent => {
            bail!("{needs} '{name}', but that bootstrap group is absent")
        }
        Some(request)
            if allow_pending_accounts && request.plan().action == ResourceAction::Unknown =>
        {
            bail!("{needs} '{name}', but that bootstrap group cannot be safely converged")
        }
        Some(_) if allow_pending_accounts => Ok(false),
        Some(_) | None => Ok(true),
    }
}

/// The owners and `acl` accounts that managed entries name but that neither Windows knows nor a
/// pending bootstrap account provides, one message each. A bootstrap account that is absent or
/// cannot be converged is an error.
#[cfg(windows)]
fn missing_principals(
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<Vec<String>> {
    let files = files
        .iter()
        .filter(|request| request.state == ManagedState::Present)
        .map(|request| ("file", &request.path, &request.owner, &request.acl));
    let directories = directories
        .iter()
        .filter(|request| request.state == ManagedState::Present)
        .map(|request| ("directory", &request.path, &request.owner, &request.acl));
    let mut missing = vec![];
    for (kind, path, owner, acl) in files.chain(directories) {
        let named = owner
            .iter()
            .map(|owner| (owner, "as its owner"))
            .chain(acl.iter().flat_map(Acl::keys).map(|name| (name, "in acl")));
        for (name, role) in named {
            if account_must_exist(path, name, accounts, allow_pending_accounts)?
                && crate::windows_security::Sid::lookup(name)?.is_none()
            {
                missing.push(format!(
                    "account '{name}' does not exist; managed {kind} {} names it {role}",
                    path.display()
                ));
            }
        }
    }
    Ok(missing)
}

/// Whether the account `name`, which the entry for `path` names, has to exist already: false when
/// this run can create it.
#[cfg(windows)]
fn account_must_exist(
    path: &Path,
    name: &str,
    accounts: Option<&super::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<bool> {
    let Some(accounts) = accounts else {
        return Ok(true);
    };
    let users = accounts.users.iter();
    let groups = accounts.groups.iter();
    let Some((_, state, plan)) = users
        .map(|user| (&user.name, user.state, user.plan()))
        .chain(groups.map(|group| (&group.name, group.state, group.plan())))
        .find(|(declared, ..)| declared.eq_ignore_ascii_case(name))
    else {
        return Ok(true);
    };
    let problem = if state == super::accounts::AccountState::Absent {
        "is absent"
    } else if allow_pending_accounts && plan.action == ResourceAction::Unknown {
        "cannot be safely converged"
    } else {
        return Ok(!allow_pending_accounts);
    };
    bail!(
        "{} names the account '{name}', but that bootstrap account {problem}",
        path.display()
    )
}

impl PrivilegedAction {
    fn requires_preemptive_elevation(&self) -> Result<bool> {
        match self {
            // An ownership change the current user cannot make goes to root
            // before anything is created or replaced, rather than failing
            // partway through when its metadata is set.
            Self::WriteFile {
                path,
                owner,
                group,
                mode,
                replace,
                ..
            } => Ok(declared_ownership_needs_privilege(
                path,
                owner.as_deref(),
                group.as_deref(),
                Some(*mode),
                false,
            )? || (*replace && replacement_is_not(path, ManagedPathKind::File)?)),
            // A block edit keeps the file's group when it declares none, which
            // only root can give the replacement if the user lacks it.
            Self::EditBlock {
                path,
                owner,
                group,
                mode,
                ..
            } => Ok(declared_ownership_needs_privilege(
                path,
                owner.as_deref(),
                group.as_deref(),
                *mode,
                false,
            )? || (group.is_none() && keeps_a_group_the_user_lacks(path)?)),
            Self::SetFileMetadata {
                path,
                owner,
                group,
                mode,
                ..
            } => declared_ownership_needs_privilege(
                path,
                owner.as_deref(),
                group.as_deref(),
                *mode,
                false,
            ),
            Self::CreateDirectory {
                path,
                owner,
                group,
                mode,
                replace,
                ..
            } => Ok(declared_ownership_needs_privilege(
                path,
                owner.as_deref(),
                group.as_deref(),
                Some(*mode),
                true,
            )? || (*replace && replacement_is_not(path, ManagedPathKind::Directory)?)),
            // Recursive removal can delete writable descendants before an
            // inaccessible one fails. Run it once with the required access.
            Self::RemoveDirectory {
                recursive: true, ..
            } => Ok(true),
            Self::RemoveFile { .. } | Self::RemoveDirectory { .. } => Ok(false),
            // Core Foundation and pmset do not fail with a permission error that
            // could be retried: they need root from the start.
            Self::WriteSystemPreferences { .. }
            | Self::SetPower { .. }
            | Self::SetSpotlightIndexing { .. }
            | Self::SetHostname { .. }
            | Self::SetTimezone { .. } => Ok(!is_root()),
        }
    }

    /// [`Self::requires_preemptive_elevation`] before the batch runs, where
    /// `created` are the directories earlier actions create as the user: a
    /// path inside one depends only on the identity it declares.
    #[cfg(unix)]
    fn requires_preemptive_elevation_after(
        &self,
        directories: &[PlannedDirectory<PathBuf>],
    ) -> Result<bool> {
        // The path, the access apply needs on its parent, and whether it is
        // a directory.
        let target = match self {
            Self::WriteFile { path, .. } | Self::EditBlock { path, .. } => {
                Some((path, parent_access(false, true, true), false))
            }
            Self::SetFileMetadata { path, .. } => {
                Some((path, parent_access(false, false, false), false))
            }
            Self::RemoveFile { path } => Some((path, parent_access(false, false, true), false)),
            Self::RemoveDirectory { path, .. } => {
                Some((path, parent_access(true, false, true), true))
            }
            Self::CreateDirectory { path, .. } => Some((
                path,
                parent_access(true, false, fs::symlink_metadata(path).is_err()),
                true,
            )),
            _ => None,
        };
        let parent = target.and_then(|(path, access, directory)| {
            planned_parent(path, directories).map(|parent| (parent, access, directory))
        });
        // A mode that keeps its owner out leaves the change to root.
        if let Some((parent, access, directory)) = parent
            && !parent.allows(access, directory)
        {
            return Ok(true);
        }
        let in_new_directory = parent.is_some_and(|(parent, ..)| parent.created);
        let declared = match self {
            Self::WriteFile {
                path,
                owner,
                group,
                mode,
                ..
            } => Some((path, owner, group, Some(*mode), false)),
            Self::EditBlock {
                path,
                owner,
                group,
                mode,
                ..
            }
            | Self::SetFileMetadata {
                path,
                owner,
                group,
                mode,
                ..
            } => Some((path, owner, group, *mode, false)),
            Self::CreateDirectory {
                path,
                owner,
                group,
                mode,
                ..
            } => Some((path, owner, group, Some(*mode), true)),
            _ => None,
        };
        if let Some((_, owner, group, mode, directory)) = declared
            && in_new_directory
        {
            return declared_identity_needs_privilege(
                owner.as_deref(),
                group.as_deref(),
                mode,
                directory,
            );
        }
        self.requires_preemptive_elevation()
    }

    fn description(&self) -> String {
        match self {
            Self::WriteFile { path, .. } => format!("write file {}", path.display()),
            Self::EditBlock { path, block, .. } => {
                format!("write block {} in file {}", block.id, path.display())
            }
            Self::RemoveFile { path } => format!("remove file {}", path.display()),
            Self::SetFileMetadata { path, .. } => {
                format!("set permissions on file {}", path.display())
            }
            Self::CreateDirectory { path, .. } => format!("create directory {}", path.display()),
            Self::RemoveDirectory { path, recursive } => format!(
                "remove directory {}{}",
                path.display(),
                if *recursive { " recursively" } else { "" }
            ),
            Self::WriteSystemPreferences { domain, values } => format!(
                "write system preferences {} in {domain}",
                values
                    .iter()
                    .map(|value| value.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::SetPower { settings } => format!(
                "set power settings {}",
                settings
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            Self::SetSpotlightIndexing { enabled } => format!(
                "turn Spotlight indexing {}",
                crate::spotlight::on_off(*enabled)
            ),
            Self::SetHostname { hostname } => format!("set the hostname to {hostname}"),
            Self::SetTimezone { timezone } => format!("set the timezone to {timezone}"),
        }
    }
}

#[cfg(unix)]
fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

#[cfg(windows)]
fn is_root() -> bool {
    crate::windows_security::is_elevated()
}

/// Whether giving `path` its declared owner, group, and mode takes root.
///
/// With neither an owner nor a group declared, apply tries the change as the
/// current user and elevates only when that is refused, so this is false. A
/// declared owner or group is applied as the current user only when nothing
/// about it needs root: the owner is that user, the group is one of the
/// user's, the mode sets no bit only root may set (see
/// [`mode_needs_privilege`]), and both the path, if it exists, and the nearest
/// directory above it that exists already belong to the user. Anything else,
/// such as a root-owned path or another user's file, goes to sudo.
#[cfg(unix)]
fn declared_ownership_needs_privilege(
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
    directory: bool,
) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    if owner.is_none() && group.is_none() {
        return Ok(false);
    }
    if declared_identity_needs_privilege(owner, group, mode, directory)? {
        return Ok(true);
    }
    let uid = nix::unistd::geteuid();
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.uid() != uid.as_raw() => return Ok(true),
        Ok(_) => {}
        Err(error) if is_absent(&error) => {}
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(true),
        Err(error) => return Err(error.into()),
    }
    Ok(nearest_existing_ancestor_owner(path)? != Some(uid.as_raw()))
}

/// The part of [`declared_ownership_needs_privilege`] that does not depend on
/// what is on disk: whether the current user can give a path the declared
/// owner, group and mode at all. It decides alone for a path inside a
/// directory that apply creates as the user earlier in the same batch, which
/// will be the user's.
#[cfg(unix)]
fn declared_identity_needs_privilege(
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
    directory: bool,
) -> Result<bool> {
    if owner.is_none() && group.is_none() {
        return Ok(false);
    }
    let uid = nix::unistd::geteuid();
    if uid.is_root() {
        return Ok(true);
    }
    // A lookup this user is denied may succeed as root, so a failed one
    // leaves the change to root as well.
    if let Some(owner) = owner
        && !matches!(lookup_user(owner), Ok(Some(owner)) if owner == uid.as_raw())
    {
        return Ok(true);
    }
    if let Some(group) = group {
        let held = match lookup_group(group) {
            Ok(Some(gid)) => {
                mise_util::unix_accounts::process_has_group(nix::unistd::Gid::from_raw(gid))?
            }
            _ => false,
        };
        if !held {
            return Ok(true);
        }
    }
    Ok(mode.is_some_and(|mode| mode_needs_privilege(mode, directory, group.is_some())))
}

#[cfg(windows)]
fn declared_ownership_needs_privilege(
    _path: &Path,
    owner: Option<&str>,
    _group: Option<&str>,
    _mode: Option<u32>,
    _directory: bool,
) -> Result<bool> {
    windows::owner_needs_elevation(owner)
}

#[cfg(unix)]
/// Whether `path`'s parent lists it, which a parent the user may read but
/// not search still answers; `None` when the user cannot tell. A lookup may
/// ignore case (as on macOS by default), so any listed name that differs
/// only in case counts, and a name outside ASCII, which a lookup may also
/// match in another Unicode normalization, cannot be told apart.
fn listed_in_parent(path: &Path) -> Option<bool> {
    let name = path.file_name()?.to_str()?;
    if !name.is_ascii() {
        return None;
    }
    let name = name.to_lowercase();
    let entries = fs::read_dir(path.parent()?).ok()?;
    Some(entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|listed| listed.to_lowercase() == name)
    }))
}

/// The entry at `path` as the user sees it now, `None` when it is missing.
#[cfg(unix)]
fn own_directory_entry(path: &Path) -> Result<Option<EntryMetadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(EntryMetadata::from_metadata(&metadata))),
        Err(error) if is_absent(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether a block edit that declares no group, which keeps the file's
/// current group, would give the replacement a group the user does not have.
#[cfg(unix)]
fn keeps_a_group_the_user_lacks(path: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    if is_root() {
        return Ok(false);
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(!mise_util::unix_accounts::process_has_group(
            nix::unistd::Gid::from_raw(metadata.gid()),
        )?),
        Err(error) if is_absent(&error) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(true),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
fn keeps_a_group_the_user_lacks(_path: &Path) -> Result<bool> {
    Ok(false)
}

/// Whether only root may give a path this mode, even one the current user
/// owns. macOS and the BSDs refuse the sticky bit on anything but a
/// directory; Linux lets the owner set it on a file. The setgid bit needs the path's group to be one of the user's,
/// which holds only for a group the entry declares and the user has; a path
/// otherwise gets the user's group or, on macOS, its parent directory's.
#[cfg(unix)]
fn mode_needs_privilege(mode: u32, directory: bool, declares_group: bool) -> bool {
    let sticky_needs_root = !directory && !cfg!(target_os = "linux");
    (sticky_needs_root && mode & 0o1000 != 0) || (!declares_group && mode & 0o2000 != 0)
}

/// The owner of the nearest directory above `path` that exists, which is
/// where apply creates whatever is missing. `None` when none can be read.
#[cfg(unix)]
fn nearest_existing_ancestor_owner(path: &Path) -> Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;

    for ancestor in path.ancestors().skip(1) {
        match fs::metadata(ancestor) {
            Ok(metadata) => return Ok(Some(metadata.uid())),
            Err(error) if is_absent(&error) => {}
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

fn replacement_is_not(path: &Path, expected: ManagedPathKind) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(ManagedPathKind::from_metadata(&metadata) != expected),
        Err(error) if is_absent(&error) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Write `content` to `path` as a root-owned file, creating `directories`
/// (root-owned, mode 0755) first. Runs the writes directly as root, and
/// otherwise through the `__apply-system-plan` helper, which elevates.
///
/// For a file mise keeps for itself rather than a change the user asked for:
/// the helper never prompts, and neither its command line nor a refusal
/// reaches the terminal. A refusal is in the error.
#[cfg(unix)]
pub fn write_root_owned_file_quietly(
    directories: &[PathBuf],
    path: &Path,
    content: &str,
) -> Result<()> {
    let mut actions = directories
        .iter()
        .map(|directory| PrivilegedAction::CreateDirectory {
            path: directory.clone(),
            owner: Some("root".to_string()),
            group: None,
            mode: 0o755,
            acl: None,
            replace: false,
        })
        .collect::<Vec<_>>();
    actions.push(PrivilegedAction::WriteFile {
        path: path.to_path_buf(),
        content: content.to_string(),
        owner: Some("root".to_string()),
        group: None,
        mode: 0o644,
        acl: None,
        replace: true,
    });
    if runs_as_root() {
        for action in actions {
            action.apply()?;
        }
        return Ok(());
    }
    let input = serde_json::to_vec(&PrivilegedPlan { actions })?;
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    crate::sudo::run_with_input_quietly(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__apply-system-plan".to_string(),
        ],
        &input,
    )
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    let plan: PrivilegedPlan = serde_json::from_reader(std::io::stdin().lock())?;
    for action in plan.actions {
        action.apply()?;
    }
    Ok(())
}

pub fn inspect_privileged_files_from_stdin() -> Result<()> {
    let plan: PrivilegedInspectionPlan = serde_json::from_reader(std::io::stdin().lock())?;
    let inspections = plan
        .paths
        .into_iter()
        .map(inspect_path)
        .collect::<Result<Vec<_>>>()?;
    serde_json::to_writer(std::io::stdout().lock(), &inspections)?;
    Ok(())
}

#[cfg(unix)]
impl PrivilegedAction {
    fn apply(&self) -> Result<()> {
        match self {
            Self::WriteFile {
                path,
                content,
                owner,
                group,
                mode,
                replace,
                ..
            } => write_file(
                &validate_privileged_target(path)?,
                content.as_bytes(),
                owner.as_deref(),
                group.as_deref(),
                *mode,
                *replace,
            ),
            Self::EditBlock {
                path,
                block,
                body,
                owner,
                group,
                mode,
                ..
            } => edit_block(
                &validate_privileged_target(path)?,
                block,
                body,
                owner.as_deref(),
                group.as_deref(),
                *mode,
            ),
            Self::RemoveFile { path } => remove_file(&validate_privileged_target(path)?),
            Self::SetFileMetadata {
                path,
                owner,
                group,
                mode,
                ..
            } => set_file_metadata(
                &validate_privileged_target(path)?,
                owner.as_deref(),
                group.as_deref(),
                *mode,
            ),
            Self::CreateDirectory {
                path,
                owner,
                group,
                mode,
                replace,
                ..
            } => create_directory(
                &validate_privileged_target(path)?,
                owner.as_deref(),
                group.as_deref(),
                *mode,
                *replace,
            ),
            Self::RemoveDirectory { path, recursive } => {
                remove_directory(&validate_privileged_target(path)?, *recursive)
            }
            Self::WriteSystemPreferences { domain, values } => {
                crate::defaults::write_system_preferences(domain, values)
            }
            Self::SetPower { settings } => crate::power::set(settings),
            Self::SetSpotlightIndexing { enabled } => crate::spotlight::set(*enabled),
            Self::SetHostname { hostname } => crate::host_settings::set_hostname(hostname),
            Self::SetTimezone { timezone } => crate::host_settings::set_timezone(timezone),
        }
    }
}

fn plan_file(request: &ManagedFileRequest) -> Result<ResourcePlan> {
    let desired = match request.state {
        ManagedState::Present if request.is_metadata_only() => format!(
            "{} (content unmanaged)",
            desired_metadata(
                "file",
                request.mode,
                request.owner.as_deref(),
                request.group.as_deref(),
                request.acl.as_ref(),
            )
        ),
        ManagedState::Present => desired_metadata(
            "file",
            request.mode,
            request.owner.as_deref(),
            request.group.as_deref(),
            request.acl.as_ref(),
        ),
        ManagedState::Absent if request.rendered_empty => {
            "absent (template rendered empty)".to_string()
        }
        ManagedState::Absent => "absent".to_string(),
    };
    let id = ResourceId::new("file", request.path.to_string_lossy());
    let inspection = request
        .inspection
        .as_ref()
        .ok_or_else(|| err!("managed file was not inspected: {}", request.path.display()))?;
    match (request.state, inspection) {
        (_, PathInspection::NeedsElevation) => Ok(ResourcePlan::new(
            id,
            NEEDS_SUDO,
            desired,
            ResourceAction::Unknown,
        )),
        (ManagedState::Absent, PathInspection::Missing) => Ok(ResourcePlan::new(
            id,
            "absent",
            desired,
            ResourceAction::Noop,
        )),
        (ManagedState::Absent, PathInspection::Present { kind, current, .. }) => {
            Ok(ResourcePlan::new(
                id,
                current,
                desired,
                if *kind == ManagedPathKind::Directory {
                    ResourceAction::Unknown
                } else {
                    ResourceAction::Remove
                },
            ))
        }
        // Without content there is nothing to create the file from. Apply
        // warns and skips it; see `apply_with_accounts`.
        (ManagedState::Present, PathInspection::Missing) if request.is_metadata_only() => Ok(
            ResourcePlan::new(id, "absent", desired, ResourceAction::Noop),
        ),
        (ManagedState::Present, PathInspection::Missing) => Ok(ResourcePlan::new(
            id,
            "absent",
            desired,
            ResourceAction::Create,
        )),
        (_, PathInspection::UntrustedParent { symlink }) => Ok(ResourcePlan::new(
            id,
            format!("unknown ({})", untrusted_parent_reason(symlink)),
            desired,
            ResourceAction::Unknown,
        )),
        (ManagedState::Present, PathInspection::Present { current, .. })
            if request.refusal().is_some() =>
        {
            Ok(ResourcePlan::new(
                id,
                format!("{current} ({})", request.refusal().unwrap_or_default()),
                desired,
                ResourceAction::Unknown,
            ))
        }
        (
            ManagedState::Present,
            PathInspection::Present {
                kind,
                current,
                metadata_matches,
                content_matches,
                ..
            },
        ) => Ok(ResourcePlan::new(
            id,
            current,
            desired,
            if *kind != ManagedPathKind::File && !request.replace {
                ResourceAction::Unknown
            } else if *kind == ManagedPathKind::File
                && (request.content.is_none() || content_matches == &Some(true))
                && *metadata_matches
            {
                ResourceAction::Noop
            } else {
                ResourceAction::Update
            },
        )),
    }
}

fn inspect_paths(
    files: &mut [ManagedFileRequest],
    directories: &mut [ManagedDirectoryRequest],
) -> Result<()> {
    inspect_kept_paths(files, directories)?;
    // The helper may have found more directories that replace something.
    let replaced: Vec<PathBuf> = directories
        .iter()
        .filter(|directory| directory.replaces_other_type())
        .map(|directory| directory.path.clone())
        .collect();
    for file in files.iter_mut() {
        if is_below_any(&file.path, &replaced) {
            file.inspection = Some(PathInspection::Missing);
        }
    }
    for directory in directories.iter_mut() {
        if is_below_any(&directory.path, &replaced) {
            directory.inspection = Some(PathInspection::Missing);
        }
    }
    Ok(())
}

fn is_below_any(path: &Path, directories: &[PathBuf]) -> bool {
    path.ancestors()
        .skip(1)
        .any(|parent| directories.iter().any(|directory| directory == parent))
}

/// Inspect what is on disk, except below a link or file that a declared
/// directory replaces. What is found there goes away with it, so the new
/// directory needs each entry again, even one that matched: it is missing.
fn inspect_kept_paths(
    files: &mut [ManagedFileRequest],
    directories: &mut [ManagedDirectoryRequest],
) -> Result<()> {
    enum Target {
        File(usize),
        Directory(usize),
    }

    let mut privileged = vec![];
    let mut targets = vec![];
    let mut replaced = vec![];
    let mut order: Vec<usize> = (0..directories.len()).collect();
    order.sort_by_key(|index| directories[*index].path.components().count());
    for index in order {
        let directory = &mut directories[index];
        if is_below_any(&directory.path, &replaced) {
            directory.inspection = Some(PathInspection::Missing);
            continue;
        }
        let request = directory.inspection_request();
        match inspect_path(request.clone()) {
            Ok(inspection) => directory.inspection = Some(inspection),
            Err(error) if is_permission_denied(&error) => {
                privileged.push(request);
                targets.push(Target::Directory(index));
                // What is there may show even if it cannot be opened.
                if directory.state == ManagedState::Present
                    && directory.replace
                    && fs::symlink_metadata(&directory.path)
                        .is_ok_and(|metadata| !metadata.is_dir())
                {
                    replaced.push(directory.path.clone());
                }
                continue;
            }
            Err(error) => return Err(error),
        }
        if directory.replaces_other_type() {
            replaced.push(directory.path.clone());
        }
    }
    for (index, file) in files.iter_mut().enumerate() {
        if is_below_any(&file.path, &replaced) {
            file.inspection = Some(PathInspection::Missing);
            continue;
        }
        let request = file.inspection_request();
        match inspect_path(request.clone()) {
            Ok(inspection) => file.inspection = Some(inspection),
            Err(error) if is_permission_denied(&error) => {
                privileged.push(request);
                targets.push(Target::File(index));
            }
            Err(error) => return Err(error),
        }
    }
    if privileged.is_empty() {
        return Ok(());
    }
    // Windows has no helper to read them with.
    if cfg!(windows) || crate::sudo::inspection_needs_prompt() {
        for target in targets {
            match target {
                Target::File(index) => {
                    files[index].inspection = Some(PathInspection::NeedsElevation)
                }
                Target::Directory(index) => {
                    directories[index].inspection = Some(PathInspection::NeedsElevation)
                }
            }
        }
        return Ok(());
    }
    let input = serde_json::to_vec(&PrivilegedInspectionPlan { paths: privileged })?;
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    let output = match crate::sudo::run_with_input_output(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__inspect-system-files".to_string(),
        ],
        &input,
    ) {
        Ok(output) => output,
        // `sudo -n` refused the helper even though `sudo -n true` worked
        Err(error) if error.is::<crate::sudo::PasswordRequired>() => {
            for target in targets {
                match target {
                    Target::File(index) => {
                        files[index].inspection = Some(PathInspection::NeedsElevation)
                    }
                    Target::Directory(index) => {
                        directories[index].inspection = Some(PathInspection::NeedsElevation)
                    }
                }
            }
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let inspections: Vec<PathInspection> = serde_json::from_slice(&output)?;
    if inspections.len() != targets.len() {
        bail!("privileged path inspection returned an unexpected result count");
    }
    for (target, inspection) in targets.into_iter().zip(inspections) {
        match target {
            Target::File(index) => files[index].inspection = Some(inspection),
            Target::Directory(index) => directories[index].inspection = Some(inspection),
        }
    }
    Ok(())
}

fn plan_directory(request: &ManagedDirectoryRequest) -> Result<ResourcePlan> {
    let desired = match request.state {
        ManagedState::Present => desired_metadata(
            "directory",
            Some(request.mode),
            request.owner.as_deref(),
            request.group.as_deref(),
            request.acl.as_ref(),
        ),
        ManagedState::Absent => "absent".to_string(),
    };
    let id = ResourceId::new("directory", request.path.to_string_lossy());
    let inspection = request.inspection.as_ref().ok_or_else(|| {
        err!(
            "managed directory was not inspected: {}",
            request.path.display()
        )
    })?;
    match (request.state, inspection) {
        (_, PathInspection::NeedsElevation) => Ok(ResourcePlan::new(
            id,
            NEEDS_SUDO,
            desired,
            ResourceAction::Unknown,
        )),
        (_, PathInspection::UntrustedParent { symlink }) => Ok(ResourcePlan::new(
            id,
            format!("unknown ({})", untrusted_parent_reason(symlink)),
            desired,
            ResourceAction::Unknown,
        )),
        (ManagedState::Absent, PathInspection::Missing) => Ok(ResourcePlan::new(
            id,
            "absent",
            desired,
            ResourceAction::Noop,
        )),
        (ManagedState::Absent, PathInspection::Present { kind, current, .. }) => {
            Ok(ResourcePlan::new(
                id,
                current,
                desired,
                if *kind == ManagedPathKind::Directory {
                    ResourceAction::Remove
                } else {
                    ResourceAction::Unknown
                },
            ))
        }
        (ManagedState::Present, PathInspection::Missing) => Ok(ResourcePlan::new(
            id,
            "absent",
            desired,
            ResourceAction::Create,
        )),
        (
            ManagedState::Present,
            PathInspection::Present {
                kind,
                current,
                metadata_matches,
                ..
            },
        ) => Ok(ResourcePlan::new(
            id,
            current,
            desired,
            if *kind != ManagedPathKind::Directory && !request.replace {
                ResourceAction::Unknown
            } else if *kind == ManagedPathKind::Directory && *metadata_matches {
                ResourceAction::Noop
            } else {
                ResourceAction::Update
            },
        )),
    }
}

/// Fail for a target that was not inspected because this user may not read it.
fn refuse_uninspected(inspection: Option<&PathInspection>, path: &Path) -> Result<()> {
    if !matches!(inspection, Some(PathInspection::NeedsElevation)) {
        return Ok(());
    }
    #[cfg(windows)]
    let reason = crate::windows_security::ELEVATION_HINT;
    #[cfg(not(windows))]
    let reason = "it needs root";
    bail!("cannot read {}: {reason}", path.display())
}

#[cfg(windows)]
use windows::inspect_path;

#[cfg(unix)]
fn inspect_path(request: PrivilegedPathInspection) -> Result<PathInspection> {
    let path = validate_privileged_target(&request.path)?;
    if request.check_parent_symlinks && runs_as_root() {
        return inspect_path_strictly(&request, &path);
    }
    let (entry, content_matches) = match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            let entry = EntryMetadata::from_metadata(&metadata);
            let content_matches = match (&request.expected_content, entry.kind) {
                (Some(expected), ManagedPathKind::File) => match fs::read(&path) {
                    Ok(content) => Some(content_matches_declared(&request, expected, &content)?),
                    // Root would compare it only by refusing the symlink, so
                    // leave the content unknown and let the user rewrite it.
                    Err(error)
                        if error.kind() == std::io::ErrorKind::PermissionDenied
                            && unreadable_file_is_rewritten_by_user(&request, &path, &entry)? =>
                    {
                        None
                    }
                    Err(error) => return Err(error.into()),
                },
                _ => None,
            };
            (Some(entry), content_matches)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => return Err(error.into()),
    };
    let inspection = describe_inspection(&request, entry.as_ref(), content_matches)?;
    // Apply resolves the parent strictly for a change it makes as root, so
    // report the symlink it would refuse instead of what lies past it.
    if request.check_parent_symlinks
        && change_runs_elevated(&request, &path, entry.as_ref(), &inspection)?
        && let Some(symlink) = untrusted_parent_symlink(&path)?
    {
        return Ok(PathInspection::UntrustedParent { symlink });
    }
    Ok(inspection)
}

/// Inspect a file as root without following untrusted parent symlinks: the
/// parent is opened component by component, and the entry is examined
/// relative to that descriptor, never by path.
#[cfg(unix)]
fn inspect_path_strictly(
    request: &PrivilegedPathInspection,
    path: &Path,
) -> Result<PathInspection> {
    use nix::fcntl::{AtFlags, OFlag, openat};
    use nix::sys::stat::{Mode, fstatat};
    use std::io::Read;

    let (parent, name) = match open_parent_strictly(path) {
        Ok(parent) => parent,
        Err(error) => {
            return match untrusted_parent_symlink_from(error)? {
                Some(symlink) => Ok(PathInspection::UntrustedParent { symlink }),
                None => Ok(PathInspection::Missing),
            };
        }
    };
    let entry = match fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => EntryMetadata::from_stat(&stat),
        Err(nix::errno::Errno::ENOENT) => return Ok(PathInspection::Missing),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    };
    let content_matches = match (&request.expected_content, entry.kind) {
        (Some(expected), ManagedPathKind::File) => {
            // O_NONBLOCK keeps a FIFO swapped in since the fstatat from
            // blocking the open; it is refused below.
            let file = openat(
                &parent,
                name,
                OFlag::O_RDONLY
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_NONBLOCK
                    | OFlag::O_NOCTTY
                    | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .wrap_err_with(|| {
                format!(
                    "failed to open file {} without following symlinks",
                    path.display()
                )
            })?;
            ensure_regular_file(&file, path)?;
            let mut content = vec![];
            fs::File::from(file).read_to_end(&mut content)?;
            Some(content_matches_declared(request, expected, &content)?)
        }
        _ => None,
    };
    describe_inspection(request, Some(&entry), content_matches)
}

#[cfg(unix)]
fn describe_inspection(
    request: &PrivilegedPathInspection,
    entry: Option<&EntryMetadata>,
    content_matches: Option<bool>,
) -> Result<PathInspection> {
    let Some(entry) = entry else {
        return Ok(PathInspection::Missing);
    };
    let metadata_matches = !request.check_metadata
        || metadata_matches(
            entry,
            request.mode,
            request.owner.as_deref(),
            request.group.as_deref(),
        )?;
    Ok(PathInspection::Present {
        kind: entry.kind,
        current: entry.describe(),
        metadata_matches,
        content_matches,
    })
}

/// Whether apply will make this file change as root, where the parent is
/// resolved strictly. A declared owner or group the current user cannot give
/// the file needs root; see [`declared_ownership_needs_privilege`]. Any other
/// change goes to the privileged
/// helper only when the current user is refused, which this predicts: only
/// a file's owner can change its mode, and writing or removing a file needs
/// a parent directory the user can modify. Directories are predicted by
/// [`directory_change_runs_elevated`].
#[cfg(unix)]
fn change_runs_elevated(
    request: &PrivilegedPathInspection,
    path: &Path,
    entry: Option<&EntryMetadata>,
    inspection: &PathInspection,
) -> Result<bool> {
    let uid = nix::unistd::geteuid();
    if uid.is_root() {
        return Ok(true);
    }
    let uid = uid.as_raw();
    if request.directory {
        return directory_change_runs_elevated(request, path, entry, inspection, uid);
    }
    let ownership_needs_root = declared_ownership_needs_privilege(
        path,
        request.owner.as_deref(),
        request.group.as_deref(),
        request.mode,
        false,
    )? || (request.block.is_some()
        && request.group.is_none()
        && keeps_a_group_the_user_lacks(path)?);
    let PathInspection::Present {
        kind,
        metadata_matches,
        content_matches,
        ..
    } = inspection
    else {
        // Only a write creates a missing file.
        return Ok(request.check_metadata
            && request.expected_content.is_some()
            && (ownership_needs_root || !user_can_write_entry(path, entry, uid)?));
    };
    Ok(match (request.check_metadata, &request.expected_content) {
        // A permissions-only change.
        (true, None) => {
            *kind == ManagedPathKind::File
                && !metadata_matches
                && (ownership_needs_root || entry.is_none_or(|entry| entry.uid != uid))
        }
        // A write, which replaces the file even when only metadata differs.
        (true, Some(_)) if *kind != ManagedPathKind::File => true,
        (true, Some(_)) => {
            (!metadata_matches || *content_matches != Some(true))
                && (ownership_needs_root || !user_can_write_entry(path, entry, uid)?)
        }
        // A removal; directories are left to [bootstrap.directories].
        (false, _) => {
            *kind != ManagedPathKind::Directory && !user_can_modify_entry(path, entry, uid)?
        }
    })
}

/// The [`change_runs_elevated`] prediction for a `[bootstrap.directories]`
/// entry. Creating a directory or changing its metadata walks its path with
/// [`open_or_create_directory_tree`], which resolves it strictly as any user,
/// so those changes count too. A recursive removal always runs as root; see
/// `requires_preemptive_elevation`.
#[cfg(unix)]
fn directory_change_runs_elevated(
    request: &PrivilegedPathInspection,
    path: &Path,
    entry: Option<&EntryMetadata>,
    inspection: &PathInspection,
    uid: u32,
) -> Result<bool> {
    let PathInspection::Present {
        kind,
        metadata_matches,
        ..
    } = inspection
    else {
        // Only a present directory is created.
        return Ok(request.check_metadata);
    };
    Ok(match (request.check_metadata, *kind) {
        (true, ManagedPathKind::Directory) => !metadata_matches,
        // Another entry type is replaced, or refused without replace.
        (true, _) => true,
        (false, ManagedPathKind::Directory) => {
            request.recursive || !user_can_modify_entry(path, entry, uid)?
        }
        // Other entry types are refused, not removed.
        (false, _) => false,
    })
}

/// Whether apply makes this change through sudo, for plans and dry runs to
/// say so. It predicts [`PrivilegedPlan::run`]: a change runs as the current
/// user unless it needs root from the start
/// (`requires_preemptive_elevation`) or the user would be refused. False when
/// mise already runs as root, and for a change apply refuses or skips.
#[cfg(unix)]
fn change_needs_sudo(
    request: &PrivilegedPathInspection,
    inspection: &PathInspection,
) -> Result<bool> {
    let uid = nix::unistd::geteuid();
    if uid.is_root() {
        return Ok(false);
    }
    match inspection {
        PathInspection::NeedsElevation => return Ok(true),
        PathInspection::UntrustedParent { .. } => return Ok(false),
        PathInspection::Missing | PathInspection::Present { .. } => {}
    }
    let path = &request.path;
    let entry = match fs::symlink_metadata(path) {
        Ok(metadata) => Some(EntryMetadata::from_metadata(&metadata)),
        Err(error) if is_absent(&error) => None,
        // Only root could inspect it, so only root can change it.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    if request.directory {
        directory_change_needs_sudo(request, path, entry.as_ref(), inspection, uid.as_raw())
    } else {
        change_runs_elevated(request, path, entry.as_ref(), inspection)
    }
}

#[cfg(windows)]
fn change_needs_sudo(
    request: &PrivilegedPathInspection,
    inspection: &PathInspection,
) -> Result<bool> {
    windows::change_needs_elevation(request, inspection, &windows::PlannedDirectories::default())
}

/// [`change_needs_sudo`] for a `[bootstrap.directories]` entry. A directory
/// is created, along with its missing parents, as the current user when the
/// nearest directory that exists above it is one the user can write, and only
/// its owner can change its mode. A recursive removal always runs as root.
#[cfg(unix)]
fn directory_change_needs_sudo(
    request: &PrivilegedPathInspection,
    path: &Path,
    entry: Option<&EntryMetadata>,
    inspection: &PathInspection,
    uid: u32,
) -> Result<bool> {
    let ownership_needs_root = || {
        declared_ownership_needs_privilege(
            path,
            request.owner.as_deref(),
            request.group.as_deref(),
            request.mode,
            true,
        )
    };
    let PathInspection::Present {
        kind,
        metadata_matches,
        ..
    } = inspection
    else {
        // Only a present directory is created.
        return Ok(
            request.check_metadata && (ownership_needs_root()? || !user_can_create_under(path)?)
        );
    };
    Ok(match (request.check_metadata, *kind) {
        // Apply opens the directory for reading before changing it.
        (true, ManagedPathKind::Directory) => {
            !metadata_matches
                && (ownership_needs_root()?
                    || entry.is_none_or(|entry| entry.uid != uid)
                    || nix::unistd::access(path, nix::unistd::AccessFlags::R_OK).is_err())
        }
        // Another entry type is replaced as root, or refused without replace.
        (true, _) => true,
        (false, ManagedPathKind::Directory) => {
            request.recursive || !user_can_modify_entry(path, entry, uid)?
        }
        // Other entry types are refused, not removed.
        (false, _) => false,
    })
}

/// Whether the current user can create `path` and its missing parents: the
/// nearest directory above it that exists is one the user can write.
#[cfg(unix)]
fn user_can_create_under(path: &Path) -> Result<bool> {
    use nix::unistd::{AccessFlags, access};

    for ancestor in path.ancestors().skip(1) {
        match access(ancestor, AccessFlags::W_OK | AccessFlags::X_OK) {
            Ok(()) => return Ok(true),
            Err(nix::errno::Errno::ENOENT) => {}
            // Refused, read-only, or not a directory: the user cannot create
            // it there, and root may.
            Err(_) => return Ok(false),
        }
    }
    Ok(false)
}

/// Whether a file the current user cannot read, reached through a parent
/// symlink root refuses, is still written as that user. Its content cannot be
/// compared: root inspects strictly and would only report the symlink,
/// refusing a write the user can make. Apply rewrites it as the user instead,
/// which then leaves it readable at its declared mode.
#[cfg(unix)]
fn unreadable_file_is_rewritten_by_user(
    request: &PrivilegedPathInspection,
    path: &Path,
    entry: &EntryMetadata,
) -> Result<bool> {
    let uid = nix::unistd::geteuid();
    Ok(request.check_parent_symlinks
        && !uid.is_root()
        && !declared_ownership_needs_privilege(
            path,
            request.owner.as_deref(),
            request.group.as_deref(),
            request.mode,
            false,
        )?
        && user_can_modify_entry(path, Some(entry), uid.as_raw())?
        && untrusted_parent_symlink(path)?.is_some())
}

/// Whether the current user can create, replace, or remove `path` in its
/// parent directory, resolving the parent as that user's own lookups do.
#[cfg(unix)]
fn user_can_modify_entry(path: &Path, entry: Option<&EntryMetadata>, uid: u32) -> Result<bool> {
    use nix::unistd::{AccessFlags, access};
    use std::os::unix::fs::MetadataExt;

    let Some(parent) = path.parent() else {
        return Ok(true);
    };
    match access(parent, AccessFlags::W_OK | AccessFlags::X_OK) {
        Ok(()) => {}
        Err(nix::errno::Errno::EACCES | nix::errno::Errno::EPERM) => return Ok(false),
        // A missing parent is created by a managed directory first, or fails
        // for root as well, so it is no reason to elevate.
        Err(_) => return Ok(true),
    }
    // In a sticky directory such as /tmp, only the owner of an entry or of
    // the directory may replace or remove it.
    let parent = fs::metadata(parent)?;
    Ok(parent.mode() & 0o1000 == 0
        || parent.uid() == uid
        || entry.is_none_or(|entry| entry.uid == uid))
}

/// [`user_can_modify_entry`] for a write, which also opens the parent for
/// reading to sync it.
#[cfg(unix)]
fn user_can_write_entry(path: &Path, entry: Option<&EntryMetadata>, uid: u32) -> Result<bool> {
    use nix::unistd::{AccessFlags, access};

    if !user_can_modify_entry(path, entry, uid)? {
        return Ok(false);
    }
    Ok(match path.parent() {
        Some(parent) => !matches!(
            access(parent, AccessFlags::R_OK),
            Err(nix::errno::Errno::EACCES | nix::errno::Errno::EPERM)
        ),
        None => true,
    })
}

/// Whether nothing is at a path, which is also so when a file is where one of
/// its parent directories would be.
fn is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

pub(crate) fn is_permission_denied(error: &jdx_err::Report) -> bool {
    error.chain().any(|error| {
        let io_permission_denied = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
        #[cfg(unix)]
        let platform_permission_denied =
            error
                .downcast_ref::<nix::errno::Errno>()
                .is_some_and(|error| {
                    matches!(error, nix::errno::Errno::EACCES | nix::errno::Errno::EPERM)
                });
        #[cfg(not(unix))]
        let platform_permission_denied = false;
        io_permission_denied || platform_permission_denied
    })
}

impl ManagedPathKind {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        if metadata.file_type().is_file() {
            Self::File
        } else if metadata.file_type().is_dir() {
            Self::Directory
        } else if metadata.file_type().is_symlink() {
            Self::Symlink
        } else {
            Self::Other
        }
    }
}

pub(crate) fn absolute_target(path: &str) -> Result<PathBuf> {
    let path = mise_util::file::replace_path(Path::new(path));
    Ok(one_spelling(validate_privileged_target(&path)?))
}

/// The path as this process spells it everywhere. Only Windows has more than one spelling.
pub(crate) fn one_spelling(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    let path = windows::one_spelling(&path);
    path
}

fn validate_privileged_target(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("managed system path must be absolute: {}", path.display());
    }
    let path = path.absolutize()?.to_path_buf();
    // `/` on Unix; a drive such as `C:\\` or a network share on Windows
    if path.parent().is_none() {
        bail!("refusing to manage the filesystem root");
    }
    Ok(path)
}

pub(crate) fn parse_mode(mode: Option<&str>, default: u32) -> Result<u32> {
    mode.map_or(Ok(default), parse_explicit_mode)
}

fn parse_explicit_mode(mode: &str) -> Result<u32> {
    let mode = mode.strip_prefix("0o").unwrap_or(mode);
    let parsed = u32::from_str_radix(mode, 8).wrap_err("mode must be an octal string")?;
    if parsed > 0o7777 {
        bail!("mode must be between 0000 and 7777");
    }
    Ok(parsed)
}

fn nonempty(field: &str, value: Option<String>) -> Result<Option<String>> {
    match value {
        Some(value) if value.trim().is_empty() => bail!("{field} must not be empty"),
        Some(value) => Ok(Some(value)),
        None => Ok(None),
    }
}

fn desired_metadata(
    kind: &str,
    mode: Option<u32>,
    owner: Option<&str>,
    group: Option<&str>,
    acl: Option<&Acl>,
) -> String {
    let mut desired = kind.to_string();
    if let Some(mode) = mode
        && !cfg!(windows)
    {
        desired.push_str(&format!(" mode {mode:04o}"));
    }
    if let Some(owner) = owner {
        desired.push_str(&format!(" owner {owner}"));
    }
    if let Some(group) = group {
        desired.push_str(&format!(" group {group}"));
    }
    if let Some(acl) = acl {
        let accounts = acl
            .iter()
            .map(|(account, access)| format!("{account}={}", access.as_str()))
            .collect::<Vec<_>>();
        desired.push_str(&format!(" acl {}", accounts.join(", ")));
    }
    desired
}

#[cfg(unix)]
fn metadata_matches(
    entry: &EntryMetadata,
    mode: Option<u32>,
    owner: Option<&str>,
    group: Option<&str>,
) -> Result<bool> {
    let owner_matches = match owner {
        Some(owner) => lookup_user(owner)?.is_some_and(|uid| entry.uid == uid),
        None => true,
    };
    let group_matches = match group {
        Some(group) => lookup_group(group)?.is_some_and(|gid| entry.gid == gid),
        None => true,
    };
    let mode_matches = mode.is_none_or(|mode| entry.mode == mode);
    Ok(mode_matches && owner_matches && group_matches)
}

/// A path's own metadata, never a symlink target's, read by path or relative
/// to an open parent directory.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
struct EntryMetadata {
    kind: ManagedPathKind,
    /// Permission bits, including setuid, setgid, and sticky.
    mode: u32,
    uid: u32,
    gid: u32,
}

#[cfg(unix)]
impl EntryMetadata {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;

        Self {
            kind: ManagedPathKind::from_metadata(metadata),
            mode: metadata.mode() & 0o7777,
            uid: metadata.uid(),
            gid: metadata.gid(),
        }
    }

    fn from_stat(stat: &nix::sys::stat::FileStat) -> Self {
        use nix::sys::stat::SFlag;

        let file_type = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        Self {
            kind: if file_type == SFlag::S_IFREG {
                ManagedPathKind::File
            } else if file_type == SFlag::S_IFDIR {
                ManagedPathKind::Directory
            } else if file_type == SFlag::S_IFLNK {
                ManagedPathKind::Symlink
            } else {
                ManagedPathKind::Other
            },
            mode: mode_bits(nix::sys::stat::Mode::from_bits_truncate(stat.st_mode)),
            uid: stat.st_uid,
            gid: stat.st_gid,
        }
    }

    fn describe(&self) -> String {
        format!(
            "{} mode {:04o} uid {} gid {}",
            self.kind.as_str(),
            self.mode,
            self.uid,
            self.gid,
        )
    }
}

impl ManagedPathKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Other => "other",
        }
    }
}

#[cfg(unix)]
fn resolve_user(name: &str) -> Result<u32> {
    lookup_user(name)?.ok_or_else(|| err!("user '{name}' does not exist"))
}

#[cfg(unix)]
fn resolve_group(name: &str) -> Result<u32> {
    lookup_group(name)?.ok_or_else(|| err!("group '{name}' does not exist"))
}

/// An owner or group written only in digits is a numeric ID, used as given
/// whether or not the account database names it, like `chown 450`. It is
/// never looked up as a name.
#[cfg(unix)]
fn is_numeric_id(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit())
}

/// The ID a principal names, if it can own a file: (uid_t)-1 tells chown to
/// leave the owner unchanged, so it names no one, whether written in digits
/// or returned for a name.
#[cfg(unix)]
fn usable_id(id: u32) -> Option<u32> {
    (id != u32::MAX).then_some(id)
}

#[cfg(unix)]
fn numeric_id(name: &str) -> Option<u32> {
    name.parse().ok().and_then(usable_id)
}

#[cfg(unix)]
fn lookup_user(name: &str) -> Result<Option<u32>> {
    if is_numeric_id(name) {
        return Ok(numeric_id(name));
    }
    Ok(mise_util::unix_accounts::user_by_name(name)?.and_then(|user| usable_id(user.uid.as_raw())))
}

#[cfg(unix)]
fn lookup_group(name: &str) -> Result<Option<u32>> {
    if is_numeric_id(name) {
        return Ok(numeric_id(name));
    }
    Ok(mise_util::unix_accounts::group_by_name(name)?
        .and_then(|group| usable_id(group.gid.as_raw())))
}

#[cfg(unix)]
fn write_file(
    path: &Path,
    content: &[u8],
    owner: Option<&str>,
    group: Option<&str>,
    mode: u32,
    replace: bool,
) -> Result<()> {
    if runs_as_root() {
        return write_file_strictly(path, content, owner, group, mode, replace);
    }
    let parent = path
        .parent()
        .ok_or_else(|| err!("managed file has no parent: {}", path.display()))?;
    match fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => bail!(
            "managed file parent is not a directory: {}",
            parent.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("managed file parent does not exist: {}", parent.display())
        }
        Err(error) => return Err(error.into()),
    }
    write_file_as_user(
        parent,
        path,
        &FileWrite {
            content,
            owner,
            group,
            mode,
            replace,
        },
    )
}

/// The user-run half of [`write_file`]. Everything happens in the parent
/// opened once here, following symlinks in the user's own path as their
/// lookups do, so a parent renamed and replaced after this cannot redirect
/// the write.
#[cfg(unix)]
fn write_file_as_user(parent: &Path, path: &Path, write: &FileWrite<'_>) -> Result<()> {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::Mode;

    let name = path
        .file_name()
        .ok_or_else(|| err!("managed file has no parent: {}", path.display()))?;
    let parent = open(
        parent,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .wrap_err_with(|| format!("failed to open {}", parent.display()))?;
    write_file_at(&parent, name, path, write)
}

/// Whether a file's `content` already is what a request declares: the whole
/// content, or a file that already holds the block's body as it would write it.
fn content_matches_declared(
    request: &PrivilegedPathInspection,
    expected: &str,
    content: &[u8],
) -> Result<bool> {
    let Some(block) = &request.block else {
        return Ok(content == expected.as_bytes());
    };
    let Ok(text) = std::str::from_utf8(content) else {
        bail!(
            "{} is not valid UTF-8; mise cannot keep a block in it",
            request.path.display()
        );
    };
    let updated = crate::edits::splice_block(
        text,
        &block.comment,
        &block.id,
        expected,
        &request.path.display().to_string(),
    )?;
    Ok(updated == text)
}

/// Put a marked block into a file, creating the file when it is missing. An
/// existing file keeps its owner and mode unless they are declared.
#[cfg(unix)]
fn edit_block(
    path: &Path,
    block: &BlockEdit,
    body: &str,
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
) -> Result<()> {
    let existing = read_file_for_edit(path)?;
    let text = existing.as_ref().map_or("", |(text, _)| text.as_str());
    let updated = crate::edits::splice_block(
        text,
        &block.comment,
        &block.id,
        body,
        &path.display().to_string(),
    )?;
    let Some((_, entry)) = existing else {
        return write_file(
            path,
            updated.as_bytes(),
            owner,
            group,
            mode.unwrap_or(DEFAULT_FILE_MODE),
            false,
        );
    };
    // Writing replaces the file, so an owner or group the entry does not
    // declare is kept by naming the existing one. A user's replacement is
    // always its own, so the owner is named only when it differs, but the
    // group is always named: the replacement takes its directory's group on
    // macOS and in a setgid directory, not necessarily the user's. A group
    // the user does not have is refused, and the edit is retried as root.
    let keep_owner =
        owner.is_none() && (runs_as_root() || entry.uid != nix::unistd::geteuid().as_raw());
    let keep_group = group.is_none();
    // An ID the account database does not name is kept by number.
    let current_owner = keep_owner.then(|| entry.uid.to_string());
    let current_group = keep_group.then(|| entry.gid.to_string());
    write_file(
        path,
        updated.as_bytes(),
        owner.or(current_owner.as_deref()),
        group.or(current_group.as_deref()),
        mode.unwrap_or(entry.mode),
        false,
    )
}

/// The text of the regular file at `path`, or `None` when it is missing, read
/// the way a block edit reads it: as root, without following untrusted symlinks.
#[cfg(unix)]
pub(crate) fn read_regular_file(path: &Path) -> Result<Option<String>> {
    Ok(read_file_for_edit(path)?.map(|(text, _)| text))
}

/// The text and metadata of the regular file at `path`, or `None` when it is
/// missing. As root, the parent is resolved without following untrusted
/// symlinks and the file is opened without following one.
#[cfg(unix)]
fn read_file_for_edit(path: &Path) -> Result<Option<(String, EntryMetadata)>> {
    use nix::fcntl::{AtFlags, OFlag, openat};
    use nix::sys::stat::{Mode, fstatat};
    use std::io::Read;

    if !runs_as_root() {
        // Read through one no-follow descriptor, so the file cannot be
        // swapped for a symlink to another of the user's files between the
        // check and the read.
        let file = match nix::fcntl::open(
            path,
            OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK
                | OFlag::O_NOCTTY
                | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => file,
            Err(nix::errno::Errno::ENOENT) => return Ok(None),
            Err(nix::errno::Errno::ELOOP) => {
                bail!("refusing to edit non-file path: {}", path.display())
            }
            Err(error) => {
                return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
            }
        };
        let entry = EntryMetadata::from_stat(&nix::sys::stat::fstat(&file)?);
        if entry.kind != ManagedPathKind::File {
            bail!("refusing to edit non-file path: {}", path.display());
        }
        let mut text = String::new();
        fs::File::from(file)
            .read_to_string(&mut text)
            .wrap_err_with(|| format!("failed to read {}", path.display()))?;
        return Ok(Some((text, entry)));
    }
    let (parent, name) = open_parent_strictly(path)?;
    let entry = match fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => EntryMetadata::from_stat(&stat),
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    };
    if entry.kind != ManagedPathKind::File {
        bail!("refusing to edit non-file path: {}", path.display());
    }
    // O_NONBLOCK keeps a FIFO swapped in since the fstatat from blocking the
    // open; it is refused below.
    let file = openat(
        &parent,
        name,
        OFlag::O_RDONLY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_NOCTTY
            | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .wrap_err_with(|| {
        format!(
            "failed to open file {} without following symlinks",
            path.display()
        )
    })?;
    ensure_regular_file(&file, path)?;
    let mut text = String::new();
    fs::File::from(file)
        .read_to_string(&mut text)
        .wrap_err_with(|| format!("failed to read {}", path.display()))?;
    Ok(Some((text, entry)))
}
#[cfg(unix)]
fn remove_file(path: &Path) -> Result<()> {
    if runs_as_root() {
        return remove_file_strictly(path);
    }
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(metadata) if metadata.file_type().is_dir() => {
            bail!("refusing to remove directory as a file: {}", path.display())
        }
        Ok(_) => fs::remove_file(path).map_err(Into::into),
    }
}

/// Write a file as root without following untrusted parent symlinks. The
/// parent is opened component by component, and the temporary file, any
/// replaced entry, and the final rename are all resolved relative to it, so a
/// user who can write an ancestor cannot redirect the write elsewhere.
#[cfg(unix)]
fn write_file_strictly(
    path: &Path,
    content: &[u8],
    owner: Option<&str>,
    group: Option<&str>,
    mode: u32,
    replace: bool,
) -> Result<()> {
    let (parent, name) = open_parent_strictly(path)?;
    write_file_at(
        &parent,
        name,
        path,
        &FileWrite {
            content,
            owner,
            group,
            mode,
            replace,
        },
    )
}

#[cfg(unix)]
/// What [`write_file_at`] writes.
#[derive(Clone, Copy)]
struct FileWrite<'a> {
    content: &'a [u8],
    owner: Option<&'a str>,
    group: Option<&'a str>,
    mode: u32,
    replace: bool,
}

/// Write `name` in the open directory `parent` through a temporary file
/// created and renamed there, never by path, so the write cannot be moved to
/// another directory once `parent` is open. The final component is not
/// followed. `path` names the target in errors.
#[cfg(unix)]
fn write_file_at(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    path: &Path,
    write: &FileWrite<'_>,
) -> Result<()> {
    let FileWrite {
        content,
        owner,
        group,
        mode,
        replace,
    } = *write;
    use nix::fcntl::{AtFlags, OFlag, openat, renameat};
    use nix::sys::stat::{Mode, fstatat};
    use nix::unistd::{UnlinkatFlags, unlinkat};

    // Opened for the sync below before anything changes: a parent that can
    // be written but not read would otherwise refuse it only after the file
    // is replaced. The strict walk opens directories for search only, which
    // cannot be synced.
    let directory = openat(
        parent,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    // Prepare the complete replacement before mutating the destination. In
    // particular, a metadata permission error must leave the old path intact.
    let mut temporary = TemporaryFile::create(parent, path)?;
    temporary.file.write_all(content)?;
    set_descriptor_metadata(&temporary.file, owner, group, Some(mode))?;
    temporary.file.sync_all()?;
    match fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
        Ok(stat) => match EntryMetadata::from_stat(&stat).kind {
            ManagedPathKind::File => {}
            _ if !replace => bail!("refusing to replace non-file path: {}", path.display()),
            ManagedPathKind::Directory => unlinkat(parent, name, UnlinkatFlags::RemoveDir)
                .wrap_err_with(|| {
                    format!(
                        "refusing to replace non-empty directory with file: {}",
                        path.display()
                    )
                })?,
            _ => unlinkat(parent, name, UnlinkatFlags::NoRemoveDir)?,
        },
    }
    renameat(parent, temporary.name.as_os_str(), parent, name)
        .wrap_err_with(|| format!("failed to atomically replace {}", path.display()))?;
    temporary.persisted = true;
    nix::unistd::fsync(&directory)?;
    Ok(())
}

/// A temporary file created in an open directory, removed again unless it was
/// renamed into place.
#[cfg(unix)]
struct TemporaryFile<'a> {
    parent: &'a std::os::fd::OwnedFd,
    name: std::ffi::OsString,
    file: fs::File,
    persisted: bool,
}

#[cfg(unix)]
impl<'a> TemporaryFile<'a> {
    fn create(parent: &'a std::os::fd::OwnedFd, path: &Path) -> Result<Self> {
        use nix::fcntl::{OFlag, openat};
        use nix::sys::stat::Mode;

        for _ in 0..100 {
            let name =
                std::ffi::OsString::from(format!(".tmp{}", mise_util::rand::random_string(10)));
            match openat(
                parent,
                name.as_os_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
                Mode::S_IRUSR | Mode::S_IWUSR,
            ) {
                Ok(file) => {
                    return Ok(Self {
                        parent,
                        name,
                        file: file.into(),
                        persisted: false,
                    });
                }
                Err(nix::errno::Errno::EEXIST) => continue,
                Err(error) => {
                    return Err(error).wrap_err_with(|| {
                        format!("failed to create a temporary file for {}", path.display())
                    });
                }
            }
        }
        bail!(
            "failed to create a temporary file for {}: too many name collisions",
            path.display()
        )
    }
}

#[cfg(unix)]
impl Drop for TemporaryFile<'_> {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = nix::unistd::unlinkat(
                self.parent,
                self.name.as_os_str(),
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            );
        }
    }
}

/// Remove a file as root without following untrusted parent symlinks; the
/// file is unlinked relative to its strictly opened parent.
#[cfg(unix)]
fn remove_file_strictly(path: &Path) -> Result<()> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use nix::unistd::{UnlinkatFlags, unlinkat};

    let (parent, name) = match open_parent_strictly(path) {
        Ok(parent) => parent,
        Err(error) if has_errno(&error, nix::errno::Errno::ENOENT) => return Ok(()),
        Err(error) => return Err(error),
    };
    match fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => Ok(()),
        Err(error) => Err(error).wrap_err_with(|| format!("failed to inspect {}", path.display())),
        Ok(stat) if EntryMetadata::from_stat(&stat).kind == ManagedPathKind::Directory => {
            bail!("refusing to remove directory as a file: {}", path.display())
        }
        Ok(_) => unlinkat(&parent, name, UnlinkatFlags::NoRemoveDir)
            .wrap_err_with(|| format!("failed to remove file {}", path.display())),
    }
}

#[cfg(unix)]
fn create_directory(
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
    mode: u32,
    replace: bool,
) -> Result<()> {
    if runs_as_root() {
        return create_directory_strictly(path, owner, group, mode, replace);
    }
    match fs::symlink_metadata(path) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("failed to inspect directory {}", path.display()));
        }
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) if !replace => {
            bail!("refusing to replace non-directory path: {}", path.display())
        }
        Ok(_) => {
            fs::remove_file(path).wrap_err_with(|| {
                format!(
                    "failed to remove existing path before creating directory {}",
                    path.display()
                )
            })?;
        }
    }

    let directory = open_or_create_directory_tree(path)
        .wrap_err_with(|| format!("failed to create directory {}", path.display()))?;
    set_descriptor_metadata(&directory, owner, group, Some(mode))
        .wrap_err_with(|| format!("failed to set metadata on directory {}", path.display()))
}

/// Create a directory as root without following untrusted parent symlinks.
/// An entry of another type is unlinked relative to its strictly opened
/// parent, and the directory is then created and opened the same way.
#[cfg(unix)]
fn create_directory_strictly(
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
    mode: u32,
    replace: bool,
) -> Result<()> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use nix::unistd::{UnlinkatFlags, unlinkat};

    match open_parent_strictly(path) {
        // A missing parent is created by the walk below, and one that is not
        // a directory fails it.
        Err(error)
            if has_errno(&error, nix::errno::Errno::ENOENT)
                || has_errno(&error, nix::errno::Errno::ENOTDIR) => {}
        Err(error) => return Err(error),
        Ok((parent, name)) => match fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Err(nix::errno::Errno::ENOENT) => {}
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("failed to inspect directory {}", path.display()));
            }
            Ok(stat) if EntryMetadata::from_stat(&stat).kind == ManagedPathKind::Directory => {}
            Ok(_) if !replace => {
                bail!("refusing to replace non-directory path: {}", path.display())
            }
            Ok(_) => unlinkat(&parent, name, UnlinkatFlags::NoRemoveDir).wrap_err_with(|| {
                format!(
                    "failed to remove existing path before creating directory {}",
                    path.display()
                )
            })?,
        },
    }
    let directory = open_or_create_directory_tree(path)
        .wrap_err_with(|| format!("failed to create directory {}", path.display()))?;
    set_descriptor_metadata(&directory, owner, group, Some(mode))
        .wrap_err_with(|| format!("failed to set metadata on directory {}", path.display()))
}

/// A path component that is a symlink in a directory someone other than root
/// could have written, which the component-by-component walk refuses.
#[cfg(unix)]
#[derive(Debug)]
struct UntrustedSymlink(PathBuf);

#[cfg(unix)]
impl std::fmt::Display for UntrustedSymlink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to follow symlink {} from an untrusted parent directory",
            self.0.display()
        )
    }
}

#[cfg(unix)]
impl std::error::Error for UntrustedSymlink {}

/// The symlink the strict walk refused, if that is why it failed.
#[cfg(unix)]
fn untrusted_symlink(error: &jdx_err::Report) -> Option<&Path> {
    error
        .chain()
        .find_map(|error| error.downcast_ref::<UntrustedSymlink>())
        .map(|symlink| symlink.0.as_path())
}

fn untrusted_parent_reason(symlink: &Path) -> String {
    let refusal = if cfg!(windows) {
        "link {}, which another account can change, so a run as administrator does not follow it"
    } else {
        "symlink {}, which root does not follow outside a root-owned directory no other user can write"
    };
    format!(
        "its path crosses {}; declare the resolved path instead",
        refusal.replace("{}", &symlink.display().to_string())
    )
}

#[cfg(unix)]
fn has_errno(error: &jdx_err::Report, errno: nix::errno::Errno) -> bool {
    error
        .chain()
        .any(|error| error.downcast_ref::<nix::errno::Errno>() == Some(&errno))
}

/// Flags that open a directory only to look names up in it. Linux's `O_PATH`
/// needs search permission alone, so a directory such as a `0711` home still
/// opens. Elsewhere this falls back to `O_RDONLY`, which also needs read
/// permission; that walk normally runs as root, where it makes no difference.
#[cfg(target_os = "linux")]
fn search_directory_flags() -> nix::fcntl::OFlag {
    use nix::fcntl::OFlag;
    OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

#[cfg(all(unix, not(target_os = "linux")))]
fn search_directory_flags() -> nix::fcntl::OFlag {
    use nix::fcntl::OFlag;
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

/// Open an absolute directory path one component at a time without following
/// symlinks, creating missing components with process-default metadata. The
/// returned descriptor binds later metadata changes to the directory that was
/// actually opened instead of resolving the path again.
#[cfg(unix)]
fn open_or_create_directory_tree(path: &Path) -> Result<std::os::fd::OwnedFd> {
    open_or_create_directory_tree_inner(path, true, 0)
}

/// Open an existing absolute directory path the same way, without creating
/// anything: a symlink is only followed from a root-owned directory that no
/// one else can write, where only root could have placed it.
#[cfg(unix)]
fn open_directory_tree(path: &Path) -> Result<std::os::fd::OwnedFd> {
    open_or_create_directory_tree_inner(path, false, 0)
}

#[cfg(unix)]
fn open_or_create_directory_tree_inner(
    path: &Path,
    create: bool,
    followed_symlinks: usize,
) -> Result<std::os::fd::OwnedFd> {
    use nix::fcntl::{AtFlags, OFlag, open, openat};
    use nix::sys::stat::{Mode, SFlag, fstat, fstatat, mkdirat};

    if followed_symlinks > 40 {
        bail!(
            "too many symbolic links in managed directory {}",
            path.display()
        );
    }

    let components = path
        .strip_prefix(Path::new("/"))
        .wrap_err_with(|| format!("managed directory must be absolute: {}", path.display()))?
        .components()
        .map(|component| match component {
            std::path::Component::Normal(name) => Ok(name.to_os_string()),
            _ => bail!("invalid managed directory path: {}", path.display()),
        })
        .collect::<Result<Vec<_>>>()?;

    // Walking a path needs only search permission on each directory. The
    // directory being created is opened for reading because its descriptor
    // is later passed to fchown and fchmod.
    let read_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let flags_for = |last: bool| {
        if create && last {
            read_flags
        } else {
            search_directory_flags()
        }
    };
    let mut directory = open(
        Path::new("/"),
        flags_for(components.is_empty()),
        Mode::empty(),
    )?;
    let mut current = PathBuf::from("/");
    for (index, name) in components.iter().enumerate() {
        let component_path = current.join(name);
        let flags = flags_for(index + 1 == components.len());
        directory = match openat(&directory, name.as_os_str(), flags, Mode::empty()) {
            Ok(directory) => directory,
            Err(open_error) => {
                let metadata = fstatat(&directory, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW);
                if metadata.is_ok_and(|metadata| {
                    SFlag::from_bits_truncate(metadata.st_mode).contains(SFlag::S_IFLNK)
                }) {
                    let parent = fstat(&directory)?;
                    if parent.st_uid != 0 || parent.st_mode & 0o022 != 0 {
                        return Err(UntrustedSymlink(component_path).into());
                    }
                    let target = nix::fcntl::readlinkat(&directory, name.as_os_str())?;
                    let mut resolved = if Path::new(&target).is_absolute() {
                        PathBuf::from(target)
                    } else {
                        current.join(target)
                    };
                    resolved.extend(components.iter().skip(index + 1));
                    let resolved = resolved.absolutize()?.to_path_buf();
                    if resolved == Path::new("/") {
                        bail!(
                            "refusing to resolve managed directory {} to the filesystem root",
                            path.display()
                        );
                    }
                    return open_or_create_directory_tree_inner(
                        &resolved,
                        create,
                        followed_symlinks + 1,
                    );
                }
                if open_error != nix::errno::Errno::ENOENT || !create {
                    return Err(open_error).wrap_err_with(|| {
                        format!(
                            "failed to open path component {} without following symlinks",
                            component_path.display()
                        )
                    });
                }
                let created_by_us = match mkdirat(
                    &directory,
                    name.as_os_str(),
                    Mode::from_bits_truncate(0o777),
                ) {
                    Ok(()) => true,
                    Err(nix::errno::Errno::EEXIST) => false,
                    Err(error) => {
                        return Err(error).wrap_err_with(|| {
                            format!(
                                "failed to create path component {}",
                                component_path.display()
                            )
                        });
                    }
                };
                let created = openat(&directory, name.as_os_str(), flags, Mode::empty())
                    .wrap_err_with(|| {
                        format!(
                            "failed to open newly available path component {} without following symlinks",
                            component_path.display()
                        )
                    })?;
                let stat = nix::sys::stat::fstat(&created)?;
                if stat.st_uid != nix::unistd::geteuid().as_raw() {
                    if created_by_us {
                        bail!(
                            "created path component {} was replaced before it could be opened",
                            component_path.display()
                        );
                    } else {
                        bail!(
                            "path component {} was concurrently created by another user",
                            component_path.display()
                        );
                    }
                }
                created
            }
        };
        current.push(name);
    }
    Ok(directory)
}

/// Set an existing regular file's ownership and mode through a descriptor
/// opened without following a final symlink, so the change lands on the file
/// that was checked and never on a symlink's target. Content and inode are
/// left untouched.
///
/// As root, the parent directories are also walked without following
/// untrusted symlinks; see [`FileOpener`]. As any other user, a parent
/// symlink is followed like any other path lookup, since the change can only
/// reach what that user could change anyway.
#[cfg(unix)]
fn set_file_metadata(
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
) -> Result<()> {
    use nix::fcntl::OFlag;

    let opener = FileOpener::new(path)?;
    // O_NONBLOCK keeps a FIFO swapped in after inspection from blocking the
    // open; it is refused below like any other non-regular file.
    let file = match opener.open(
        OFlag::O_RDONLY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_NOCTTY
            | OFlag::O_CLOEXEC,
    ) {
        Ok(file) => file,
        // The owner of an unreadable file may still change its mode, so this
        // stays in-process, as status and dry-run assume.
        Err(nix::errno::Errno::EACCES) => {
            return set_unreadable_file_metadata(&opener, path, owner, group, mode);
        }
        Err(nix::errno::Errno::ELOOP) => bail!(
            "refusing to set permissions on symlink {}; it is never followed",
            path.display()
        ),
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!(
                    "failed to open file {} without following symlinks",
                    path.display()
                )
            });
        }
    };
    ensure_regular_file(&file, path)?;
    set_descriptor_metadata(&file, owner, group, mode)
        .wrap_err_with(|| format!("failed to set metadata on file {}", path.display()))
}

/// Opens a file's final component without following it, and as root also
/// resolves its parent without following untrusted symlinks. `O_NOFOLLOW`
/// only guards the final component, so a user who can write an ancestor
/// could otherwise swap it for a symlink and redirect a privileged change to
/// a file such as `/etc/shadow`.
#[cfg(unix)]
enum FileOpener<'a> {
    /// Relative to a parent opened component by component.
    Parent(std::os::fd::OwnedFd, &'a std::ffi::OsStr),
    /// By path, following parent symlinks as an ordinary lookup does.
    Path(&'a Path),
}

#[cfg(unix)]
impl<'a> FileOpener<'a> {
    fn new(path: &'a Path) -> Result<Self> {
        if runs_as_root() {
            Self::strict(path)
        } else {
            Ok(Self::Path(path))
        }
    }

    fn strict(path: &'a Path) -> Result<Self> {
        let (parent, name) = open_parent_strictly(path)?;
        Ok(Self::Parent(parent, name))
    }

    fn open(&self, flags: nix::fcntl::OFlag) -> nix::Result<std::os::fd::OwnedFd> {
        let mode = nix::sys::stat::Mode::empty();
        match self {
            Self::Parent(parent, name) => nix::fcntl::openat(parent, *name, flags, mode),
            Self::Path(path) => nix::fcntl::open(*path, flags, mode),
        }
    }
}

#[cfg(unix)]
fn runs_as_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// Open a file's parent one component at a time without following
/// untrusted symlinks, returning it with the file's name to resolve against it.
#[cfg(unix)]
fn open_parent_strictly(path: &Path) -> Result<(std::os::fd::OwnedFd, &std::ffi::OsStr)> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        bail!("managed file has no parent: {}", path.display());
    };
    let parent = open_directory_tree(parent).wrap_err_with(|| {
        format!(
            "failed to open the parent of {} without following symlinks",
            path.display()
        )
    })?;
    Ok((parent, name))
}

/// The symlink, if any, that the strict walk refuses on the way to `path`'s
/// parent. A missing component ends the walk without one.
#[cfg(unix)]
fn untrusted_parent_symlink(path: &Path) -> Result<Option<PathBuf>> {
    match open_parent_strictly(path) {
        Ok(_) => Ok(None),
        Err(error) => untrusted_parent_symlink_from(error),
    }
}

/// Classify a failed strict walk: the symlink it refused, `None` when a
/// component is missing, or the error itself.
#[cfg(unix)]
fn untrusted_parent_symlink_from(error: jdx_err::Report) -> Result<Option<PathBuf>> {
    if let Some(symlink) = untrusted_symlink(&error) {
        Ok(Some(symlink.to_path_buf()))
    } else if has_errno(&error, nix::errno::Errno::ENOENT) {
        Ok(None)
    } else {
        Err(error)
    }
}

/// Why root must not change `path`, if mise runs as root and the path crosses
/// a symlink another user could have planted. `[dotfiles]` entries and
/// `[bootstrap.repos]` checkouts are changed by ordinary path lookups rather
/// than relative to a strictly opened parent, so they ask this before each
/// change; any other user follows the symlink, since the change can only
/// reach what that user could change anyway.
pub(crate) fn untrusted_parent_as_root(path: &Path) -> Result<Option<String>> {
    untrusted_parent_for(path, checks_parents_as_root())
}

/// [`untrusted_parent_as_root`] as an error, for the moment of the change.
pub(crate) fn refuse_untrusted_parent_as_root(path: &Path) -> Result<()> {
    if let Some(reason) = untrusted_parent_as_root(path)? {
        bail!("refusing to change {}: {reason}", path.display());
    }
    Ok(())
}

/// Whether changes made by path are held to the strict walk: only as root.
pub(crate) fn checks_parents_as_root() -> bool {
    #[cfg(unix)]
    {
        runs_as_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The decision behind [`untrusted_parent_as_root`], with whether mise runs
/// as root passed in.
#[cfg(unix)]
pub(crate) fn untrusted_parent_for(path: &Path, as_root: bool) -> Result<Option<String>> {
    if !as_root {
        return Ok(None);
    }
    Ok(untrusted_lookup_symlink(path)?.map(|symlink| untrusted_parent_reason(&symlink)))
}

#[cfg(not(unix))]
pub(crate) fn untrusted_parent_for(_path: &Path, _as_root: bool) -> Result<Option<String>> {
    Ok(None)
}

/// [`untrusted_parent_symlink`] for a path that is then looked up as written,
/// not normalized first. A `..` leaves whatever directory the components
/// before it resolve to, so those are walked in full and the walk continues
/// from there. A component that is not a directory ends the walk without a
/// symlink, like a missing one: the lookup fails there too.
#[cfg(unix)]
fn untrusted_lookup_symlink(path: &Path) -> Result<Option<PathBuf>> {
    let refused = |error: jdx_err::Report| {
        if has_errno(&error, nix::errno::Errno::ENOTDIR) {
            Ok(None)
        } else {
            untrusted_parent_symlink_from(error)
        }
    };
    let mut walked = PathBuf::new();
    for component in path.components() {
        if component != std::path::Component::ParentDir {
            walked.push(component);
            continue;
        }
        if let Err(error) = open_directory_tree(&walked) {
            return refused(error);
        }
        walked = fs::canonicalize(&walked)?;
        walked.pop();
    }
    match open_parent_strictly(&walked) {
        Ok(_) => Ok(None),
        Err(error) => refused(error),
    }
}

#[cfg(unix)]
fn ensure_regular_file(file: &std::os::fd::OwnedFd, path: &Path) -> Result<()> {
    use nix::sys::stat::{SFlag, fstat};

    let stat = fstat(file)?;
    if stat.st_mode & SFlag::S_IFMT.bits() != SFlag::S_IFREG.bits() {
        bail!(
            "refusing to set permissions on non-file path: {}",
            path.display()
        );
    }
    Ok(())
}

/// Set metadata on a file the current user cannot read. Other Unix systems
/// (macOS, the BSDs) have no `O_PATH`, but implement `fchmodat` and
/// `fchownat` with `AT_SYMLINK_NOFOLLOW` directly. There they change a
/// symlink's own metadata rather than failing, so a link is refused first; one
/// swapped in after that check only has its own metadata changed, never its
/// target's. Root can open any file, so only a user-level change, which
/// follows parent symlinks anyway, gets here.
#[cfg(all(unix, not(target_os = "linux")))]
fn set_unreadable_file_metadata(
    opener: &FileOpener,
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
) -> Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{AT_FDCWD, AtFlags};
    use nix::sys::stat::{FchmodatFlags, fchmodat};

    if !matches!(opener, FileOpener::Path(_)) {
        return Err(Errno::EACCES).wrap_err_with(|| {
            format!(
                "failed to open file {} without following symlinks",
                path.display()
            )
        });
    }
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        bail!(
            "refusing to set permissions on non-file path: {}",
            path.display()
        );
    }
    let (uid, gid) = resolve_owner_and_group(owner, group)?;
    let result = nix::unistd::fchownat(AT_FDCWD, path, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)
        .and_then(|()| match mode {
            Some(mode) => fchmodat(
                AT_FDCWD,
                path,
                platform_mode(mode),
                FchmodatFlags::NoFollowSymlink,
            ),
            None => Ok(()),
        });
    result
        .map_err(unsupported_no_follow_as_permission_denied)
        .wrap_err_with(|| format!("failed to set metadata on file {}", path.display()))
}

/// Some Unix systems cannot change metadata without following symlinks
/// (`ENOTSUP`). Report that as a permission error so the change is retried
/// through the privileged helper, as it was before the in-process repair.
#[cfg(all(unix, any(not(target_os = "linux"), test)))]
fn unsupported_no_follow_as_permission_denied(error: nix::errno::Errno) -> nix::errno::Errno {
    use nix::errno::Errno;

    if error == Errno::ENOTSUP || error == Errno::EOPNOTSUPP {
        Errno::EACCES
    } else {
        error
    }
}

/// Set metadata on a file the current user cannot read. An `O_PATH`
/// descriptor needs no read permission and, with `O_NOFOLLOW`, refers to a
/// final symlink itself, which the regular-file check then refuses. Linux has
/// no `fchmod` for such a descriptor, so the change goes through its
/// `/proc/self/fd` entry, which resolves to the opened inode rather than to
/// the path again.
#[cfg(target_os = "linux")]
fn set_unreadable_file_metadata(
    opener: &FileOpener,
    path: &Path,
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
) -> Result<()> {
    use nix::fcntl::OFlag;
    use std::os::fd::AsRawFd;

    let file = opener
        .open(OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC)
        .wrap_err_with(|| {
            format!(
                "failed to open file {} without following symlinks",
                path.display()
            )
        })?;
    ensure_regular_file(&file, path)?;
    let descriptor_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let (uid, gid) = resolve_owner_and_group(owner, group)?;
    let result = nix::unistd::chown(&descriptor_path, uid, gid)
        .map_err(jdx_err::Report::from)
        .and_then(|()| match mode {
            Some(mode) => nix::sys::stat::fchmodat(
                nix::fcntl::AT_FDCWD,
                &descriptor_path,
                platform_mode(mode),
                nix::sys::stat::FchmodatFlags::FollowSymlink,
            )
            .map_err(Into::into),
            None => Ok(()),
        });
    drop(file);
    result.wrap_err_with(|| format!("failed to set metadata on file {}", path.display()))
}

/// Change ownership, then mode, of an open file or directory. A `None` mode
/// leaves the permission bits as they are, apart from any setuid or setgid
/// bits the operating system clears on an ownership change.
#[cfg(unix)]
fn set_descriptor_metadata(
    descriptor: impl std::os::fd::AsFd,
    owner: Option<&str>,
    group: Option<&str>,
    mode: Option<u32>,
) -> Result<()> {
    let (uid, gid) = resolve_owner_and_group(owner, group)?;
    nix::unistd::fchown(descriptor.as_fd(), uid, gid)?;
    // chown may clear setuid/setgid bits, so apply the requested mode last.
    if let Some(mode) = mode {
        nix::sys::stat::fchmod(descriptor.as_fd(), platform_mode(mode))?;
    }
    Ok(())
}

#[cfg(unix)]
fn resolve_owner_and_group(
    owner: Option<&str>,
    group: Option<&str>,
) -> Result<(Option<nix::unistd::Uid>, Option<nix::unistd::Gid>)> {
    let uid = owner
        .map(resolve_user)
        .transpose()?
        .map(nix::unistd::Uid::from_raw);
    let gid = group
        .map(resolve_group)
        .transpose()?
        .map(nix::unistd::Gid::from_raw);
    Ok((uid, gid))
}

#[cfg(unix)]
fn platform_mode(mode: u32) -> nix::sys::stat::Mode {
    MODE_BITS
        .into_iter()
        .filter_map(|(bit, flag)| (mode & bit != 0).then_some(flag))
        .fold(nix::sys::stat::Mode::empty(), |mode, flag| mode | flag)
}

/// The inverse of [`platform_mode`], since `mode_t` is narrower than `u32` on
/// some platforms.
#[cfg(unix)]
fn mode_bits(mode: nix::sys::stat::Mode) -> u32 {
    MODE_BITS
        .into_iter()
        .filter(|(_, flag)| mode.contains(*flag))
        .fold(0, |bits, (bit, _)| bits | bit)
}

#[cfg(unix)]
const MODE_BITS: [(u32, nix::sys::stat::Mode); 12] = [
    (0o4000, nix::sys::stat::Mode::S_ISUID),
    (0o2000, nix::sys::stat::Mode::S_ISGID),
    (0o1000, nix::sys::stat::Mode::S_ISVTX),
    (0o0400, nix::sys::stat::Mode::S_IRUSR),
    (0o0200, nix::sys::stat::Mode::S_IWUSR),
    (0o0100, nix::sys::stat::Mode::S_IXUSR),
    (0o0040, nix::sys::stat::Mode::S_IRGRP),
    (0o0020, nix::sys::stat::Mode::S_IWGRP),
    (0o0010, nix::sys::stat::Mode::S_IXGRP),
    (0o0004, nix::sys::stat::Mode::S_IROTH),
    (0o0002, nix::sys::stat::Mode::S_IWOTH),
    (0o0001, nix::sys::stat::Mode::S_IXOTH),
];

#[cfg(unix)]
fn remove_directory(path: &Path, recursive: bool) -> Result<()> {
    if runs_as_root() {
        return remove_directory_strictly(path, recursive);
    }
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            bail!("refusing to remove non-directory path: {}", path.display())
        }
        Ok(_) if recursive => fs::remove_dir_all(path).map_err(Into::into),
        Ok(_) => fs::remove_dir(path).map_err(Into::into),
    }
}

/// Remove a directory as root without following untrusted parent symlinks.
/// It is removed relative to its strictly opened parent, and a recursive
/// removal never follows a symlink inside the tree; see
/// [`mise_util::file::remove_all_at`].
#[cfg(unix)]
fn remove_directory_strictly(path: &Path, recursive: bool) -> Result<()> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use nix::unistd::{UnlinkatFlags, unlinkat};

    let (parent, name) = match open_parent_strictly(path) {
        Ok(parent) => parent,
        Err(error) if has_errno(&error, nix::errno::Errno::ENOENT) => return Ok(()),
        Err(error) => return Err(error),
    };
    match fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => Ok(()),
        Err(error) => Err(error).wrap_err_with(|| format!("failed to inspect {}", path.display())),
        Ok(stat) if EntryMetadata::from_stat(&stat).kind != ManagedPathKind::Directory => {
            bail!("refusing to remove non-directory path: {}", path.display())
        }
        Ok(_) if recursive => mise_util::file::remove_all_at(&parent, name)
            .wrap_err_with(|| format!("failed to remove directory {}", path.display())),
        Ok(_) => unlinkat(&parent, name, UnlinkatFlags::RemoveDir)
            .wrap_err_with(|| format!("failed to remove directory {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, state: ManagedState) -> ManagedFileRequest {
        ManagedFileRequest {
            phase: ManagedFilePhase::default(),
            path: PathBuf::from(path),
            content: (state == ManagedState::Present).then(|| "content".to_string()),
            owner: None,
            group: None,
            mode: Some(0o644),
            state,
            replace: false,
            notify: vec![],
            on_change: Default::default(),
            origin: ResourceOrigin {
                config: PathBuf::from("/mise.toml"),
                config_root: PathBuf::from("/"),
                environment: vec![],
                source: None,
            },
            rendered_empty: false,
            block: None,
            inspection: None,
            acl: None,
        }
    }

    fn directory(path: &str, state: ManagedState) -> ManagedDirectoryRequest {
        ManagedDirectoryRequest {
            phase: ManagedFilePhase::default(),
            path: PathBuf::from(path),
            owner: None,
            group: None,
            mode: 0o755,
            state,
            recursive: false,
            replace: false,
            notify: vec![],
            on_change: Default::default(),
            origin: ResourceOrigin {
                config: PathBuf::from("/mise.toml"),
                config_root: PathBuf::from("/"),
                environment: vec![],
                source: None,
            },
            inspection: None,
            acl: None,
        }
    }

    #[test]
    fn rejects_relative_and_root_targets() {
        assert!(absolute_target("etc/example").is_err());
        assert!(absolute_target("/").is_err());
        assert!(absolute_target("/tmp/..").is_err());
        assert!(absolute_target("/tmp/../..").is_err());
    }

    #[test]
    fn file_phases_respect_parent_creation_and_removal() {
        let mut child = file("/etc/vendor/key", ManagedState::Present);
        let mut parent = directory("/etc/vendor", ManagedState::Present);
        child.phase = ManagedFilePhase::PrePackages;
        assert!(validate_requests(&[child.clone()], &[parent.clone()]).is_err());
        parent.phase = ManagedFilePhase::PrePackages;
        assert!(validate_requests(&[child.clone()], &[parent.clone()]).is_ok());
        child.phase = ManagedFilePhase::PostPackages;
        assert!(validate_requests(&[child.clone()], &[parent.clone()]).is_ok());

        child.state = ManagedState::Absent;
        parent.state = ManagedState::Absent;
        assert!(validate_requests(&[child.clone()], &[parent.clone()]).is_err());
        child.phase = ManagedFilePhase::PrePackages;
        assert!(validate_requests(&[child.clone()], &[parent.clone()]).is_ok());
        parent.phase = ManagedFilePhase::PostPackages;
        assert!(validate_requests(&[child], &[parent]).is_ok());
    }

    #[test]
    fn parses_octal_modes() {
        assert_eq!(parse_mode(Some("0600"), 0).unwrap(), 0o600);
        assert_eq!(parse_mode(Some("0o1750"), 0).unwrap(), 0o1750);
        assert!(parse_mode(Some("888"), 0).is_err());
    }

    #[test]
    fn detects_permission_errors_through_context() {
        let io_error = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .wrap_err("wrapped permission error")
            .unwrap_err();
        assert!(is_permission_denied(&io_error));

        #[cfg(unix)]
        {
            let nix_error: jdx_err::Report = nix::errno::Errno::EPERM.into();
            assert!(is_permission_denied(&nix_error));
        }
        let other_error: jdx_err::Report =
            std::io::Error::from(std::io::ErrorKind::NotFound).into();
        assert!(!is_permission_denied(&other_error));
    }

    #[test]
    fn elevates_before_destructive_composite_actions() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("file");
        fs::write(&file_path, "content").unwrap();
        let directory_path = temp.path().join("directory");
        fs::create_dir(&directory_path).unwrap();

        let replace_file_with_directory = PrivilegedAction::CreateDirectory {
            path: file_path,
            owner: None,
            group: None,
            mode: 0o755,
            replace: true,
            acl: None,
        };
        assert!(
            replace_file_with_directory
                .requires_preemptive_elevation()
                .unwrap()
        );

        let replace_directory_with_file = PrivilegedAction::WriteFile {
            path: directory_path,
            content: "content".to_string(),
            owner: None,
            group: None,
            mode: 0o644,
            replace: true,
            acl: None,
        };
        assert!(
            replace_directory_with_file
                .requires_preemptive_elevation()
                .unwrap()
        );

        let recursive_removal = PrivilegedAction::RemoveDirectory {
            path: temp.path().join("tree"),
            recursive: true,
        };
        assert!(recursive_removal.requires_preemptive_elevation().unwrap());

        let ordinary_write = PrivilegedAction::WriteFile {
            path: temp.path().join("ordinary"),
            content: "content".to_string(),
            owner: None,
            group: None,
            mode: 0o644,
            replace: false,
            acl: None,
        };
        assert!(!ordinary_write.requires_preemptive_elevation().unwrap());
    }

    /// The current user's own name and primary group, for entries that
    /// declare an owner and group the user already has.
    #[cfg(unix)]
    fn current_owner_and_group() -> (String, String) {
        let user = mise_util::unix_accounts::user_by_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap()
            .name;
        let group = mise_util::unix_accounts::group_by_gid(nix::unistd::getegid())
            .unwrap()
            .unwrap()
            .name;
        (user, group)
    }

    /// An owner and group the user already has, on a path in the user's own
    /// directory, are applied as the user; anything only root can do still
    /// goes to sudo first.
    #[cfg(unix)]
    #[test]
    fn own_owner_and_group_need_no_sudo() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let (user, group) = current_owner_and_group();
        let temp = tempfile::tempdir().unwrap();
        let own = |name: &str| {
            (
                Some(user.clone()),
                Some(group.clone()),
                temp.path().join(name),
            )
        };
        let write = |path: PathBuf, owner: Option<String>, group: Option<String>, mode: u32| {
            PrivilegedAction::WriteFile {
                path,
                content: "content".to_string(),
                owner,
                group,
                mode,
                replace: false,
                acl: None,
            }
        };

        let (owner, group_name, path) = own("bin");
        let directory = PrivilegedAction::CreateDirectory {
            path: path.clone(),
            owner: owner.clone(),
            group: group_name.clone(),
            mode: 0o750,
            replace: false,
            acl: None,
        };
        let file = write(path.join("tool"), owner.clone(), group_name.clone(), 0o750);
        let metadata = PrivilegedAction::SetFileMetadata {
            path: path.join("tool"),
            owner: owner.clone(),
            group: group_name.clone(),
            mode: Some(0o700),
            acl: None,
        };
        let block = PrivilegedAction::EditBlock {
            path: temp.path().join("profile"),
            block: BlockEdit {
                id: "test".to_string(),
                comment: "#".to_string(),
            },
            body: "export A=1\n".to_string(),
            owner: owner.clone(),
            group: group_name.clone(),
            mode: None,
            acl: None,
        };
        for action in [&directory, &file, &metadata, &block] {
            assert!(
                !action.requires_preemptive_elevation().unwrap(),
                "{}",
                action.description()
            );
        }
        let pending = PrivilegedPlan {
            actions: vec![directory, file, metadata, block],
        }
        .apply_until_elevation_required()
        .unwrap();
        assert!(pending.actions.is_empty());
        let tool = fs::metadata(path.join("tool")).unwrap();
        assert_eq!(tool.uid(), nix::unistd::geteuid().as_raw());
        assert_eq!(tool.permissions().mode() & 0o7777, 0o700);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert!(
            fs::read_to_string(temp.path().join("profile"))
                .unwrap()
                .contains("export A=1")
        );

        // Numeric IDs name the user too.
        let numeric = write(
            temp.path().join("numeric"),
            Some(nix::unistd::geteuid().to_string()),
            Some(nix::unistd::getegid().to_string()),
            0o644,
        );
        assert!(!numeric.requires_preemptive_elevation().unwrap());

        // Another owner, a group the user does not have, or a missing account
        // needs root.
        let root_owned = write(temp.path().join("root"), Some("root".into()), None, 0o644);
        assert!(root_owned.requires_preemptive_elevation().unwrap());
        let gid_zero = nix::unistd::Gid::from_raw(0);
        if let Some(other_group) = mise_util::unix_accounts::group_by_gid(gid_zero)
            .unwrap()
            .filter(|_| !mise_util::unix_accounts::process_has_group(gid_zero).unwrap())
        {
            let foreign_group = write(
                temp.path().join("group"),
                None,
                Some(other_group.name),
                0o644,
            );
            assert!(foreign_group.requires_preemptive_elevation().unwrap());
        }
        let missing = write(
            temp.path().join("missing"),
            Some("mise-test-no-such-user".into()),
            None,
            0o644,
        );
        assert!(missing.requires_preemptive_elevation().unwrap());

        // A mode only root may set: the sticky bit on a file (except on
        // Linux), or setgid with no group of the user's declared.
        let (owner, group_name, path) = own("special");
        for (mode, group_name, needs_root) in [
            (0o1644, group_name.clone(), !cfg!(target_os = "linux")),
            (0o2755, None, true),
            (0o2755, group_name.clone(), false),
            (0o4755, group_name.clone(), false),
        ] {
            let action = write(path.clone(), owner.clone(), group_name.clone(), mode);
            assert_eq!(
                action.requires_preemptive_elevation().unwrap(),
                needs_root,
                "mode {mode:o}, group {group_name:?}"
            );
        }

        // A path that is someone else's, or under a directory that is.
        let mut others = vec![];
        if let Ok(metadata) = fs::metadata("/etc/hosts")
            && metadata.uid() != nix::unistd::geteuid().as_raw()
        {
            others.push(PathBuf::from("/etc/hosts"));
            others.push(PathBuf::from("/etc/mise-test-no-such-file"));
        }
        for path in others {
            let action = write(path.clone(), Some(user.clone()), None, 0o644);
            assert!(
                action.requires_preemptive_elevation().unwrap(),
                "{}",
                path.display()
            );
        }
        // The user's own existing file is rewritten as the user.
        let own = temp.path().join("own");
        fs::write(&own, "old").unwrap();
        assert!(
            !write(own, Some(user.clone()), None, 0o644)
                .requires_preemptive_elevation()
                .unwrap()
        );
    }

    /// Plans, status, and dry runs mark the changes that go through sudo, and
    /// only those.
    #[cfg(unix)]
    #[test]
    fn plans_mark_changes_that_need_sudo() {
        use std::os::unix::fs::MetadataExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let Ok(etc) = fs::metadata("/etc") else {
            return;
        };
        if etc.uid() == nix::unistd::geteuid().as_raw() {
            return;
        }
        let (user, group) = current_owner_and_group();
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name).to_string_lossy().to_string();

        let mut own_file = file(&path("own"), ManagedState::Present);
        own_file.owner = Some(user.clone());
        own_file.group = Some(group.clone());
        let plain_file = file(&path("plain"), ManagedState::Present);
        let mut root_owner = file(&path("root"), ManagedState::Present);
        root_owner.owner = Some("root".to_string());
        let system_file = file("/etc/mise-test-no-such-file", ManagedState::Present);
        let mut own_directory = directory(&path("dir/sub"), ManagedState::Present);
        own_directory.owner = Some(user);
        own_directory.group = Some(group);
        let system_directory = directory("/etc/mise-test-no-such-dir", ManagedState::Present);

        let mut files = vec![own_file, plain_file, root_owner, system_file];
        let mut directories = vec![own_directory, system_directory];
        inspect_paths(&mut files, &mut directories).unwrap();
        let plans = files
            .iter()
            .map(ManagedFileRequest::plan)
            .chain(directories.iter().map(ManagedDirectoryRequest::plan))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let marked = plans
            .iter()
            .map(|plan| (plan.action, plan.needs_sudo))
            .collect::<Vec<_>>();
        assert_eq!(
            marked,
            vec![
                (ResourceAction::Create, false),
                (ResourceAction::Create, false),
                (ResourceAction::Create, true),
                (ResourceAction::Create, true),
                (ResourceAction::Create, false),
                (ResourceAction::Create, true),
            ]
        );
        assert_eq!(plans[0].action_label(), "create");
        assert_eq!(plans[2].action_label(), "create (sudo)");
        let json = serde_json::to_value(&plans[2]).unwrap();
        assert_eq!(json["needs_sudo"], true);
        assert!(
            serde_json::to_value(&plans[0])
                .unwrap()
                .get("needs_sudo")
                .is_none()
        );

        // Unchanged entries are never marked.
        let unchanged = file("/etc/mise-test-no-such-file", ManagedState::Absent);
        let mut files = vec![unchanged];
        inspect_paths(&mut files, &mut []).unwrap();
        let plan = files[0].plan().unwrap();
        assert_eq!(plan.action, ResourceAction::Noop);
        assert!(!plan.needs_sudo);
    }

    #[cfg(unix)]
    #[test]
    fn permission_failure_preserves_remaining_action_order() {
        use std::os::unix::fs::PermissionsExt;

        // Root can write through the mode restriction used to induce EACCES.
        if nix::unistd::geteuid().is_root() {
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let blocked_parent = temp.path().join("blocked");
        let blocked = blocked_parent.join("second");
        let remaining = temp.path().join("third");
        fs::create_dir(&blocked_parent).unwrap();
        fs::set_permissions(&blocked_parent, fs::Permissions::from_mode(0o555)).unwrap();

        let write = |path: PathBuf| PrivilegedAction::WriteFile {
            path,
            content: "content".to_string(),
            owner: None,
            group: None,
            mode: 0o644,
            replace: false,
            acl: None,
        };
        let pending = PrivilegedPlan {
            actions: vec![
                write(first.clone()),
                write(blocked.clone()),
                write(remaining.clone()),
            ],
        }
        .apply_until_elevation_required()
        .unwrap();

        // Let TempDir clean up even if an assertion below fails.
        fs::set_permissions(&blocked_parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(first.is_file());
        assert!(!blocked.exists());
        assert!(!remaining.exists());
        assert_eq!(pending.actions.len(), 2);
        assert!(matches!(
            &pending.actions[0],
            PrivilegedAction::WriteFile { path, .. } if path == &blocked
        ));
        assert!(matches!(
            &pending.actions[1],
            PrivilegedAction::WriteFile { path, .. } if path == &remaining
        ));
    }

    /// A block edit keeps the file's group even where the replacement would
    /// take another: here a setgid directory whose group is not the user's
    /// effective one, as every directory's is on macOS.
    #[cfg(unix)]
    #[test]
    fn block_edits_keep_the_group_a_replacement_would_not_get() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let egid = nix::unistd::getegid();
        let Some(other_group) = mise_util::unix_accounts::process_groups()
            .unwrap()
            .into_iter()
            .find(|gid| *gid != egid)
        else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("setgid");
        fs::create_dir(&directory).unwrap();
        nix::unistd::chown(&directory, None, Some(other_group)).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o2755)).unwrap();
        let path = directory.join("profile");
        fs::write(&path, "before\n").unwrap();
        nix::unistd::chown(&path, None, Some(egid)).unwrap();

        let block = BlockEdit {
            id: "test".to_string(),
            comment: "#".to_string(),
        };
        edit_block(&path, &block, "export A=1\n", None, None, None).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("export A=1"));
        assert_eq!(fs::metadata(&path).unwrap().gid(), egid.as_raw());
    }

    /// A write syncs its parent, which it opens for reading, so a parent the
    /// user can write but not read leaves the write to root. A block edit's
    /// own group, which the user has, needs no root either.
    #[cfg(unix)]
    #[test]
    fn writes_need_a_readable_parent_and_a_group_the_user_has() {
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        fs::write(&file, "x").unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        assert!(!keeps_a_group_the_user_lacks(&file).unwrap());
        assert!(!keeps_a_group_the_user_lacks(&temp.path().join("missing")).unwrap());
        for (mode, writable) in [(0o700, true), (0o300, false)] {
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                user_can_write_entry(&file, None, uid).unwrap(),
                writable,
                "{mode:o}"
            );
        }
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Apply opens a directory for reading before changing its mode, so the
    /// owner of a directory it cannot read needs sudo for that change.
    #[cfg(unix)]
    #[test]
    fn unreadable_own_directory_mode_change_needs_sudo() {
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("unreadable");
        fs::create_dir(&path).unwrap();
        let mut request = directory(path.to_str().unwrap(), ManagedState::Present);
        request.mode = 0o700;
        for (current, needs_sudo) in [(0o300, true), (0o500, false)] {
            fs::set_permissions(&path, fs::Permissions::from_mode(current)).unwrap();
            let mut directories = vec![request.clone()];
            inspect_paths(&mut [], &mut directories).unwrap();
            let plan = directories[0].plan().unwrap();
            assert_eq!(plan.action, ResourceAction::Update, "{current:o}");
            assert_eq!(plan.needs_sudo, needs_sudo, "{current:o}");
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// A change after one that goes through sudo goes with it, so plans
    /// mark it too. A change inside a directory created earlier as the user
    /// is judged with that directory in place.
    #[cfg(unix)]
    #[test]
    fn changes_after_a_sudo_change_are_marked() {
        let change = |path: &str, needs_sudo: bool, in_new_directory: bool| BatchChange {
            path: PathBuf::from(path),
            creates: true,
            creates_directory: false,
            updates_directory: false,
            directory_mode: 0,
            parent_access: parent_access(false, true, true),
            directory: false,
            needs_sudo,
            needs_sudo_in_new_directory: in_new_directory,
            needs_sudo_in_own_directory: in_new_directory,
        };
        let directory = |path: &str, needs_sudo: bool| BatchChange {
            creates_directory: true,
            directory_mode: 0o755,
            parent_access: parent_access(true, false, true),
            directory: true,
            ..change(path, needs_sudo, needs_sudo)
        };
        // Root needs no sudo for anything.
        if is_root() {
            assert_eq!(
                runs_with_sudo(&[change("/a", false, false), change("/b", true, true)]),
                vec![false, false]
            );
            return;
        }
        assert_eq!(
            runs_with_sudo(&[
                change("/a", false, false),
                change("/b", true, true),
                change("/c", false, false),
            ]),
            vec![false, true, true]
        );
        // Under /root-owned/new, which the user creates, a file the user may
        // own needs no sudo, though the parent on disk now is root's.
        assert_eq!(
            runs_with_sudo(&[
                directory("/root-owned/new", false),
                change("/root-owned/new/file", true, false),
                change("/root-owned/other", true, false),
            ]),
            vec![false, false, true]
        );
        // Above an existing parent, a planned directory only has to let a
        // file change through.
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().join("top");
        fs::create_dir_all(top.join("a")).unwrap();
        assert_eq!(
            runs_with_sudo(&[
                BatchChange {
                    creates: false,
                    creates_directory: false,
                    updates_directory: true,
                    directory_mode: 0o100,
                    parent_access: parent_access(true, false, false),
                    ..directory(top.to_str().unwrap(), false)
                },
                change(top.join("a/file").to_str().unwrap(), false, false),
            ]),
            vec![false, false]
        );
        // But a directory created below a missing one creates that one
        // inside it, which needs write.
        for (mode, sudo) in [(0o500, true), (0o700, false)] {
            assert_eq!(
                runs_with_sudo(&[
                    BatchChange {
                        directory_mode: mode,
                        ..directory("/home/user/top", false)
                    },
                    directory("/home/user/top/a/b", false),
                ]),
                vec![false, sudo],
                "{mode:o}"
            );
        }
        // Nor in one whose mode keeps its owner out, which root must write:
        // read-only, or for a file, which syncs its parent, unreadable.
        for mode in [0o555, 0o300] {
            assert_eq!(
                runs_with_sudo(&[
                    BatchChange {
                        directory_mode: mode,
                        ..directory("/home/user/closed", false)
                    },
                    change("/home/user/closed/file", false, false),
                ]),
                vec![false, true],
                "{mode:o}"
            );
        }
        // A subdirectory needs only write and search on Linux; elsewhere the
        // directory walk also reads its parent.
        assert_eq!(
            runs_with_sudo(&[
                BatchChange {
                    directory_mode: 0o300,
                    ..directory("/home/user/closed", false)
                },
                directory("/home/user/closed/sub", false),
            ]),
            vec![false, !cfg!(target_os = "linux")]
        );
        // An existing directory changed to a mode that keeps its owner out
        // sends a later write inside it to root too.
        assert_eq!(
            runs_with_sudo(&[
                BatchChange {
                    creates: false,
                    creates_directory: false,
                    updates_directory: true,
                    directory_mode: 0o500,
                    parent_access: parent_access(true, false, false),
                    ..directory("/home/user/locked", false)
                },
                change("/home/user/locked/file", false, false),
            ]),
            vec![false, true]
        );
        // And one opened up again lets a write inside it that is refused
        // now run as the user.
        assert_eq!(
            runs_with_sudo(&[
                BatchChange {
                    creates: false,
                    creates_directory: false,
                    updates_directory: true,
                    directory_mode: 0o700,
                    parent_access: parent_access(true, false, false),
                    ..directory("/home/user/reopened", false)
                },
                change("/home/user/reopened/file", true, false),
            ]),
            vec![false, false]
        );
        // A directory created through sudo is no help.
        assert_eq!(
            runs_with_sudo(&[
                directory("/root-owned/new", true),
                change("/root-owned/new/file", true, false),
            ]),
            vec![true, true]
        );
    }

    /// Creating a directory below a missing one inside a planned directory
    /// needs write there: the prediction before the batch runs matches where
    /// apply, run as the user, stops for sudo.
    #[cfg(unix)]
    #[test]
    fn nested_directory_prediction_matches_apply() {
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        for (mode, sudo) in [(0o500, true), (0o700, false)] {
            let temp = tempfile::tempdir().unwrap();
            let top = temp.path().join("top");
            let create = |path: PathBuf, mode: u32| PrivilegedAction::CreateDirectory {
                path,
                owner: None,
                group: None,
                mode,
                replace: false,
                acl: None,
            };
            let plan = PrivilegedPlan {
                actions: vec![create(top.clone(), mode), create(top.join("a/b"), 0o755)],
            };
            let planned = [PlannedDirectory {
                path: top.clone(),
                mode,
                created: true,
            }];
            let predicted = plan.actions[1]
                .requires_preemptive_elevation_after(&planned)
                .unwrap();
            let pending = plan.apply_until_elevation_required().unwrap();
            // Let TempDir clean up even if an assertion below fails.
            fs::set_permissions(&top, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(predicted, sudo, "{mode:o}");
            assert_eq!(pending.actions.len(), usize::from(sudo), "{mode:o}");
            assert_eq!(top.join("a/b").is_dir(), !sudo, "{mode:o}");
        }
    }

    /// A directory the user may read but not search still tells whether an
    /// entry exists, which apply needs once an earlier change reopens it.
    #[cfg(unix)]
    #[test]
    fn unsearchable_directory_still_lists_its_entries() {
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("closed");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("present"), "").unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o600)).unwrap();
        let hidden = own_directory_entry(&directory.join("present"));
        let present = listed_in_parent(&directory.join("present"));
        // A lookup may ignore case, so another case counts as listed.
        let other_case = listed_in_parent(&directory.join("PRESENT"));
        let missing = listed_in_parent(&directory.join("missing"));
        let unicode = listed_in_parent(&directory.join("caf\u{e9}"));
        // Let TempDir clean up even if an assertion below fails.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(hidden.is_err_and(|error| is_permission_denied(&error)));
        assert_eq!(present, Some(true));
        assert_eq!(other_case, Some(true));
        assert_eq!(missing, Some(false));
        assert_eq!(unicode, None);
    }

    /// The helper is checked first when a change predicted to need sudo,
    /// even one that would only be refused once tried, follows a change made
    /// as the user, and not when it comes first.
    #[cfg(unix)]
    #[test]
    fn helper_is_checked_when_sudo_follows_user_changes() {
        let temp = tempfile::tempdir().unwrap();
        let remove = |name: &str| PrivilegedAction::RemoveFile {
            path: temp.path().join(name),
        };
        let plan = PrivilegedPlan {
            actions: vec![remove("mine"), remove("system")],
        };
        assert!(plan.needs_root_after_user_changes(&[false, true]).unwrap());
        assert!(!plan.needs_root_after_user_changes(&[true, true]).unwrap());
        assert!(!plan.needs_root_after_user_changes(&[false, false]).unwrap());
        assert!(!plan.needs_root_after_user_changes(&[]).unwrap());
    }

    /// Before anything runs, a write inside a directory the batch creates as
    /// the user depends only on the owner and group it declares, not on the
    /// root-owned directory above it now.
    #[cfg(unix)]
    #[test]
    fn preemptive_elevation_counts_directories_created_earlier() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let (owner, group) = current_owner_and_group();
        let directory = PathBuf::from("/mise-test-missing-directory");
        let planned = |mode: u32| PlannedDirectory {
            path: directory.clone(),
            mode,
            created: true,
        };
        let write = |owner: &str| PrivilegedAction::WriteFile {
            path: directory.join("file"),
            content: String::new(),
            owner: Some(owner.to_string()),
            group: Some(group.clone()),
            mode: 0o644,
            replace: false,
            acl: None,
        };
        assert!(write(&owner).requires_preemptive_elevation().unwrap());
        assert!(
            !write(&owner)
                .requires_preemptive_elevation_after(&[planned(0o755)])
                .unwrap()
        );
        assert!(
            write("root")
                .requires_preemptive_elevation_after(&[planned(0o755)])
                .unwrap()
        );
        for closed in [0o555, 0o300] {
            assert!(
                write(&owner)
                    .requires_preemptive_elevation_after(&[planned(closed)])
                    .unwrap(),
                "{closed:o}"
            );
        }
    }

    /// Plans mark the changes that follow a sudo change into its batch: all
    /// later ones for `mise bootstrap files apply`, only those in the same
    /// phase for `mise bootstrap`, which applies each phase on its own.
    #[cfg(unix)]
    #[test]
    fn plans_mark_changes_batched_after_a_sudo_change() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name).to_string_lossy().to_string();
        let mut root_directory = directory(&path("root-owned"), ManagedState::Present);
        root_directory.owner = Some("root".to_string());
        root_directory.phase = ManagedFilePhase::PrePackages;
        let mut same_phase = file(&path("same-phase"), ManagedState::Present);
        same_phase.phase = ManagedFilePhase::PrePackages;
        let mut later_phase = file(&path("later-phase"), ManagedState::Present);
        later_phase.phase = ManagedFilePhase::PostPackages;
        let mut files = vec![same_phase, later_phase];
        let mut directories = vec![root_directory];
        inspect_paths(&mut files, &mut directories).unwrap();
        // On their own, the files would be written as the user.
        assert!(!files[0].plan().unwrap().needs_sudo);
        assert!(!files[1].plan().unwrap().needs_sudo);

        let (file_plans, directory_plans) = plans(&files, &directories, ApplyBatches::One).unwrap();
        assert!(directory_plans[0].needs_sudo);
        assert!(file_plans[0].needs_sudo);
        assert!(file_plans[1].needs_sudo);

        let (file_plans, directory_plans) =
            plans(&files, &directories, ApplyBatches::PerPhase).unwrap();
        assert!(directory_plans[0].needs_sudo);
        assert!(file_plans[0].needs_sudo);
        assert!(!file_plans[1].needs_sudo);
    }

    #[cfg(unix)]
    #[test]
    fn atomically_writes_and_updates_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config");
        write_file(&path, b"first", None, None, 0o640, false).unwrap();
        write_file(&path, b"second", None, None, 0o600, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn recursive_removal_must_be_explicit() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("directory");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("child"), "content").unwrap();
        assert!(remove_directory(&directory, false).is_err());
        remove_directory(&directory, true).unwrap();
        assert!(!directory.exists());
    }

    #[test]
    fn type_replacement_must_be_explicit() {
        let mut present_file = file("/opt/example", ManagedState::Present);
        present_file.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::Directory,
            current: "directory".to_string(),
            metadata_matches: false,
            content_matches: None,
        });
        assert_eq!(present_file.plan().unwrap().action, ResourceAction::Unknown);
        present_file.replace = true;
        assert_eq!(present_file.plan().unwrap().action, ResourceAction::Update);

        let mut present_directory = directory("/opt/example", ManagedState::Present);
        present_directory.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::File,
            current: "file".to_string(),
            metadata_matches: false,
            content_matches: None,
        });
        assert_eq!(
            present_directory.plan().unwrap().action,
            ResourceAction::Unknown
        );
        present_directory.replace = true;
        assert_eq!(
            present_directory.plan().unwrap().action,
            ResourceAction::Update
        );

        let mut absent_file = file("/opt/example", ManagedState::Absent);
        absent_file.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::Directory,
            current: "directory".to_string(),
            metadata_matches: true,
            content_matches: None,
        });
        assert_eq!(absent_file.plan().unwrap().action, ResourceAction::Unknown);
        assert!(absent_file.operation().is_err());

        let mut absent_directory = directory("/opt/example", ManagedState::Absent);
        absent_directory.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::File,
            current: "file".to_string(),
            metadata_matches: true,
            content_matches: None,
        });
        assert_eq!(
            absent_directory.plan().unwrap().action,
            ResourceAction::Unknown
        );
        assert!(absent_directory.operation().is_err());
    }

    fn metadata_only(inspection: PathInspection) -> ManagedFileRequest {
        let mut request = file("/opt/example", ManagedState::Present);
        request.content = None;
        request.mode = Some(0o600);
        request.inspection = Some(inspection);
        request
    }

    #[test]
    fn metadata_only_files_compare_only_declared_metadata() {
        let unchanged = metadata_only(PathInspection::Present {
            kind: ManagedPathKind::File,
            current: "file mode 0600".to_string(),
            metadata_matches: true,
            content_matches: None,
        });
        assert_eq!(unchanged.plan().unwrap().action, ResourceAction::Noop);
        assert!(unchanged.operation().unwrap().is_none());

        let drifted = metadata_only(PathInspection::Present {
            kind: ManagedPathKind::File,
            current: "file mode 0644".to_string(),
            metadata_matches: false,
            content_matches: None,
        });
        let plan = drifted.plan().unwrap();
        assert_eq!(plan.action, ResourceAction::Update);
        // mode means nothing on Windows, where declaring it is an error
        let desired = if cfg!(windows) {
            "file (content unmanaged)"
        } else {
            "file mode 0600 (content unmanaged)"
        };
        assert_eq!(plan.desired, desired);
        let Some(PrivilegedAction::SetFileMetadata { mode, .. }) = drifted.operation().unwrap()
        else {
            panic!("expected a metadata-only update");
        };
        assert_eq!(mode, Some(0o600));

        // Nothing to create the file from: skipped, never created.
        let missing = metadata_only(PathInspection::Missing);
        assert!(missing.is_missing_metadata_only_target());
        assert_eq!(missing.plan().unwrap().action, ResourceAction::Noop);
        assert!(missing.operation().unwrap().is_none());

        for kind in [
            ManagedPathKind::Symlink,
            ManagedPathKind::Directory,
            ManagedPathKind::Other,
        ] {
            let wrong_type = metadata_only(PathInspection::Present {
                kind,
                current: "symlink".to_string(),
                metadata_matches: false,
                content_matches: None,
            });
            assert_eq!(wrong_type.plan().unwrap().action, ResourceAction::Unknown);
            let error = wrong_type.operation().unwrap_err().to_string();
            assert!(!error.contains("replace"), "unexpected error: {error}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn paths_that_differ_in_case_are_the_same() {
        let path = |path: &str| absolute_target(path).unwrap();
        assert_eq!(path(r"C:\mise-Case\Ä"), path("c:/MISE-case/ä"));
        assert_ne!(path(r"C:\mise-case\a"), path(r"C:\mise-case\b"));

        let mut removed = directory("/unused", ManagedState::Absent);
        removed.path = path(r"C:\mise-managed");
        let mut kept = file("/unused", ManagedState::Present);
        kept.path = path(r"C:\MISE-MANAGED\keep");
        let error = validate_requests(&[kept], &[removed]).unwrap_err();
        assert!(error.to_string().contains("cannot be present"), "{error}");
    }

    #[test]
    fn permission_keys_of_another_platform_are_refused() {
        let check = |mode, group, acl: Option<&Acl>| {
            validate_platform_permissions("files", Path::new("/opt/x"), mode, group, acl)
                .map_err(|error| error.to_string())
        };
        let acl = Acl::from([("Administrators".to_string(), AclAccess::Full)]);
        assert_eq!(check(false, false, None), Ok(()));
        assert!(check(false, false, Some(&Acl::new())).is_err());
        assert_eq!(check(false, false, Some(&acl)).is_ok(), cfg!(windows));
        assert_eq!(check(true, false, None).is_ok(), cfg!(unix));
        assert_eq!(check(false, true, None).is_ok(), cfg!(unix));
    }

    #[test]
    fn metadata_only_files_require_metadata_and_reject_writes() {
        let path = Path::new("/opt/example");
        let validate = |toml: &str| {
            let config = toml::from_str::<ManagedFileTomlConfig>(toml).unwrap();
            validate_metadata_only(path, &config)
        };
        assert!(validate(r#"mode = "0600""#).is_ok());
        assert!(validate(r#"owner = "root""#).is_ok());
        assert!(validate(r#"group = "root""#).is_ok());
        assert!(validate("").is_err());
        for invalid in ["template = true", "remove_empty = true", "replace = true"] {
            let error = validate(&format!("mode = \"0600\"\n{invalid}")).unwrap_err();
            let key = invalid.split(' ').next().unwrap();
            assert!(
                error
                    .to_string()
                    .contains(&format!("{key} requires source or content")),
                "unexpected error: {error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn sets_file_metadata_in_place() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config");
        fs::write(&path, "content").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        set_file_metadata(&path, None, None, Some(0o600)).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
        assert_eq!(metadata.ino(), inode);
        assert_eq!(fs::read_to_string(&path).unwrap(), "content");

        // The owner can change the mode of a file it cannot read, without
        // the privileged helper, on every Unix.
        if !nix::unistd::geteuid().is_root() {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            set_file_metadata(&path, None, None, Some(0o600)).unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                0o600
            );
            assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        }

        // An unmanaged mode is left alone.
        set_file_metadata(&path, None, None, None).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        // A symlink is refused rather than followed to its target.
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(set_file_metadata(&link, None, None, Some(0o644)).is_err());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        assert!(set_file_metadata(temp.path(), None, None, Some(0o700)).is_err());

        // The unreadable-file path refuses symlinks and directories too,
        // whichever way the parent was resolved.
        #[cfg(target_os = "linux")]
        {
            let unreadable = |path: &Path, strict: bool, mode| {
                let opener = if strict {
                    FileOpener::strict(path)?
                } else {
                    FileOpener::Path(path)
                };
                set_unreadable_file_metadata(&opener, path, None, None, Some(mode))
            };
            for strict in [true, false] {
                assert!(unreadable(&link, strict, 0o644).is_err());
                assert!(unreadable(temp.path(), strict, 0o700).is_err());
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                    0o600
                );
            }
            unreadable(&path, true, 0o640).unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                0o640
            );
        }
    }

    /// `[dotfiles]` and `[bootstrap.repos]` change a path by looking it up as
    /// written, so the walk that vets it for root resolves `..` the way that
    /// lookup does, and only root is held to the result.
    #[cfg(unix)]
    #[test]
    fn lookup_walk_refuses_untrusted_symlinks_as_root() {
        // Root-owned parents are trusted, so the refusal cannot be staged as
        // root in a temporary directory.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        fs::create_dir(outside.path().join("inner")).unwrap();
        fs::create_dir(temp.path().join("real")).unwrap();
        fs::write(temp.path().join("file"), "content").unwrap();
        let linked = temp.path().join("linked");
        std::os::unix::fs::symlink(outside.path().join("inner"), &linked).unwrap();
        let as_root = |path: &str| untrusted_parent_for(&temp.path().join(path), true).unwrap();
        let refused = Some(untrusted_parent_reason(&linked));

        assert_eq!(as_root("linked/config"), refused);
        assert_eq!(as_root("linked/nested/config"), refused);
        // Normalized first, this would be `config` beside the link, while the
        // lookup lands in the parent of the directory the link points to.
        assert_eq!(as_root("linked/../config"), refused);
        assert_eq!(as_root("real/../linked/config"), refused);
        assert_eq!(as_root("real/config"), None);
        assert_eq!(as_root("real/../config"), None);
        // The final component is left to the entry that names it; a
        // checkout asks about `<path>/.git` to cover it.
        assert_eq!(as_root("linked"), None);
        assert_eq!(as_root("linked/.git"), refused);
        // A lookup through these fails without the walk's help.
        assert_eq!(as_root("missing/nested/config"), None);
        assert_eq!(as_root("missing/../config"), None);
        assert_eq!(as_root("file/config"), None);
        assert_eq!(as_root("file/../config"), None);

        // Any other user follows the link.
        assert_eq!(
            untrusted_parent_for(&linked.join("config"), false).unwrap(),
            None
        );
        assert_eq!(
            untrusted_parent_as_root(&linked.join("config")).unwrap(),
            None
        );
        refuse_untrusted_parent_as_root(&linked.join("config")).unwrap();
    }

    /// Root resolves a file's parents without following a symlink someone
    /// else could have planted; any other user follows them like a normal
    /// lookup, since the change can only reach what that user can change.
    #[cfg(unix)]
    #[test]
    fn parent_symlinks_are_only_refused_when_running_as_root() {
        use std::os::unix::fs::PermissionsExt;

        // Root-owned parents are trusted, so the refusal cannot be staged as
        // root in a temporary directory.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        let target = outside.path().join("config");
        fs::write(&target, "content").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let linked_parent = temp.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &linked_parent).unwrap();
        let through_link = linked_parent.join("config");

        assert_eq!(
            untrusted_parent_symlink(&through_link).unwrap(),
            Some(linked_parent.clone())
        );
        assert_eq!(untrusted_parent_symlink(&target).unwrap(), None);

        // The strict walk used as root refuses the link, reading or not.
        let error = FileOpener::strict(&through_link).err().unwrap();
        assert!(
            untrusted_symlink(&error).is_some(),
            "unexpected error: {error:#}"
        );
        assert!(format!("{error:#}").contains("refusing to follow symlink"));
        assert_eq!(mode(&target), 0o644);

        // A user-level change follows it, on every Unix, even when the file
        // cannot be read, so it matches the plan's user-level `update`.
        set_file_metadata(&through_link, None, None, Some(0o600)).unwrap();
        assert_eq!(mode(&target), 0o600);
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
        let mut unreadable = metadata_only(PathInspection::Missing);
        unreadable.path = through_link.clone();
        unreadable.mode = Some(0o640);
        unreadable.inspection = Some(
            inspect_path(PrivilegedPathInspection {
                path: through_link.clone(),
                expected_content: None,
                owner: None,
                group: None,
                mode: unreadable.mode,
                check_metadata: true,
                check_parent_symlinks: true,
                directory: false,
                recursive: false,
                block: None,
                acl: None,
            })
            .unwrap(),
        );
        assert_eq!(unreadable.plan().unwrap().action, ResourceAction::Update);
        unreadable.operation().unwrap().unwrap().apply().unwrap();
        assert_eq!(mode(&target), 0o640);

        // Walking a parent needs only search permission on Linux, so a
        // directory its owner cannot list still resolves strictly.
        #[cfg(target_os = "linux")]
        {
            let unlisted = temp.path().join("unlisted");
            fs::create_dir(&unlisted).unwrap();
            let inside = unlisted.join("config");
            fs::write(&inside, "content").unwrap();
            fs::set_permissions(&unlisted, fs::Permissions::from_mode(0o311)).unwrap();
            let opened = FileOpener::strict(&inside).map(|_| ());
            fs::set_permissions(&unlisted, fs::Permissions::from_mode(0o755)).unwrap();
            opened.unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_no_follow_is_retried_with_privilege() {
        use nix::errno::Errno;

        for unsupported in [Errno::ENOTSUP, Errno::EOPNOTSUPP] {
            let mapped = unsupported_no_follow_as_permission_denied(unsupported);
            assert_eq!(mapped, Errno::EACCES);
            let report = Err::<(), _>(mapped).wrap_err("wrapped").unwrap_err();
            assert!(is_permission_denied(&report));
        }
        assert_eq!(
            unsupported_no_follow_as_permission_denied(Errno::ENOENT),
            Errno::ENOENT
        );
    }

    /// A temporary directory addressed by its resolved path. macOS keeps them
    /// under `/var`, a root-owned symlink to `/private/var` that the strict walk
    /// follows, so symlinks past it are reported by their resolved paths.
    #[cfg(unix)]
    struct ResolvedTempDir {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    #[cfg(unix)]
    impl ResolvedTempDir {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = fs::canonicalize(dir.path()).unwrap();
            Self { _dir: dir, path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    #[test]
    fn untrusted_parents_plan_as_unknown_and_refuse_to_apply() {
        let untrusted = || {
            Some(PathInspection::UntrustedParent {
                symlink: PathBuf::from("/home/user/linked"),
            })
        };
        let mut write = file("/home/user/linked/config", ManagedState::Present);
        write.inspection = untrusted();
        let mut remove = file("/home/user/linked/config", ManagedState::Absent);
        remove.inspection = untrusted();
        let mut metadata_only = metadata_only(PathInspection::Missing);
        metadata_only.inspection = untrusted();

        let crosses = if cfg!(windows) {
            "crosses link /home/user/linked, which another account can change"
        } else {
            "crosses symlink /home/user/linked, which root does not follow"
        };
        for (request, verb) in [
            (&write, "refusing to write file"),
            (&remove, "refusing to remove file"),
            (&metadata_only, "refusing to set permissions on"),
        ] {
            let plan = request.plan().unwrap();
            assert_eq!(plan.action, ResourceAction::Unknown);
            assert!(plan.current.contains(crosses), "{}", plan.current);
            let error = request.operation().unwrap_err().to_string();
            assert!(error.contains(verb), "{error}");
            assert!(error.contains("declare the resolved path"), "{error}");
        }

        for (state, verb) in [
            (ManagedState::Present, "refusing to create directory"),
            (ManagedState::Absent, "refusing to remove directory"),
        ] {
            let mut request = directory("/home/user/linked/dir", state);
            request.inspection = untrusted();
            assert_eq!(request.plan().unwrap().action, ResourceAction::Unknown);
            let error = request.operation().unwrap_err().to_string();
            assert!(error.contains(verb), "{error}");
            assert!(error.contains(crosses), "{error}");
            assert!(error.contains("declare the resolved path"), "{error}");
        }
    }

    /// Status and dry-run report an untrusted parent symlink only for a
    /// change apply would make as root, which is when apply refuses it.
    #[cfg(unix)]
    #[test]
    fn inspection_flags_untrusted_parents_only_for_changes_made_as_root() {
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let user = mise_util::unix_accounts::user_by_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap()
            .name;
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        let linked = temp.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &linked).unwrap();
        let existing = linked.join("existing");
        fs::write(&existing, "content").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();

        let inspect =
            |path: &Path, state: ManagedState, content: Option<&str>, owner: Option<&str>| {
                inspect_path(PrivilegedPathInspection {
                    path: path.to_path_buf(),
                    expected_content: content.map(str::to_string),
                    owner: owner.map(str::to_string),
                    group: None,
                    mode: Some(0o600),
                    check_metadata: state == ManagedState::Present,
                    check_parent_symlinks: true,
                    directory: false,
                    recursive: false,
                    block: None,
                    acl: None,
                })
                .unwrap()
            };
        let refused = |inspection: PathInspection| matches!(inspection, PathInspection::UntrustedParent { symlink } if symlink == linked);

        // Changes the user makes follow the link like any user-level path.
        assert!(!refused(inspect(
            &existing,
            ManagedState::Present,
            None,
            None
        )));
        assert!(!refused(inspect(
            &existing,
            ManagedState::Present,
            Some("new"),
            None
        )));
        assert!(!refused(inspect(
            &existing,
            ManagedState::Absent,
            None,
            None
        )));
        assert!(!refused(inspect(
            &linked.join("new"),
            ManagedState::Present,
            Some("new"),
            None
        )));

        // An owner only root can give is applied as root, which refuses the link.
        assert!(refused(inspect(
            &existing,
            ManagedState::Present,
            None,
            Some("root")
        )));
        assert!(refused(inspect(
            &existing,
            ManagedState::Present,
            Some("new"),
            Some("root")
        )));
        assert!(refused(inspect(
            &linked.join("new"),
            ManagedState::Present,
            Some("new"),
            Some("root")
        )));
        // The user's own name, on the user's own file, is applied as the user.
        assert!(!refused(inspect(
            &existing,
            ManagedState::Present,
            Some("new"),
            Some(&user)
        )));
        assert!(!refused(inspect(
            &linked.join("new"),
            ManagedState::Present,
            Some("new"),
            Some(&user)
        )));

        // A file already as declared needs no change, so nothing runs as root.
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            inspect(
                &existing,
                ManagedState::Present,
                Some("content"),
                Some(&user)
            ),
            PathInspection::Present {
                metadata_matches: true,
                content_matches: Some(true),
                ..
            }
        ));

        // An unreadable file the user can replace is rewritten as the user,
        // not inspected by root, which would only refuse the link.
        let unreadable = linked.join("unreadable");
        fs::write(&unreadable, "old").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let inspection = inspect(&unreadable, ManagedState::Present, Some("new"), None);
        assert!(
            matches!(
                inspection,
                PathInspection::Present {
                    kind: ManagedPathKind::File,
                    content_matches: None,
                    ..
                }
            ),
            "{inspection:?}"
        );
        let mut write = file(unreadable.to_str().unwrap(), ManagedState::Present);
        write.content = Some("new".to_string());
        write.inspection = Some(inspection);
        assert_eq!(write.plan().unwrap().action, ResourceAction::Update);
        write.operation().unwrap().unwrap().apply().unwrap();
        assert_eq!(
            fs::read_to_string(outside.path().join("unreadable")).unwrap(),
            "new"
        );
        // An owner only root can give is still applied, and so inspected, by
        // root.
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let error = inspect_path(PrivilegedPathInspection {
            path: unreadable.clone(),
            expected_content: Some("new".to_string()),
            owner: Some("root".to_string()),
            group: None,
            mode: Some(0o600),
            check_metadata: true,
            check_parent_symlinks: true,
            directory: false,
            recursive: false,
            block: None,
            acl: None,
        })
        .unwrap_err();
        assert!(is_permission_denied(&error), "{error:#}");
        fs::remove_file(&unreadable).unwrap();

        // A directory the user cannot modify sends writes and removals to root.
        // The mode is left drifted so the permissions-only change is pending.
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let removal = inspect(&existing, ManagedState::Absent, None, None);
        let write = inspect(&existing, ManagedState::Present, Some("new"), None);
        let mode_change = inspect(&existing, ManagedState::Present, None, None);
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(refused(removal));
        assert!(refused(write));
        // Only the file's owner matters for a permissions-only change.
        assert!(
            matches!(
                mode_change,
                PathInspection::Present {
                    metadata_matches: false,
                    ..
                }
            ),
            "{mode_change:?}"
        );
    }

    /// As root, writes, removals, and inspection resolve the parent without
    /// following a symlink another user could have planted, and act relative
    /// to it. The strict functions are called directly, since root-owned
    /// parents are trusted and the refusal cannot be staged as root here.
    #[cfg(unix)]
    #[test]
    fn strict_file_operations_refuse_untrusted_parent_symlinks() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        let target = outside.path().join("config");
        fs::write(&target, "original").unwrap();
        let linked = temp.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &linked).unwrap();
        let through_link = linked.join("config");
        let entries = |path: &Path| {
            let mut names = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let assert_refused = |error: jdx_err::Report| {
            assert_eq!(
                untrusted_symlink(&error),
                Some(linked.as_path()),
                "unexpected error: {error:#}"
            );
        };

        assert_refused(
            write_file_strictly(&through_link, b"redirected", None, None, 0o644, false)
                .unwrap_err(),
        );
        assert_refused(remove_file_strictly(&through_link).unwrap_err());
        let inspection = inspect_path_strictly(
            &PrivilegedPathInspection {
                path: through_link.clone(),
                expected_content: Some("original".to_string()),
                owner: None,
                group: None,
                mode: None,
                check_metadata: true,
                check_parent_symlinks: true,
                directory: false,
                recursive: false,
                block: None,
                acl: None,
            },
            &through_link,
        )
        .unwrap();
        assert!(matches!(
            inspection,
            PathInspection::UntrustedParent { symlink } if symlink == linked
        ));
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        assert_eq!(entries(outside.path()), vec!["config"]);

        // The by-path versions a user-level change uses follow the link.
        write_file(&through_link, b"followed", None, None, 0o644, false).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "followed");
        remove_file(&through_link).unwrap();
        assert!(!target.exists());
    }

    /// The strict write, removal, and inspection behave like their by-path
    /// versions when no untrusted symlink is in the way.
    #[cfg(unix)]
    #[test]
    fn strict_file_operations_match_the_by_path_versions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = ResolvedTempDir::new();
        let path = temp.path().join("config");
        let inspect = |content: &str| {
            inspect_path_strictly(
                &PrivilegedPathInspection {
                    path: path.clone(),
                    expected_content: Some(content.to_string()),
                    owner: None,
                    group: None,
                    mode: Some(0o640),
                    check_metadata: true,
                    check_parent_symlinks: true,
                    directory: false,
                    recursive: false,
                    block: None,
                    acl: None,
                },
                &path,
            )
            .unwrap()
        };
        assert!(matches!(inspect("first"), PathInspection::Missing));
        assert!(matches!(
            inspect_path_strictly(
                &PrivilegedPathInspection {
                    path: temp.path().join("missing/config"),
                    expected_content: None,
                    owner: None,
                    group: None,
                    mode: None,
                    check_metadata: false,
                    check_parent_symlinks: true,
                    directory: false,
                    recursive: false,
                    block: None,
                    acl: None,
                },
                &temp.path().join("missing/config"),
            )
            .unwrap(),
            PathInspection::Missing
        ));

        write_file_strictly(&path, b"first", None, None, 0o640, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert!(matches!(
            inspect("first"),
            PathInspection::Present {
                kind: ManagedPathKind::File,
                metadata_matches: true,
                content_matches: Some(true),
                ..
            }
        ));
        assert!(matches!(
            inspect("second"),
            PathInspection::Present {
                content_matches: Some(false),
                ..
            }
        ));

        // Updates replace the file atomically through a new inode.
        let inode = fs::metadata(&path).unwrap().ino();
        write_file_strictly(&path, b"second", None, None, 0o600, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        assert_ne!(fs::metadata(&path).unwrap().ino(), inode);
        assert!(matches!(
            inspect("second"),
            PathInspection::Present {
                metadata_matches: false,
                ..
            }
        ));

        // Other entry types need replace, and a directory must be empty.
        let directory = temp.path().join("directory");
        fs::create_dir(&directory).unwrap();
        let error = write_file_strictly(&directory, b"file", None, None, 0o644, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("refusing to replace non-file path"),
            "{error}"
        );
        fs::write(directory.join("child"), "").unwrap();
        let error = write_file_strictly(&directory, b"file", None, None, 0o644, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("non-empty directory"), "{error}");
        fs::remove_file(directory.join("child")).unwrap();
        write_file_strictly(&directory, b"file", None, None, 0o644, true).unwrap();
        assert_eq!(fs::read_to_string(&directory).unwrap(), "file");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        write_file_strictly(&link, b"replaced", None, None, 0o644, true).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");

        // Failed writes leave no temporary files behind.
        let mut names = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, vec!["config", "directory", "link"]);

        // A parent that is missing or not a directory fails the write.
        assert!(
            write_file_strictly(
                &temp.path().join("missing/config"),
                b"",
                None,
                None,
                0o644,
                false
            )
            .is_err()
        );
        assert!(write_file_strictly(&path.join("child"), b"", None, None, 0o644, false).is_err());

        let sub = temp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let error = remove_file_strictly(&sub).unwrap_err().to_string();
        assert!(error.contains("refusing to remove directory"), "{error}");
        remove_file_strictly(&link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(path.exists(), "removing a symlink must not follow it");
        remove_file_strictly(&path).unwrap();
        assert!(!path.exists());
        remove_file_strictly(&path).unwrap();
        remove_file_strictly(&temp.path().join("missing/config")).unwrap();
    }

    #[cfg(unix)]
    fn directory_inspection(
        path: &Path,
        state: ManagedState,
        recursive: bool,
        mode: u32,
    ) -> PrivilegedPathInspection {
        PrivilegedPathInspection {
            path: path.to_path_buf(),
            expected_content: None,
            owner: None,
            group: None,
            mode: Some(mode),
            check_metadata: state == ManagedState::Present,
            check_parent_symlinks: true,
            directory: true,
            recursive,
            block: None,
            acl: None,
        }
    }

    #[cfg(unix)]
    fn sorted_entries(path: &Path) -> Vec<std::ffi::OsString> {
        let mut names = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    /// As root, directory creation, replacement, removal, and inspection
    /// resolve the parent without following a symlink another user could have
    /// planted. The strict functions are called directly, since root-owned
    /// parents are trusted and the refusal cannot be staged as root here.
    #[cfg(unix)]
    #[test]
    fn strict_directory_operations_refuse_untrusted_parent_symlinks() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        fs::create_dir(outside.path().join("existing")).unwrap();
        fs::write(outside.path().join("existing/child"), "kept").unwrap();
        fs::write(outside.path().join("file"), "kept").unwrap();
        let linked = temp.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &linked).unwrap();
        let assert_refused = |error: jdx_err::Report| {
            assert_eq!(
                untrusted_symlink(&error),
                Some(linked.as_path()),
                "unexpected error: {error:#}"
            );
        };

        assert_refused(
            create_directory_strictly(&linked.join("new"), None, None, 0o755, false).unwrap_err(),
        );
        assert_refused(
            create_directory_strictly(&linked.join("file"), None, None, 0o755, true).unwrap_err(),
        );
        assert_refused(remove_directory_strictly(&linked.join("existing"), false).unwrap_err());
        assert_refused(remove_directory_strictly(&linked.join("existing"), true).unwrap_err());
        for (path, state) in [
            (linked.join("existing"), ManagedState::Absent),
            (linked.join("new"), ManagedState::Present),
        ] {
            let inspection =
                inspect_path_strictly(&directory_inspection(&path, state, true, 0o755), &path)
                    .unwrap();
            assert!(
                matches!(&inspection, PathInspection::UntrustedParent { symlink } if *symlink == linked),
                "{inspection:?}"
            );
        }
        assert_eq!(sorted_entries(outside.path()), vec!["existing", "file"]);
        assert_eq!(
            fs::read_to_string(outside.path().join("existing/child")).unwrap(),
            "kept"
        );
        assert_eq!(
            fs::read_to_string(outside.path().join("file")).unwrap(),
            "kept"
        );

        // The by-path removal a user-level change uses follows the link.
        remove_directory(&linked.join("existing"), true).unwrap();
        assert!(!outside.path().join("existing").exists());
    }

    /// The strict directory creation, removal, and inspection behave like
    /// their by-path versions when no untrusted symlink is in the way, and a
    /// recursive removal never follows a symlink inside the tree.
    #[cfg(unix)]
    #[test]
    fn strict_directory_operations_match_the_by_path_versions() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        fs::write(outside.path().join("keep"), "kept").unwrap();
        let inspect = |path: &Path, state: ManagedState| {
            inspect_path_strictly(&directory_inspection(path, state, false, 0o750), path).unwrap()
        };

        // Missing parents are created, and the mode applies to the directory.
        let nested = temp.path().join("a/b");
        assert!(matches!(
            inspect(&nested, ManagedState::Present),
            PathInspection::Missing
        ));
        create_directory_strictly(&nested, None, None, 0o750, false).unwrap();
        assert_eq!(mode(&nested), 0o750);
        assert!(matches!(
            inspect(&nested, ManagedState::Present),
            PathInspection::Present {
                kind: ManagedPathKind::Directory,
                metadata_matches: true,
                ..
            }
        ));
        create_directory_strictly(&nested, None, None, 0o700, false).unwrap();
        assert_eq!(mode(&nested), 0o700);

        // Other entry types need replace; a symlink is replaced, not followed.
        let file = temp.path().join("file");
        fs::write(&file, "").unwrap();
        let error = create_directory_strictly(&file, None, None, 0o755, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("refusing to replace non-directory path"),
            "{error}"
        );
        create_directory_strictly(&file, None, None, 0o755, true).unwrap();
        assert!(file.is_dir());
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        create_directory_strictly(&link, None, None, 0o755, true).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_dir());
        assert_eq!(sorted_entries(outside.path()), vec!["keep"]);

        // Removal skips missing paths and refuses other entry types.
        remove_directory_strictly(&temp.path().join("missing"), false).unwrap();
        remove_directory_strictly(&temp.path().join("missing/child"), true).unwrap();
        let regular = temp.path().join("regular");
        fs::write(&regular, "").unwrap();
        let error = remove_directory_strictly(&regular, true)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("refusing to remove non-directory path"),
            "{error}"
        );
        let dir_link = temp.path().join("dir-link");
        std::os::unix::fs::symlink(outside.path(), &dir_link).unwrap();
        let error = remove_directory_strictly(&dir_link, true)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("refusing to remove non-directory path"),
            "{error}"
        );
        assert!(matches!(
            inspect(&dir_link, ManagedState::Absent),
            PathInspection::Present {
                kind: ManagedPathKind::Symlink,
                ..
            }
        ));

        // A non-empty directory needs recursive, which removes symlinks
        // inside the tree without following them.
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("inner")).unwrap();
        fs::write(tree.join("inner/file"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.join("inner/dir-link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("keep"), tree.join("file-link")).unwrap();
        // A socket shares the directory bit in its mode, but is unlinked.
        let _socket = std::os::unix::net::UnixListener::bind(tree.join("inner/socket")).unwrap();
        let error = format!("{:#}", remove_directory_strictly(&tree, false).unwrap_err());
        assert!(error.contains("Directory not empty"), "{error}");
        assert!(tree.join("inner/file").exists());
        remove_directory_strictly(&tree, true).unwrap();
        assert!(!tree.exists());
        assert_eq!(sorted_entries(outside.path()), vec!["keep"]);
        assert_eq!(
            fs::read_to_string(outside.path().join("keep")).unwrap(),
            "kept"
        );
        remove_directory_strictly(&nested, false).unwrap();
        assert!(!nested.exists());
        assert!(matches!(
            inspect(&nested, ManagedState::Absent),
            PathInspection::Missing
        ));
    }

    /// Status and dry-run report an untrusted parent symlink for a directory
    /// change that resolves its path strictly: creating a directory or
    /// changing its metadata walks it strictly as any user, and a recursive
    /// removal runs as root.
    #[cfg(unix)]
    #[test]
    fn directory_inspection_flags_untrusted_parents_for_strict_changes() {
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            return;
        }
        let temp = ResolvedTempDir::new();
        let outside = ResolvedTempDir::new();
        let linked = temp.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &linked).unwrap();
        let existing = linked.join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        let inspect = |path: &Path, state: ManagedState, recursive: bool, mode: u32| {
            inspect_path(directory_inspection(path, state, recursive, mode)).unwrap()
        };
        let refused = |inspection: PathInspection| matches!(inspection, PathInspection::UntrustedParent { symlink } if symlink == linked);

        // Nothing to change, or a single rmdir the user makes by path.
        assert!(!refused(inspect(
            &existing,
            ManagedState::Present,
            false,
            0o755
        )));
        assert!(!refused(inspect(
            &existing,
            ManagedState::Absent,
            false,
            0o755
        )));
        assert!(!refused(inspect(
            &linked.join("missing"),
            ManagedState::Absent,
            true,
            0o755
        )));

        // Creating, updating, and recursively removing resolve strictly.
        assert!(refused(inspect(
            &linked.join("new"),
            ManagedState::Present,
            false,
            0o755
        )));
        assert!(refused(inspect(
            &existing,
            ManagedState::Present,
            false,
            0o700
        )));
        assert!(refused(inspect(
            &existing,
            ManagedState::Absent,
            true,
            0o755
        )));

        // A parent the user cannot modify sends a single rmdir to root.
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let removal = inspect(&existing, ManagedState::Absent, false, 0o755);
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(refused(removal));
    }

    #[test]
    fn metadata_only_changes_round_trip_through_the_privileged_helper() {
        let plan = PrivilegedPlan {
            actions: vec![PrivilegedAction::SetFileMetadata {
                path: PathBuf::from("/etc/example"),
                owner: Some("root".to_string()),
                group: None,
                mode: None,
                acl: None,
            }],
        };
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["actions"][0]["type"], "set_file_metadata");
        let parsed: PrivilegedPlan = serde_json::from_value(json).unwrap();
        let action = &parsed.actions[0];
        assert!(matches!(
            action,
            PrivilegedAction::SetFileMetadata { owner: Some(owner), mode: None, .. } if owner == "root"
        ));
        // Ownership changes are sent to the helper without a first attempt.
        #[cfg(unix)]
        assert!(action.requires_preemptive_elevation().unwrap());
        assert_eq!(action.description(), "set permissions on file /etc/example");
    }

    #[test]
    fn only_actionable_file_changes_notify_services() {
        let mut changed = file("/opt/changed", ManagedState::Present);
        changed.notify.push("example".to_string());
        changed.inspection = Some(PathInspection::Missing);

        let mut unsafe_change = file("/opt/unsafe", ManagedState::Present);
        unsafe_change.notify.push("ignored".to_string());
        unsafe_change.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::Directory,
            current: "directory".to_string(),
            metadata_matches: false,
            content_matches: None,
        });

        let notifications = pending_notifications(&[changed, unsafe_change], &[]).unwrap();
        assert!(notifications.contains("example"));
        assert!(!notifications.contains("ignored"));
    }

    #[cfg(unix)]
    #[test]
    fn what_a_directory_replaces_is_missing_below_it() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let (real, top) = (temp.path().join("real"), temp.path().join("top"));
        fs::create_dir_all(real.join("directory")).unwrap();
        fs::write(real.join("file"), "content").unwrap();
        fs::set_permissions(real.join("file"), fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, &top).unwrap();

        let path = |name: &str| top.join(name).to_string_lossy().into_owned();
        let mut files = [
            file(&path("file"), ManagedState::Present),
            file(&path("absent"), ManagedState::Absent),
        ];
        let mut directories = [
            directory(&top.to_string_lossy(), ManagedState::Present),
            directory(&path("directory"), ManagedState::Present),
        ];
        for (replace, action) in [
            (false, ResourceAction::Noop),
            (true, ResourceAction::Create),
        ] {
            directories[0].replace = replace;
            inspect_requests(&mut files, &mut directories).unwrap();
            assert_eq!(files[0].plan().unwrap().action, action);
            assert_eq!(directories[1].plan().unwrap().action, action);
            assert_eq!(files[1].plan().unwrap().action, ResourceAction::Noop);
        }

        // Nothing can be looked up below a file, which it may replace too.
        fs::remove_file(&top).unwrap();
        fs::write(&top, "").unwrap();
        let me = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap()
            .name;
        files[0].owner = Some(me.clone());
        directories[1].owner = Some(me);
        // The order in the config does not matter.
        directories.reverse();
        inspect_requests(&mut files, &mut directories).unwrap();
        assert_eq!(files[0].plan().unwrap().action, ResourceAction::Create);
        assert_eq!(files[1].plan().unwrap().action, ResourceAction::Noop);
        assert_eq!(
            directories[0].plan().unwrap().action,
            ResourceAction::Create
        );
        assert_eq!(
            directories[1].plan().unwrap().action,
            ResourceAction::Update
        );
        apply_labeled(&files, &directories, "files", &[], true, true, false).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notifications_are_recorded_before_the_file_is_written() {
        let temp = tempfile::tempdir().unwrap();
        let record = temp.path().join("state").join("pending.toml");
        crate::pending_reloads::TEST_PATH.set(Some(record.clone()));
        let path = temp.path().join("app.conf");
        let mut request = file(path.to_str().unwrap(), ManagedState::Present);
        request.notify.push("app".to_string());
        let mut files = vec![request];
        inspect_requests(&mut files, &mut []).unwrap();

        // a dry run changes nothing, so it records nothing
        apply_labeled(&files, &[], "files", &[], true, true, false).unwrap();
        assert!(!record.exists());

        let report = apply_labeled(&files, &[], "files", &[], false, true, false).unwrap();
        assert!(report.notified_services.contains("app"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "content");

        // The run stops here, before its services stage. The next one finds
        // the file already matching, so it has nothing to notify...
        inspect_requests(&mut files, &mut []).unwrap();
        let notifications = pending_notifications(&files, &[]).unwrap();
        assert!(!notifications.contains("app"));
        // ...and its services stage replays the reload from the record.
        let replayed = crate::pending_reloads::with_recorded(&record, &notifications);
        assert!(replayed.contains("app"));
        crate::pending_reloads::TEST_PATH.set(None);
    }

    #[cfg(unix)]
    #[test]
    fn replaces_wrong_types_and_creates_missing_parents() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("file");
        fs::create_dir(&file_path).unwrap();
        assert!(write_file(&file_path, b"content", None, None, 0o600, false).is_err());
        write_file(&file_path, b"content", None, None, 0o600, true).unwrap();
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "content");

        let directory_path = temp.path().join("directory");
        fs::write(&directory_path, "content").unwrap();
        assert!(create_directory(&directory_path, None, None, 0o700, false).is_err());
        create_directory(&directory_path, None, None, 0o700, true).unwrap();
        assert!(directory_path.is_dir());

        let undeclared_parent = temp.path().join("undeclared");
        let nested = undeclared_parent.join("nested");
        create_directory(&nested, None, None, 0o700, false).unwrap();
        assert!(undeclared_parent.is_dir());
        assert!(nested.is_dir());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(nested).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let blocking_file = temp.path().join("blocking-file");
        fs::write(&blocking_file, "content").unwrap();
        let blocked = blocking_file.join("nested");
        let error = create_directory(&blocked, None, None, 0o755, false).unwrap_err();
        assert!(
            format!("{error:#}")
                .contains(&format!("failed to create directory {}", blocked.display())),
            "unexpected error: {error:#}"
        );

        // Root-owned parents are trusted, so symlink traversal is permitted.
        if !nix::unistd::geteuid().is_root() {
            let external = tempfile::tempdir().unwrap();
            let symlink_parent = temp.path().join("symlink-parent");
            std::os::unix::fs::symlink(external.path(), &symlink_parent).unwrap();
            let escaped = symlink_parent.join("nested");
            let error = create_directory(&escaped, None, None, 0o755, false).unwrap_err();
            assert!(
                format!("{error:#}").contains("refusing to follow symlink"),
                "unexpected error: {error:#}"
            );
            assert!(!external.path().join("nested").exists());
        }
    }

    #[test]
    fn rejects_a_path_declared_as_both_file_and_directory() {
        assert!(
            validate_requests(
                &[file("/opt/example", ManagedState::Present)],
                &[directory("/opt/example", ManagedState::Present)],
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_present_resources_below_an_absent_managed_ancestor() {
        assert!(
            validate_requests(
                &[file("/opt/example/nested/config", ManagedState::Present)],
                &[directory("/opt/example", ManagedState::Absent)],
            )
            .is_err()
        );
        assert!(
            validate_requests(
                &[],
                &[
                    directory("/opt/example", ManagedState::Absent),
                    directory("/opt/example/nested", ManagedState::Present),
                ],
            )
            .is_err()
        );
    }

    fn remove_empty_request(toml: &str, config: &Config) -> Result<ManagedFileRequest> {
        ManagedFileRequest::from_toml(
            config,
            PathBuf::from("/opt/example/config"),
            toml::from_str(toml).unwrap(),
            Path::new("/"),
            file("/opt/example/config", ManagedState::Present).origin,
            &super::super::secrets::SecretValues::default(),
        )
    }

    #[tokio::test]
    async fn remove_empty_turns_a_blank_render_into_a_removal() {
        let config = crate::host::config().await.unwrap();
        for content in ["", " \n\t\n"] {
            let request = remove_empty_request(
                &format!("template = true\nremove_empty = true\ncontent = {content:?}"),
                &config,
            )
            .unwrap();
            assert_eq!(request.state, ManagedState::Absent);
            assert!(request.rendered_empty());
            assert_eq!(request.content, None);
        }

        let request = remove_empty_request(
            "template = true\nremove_empty = true\ncontent = \"{% if false %}x{% endif %}\"",
            &config,
        )
        .unwrap();
        assert_eq!(request.state, ManagedState::Absent);

        let request = remove_empty_request(
            "template = true\nremove_empty = true\ncontent = \" kept \"",
            &config,
        )
        .unwrap();
        assert_eq!(request.state, ManagedState::Present);
        assert_eq!(request.content.as_deref(), Some(" kept "));

        // Without remove_empty an empty render is ordinary empty content.
        let request = remove_empty_request("template = true\ncontent = \"\"", &config).unwrap();
        assert_eq!(request.state, ManagedState::Present);
        assert_eq!(request.content.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn remove_empty_requires_a_present_template() {
        let config = crate::host::config().await.unwrap();
        let error = remove_empty_request("remove_empty = true\ncontent = \"\"", &config)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("remove_empty requires template = true"),
            "{error}"
        );
        let error = remove_empty_request(
            "template = true\nremove_empty = true\nstate = \"absent\"",
            &config,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("remove_empty applies only to present files"),
            "{error}"
        );
    }

    #[test]
    fn rendered_empty_files_plan_and_notify_as_removals() {
        let mut removed = file("/opt/example/config", ManagedState::Absent);
        removed.rendered_empty = true;
        removed.notify.push("example".to_string());
        removed.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::File,
            current: "file".to_string(),
            metadata_matches: true,
            content_matches: None,
        });
        let plan = removed.plan().unwrap();
        assert_eq!(plan.action, ResourceAction::Remove);
        assert_eq!(plan.desired, "absent (template rendered empty)");
        assert!(matches!(
            removed.operation().unwrap(),
            Some(PrivilegedAction::RemoveFile { .. })
        ));
        assert!(
            pending_notifications(&[removed.clone()], &[])
                .unwrap()
                .contains("example")
        );

        removed.inspection = Some(PathInspection::Missing);
        assert_eq!(removed.plan().unwrap().action, ResourceAction::Noop);

        // A directory at the target is refused, as for any absent file.
        removed.inspection = Some(PathInspection::Present {
            kind: ManagedPathKind::Directory,
            current: "directory".to_string(),
            metadata_matches: false,
            content_matches: None,
        });
        assert_eq!(removed.plan().unwrap().action, ResourceAction::Unknown);
        assert!(removed.operation().is_err());
    }

    #[test]
    fn rendered_empty_files_keep_their_declared_structure_rules() {
        let mut removed = file("/opt/example/nested/config", ManagedState::Absent);
        removed.rendered_empty = true;
        assert!(
            validate_requests(
                &[removed.clone()],
                &[directory("/opt/example", ManagedState::Absent)],
            )
            .is_err()
        );

        let mut parent = directory("/opt/example", ManagedState::Present);
        removed.phase = ManagedFilePhase::PrePackages;
        assert!(validate_requests(&[removed.clone()], &[parent.clone()]).is_err());
        parent.phase = ManagedFilePhase::PrePackages;
        assert!(validate_requests(&[removed], &[parent]).is_ok());
    }

    #[test]
    fn clears_only_ignored_account_principals() {
        let mut files = vec![file("/opt/example/config", ManagedState::Present)];
        files[0].owner = Some("service-user".to_string());
        files[0].group = Some("local-group".to_string());
        let mut directories = vec![directory("/opt/example", ManagedState::Present)];
        directories[0].owner = Some("local-user".to_string());
        directories[0].group = Some("service-group".to_string());

        clear_ignored_principals(
            &mut files,
            &mut directories,
            &std::collections::HashSet::from(["service-user".to_string()]),
            &std::collections::HashSet::from(["service-group".to_string()]),
        );

        assert_eq!(files[0].owner, None);
        assert_eq!(files[0].group.as_deref(), Some("local-group"));
        assert_eq!(directories[0].owner.as_deref(), Some("local-user"));
        assert_eq!(directories[0].group, None);
    }

    #[cfg(unix)]
    #[test]
    fn numeric_owner_and_group_are_ids() {
        assert!(is_numeric_id("450"));
        assert!(!is_numeric_id(""));
        assert!(!is_numeric_id("+450"));
        assert!(!is_numeric_id("-1"));
        assert!(!is_numeric_id("mise-ci"));
        assert_eq!(numeric_id("450"), Some(450));
        assert_eq!(numeric_id("0"), Some(0));
        assert_eq!(numeric_id("99999999999"), None);
        assert_eq!(numeric_id("4294967295"), None);
        // Reserved or out-of-range digits are never looked up as a name.
        assert_eq!(lookup_user("4294967295").unwrap(), None);
        assert_eq!(lookup_group("4294967295").unwrap(), None);
        assert_eq!(lookup_user("99999999999").unwrap(), None);
        // An unused ID needs no account to name it.
        assert_eq!(lookup_user("4294967000").unwrap(), Some(4294967000));
        assert_eq!(lookup_group("4294967000").unwrap(), Some(4294967000));

        let mut files = vec![file("/opt/example/config", ManagedState::Present)];
        files[0].owner = Some("4294967000".to_string());
        files[0].group = Some("4294967000".to_string());
        assert!(validate_principals(&files, &[], None, false).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn missing_principals_fail_or_warn_by_step() {
        let owner = format!("mise-missing-owner-{}", std::process::id());
        let group = format!("mise-missing-group-{}", std::process::id());
        let mut files = vec![file("/opt/example/config", ManagedState::Present)];
        files[0].owner = Some(owner.clone());
        let mut directories = vec![directory("/opt/example", ManagedState::Present)];
        directories[0].group = Some(group.clone());

        let missing = missing_principals(&files, &directories, None, false).unwrap();
        assert_eq!(
            missing,
            vec![
                format!(
                    "user '{owner}' does not exist; managed file /opt/example/config names it as its owner"
                ),
                format!(
                    "group '{group}' does not exist; managed directory /opt/example names it as its group"
                ),
            ]
        );
        let error = check_principals(&files, &directories, None, false, MissingPrincipals::Fail)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("user '{owner}' does not exist"))
        );
        assert!(
            check_principals(
                &files,
                &directories,
                None,
                false,
                MissingPrincipals::MayBeCreatedEarlier,
            )
            .is_ok()
        );

        // An entry that is being removed does not need its owner.
        files[0].state = ManagedState::Absent;
        directories[0].state = ManagedState::Absent;
        assert!(validate_principals(&files, &directories, None, false).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn reserved_numeric_ids_fail_before_any_change() {
        let temp = tempfile::tempdir().unwrap();
        for id in ["4294967295", "99999999999"] {
            for (owner, group) in [(Some(id), None), (None, Some(id))] {
                // An earlier step can create a missing name, but never make an
                // unusable number usable, so even a dry run fails.
                for missing in [
                    MissingPrincipals::Fail,
                    MissingPrincipals::MayBeCreatedEarlier,
                ] {
                    let directory_path = temp.path().join("dir");
                    let file_path = directory_path.join("file");
                    let mut directory =
                        directory(directory_path.to_str().unwrap(), ManagedState::Present);
                    let mut file = file(file_path.to_str().unwrap(), ManagedState::Present);
                    file.owner = owner.map(str::to_string);
                    file.group = group.map(str::to_string);
                    directory.mode = 0o755;
                    let error = apply_with_accounts(
                        &[file],
                        &[directory],
                        None,
                        false,
                        missing,
                        ApplyMode::Apply,
                        true,
                    )
                    .unwrap_err();
                    assert!(error.to_string().contains("is not a usable"), "{error}");
                    assert!(!directory_path.exists());
                }
            }
        }
    }
    #[cfg(unix)]
    #[test]
    fn launchd_accounts_need_names_not_numeric_ids() {
        let error = validate_user("LaunchDaemon 'x' runs as user", "0", None, false).unwrap_err();
        assert!(error.to_string().contains("numeric ID"), "{error}");
        let error = validate_group("LaunchDaemon 'x' runs as group", "0", None, false).unwrap_err();
        assert!(error.to_string().contains("numeric ID"), "{error}");
    }
}
