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

    fn patterns(&self) -> impl Iterator<Item = (CaskZapKind, &String)> {
        [
            (CaskZapKind::Delete, &self.delete),
            (CaskZapKind::Trash, &self.trash),
            (CaskZapKind::Rmdir, &self.rmdir),
        ]
        .into_iter()
        .flat_map(|(kind, patterns)| patterns.iter().map(move |pattern| (kind, pattern)))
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
    /// Whether the preview found a directory there
    pub(super) directory: bool,
}

/// What `--zap` will do for one cask.
#[derive(Debug, Clone, Default)]
pub struct CaskZapPlan {
    /// The home directory the actions were planned in
    home: PathBuf,
    /// Directories mise needs, as configured, so that applying the plan
    /// resolves them again
    reserved: Vec<PathBuf>,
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

/// What the paths a `zap` pattern matches are wanted for
#[derive(Clone, Copy)]
enum ZapUse {
    Remove,
    /// Keeping what an installed cask lists
    Protect,
}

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
        let (matches, mut unreadable) = self.search(pattern, ZapUse::Remove)?;
        match unreadable.pop() {
            Some(err) => Err(err.into()),
            None => Ok(matches),
        }
    }

    /// As [`Self::expand`], but returning what matched along with the
    /// directories that could not be searched
    fn search(&self, pattern: &str, usage: ZapUse) -> Result<(Vec<PathBuf>, Vec<glob::GlobError>)> {
        match usage {
            ZapUse::Remove => self.search_one(pattern, usage),
            // Each alternative an installed cask lists is protected as if it
            // had listed it on its own.
            ZapUse::Protect => {
                let mut matches = Vec::new();
                let mut unreadable = Vec::new();
                for alternative in expand_braces(pattern) {
                    // One that names nothing mise can compare spoils no other.
                    if let Ok(found) = self.search_one(&alternative, usage) {
                        matches.extend(found.0);
                        unreadable.extend(found.1);
                    }
                }
                Ok((matches, unreadable))
            }
        }
    }

    fn search_one(
        &self,
        pattern: &str,
        usage: ZapUse,
    ) -> Result<(Vec<PathBuf>, Vec<glob::GlobError>)> {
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
        // Rebuilt from its components, which drops any `.` or doubled `/`, so
        // that the pattern's segments line up with those of what it matches.
        let relative = relative.components().collect::<PathBuf>();
        let relative = relative
            .to_str()
            .ok_or_else(|| eyre!("it is not valid UTF-8"))?;
        if !relative.contains(['*', '?', '[', '{']) {
            return Ok((vec![self.root.join(relative)], Vec::new()));
        }
        match usage {
            ZapUse::Remove => {
                if relative.contains('{') || !relative.split('/').all(wildcard_is_specific) {
                    bail!("its wildcard could match unrelated files");
                }
            }
            // However broad, a wildcard of an installed cask only keeps files.
            ZapUse::Protect => {}
        }
        let root = self
            .root
            .to_str()
            .ok_or_else(|| eyre!("the home directory is not valid UTF-8"))?;
        // `require_literal_leading_dot` would drop hidden names even for a
        // component that spells out the dot, so they are filtered here.
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..Default::default()
        };
        let mut matches = Vec::new();
        let mut unreadable = Vec::new();
        for found in glob::glob_with(
            &format!("{}/{relative}", glob::Pattern::escape(root)),
            options,
        )? {
            match found {
                Ok(path) if hidden_names_are_spelled_out(&self.root, relative, &path) => {
                    matches.push(path)
                }
                Ok(_) => {}
                Err(err) => unreadable.push(err),
            }
        }
        Ok((matches, unreadable))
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
    let component = component.to_lowercase();
    let Some(first) = component.find(['*', '?', '[']) else {
        return true;
    };
    if first > 0 {
        // What comes before the first wildcard has to name the app.
        return names_something(&component[..first]);
    }
    // A leading wildcard has to be followed by something like a bundle
    // identifier, in one piece: `*.plist` or `*a*.*b*` would match every app's
    // files.
    literal_spans(&component).iter().any(|span| {
        let literal = span.trim_matches('.');
        let literal = match literal.rsplit_once('.') {
            Some((stem, extension)) if GENERIC_EXTENSIONS.contains(&extension) => stem,
            _ => literal,
        };
        without_domain(literal).contains('.') && names_something(literal)
    })
}

