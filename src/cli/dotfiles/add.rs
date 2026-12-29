use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::PathBuf;

use jdx_err::{Result, bail};
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value};

use crate::config::config_file::ConfigFile;
use crate::config::config_file::is_path_trusted;
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::{
    Config, ConfigPathOptions, GlobalWriteSection, is_global_config, resolve_target_config_path,
};
use crate::file;
use crate::path::PathExt;
use crate::system;
use crate::system::files::{FileManifest, FileMode, FileRequest};
use crate::system::history::OperationScope;
use crate::system::history::journal;
use crate::ui::prompt;

use super::dir_capture::{Captured, DirCapture};

/// Start deploying a file, or copy its edits back to the source
///
/// For a target that is not managed yet, saves its contents as a source under
/// `dotfiles.root` (or at the path given with `--source`), adds a `[dotfiles]`
/// entry, and applies it unless you pass `--no-apply`. For a target that is
/// already managed, updates its source from the live file. `--dry-run` previews
/// the source and config changes without writing them.
///
/// A target inside the tree of a dotfile group is captured into that group's
/// source instead, without a new `[dotfiles]` entry: the deepest group whose
/// target contains it, or the one named with `--group`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise dot add ~/.zshrc",
        help = "Start managing ~/.zshrc from your dotfiles directory"
    ),
    example(
        "mise dot add --mode copy ~/.config/starship.toml",
        help = "Copy the file into place instead of symlinking it"
    ),
    example(
        "mise dot add --source dotfiles/gitconfig ~/.gitconfig",
        help = "Choose where the source is stored"
    ),
    example(
        "mise dot add --group home ~/.config/starship.toml",
        help = "Capture the file into a dotfile group's tree"
    ),
    example(
        "mise dot add --changed",
        help = "Copy edits of every changed copy-mode file back to its source"
    )
)]
pub(crate) struct DotfilesAdd {
    /// Targets to add or update
    #[usage(value_name = "TARGET")]
    pub(super) targets: Vec<String>,

    /// Update the sources of every changed file managed in copy mode
    #[usage(long)]
    pub(super) changed: bool,

    /// Overwrite existing sources without prompting
    #[usage(long, short)]
    pub(super) force: bool,

    /// Write to the global config (the default)
    ///
    /// New entries go to the `write_targets.dotfiles` file when that setting is
    /// set.
    #[usage(long, short, conflicts = ["local", "path"])]
    pub(super) global: bool,

    /// Write to the project config instead of the global config
    #[usage(long, short, conflicts = ["global", "path"])]
    pub(super) local: bool,

    /// Mode for a target that is not managed yet: symlink, symlink-each, copy, or
    /// template (default: the `dotfiles.default_mode` setting)
    ///
    /// A target that is already managed keeps its mode.
    #[usage(long, short)]
    pub(super) mode: Option<String>,

    /// Print the config and source changes without writing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Add the entry without applying it
    #[usage(long)]
    pub(super) no_apply: bool,

    /// Write to this config file or directory
    // No `--file` alias here: `-f` on this command is `--force`, and `targets` accepts any
    // string, so `-f <path>` silently adds the config file as a dotfile instead of writing
    // to it. See `mise unset --path` for the commands where the short form is free.
    #[usage(long, short, value_name = "PATH", conflicts = ["global", "local"])]
    pub(super) path: Option<PathBuf>,

    /// Source path to use for a single target
    ///
    /// A relative path starts from the current directory. The entry records it
    /// relative to the config file's directory when it lies inside it, and as
    /// an absolute path otherwise.
    #[usage(long, short, value_name = "PATH")]
    pub(super) source: Option<PathBuf>,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    pub(super) yes: bool,

    /// Prompt for `[bootstrap.secrets]` values that templates need and the
    /// environment does not set
    #[usage(long)]
    pub(super) prompt_secrets: bool,

    /// Capture into the tree of this dotfile group
    #[usage(long, value_name = "NAME", conflicts = ["source"])]
    pub(super) group: Option<String>,
}

impl DotfilesAdd {
    /// Validate and capture the requested targets as one transactional update.
    pub(crate) async fn run(mut self) -> Result<()> {
        for target in &mut self.targets {
            *target = system::files::target_arg_from_cwd(target)?;
        }
        let mode = self.validate()?;
        OperationScope::wrap("bootstrap dotfiles add", self.dry_run, self.run_inner(mode)).await
    }

    fn validate(&self) -> Result<FileMode> {
        if self.changed && !self.targets.is_empty() {
            bail!("--changed does not accept target arguments");
        }
        if !self.changed && self.targets.is_empty() {
            bail!("at least one target or --changed is required");
        }
        if self.source.is_some() && self.targets.len() != 1 {
            bail!("--source can only be used with one target");
        }
        match self.mode.as_deref() {
            Some("track" | "track-local") => bail!(
                "`--mode track` tracks a file where it is and takes no source; use `mise dot track <path>`"
            ),
            Some("absent") => bail!(
                "`--mode absent` removes a file rather than capturing it; declare `mode = \"absent\"` in [dotfiles]"
            ),
            // capturing would copy the secret into the dotfiles root as plaintext
            Some("fnox") => bail!(
                "`--mode fnox` takes no source; store the file with `fnox set --file <path>` and declare `mode = \"fnox\"` in [dotfiles]"
            ),
            Some(mode) => {
                FileMode::parse(mode).ok_or_else(|| jdx_err::err!("unknown dotfile mode: {mode}"))
            }
            None => Ok(system::files::default_mode()),
        }
    }

    async fn run_inner(mut self, mode: FileMode) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let managed = system::files::files_from_config(&config)?;
        if self.changed {
            for req in &managed {
                if req.mode != FileMode::Copy {
                    continue;
                }
                let mut changed = vec![];
                if req.source.is_dir() {
                    // a group's tree captures file by file; other directory
                    // copies are not captured by --changed
                    if req.group.is_some() && req.target.is_dir() {
                        // a group that cannot be walked must not hide the others
                        let files = match system::files::directory_source_files(req) {
                            Ok(files) => files,
                            Err(err) => {
                                warn!(
                                    "dotfiles: skipped group {}: {err}",
                                    req.group.as_deref().unwrap_or_default()
                                );
                                vec![]
                            }
                        };
                        for (source, target) in files {
                            if source.is_file()
                                && !source.is_symlink()
                                && target.is_file()
                                && !target.is_symlink()
                                && is_changed(&source, &target)?
                            {
                                changed.push(target.to_string_lossy().to_string());
                            }
                        }
                    }
                } else if req.target.is_file()
                    && !req.target.is_symlink()
                    && matches!(
                        system::files::check(&config, req, &secrets)?,
                        system::files::FileState::Differs(_)
                    )
                {
                    changed.push(req.target_raw.clone());
                }
                if changed.is_empty() {
                    continue;
                }
                if !is_global_config(&req.origin.config) && !is_path_trusted(&req.origin.config) {
                    bail!(
                        "--changed requires trusted configuration: {}",
                        req.origin.config.display_user()
                    );
                }
                self.targets.extend(changed);
            }
            if self.targets.is_empty() {
                super::warn_if_dotfiles_ignored(&config);
                info!("dotfiles: no changed copy-mode files");
                return Ok(());
            }
        }
        let config_path = resolve_target_config_path(ConfigPathOptions {
            global: self.global || !self.local,
            path: self.path.clone(),
            env: None,
            cwd: None,
            prefer_toml: true,
            prevent_home_local: true,
            global_write_section: (self.global || !self.local)
                .then_some(GlobalWriteSection::Dotfiles),
            read_only: self.dry_run,
            ..Default::default()
        })?;

