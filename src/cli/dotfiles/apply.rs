use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::Result;

use crate::config::{Config, Settings};
use crate::path::PathExt;
use crate::system;

/// Link, copy, and render `[dotfiles]` entries into place
///
/// Applies the whole-file entries and edits that are not in their desired
/// state. Whole-file entries symlink, copy, render templates, write inline
/// `content`, set `permissions`, or remove targets declared `mode = "absent"`.
/// Edit entries manage a marker-delimited block, a single line, or merged keys
/// in a file mise does not otherwise own.
///
/// Entries that deploy mise's own configuration are applied first and the
/// configuration is read again, so a rule the new file adds applies in the same
/// run.
///
/// `apply` works from the files on this machine. It never fetches or pulls: to
/// bring in changes from other machines, run `mise dot sync`, `mise dot pull`,
/// then `mise dot apply`.
///
/// The `pre-dotfiles` and `post-dotfiles` bootstrap hooks run before and after
/// the apply (with `--dry-run` they are printed, not run), and the matching
/// `[history.reload]` commands run for the targets it wrote.
///
/// With `--prune`, also removes files that dotfile groups and `copy` entries
/// with a directory source deployed but no active entry deploys now: files of a
/// group that is no longer selected or declared, of an entry removed from its
/// config file, and files that are no longer deployed because of a new `exclude`
/// or a deleted or renamed source. Files that mise has not recorded always stay.
/// Recorded files that changed since stay unless `--force` is given. A file that
/// already matched its source when it was applied counts as recorded. When the
/// source directory of a `copy` entry outside of a group has no files, its copies
/// stay.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise dot apply", help = "Deploy every entry that is out of date"),
    example("mise dot apply --dry-run", help = "Print what would change"),
    example(
        "mise dot apply ~/.config/app",
        help = "Apply only what deploys into one directory, such as part of a group"
    ),
    example(
        "mise dot apply --prune",
        help = "Also remove files left by dotfile groups and directory copies"
    ),
    example(
        "mise dot apply --force --yes",
        help = "Overwrite conflicting files without prompting"
    )
)]
pub(crate) struct DotfilesApply {
    /// Only apply these targets, or the files a group or directory entry deploys at or below a path
    #[usage(value_name = "TARGET")]
    targets: Vec<String>,

    /// Replace files that conflict with whole-file dotfile entries, keeping backups in the state directory
    #[usage(long, short)]
    force: bool,

    /// Print the actions that would run without writing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Also remove files that dotfile groups and directory copies deployed but no
    /// active entry deploys now
    #[usage(long)]
    prune: bool,

    /// Prompt for `[bootstrap.secrets]` values that templates need and the
    /// environment does not set
    #[usage(long)]
    prompt_secrets: bool,
}

type Requests = (
    Vec<system::files::FileRequest>,
    Vec<system::edits::EditRequest>,
);

impl DotfilesApply {
    pub(crate) fn dry_run(&self) -> bool {
        self.dry_run
    }

    /// Load and filter the configured whole-file and edit requests.
    pub(crate) fn requests(&self, config: &Config) -> Result<Requests> {
        self.select(config, true)
    }

    /// Like [`Self::requests`], but a target argument that no entry matches
    /// is not an error: the configuration was rewritten after the arguments
    /// matched, so the entry that named them may be gone.
    pub(crate) fn requests_after_config(&self, config: &Config) -> Result<Requests> {
        self.select(config, false)
    }

    fn select(&self, config: &Config, strict: bool) -> Result<Requests> {
        // orphans belong to no configured target, so a prune cannot be
        // narrowed to some; like `unapply --group`, it refuses targets
        if self.prune && !self.targets.is_empty() {
            jdx_err::bail!(
                "--prune removes orphaned files of every group and directory copy and cannot be combined with target arguments"
            );
        }
        if self.prune {
            super::ensure_prune_sees_every_group(config)?;
        }
        super::select_requests(config, &self.targets, strict)
    }

