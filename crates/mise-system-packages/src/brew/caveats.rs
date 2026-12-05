//! The setup notes ("caveats") Homebrew publishes with a formula or cask.

use std::cell::RefCell;
use std::path::Path;

use super::prefix;

/// Caveats of what one operation installed, printed together when it is
/// dropped: after the progress display, and also when a later package fails,
/// since a retry skips what is already installed and would never show them.
#[derive(Default)]
pub(super) struct Caveats(RefCell<Vec<String>>);

impl Caveats {
    /// Remember the caveats of the package `label` (e.g. `brew:gnu-sed`).
    pub(super) fn add(&self, label: String, text: Option<&str>, appdir: Option<&Path>) {
        let Some(text) = text else {
            return;
        };
        let text = render(
            text,
            &prefix::prefix(),
            &prefix::cellar(),
            &mise_util::env::HOME,
            appdir,
        );
        if !text.is_empty() {
            self.0
                .borrow_mut()
                .push(format!("{label}: caveats\n{text}"));
        }
    }
}

impl Drop for Caveats {
    fn drop(&mut self) {
        for message in self.0.get_mut() {
            info!("{message}");
        }
    }
}

/// Fill in the placeholders the Homebrew API leaves in caveats and indent the
/// text under its heading. `/$HOME` is how the API redacts the home directory;
/// variables meant for the user's shell, such as `$PATH` and a bare `$HOME`,
/// stay as written. Control characters are dropped so
/// metadata cannot drive the terminal.
fn render(text: &str, prefix: &Path, cellar: &Path, home: &Path, appdir: Option<&Path>) -> String {
    let mut text = text
        .replace("$HOMEBREW_PREFIX", &prefix.to_string_lossy())
        .replace("$HOMEBREW_CELLAR", &cellar.to_string_lossy())
        .replace("/$HOME", &home.to_string_lossy());
    if let Some(appdir) = appdir {
        text = text.replace("$APPDIR", &appdir.to_string_lossy());
    }
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    text.trim_matches('\n')
        .trim_end()
        .lines()
        .map(|line| format!("  {line}").trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_fills_placeholders_and_keeps_shell_variables() {
        let rendered = render(
            "Add to your PATH:\n\n    PATH=\"$HOMEBREW_PREFIX/opt/x:$PATH\"\n$HOMEBREW_CELLAR $APPDIR $HOME /$HOME/.config\n\n",
            Path::new("/opt/homebrew"),
            Path::new("/opt/homebrew/Cellar"),
            Path::new("/Users/me"),
            Some(Path::new("/Applications")),
        );
        assert_eq!(
            rendered,
            "  Add to your PATH:\n\n      PATH=\"/opt/homebrew/opt/x:$PATH\"\n  /opt/homebrew/Cellar /Applications $HOME /Users/me/.config"
        );
    }

    #[test]
    fn render_drops_control_characters_and_blank_text() {
        let path = Path::new("/p");
        assert_eq!(
            render("a\u{1b}[31mb\r\n", path, path, path, None),
            "  a[31mb"
        );
        assert_eq!(render("\n \n", path, path, path, None), "");
    }
}