        let mut planned = vec![];
        let managed_edits = system::edits::edits_from_config(&config)?;
        let mut deployed_files = HashMap::new();
        for target_raw in &self.targets {
            let target = system::files::resolve_target_arg(target_raw)
                .components()
                .collect::<PathBuf>();
            if target.is_relative() {
                bail!("{target_raw}: target must be absolute or start with ~/");
            }
            if managed
                .iter()
                .any(|req| req.mode == FileMode::Permissions && req.target == target)
            {
                bail!(
                    "{target_raw}: only its permissions are managed; remove that permissions-only [dotfiles] entry, or give it a source, before adding the file"
                );
            }
            if managed_edits.iter().any(|req| {
                system::files::matches_target(
                    &req.path,
                    &req.path_raw,
                    std::slice::from_ref(target_raw),
                )
            }) {
                bail!(
                    "{target_raw}: target is already managed by [dotfiles] edits; remove or rename those entries before adding a whole-file dotfile"
                );
            }
            // a track entry only records history; an entry or group declared
            // beside it still owns the source to capture into
            let existing = managed.iter().find(|req| {
                req.mode != FileMode::Track
                    && system::files::matches_target(
                        &req.target,
                        &req.target_raw,
                        std::slice::from_ref(target_raw),
                    )
            });
            if let Some(req) = existing
                && req.mode == FileMode::Absent
            {
                bail!(
                    "{target_raw}: declared absent in {}; remove that entry before adding the file",
                    req.origin.config.display_user()
                );
            }
            if let Some(req) = existing
                && req.mode == FileMode::Fnox
            {
                bail!(
                    "{target_raw}: stored in fnox by {}; change it with `mise dot edit {target_raw}`",
                    req.origin.config.display_user()
                );
            }
            // inline content has no source file to capture into
            if let Some(req) = existing
                && req.mode == FileMode::Content
            {
                bail!(
                    "{target_raw}: declared with inline content in {}; change it with `mise dot edit {target_raw}`",
                    req.origin.config.display_user()
                );
            }
            // capturing a directory copies every file under it, secrets too,
            // and a symlink can reach a fnox target under another name
            let canonical =
                |path: &std::path::Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let target_canonical = canonical(&target);
            if let Some(req) = managed.iter().find(|req| {
                req.mode == FileMode::Fnox
                    && (req.target.starts_with(&target)
                        || canonical(&req.target).starts_with(&target_canonical))
            }) {
                bail!(
                    "{target_raw}: reaches {}, which {} stores in fnox; capturing it would copy the secret into the dotfiles root, so add the other files one at a time",
                    req.target.display_user(),
                    req.origin.config.display_user()
                );
            }
            // capturing copies the target tree into the source verbatim,
            // which would store `.bashrc` where the entry reads `dot-bashrc`
            if let Some(req) = existing
                && req.dot_prefix
            {
                bail!(
                    "{target_raw}: declared with dot_prefix in {}; edit its source {} directly",
                    req.origin.config.display_user(),
                    req.source.display_user()
                );
            }
            // capturing copies the rendered target over the source, which
            // drops the template code and stores any `exec()` output in it
            if let Some(req) = existing
                && req.mode == FileMode::Template
                && !self.force
            {
                bail!(
                    "{target_raw}: declared as a template in {}; edit its source {} directly, or pass --force to overwrite it with the rendered file",
                    req.origin.config.display_user(),
                    req.source.display_user()
                );
            }
            // a path inside a group's tree is captured into its source
            let routed = match existing {
                Some(_) => {
                    if let Some(group) = &self.group {
                        warn!(
                            "dotfiles: {target_raw} is already managed by its own entry; --group {group} was ignored"
                        );
                    }
                    None
                }
                None if self.source.is_some() => None,
                None => {
                    system::dotfile_groups::route_add(&managed, &target, self.group.as_deref())?
                }
            };
            if existing.is_none()
                && managed
                    .iter()
                    .any(|req| req.mode == FileMode::Track && req.target == target)
            {
                // a group only counts if it already deploys this file: one
                // that merely covers the path must not take a tracked file in,
                // and a tracked directory would replace the group's subtree
                let deployed = match routed {
                    // a live directory can sit where the source holds a file
                    Some(req) if req.source.is_dir() && !target.is_dir() => {
                        // walked once per request, however many files it takes;
                        // groups from two roots can share a name and a target
                        let files = match deployed_files.entry(std::ptr::from_ref(req)) {
                            Entry::Occupied(entry) => entry.into_mut(),
                            Entry::Vacant(entry) => entry.insert(
                                system::files::directory_source_files(req)?
                                    .into_iter()
                                    .map(|(_, deployed)| deployed)
                                    .collect::<HashSet<_>>(),
                            ),
                        };
                        files.contains(&target)
                    }
                    _ => false,
                };
                if !deployed {
                    bail!(
                        "{target_raw}: tracked in place; pass `--mode copy` after `mise dot untrack {target_raw}` to seed a source instead"
                    );
                }
            }
            if let Some(req) = routed {
                // the group deploys only what Git's index lists, so a file
                // moved into its source would not be linked back
                if req.manifest == Some(FileManifest::Git) {
                    bail!(
                        "{target_raw}: dotfile group {} deploys only files in Git's index (manifest = \"git\"); copy it into {} and `git add` it instead",
                        req.group.as_deref().unwrap_or_default(),
                        req.source.display_user()
                    );
                }
                let rel = target.strip_prefix(&req.target)?;
                if self.mode.is_some() && req.mode != mode {
                    warn!(
                        "dotfiles: {target_raw} belongs to group {} with mode {}; --mode {} was ignored",
                        req.group.as_deref().unwrap_or_default(),
                        req.mode.name(),
                        mode.name()
                    );
                }
                let source = req.source.join(system::dotfile_groups::source_rel_for(
                    &req.source,
                    rel,
                    req.dot_prefix,
                ));
                // capturing the target would put a file in place of the
                // source's own link
                if req.mode == FileMode::Copy && source.is_symlink() {
                    let replaces = std::fs::symlink_metadata(&target).is_ok()
                        && !same_file(&target, &source)
                        && !deploys_link_as(req, &source, &target)?
                        && replaces_link(&source, &target, self.force)?;
                    if !replaces {
                        info!(
                            "dotfiles: {target_raw} comes from a symlink in group {}, nothing to capture; `mise dot apply` deploys it",
                            req.group.as_deref().unwrap_or_default()
                        );
                        continue;
                    }
                }
                let kept_links = source_links_to_keep(req, &source, &target, self.force)?;
                let item = PlannedAdd {
                    target_raw: normalized_target_raw(&target),
                    source,
                    source_spelling: None,
                    target,
                    mode: req.mode,
                    implied_source: true,
                    explicit_mode: false,
                    already_managed: Some(req.clone()),
                    group_capture: true,
                    kept_links,
                };
                if !planned
                    .iter()
                    .any(|planned: &PlannedAdd| planned.target == item.target)
                {
                    planned.push(item);
                }
                continue;
            }
            let mut source_spelling = None;
            let source = if let Some(req) = existing {
                req.source.clone()
            } else if let Some(source) = &self.source {
                // the path would be created as written, while the config reads
                // it as a template
                if mise_util::tera::contains_template_syntax(&source.to_string_lossy()) {
                    bail!(
                        "--source takes a path, not a template; add the file, then write the template as `source` in [dotfiles]"
                    );
                }
                let resolved = system::files::resolve_source_arg(source)?;
                source_spelling = config_relative_source(source, &resolved, &config_path);
                resolved
            } else {
                system::files::implied_source(&target)?
            };
            let write_mode = existing.map(|req| req.mode).unwrap_or(mode);
            if let Some(req) = existing
                && self.mode.is_some()
                && req.mode != mode
            {
                warn!(
                    "dotfiles: {} is already managed with mode {}; --mode {} was ignored",
                    target_raw,
                    req.mode.name(),
                    mode.name()
                );
            }
            let kept_links = match existing {
                Some(req) => source_links_to_keep(req, &req.source, &req.target, self.force)?,
                None => vec![],
            };
            let item = PlannedAdd {
                target_raw: normalized_target_raw(&target),
                target,
                source,
                source_spelling,
                mode: write_mode,
                implied_source: self.source.is_none(),
                explicit_mode: self.mode.is_some(),
                already_managed: existing.cloned(),
                group_capture: false,
                kept_links,
            };
            // Wildcard expansion and equivalent spellings can resolve more
            // than one argument to the same config key. The eventual config
            // write is unique by target, so plan its filesystem work once too.
            if !planned
                .iter()
                .any(|planned: &PlannedAdd| planned.target == item.target)
            {
                planned.push(item);
            }
        }

