use jdx_err::Result;
use serde_json::json;

use crate::args::TruncateOptions;
use crate::config::Config;
use crate::path::PathExt;
use crate::system;
use crate::system::files::FileState;
use crate::ui::table::MiseTable;

/// Show the state of your dotfiles and their history
///
/// Lists the `[dotfiles]` entries that need attention, and counts the rest;
/// `--verbose` lists every entry. Each has a state: `applied`, `missing`,
/// `differs`, `source missing`, `tracked`, `would remove` for an `absent` entry
/// whose target is still there, or `absent` for a removal that is done. A tracked entry whose variants all select other machines, such as
/// one for an inactive profile, says `not on this machine`. Then shows the history state in sections: Tracking, Repository,
/// Conflicts, Automatic capture, and Bootstrap, ending with the next steps.
///
/// Files a dotfile group deployed that no active entry deploys now are listed
/// as `orphaned`: the group was deselected or removed, or a new `exclude` or a
/// deleted source dropped them. `mise dot apply --prune` removes them.
///
/// Template entries are rendered to compare their output, so trusted template
/// functions may run. `--json` prints `files`, `edits`, and `history`, with
/// each entry's origin and a state of `applied`, `missing`, `differs`,
/// `source_missing`, or `tracked`. For `copy` and `template` entries,
/// `since_last_write` is `edited` when the target was edited since mise last
/// wrote it, `unchanged` when it was not or already matches the entry, and
/// `unknown` when mise has no record of it or cannot compare it. Orphaned files
/// appear in a separate `orphaned` array with the state `orphaned`, or
/// `orphaned_changed` when the file was modified after it was deployed. See
/// https://mise.jdx.dev/dotfiles/reference.html#status-states for every state.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "ls",
    example("mise dot status", help = "Show what needs attention"),
    example("mise dot status --verbose", help = "List every entry"),
    example("mise dot status ~/.zshrc", help = "Show one target"),
    example(
        "mise dot status ~/.config/app",
        help = "Show one directory, such as part of a group"
    ),
    example("mise dot status --json", help = "Print the state as JSON"),
    example(
        "mise dot status --missing",
        help = "Exit 1 if anything is out of date, for scripts and CI"
    )
)]
pub(crate) struct DotfilesStatus {
    #[usage(flatten)]
    truncate: TruncateOptions,

    /// Only show these targets, or the files a group or directory entry deploys at or below a path
    #[usage(value_name = "TARGET")]
    targets: Vec<String>,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with code 1 if any dotfile is not in its desired state (missing,
    /// source missing, or differs)
    #[usage(long)]
    missing: bool,

    /// List every entry, including those already applied or tracked
    ///
    /// By default the table lists only entries that need attention or have
    /// omitted files, with a one-line summary of the rest. Naming targets
    /// lists them regardless.
    #[usage(long, short = 'v')]
    verbose: bool,

    /// Prompt for `[bootstrap.secrets]` values that templates need and the
    /// environment does not set
    #[usage(long)]
    prompt_secrets: bool,
}

impl DotfilesStatus {
    pub(crate) async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let mut any_missing = false;

