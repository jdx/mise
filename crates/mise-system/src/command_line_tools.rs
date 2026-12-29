//! `[bootstrap.macos] command_line_tools = true` — install the Xcode Command
//! Line Tools without the GUI dialog `xcode-select --install` opens.
//!
//! A new Mac needs them for `git` and `clang`, and a machine set up over SSH
//! has nobody to click the dialog. `softwareupdate` lists the tools as an
//! installable update only while a marker file exists in /tmp, which is what
//! the dialog creates too, so mise creates it, finds the label, installs it,
//! and removes the marker.
use std::path::Path;

use jdx_err::{Result, bail};

/// Where the tools live once installed.
pub const INSTALL_DIR: &str = "/Library/Developer/CommandLineTools";

/// The marker that makes `softwareupdate --list` offer the tools.
const MARKER: &str = "/tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress";

/// The hidden subcommand that installs the tools as root.
pub const HELPER_SUBCOMMAND: &str = "__install-command-line-tools";

/// Whether the tools are installed: a developer directory is selected and the
/// tools' own `git` exists. The `git` in /usr/bin is a stub that opens the
/// installer, so it proves nothing.
pub fn is_installed() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    developer_dir_selected() && tools_on_disk()
}

/// Whether `xcode-select -p` names a developer directory that exists.
fn developer_dir_selected() -> bool {
    std::process::Command::new("xcode-select")
        .arg("-p")
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && Path::new(String::from_utf8_lossy(&output.stdout).trim()).is_dir()
        })
}

/// Whether the tools' own `git` is present, selected or not.
fn tools_on_disk() -> bool {
    Path::new(INSTALL_DIR).join("usr/bin/git").is_file()
}

/// Install the tools unless they are installed already. The install runs as
/// root through mise's elevated helper; a dry run says what it would do.
pub fn apply(dry_run: bool) -> Result<()> {
    if !cfg!(target_os = "macos") {
        debug!("command_line_tools: not macOS, skipping");
        return Ok(());
    }
    if is_installed() {
        info!("command_line_tools: already installed");
        return Ok(());
    }
    // tools already on disk only need selecting, which the helper does without softwareupdate
    let on_disk = tools_on_disk();
    if dry_run {
        if on_disk {
            miseprintln!(
                "would select the Xcode Command Line Tools in {INSTALL_DIR} with xcode-select"
            );
        } else {
            miseprintln!("would install the Xcode Command Line Tools with softwareupdate");
        }
        return Ok(());
    }
    if on_disk {
        info!("command_line_tools: selecting {INSTALL_DIR} with xcode-select");
    } else {
        info!("command_line_tools: installing with softwareupdate, which can take several minutes");
    }
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    crate::sudo::run(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            HELPER_SUBCOMMAND.to_string(),
        ],
        &[],
    )?;
    if !is_installed() {
        bail!(
            "the helper finished, but the Xcode Command Line Tools are still not installed ({INSTALL_DIR}/usr/bin/git is missing or `xcode-select -p` fails)"
        );
    }
    info!("command_line_tools: installed");
    Ok(())
}

/// Run as root by [`apply`]: install the tools unless they are on disk, then
/// select them with `xcode-select` unless a valid developer directory is.
pub fn install_privileged() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("the Xcode Command Line Tools can only be installed on macOS");
    }
    // tools already on disk only need selecting; reinstalling could upgrade them
    if !tools_on_disk() {
        install_with_softwareupdate()?;
    }
    if !developer_dir_selected() {
        info!("command_line_tools: selecting {INSTALL_DIR} with xcode-select");
        let status = std::process::Command::new("xcode-select")
            .args(["--switch", INSTALL_DIR])
            .status()?;
        if !status.success() {
            bail!("xcode-select --switch {INSTALL_DIR} failed with {status}");
        }
    }
    Ok(())
}

/// Create the marker, find the label, and install it; the marker is removed
/// whatever happens.
fn install_with_softwareupdate() -> Result<()> {
    let _marker = Marker::create()?;
    let output = std::process::Command::new("softwareupdate")
        .arg("--list")
        .output()?;
    // the list goes to stdout and "No new software available." to stderr
    let listing = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let Some(label) = find_label(&listing) else {
        bail!(
            "softwareupdate --list did not offer the Xcode Command Line Tools; install them with `xcode-select --install` or from https://developer.apple.com/download/all/"
        );
    };
    info!("command_line_tools: installing {label}");
    let status = std::process::Command::new("softwareupdate")
        .args(["--install", &label, "--verbose"])
        .status()?;
    if !status.success() {
        bail!("softwareupdate --install \"{label}\" failed with {status}");
    }
    Ok(())
}

