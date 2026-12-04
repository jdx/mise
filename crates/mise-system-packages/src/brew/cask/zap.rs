//! The part of a cask's `zap` stanza that `bootstrap packages prune --zap` runs.
//!
//! Only the file directives (`delete`, `trash` and `rmdir`) are supported, on
//! paths inside the user's home directory and without sudo. Directives that run
//! code or touch the system are reported and left alone. The stanza is the one
//! recorded in the receipt at install time, never the current definition.

use super::*;

/// A cask's `zap` stanza as recorded in its receipt.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct CaskZapRecord {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) delete: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) trash: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) rmdir: Vec<String>,
    /// Names of the directives mise does not run
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) unsupported: Vec<String>,
}

impl CaskZapRecord {
    pub(super) fn from_cask(cask: &Cask) -> Self {
        let mut record = Self::default();
        let mut unsupported = BTreeSet::new();
        let directives = cask
            .artifacts
            .iter()
            .filter_map(|artifact| artifact.get("zap"))
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(Value::as_object)
            .flatten();
        for (name, value) in directives {
            let paths = match name.as_str() {
                "delete" => &mut record.delete,
                "trash" => &mut record.trash,
                "rmdir" => &mut record.rmdir,
                _ => {
                    unsupported.insert(name.clone());
                    continue;
                }
            };
            let values = match value {
                Value::Array(values) => values.iter().collect(),
                value => vec![value],
            };
            for value in values {
                match value.as_str() {
                    Some(path) => paths.push(path.to_string()),
                    None => {
                        unsupported.insert(name.clone());
                    }
                }
            }
        }
        record.unsupported = unsupported.into_iter().collect();
        record
    }