        let all_files = system::files::files_from_config(&config)?;
        system::files::validate_composed_file_footprints(&all_files)?;
        let all_edits = system::edits::edits_from_config(&config)?;
        let system::target_filter::Selected {
            files,
            edits,
            mut unmatched,
        } = system::target_filter::select(&all_files, &all_edits, &self.targets)?;
        // the history walk decides what a tracked entry really saves, so a
        // tracked row can say how many of its files every save leaves out
        let history = super::history_status::report().await?;
        let mut file_rows: Vec<Vec<String>> = vec![];
        let mut settled = 0usize;
        let mut json_files = vec![];
        for req in &files {
            // an absent entry that cannot be checked (a directory at the
            // target, say) is an error, not a pending removal
            let (state, last_write) = if self.json {
                system::files::check_with_last_write(&config, req, &secrets)
            } else {
                (system::files::check(&config, req, &secrets), None)
            };
            let (state, removable) = match state {
                Ok(state) => (state, true),
                Err(err) => (FileState::Differs(format!("{err}")), false),
            };
            let removal = req.mode == system::files::FileMode::Absent && removable;
            let (omitted, nested) = match state {
                FileState::Tracked => (
                    paths_under(&history.omitted, &req.target),
                    paths_under(&history.nested, &req.target),
                ),
                _ => (0, 0),
            };
            let absent = matches!(state, FileState::Applied)
                .then(|| {
                    system::files::permissions_target_absent(req)
                        .or_else(|| system::files::symlink_target_copied(req))
                })
                .flatten();
            // a tracked entry whose variants all name other machines, or
            // tie, is neither saved nor pulled here
            let unselected = match state {
                FileState::Tracked => unselected_variants(req),
                _ => None,
            };
            let state_str = match &state {
                FileState::Tracked if unselected.is_some() => unselected
                    .as_ref()
                    .map(|(state, _)| state.clone())
                    .unwrap_or_default(),
                FileState::Applied if removal => "absent".to_string(),
                FileState::Applied => match absent {
                    Some(reason) => format!("applied ({reason})"),
                    None => "applied".to_string(),
                },
                FileState::Missing => "missing".to_string(),
                FileState::SourceMissing => "source missing".to_string(),
                FileState::Differs(reason) if removal => format!("would remove ({reason})"),
                FileState::Differs(reason) => format!("differs ({reason})"),
                FileState::Tracked if omitted > 0 || nested > 0 => {
                    let mut parts = vec![];
                    if omitted > 0 {
                        parts.push(format!("{omitted} omitted"));
                    }
                    if nested > 0 {
                        parts.push(format!("{nested} nested"));
                    }
                    format!("tracked ({})", parts.join(", "))
                }
                FileState::Tracked => "tracked".to_string(),
            };
            any_missing |= !matches!(state, FileState::Applied | FileState::Tracked);
            if self.json {
                let mut entry = json!({
                    "target": req.target_raw,
                    "source": req.mode.has_source()
                        .then(|| req.source.display_user()),
                    "mode": req.mode.name(),
                    "origin": &req.origin,
                    "state": match &state {
                        FileState::Applied => "applied",
                        FileState::Missing => "missing",
                        FileState::SourceMissing => "source_missing",
                        FileState::Differs(_) => "differs",
                        FileState::Tracked => "tracked",
                    },
                    "omitted": omitted,
                    "nested": nested,
                });
                if let Some(last_write) = last_write {
                    entry["since_last_write"] = json!(last_write.as_str());
                }
                if let Some((_, reason)) = &unselected {
                    entry["reason"] = json!(reason);
                }
                if let Some(permissions) = req.permissions {
                    entry["permissions"] = json!(format!("{permissions:04o}"));
                }
                // e.g. an absent target that is still present, or a
                // permissions-only target that does not exist
                if let FileState::Differs(reason) = &state {
                    entry["reason"] = json!(if removal {
                        format!("{reason}; will be removed")
                    } else {
                        reason.clone()
                    });
                } else if let Some(reason) = absent {
                    entry["reason"] = json!(reason);
                }
                json_files.push(entry);
            } else if !self.verbose
                && self.targets.is_empty()
                && omitted == 0
                && nested == 0
                && matches!(state, FileState::Applied | FileState::Tracked)
                && unselected.is_none()
                && absent.is_none()
            {
                settled += 1;
            } else {
                file_rows.push(vec![
                    req.target_raw.clone(),
                    req.mode.name().to_string(),
                    match req.mode {
                        system::files::FileMode::Content => "inline".to_string(),
                        system::files::FileMode::Fnox => "fnox".to_string(),
                        system::files::FileMode::Absent => "-".to_string(),
                        system::files::FileMode::Permissions => "-".to_string(),
                        _ => req.source.display_user(),
                    },
                    req.origin.config.display_user(),
                    state_str,
                ]);
            }
        }

        // an orphaned file found at such a path does not make up for the tree
        // that cannot be checked there
        let missing_sources: Vec<_> = unmatched
            .iter()
            .filter_map(|filter| {
                system::target_filter::missing_source(&all_files, std::slice::from_ref(filter))
            })
            .collect();
        let mut json_orphans = vec![];
        for record in system::dotfile_groups::orphaned(&all_files, &all_edits) {
            for path in &record.paths {
                if path.target.symlink_metadata().is_err()
                    || !system::target_filter::names_path(&path.target, &self.targets)
                {
                    continue;
                }
                // no entry deploys it, but it is what the argument names
                unmatched.retain(|filter| {
                    !system::target_filter::names_path(&path.target, std::slice::from_ref(filter))
                });
                let owned = path.is_owned();
                if self.json {
                    json_orphans.push(json!({
                        "target": path.target.display_user(),
                        "group": record.group,
                        "state": if owned { "orphaned" } else { "orphaned_changed" },
                    }));
                } else {
                    file_rows.push(vec![
                        path.target.display_user(),
                        if path.link.is_some() || path.link_text.is_some() {
                            "symlink"
                        } else {
                            "copy"
                        }
                        .to_string(),
                        path.link
                            .as_ref()
                            .or(path.link_text.as_ref())
                            .map(|link| link.display_user())
                            .unwrap_or_else(|| "-".to_string()),
                        format!("group {}", record.group),
                        if owned {
                            "orphaned".to_string()
                        } else {
                            "orphaned (changed since applied)".to_string()
                        },
                    ]);
                }
            }
        }

