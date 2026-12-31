use std::path::{Path, PathBuf};

use jdx_err::Result;

#[cfg(nix_platform)]
use crate::backend::NixStoreRemoval;
use crate::config::Settings;
use crate::file::remove_all;
use crate::ui::{
    prompt,
    style::{display_path_escaped, escape_controls},
};
use crate::{dirs, env, file};
use std::collections::BTreeSet;

/// Remove the mise CLI and all related data
///
/// Deletes the mise executable and the data (including installed tools), state,
/// and cache directories. It also deletes the system-wide shared directory used by
/// `mise install --system` (MISE_SYSTEM_DATA_DIR, default /usr/local/share/mise),
/// which other users on the machine may rely on. It asks before each removal;
/// --yes skips the prompts. The config directory stays unless you pass --config.
///
/// If a package manager such as Homebrew or apt installed mise, uninstall it with
/// that package manager instead. Remove the `mise activate` line from your shell
/// startup file yourself; the command lists the lines it finds. See
/// https://mise.jdx.dev/installing-mise.html#uninstalling.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise implode --dry-run", help = "List what would be removed")
)]
pub(crate) struct Implode {
    /// Print what would be removed, without removing anything
    #[usage(long, short = 'n', verbatim_doc_comment)]
    dry_run: bool,

    /// Also remove the config directory
    #[usage(long, verbatim_doc_comment)]
    config: bool,
}

impl Implode {
    pub(super) fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub(crate) fn run(self) -> Result<()> {
        let result = self.remove();
        // What failed can come after the binary, which is gone then.
        if (self.dry_run && result.is_ok()) || !env::MISE_BIN.exists() {
            show_activation_lines();
        }
        result
    }

    fn remove(&self) -> Result<()> {
        let mut files: BTreeSet<&Path> = [*dirs::STATE, *dirs::DATA, *dirs::CACHE, &*env::MISE_BIN]
            .into_iter()
            .collect();
        if self.config {
            files.insert(&dirs::CONFIG);
        }
        // include system data dir (e.g. /usr/local/share/mise) used by `mise install --system`
        let system_data: &Path = &env::MISE_SYSTEM_DATA_DIR;
        files.insert(system_data);
        // Check for an overlapping custom store before deleting anything.
        // Another data directory can depend on the same private store.
        #[cfg(nix_platform)]
        if let Some(root) = std::env::var_os("MISE_NIX_ROOT") {
            let root = Path::new(&root);
            for dir in files.iter().filter(|d| d.exists()) {
                NixStoreRemoval::protect_custom(dir)?;
            }
            if root.is_absolute() && root.join("store").is_dir() {
                warn!(
                    "Leaving the custom Nix store and private copies in {}",
                    root.display()
                );
            }
        }
        #[cfg(nix_platform)]
        let data_lock = (!self.dry_run && dirs::DATA.is_dir())
            .then(|| NixStoreRemoval::lock_data(&dirs::DATA.canonicalize()?))
            .transpose()?;
        // Visit the short store before its data directory, rechecking
        // ownership after the prompt. Never send it to generic removal.
        #[cfg(nix_platform)]
        if let Some(store) = NixStoreRemoval::discover()
            && !files.iter().any(|dir| store.path().starts_with(dir))
        {
            NixStoreRemoval::protect_custom(store.path())?;
            if self.dry_run {
                store.preview()?;
                miseprintln!("rm -rf {}", store.path().display());
            }
            if self.confirm_remove(store.path())? {
                store.remove(data_lock.as_ref())?;
            }
        }
        for f in files.into_iter().filter(|d| d.exists()) {
            if !self.dry_run && !self.confirm_remove(f)? {
                continue;
            }
            #[cfg(nix_platform)]
            let (_tree, mounted) = if f.is_dir() {
                NixStoreRemoval::prepare_tree(f, data_lock.as_ref(), self.dry_run)?
            } else {
                NixStoreRemoval::protect_custom(f)?;
                (None, false)
            };
            #[cfg(nix_platform)]
            if mounted {
                if self.dry_run {
                    miseprintln!("empty mounted directory {}", f.display());
                } else {
                    NixStoreRemoval::clear_contents(f)?;
                }
                continue;
            }
            if self.dry_run {
                miseprintln!("rm -rf {}", f.display());
            } else if f.is_dir() {
                remove_all(f)?;
            } else {
                file::remove_file(f)?;
            }
        }

        Ok(())
    }