        let mut prospective = managed.clone();
        for item in &planned {
            if let Some(existing) = &item.already_managed
                && let Some(index) = prospective.iter().position(|request| {
                    request.target == existing.target
                        && request.source == existing.source
                        && request.mode == existing.mode
                        && request.origin.config == existing.origin.config
                })
            {
                prospective.remove(index);
            }
            prospective.push(item.validation_request(&config_path));
        }
        system::files::validate_composed_file_footprints(&prospective)?;

        if self.dry_run {
            for item in &planned {
                if item.already_managed.is_none() {
                    miseprintln!(
                        "{}: \"{}\" = {}",
                        config_path.display_user(),
                        item.target_raw,
                        inline_entry(item)
                    );
                }
                if item.target.exists() {
                    miseprintln!(
                        "cp {} {}",
                        item.target.display_user(),
                        item.source.display_user()
                    );
                }
                if !self.no_apply {
                    miseprintln!("{}", describe_apply(item));
                }
            }
            return Ok(());
        }

        let backup_dir = tempfile::tempdir()?;
        let original_config = if config_path.exists() {
            Some(file::read(&config_path)?)
        } else {
            None
        };
        let mut source_backups = vec![];
        let mut target_backups = vec![];
        let mut moved_targets = vec![];
        let mut captured = Captured::default();
        let mut restored_sources = vec![];
        let mut apply_started = false;
        let result = (|| -> Result<()> {
            let mut accepted = vec![];
            let mut updated_targets = vec![];
            let mut apply_requests = vec![];
            for (index, item) in planned.iter().enumerate() {
                if item.target.exists() && !same_file(&item.target, &item.source) {
                    let request = item.managed_request(&config_path);
                    let capture = item.selects_files(&request).then(|| {
                        system::files::DirectoryCapture::new(
                            &request,
                            &managed,
                            &item.target,
                            &item.source,
                        )
                    });
                    // an interrupted move leaves only excluded files in the
                    // live directory, and maybe a new entry in the config; the
                    // source it filled must not be emptied for them. In copy
                    // mode nothing is moved, so there the others were removed
                    // on purpose. With links that looks the same as an
                    // interruption, and losing the files would be worse than
                    // linking them again.
                    let resumes = item.mode == FileMode::SymlinkEach && item.source.exists();
                    let keep_source = match &capture {
                        Some(capture) if resumes => capture.holds_only_excluded()?,
                        _ => false,
                    };
                    // `capture_git_manifest` compares each file itself
                    let git_manifest = item.already_managed.as_ref().filter(|request| {
                        request.manifest == Some(FileManifest::Git) && !item.group_capture
                    });
                    let dir_capture = if git_manifest.is_some() || keep_source {
                        None
                    } else {
                        DirCapture::plan(
                            &request,
                            capture.as_ref(),
                            item.mode,
                            // it was deployed from there, or a path before it
                            // in this command is stored there
                            item.already_managed.is_some() && !item.group_capture
                                || captured.is_in(&item.source),
                            &item.target,
                            &item.source,
                        )?
                    };
                    let move_before_apply = item.mode == FileMode::Symlink
                        || (item.mode == FileMode::SymlinkEach
                            && (item.already_managed.is_none()
                                || item.group_capture
                                || dir_capture.is_some()));
                    if item.source.exists()
                        && !keep_source
                        && !dir_capture.as_ref().is_some_and(DirCapture::is_empty)
                        && !self.force
                        && prompt::should_ask(self.yes)
                    {
                        let ok = prompt::confirm(format!(
                            "dotfiles: overwrite source {} from {}?",
                            item.source.display_user(),
                            item.target.display_user()
                        ))?
                        .is_yes();
                        if !ok {
                            info!("dotfiles: skipped {}", item.target_raw);
                            continue;
                        }
                    }
                    let source = dir_capture
                        .as_ref()
                        .map_or(&item.source, |capture| &capture.root);
                    let source_backup = backup_dir.path().join("sources").join(index.to_string());
                    source_backups.push((source.clone(), backup_path(source, &source_backup)?));
                    let moves = !self.no_apply && move_before_apply && !item.target.is_symlink();
                    if !keep_source {
                        captured.check(&item.target, &item.source, dir_capture.as_ref(), moves)?;
                    }
                    // a link in the source can lead to a secret outside it
                    if let Some(capture) = &dir_capture
                        && let Some(req) = managed.iter().find(|req| {
                            req.mode == FileMode::Fnox && capture.copies_from(&req.target)
                        })
                    {
                        bail!(
                            "{}: a link in it reaches {}, which {} stores in fnox; capturing it would copy the secret into the dotfiles root, so remove the link first",
                            item.target_raw,
                            req.target.display_user(),
                            req.origin.config.display_user()
                        );
                    }
                    // the source's own excluded files, which replacing it
                    // would lose
                    let own_excluded = match &capture {
                        Some(capture)
                            if dir_capture.is_none()
                                && item.source.is_dir()
                                && !file::is_symlink_or_junction(&item.source) =>
                        {
                            capture.excluded_in_source()?
                        }
                        _ => vec![],
                    };
                    if let Some(capture) = &capture
                        && keep_source
                    {
                        target_backups.push((
                            item.target.clone(),
                            backup_path(
                                &item.target,
                                &backup_dir.path().join("targets").join(index.to_string()),
                            )?,
                        ));
                        info!(
                            "dotfiles: {} holds only excluded files, keeping {}",
                            item.target.display_user(),
                            item.source.display_user()
                        );
                        warn_left_excluded(item, capture, own_excluded);
                    } else if moves {
                        let pending = journal::begin_changes(
                            "dotfiles",
                            &item.target_raw,
                            [item.target.clone(), source.clone()],
                        )?;
                        let entries = capture
                            .as_ref()
                            .map(|capture| capture.deployed_entries())
                            .unwrap_or_default();
                        if item.mode == FileMode::SymlinkEach {
                            // apply links the rest of the source too, and
                            // keeps what it wrote when it fails
                            for path in missing_targets(&item.managed_request(&config_path))? {
                                target_backups.push((path, PathBackup::Missing));
                            }
                        }
                        if let Some(capture) = &dir_capture {
                            capture.move_live(&source_backup, &mut moved_targets)?;
                            // a directory that an entry in this one links whole
                            for entry in &entries {
                                if entry.mode == FileMode::Symlink
                                    && entry.target.is_dir()
                                    && !file::is_symlink_or_junction(&entry.target)
                                {
                                    moved_targets.push(stage_target(&entry.target, &entry.source)?);
                                }
                            }
                            if item.mode == FileMode::Symlink {
                                // only links into the source are left, and the
                                // whole directory becomes a link
                                moved_targets.push(stage_target(&item.target, source)?);
                            } else {
                                // apply can rewrite them, as relative links say
                                for link in &capture.linked {
                                    target_backups.push((
                                        link.clone(),
                                        PathBackup::Symlink(file::SavedLink::read(link)?),
                                    ));
                                }
                            }
                        } else {
                            remove_path(&item.source)?;
                            move_target(&item.target, &item.source, &mut moved_targets)?;
                        }
                        if let Some(capture) = &capture
                            && dir_capture.is_none()
                        {
                            put_back_excluded(
                                capture.excluded_from_capture()?,
                                item,
                                &mut moved_targets,
                            )?;
                            for (from, to) in capture.respelled() {
                                if respell(&item.source, from, to)? {
                                    moved_targets.push(MovedTarget {
                                        target: from.clone(),
                                        source: to.clone(),
                                        recovery: None,
                                    });
                                }
                            }
                            restore_own_excluded(
                                capture,
                                own_excluded,
                                source_backups.last(),
                                &mut restored_sources,
                            )?;
                        }
                        // these moved with the directory they are in
                        apply_requests.extend(
                            entries
                                .into_iter()
                                .filter(|req| req.content.is_some() || req.source.exists()),
                        );
                        journal::commit_changes(pending);
                        if dir_capture.as_ref().is_some_and(DirCapture::is_empty) {
                            info!(
                                "dotfiles: {} already holds everything in {}",
                                item.source.display_user(),
                                item.target.display_user()
                            );
                        } else {
                            info!(
                                "dotfiles: moved {} to {}",
                                item.target.display_user(),
                                item.source.display_user()
                            );
                        }
                    } else {
                        target_backups.push((
                            item.target.clone(),
                            backup_path(
                                &item.target,
                                &backup_dir.path().join("targets").join(index.to_string()),
                            )?,
                        ));
                        if let Some(request) = git_manifest {
                            system::files::capture_git_manifest(request)?;
                        } else if let Some(capture) = &dir_capture {
                            capture.copy_live(&source_backup)?;
                        } else {
                            system::files::copy_path(&item.target, &item.source)?;
                            if let Some(capture) = &capture {
                                for rel in capture.excluded_from_capture()? {
                                    let copied = item.source.join(rel);
                                    with_owner_access(copied.parent(), || remove_path(&copied))?;
                                }
                                for (from, to) in capture.respelled() {
                                    respell(&item.source, from, to)?;
                                }
                                restore_own_excluded(
                                    capture,
                                    own_excluded,
                                    source_backups.last(),
                                    &mut restored_sources,
                                )?;
                            }
                        }
                        for (link, saved) in &item.kept_links {
                            remove_path(link)?;
                            saved.write(link)?;
                        }
                        info!(
                            "dotfiles: copied {} to {}",
                            item.target.display_user(),
                            item.source.display_user()
                        );
                    }
                    if git_manifest.is_none() && !keep_source {
                        captured.record(&item.target, &item.source, dir_capture.as_ref());
                    }
                } else if !item.source.exists() {
                    target_backups.push((
                        item.target.clone(),
                        backup_path(
                            &item.target,
                            &backup_dir.path().join("targets").join(index.to_string()),
                        )?,
                    ));
                    source_backups.push((item.source.clone(), PathBackup::Missing));
                    if let Some(parent) = item.source.parent() {
                        file::create_dir_all(parent)?;
                    }
                    file::write(&item.source, "")?;
                    info!("dotfiles: created {}", item.source.display_user());
                } else if !self.no_apply {
                    if item.mode == FileMode::SymlinkEach && item.source.is_dir() {
                        // an add interrupted right after its move left no live
                        // directory at all
                        let request = item.managed_request(&config_path);
                        if request.manifest.is_none() {
                            let capture = system::files::DirectoryCapture::new(
                                &request,
                                &managed,
                                &item.target,
                                &item.source,
                            );
                            warn_left_excluded(item, &capture, capture.excluded_in_source()?);
                        }
                    }
                    target_backups.push((
                        item.target.clone(),
                        backup_path(
                            &item.target,
                            &backup_dir.path().join("targets").join(index.to_string()),
                        )?,
                    ));
                }
                if item.group_capture {
                    info!(
                        "dotfiles: added {} to group {}",
                        item.target_raw,
                        item.already_managed
                            .as_ref()
                            .and_then(|req| req.group.as_deref())
                            .unwrap_or_default()
                    );
                } else if item.already_managed.is_some() {
                    updated_targets.push(item.target_raw.as_str());
                }
                accepted.push(item);
                // --changed captures live edits that already match the target, and
                // applying the whole group would overwrite an edit whose
                // capture the user declined
                if self.changed && item.group_capture {
                    continue;
                }
                // files captured into one group tree apply it once
                let request = item.managed_request(&config_path);
                if !apply_requests.iter().any(|existing: &FileRequest| {
                    existing.target == request.target
                        && existing.source == request.source
                        && existing.mode == request.mode
                }) {
                    apply_requests.push(request);
                }
            }

            let apply_opts = system::files::ApplyOpts {
                dry_run: false,
                verbose: false,
                force: false,
                force_hint: "run `mise dot apply --force`",
                yes: true,
            };
            let apply_plan = if !self.no_apply && !apply_requests.is_empty() {
                let mut active_after_add = managed.clone();
                for item in &accepted {
                    if let Some(existing) = &item.already_managed
                        && let Some(index) = active_after_add.iter().position(|request| {
                            request.target == existing.target
                                && request.source == existing.source
                                && request.mode == existing.mode
                                && request.origin.config == existing.origin.config
                        })
                    {
                        active_after_add.remove(index);
                    }
                    active_after_add.push(item.managed_request(&config_path));
                }
                Some(system::files::plan_apply_with_active(
                    &config,
                    &apply_requests,
                    &active_after_add,
                    &apply_opts,
                    &secrets,
                )?)
            } else {
                None
            };

            let added_targets = accepted
                .iter()
                .filter(|item| item.already_managed.is_none())
                .collect::<Vec<_>>();
            if !added_targets.is_empty() {
                if !config_path.exists() {
                    let cf = MiseToml::init(&config_path);
                    cf.save()?;
                }
                let raw = file::read_to_string(&config_path)?;
                let mut doc: DocumentMut = raw.parse()?;
                ensure_dotfiles_table(&mut doc);
                for item in &added_targets {
                    write_entry(&mut doc, item);
                }
                sort_dotfiles_table(&mut doc);
                file::write(&config_path, doc.to_string())?;
                for item in &added_targets {
                    info!(
                        "dotfiles: added {} to {}",
                        item.target_raw,
                        config_path.display_user()
                    );
                }
            }
            if !updated_targets.is_empty() {
                info!("dotfiles: updated {}", updated_targets.join(", "));
            }
            if let Some(plan) = apply_plan {
                apply_started = true;
                system::files::execute_apply(&config, plan, &apply_opts, &mut vec![])?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            if let Err(rollback_err) = rollback_add(
                &source_backups,
                &target_backups,
                &mut moved_targets,
                &restored_sources,
                apply_started,
                &config_path,
                original_config.as_deref(),
            ) {
                bail!(
                    "{err}\ndotfiles: rollback failed: {rollback_err}\ndotfiles: backups kept in {}",
                    backup_dir.keep().display_user()
                );
            }
            return Err(err);
        }
        Ok(())
    }
}

/// Move a live path into the source, recording it in `moved` so that a failed
/// add can put it back.
pub(super) fn move_target(
    target: &std::path::Path,
    source: &std::path::Path,
    moved: &mut Vec<MovedTarget>,
) -> Result<()> {
    if let Some(parent) = source.parent() {
        file::create_dir_all(parent)?;
    }
    match file::try_rename(target, source) {
        Ok(()) => moved.push(MovedTarget {
            target: target.to_path_buf(),
            source: source.to_path_buf(),
            recovery: None,
        }),
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
            let staged = stage_target(target, source)?;
            let original = staged
                .recovery
                .as_ref()
                .map(|dir| dir.path().join("target"));
            moved.push(staged);
            let original = original.expect("a staged target has a recovery directory");
            if file::is_symlink_or_junction(&original) {
                file::SavedLink::read(&original)?.write(source)?;
            } else {
                system::files::copy_path(&original, source)?;
            }
        }
        Err(err) => bail!(
            "failed rename: {} -> {}: {err}",
            target.display_user(),
            source.display_user()
        ),
    }
    Ok(())
}