        if !unmatched.is_empty() && (!all_files.is_empty() || !all_edits.is_empty()) {
            return Err(system::target_filter::no_match(&all_files, &unmatched));
        }
        for err in missing_sources {
            warn!("{err}");
            any_missing = true;
        }
        let mut edit_rows: Vec<Vec<String>> = vec![];
        let mut json_edits = vec![];
        for req in &edits {
            let state = match system::edits::check_selected(&config, req, &edits) {
                Ok(state) => state,
                Err(err) => FileState::Differs(format!("{err}")),
            };
            let state_str = match &state {
                FileState::Applied => "applied".to_string(),
                FileState::Missing => "missing".to_string(),
                FileState::SourceMissing => "source missing".to_string(),
                FileState::Differs(reason) => format!("differs ({reason})"),
                FileState::Tracked => "tracked".to_string(),
            };
            any_missing |= !matches!(state, FileState::Applied | FileState::Tracked);
            if self.json {
                json_edits.push(json!({
                    "path": req.path_raw,
                    "edit": req.describe_op(),
                    "origin": &req.origin,
                    "state": match &state {
                        FileState::Applied => "applied",
                        FileState::Missing => "missing",
                        FileState::SourceMissing => "source_missing",
                        FileState::Differs(_) => "differs",
                        FileState::Tracked => "tracked",
                    },
                }));
            } else if !self.verbose
                && self.targets.is_empty()
                && matches!(state, FileState::Applied | FileState::Tracked)
            {
                settled += 1;
            } else {
                edit_rows.push(vec![
                    req.path_raw.clone(),
                    req.describe_op(),
                    req.origin.config.display_user(),
                    state_str,
                ]);
            }
        }

        // the hint goes to stderr, so an empty --json result explains itself
        // too without anything landing in the parsed output
        if files.is_empty() && edits.is_empty() {
            super::warn_if_dotfiles_ignored(&config);
        }
        if self.json {
            let mut out = json!({
                "files": json_files,
                "edits": json_edits,
                "history": history,
            });
            // only present when a deselected or removed group left files
            if !json_orphans.is_empty() {
                out["orphaned"] = json!(json_orphans);
            }
            miseprintln!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            // entries tracked through history (on a machine that adopted a
            // shared setup, say) are reported by the history block below,
            // so "nothing configured" would read as "nothing tracked"
            if file_rows.is_empty()
                && edit_rows.is_empty()
                && settled == 0
                && history.tracked_entries == 0
            {
                info!("nothing configured in [dotfiles]");
            }
            if settled > 0 {
                miseprintln!(
                    "✓ {settled} {} up to date{}",
                    if settled == 1 { "entry" } else { "entries" },
                    if file_rows.is_empty() && edit_rows.is_empty() {
                        " (`--verbose` lists them)"
                    } else {
                        " (`--verbose` lists them all)"
                    }
                );
            }
            if !file_rows.is_empty() {
                let mut table =
                    MiseTable::new(false, &["Target", "Mode", "Source", "Config", "State"]);
                table.truncate(self.truncate.truncate);
                for row in file_rows {
                    table.add_row(row);
                }
                table.print()?;
            }
            if !edit_rows.is_empty() {
                let mut table = MiseTable::new(false, &["File", "Edit", "Config", "State"]);
                table.truncate(self.truncate.truncate);
                for row in edit_rows {
                    table.add_row(row);
                }
                table.print()?;
            }
            super::history_status::print(&history)?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

/// The variant names of a tracked entry that no variant selects on this
/// machine, such as one declared for a profile that is not active.
fn unselected_variants(req: &system::files::FileRequest) -> Option<(String, String)> {
    use crate::system::history::select;
    let names = |variants: &[select::Variant]| {
        variants
            .iter()
            .map(|variant| variant.selector_name())
            .collect::<Vec<_>>()
    };
    match select::select(&req.variants, &select::active_environments()) {
        select::Selection::NoMatch => {
            let names = names(&req.variants).join(", ");
            Some((
                format!("not on this machine (variants: {names})"),
                format!("no variant matches this machine: {names}"),
            ))
        }
        // a tie is a declaration error: the entry is skipped until it is fixed
        select::Selection::Ambiguous(variants) => {
            let names = names(&variants).join(" and ");
            Some((
                format!("ambiguous variants ({names} match equally)"),
                format!("ambiguous variants: {names} match this machine equally"),
            ))
        }
        select::Selection::Single | select::Selection::Variant(_) => None,
    }
}

/// How many reported paths are `target` itself or lie beneath it.
fn paths_under(
    reported: &[crate::system::history::store::PathReason],
    target: &std::path::Path,
) -> usize {
    let target = crate::system::history::tracked::normalize_target(target);
    let display = crate::file::display_path(&target);
    reported
        .iter()
        .filter(|reported| crate::system::history::tracked::display_under(&reported.path, &display))
        .count()
}
