use std::path::Path;

use eyre::Result;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::backend::NixStoreRemoval;
use crate::config::Settings;
use crate::file::remove_all;
use crate::ui::prompt;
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
/// startup file yourself. See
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let data_lock = (!self.dry_run && dirs::DATA.is_dir())
            .then(|| NixStoreRemoval::lock_data(&dirs::DATA.canonicalize()?))
            .transpose()?;
        // Visit the short store before its data directory, rechecking
        // ownership after the prompt. Never send it to generic removal.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(store) = NixStoreRemoval::discover()
            && !files.iter().any(|dir| store.path().starts_with(dir))
        {
            NixStoreRemoval::protect_custom(store.path())?;
            if self.dry_run {
                miseprintln!("rm -rf {}", store.path().display());
            }
            if self.confirm_remove(store.path())? {
                store.remove(data_lock.as_ref())?;
            }
        }
        for f in files.into_iter().filter(|d| d.exists()) {
            if self.dry_run {
                miseprintln!("rm -rf {}", f.display());
            }

            if self.confirm_remove(f)? {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                NixStoreRemoval::protect_custom(f)?;
                if f.is_dir() {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if f == *dirs::DATA && !f.is_symlink() {
                        let lock = data_lock.as_ref().ok_or_else(|| {
                            eyre::eyre!(
                                "mise data directory appeared during removal, retry mise implode"
                            )
                        })?;
                        NixStoreRemoval::retire_in_data(f, lock)?;
                    }
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    NixStoreRemoval::protect_managed(f)?;
                    remove_all(f)?;
                } else {
                    file::remove_file(f)?;
                }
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