    fn confirm_remove(&self, f: &Path) -> Result<bool> {
        let settings = Settings::try_get()?;
        if self.dry_run {
            Ok(false)
        } else if settings.yes {
            Ok(true)
        } else {
            prompt::confirm_destructive(format!("remove {} ?", f.display()), "mise implode")
        }
    }
}

/// Name the lines that still activate mise. They are the user's to remove:
/// without mise, each new shell and maybe each prompt fails with an error.
fn show_activation_lines() {
    let lines: Vec<String> = startup_files()
        .iter()
        .flat_map(|path| {
            // A startup file that can't be read can't be reported either.
            let text = std::fs::read(path).unwrap_or_default();
            activation_lines(&decode(&text))
                .map(|(number, line)| {
                    format!(
                        "  {}:{number}: {}",
                        display_path_escaped(path),
                        escape_controls(line)
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    if !lines.is_empty() {
        info!(
            "These lines still activate mise and fail without it. Remove them, then open a new \
             terminal:\n{}",
            lines.join("\n")
        );
    }
}

/// The text of a startup file. Windows PowerShell often writes UTF-16 with a byte order mark.
fn decode(bytes: &[u8]) -> String {
    let unit: fn([u8; 2]) -> u16 = match bytes {
        [0xff, 0xfe, ..] => u16::from_le_bytes,
        [0xfe, 0xff, ..] => u16::from_be_bytes,
        _ => return String::from_utf8_lossy(bytes).into_owned(),
    };
    let (pairs, _) = bytes[2..].as_chunks();
    let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
    String::from_utf16_lossy(&units)
}

/// The files that shells read at startup, if they exist.
fn startup_files() -> Vec<PathBuf> {
    let home: &Path = &dirs::HOME;
    let zsh = std::env::var_os("ZDOTDIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| home.to_path_buf(), PathBuf::from);
    let documents = user_dirs::document_dir().unwrap_or_else(|| home.join("Documents"));
    let mut files = startup_paths(
        home,
        &zsh,
        &env::XDG_CONFIG_HOME,
        user_dirs::config_dir().as_deref(),
        &documents,
    );
    let mut seen = BTreeSet::new();
    files.retain(|path| path.is_file() && seen.insert(path.clone()));
    files
}

/// Where shells look for startup files, with `config` for `XDG_CONFIG_HOME`, and
/// `system_config` for the system's own folder, such as `%APPDATA%`.
fn startup_paths(
    home: &Path,
    zsh: &Path,
    config: &Path,
    system_config: Option<&Path>,
    documents: &Path,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = [".bashrc", ".bash_profile", ".bash_login", ".profile"]
        .iter()
        .map(|name| home.join(name))
        .collect();
    // zsh reads .zshenv in the home directory, which often sets ZDOTDIR.
    for dir in [home, zsh] {
        files.extend([".zshenv", ".zprofile", ".zshrc", ".zlogin"].map(|name| dir.join(name)));
    }
    files.push(config.join("fish/config.fish"));
    let mut snippets: Vec<_> = std::fs::read_dir(config.join("fish/conf.d"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "fish"))
        .collect();
    snippets.sort();
    files.extend(snippets);
    for dir in [Some(config), system_config].into_iter().flatten() {
        files.extend(["nushell/env.nu", "nushell/config.nu"].map(|name| dir.join(name)));
    }
    files.extend(["xonsh/rc.xsh", "elvish/rc.elv"].map(|name| config.join(name)));
    files.extend([".xonshrc", ".elvish/rc.elv"].map(|name| home.join(name)));
    // PowerShell keeps its profiles below the documents on Windows.
    let powershell = [
        config.join("powershell"),
        documents.join("PowerShell"),
        documents.join("WindowsPowerShell"),
    ];
    for dir in powershell {
        files.extend(
            [
                "profile.ps1",
                "Microsoft.PowerShell_profile.ps1",
                "Microsoft.VSCode_profile.ps1",
            ]
            .map(|name| dir.join(name)),
        );
    }
    files
}

/// The lines of a startup file that run `mise activate`, numbered from 1, without comments.
fn activation_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    // mise can have a path, a file extension, quotes and options before the command. The value of
    // an option can be a word of its own.
    let activate = xx::regex!(
        r#"(^|[^\w.-])mise(\.exe)?["']?(\s+(-[CEPj]|--(cd|env|profile|jobs|log-level))\s+[^\s-]\S*|\s+-\S+)*\s+activate\b"#
    );
    text.lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .filter(move |(_, line)| activate.is_match(before_comment(line)))
}

/// `line` up to a comment, or up to a `#` that may start one. Only some shells take a backslash
/// for an escape, so it counts both ways. Nor does a `#` count as quoted if the quote stays open.
fn before_comment(line: &str) -> &str {
    let end = |has_escapes: bool| {
        let (mut quote, mut quoted, mut last) = (None, None, ' ');
        let mut chars = line.char_indices();
        while let Some((index, char)) = chars.next() {
            match char {
                '\\' if has_escapes && quote != Some('\'') => {
                    chars.next();
                }
                '"' | '\'' if quote.is_none() => quote = Some(char),
                _ if quote == Some(char) => (quote, quoted) = (None, None),
                '#' if quote.is_some() => quoted = quoted.or(Some(index)),
                // Not in a word, as in `$#` and `.#ci`.
                '#' if last.is_whitespace() || ";&|()<>".contains(last) => return index,
                _ => {}
            }
            last = char;
        }
        quoted.unwrap_or(line.len())
    };
    &line[..end(true).min(end(false))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_lines_that_activate_mise() {
        for line in [
            r#"eval "$(mise activate bash)""#,
            r#"eval "$(~/.local/bin/mise activate zsh --shims)""#,
            r#"  command -v mise >/dev/null && eval "$('/opt/my tools/mise' activate bash)""#,
            "mise activate fish | source",
            "^mise activate nu | save $mise_path --force",
            "execx($(mise activate xonsh))",
            "eval (mise activate elvish | slurp) &ns=$mise:",
            "(&mise activate pwsh) | Out-String | Invoke-Expression",
            r#"(& "C:\bin\mise.exe" activate pwsh) | Out-String | Invoke-Expression"#,
            "mise -q activate bash",
            r#"eval "$(mise --log-level warn activate bash)""#,
            "mise --log-level=warn -C /tmp -q activate bash",
            r#"[ $# -gt 0 ] || eval "$(mise activate bash)""#,
            r##"echo "# start" '#' && eval "$(mise activate bash)""##,
            r#"eval "$(mise activate bash)" # tools"#,
        ] {
            let text = format!("# first\n\n{line}\nexport A=1\n");
            let found: Vec<_> = activation_lines(&text).collect();
            assert_eq!(found, [(3, line.trim())], "{line}");
        }
        for line in [
            r#"# eval "$(mise activate bash)""#,
            "  # mise activate fish | source",
            "optimise activate bash",
            "not-mise activate bash",
            "mise activated",
            "mise run activate",
            "conda activate mise",
            "mise --verbose run activate",
            "mise --log-level warn run activate",
            r#"export EDITOR=vim # formerly eval "$(mise activate bash)""#,
            r#"export EDITOR=vim;# eval "$(mise activate bash)""#,
            r#"export EDITOR="vim" # eval "$(mise activate bash)""#,
            r#"$env:A = "C:\bin\" # (&mise activate pwsh) | Out-String | iex"#,
            r#"echo \" # eval '$(mise activate bash)'"#,
            r#"echo don\'t # eval '$(mise activate bash)'"#,
            r#"text that ends here' # eval "$(mise activate bash)""#,
        ] {
            assert_eq!(activation_lines(line).count(), 0, "{line}");
        }
    }

    #[test]
    fn reads_profiles_in_utf_16() {
        let text = "# é\r\n(&mise activate pwsh) | Out-String | Invoke-Expression\r\n";
        for to_bytes in [u16::to_le_bytes, u16::to_be_bytes] {
            let units = std::iter::once(0xfeff).chain(text.encode_utf16());
            let bytes: Vec<u8> = units.flat_map(to_bytes).collect();
            assert_eq!(decode(&bytes), text);
            assert_eq!(activation_lines(&decode(&bytes)).count(), 1);
        }
        assert_eq!(decode(text.as_bytes()), text);
    }

    #[test]
    fn looks_in_the_folders_of_the_system_too() {
        let [home, config, system, documents] =
            ["home", "config", "system", "OneDrive/Documents"].map(Path::new);
        let paths = |system| startup_paths(home, home, config, system, documents);
        let found = paths(Some(system));
        for path in [
            "home/.bashrc",
            "config/nushell/env.nu",
            "system/nushell/env.nu",
            "system/nushell/config.nu",
            "OneDrive/Documents/PowerShell/profile.ps1",
            "OneDrive/Documents/WindowsPowerShell/profile.ps1",
        ] {
            assert!(found.contains(&PathBuf::from(path)), "{path}");
        }
        assert_eq!(paths(None).len(), found.len() - 2);
    }
}