/// The runs of literal text between a pattern component's wildcards
fn literal_spans(component: &str) -> Vec<String> {
    let mut spans = vec![String::new()];
    let mut in_class = false;
    for c in component.chars() {
        match c {
            '[' => in_class = true,
            ']' => in_class = false,
            '*' | '?' => {}
            c if !in_class => {
                if let Some(span) = spans.last_mut() {
                    span.push(c);
                }
                continue;
            }
            _ => continue,
        }
        spans.push(String::new());
    }
    spans
}

/// Whether every hidden name in `found` is matched by a component of `pattern`
/// that starts with a dot, as in a shell
fn hidden_names_are_spelled_out(root: &Path, pattern: &str, found: &Path) -> bool {
    found.strip_prefix(root).is_ok_and(|relative| {
        relative
            .components()
            .zip(pattern.split('/'))
            .all(|(name, component)| {
                !name.as_os_str().to_string_lossy().starts_with('.') || component.starts_with('.')
            })
    })
}

/// File extensions that many apps' files share
const GENERIC_EXTENSIONS: &[&str] = &[
    "binarycookies",
    "db",
    "log",
    "plist",
    "savedstate",
    "sfl",
    "sfl2",
    "sfl3",
    "sfl4",
];

/// The reverse-domain prefix of a bundle identifier names nobody.
fn without_domain(literal: &str) -> &str {
    let literal = literal.trim_start_matches('.');
    ["com.", "org.", "net.", "io."]
        .iter()
        .find_map(|prefix| literal.strip_prefix(prefix))
        .unwrap_or(literal)
        .trim_end_matches('.')
}

fn names_something(literal: &str) -> bool {
    let name = without_domain(literal);
    !["com", "org", "net", "io"].contains(&name)
        && name.chars().filter(|c| c.is_alphanumeric()).count() >= 3
}

/// Whether one path is, or contains, the other. Case is ignored because the
/// default macOS filesystem ignores it.
pub(super) fn paths_overlap(a: &Path, b: &Path) -> bool {
    path_contains(a, b) || path_contains(b, a)
}

/// Whether `path`, as [`ZapHome::resolve`] returns it, overlaps the recorded
/// file `recorded`. A receipt may reach the file through symlinks, so it is
/// compared as recorded, with its parents resolved, and fully resolved.
pub(super) fn overlaps_file(path: &Path, recorded: &Path) -> bool {
    if paths_overlap(path, recorded) {
        return true;
    }
    let parent_resolved = match (recorded.parent(), recorded.file_name()) {
        (Some(parent), Some(name)) => Some(resolve_appdir(parent).join(name)),
        _ => None,
    };
    parent_resolved
        .into_iter()
        .chain(recorded.canonicalize())
        .any(|resolved| paths_overlap(path, &resolved))
}

