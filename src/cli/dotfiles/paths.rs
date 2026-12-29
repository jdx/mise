use std::path::PathBuf;

use jdx_err::Result;
use serde::Serialize;

use crate::file::display_path;
use crate::system::files::FileMode;
use crate::system::history::tracked::{Policy, TrackedSet, preview_set};
use crate::ui::table::MiseTable;

/// List tracked paths and how they are saved
///
/// Shows each tracked entry with the config file that declares it, whether it
/// saves automatically, and how many files it covers. Entries mise cannot save
/// are listed as invalid, omitted, or incomplete, so you can see what is not
/// protected.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise dot paths", help = "List tracked paths"),
    example(
        "mise dot paths --preview ~/.codex",
        help = "List the files tracking ~/.codex would save"
    ),
    example(
        "mise dot paths --noisy",
        help = "List files the watcher saves less often"
    )
)]
pub(crate) struct DotfilesPaths {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// List the files that tracking this path would save, without tracking it
    #[usage(long, value_name = "PATH")]
    preview: Option<PathBuf>,

    /// List the paths the watcher found changing constantly and saves less often
    #[usage(long)]
    noisy: bool,
}

#[derive(Serialize)]
struct PathRow {
    path: String,
    mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    variant: Option<String>,
    autosave: bool,
    files: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    declared_in: Option<String>,
    /// The entry's own `exclude` patterns, relative to its path.
    /// Absent when the declaration states none, `[]` when it states an
    /// empty one — which clears a list another machine published.
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude: Option<Vec<String>>,
    /// The entry's own `include` patterns, relative to its path; absent
    /// when the entry declares none.
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<Vec<String>>,
    /// How many files the entry's tree holds in all, when an `include`
    /// list means that is more than the number captured.
    #[serde(skip_serializing_if = "Option::is_none")]
    considered: Option<u64>,
    /// Whether the walk skipped a directory the include list could not
    /// reach into, which makes `considered` a floor rather than a total.
    searched_partially: bool,
}

impl DotfilesPaths {
    pub(crate) async fn run(self) -> Result<()> {
        if self.noisy {
            return self.print_noisy();
        }
        let tracked = match &self.preview {
            Some(path) => preview_set(path, Policy::for_mode(FileMode::Track))?,
            None => TrackedSet::effective().await?,
        };
        let walk = tracked.walk()?;
        walk.report_warnings();
        let mut counts = vec![0u64; tracked.entries.len()];
        for (owner, _) in walk.files.values() {
            if let Some(count) = counts.get_mut(*owner) {
                *count += 1;
            }
        }
        let rows: Vec<PathRow> = tracked
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| PathRow {
                path: entry.display(),
                mode: entry.mode.clone(),
                variant: entry.variant.clone(),
                autosave: entry.policy.autosave,
                files: counts[index],
                declared_in: entry.declared_in.as_deref().map(display_path),
                exclude: entry.exclude.clone(),
                include: entry.include.clone(),
                considered: walk.considered.get(&index).copied(),
                searched_partially: walk.skipped.contains(&index),
            })
            .collect();
        if self.json {
            let out = serde_json::json!({
                "entries": rows,
                "exclude": tracked.exclude,
                "invalid": tracked.invalid,
                "omitted": walk.omitted,
                "plaintext": walk.plaintext,
                "nested": walk.nested,
                "incomplete": walk.incomplete,
            });
            miseprintln!("{}", serde_json::to_string_pretty(&out)?);
            return Ok(());
        }
        if let Some(path) = &self.preview {
            miseprintln!(
                "Tracking {} would capture {}:",
                display_path(path),
                walk.summary()
            );
            for root in &walk.roots {
                for rel in &root.files {
                    miseprintln!("  {}", display_path(root.path.join(rel)));
                }
            }
        } else {
            let mut table =
                MiseTable::new(false, &["Path", "Mode", "Policy", "Files", "Declared in"]);
            for row in &rows {
                let mode = match &row.variant {
                    Some(variant) => format!("{} ({variant})", row.mode),
                    None => row.mode.clone(),
                };
                let policy = super::history::show::policy(row.autosave);
                table.add_row(vec![
                    row.path.clone(),
                    mode,
                    policy,
                    row.files.to_string(),
                    row.declared_in.clone().unwrap_or_else(|| "-".into()),
                ]);
            }
            table.print()?;
            for glob in &tracked.exclude {
                miseprintln!("  exclude: {glob}");
            }
            for row in &rows {
                for glob in row.exclude.iter().flatten() {
                    miseprintln!("  exclude ({}): {glob}", row.path);
                }
                for glob in row.include.iter().flatten() {
                    miseprintln!("  include ({}): {glob}", row.path);
                }
                if let Some(considered) = row.considered {
                    // "of N" is only said when N is the whole tree: a
                    // directory the list could not reach into is skipped
                    // unopened, and counting it would mean doing the
                    // work the list exists to avoid
                    if row.searched_partially {
                        miseprintln!(
                            "  {}: {} files (include list)",
                            row.path,
                            crate::system::history::tracked::with_separators(row.files as usize),
                        );
                    } else {
                        miseprintln!(
                            "  {}: {} of {} files (include list)",
                            row.path,
                            crate::system::history::tracked::with_separators(row.files as usize),
                            crate::system::history::tracked::with_separators(considered as usize)
                        );
                    }
                }
            }
        }
        for invalid in &tracked.invalid {
            miseprintln!("  invalid: {} ({})", invalid.path, invalid.reason);
        }
        for omitted in &walk.omitted {
            miseprintln!("  omitted: {} ({})", omitted.path, omitted.reason);
        }
        for nested in &walk.nested {
            miseprintln!("  nested: {} ({})", nested.path, nested.reason);
        }
        for plaintext in &walk.plaintext {
            miseprintln!("  plaintext: {} ({})", plaintext.path, plaintext.reason);
        }
        for incomplete in &walk.incomplete {
            miseprintln!("  incomplete: {} ({})", incomplete.path, incomplete.reason);
        }
        Ok(())
    }
}

