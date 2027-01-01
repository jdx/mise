//! Portable enrollment metadata stored in the ordinary tracked-file tree.
//! This is configuration, not a second history or a machine recovery record.

use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

use super::select::Variant;
use super::shadow::{HistoryRepo, Overlay};

pub(crate) const PATH: &str = ".mise-history/manifest.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    /// A portable repository path, rooted at `home/` or `config/`.
    pub path: String,
    pub autosave: bool,
    pub encrypt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_plaintext: Option<bool>,
    pub variants: Vec<Variant>,
    /// The entry's own `exclude` globs, relative to its path. Written
    /// only when the declaration states one, so a setup without them
    /// stays readable by older clients — and a declared but empty list,
    /// which clears what another machine published, is not mistaken for
    /// no list at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
    /// The entry's own `include` globs, relative to its path. Written
    /// only when the entry declares a list, so a setup without one stays
    /// readable by older clients — and a declared but empty list, which
    /// selects nothing, is not mistaken for no list at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    /// `"union"`: keep both sides' lines where this entry's files conflict.
    /// Written only when set, like `exclude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub enrollment: Vec<Enrollment>,
    pub exclude: Vec<String>,
    pub recipients: Vec<String>,
    /// Non-default Unix permission bits, keyed by portable variant path.
    pub permissions: BTreeMap<String, u32>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            format: 1,
            enrollment: vec![],
            exclude: vec![],
            recipients: vec![],
            permissions: BTreeMap::new(),
        }
    }
}