/// Whether `path` is `outer` or is inside it, ignoring case
fn path_contains(outer: &Path, path: &Path) -> bool {
    let fold = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    fold(path).starts_with(fold(outer))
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
    let mut left = Vec::new();
    for candidate in plan.remove.iter().filter(|c| c.forced.is_some()) {
        for target in &candidate.receipt.targets {
            if !forced_prune_target_removable(candidate, target)? {
                left.push(target.path.clone());
            }
        }
    }
    let installed = InstalledCasks::read(&home, state_dir, removing, left)?;
    for candidate in &mut plan.remove {
        let Some(record) = &candidate.receipt.zap else {
            candidate.zap = Some(CaskZapPlan {
                home: home.root.clone(),
                reserved: reserved.to_vec(),
                actions: Vec::new(),
                notes: vec![
                    "nothing to zap: it was installed before mise recorded zap steps".to_string(),
                ],
            });
            continue;
        };
        let mut zap = CaskZapPlan {
            home: home.root.clone(),
            reserved: reserved.to_vec(),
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
                        let directory = match resolved.symlink_metadata() {
                            Ok(metadata) => metadata.is_dir(),
                            // An app may clear its caches while mise looks.
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                return Ok(None);
                            }
                            Err(err) => return Err(err.into()),
                        };
                        if kind == CaskZapKind::Rmdir && !directory {
                            return Ok(None);
                        }
                        installed.check(&resolved)?;
                        Ok(Some((resolved, directory)))
                    });
                    match checked {
                        Ok(Some((path, directory))) => {
                            if seen.insert(path.clone()) {
                                zap.actions.push(CaskZapAction {
                                    kind,
                                    path,
                                    directory,
                                });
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
    zap_paths: Vec<(String, CaskZapKind, PathBuf)>,
    claims: CaskClaims,
    /// Files of pruned casks that a forced prune does not remove
    left: Vec<PathBuf>,
}

impl InstalledCasks {
    fn read(
        home: &ZapHome,
        state_dir: &Path,
        removing: BTreeSet<String>,
        left: Vec<PathBuf>,
    ) -> Result<Self> {
        Ok(Self {
            zap_paths: retained_zap_paths(home, &removing)?,
            claims: CaskClaims::read_in(state_dir)?,
            removing,
            left,
        })
    }

    /// Fail when removing `path` would take something from one of these casks
    fn check(&self, path: &Path) -> Result<()> {
        let shared = self.zap_paths.iter().find(|(_, kind, other)| {
            if *kind == CaskZapKind::Rmdir {
                // That cask only wants the directory itself gone once it is
                // empty, which says nothing about what else is inside it.
                path_contains(path, other)
            } else {
                paths_overlap(path, other)
            }
        });
        if let Some((token, ..)) = shared {
            bail!("the installed cask {token} also lists it");
        }
        if self.claims.overlaps_other(&self.removing, path) {
            bail!("it holds or is part of another installed cask's files");
        }
        if self.left.iter().any(|left| overlaps_file(path, left)) {
            bail!("it holds or is part of a file the forced prune keeps");
        }
        Ok(())
    }
}

/// The paths that casks staying installed list in their own `zap`
fn retained_zap_paths(
    home: &ZapHome,
    removing: &BTreeSet<String>,
) -> Result<Vec<(String, CaskZapKind, PathBuf)>> {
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
            for (kind, pattern) in record.patterns() {
                // A pattern mise refuses to expand names nothing to compare.
                let Ok((matches, unreadable)) = home.search(pattern, ZapUse::Protect) else {
                    continue;
                };
                // Anything could be in a directory that cannot be searched.
                for err in unreadable {
                    // The pattern may have reached it through a symlink.
                    for path in [err.path().to_path_buf(), resolve_appdir(err.path())] {
                        paths.push((token.clone(), CaskZapKind::Trash, path));
                    }
                }
                for listed in matches {
                    let resolved = match home.resolve(&listed) {
                        Ok(None) => continue,
                        Ok(Some(resolved)) => Some(resolved),
                        Err(_) => None,
                    };
                    // The listed spelling matters too: it may be how the cask
                    // reaches the file, through a symlink another cask lists.
                    paths.extend(
                        resolved
                            .into_iter()
                            .chain([listed])
                            .map(|path| (token.clone(), kind, path)),
                    );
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
pub(super) fn apply_cask_zap(token: &str, zap: &CaskZapPlan, state_dir: &Path, left: &[PathBuf]) {
    let read = || -> Result<_> {
        let home = ZapHome::new(&zap.home, &zap.reserved)?;
        let installed = InstalledCasks::read(&home, state_dir, BTreeSet::new(), left.to_vec())?;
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
            installed.check(&resolved)?;
            let is_dir = resolved.symlink_metadata()?.is_dir();
            // A file that became a directory would take contents the preview
            // never showed with it.
            if action.kind == CaskZapKind::Delete && is_dir != action.directory {
                bail!("it changed type after planning");
            }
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
pub(super) fn move_to_trash(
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
            if !path_is_below(&root.canonicalize()?, home) {
                bail!("{} leads outside your home directory", root.display());
            }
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
        // Only a directory created here is free: a trashed file may itself be
        // named like a number.
        index += 1;
        let numbered = folder.join(index.to_string());
        match std::fs::create_dir(&numbered) {
            Ok(()) => destination = numbered.join(name),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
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