/// Take `target` out of its place, keeping the original on its own filesystem
/// until the entire transaction succeeds. This makes rollback an atomic rename
/// instead of another potentially failing recursive removal.
pub(super) fn stage_target(
    target: &std::path::Path,
    source: &std::path::Path,
) -> Result<MovedTarget> {
    let parent = target.parent().ok_or_else(|| {
        jdx_err::err!(
            "cannot stage target without a parent: {}",
            target.display_user()
        )
    })?;
    let recovery = tempfile::Builder::new()
        .prefix(".mise-dotfiles-rollback-")
        .tempdir_in(parent)?;
    file::rename(target, recovery.path().join("target"))?;
    Ok(MovedTarget {
        target: target.to_path_buf(),
        source: source.to_path_buf(),
        recovery: Some(recovery),
    })
}

/// The outermost paths that deploying the source directory of `req` creates.
fn missing_targets(req: &FileRequest) -> Result<HashSet<PathBuf>> {
    if !req.source.is_dir() {
        return Ok(HashSet::new());
    }
    Ok(system::files::directory_source_files(req)?
        .iter()
        .filter_map(|(_, target)| {
            target
                .ancestors()
                .take_while(|path| std::fs::symlink_metadata(path).is_err())
                .last()
                .map(|path| path.to_path_buf())
        })
        .collect())
}