    /// Apply only the entries and edits that write mise's own configuration,
    /// so the caller can reload before the rest are planned. Returns the
    /// targets it handled, or `None` when a prompt was declined.
    pub(crate) fn run_config_entries(
        &self,
        config: &Config,
        reload: &IndexMap<String, String>,
        is_config: impl Fn(&Path) -> bool,
    ) -> Result<Option<Vec<String>>> {
        let (files, mut edits) = self.requests(config)?;
        // what the config entries wait for is written in this pass too, so a
        // template there reads the files its dependencies created
        let files = system::files::with_dependencies(&files, |req| is_config(&req.target));
        edits.retain(|req| is_config(&req.path));
        // a dry run reads the live file to check an edit, which the copy
        // about to replace it may have changed; the edits the new config
        // keeps are previewed against the simulated one instead
        if self.dry_run {
            edits.clear();
        }
        if files.is_empty() && edits.is_empty() {
            return Ok(Some(vec![]));
        }
        let secrets = system::secrets::resolve(config, self.prompt_secrets)?;
        let pass = ConfigPass {
            reload,
            earlier: &[],
            dry_run: self.dry_run,
            files: self.file_opts(),
            edits: self.edit_opts(),
            secrets: &secrets,
        };
        apply_config_entries(config, &files, &edits, &pass)
    }

    /// The apply without an operation of its own, for a caller that already
    /// opened one. `done` describes the entries an earlier pass over mise's own
    /// configuration handled (or, on a dry run, previewed).
    pub(crate) async fn run_inner(
        self,
        config: Arc<Config>,
        reload: &IndexMap<String, String>,
        done: Option<&[String]>,
    ) -> Result<bool> {
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let after_config = done.is_some();
        let (mut files, edits) = if after_config {
            self.requests_after_config(&config)?
        } else {
            self.requests(&config)?
        };
        if let Some(done) = done {
            // a file the first pass wrote is not written again: a config edit
            // that pass made would otherwise be copied back over
            files.retain(|req| !done.contains(&format!("{req:?}")));
        }
        if !self.dry_run {
            system::edits::forget_undeclared_keys(&config)?;
        }
        if files.is_empty() && edits.is_empty() && !self.prune {
            // nothing was configured at all, not just nothing left after the
            // config pass
            if done.is_none_or(<[String]>::is_empty) {
                super::warn_if_dotfiles_ignored(&config);
                info!("no dotfiles configured in [dotfiles]");
            }
            return Ok(true);
        }
        write_and_reload_with(reload, self.dry_run, |written| {
            if !self.write(&config, &files, &edits, &secrets, written)? {
                return Ok(false);
            }
            if self.prune {
                self.prune(&config, written)?;
            }
            Ok(true)
        })
    }

    /// Remove what groups and directory copies left behind.
    fn prune(&self, config: &Config, written: &mut Vec<PathBuf>) -> Result<()> {
        prune_orphans(config, self.dry_run, self.force, self.yes, written)
    }

    fn file_opts(&self) -> system::files::ApplyOpts {
        system::files::ApplyOpts {
            dry_run: self.dry_run,
            verbose: Settings::get().verbose,
            force: self.force,
            force_hint: "use --force",
            yes: self.yes,
        }
    }

    fn edit_opts(&self) -> system::edits::ApplyOpts {
        system::edits::ApplyOpts {
            part: "dotfiles",
            dry_run: self.dry_run,
            verbose: Settings::get().verbose,
            yes: self.yes,
        }
    }