impl DotfilesPaths {
    fn print_noisy(&self) -> Result<()> {
        use crate::system::history::watch::{noise, runtime};
        let record = noise::read(&runtime::noisy_path_in(
            &crate::system::history::store::state_dir(),
        ));
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&record.paths)?);
            return Ok(());
        }
        if record.paths.is_empty() {
            info!("the watcher is not throttling any path");
            return Ok(());
        }
        let mut table = MiseTable::new(
            false,
            &["Path", "Saving every", "Unsaved changes", "Last seen"],
        );
        for (path, noisy) in &record.paths {
            table.add_row(vec![
                path.clone(),
                crate::system::history::watch::runtime::humantime(std::time::Duration::from_secs(
                    noisy.interval_secs,
                )),
                noisy.pending_changes.to_string(),
                noisy.last_seen.clone(),
            ]);
        }
        table.print()?;
        miseprintln!(
            "These paths keep changing, so the watcher saves them ever more rarely (never excluded or switched to manual saving on its own). Exclude a log, cache, or database with `mise dot exclude '<glob>'`; track configuration that changes constantly with `--no-autosave` and save it explicitly."
        );
        Ok(())
    }
}

pub(crate) fn edit_exclude(glob: &str, add: bool) -> Result<()> {
    let glob = glob.trim();
    if glob.is_empty() {
        jdx_err::bail!("a glob is required");
    }
    // the refusal lives in the writer, so every caller gets it
    let global = crate::config::global_config_path();
    let edit = crate::cli::dotfiles::track::edit_exclude(glob, add)?;
    match (add, edit.changed) {
        (true, true) => info!(
            "history: {glob} is excluded from capture ({})",
            display_path(&global)
        ),
        (true, false) => info!("history: {glob} was already excluded"),
        // **Only say it is captured again when nothing still excludes
        // it.** A list can hold both a glob a user typed and the escaped
        // rule `mise dot untrack` writes for a file of that name, and
        // taking back the one they named leaves the other in force.
        (false, true) if !edit.still_excluding.is_empty() => info!(
            "history: {glob} is out of the exclude list, but {} still excludes it ({}); run `mise dot include` on that rule to take it out too",
            edit.still_excluding
                .iter()
                .map(|rule| format!("`{rule}`"))
                .collect::<Vec<_>>()
                .join(", "),
            display_path(&global)
        ),
        (false, true) => info!(
            "history: removed exclusion rule {glob} ({})",
            display_path(&global)
        ),
        (false, false) => info!("history: exclusion rule {glob} was not present"),
    }
    Ok(())
}