/// Move the `excluded` paths from the source, where they went with their
/// directory, back to the live directory. Apply does not deploy them, so they
/// would otherwise be gone from it. Each is recorded in `moved`, and a rollback
/// returns them to the source before it moves the directory back.
fn put_back_excluded(
    excluded: Vec<PathBuf>,
    item: &PlannedAdd,
    moved: &mut Vec<MovedTarget>,
) -> Result<()> {
    for rel in excluded {
        let stored = item.source.join(&rel);
        let live = item.target.join(&rel);
        // a private directory stays private; apply writes in it next
        create_parents_like(&stored, &live, owner_writable)?;
        move_path(&stored, &live)?;
        moved.push(MovedTarget {
            target: stored,
            source: live,
            recovery: None,
        });
    }
    Ok(())
}

/// Refuse to write `path` in `source` where the capture put a link, which leads
/// out of the source, or a file on the way to it.
fn check_parents_are_directories(source: &std::path::Path, path: &std::path::Path) -> Result<()> {
    let source = system::files::lexical_normalize(source);
    let path = system::files::lexical_normalize(path);
    for dir in path.ancestors().skip(1).take_while(|dir| *dir != source) {
        let Ok(metadata) = dir.symlink_metadata() else {
            continue;
        };
        if !metadata.is_dir() || file::is_symlink_or_junction(dir) {
            bail!(
                "{} is not a directory in the directory you are adding, but {} belongs in it; move one of them first",
                dir.display_user(),
                path.display_user()
            );
        }
    }
    Ok(())
}

/// Create the missing directories `to` is in, each with the permissions of the
/// one `from` is in at the same depth, passed through `adjust`. A private file
/// must not end up in a directory others can read.
fn create_parents_like(
    from: &std::path::Path,
    to: &std::path::Path,
    adjust: impl Fn(std::fs::Permissions) -> std::fs::Permissions,
) -> Result<()> {
    let missing = to
        .ancestors()
        .zip(from.ancestors())
        .skip(1)
        .take_while(|(to, _)| !to.is_dir())
        .collect::<Vec<_>>();
    for (dir, like) in missing.into_iter().rev() {
        with_owner_access(dir.parent(), || file::create_dir_all(dir))?;
        std::fs::set_permissions(dir, adjust(std::fs::metadata(like)?.permissions()))?;
    }
    Ok(())
}

/// Name the `excluded` paths in a source that is kept, when the live directory
/// lacks them: an interrupted add may have moved them there. A source may also
/// hold them on purpose, such as a README, so they are not moved back.
fn warn_left_excluded(
    item: &PlannedAdd,
    capture: &system::files::DirectoryCapture,
    excluded: Vec<PathBuf>,
) {
    let left = excluded
        .into_iter()
        .filter(|rel| capture.live_path(rel).symlink_metadata().is_err())
        .map(|rel| rel.display().to_string())
        .collect::<Vec<_>>();
    if !left.is_empty() {
        warn!(
            "dotfiles: {} also holds excluded files: {}. If an interrupted `mise dot add` left them there, move them back to {}",
            item.source.display_user(),
            left.join(", "),
            item.target.display_user()
        );
    }
}

/// Rename a path captured in `source` to the spelling its entry deploys from. Returns
/// whether there was one.
fn respell(source: &std::path::Path, from: &std::path::Path, to: &std::path::Path) -> Result<bool> {
    if from.symlink_metadata().is_err() {
        return Ok(false);
    }
    if to.symlink_metadata().is_ok() {
        bail!(
            "{} and {} deploy to the same path; rename one of them",
            from.display_user(),
            to.display_user()
        );
    }
    check_parents_are_directories(source, to)?;
    create_parents_like(from, to, |permissions| permissions)?;
    move_path(from, to)?;
    Ok(true)
}

/// Copy the `excluded` paths a source held back into it from its `backup`,
/// unless the capture wrote them. Each is recorded in `restored`, for a
/// rollback to remove before it moves the source back to the live directory.
fn restore_own_excluded(
    capture: &system::files::DirectoryCapture,
    excluded: Vec<PathBuf>,
    backup: Option<&(PathBuf, PathBackup)>,
    restored: &mut Vec<PathBuf>,
) -> Result<()> {
    let Some((source, PathBackup::Copied(backup))) = backup else {
        return Ok(());
    };
    for rel in excluded {
        let from = backup.join(&rel);
        let to = source.join(capture.restored_path(&rel)?);
        // looking for the file first would follow a link on the way to it
        check_parents_are_directories(source, &to)?;
        if to.symlink_metadata().is_ok() {
            continue;
        }
        restored.push(to.clone());
        create_parents_like(&from, &to, |permissions| permissions)?;
        with_owner_access(to.parent(), || {
            if file::is_symlink_or_junction(&from) {
                file::SavedLink::read(&from)?.write(&to)
            } else {
                system::files::copy_path(&from, &to)
            }
        })?;
    }
    Ok(())
}