    /// Apply the whole-file entries, then the edits, appending each written
    /// target to `written` as it goes. Returns `false` when a prompt was
    /// declined.
    fn write(
        &self,
        config: &Config,
        files: &[system::files::FileRequest],
        edits: &[system::edits::EditRequest],
        secrets: &system::secrets::SecretValues,
        written: &mut Vec<PathBuf>,
    ) -> Result<bool> {
        if !files.is_empty() {
            let opts = self.file_opts();
            if !system::files::apply(config, files, &opts, secrets, written)? {
                return Ok(false);
            }
        }
        if !edits.is_empty() {
            let opts = self.edit_opts();
            if !system::edits::apply(config, edits, &opts, secrets, written)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Runs `write`, then the `[history.reload]` commands matching the targets it
/// recorded, and returns its result. The caller resolves the commands before
/// anything is written, so nothing the apply writes can change which commands
/// run afterwards. Shared by `mise dot apply` and the dotfiles phase of
/// `mise bootstrap`.
pub(crate) fn write_and_reload_with(
    reload: &IndexMap<String, String>,
    dry_run: bool,
    write: impl FnOnce(&mut Vec<PathBuf>) -> Result<bool>,
) -> Result<bool> {
    let mut written = vec![];
    let result = write(&mut written);
    // a dry run writes nothing, so nothing is reloaded. A declined edit
    // prompt or a failed later entry still leaves what was written before
    // it, so its applications are reloaded before the error is reported
    if !dry_run && !written.is_empty() {
        let touched = written
            .iter()
            .map(|path| system::history::replay::reload_path(path))
            .collect::<Vec<_>>();
        system::history::replay::run_reload(reload, &touched);
    }
    result
}

/// Remove the files that dotfile groups deployed, or directory copies copied, but
/// no active entry deploys now, appending each removed path to `written`. Shared by `mise dot apply
/// --prune` and `mise bootstrap --prune-dotfiles`.. Declining the confirmation prompt
/// skips the prune and nothing else.
pub(crate) fn prune_orphans(
    config: &Config,
    dry_run: bool,
    force: bool,
    yes: bool,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    // checked against this config, which an earlier apply may have replaced
    super::ensure_prune_sees_every_group(config)?;
    let active = system::files::files_from_config(config)?;
    let mut opts = system::dotfile_groups::RemoveOpts {
        dry_run,
        force,
        shown: None,
    };
    let edits = system::edits::edits_from_config(config)?;
    let orphaned = system::dotfile_groups::orphaned(&active, &edits);
    let copies = system::copied_dirs::orphaned(config, &active, &edits);
    let shown = orphaned
        .iter()
        .flat_map(|record| &record.paths)
        .filter(|path| path.target.symlink_metadata().is_ok())
        .chain(
            copies
                .copies
                .iter()
                .flat_map(|record| record.removable(&opts)),
        )
        .map(|path| path.target.clone())
        .unique()
        .collect::<Vec<_>>();
    let present = shown
        .iter()
        .map(|path| path.display_user())
        .collect::<Vec<_>>();
    opts.shown = Some(shown.into_iter().collect());
    if present.is_empty() && copies.copies.is_empty() {
        return Ok(());
    }
    // removal is confirmed like any other apply change
    if !dry_run
        && !present.is_empty()
        && crate::ui::prompt::should_ask(yes)
        && !crate::ui::prompt::confirm(format!("files: remove orphaned {}?", present.join(", ")))?
            .is_yes()
    {
        info!("files: prune skipped");
        return Ok(());
    }
    // again, since a source can be back by the time that the user agreed
    for record in system::dotfile_groups::orphaned(&active, &edits) {
        let record = record.among(&orphaned);
        if record.paths.is_empty() {
            continue;
        }
        system::dotfile_groups::remove_recorded(&record, &opts, written)?;
    }
    // after the groups, so a file that a group took over is gone already
    system::copied_dirs::remove(config, &active, &edits, &copies, &opts, written)?;
    Ok(())
}

/// What [`apply_config_entries`] needs besides the requests.
pub(crate) struct ConfigPass<'a> {
    pub(crate) reload: &'a IndexMap<String, String>,
    /// what an earlier step of the run applied (see `files::apply_layers`)
    pub(crate) earlier: &'a [system::files::FileRequest],
    pub(crate) dry_run: bool,
    pub(crate) files: system::files::ApplyOpts,
    pub(crate) edits: system::edits::ApplyOpts,
    pub(crate) secrets: &'a system::secrets::SecretValues,
}

/// Writes `files` and `edits`, which the caller has already narrowed to the
/// entries that deploy mise's own configuration, then runs the matching reload
/// commands. Returns the targets it handled, or `None` when a prompt was
/// declined. Shared by `mise dot apply` and the dotfiles phase of `mise
/// bootstrap`, so both read the new configuration before planning the rest.
pub(crate) fn apply_config_entries(
    config: &Config,
    files: &[system::files::FileRequest],
    edits: &[system::edits::EditRequest],
    pass: &ConfigPass<'_>,
) -> Result<Option<Vec<String>>> {
    // what this pass writes, so the second one does not repeat it. A
    // template is not listed: the reloaded config may change what it
    // renders, though a dry run lists it because it never renders one.
    // Nor is an entry already in place, which the second pass still has
    // to record.
    let mut handled = vec![];
    let done = write_and_reload_with(pass.reload, pass.dry_run, |written| {
        if !files.is_empty() {
            // an applied config reports nothing: the rest of the apply
            // may still have work, and "all files are applied" would
            // read as the end of the command
            let applied = system::files::apply_layers(
                config,
                files,
                pass.earlier,
                &pass.files,
                pass.secrets,
                written,
                |plan| {
                    if plan.is_noop() {
                        return false;
                    }
                    handled.extend(
                        plan.planned_requests()
                            .into_iter()
                            .filter(|req| {
                                pass.dry_run || req.mode != system::files::FileMode::Template
                            })
                            .map(|req| format!("{req:?}")),
                    );
                    true
                },
            )?;
            if !applied {
                return Ok(false);
            }
        }
        if edits.is_empty() {
            return Ok(true);
        }
        system::edits::apply(config, edits, &pass.edits, pass.secrets, written)
    })?;
    Ok(done.then_some(handled))
}