/// The marker file, removed when dropped.
struct Marker;

impl Marker {
    fn create() -> Result<Self> {
        let path = Path::new(MARKER);
        // /tmp is shared, so never follow a link someone else left there
        if path
            .symlink_metadata()
            .is_ok_and(|meta| !meta.file_type().is_file())
        {
            std::fs::remove_file(path)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(nix::libc::O_NOFOLLOW);
        }
        options.open(path)?;
        Ok(Self)
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(MARKER)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!("command_line_tools: could not remove {MARKER}: {err}");
        }
    }
}

/// One Command Line Tools entry in `softwareupdate --list`.
#[derive(Debug, PartialEq)]
struct Candidate {
    label: String,
    recommended: bool,
    /// From the entry's `Version:` field when it has one, else from the label.
    version: Vec<u64>,
}

/// The label to install from `softwareupdate --list` output: a release rather
/// than a beta, one marked recommended when there is one, and of those the
/// newest version.
///
/// macOS 10.15 and later print `* Label: <label>` followed by a `Title:` line
/// with `Version: <version>` and, for some entries, `Recommended: YES`; older
/// releases print `   * <label>` followed by a description that ends in
/// `[recommended]`.
fn find_label(listing: &str) -> Option<String> {
    let mut candidates: Vec<Candidate> = vec![];
    // whether the detail lines being read belong to a Command Line Tools entry
    let mut in_tools_entry = false;
    for line in listing.lines() {
        let trimmed = line.trim();
        if let Some(entry) = trimmed.strip_prefix('*') {
            let label = entry.trim();
            let label = label.strip_prefix("Label:").unwrap_or(label).trim();
            in_tools_entry = label.starts_with("Command Line Tools");
            if in_tools_entry {
                candidates.push(Candidate {
                    label: label.to_string(),
                    recommended: false,
                    version: label_version(label),
                });
            }
            continue;
        }
        if !in_tools_entry || trimmed.is_empty() {
            continue;
        }
        let Some(last) = candidates.last_mut() else {
            continue;
        };
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("recommended: yes") || lower.contains("[recommended]") {
            last.recommended = true;
        }
        if let Some(version) = field_version(trimmed) {
            last.version = version;
        }
    }
    let is_beta = |c: &Candidate| c.label.to_ascii_lowercase().contains("beta");
    if candidates.iter().any(|c| !is_beta(c)) {
        candidates.retain(|c| !is_beta(c));
    }
    if candidates.iter().any(|c| c.recommended) {
        candidates.retain(|c| c.recommended);
    }
    // on a tie the first listed entry wins
    candidates
        .into_iter()
        .rev()
        .max_by(|a, b| a.version.cmp(&b.version))
        .map(|c| c.label)
}

/// The dotted number in a `Version: 16.0,` field of a `Title:` line.
fn field_version(line: &str) -> Option<Vec<u64>> {
    let (_, rest) = line.split_once("Version:")?;
    let version = leading_version(rest.trim_start());
    (!version.is_empty()).then_some(version)
}

/// The version in a label: the dotted number after the last "Xcode", as in
/// "Command Line Tools for Xcode-16.0" or "Command Line Tools for Xcode 26.1-26.1".
/// These labels are Apple's own and always dotted numbers; anything else
/// sorts first.
fn label_version(label: &str) -> Vec<u64> {
    let Some((_, rest)) = label.rsplit_once("Xcode") else {
        return vec![];
    };
    leading_version(rest.trim_start_matches(['-', ' ']))
}