/// Move `from` to `to`, also when `from` is a directory its owner cannot write
/// to, or is in one. Every directory keeps its permissions.
fn move_path(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    with_owner_access(from.parent(), || {
        with_owner_access(to.parent(), || {
            let metadata = std::fs::symlink_metadata(from)?;
            if file::is_symlink_or_junction(from) {
                file::SavedLink::read(from)?.write(to)?;
                return remove_path(from);
            }
            if !metadata.is_dir() {
                return file::move_file(from, to);
            }
            // giving a directory another parent changes the directory too
            let changed = grant_owner_access(from);
            let result = file::move_file(from, to);
            if let Some(permissions) = changed {
                restore_permissions(if result.is_ok() { to } else { from }, permissions);
            }
            result
        })
    })
}

/// Run `op` while the owner of `dir` can change what it holds.
fn with_owner_access(dir: Option<&std::path::Path>, op: impl FnOnce() -> Result<()>) -> Result<()> {
    let changed = dir.and_then(|dir| Some((dir, grant_owner_access(dir)?)));
    let result = op();
    if let Some((dir, permissions)) = changed {
        restore_permissions(dir, permissions);
    }
    result
}

/// Let the owner of `dir` change what it holds, and return the permissions it
/// had if that changed them. Someone else's directory may be writable through
/// its group, so a refusal is left to the operation that follows.
fn grant_owner_access(dir: &std::path::Path) -> Option<std::fs::Permissions> {
    let permissions = std::fs::metadata(dir).ok()?.permissions();
    let writable = owner_writable(permissions.clone());
    (writable != permissions && std::fs::set_permissions(dir, writable).is_ok())
        .then_some(permissions)
}

/// Only warns: the files are already where they belong, and an error would have
/// the caller act as if they were not.
fn restore_permissions(dir: &std::path::Path, permissions: std::fs::Permissions) {
    if let Err(err) = std::fs::set_permissions(dir, permissions) {
        warn!(
            "dotfiles: could not restore the permissions of {}: {err}",
            dir.display_user()
        );
    }
}

/// A directory's permissions with its owner able to change what it holds.
#[cfg(unix)]
fn owner_writable(mut permissions: std::fs::Permissions) -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(permissions.mode() | 0o700);
    permissions
}

/// The read-only attribute does not protect what a directory holds on Windows.
#[cfg(not(unix))]
fn owner_writable(permissions: std::fs::Permissions) -> std::fs::Permissions {
    permissions
}

/// Whether a live copy-mode file no longer matches its source.
fn is_changed(source: &std::path::Path, target: &std::path::Path) -> Result<bool> {
    Ok(file::read(source)? != file::read(target)?)
}

/// Whether `target` holds the link the directory copy `req` makes of the
/// symlink `source`.
fn deploys_link_as(
    req: &FileRequest,
    source: &std::path::Path,
    target: &std::path::Path,
) -> Result<bool> {
    Ok(target.is_symlink()
        && matches!(
            system::files::copy_kind(req, source)?,
            system::files::CopyKind::Link(text) if system::files::link_holds(target, &text)
        ))
}

/// Whether capturing `target` replaces the symlink `source` with it. A copy of
/// the file the link leads to, such as one mise made before it recreated
/// links, holds nothing to capture. An edit does, but losing the link takes
/// `--force`.
fn replaces_link(source: &std::path::Path, target: &std::path::Path, force: bool) -> Result<bool> {
    let meta = std::fs::symlink_metadata(target)?;
    if meta.is_file() && source.is_file() && !is_changed(source, target)? {
        return Ok(false);
    }
    let text = std::fs::read_link(source)?;
    // copying it would put the file it leads to in the source
    if meta.file_type().is_symlink() {
        bail!(
            "{} is a symlink that differs from its source {}, a symlink to {}; change the symlink in the source instead",
            target.display_user(),
            source.display_user(),
            text.display_user()
        );
    }
    if !force {
        bail!(
            "{} differs from its source {}, which is a symlink to {}; edit what the symlink leads to, or pass --force to replace the symlink with the target",
            target.display_user(),
            source.display_user(),
            text.display_user()
        );
    }
    Ok(true)
}

/// The symlinks in `source` that capturing `target` would replace with the
/// files copied from them. The two are the directories of the directory copy
/// `req`, or one beneath each.
fn source_links_to_keep(
    req: &FileRequest,
    source: &std::path::Path,
    target: &std::path::Path,
    force: bool,
) -> Result<Vec<(PathBuf, file::SavedLink)>> {
    // a Git manifest's capture leaves symlinks alone
    if req.mode != FileMode::Copy
        || req.manifest.is_some()
        || !source.is_dir()
        || !target.is_dir()
        || same_file(target, source)
    {
        return Ok(vec![]);
    }
    let mut links = vec![];
    for (link, deployed) in system::files::directory_source_files(req)? {
        if !link.starts_with(source) || !link.is_symlink() {
            continue;
        }
        let keep = match std::fs::symlink_metadata(&deployed) {
            // another link at the target is captured as that link
            Ok(meta) if meta.file_type().is_symlink() => deploys_link_as(req, &link, &deployed)?,
            Ok(_) => !replaces_link(&link, &deployed, force)?,
            Err(_) => false,
        };
        if keep {
            let saved = file::SavedLink::read(&link)?;
            links.push((link, saved));
        }
    }
    Ok(links)
}

#[derive(Debug)]
struct PlannedAdd {
    target_raw: String,
    target: PathBuf,
    source: PathBuf,
    /// how the entry spells a relative `--source`: relative to the config
    /// file's directory, which the loader resolves it against
    source_spelling: Option<String>,
    mode: FileMode,
    implied_source: bool,
    explicit_mode: bool,
    already_managed: Option<FileRequest>,
    /// a new file captured into the tree of `already_managed`, a group
    group_capture: bool,
    /// symlinks in the source to put back after a directory is captured
    /// over them
    kept_links: Vec<(PathBuf, file::SavedLink)>,
}

impl PlannedAdd {
    /// Build the request that will exist after capture, using the live target
    /// as the future source footprint when add is about to copy or move it.
    fn validation_request(&self, config_path: &std::path::Path) -> FileRequest {
        let mut request = self.managed_request(config_path);
        // the group tree keeps its shape; the captured file joins it
        if self.group_capture {
            return request;
        }
        if request.manifest.is_none()
            && self.target.exists()
            && !same_file(&self.target, &self.source)
        {
            request.source = self.target.clone();
        } else if !self.source.exists() && self.mode != FileMode::SymlinkEach {
            // Add creates an empty source file in this case. Content mode gives
            // the validator that known leaf shape without touching the disk.
            request.mode = FileMode::Content;
            request.content = Some(String::new());
        }
        request
    }

    /// Preserve an existing declaration's options when an add refreshes its
    /// source; newly added declarations use the command-derived request.
    fn managed_request(&self, config_path: &std::path::Path) -> FileRequest {
        self.already_managed
            .clone()
            .unwrap_or_else(|| self.as_request(config_path))
    }

