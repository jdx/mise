//! Inputs that `flake.lock` pins although the flake.nix of a dependency has
//! them follow another input. Overriding that dependency leaves such a lock.
//! jdix uses the pin only for a caller that says so, and refuses the lock
//! otherwise. mise accepts it where it can show the user a warning.

use super::{lock, project::Project};
use jdix_nix_build::{LocalFlake, SeparateInput, separate_input_warning};
use log::LevelFilter;
use std::path::{Path, PathBuf};

/// Whether the user sees the warnings of this process. `--quiet` and
/// `log_level = "error"` hide them. A log file does not count.
pub(crate) fn can_warn() -> bool {
    shows_warnings(crate::env::term_log_level())
}

fn shows_warnings(level: LevelFilter) -> bool {
    level >= LevelFilter::Warn
}

/// Let evaluations of `snapshot` use such pins, if the user sees the warning.
/// The caller has to [show] the [warnings] after evaluating, also after an
/// evaluation that failed.
pub(super) fn accept(snapshot: &mut LocalFlake) {
    if can_warn() {
        snapshot.accept_separate_inputs();
    }
}

/// A warning for each such pin that evaluations of `snapshot` used. Only an
/// evaluation finds them, and jdix never saves one that did.
pub(super) fn warnings(project: &Project, snapshot: &LocalFlake) -> Vec<String> {
    // Collected again, since joining an empty directory adds a slash.
    let dir: PathBuf = project.root.join(&project.flake_dir).components().collect();
    let flake = crate::file::display_path(&dir);
    snapshot
        .separate_inputs()
        .iter()
        .map(|separate| {
            let warning = lock::shown(&separate_input_warning(&flake, separate));
            match update_command(project, &dir, separate) {
                Some(update) => format!(
                    "{warning}. Run {update} to update '{}' and lock its inputs as declared",
                    separate.flake.join("/")
                ),
                None => warning,
            }
        })
        .collect()
}

/// None for a name that could be read as something else.
fn update_command(project: &Project, dir: &Path, separate: &SeparateInput) -> Option<String> {
    let input = separate.flake.join("/");
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+".contains(c);
    if input.is_empty() || input.starts_with('-') || !input.chars().all(plain) {
        return None;
    }
    Some(lock::update_command(project, dir, &input))
}

/// Print each warning once in this process.
pub(super) fn show(warnings: &[String]) {
    for warning in warnings {
        warn_once!("{warning}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_terminal_level_with_warnings_accepts() {
        for level in [LevelFilter::Off, LevelFilter::Error] {
            assert!(!shows_warnings(level), "{level}");
        }
        for level in [LevelFilter::Warn, LevelFilter::Info, LevelFilter::Trace] {
            assert!(shows_warnings(level), "{level}");
        }
    }
}