/// The dotted integers at the start of `s`, such as `[16, 0]` for "16.0, Size".
fn leading_version(s: &str) -> Vec<u64> {
    let end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    s[..end]
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // macOS 15
    const SEQUOIA: &str = "Software Update Tool

Finding available software
Software Update found the following new or updated software:
* Label: Command Line Tools for Xcode-16.0
\tTitle: Command Line Tools for Xcode, Version: 16.0, Size: 751325KiB, Recommended: YES,
* Label: Command Line Tools for Xcode-15.3
\tTitle: Command Line Tools for Xcode, Version: 15.3, Size: 707052KiB, Recommended: YES,
* Label: macOS Sequoia 15.1-24B83
\tTitle: macOS Sequoia 15.1, Version: 15.1, Size: 3105470KiB, Recommended: YES, Action: restart,
";

    // macOS 14, where an older release is the recommended one
    const SONOMA: &str = "Software Update Tool

Finding available software
Software Update found the following new or updated software:
* Label: Command Line Tools for Xcode-15.1
\tTitle: Command Line Tools for Xcode, Version: 15.1, Size: 735764KiB, Recommended: YES,
* Label: Command Line Tools beta 5 for Xcode-15.3
\tTitle: Command Line Tools beta 5 for Xcode, Version: 15.3, Size: 707052KiB,
* Label: Command Line Tools for Xcode-15.3
\tTitle: Command Line Tools for Xcode, Version: 15.3, Size: 707052KiB,
";

    // macOS 10.14
    const MOJAVE: &str = "Software Update Tool

Finding available software
Software Update found the following new or updated software:
   * Command Line Tools (macOS Mojave version 10.14) for Xcode-10.3
\tCommand Line Tools (macOS Mojave version 10.14) for Xcode (10.3), 199140K [recommended]
   * Safari12.1.2MojaveAuto-12.1.2
\tSafari (12.1.2), 67041K [recommended]
";

    #[test]
    fn picks_the_newest_recommended_label() {
        assert_eq!(
            find_label(SEQUOIA).as_deref(),
            Some("Command Line Tools for Xcode-16.0")
        );
    }

    #[test]
    fn prefers_a_recommended_release_over_a_newer_one() {
        assert_eq!(
            find_label(SONOMA).as_deref(),
            Some("Command Line Tools for Xcode-15.1")
        );
    }

    #[test]
    fn reads_the_pre_catalina_format() {
        assert_eq!(
            find_label(MOJAVE).as_deref(),
            Some("Command Line Tools (macOS Mojave version 10.14) for Xcode-10.3")
        );
    }

    #[test]
    fn compares_versions_numerically() {
        let listing = "* Label: Command Line Tools for Xcode-9.4\n\
                       * Label: Command Line Tools for Xcode-16.2\n\
                       * Label: Command Line Tools for Xcode-16.10\n";
        assert_eq!(
            find_label(listing).as_deref(),
            Some("Command Line Tools for Xcode-16.10")
        );
    }

    #[test]
    fn takes_a_beta_only_when_nothing_else_is_offered() {
        let listing = "* Label: Command Line Tools beta 2 for Xcode-26.0\n\
                       \tTitle: Command Line Tools beta 2 for Xcode, Version: 26.0, Size: 1KiB, \n";
        assert_eq!(
            find_label(listing).as_deref(),
            Some("Command Line Tools beta 2 for Xcode-26.0")
        );
    }

    #[test]
    fn another_entry_does_not_mark_the_tools_recommended() {
        // a recommended macOS update after the newer, unrecommended tools
        let listing = format!(
            "{SONOMA}* Label: macOS Sequoia 15.1-24B83\n\tTitle: macOS Sequoia 15.1, Version: 15.1, Size: 3105470KiB, Recommended: YES, Action: restart, \n"
        );
        assert_eq!(
            find_label(&listing).as_deref(),
            Some("Command Line Tools for Xcode-15.1")
        );
    }

    #[test]
    fn reads_the_version_of_current_labels() {
        // newer releases spell the label "Xcode <version>-<version>" and list
        // the newest first
        let listing = "* Label: Command Line Tools for Xcode 26.1-26.1\n\
                       \tTitle: Command Line Tools for Xcode 26.1, Version: 26.1, Size: 900000KiB, Recommended: YES, \n\
                       * Label: Command Line Tools for Xcode 16.4-16.4\n\
                       \tTitle: Command Line Tools for Xcode 16.4, Version: 16.4, Size: 800000KiB, Recommended: YES, \n";
        assert_eq!(
            find_label(listing).as_deref(),
            Some("Command Line Tools for Xcode 26.1-26.1")
        );
        let without_titles = "* Label: Command Line Tools for Xcode 26.1-26.1\n\
                              * Label: Command Line Tools for Xcode 16.4-16.4\n";
        assert_eq!(
            find_label(without_titles).as_deref(),
            Some("Command Line Tools for Xcode 26.1-26.1")
        );
    }

    #[test]
    fn finds_nothing_when_no_tools_are_offered() {
        let listing =
            "Software Update Tool\n\nFinding available software\nNo new software available.\n";
        assert_eq!(find_label(listing), None);
        let other =
            "* Label: macOS Sequoia 15.1-24B83\n\tTitle: macOS Sequoia 15.1, Recommended: YES, \n";
        assert_eq!(find_label(other), None);
    }
}