    fn removal_patterns(&self) -> impl Iterator<Item = &String> {
        self.delete.iter().chain(&self.trash)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaskZapKind {
    Delete,
    Trash,
    Rmdir,
}

impl CaskZapKind {
    fn label(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Trash => "trash",
            Self::Rmdir => "rmdir if empty",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CaskZapAction {
    pub(super) kind: CaskZapKind,
    /// The path with the symlinks in its parent directories resolved
    pub(super) path: PathBuf,
}

/// What `--zap` will do for one cask.
#[derive(Debug, Clone, Default)]
pub struct CaskZapPlan {
    /// The home directory the actions were planned in
    home: PathBuf,
    pub(super) actions: Vec<CaskZapAction>,
    /// Parts of the stanza mise leaves alone, and why
    pub notes: Vec<String>,
}

impl CaskZapPlan {
    pub(super) fn describe(&self) -> impl Iterator<Item = String> {
        self.actions
            .iter()
            .map(|action| format!("{} {}", action.kind.label(), action.path.display()))
    }
}

/// Directories inside the home directory that hold far more than one app's
/// files, so a cask can only remove things inside them.
const SHARED_DIRS: &[&str] = &[
    ".cache",
    ".config",
    ".local",
    ".local/bin",
    ".local/share",
    ".local/state",
    ".trash",
    "applications",
    "desktop",
    "documents",
    "downloads",
    "library",
    "library/application scripts",
    "library/application support",
    "library/caches",
    "library/containers",
    "library/cookies",
    "library/fonts",
    "library/group containers",
    "library/httpstorages",
    "library/input methods",
    "library/internet plug-ins",
    "library/launchagents",
    "library/logs",
    "library/preferencepanes",
    "library/preferences",
    "library/preferences/byhost",
    "library/quicklook",
    "library/saved application state",
    "library/screen savers",
    "library/services",
    "library/webkit",
    "movies",
    "music",
    "pictures",
    "public",
];

/// Directories nothing inside of which a cask may remove
const PRIVATE_DIRS: &[&str] = &[".gnupg", ".ssh", "library/keychains"];

struct ZapHome {
    /// The home directory with symlinks resolved
    root: PathBuf,
    /// Directories mise needs, which no cask may remove or reach into
    reserved: Vec<PathBuf>,
}

impl ZapHome {
    fn new(home: &Path, reserved: &[PathBuf]) -> Result<Self> {
        let root = home
            .canonicalize()
            .wrap_err_with(|| format!("failed to resolve {}", home.display()))?;
        Ok(Self {
            root,
            reserved: reserved.iter().map(|path| resolve_appdir(path)).collect(),
        })
    }

    /// The paths in the home directory that `pattern` currently matches
    fn expand(&self, pattern: &str) -> Result<Vec<PathBuf>> {
        let Some(relative) = pattern
            .strip_prefix("~/")
            .or_else(|| pattern.strip_prefix("$HOME/"))
        else {
            bail!("it is not inside your home directory");
        };
        let relative = Path::new(relative);
        if relative.components().next().is_none()
            || !relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            bail!("it is not a plain path inside your home directory");
        }
        let relative = relative
            .to_str()
            .ok_or_else(|| eyre!("it is not valid UTF-8"))?;
        if !relative.contains(['*', '?', '[', '{']) {
            return Ok(vec![self.root.join(relative)]);
        }
        if relative.contains('{') || !relative.split('/').all(wildcard_is_specific) {
            bail!("its wildcard could match unrelated files");
        }
        let root = self
            .root
            .to_str()
            .ok_or_else(|| eyre!("the home directory is not valid UTF-8"))?;
        let options = glob::MatchOptions {
            require_literal_separator: true,
            require_literal_leading_dot: true,
            ..Default::default()
        };
        let pattern = format!("{}/{relative}", glob::Pattern::escape(root));
        Ok(glob::glob_with(&pattern, options)?.collect::<std::result::Result<_, _>>()?)
    }

    /// `path` with the symlinks in its parent directories resolved, or `None`
    /// when nothing is there
    fn resolve(&self, path: &Path) -> Result<Option<PathBuf>> {
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            bail!("it has no parent directory");
        };
        Ok(Some(parent.canonicalize()?.join(name)))
    }

    /// Fail unless a cask may remove `path`, which [`Self::resolve`] returned
    /// for `listed`. Both are checked, so a symlinked parent cannot hide
    /// which directory the cask named or which one it reaches.
    fn check(&self, listed: &Path, path: &Path) -> Result<()> {
        self.check_protected(listed)?;
        self.check_protected(path)
    }

    fn check_protected(&self, path: &Path) -> Result<()> {
        if !path_is_below(path, &self.root) {
            bail!("it leads outside your home directory");
        }
        let relative = path
            .strip_prefix(&self.root)?
            .to_string_lossy()
            .to_lowercase();
        if SHARED_DIRS.contains(&relative.as_str()) {
            bail!("it is shared by many apps");
        }
        if PRIVATE_DIRS
            .iter()
            .any(|dir| Path::new(&relative).starts_with(dir))
        {
            bail!("it holds keys or credentials");
        }
        if self.reserved.iter().any(|dir| paths_overlap(path, dir)) {
            bail!("mise or Homebrew uses it");
        }
        Ok(())
    }
}

/// Whether a wildcard path component names enough to stay with one app
pub(super) fn wildcard_is_specific(component: &str) -> bool {
    if !component.contains(['*', '?', '[']) {
        return true;
    }
    let mut literal = String::new();
    let mut in_class = false;
    for c in component.to_lowercase().chars() {
        match c {
            '[' => in_class = true,
            ']' => in_class = false,
            '*' | '?' => {}
            c if !in_class => literal.push(c),
            _ => {}
        }
    }
    // The reverse-domain prefix of a bundle identifier names nobody.
    let literal = literal.trim_start_matches('.');
    let literal = ["com.", "org.", "net.", "io."]
        .iter()
        .find_map(|prefix| literal.strip_prefix(prefix))
        .unwrap_or(literal)
        .trim_end_matches('.');
    // A leading wildcard has to be followed by something like a bundle
    // identifier: `*.plist` or `*.savedState` would match every app's files.
    if component.starts_with(['*', '?', '[']) && !literal.contains('.') {
        return false;
    }
    literal.chars().filter(|c| c.is_alphanumeric()).count() >= 3
}

/// Whether one path is, or contains, the other. Case is ignored because the
/// default macOS filesystem ignores it.
pub(super) fn paths_overlap(a: &Path, b: &Path) -> bool {
    let fold = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    let (a, b) = (fold(a), fold(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// Work out what `--zap` removes for every cask the prune plan removes.
pub fn plan_cask_zap(plan: &mut CaskPrunePlan) -> Result<()> {
    plan_cask_zap_in(
        plan,
        &mise_util::env::HOME,
        &mise_util::dirs::STATE,
        &[
            prefix::prefix(),
            mise_util::dirs::STATE.to_path_buf(),
            mise_util::dirs::DATA.to_path_buf(),
            mise_util::dirs::CONFIG.to_path_buf(),
        ],
    )
}

pub(super) fn plan_cask_zap_in(
    plan: &mut CaskPrunePlan,
    home: &Path,
    state_dir: &Path,
    reserved: &[PathBuf],
) -> Result<()> {
    if plan.remove.is_empty() {
        return Ok(());
    }
    let home = ZapHome::new(home, reserved)?;
    let removing = plan
        .remove
        .iter()
        .map(|candidate| candidate.token.clone())
        .collect::<BTreeSet<_>>();
    let installed = InstalledCasks::read(&home, state_dir, removing)?;
    for candidate in &mut plan.remove {
        let Some(record) = &candidate.receipt.zap else {
            candidate.zap = Some(CaskZapPlan {
                home: home.root.clone(),
                actions: Vec::new(),
                notes: vec![
                    "nothing to zap: it was installed before mise recorded zap steps".to_string(),
                ],
            });
            continue;
        };
        let mut zap = CaskZapPlan {
            home: home.root.clone(),
            ..Default::default()
        };
        if !record.unsupported.is_empty() {
            zap.notes.push(format!(
                "zap steps mise does not run: {}",
                record.unsupported.join(", ")
            ));
        }
        let mut seen = BTreeSet::new();
        for (kind, patterns) in [
            (CaskZapKind::Delete, &record.delete),
            (CaskZapKind::Trash, &record.trash),
            (CaskZapKind::Rmdir, &record.rmdir),
        ] {
            for pattern in patterns {
                let matches = match home.expand(pattern) {
                    Ok(matches) => matches,
                    Err(err) => {
                        zap.notes.push(format!("zap leaves {pattern}: {err}"));
                        continue;
                    }
                };
                for path in matches {
                    let checked = home.resolve(&path).and_then(|resolved| {
                        let Some(resolved) = resolved else {
                            return Ok(None);
                        };
                        home.check(&path, &resolved)?;
                        if kind == CaskZapKind::Rmdir && !resolved.symlink_metadata()?.is_dir() {
                            return Ok(None);
                        }
                        installed.check(kind, &resolved)?;
                        Ok(Some(resolved))
                    });
                    match checked {
                        Ok(Some(path)) => {
                            if seen.insert(path.clone()) {
                                zap.actions.push(CaskZapAction { kind, path });
                            }
                        }
                        Ok(None) => {}
                        Err(err) => zap
                            .notes
                            .push(format!("zap leaves {}: {err}", path.display())),
                    }
                }
            }
        }
        // Remove children before the parents `rmdir` expects to find empty.
        zap.actions.sort_by_key(|action| {
            let is_rmdir = action.kind == CaskZapKind::Rmdir;
            let depth = action.path.components().count();
            (
                is_rmdir,
                std::cmp::Reverse(if is_rmdir { depth } else { 0 }),
            )
        });
        candidate.zap = Some(zap);
    }
    Ok(())
}

/// What the casks staying installed still need
struct InstalledCasks {
    /// Casks the plan expects to be gone
    removing: BTreeSet<String>,
    zap_paths: Vec<(String, PathBuf)>,
    claims: CaskClaims,
}

impl InstalledCasks {
    fn read(home: &ZapHome, state_dir: &Path, removing: BTreeSet<String>) -> Result<Self> {
        Ok(Self {
            zap_paths: retained_zap_paths(home, &removing)?,
            claims: CaskClaims::read_in(state_dir)?,
            removing,
        })
    }

    /// Fail when removing `path` would take something from one of these casks
    fn check(&self, kind: CaskZapKind, path: &Path) -> Result<()> {
        // `rmdir` only takes empty directories, so it cannot lose anything
        // another cask's `zap` would also remove.
        if kind != CaskZapKind::Rmdir
            && let Some((token, _)) = self
                .zap_paths
                .iter()
                .find(|(_, other)| paths_overlap(path, other))
        {
            bail!("the installed cask {token} also lists it");
        }
        if self.claims.overlaps_other(&self.removing, path) {
            bail!("it holds or is part of another installed cask's files");
        }
        Ok(())
    }
}

/// The paths that casks staying installed list for removal in their own `zap`
fn retained_zap_paths(
    home: &ZapHome,
    removing: &BTreeSet<String>,
) -> Result<Vec<(String, PathBuf)>> {
    let mut paths = Vec::new();
    let caskroom = prefix::prefix().join("Caskroom");
    for entry in std::fs::read_dir(&caskroom)? {
        let entry = entry?;
        let token = entry.file_name().to_string_lossy().to_string();
        if !entry.file_type()?.is_dir() || token.starts_with('.') || removing.contains(&token) {
            continue;
        }
        for version in std::fs::read_dir(entry.path())? {
            let version = version?;
            if !version.file_type()?.is_dir() {
                continue;
            }
            let Some(record) = read_receipt(&version.path())?.and_then(|receipt| receipt.zap)
            else {
                continue;
            };
            for pattern in record.removal_patterns() {
                // A pattern mise cannot expand is one it would not remove either.
                for path in home.expand(pattern).unwrap_or_default() {
                    if let Ok(Some(path)) = home.resolve(&path) {
                        paths.push((token.clone(), path));
                    }
                }
            }
        }
    }
    Ok(paths)
}

/// Run the zap plan of a cask that has been removed. The cask is already gone,
/// so a path that cannot be removed is reported and the rest still run.
///
/// The plan assumed every cask it lists would be removed. Callers run this
/// after the removals, holding the same locks, so that a cask which stayed
/// after all keeps what it shares.
pub(super) fn apply_cask_zap(token: &str, zap: &CaskZapPlan, state_dir: &Path) {
    let read = || -> Result<_> {
        let home = ZapHome::new(&zap.home, &[])?;
        let installed = InstalledCasks::read(&home, state_dir, BTreeSet::new())?;
        Ok((home, installed))
    };
    let (home, installed) = match read() {
        Ok(read) => read,
        Err(err) => {
            warn!("brew-cask:{token}: zap skipped: {err:#}");
            return;
        }
    };
    let mut trash = None;
    for action in &zap.actions {
        let result = home.resolve(&action.path).and_then(|resolved| {
            let Some(resolved) = resolved else {
                return Ok(false);
            };
            // A parent that became a symlink since planning would redirect the
            // removal somewhere the user never saw.
            if resolved != action.path {
                bail!("it moved after planning");
            }
            home.check(&action.path, &resolved)?;
            installed.check(action.kind, &resolved)?;
            let is_dir = resolved.symlink_metadata()?.is_dir();
            match action.kind {
                CaskZapKind::Delete if is_dir => file::remove_all(&resolved)?,
                CaskZapKind::Delete => file::remove_file(&resolved)?,
                CaskZapKind::Trash => move_to_trash(&home.root, token, &mut trash, &resolved)?,
                CaskZapKind::Rmdir if is_dir => return remove_if_empty(&resolved),
                CaskZapKind::Rmdir => return Ok(false),
            }
            Ok(true)
        });
        match result {
            Ok(true) => info!(
                "brew-cask:{token}: zap {} {}",
                action.kind.label(),
                action.path.display()
            ),
            Ok(false) => {}
            Err(err) => warn!(
                "brew-cask:{token}: zap left {}: {err:#}",
                action.path.display()
            ),
        }
    }
    if let Some(trash) = trash {
        info!(
            "brew-cask:{token}: moved zapped files to {}",
            trash.display()
        );
    }
}

/// Move `path` into a new folder in the Trash, so nothing there is overwritten.
fn move_to_trash(
    home: &Path,
    token: &str,
    folder: &mut Option<PathBuf>,
    path: &Path,
) -> Result<()> {
    let folder = match folder {
        Some(folder) => folder.clone(),
        None => {
            let root = home.join(".Trash");
            file::create_dir_all(&root)?;
            let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.6f");
            let new = root.join(format!("mise-zap-{token}-{stamp}"));
            std::fs::create_dir(&new)?;
            folder.insert(new).clone()
        }
    };
    let name = path
        .file_name()
        .ok_or_else(|| eyre!("it has no file name"))?;
    let mut destination = folder.join(name);
    let mut index = 1;
    while destination.symlink_metadata().is_ok() {
        index += 1;
        let numbered = folder.join(index.to_string());
        file::create_dir_all(&numbered)?;
        destination = numbered.join(name);
    }
    std::fs::rename(path, &destination)?;
    Ok(())
}

/// Remove a directory that holds nothing but Finder's `.DS_Store`, and say
/// whether it did
fn remove_if_empty(path: &Path) -> Result<bool> {
    let mut only_ds_store = true;
    for entry in std::fs::read_dir(path)? {
        only_ds_store &= entry?.file_name() == ".DS_Store";
    }
    if only_ds_store {
        let ds_store = path.join(".DS_Store");
        if ds_store.symlink_metadata().is_ok() {
            file::remove_file(&ds_store)?;
        }
        std::fs::remove_dir(path)?;
    }
    Ok(only_ds_store)
}