    /// Whether capturing this directory leaves out what `request` excludes. A
    /// Git manifest's capture selects files itself.
    fn selects_files(&self, request: &FileRequest) -> bool {
        matches!(self.mode, FileMode::SymlinkEach | FileMode::Copy)
            && request.manifest.is_none()
            && self.target.is_dir()
            && !self.target.is_symlink()
    }

    /// Convert a newly added target into its configured file request.
    fn as_request(&self, config_path: &std::path::Path) -> FileRequest {
        FileRequest {
            target_raw: self.target_raw.clone(),
            target: self.target.clone(),
            source: self.source.clone(),
            content: None,
            mode: self.mode,
            exclude: system::files::with_global_exclude(self.mode, vec![]),
            include: None,
            manifest: None,
            permissions: None,
            base: config_path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf(),
            policy: system::files::FilePolicy::for_mode(self.mode),
            variants: vec![],
            enabled: true,
            remove_empty: false,
            create_if_missing: false,
            dot_prefix: false,
            relative: system::files::relative_symlinks(self.mode, None),
            group: None,
            depends: vec![],
            requires_tools: false,
            only: vec![],
            origin: crate::system::resources::ResourceOrigin {
                config: config_path.to_path_buf(),
                config_root: crate::config::config_file::config_root::config_root(config_path),
                environment: crate::config::environments_for_config_path(config_path),
                source: Some(self.source.clone()),
            },
        }
    }
}

fn ensure_dotfiles_table(doc: &mut DocumentMut) {
    if !doc.as_table().contains_key("dotfiles") {
        doc["dotfiles"] = Item::Table(Table::new());
    }
}

fn sort_dotfiles_table(doc: &mut DocumentMut) {
    if let Some(table) = doc["dotfiles"].as_table_mut() {
        table.sort_values();
    }
}

fn write_entry(doc: &mut DocumentMut, item: &PlannedAdd) {
    doc["dotfiles"][&item.target_raw] = Item::Value(inline_entry(item));
}

fn inline_entry(item: &PlannedAdd) -> Value {
    let mut table = InlineTable::new();
    if !item.implied_source {
        let source = item
            .source_spelling
            .clone()
            .unwrap_or_else(|| item.source.display_user().to_string());
        table.insert("source", Value::String(toml_edit::Formatted::new(source)));
    } else if let Some(req) = &item.already_managed
        && !system::files::source_is_implied(req)
    {
        table.insert(
            "source",
            Value::String(toml_edit::Formatted::new(
                item.source.display_user().to_string(),
            )),
        );
    }
    if item.explicit_mode || item.mode != FileMode::Symlink {
        table.insert(
            "mode",
            Value::String(toml_edit::Formatted::new(item.mode.name().to_string())),
        );
    }
    Value::InlineTable(table)
}

/// Spell a relative `--source` relative to the config file's directory when
/// it lies inside it, so the entry stays portable with the config. Other
/// sources are written absolute.
fn config_relative_source(
    arg: &std::path::Path,
    resolved: &std::path::Path,
    config_path: &std::path::Path,
) -> Option<String> {
    if !file::replace_path(arg).is_relative() {
        return None;
    }
    let rel = resolved.strip_prefix(config_path.parent()?).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let rel = rel.to_string_lossy();
    if cfg!(windows) {
        Some(rel.replace('\\', "/"))
    } else {
        Some(rel.into_owned())
    }
}

fn normalized_target_raw(target: &std::path::Path) -> String {
    let normalized = target.components().collect::<PathBuf>();
    match mise_util::path::strip_tilde_home(&normalized) {
        Some(rel) if !rel.as_os_str().is_empty() => format!("~/{}", rel.display()),
        Some(_) => "~".to_string(),
        None => normalized.to_string_lossy().to_string(),
    }
}

fn describe_apply(item: &PlannedAdd) -> String {
    let source = item.source.display_user();
    let target = item.target.display_user();
    match item.mode {
        FileMode::Symlink => format!("ln -sf {source} {target}"),
        FileMode::SymlinkEach => format!("ln -sf {source}/* into {target}/"),
        FileMode::Copy if item.source.is_dir() => format!("cp -r {source} {target}"),
        FileMode::Copy => format!("cp {source} {target}"),
        FileMode::Template => format!("render {source} -> {target}"),
        FileMode::Content
        | FileMode::Track
        | FileMode::Absent
        | FileMode::Permissions
        | FileMode::Fnox => {
            unreachable!("dotfiles add always captures a source file")
        }
    }
}

fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

enum PathBackup {
    Missing,
    Copied(PathBuf),
    Symlink(file::SavedLink),
}

fn backup_path(path: &std::path::Path, backup: &std::path::Path) -> Result<PathBackup> {
    if path.is_symlink() {
        Ok(PathBackup::Symlink(file::SavedLink::read(path)?))
    } else if path.exists() {
        system::files::copy_path(path, backup)?;
        Ok(PathBackup::Copied(backup.to_path_buf()))
    } else {
        Ok(PathBackup::Missing)
    }
}