/// Whether an ancestor of `path` is a file or link in `tree`, so that nothing
/// can be placed beneath it.
fn beneath_non_tree(repo: &HistoryRepo, tree: &str, path: &str) -> Result<bool> {
    for ancestor in Path::new(path).ancestors().skip(1) {
        let Some(ancestor) = ancestor.to_str().filter(|ancestor| !ancestor.is_empty()) else {
            continue;
        };
        if repo
            .object_at(tree, ancestor)?
            .is_some_and(|(mode, _)| mode != "040000")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a manifest read does about an enrollment under a symlinked parent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ancestors {
    /// Do not look: saved enrollment is read without today's filesystem.
    Skip,
    /// Fail the read.
    Reject,
    /// Leave the entry out and record why.
    Report,
}

impl Manifest {
    pub(crate) fn file_permissions(
        &self,
        path: &str,
        object: Option<&super::sync::reconcile::Object>,
    ) -> Option<u32> {
        if !cfg!(unix) {
            return None;
        }
        let (mode, _) = object?;
        let default = match mode.as_str() {
            "100644" => 0o644,
            "100755" => 0o755,
            _ => return None,
        };
        Some(self.permissions.get(path).copied().unwrap_or(default))
    }
    /// Whether the file at a branch path is merged by keeping both sides'
    /// lines: the innermost enrolled entry exposing its stream says
    /// `merge = "union"`.
    pub(crate) fn union_merges(&self, path: &str) -> bool {
        self.stream_entries(path)
            .max_by_key(|entry| entry.path.len())
            .is_some_and(|entry| entry.merge.is_some() && !entry.encrypt)
    }

    /// Whether a permission path belongs to an enrolled stream: the enrolled
    /// path or one below it, or (without a variant) a directory strictly
    /// between the root and an enrolled path of any stream. A containing
    /// directory is one filesystem object, so it is recorded once, whatever
    /// streams the paths inside it belong to. The root itself is never owned.
    pub(crate) fn owns_stream(&self, path: &str) -> bool {
        let (stem, relative) = path.split_once('/').unwrap_or((path, ""));
        let (_, variant) = stem
            .split_once('@')
            .map_or((stem, None), |(root, variant)| (root, Some(variant)));
        self.enrolls_stream(path)
            || (variant.is_none()
                && !relative.is_empty()
                && self
                    .enrollment
                    .iter()
                    .any(|entry| strictly_below(&entry.path, &plain(path))))
    }

    /// The enrolled paths this machine selects from this manifest, each with
    /// its selected variant: an enrollment with no matching variant here is
    /// left out. Like [`Self::tracking`], but a pure view for a manifest
    /// that is not being enrolled (a saved one, read to decide baselines).
    pub(crate) fn selected_entries(&self) -> Result<Vec<super::tracked::TrackedEntry>> {
        let roots = super::sync::layout::Roots::current();
        let environments = super::select::active_environments();
        let mut entries = vec![];
        for enrollment in &self.enrollment {
            let variant = match super::select::select(&enrollment.variants, &environments) {
                super::select::Selection::Single => None,
                super::select::Selection::Variant(variant) => Some(variant.name()?),
                super::select::Selection::NoMatch | super::select::Selection::Ambiguous(_) => {
                    continue;
                }
            };
            let Some(local) = roots
                .locate(&enrollment.path)
                .path()
                .map(std::path::Path::to_path_buf)
            else {
                continue;
            };
            let mut policy = crate::files::FilePolicy::for_mode(crate::files::FileMode::Track);
            policy.autosave = enrollment.autosave;
            policy.encrypt = enrollment.encrypt;
            policy.allow_plaintext = enrollment.allow_plaintext.unwrap_or(false);
            policy.union = enrollment.merge.is_some();
            let mut entry = super::tracked::TrackedEntry::new(local, "track", policy);
            entry.variant = variant;
            entries.push(entry);
        }
        Ok(entries)
    }

    /// Whether a permission path is the enrolled path of its stream or below
    /// one: some enrollment at or above it exposes that stream. A nested
    /// enrollment for other platforms does not hide the enclosing one, whose
    /// stream the path belongs to on machines where the nested one is not
    /// selected; this is decided without knowing which machine reads it.
    fn enrolls_stream(&self, path: &str) -> bool {
        self.stream_entries(path).next().is_some()
    }

    /// The enrolled entries at or above a branch path that expose its stream.
    fn stream_entries<'a>(&'a self, path: &'a str) -> impl Iterator<Item = &'a Enrollment> {
        let (stem, _) = path.split_once('/').unwrap_or((path, ""));
        let variant = stem.split_once('@').map(|(_, variant)| variant);
        let portable = plain(path);
        self.enrollment
            .iter()
            .filter(move |entry| portable == entry.path || strictly_below(&portable, &entry.path))
            .filter(move |entry| match variant {
                Some(name) => entry
                    .variants
                    .iter()
                    .any(|variant| variant.declares_stream(name)),
                None => entry.variants.is_empty(),
            })
    }

    pub(crate) fn remove_unenrolled_permissions(&mut self) {
        self.permissions = self
            .permissions
            .iter()
            .filter(|(path, _)| self.owns_stream(path))
            .map(|(path, bits)| (path.clone(), *bits))
            .collect();
    }

    /// Replace only active streams. Inactive platform permissions remain in
    /// the same tree, just like their file contents.
    pub(crate) fn capture_permissions(
        &mut self,
        entries: &[super::tracked::TrackedEntry],
        modes: &BTreeMap<String, u32>,
    ) -> Result<()> {
        if !cfg!(unix) {
            self.remove_unenrolled_permissions();
            return Ok(());
        }
        let roots = super::sync::layout::Roots::current();
        let active: Vec<_> = entries
            .iter()
            .map(|entry| entry.tree_path(&entry.path))
            .collect::<Result<_>>()?;
        // an active entry replaces its own path, everything below it, and
        // (in the variant-less stream) the directories between it and the root
        self.permissions.retain(|path, _| {
            !active.iter().any(|prefix| {
                path == prefix
                    || strictly_below(path, prefix)
                    || (plain(path) == *path && strictly_below(&plain(prefix), path))
            })
        });
        for (display, bits) in modes {
            let path = mise_util::file::replace_path(display);
            let owner = super::tracked::owning_entry(entries, &path);
            let contains_entries = entries
                .iter()
                .any(|entry| entry.path.starts_with(&path) && entry.path != path);
            let portable = match owner {
                Some(entry) => roots
                    .branch_path(&path, entry.variant.as_deref())
                    .ok_or_else(|| jdx_err::err!("cannot map permission path {display}"))?,
                // a directory containing entries is one filesystem object:
                // recorded once, without a variant; one outside every root,
                // or the root itself, is never recorded
                None if contains_entries => match roots.branch_path(&path, None) {
                    Some(portable) if portable.contains('/') => portable,
                    _ => continue,
                },
                None => continue,
            };
            self.permissions.insert(portable, *bits);
        }
        self.remove_unenrolled_permissions();
        Ok(())
    }

    /// Merge enrollment by portable path rather than JSON line positions.
    /// Independent additions and policy edits commute; deletion versus a
    /// policy edit remains a conflict, never an implicit reenrollment.
    pub(crate) fn merge(base: &Self, local: &Self, remote: &Self) -> Result<Self> {
        use std::collections::BTreeMap;
        fn choose<T: Clone + Eq>(base: &T, local: &T, remote: &T, field: &str) -> Result<T> {
            if local == remote || remote == base {
                Ok(local.clone())
            } else if local == base {
                Ok(remote.clone())
            } else {
                bail!(
                    "enrollment conflict in {field}; reconcile repository metadata before syncing"
                )
            }
        }
        base.validate()?;
        local.validate()?;
        remote.validate()?;
        if local == remote || remote == base {
            return Ok(local.clone());
        }
        if local == base {
            return Ok(remote.clone());
        }
        let indexed = |manifest: &Self| {
            manifest
                .enrollment
                .iter()
                .map(|entry| (entry.path.clone(), entry.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        let (base_entries, local_entries, remote_entries) =
            (indexed(base), indexed(local), indexed(remote));
        let paths: std::collections::BTreeSet<_> = base_entries
            .keys()
            .chain(local_entries.keys())
            .chain(remote_entries.keys())
            .collect();
        let mut enrollment = vec![];
        for path in paths {
            let (before, ours, theirs) = (
                base_entries.get(path),
                local_entries.get(path),
                remote_entries.get(path),
            );
            let entry = match (before, ours, theirs) {
                (Some(before), Some(ours), Some(theirs)) => Some(Enrollment {
                    path: path.clone(),
                    autosave: choose(
                        &before.autosave,
                        &ours.autosave,
                        &theirs.autosave,
                        &format!("{path}: autosave"),
                    )?,
                    encrypt: choose(
                        &before.encrypt,
                        &ours.encrypt,
                        &theirs.encrypt,
                        &format!("{path}: encryption"),
                    )?,
                    allow_plaintext: choose(
                        &before.allow_plaintext,
                        &ours.allow_plaintext,
                        &theirs.allow_plaintext,
                        &format!("{path}: plaintext selection"),
                    )?,
                    variants: choose(
                        &before.variants,
                        &ours.variants,
                        &theirs.variants,
                        &format!("{path}: variants"),
                    )?,
                    exclude: merge_entry_globs(
                        &before.exclude,
                        &ours.exclude,
                        &theirs.exclude,
                        &format!("{path}: exclude"),
                    )?,
                    include: merge_entry_globs(
                        &before.include,
                        &ours.include,
                        &theirs.include,
                        &format!("{path}: include"),
                    )?,
                    merge: choose(
                        &before.merge,
                        &ours.merge,
                        &theirs.merge,
                        &format!("{path}: merge"),
                    )?,
                }),
                _ => choose(&before, &ours, &theirs, path)?.cloned(),
            };
            if let Some(entry) = entry {
                enrollment.push(entry);
            }
        }
        let permission_paths: std::collections::BTreeSet<_> = base
            .permissions
            .keys()
            .chain(local.permissions.keys())
            .chain(remote.permissions.keys())
            .collect();
        let mut permissions = BTreeMap::new();
        for path in permission_paths {
            if let Some(bits) = choose(
                &base.permissions.get(path),
                &local.permissions.get(path),
                &remote.permissions.get(path),
                &format!("{path}: permissions"),
            )? {
                permissions.insert(path.clone(), *bits);
            }
        }
        let merged = Self {
            format: 1,
            enrollment,
            exclude: merge_exclusions(
                &base.exclude,
                &local.exclude,
                &remote.exclude,
                "exclusions",
            )?,
            recipients: choose(
                &base.recipients,
                &local.recipients,
                &remote.recipients,
                "recipients",
            )?,
            permissions,
        };
        merged.validate()?;
        Ok(merged)
    }

    /// Restore enrollment from Git without needing a captured mise config.
    /// Deployment inputs are validated separately; none are inferred here.
    pub fn tracking(&self) -> Result<super::tracked::TrackedSet> {
        self.tracking_view(Ancestors::Reject)
    }

    /// Like [`Self::tracking`], but an entry whose path now runs through a
    /// symlinked parent is left out of the set and reported in `invalid`
    /// instead of failing the whole read. A saved enrollment outlives the
    /// directory layout it was made under (`~/.claude/skills/x/SKILL.md`
    /// from before `x` became a link), and one such entry must not stop
    /// every other entry from being captured.
    pub(crate) fn tracking_lenient(&self) -> Result<super::tracked::TrackedSet> {
        self.tracking_view(Ancestors::Report)
    }

    /// Read saved enrollment without validating it against today's filesystem.
    /// Live capture and replay still validate their destination paths separately.
    pub(crate) fn saved_tracking(&self) -> Result<super::tracked::TrackedSet> {
        self.tracking_view(Ancestors::Skip)
    }

    fn tracking_view(&self, ancestors: Ancestors) -> Result<super::tracked::TrackedSet> {
        self.validate()?;
        let roots = super::sync::layout::Roots::current();
        let environments = super::select::active_environments();
        let mut tracked = super::tracked::TrackedSet {
            manifest: self.clone(),
            exclude: self.exclude.clone(),
            ..Default::default()
        };
        for enrollment in &self.enrollment {
            let variant = match super::select::select(&enrollment.variants, &environments) {
                super::select::Selection::Single => None,
                super::select::Selection::Variant(variant) => Some(variant.name()?),
                super::select::Selection::NoMatch => continue,
                super::select::Selection::Ambiguous(_) => {
                    bail!("ambiguous variants for {}", enrollment.path)
                }
            };
            let local = roots
                .locate(&enrollment.path)
                .path()
                .ok_or_else(|| jdx_err::err!("invalid enrollment path {}", enrollment.path))?
                .to_path_buf();
            if ancestors != Ancestors::Skip
                && let Err(error) = super::tracked::ensure_portable_ancestors(&local)
            {
                if ancestors == Ancestors::Reject {
                    return Err(error);
                }
                tracked.invalid.push(super::store::PathReason {
                    path: mise_util::file::display_path(&local),
                    reason: error.to_string(),
                });
                continue;
            }
            let mut policy = crate::files::FilePolicy::for_mode(crate::files::FileMode::Track);
            policy.autosave = enrollment.autosave;
            policy.encrypt = enrollment.encrypt;
            policy.allow_plaintext = enrollment.allow_plaintext.unwrap_or(false);
            policy.union = enrollment.merge.is_some();
            let mut entry = super::tracked::TrackedEntry::new(local, "track", policy);
            entry.variant = variant;
            entry.exclude = enrollment.exclude.clone();
            entry.include = enrollment.include.clone();
            tracked.entries.push(entry);
        }
        Ok(tracked)
    }

    /// Every declared encrypted stream, including platforms inactive here.
    pub(crate) fn encrypted_paths(&self) -> std::collections::BTreeSet<String> {
        let mut paths = std::collections::BTreeSet::new();
        for entry in self.enrollment.iter().filter(|entry| entry.encrypt) {
            if entry.variants.is_empty() {
                paths.insert(entry.path.clone());
            } else {
                let (root, relative) = entry.path.split_once('/').unwrap_or((&entry.path, ""));
                for variant in &entry.variants {
                    // validation refuses encryption with a machine variant
                    let stem = format!("{root}@{}", variant.selector_name());
                    paths.insert(if relative.is_empty() {
                        stem
                    } else {
                        format!("{stem}/{relative}")
                    });
                }
            }
        }
        paths
    }

    /// The enrollment that owns a portable path: the most specific one,
    /// by component count, as [`crate::history::tracked::owning_entry`]
    /// decides for live paths. Byte length is not the same rule.
    fn owner(&self, path: &str) -> Option<&Enrollment> {
        self.enrollment
            .iter()
            .filter(|entry| path == entry.path || strictly_below(path, &entry.path))
            .max_by_key(|entry| portable_components(&entry.path))
    }

    /// Whether this machine's path for the enrollment now runs through a
    /// symlinked parent, which capture cannot read through.
    fn under_symlinked_parent(&self, entry: &Enrollment) -> bool {
        super::sync::layout::Roots::current()
            .locate(&entry.path)
            .path()
            .is_some_and(|local| super::tracked::ensure_portable_ancestors(local).is_err())
    }

    /// Carry inactive streams and repository-owned files from the same parent
    /// tree. Paths explicitly untracked since that parent are deliberately not
    /// carried; no live file is removed by this tree construction.
    pub(crate) fn preserve_other_files(&self, repo: &HistoryRepo, tree: &str) -> Result<String> {
        let Some(parent) = repo.ref_oid(HistoryRepo::HISTORY_REF)? else {
            return Ok(tree.into());
        };
        let previous = Self::read(repo, &parent)?.unwrap_or_default();
        let environments = super::select::active_environments();
        let mut overlays = vec![];
        for file in repo.ls_tree(&parent)? {
            if file.path.starts_with(".mise-history/") {
                continue;
            }
            let (stem, relative) = file.path.split_once('/').unwrap_or((&file.path, ""));
            let (root, variant) = stem
                .split_once('@')
                .map_or((stem, None), |(root, variant)| (root, Some(variant)));
            let portable = if relative.is_empty() {
                root.into()
            } else {
                format!("{root}/{relative}")
            };
            let carry = match self.owner(&portable) {
                None => previous.owner(&portable).is_none(),
                // an enrollment under a symlinked parent is left out of capture
                // (see `tracking_lenient`): not seeing its files is no evidence
                // they were deleted, so the last saved contents stay
                // only the streams it still declares, and never beneath a link
                // the capture saved as the link itself, where `compose` would
                // refuse the child
                Some(entry) if self.under_symlinked_parent(entry) => {
                    variant.map_or(entry.variants.is_empty(), |name| {
                        entry
                            .variants
                            .iter()
                            .any(|variant| variant.declares_stream(name))
                    }) && !beneath_non_tree(repo, tree, &file.path)?
                }
                Some(entry) => {
                    let selected = match super::select::select(&entry.variants, &environments) {
                        super::select::Selection::Single => None,
                        super::select::Selection::Variant(variant) => Some(variant.name()?),
                        super::select::Selection::NoMatch => Some(String::new()),
                        super::select::Selection::Ambiguous(_) => {
                            bail!("ambiguous variants for {}", entry.path)
                        }
                    };
                    variant != selected.as_deref()
                        && variant.is_some_and(|name| {
                            entry
                                .variants
                                .iter()
                                .any(|variant| variant.declares_stream(name))
                        })
                }
            };
            // a file this capture recorded itself (an incoming file saved
            // before its enrollment) already has its newest contents
            if carry && repo.object_at(tree, &file.path)?.is_none() {
                overlays.push(Overlay {
                    path: file.path,
                    object: Some((file.mode, file.oid)),
                });
            }
        }
        repo.compose(tree, &overlays)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.validate_declarations()?;
        self.validate_permissions()
    }

    fn validate_declarations(&self) -> Result<()> {
        if self.format != 1 {
            bail!("unsupported dotfile repository format {}", self.format);
        }
        let mut paths = std::collections::BTreeSet::new();
        for entry in &self.enrollment {
            if !super::sync::layout::is_safe_branch_path(&entry.path)
                || !(entry.path.starts_with("home/")
                    || entry.path == "config"
                    || entry.path.starts_with("config/"))
                || !paths.insert(&entry.path)
            {
                bail!("invalid or repeated enrollment path {}", entry.path);
            }
            if let Some(merge) = &entry.merge
                && merge != crate::files::UNION
            {
                bail!("unknown merge {merge:?} for {}; update mise", entry.path);
            }
            let mut variants = std::collections::BTreeSet::new();
            super::select::validate(&entry.variants)?;
            // every machine's encrypted stream must be listed to audit its
            // history, and other machines' names are not known here
            if entry.encrypt && entry.variants.iter().any(|variant| variant.machine) {
                bail!(
                    "encryption is not supported with a machine variant: {}",
                    entry.path
                );
            }
            // both lists are validated, and either may be absent: a
            // declaration that states none is not a declaration that
            // states an empty one
            let exclude: &[String] = entry.exclude.as_deref().unwrap_or_default();
            let include: &[String] = entry.include.as_deref().unwrap_or_default();
            for (key, patterns) in [("exclude", exclude), ("include", include)] {
                for pattern in patterns {
                    if let Err(err) = glob::Pattern::new(pattern) {
                        bail!(
                            "invalid {key} pattern {pattern:?} for {}: {err}",
                            entry.path
                        );
                    }
                }
            }
            // a machine variant stands alone and names a valid stream on
            // every machine
            for variant in entry.variants.iter().filter(|variant| !variant.machine) {
                let name = variant.selector_name();
                if name.contains('@')
                    || !super::sync::layout::is_safe_branch_path(&name)
                    || !variants.insert(name)
                {
                    bail!("invalid or repeated variant for {}", entry.path);
                }
            }
        }
        Ok(())
    }

    fn validate_permissions(&self) -> Result<()> {
        for (path, bits) in &self.permissions {
            if *bits > 0o777
                || !super::sync::layout::is_safe_branch_path(path)
                || !self.owns_stream(path)
            {
                bail!("invalid or unenrolled permission path {path}");
            }
        }
        Ok(())
    }

    pub fn read(repo: &HistoryRepo, tree: &str) -> Result<Option<Self>> {
        let Some((mode, oid)) = repo.object_at(tree, PATH)? else {
            return Ok(None);
        };
        if mode != "100644" {
            bail!("dotfile enrollment metadata must be a regular file");
        }
        let bytes = repo.cat_object_bounded(&oid, 4 * 1024 * 1024)?;
        Self::from_bytes(&bytes, true).map(Some)
    }

    pub(crate) fn read_gix(tree: &gix::Tree<'_>) -> Result<Option<Self>> {
        let Some(entry) = tree.lookup_entry_by_path(PATH)? else {
            return Ok(None);
        };
        Self::read_gix_entry(&entry, true).map(Some)
    }

    /// Visits the manifest of each of `commits` that has one, in order, but
    /// each distinct manifest only once.
    ///
    /// **A manifest hardly ever changes, so a long history holds a handful of
    /// them.** Reading each commit's through Git started three processes per
    /// commit, and a pull over tens of thousands of checkpoints spent minutes
    /// reading the same few blobs again.
    pub(crate) fn read_distinct<'a>(
        repo: &HistoryRepo,
        commits: impl IntoIterator<Item = &'a String>,
        mut visit: impl FnMut(Self) -> ControlFlow<()>,
    ) -> Result<()> {
        let gix = repo.gix()?;
        let mut seen = HashSet::new();
        for commit in commits {
            let tree = gix
                .find_commit(gix::ObjectId::from_hex(commit.as_bytes())?)?
                .tree()?;
            let Some(entry) = tree.lookup_entry_by_path(PATH)? else {
                continue;
            };
            if !seen.insert((entry.mode().value(), entry.object_id())) {
                continue;
            }
            if visit(Self::read_gix_entry(&entry, false)?).is_break() {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn read_gix_entry(
        entry: &gix::object::tree::Entry<'_>,
        permissions: bool,
    ) -> Result<Self> {
        if entry.mode().value() != 0o100644 {
            bail!("dotfile enrollment metadata must be a regular file");
        }
        if entry.id().header()?.size() > 4 * 1024 * 1024 {
            bail!("dotfile enrollment metadata is too large");
        }
        let object = entry.object()?;
        Self::from_bytes(&object.data, permissions)
    }

    /// `permissions` is false for an ancestor commit: a hand-edited manifest
    /// that left a stale permission behind must not stop a fresh machine from
    /// adopting a history whose tip is valid. Permissions say nothing about
    /// enrollment or encryption, which are what history scans read.
    fn from_bytes(bytes: &[u8], permissions: bool) -> Result<Self> {
        #[derive(Deserialize)]
        struct FormatHeader {
            format: u64,
        }
        let header: FormatHeader = serde_json::from_slice(bytes)?;
        if header.format != 1 {
            bail!("unsupported dotfile repository format {}", header.format);
        }
        let manifest: Self = serde_json::from_slice(bytes)?;
        manifest.validate_declarations()?;
        if permissions {
            manifest.validate_permissions()?;
        }
        Ok(manifest)
    }

    pub(crate) fn write(&self, repo: &HistoryRepo, tree: &str) -> Result<String> {
        self.validate()?;
        let oid = repo.hash_blob(&serde_json::to_vec_pretty(self)?)?;
        let marker = repo.hash_blob(super::sync::format::marker_content().as_bytes())?;
        repo.compose(
            tree,
            &[
                Overlay {
                    path: PATH.into(),
                    object: Some(("100644".into(), oid)),
                },
                Overlay {
                    path: super::sync::layout::MARKER_PATH.into(),
                    object: Some(("100644".into(), marker)),
                },
            ],
        )
    }
}

/// How many components a portable path has.
///
/// **The most-specific-owner rule is one rule, so it is one call.** Live
/// ownership ranks with `Path::components`, which skips an empty segment
/// and a `.`. Counting a portable path with `split('/')` did not: a
/// trailing or a doubled slash inflated it, and a manifest written
/// elsewhere or edited by hand could then rank `home/.config/` above
/// `home/.config/mise` and name the wrong enrollment's stream — the
/// defect that ranking by byte length was, arriving from the other side.
/// Rather than a second implementation that agrees today, this is the
/// same call: a portable path is `/`-separated, and `/` is a separator
/// on every host mise runs on.
fn portable_components(path: &str) -> usize {
    std::path::Path::new(path).components().count()
}

/// Whether a portable path is inside the directory `prefix` (not `prefix`
/// itself).
fn strictly_below(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// A portable path without its variant: `home@linux/.zshrc` is `home/.zshrc`.
fn plain(path: &str) -> String {
    let (stem, relative) = path.split_once('/').unwrap_or((path, ""));
    let root = stem.split('@').next().unwrap_or(stem);
    if relative.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{relative}")
    }
}

/// Merge the manifest's ordered `exclude` list. Globs apply in order and the
/// last match wins, so the list is a program, not a set. When both sides only
/// appended to the base, their additions commute unless one of them is a
/// `!glob`, whose meaning depends on what comes before it; the result is the
/// base, then local's additions, then remote's. Any other divergence (a
/// removal or reorder on both sides) stays a conflict.
fn merge_exclusions(
    base: &[String],
    local: &[String],
    remote: &[String],
    field: &str,
) -> Result<Vec<String>> {
    if local == remote || remote == base {
        return Ok(local.to_vec());
    }
    if local == base {
        return Ok(remote.to_vec());
    }
    if local.starts_with(base) && remote.starts_with(base) {
        let (ours, theirs) = (&local[base.len()..], &remote[base.len()..]);
        if !ours.iter().chain(theirs).any(|glob| glob.starts_with('!')) {
            let mut merged = local.to_vec();
            let ours: std::collections::HashSet<_> = ours.iter().collect();
            merged.extend(theirs.iter().filter(|glob| !ours.contains(glob)).cloned());
            return Ok(merged);
        }
    }
    bail!(
        "enrollment conflict in {field}; both machines changed it in ways that cannot be combined (a removal or a `!glob`). Reconcile it in the repository metadata (`.mise-history/manifest.json`) so no glob is dropped, and keep every local exclusion in place until sync succeeds, so no excluded file is saved"
    )
}

/// Merge an enrollment entry's `exclude` or `include` list the way the
/// manifest's own `exclude` is merged. An absent list states nothing, which
/// is not an empty one, so unless all three sides state a list the lists are
/// compared whole.
fn merge_entry_globs(
    base: &Option<Vec<String>>,
    local: &Option<Vec<String>>,
    remote: &Option<Vec<String>>,
    field: &str,
) -> Result<Option<Vec<String>>> {
    if let (Some(base), Some(local), Some(remote)) = (base, local, remote) {
        return merge_exclusions(base, local, remote, field).map(Some);
    }
    if local == remote || remote == base {
        Ok(local.clone())
    } else if local == base {
        Ok(remote.clone())
    } else {
        bail!("enrollment conflict in {field}; reconcile repository metadata before syncing")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A reader that cannot see an entry's lists must refuse the
    /// manifest, not ignore them.** An older mise that skipped an
    /// unknown `include` would read the entry as covering its whole
    /// tree, and a rollback would then delete the files the list never
    /// selected — the checkpoint "did not hold" them because they were
    /// never selected, which is not the same as their being absent.
    /// `deny_unknown_fields` is what makes that impossible, so it is
    /// asserted here rather than assumed.
    #[test]
    fn a_reader_without_the_lists_refuses_the_manifest() {
        /// `Enrollment` exactly as a released mise declares it.
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReleasedEnrollment {
            path: String,
            autosave: bool,
            encrypt: bool,
            variants: Vec<crate::history::select::Variant>,
        }

        let plain = Enrollment {
            path: "home/.codex".into(),
            autosave: true,
            encrypt: false,
            allow_plaintext: None,
            variants: vec![],
            exclude: None,
            include: None,
            merge: None,
        };
        let json = serde_json::to_string(&plain).unwrap();
        let read: ReleasedEnrollment = serde_json::from_str(&json).unwrap();
        assert_eq!(read.path, "home/.codex");
        assert!(read.autosave);
        assert!(!read.encrypt);
        assert!(read.variants.is_empty());

        for entry in [
            Enrollment {
                include: Some(vec!["config.toml".into()]),
                ..plain.clone()
            },
            Enrollment {
                include: Some(vec![]),
                ..plain.clone()
            },
            Enrollment {
                exclude: Some(vec!["cache/**".into()]),
                ..plain.clone()
            },
            Enrollment {
                allow_plaintext: Some(true),
                ..plain.clone()
            },
        ] {
            let json = serde_json::to_string(&entry).unwrap();
            let error = serde_json::from_str::<ReleasedEnrollment>(&json)
                .expect_err("a released mise must refuse an entry it cannot fully read");
            assert!(
                error.to_string().contains("unknown field"),
                "unexpected refusal: {error}"
            );
        }
    }

    /// A portable path is counted the way a live one is, so the
    /// most-specific-owner rule cannot mean two things. A trailing or a
    /// doubled slash is not a component; counting it as one would rank
    /// `home/.config/` above `home/.config/mise`.
    #[test]
    fn a_portable_path_is_counted_the_way_a_live_path_is() {
        for path in [
            "home/.config/",
            "home//.config",
            "home/./.config",
            "home/.config",
            "home/.config/mise",
            "config/settings.toml",
            "home@linux/.zshrc",
        ] {
            assert_eq!(
                portable_components(path),
                std::path::Path::new(path).components().count(),
                "{path} is counted differently from the live path it names"
            );
        }
        assert_eq!(portable_components("home/.config/"), 2);
        assert_eq!(portable_components("home//.config"), 2);
        assert_eq!(portable_components("home/./.config"), 2);
        assert_eq!(portable_components("home/.config/mise"), 3);

        // and the deeper enrollment owns the path, whichever way the
        // shallower one is spelled
        let enroll = |path: &str| Enrollment {
            path: path.to_string(),
            autosave: true,
            ..Default::default()
        };
        let manifest = Manifest {
            enrollment: vec![enroll("home/.config"), enroll("home/.config/mise")],
            ..Default::default()
        };
        assert_eq!(
            manifest
                .owner("home/.config/mise/config.toml")
                .map(|entry| entry.path.as_str()),
            Some("home/.config/mise")
        );
    }

    #[test]
    fn future_format_is_reported_before_unknown_fields() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = HistoryRepo::open_or_init_in(temp.path())?.unwrap();
        for (json, message) in [
            (
                r#"{"format":2,"future_field":true}"#,
                "unsupported dotfile repository format 2",
            ),
            (r#"{"format":1,"future_field":true}"#, "unknown field"),
            (r#"{"format":1,"format":1}"#, "duplicate field"),
            (
                r#"{"format":1,"enrollment":[],"enrollment":[]}"#,
                "duplicate field",
            ),
        ] {
            let tree = repo.compose(
                &repo.mktree("")?,
                &[Overlay {
                    path: PATH.into(),
                    object: Some(("100644".into(), repo.hash_blob(json.as_bytes())?)),
                }],
            )?;
            assert!(
                Manifest::read(&repo, &tree)
                    .unwrap_err()
                    .to_string()
                    .contains(message)
            );
        }
        Ok(())
    }

    #[test]
    fn gix_reader_rejects_oversized_manifest() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = HistoryRepo::open_or_init_in(temp.path())?.unwrap();
        let tree = repo.compose(
            &repo.mktree("")?,
            &[Overlay {
                path: PATH.into(),
                object: Some((
                    "100644".into(),
                    repo.hash_blob(&vec![b' '; 4 * 1024 * 1024 + 1])?,
                )),
            }],
        )?;
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated())?;
        let tree = gix.find_tree(gix::ObjectId::from_hex(tree.as_bytes())?)?;
        assert!(
            Manifest::read_gix(&tree)
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
        Ok(())
    }

    /// A stale permission in an ancestor must not block a history whose tip
    /// is valid; the tip itself is still refused.
    #[test]
    fn history_scans_ignore_a_stale_permission_in_an_ancestor() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = HistoryRepo::open_or_init_in(temp.path())?.unwrap();
        let mut stale = Manifest::default();
        stale.permissions.insert("home/tools/private".into(), 0o700);
        let tree = repo.compose(
            &repo.mktree("")?,
            &[Overlay {
                path: PATH.into(),
                object: Some((
                    "100644".into(),
                    repo.hash_blob(&serde_json::to_vec(&stale)?)?,
                )),
            }],
        )?;
        let commit = repo.commit_tree(&tree, vec![], "stale")?;
        assert!(Manifest::read(&repo, &tree).is_err());
        let mut visited = 0;
        Manifest::read_distinct(&repo, &[commit], |_| {
            visited += 1;
            ControlFlow::Continue(())
        })?;
        assert_eq!(visited, 1);
        Ok(())
    }

    /// A long history repeats a few manifests; each is read once.
    #[test]
    fn read_distinct_visits_each_manifest_once_in_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = HistoryRepo::open_or_init_in(temp.path())?.unwrap();
        let empty = repo.mktree("")?;
        let manifest = |exclude: &str| Manifest {
            exclude: vec![exclude.into()],
            ..Default::default()
        };
        let mut commits = vec![];
        let mut parent: Option<String> = None;
        for exclude in ["a", "b", "a", "b", "c", "a"] {
            let tree = manifest(exclude).write(&repo, &empty)?;
            let commit =
                repo.commit_tree(&tree, parent.iter().map(String::as_str).collect(), "x")?;
            parent = Some(commit.clone());
            commits.push(commit);
        }
        commits.push(repo.commit_tree(&empty, vec![parent.as_deref().unwrap()], "no manifest")?);
        commits.reverse();

        let mut seen = vec![];
        Manifest::read_distinct(&repo, &commits, |manifest| {
            seen.push(manifest.exclude[0].clone());
            ControlFlow::Continue(())
        })?;
        assert_eq!(seen, ["a", "c", "b"]);

        let mut first = vec![];
        Manifest::read_distinct(&repo, &commits, |manifest| {
            first.push(manifest.exclude[0].clone());
            ControlFlow::Break(())
        })?;
        assert_eq!(first, ["a"]);
        Ok(())
    }

    #[test]
    fn permission_merge_is_per_path_and_rejects_divergence() {
        let base = Manifest {
            enrollment: vec![enrollment("home/configs")],
            permissions: BTreeMap::from([
                ("home/configs/a".into(), 0o600),
                ("home/configs/b".into(), 0o600),
            ]),
            ..Default::default()
        };
        let mut local = base.clone();
        let mut remote = base.clone();
        local.permissions.insert("home/configs/a".into(), 0o640);
        remote.permissions.insert("home/configs/b".into(), 0o400);
        let merged = Manifest::merge(&base, &local, &remote).unwrap();
        assert_eq!(merged.permissions["home/configs/a"], 0o640);
        assert_eq!(merged.permissions["home/configs/b"], 0o400);
        remote.permissions.insert("home/configs/a".into(), 0o660);
        assert!(Manifest::merge(&base, &local, &remote).is_err());
    }

    #[test]
    fn permissions_require_enrolled_paths_and_valid_bits() {
        let mut manifest = Manifest {
            enrollment: vec![enrollment("home/configs")],
            permissions: BTreeMap::from([("home/untracked".into(), 0o600)]),
            ..Default::default()
        };
        assert!(manifest.validate().is_err());
        manifest.remove_unenrolled_permissions();
        assert!(manifest.permissions.is_empty());
        manifest.permissions.insert("home/configs/a".into(), 0o4600);
        assert!(manifest.validate().is_err());
        // a directory between the root and an enrolled path is owned; the
        // root itself, a sibling, and another stream are not
        manifest.permissions.clear();
        manifest.enrollment = vec![enrollment("home/.claude/settings.json")];
        manifest.permissions.insert("home/.claude".into(), 0o700);
        manifest.validate().unwrap();
        for path in ["home", "home/.claudia", "home@linux/.claude"] {
            manifest.permissions.insert(path.into(), 0o700);
            assert!(manifest.validate().is_err(), "{path}");
            manifest.remove_unenrolled_permissions();
            assert_eq!(
                manifest.permissions,
                BTreeMap::from([("home/.claude".into(), 0o700)]),
                "{path}"
            );
        }
    }

    /// Tracking one file inside a private directory records that
    /// directory's mode, never home's.
    #[cfg(unix)]
    #[test]
    fn permission_capture_records_the_parents_of_a_tracked_file() {
        use super::super::tracked::TrackedEntry;
        use crate::files::{FileMode, FilePolicy};
        let mut manifest = Manifest {
            enrollment: vec![
                enrollment("home/.claude/settings.json"),
                enrollment("home/.claude/projects/notes"),
            ],
            ..Default::default()
        };
        let home = &*mise_util::dirs::HOME;
        let policy = FilePolicy::for_mode(FileMode::Track);
        let entries = vec![
            TrackedEntry::new(home.join(".claude/settings.json"), "track", policy),
            TrackedEntry::new(home.join(".claude/projects/notes"), "track", policy),
        ];
        let modes = BTreeMap::from([
            (mise_util::file::display_path(home), 0o700),
            (mise_util::file::display_path(home.join(".claude")), 0o700),
            (
                mise_util::file::display_path(home.join(".claude/settings.json")),
                0o600,
            ),
        ]);
        manifest.capture_permissions(&entries, &modes).unwrap();
        assert_eq!(
            manifest.permissions,
            BTreeMap::from([
                ("home/.claude".into(), 0o700),
                ("home/.claude/settings.json".into(), 0o600),
            ])
        );
        manifest.validate().unwrap();
        // the parent went back to the default: its record goes away
        let modes = BTreeMap::from([(
            mise_util::file::display_path(home.join(".claude/settings.json")),
            0o600,
        )]);
        manifest.capture_permissions(&entries, &modes).unwrap();
        assert_eq!(
            manifest.permissions,
            BTreeMap::from([("home/.claude/settings.json".into(), 0o600)])
        );
    }

    /// A stream marker lives only in the first component: a directory whose
    /// own name contains `@` is an ordinary containing directory, and its
    /// record is replaced on save like any other.
    #[cfg(unix)]
    #[test]
    fn a_directory_named_with_an_at_sign_returns_to_default() {
        use super::super::tracked::TrackedEntry;
        use crate::files::{FileMode, FilePolicy};
        let mut manifest = Manifest {
            enrollment: vec![enrollment("home/.private@work/settings.json")],
            ..Default::default()
        };
        let home = &*mise_util::dirs::HOME;
        let entries = vec![TrackedEntry::new(
            home.join(".private@work/settings.json"),
            "track",
            FilePolicy::for_mode(FileMode::Track),
        )];
        let modes = BTreeMap::from([(
            mise_util::file::display_path(home.join(".private@work")),
            0o700,
        )]);
        manifest.capture_permissions(&entries, &modes).unwrap();
        assert_eq!(
            manifest.permissions,
            BTreeMap::from([("home/.private@work".into(), 0o700)])
        );
        manifest.validate().unwrap();
        manifest
            .capture_permissions(&entries, &BTreeMap::new())
            .unwrap();
        assert!(manifest.permissions.is_empty());
    }

    /// A directory containing files of several streams is one filesystem
    /// object: it is recorded once, without a variant, and every stream
    /// replaces that record on save.
    #[cfg(unix)]
    #[test]
    fn a_containing_directory_is_recorded_once_across_streams() {
        use super::super::tracked::TrackedEntry;
        use crate::files::{FileMode, FilePolicy};
        let linux = Variant {
            os: vec!["linux".into()],
            ..Default::default()
        };
        let mut manifest = Manifest {
            enrollment: vec![
                enrollment("home/.claude/settings.json"),
                Enrollment {
                    variants: vec![linux],
                    ..enrollment("home/.claude/notes")
                },
            ],
            permissions: BTreeMap::from([("home@linux/.claude".into(), 0o700)]),
            ..Default::default()
        };
        // a per-stream record for a containing directory is not owned
        assert!(manifest.validate().is_err());
        manifest.remove_unenrolled_permissions();
        assert!(manifest.permissions.is_empty());
        let home = &*mise_util::dirs::HOME;
        let policy = FilePolicy::for_mode(FileMode::Track);
        let mut notes = TrackedEntry::new(home.join(".claude/notes"), "track", policy);
        notes.variant = Some("linux".into());
        let entries = vec![
            TrackedEntry::new(home.join(".claude/settings.json"), "track", policy),
            notes,
        ];
        let modes = BTreeMap::from([(mise_util::file::display_path(home.join(".claude")), 0o700)]);
        manifest.capture_permissions(&entries, &modes).unwrap();
        assert_eq!(
            manifest.permissions,
            BTreeMap::from([("home/.claude".into(), 0o700)])
        );
        manifest.validate().unwrap();
        // saving only the variant stream still replaces the shared record
        manifest
            .capture_permissions(&entries[1..], &BTreeMap::new())
            .unwrap();
        assert!(manifest.permissions.is_empty());
    }

    /// An inactive directory enrollment for another platform does not hide
    /// the record of that directory as the parent of an active file.
    #[cfg(unix)]
    #[test]
    fn an_inactive_directory_enrollment_keeps_the_parent_record() {
        use super::super::tracked::TrackedEntry;
        use crate::files::{FileMode, FilePolicy};
        let variant = |os: &str| Variant {
            os: vec![os.into()],
            ..Default::default()
        };
        let mut manifest = Manifest {
            enrollment: vec![
                Enrollment {
                    variants: vec![variant("macos")],
                    ..enrollment("home/.claude")
                },
                Enrollment {
                    variants: vec![variant("linux")],
                    ..enrollment("home/.claude/settings.json")
                },
            ],
            permissions: BTreeMap::from([
                ("home@macos/.claude".into(), 0o750),
                ("home/.claude".into(), 0o700),
            ]),
            ..Default::default()
        };
        manifest.validate().unwrap();
        manifest.remove_unenrolled_permissions();
        assert_eq!(manifest.permissions.len(), 2);
        // on Linux only the file is active: its parent is recorded in the
        // shared record and the macOS directory stream is left alone
        let home = &*mise_util::dirs::HOME;
        let mut entry = TrackedEntry::new(
            home.join(".claude/settings.json"),
            "track",
            FilePolicy::for_mode(FileMode::Track),
        );
        entry.variant = Some("linux".into());
        let modes = BTreeMap::from([(mise_util::file::display_path(home.join(".claude")), 0o700)]);
        manifest
            .capture_permissions(std::slice::from_ref(&entry), &modes)
            .unwrap();
        assert_eq!(
            manifest.permissions,
            BTreeMap::from([
                ("home@macos/.claude".into(), 0o750),
                ("home/.claude".into(), 0o700),
            ])
        );
        manifest.validate().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn permission_capture_preserves_inactive_streams() {
        use super::super::tracked::TrackedEntry;
        use crate::files::{FileMode, FilePolicy};
        let variants = vec![
            Variant {
                os: vec!["linux".into()],
                ..Default::default()
            },
            Variant {
                os: vec!["macos".into()],
                ..Default::default()
            },
        ];
        let mut manifest = Manifest {
            enrollment: vec![Enrollment {
                variants,
                ..enrollment("home/.config-file")
            }],
            permissions: BTreeMap::from([
                ("home@linux/.config-file".into(), 0o600),
                ("home@macos/.config-file".into(), 0o640),
            ]),
            ..Default::default()
        };
        let path = mise_util::dirs::HOME.join(".config-file");
        let mut entry =
            TrackedEntry::new(path.clone(), "track", FilePolicy::for_mode(FileMode::Track));
        entry.variant = Some("linux".into());
        manifest
            .capture_permissions(
                std::slice::from_ref(&entry),
                &BTreeMap::from([(mise_util::file::display_path(&path), 0o400)]),
            )
            .unwrap();
        assert_eq!(manifest.permissions["home@linux/.config-file"], 0o400);
        assert_eq!(manifest.permissions["home@macos/.config-file"], 0o640);
        manifest
            .capture_permissions(&[entry], &BTreeMap::new())
            .unwrap();
        assert!(!manifest.permissions.contains_key("home@linux/.config-file"));
        assert_eq!(manifest.permissions["home@macos/.config-file"], 0o640);
        manifest.validate().unwrap();
    }

    /// Two machines, or two config layers, can leave an entry with both
    /// settings. It stays readable, and git never merges the ciphertext.
    #[test]
    fn union_merge_is_inactive_while_an_entry_is_encrypted() {
        let base = Manifest {
            enrollment: vec![enrollment("home/notes")],
            recipients: vec!["age1example".into()],
            ..Default::default()
        };
        let mut encrypted = base.clone();
        encrypted.enrollment[0].encrypt = true;
        let mut union = base.clone();
        union.enrollment[0].merge = Some("union".into());

        assert!(union.union_merges("home/notes/index"));
        let both = Manifest::merge(&base, &encrypted, &union).unwrap();
        both.validate().unwrap();
        assert_eq!(both.enrollment[0].merge.as_deref(), Some("union"));
        assert!(!both.union_merges("home/notes/index"));
    }

    fn enrollment(path: &str) -> Enrollment {
        Enrollment {
            path: path.into(),
            autosave: true,
            encrypt: false,
            allow_plaintext: None,
            variants: vec![],
            exclude: None,
            include: None,
            merge: None,
        }
    }

    #[test]
    fn enrollment_merge_preserves_independent_additions_and_policy_changes() {
        let base = Manifest {
            enrollment: vec![enrollment("home/.shared")],
            ..Default::default()
        };
        let mut local = base.clone();
        local.enrollment[0].autosave = false;
        local.enrollment.push(enrollment("home/.local-added"));
        let mut remote = base.clone();
        remote.enrollment[0].encrypt = true;
        remote.enrollment.push(enrollment("home/.remote-added"));
        let merged = Manifest::merge(&base, &local, &remote).unwrap();
        assert_eq!(merged.enrollment.len(), 3);
        let shared = merged
            .enrollment
            .iter()
            .find(|entry| entry.path == "home/.shared")
            .unwrap();
        assert!(!shared.autosave && shared.encrypt);
        assert_eq!(merged, Manifest::merge(&base, &remote, &local).unwrap());
    }

    #[test]
    fn enrollment_removal_commutes_with_unrelated_addition_but_not_policy_edit() {
        let base = Manifest {
            enrollment: vec![enrollment("home/.removed")],
            ..Default::default()
        };
        let local = Manifest::default();
        let mut remote = base.clone();
        remote.enrollment.push(enrollment("home/.new"));
        let merged = Manifest::merge(&base, &local, &remote).unwrap();
        assert_eq!(merged.enrollment, vec![enrollment("home/.new")]);
        remote.enrollment[0].autosave = false;
        assert!(
            Manifest::merge(&base, &local, &remote)
                .unwrap_err()
                .to_string()
                .contains("home/.removed")
        );
    }

    #[test]
    fn independent_exclusion_additions_are_merged() {
        let list = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let base = Manifest {
            exclude: list(&["a"]),
            ..Manifest::default()
        };
        let (mut local, mut remote) = (base.clone(), base.clone());
        local.exclude = list(&["a", "y", "z"]);
        remote.exclude = list(&["a", "x", "z"]);
        let merged = Manifest::merge(&base, &local, &remote).unwrap();
        assert_eq!(merged.exclude, list(&["a", "y", "z", "x"]));
        // a negation depends on its position, so it never commutes
        local.exclude = list(&["a", "!y"]);
        assert!(Manifest::merge(&base, &local, &remote).is_err());
        // and neither does one added on the remote side
        let mut negated = base.clone();
        negated.exclude = list(&["a", "!y"]);
        assert!(Manifest::merge(&base, &remote, &negated).is_err());
        // a removal on one side and an addition on the other is a conflict
        local.exclude = vec![];
        let error = Manifest::merge(&base, &local, &remote).unwrap_err();
        assert!(error.to_string().contains("exclusions"), "{error}");
    }

    #[test]
    fn independent_entry_exclusion_additions_are_merged() {
        let list = |items: &[&str]| Some(items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let with = |exclude, include| {
            let mut entry = enrollment("home/.config/app");
            entry.exclude = exclude;
            entry.include = include;
            Manifest {
                enrollment: vec![entry],
                ..Manifest::default()
            }
        };
        let base = with(list(&["a"]), list(&["k"]));
        let local = with(list(&["a", "y"]), list(&["k", "l"]));
        let remote = with(list(&["a", "x"]), list(&["k", "m"]));
        let merged = Manifest::merge(&base, &local, &remote).unwrap();
        assert_eq!(merged.enrollment[0].exclude, list(&["a", "y", "x"]));
        assert_eq!(merged.enrollment[0].include, list(&["k", "l", "m"]));
        // a list one side never stated is compared whole
        let base = with(None, None);
        let local = with(list(&["y"]), None);
        let remote = with(list(&["x"]), None);
        assert!(Manifest::merge(&base, &local, &remote).is_err());
    }

    #[test]
    fn enrollment_security_policy_conflicts_are_not_silently_combined() {
        let base = Manifest::default();
        let mut local = base.clone();
        let mut remote = base.clone();
        local.recipients = vec!["recipient-a".into()];
        remote.recipients = vec!["recipient-b".into()];
        assert!(Manifest::merge(&base, &local, &remote).is_err());
        local.recipients.clear();
        remote.recipients.clear();
        local.enrollment = vec![enrollment("home/.new")];
        remote.enrollment = local.enrollment.clone();
        remote.enrollment[0].encrypt = true;
        assert!(Manifest::merge(&base, &local, &remote).is_err());
    }

    #[test]
    fn ordinary_commit_needs_only_explicit_portable_inventory() {
        let temp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temp.path()).unwrap().unwrap();
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: "home/.zshrc".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: "home/.zshrc".into(),
                    object: Some((
                        "100644".into(),
                        repo.hash_blob(b"export EDITOR=vim").unwrap(),
                    )),
                }],
            )
            .unwrap();
        let tree = manifest.write(&repo, &tree).unwrap();
        let commit = repo
            .commit_tree(&tree, vec![], "ordinary Git save")
            .unwrap();
        let record = repo.read_meta(&commit).unwrap();
        assert_eq!(record.description, "ordinary Git save");
        assert_eq!(record.tree.coverage.entries.len(), 1);
        assert_eq!(
            record.tree.coverage.entries[0].path,
            mise_util::file::display_path(mise_util::dirs::HOME.join(".zshrc"))
        );
        assert_eq!(record.tree.roots.len(), 1);
        assert_eq!(record.tree.roots[0].files, 1);
        assert!(record.operation.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn capture_carries_saved_files_of_an_enrollment_under_a_symlinked_parent() {
        let roots = crate::history::sync::layout::Roots::current();
        let temp = tempfile::tempdir_in(&roots.home).unwrap();
        let real = temp.path().join("real");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink("real", &alias).unwrap();
        let Some(repo) =
            HistoryRepo::open_or_init_in(temp.path().join("history").as_path()).unwrap()
        else {
            return;
        };
        let path = roots.branch_path(&alias.join("config"), None).unwrap();
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: path.clone(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let empty = repo.empty_object("tree").unwrap();
        let saved = repo.hash_blob(b"saved").unwrap();
        let prior = repo
            .compose(
                &empty,
                &[Overlay {
                    path: path.clone(),
                    object: Some(("100644".into(), saved.clone())),
                }],
            )
            .unwrap();
        let prior = manifest.write(&repo, &prior).unwrap();
        let parent = repo.commit_tree(&prior, vec![], "initial").unwrap();
        repo.update_ref(HistoryRepo::HISTORY_REF, &parent, None)
            .unwrap();
        // the capture skipped the entry, so its file is absent from the new tree
        let next = manifest.preserve_other_files(&repo, &empty).unwrap();
        assert_eq!(
            repo.object_at(&next, &path).unwrap(),
            Some(("100644".into(), saved))
        );
    }

    #[cfg(unix)]
    #[test]
    fn skipped_enrollment_keeps_only_declared_streams_and_nothing_beneath_a_captured_link() {
        let roots = crate::history::sync::layout::Roots::current();
        let temp = tempfile::tempdir_in(&roots.home).unwrap();
        std::fs::create_dir(temp.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", temp.path().join("alias")).unwrap();
        let Some(repo) =
            HistoryRepo::open_or_init_in(temp.path().join("history").as_path()).unwrap()
        else {
            return;
        };
        let path = roots
            .branch_path(&temp.path().join("alias/config"), None)
            .unwrap();
        let declared = Variant {
            os: vec!["declared-test-platform".into()],
            ..Default::default()
        };
        let removed = Variant {
            os: vec!["removed-test-platform".into()],
            ..Default::default()
        };
        let stream = |variant: &Variant| {
            let (root, rest) = path.split_once('/').unwrap();
            format!("{root}@{}/{rest}", variant.selector_name())
        };
        let (declared_path, removed_path) = (stream(&declared), stream(&removed));
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: path.clone(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![declared],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let empty = repo.empty_object("tree").unwrap();
        let blob = repo.hash_blob(b"saved").unwrap();
        let overlay = |path: &String| Overlay {
            path: path.clone(),
            object: Some(("100644".into(), blob.clone())),
        };
        let prior = repo
            .compose(&empty, &[overlay(&declared_path), overlay(&removed_path)])
            .unwrap();
        let prior = manifest.write(&repo, &prior).unwrap();
        let parent = repo.commit_tree(&prior, vec![], "initial").unwrap();
        repo.update_ref(HistoryRepo::HISTORY_REF, &parent, None)
            .unwrap();
        let next = manifest.preserve_other_files(&repo, &empty).unwrap();
        assert!(repo.object_at(&next, &declared_path).unwrap().is_some());
        assert!(repo.object_at(&next, &removed_path).unwrap().is_none());

        // a directory entry captured the parent as a link: the child is not carried
        let link_dir = declared_path.rsplit_once('/').unwrap().0.to_owned();
        let link = repo.hash_blob(b"real").unwrap();
        let captured = repo
            .compose(
                &empty,
                &[Overlay {
                    path: link_dir,
                    object: Some(("120000".into(), link)),
                }],
            )
            .unwrap();
        let next = manifest.preserve_other_files(&repo, &captured).unwrap();
        assert!(repo.object_at(&next, &declared_path).unwrap().is_none());
    }

    #[test]
    fn capture_preserves_inactive_variants_and_untracking_preserves_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let Some(repo) = HistoryRepo::open_or_init_in(temp.path()).unwrap() else {
            return;
        };
        let active = Variant {
            os: vec![std::env::consts::OS.into()],
            ..Default::default()
        };
        let inactive = Variant {
            os: vec!["other-test-platform".into()],
            ..Default::default()
        };
        let active_path = format!("home@{}/.zshrc", active.selector_name());
        let inactive_path = format!("home@{}/.zshrc", inactive.selector_name());
        let mut manifest = Manifest {
            enrollment: vec![Enrollment {
                path: "home/.zshrc".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![active, inactive],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let empty = repo.empty_object("tree").unwrap();
        let before = repo.hash_blob(b"before").unwrap();
        let after = repo.hash_blob(b"after").unwrap();
        let prior_tree = repo
            .compose(
                &empty,
                &[
                    Overlay {
                        path: active_path.clone(),
                        object: Some(("100644".into(), before.clone())),
                    },
                    Overlay {
                        path: inactive_path.clone(),
                        object: Some(("100755".into(), before.clone())),
                    },
                    Overlay {
                        path: "README.md".into(),
                        object: Some(("100644".into(), before.clone())),
                    },
                ],
            )
            .unwrap();
        let prior_tree = manifest.write(&repo, &prior_tree).unwrap();
        let parent = repo.commit_tree(&prior_tree, vec![], "initial").unwrap();
        repo.update_ref(HistoryRepo::HISTORY_REF, &parent, None)
            .unwrap();
        let captured = repo
            .compose(
                &empty,
                &[Overlay {
                    path: active_path.clone(),
                    object: Some(("100644".into(), after.clone())),
                }],
            )
            .unwrap();
        let next = manifest.preserve_other_files(&repo, &captured).unwrap();
        assert_eq!(
            repo.object_at(&next, &active_path).unwrap(),
            Some(("100644".into(), after))
        );
        assert_eq!(
            repo.object_at(&next, &inactive_path).unwrap(),
            Some(("100755".into(), before.clone()))
        );
        assert!(repo.object_at(&next, "README.md").unwrap().is_some());
        manifest.enrollment.clear();
        let untracked = manifest.preserve_other_files(&repo, &empty).unwrap();
        assert!(repo.object_at(&untracked, &active_path).unwrap().is_none());
        assert!(
            repo.object_at(&untracked, &inactive_path)
                .unwrap()
                .is_none()
        );
        assert!(repo.object_at(&untracked, "README.md").unwrap().is_some());
        assert_eq!(
            repo.object_at(&parent, &active_path).unwrap(),
            Some(("100644".into(), before))
        );
    }

    /// Another machine's stream is not this machine's to drop: a capture
    /// here carries it, and its permissions stay owned, although its name
    /// is known only to the machine that wrote it.
    #[test]
    fn capture_carries_other_machines_streams() {
        let temp = tempfile::tempdir().unwrap();
        let Some(repo) = HistoryRepo::open_or_init_in(temp.path()).unwrap() else {
            return;
        };
        let machine = Variant {
            machine: true,
            ..Default::default()
        };
        let own_path = format!("home@{}/.config/hypr/monitors.lua", machine.name().unwrap());
        let other_path = "home@machine-another-host-0a1b2c3d/.config/hypr/monitors.lua";
        assert_ne!(own_path, other_path);
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: "home/.config/hypr/monitors.lua".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![machine.clone()],
                exclude: None,
                include: None,
                merge: None,
            }],
            permissions: [(other_path.to_string(), 0o600)].into(),
            ..Default::default()
        };
        manifest.validate().unwrap();
        let empty = repo.empty_object("tree").unwrap();
        let own = repo.hash_blob(b"this machine").unwrap();
        let other = repo.hash_blob(b"another machine").unwrap();
        let prior_tree = repo
            .compose(
                &empty,
                &[Overlay {
                    path: other_path.into(),
                    object: Some(("100644".into(), other.clone())),
                }],
            )
            .unwrap();
        let prior_tree = manifest.write(&repo, &prior_tree).unwrap();
        let parent = repo.commit_tree(&prior_tree, vec![], "initial").unwrap();
        repo.update_ref(HistoryRepo::HISTORY_REF, &parent, None)
            .unwrap();
        let captured = repo
            .compose(
                &empty,
                &[Overlay {
                    path: own_path.clone(),
                    object: Some(("100644".into(), own.clone())),
                }],
            )
            .unwrap();
        let next = manifest.preserve_other_files(&repo, &captured).unwrap();
        assert_eq!(
            repo.object_at(&next, &own_path).unwrap(),
            Some(("100644".into(), own))
        );
        assert_eq!(
            repo.object_at(&next, other_path).unwrap(),
            Some(("100644".into(), other))
        );
        // a machine stream cannot be encrypted: other machines' streams
        // could not be listed to audit their history
        let mut encrypted = manifest.clone();
        encrypted.enrollment[0].encrypt = true;
        assert!(encrypted.validate().is_err());
        // nor share its entry with another variant
        let mut mixed = manifest;
        mixed.enrollment[0].variants.push(Variant {
            default: true,
            ..Default::default()
        });
        assert!(mixed.validate().is_err());
    }

    #[test]
    fn manifest_rejects_unportable_or_repeated_enrollment() {
        let enrollment = Enrollment {
            path: "home/.zshrc".into(),
            autosave: true,
            encrypt: false,
            allow_plaintext: None,
            variants: vec![],
            exclude: None,
            include: None,
            merge: None,
        };
        let mut manifest = Manifest {
            enrollment: vec![enrollment.clone()],
            ..Default::default()
        };
        manifest.validate().unwrap();
        manifest.enrollment.push(enrollment);
        assert!(manifest.validate().is_err());
        manifest.enrollment.pop();
        for path in [
            "fs/etc/passwd",
            "home/../x",
            "home/.git/config",
            "home/a\\b",
        ] {
            manifest.enrollment[0].path = path.into();
            assert!(manifest.validate().is_err());
        }
    }
    #[test]
    fn an_unparsable_enrollment_exclude_pattern_is_rejected() {
        let mut manifest = Manifest {
            enrollment: vec![Enrollment {
                path: "home/.codex".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: Some(vec!["sessions".into()]),
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        assert!(manifest.validate().is_ok());
        manifest.enrollment[0].exclude = Some(vec!["[".into()]);
        let error = manifest.validate().unwrap_err().to_string();
        assert!(error.contains("invalid exclude pattern"), "{error}");
        assert!(error.contains("home/.codex"), "{error}");
    }
}