/// Restore each path from its backup, except one that holds a path in `keep`.
fn restore_paths<'a>(
    backups: impl IntoIterator<Item = &'a (PathBuf, PathBackup), IntoIter: DoubleEndedIterator>,
    keep: &[PathBuf],
) -> Result<()> {
    let mut errors = vec![];
    for (path, backup) in backups.into_iter().rev() {
        if let Some(kept) = keep.iter().find(|kept| kept.starts_with(path)) {
            errors.push(format!(
                "{}: not restored, to keep {}",
                path.display_user(),
                kept.display_user()
            ));
            continue;
        }
        let result = (|| -> Result<()> {
            remove_path(path)?;
            match backup {
                PathBackup::Missing => {}
                PathBackup::Copied(backup) => system::files::copy_path(backup, path)?,
                PathBackup::Symlink(saved) => {
                    if let Some(parent) = path.parent() {
                        file::create_dir_all(parent)?;
                    }
                    saved.write(path)?;
                }
            }
            Ok(())
        })();
        if let Err(err) = result {
            errors.push(format!("{}: {err}", path.display_user()));
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

pub(super) fn remove_path(path: &std::path::Path) -> Result<()> {
    if file::is_symlink_or_junction(path) {
        file::remove_symlink_or_junction(path)?;
    } else if path.is_file() {
        file::remove_file(path)?;
    } else if path.is_dir() {
        file::remove_all(path)?;
    }
    Ok(())
}

pub(super) struct MovedTarget {
    target: PathBuf,
    source: PathBuf,
    /// A same-filesystem staging directory used by cross-device captures.
    /// Keeping it alive preserves the original until the transaction commits.
    recovery: Option<tempfile::TempDir>,
}

impl MovedTarget {
    fn keep_recovery(&mut self) -> Option<PathBuf> {
        self.recovery
            .take()
            .map(|recovery| recovery.keep().join("target"))
    }
}

fn rollback_add(
    source_backups: &[(PathBuf, PathBackup)],
    target_backups: &[(PathBuf, PathBackup)],
    moved_targets: &mut [MovedTarget],
    restored_sources: &[PathBuf],
    restore_targets: bool,
    config_path: &std::path::Path,
    original_config: Option<&[u8]>,
) -> Result<()> {
    let mut errors = vec![];
    let (missing, saved): (Vec<_>, Vec<_>) = target_backups
        .iter()
        .partition(|(_, backup)| matches!(backup, PathBackup::Missing));
    // what apply wrote goes first: one capture can have recorded a path as
    // missing because an earlier one had moved it
    if restore_targets && let Err(err) = restore_paths(missing, &[]) {
        errors.push(format!("targets: {err}"));
    }
    for path in restored_sources {
        if let Err(err) = with_owner_access(path.parent(), || remove_path(path)) {
            errors.push(format!("{}: {err}", path.display_user()));
        }
    }
    // what could not be moved back exists only where it is now, so nothing that
    // holds it may be replaced
    let mut keep: Vec<PathBuf> = vec![];
    for moved in moved_targets.iter_mut().rev() {
        let result = (|| -> Result<()> {
            if moved.recovery.is_none()
                && let Some(kept) = keep.iter().find(|kept| kept.starts_with(&moved.target))
            {
                bail!("not moved, to keep {}", kept.display_user());
            }
            remove_path(&moved.target)?;
            if let Some(parent) = moved.target.parent() {
                file::create_dir_all(parent)?;
            }
            if let Some(recovery) = &moved.recovery {
                file::rename(recovery.path().join("target"), &moved.target)
            } else {
                move_path(&moved.source, &moved.target)
            }
        })();
        if let Err(err) = result {
            if moved.recovery.is_none() {
                keep.push(moved.source.clone());
            }
            let mut message = format!(
                "moved target {} from {}: {err}",
                moved.target.display_user(),
                moved.source.display_user()
            );
            if let Some(recovery) = moved.keep_recovery() {
                message.push_str(&format!(
                    "; original preserved at {}",
                    recovery.display_user()
                ));
            }
            errors.push(message);
        }
    }
    if restore_targets && let Err(err) = restore_paths(saved, &keep) {
        errors.push(format!("targets: {err}"));
    }
    if let Err(err) = restore_paths(source_backups, &keep) {
        errors.push(format!("sources: {err}"));
    }
    let config_result = match original_config {
        Some(contents) => file::write(config_path, contents),
        None => remove_path(config_path),
    };
    if let Err(err) = config_result {
        errors.push(format!("config: {err}"));
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn rollback_restores_a_directory_link_that_leads_nowhere() -> Result<()> {
        use std::os::windows::fs::FileTypeExt;

        let root = tempfile::tempdir()?;
        let link = root.path().join("link");
        // needs Developer Mode or elevation
        if std::os::windows::fs::symlink_dir("missing", &link).is_err() {
            return Ok(());
        }
        let backup = backup_path(&link, &root.path().join("backup"))?;
        remove_path(&link)?;
        file::write(&link, "captured")?;
        restore_paths(&[(link.clone(), backup)], &[])?;
        assert_eq!(std::fs::read_link(&link)?, PathBuf::from("missing"));
        assert!(
            std::fs::symlink_metadata(&link)?
                .file_type()
                .is_symlink_dir()
        );
        Ok(())
    }

    #[test]
    fn rollback_uses_staged_cross_device_original() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let source = root.path().join("source");
        let source_backup = root.path().join("source-backup");
        let recovery = tempfile::tempdir_in(root.path()).unwrap();
        let recovery_target = recovery.path().join("target");

        file::create_dir_all(&recovery_target).unwrap();
        file::write(recovery_target.join("file"), "live target").unwrap();
        file::create_dir_all(&source).unwrap();
        file::write(source.join("file"), "captured copy").unwrap();
        file::create_dir_all(&source_backup).unwrap();
        file::write(source_backup.join("file"), "old source").unwrap();

        let mut moved_targets = vec![MovedTarget {
            target: target.clone(),
            source: source.clone(),
            recovery: Some(recovery),
        }];
        rollback_add(
            &[(source.clone(), PathBackup::Copied(source_backup))],
            &[],
            &mut moved_targets,
            &[],
            false,
            &root.path().join("config.toml"),
            None,
        )
        .unwrap();

        assert_eq!(
            file::read_to_string(target.join("file")).unwrap(),
            "live target"
        );
        assert_eq!(
            file::read_to_string(source.join("file")).unwrap(),
            "old source"
        );
    }

    /// `live` was moved to `stored`, and `ro/cache` returned from there.
    fn moved_with_put_back(root: &std::path::Path) -> (PathBuf, PathBuf, Vec<MovedTarget>) {
        let (live, stored) = (root.join("live"), root.join("stored"));
        file::create_dir_all(live.join("ro")).unwrap();
        file::write(live.join("ro/cache"), "cache").unwrap();
        file::create_dir_all(stored.join("ro")).unwrap();
        file::write(stored.join("ro/conf"), "conf").unwrap();
        let moved = |target: PathBuf, source: PathBuf| MovedTarget {
            target,
            source,
            recovery: None,
        };
        let moves = vec![
            moved(live.clone(), stored.clone()),
            moved(stored.join("ro/cache"), live.join("ro/cache")),
        ];
        (live, stored, moves)
    }

    #[cfg(unix)]
    #[test]
    fn rollback_returns_excluded_files_through_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let (live, stored, mut moves) = moved_with_put_back(root.path());
        // the source had this one before the capture
        file::write(stored.join("ro/README.md"), "doc").unwrap();
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(stored.join("ro"), mode(0o555)).unwrap();
        rollback_add(
            &[(stored.clone(), PathBackup::Missing)],
            &[],
            &mut moves,
            &[stored.join("ro/README.md")],
            true,
            &root.path().join("config.toml"),
            None,
        )
        .unwrap();

        assert_eq!(
            file::read_to_string(live.join("ro/cache")).unwrap(),
            "cache"
        );
        assert_eq!(file::read_to_string(live.join("ro/conf")).unwrap(), "conf");
        let restored = std::fs::metadata(live.join("ro")).unwrap().permissions();
        assert_eq!(restored.mode() & 0o777, 0o555);
        assert!(!live.join("ro/README.md").exists());
        assert!(!stored.exists());
        std::fs::set_permissions(live.join("ro"), mode(0o755)).unwrap();
    }

    #[test]
    fn rollback_keeps_what_it_cannot_move_back() {
        let root = tempfile::tempdir().unwrap();
        let (live, stored, mut moves) = moved_with_put_back(root.path());
        // a file where the directory was, so `cache` cannot return to it
        file::remove_all(stored.join("ro")).unwrap();
        file::write(stored.join("ro"), "in the way").unwrap();
        file::write(stored.join("conf"), "conf").unwrap();
        let err = rollback_add(
            &[(stored.clone(), PathBackup::Missing)],
            &[],
            &mut moves,
            &[],
            true,
            &root.path().join("config.toml"),
            None,
        )
        .unwrap_err();

        assert!(err.to_string().contains("not moved, to keep"), "{err}");
        assert_eq!(
            file::read_to_string(live.join("ro/cache")).unwrap(),
            "cache"
        );
        assert_eq!(file::read_to_string(stored.join("conf")).unwrap(), "conf");
    }

    #[test]
    fn failed_rollback_can_keep_staged_original() {
        let root = tempfile::tempdir().unwrap();
        let recovery = tempfile::tempdir_in(root.path()).unwrap();
        let recovery_target = recovery.path().join("target");
        file::write(&recovery_target, "original").unwrap();
        let mut moved = MovedTarget {
            target: root.path().join("target"),
            source: root.path().join("source"),
            recovery: Some(recovery),
        };

        let kept = moved.keep_recovery().unwrap();
        drop(moved);

        assert_eq!(file::read_to_string(kept).unwrap(), "original");
    }
}
