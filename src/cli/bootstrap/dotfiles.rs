//! The dotfiles step: `mise dotfiles apply` between its hook phases, and the
//! dry-run simulation of the config files a dotfiles pass would write.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use jdx_err::Result;

use super::{BootstrapPart, bootstrap_hooks_enabled, hook_part, run_bootstrap_hooks};

use crate::cli::dotfiles::DotfilesApply;
use crate::config::{self, Config};
use crate::dirs;
use crate::system;
use crate::system::files::{FileMode, FileRequest};
use crate::system::history::OperationScope;
use crate::system::history::store::Summary;
use crate::system::hooks::{BootstrapHook, BootstrapHookPhase, check_accounts};

/// What a dry-run simulation knows about each config target: the text it
/// would write, the targets whose text is not known because a template would
/// have to be rendered, and what else changes in the simulated config. A file
/// mise has under several paths is held under each of them.
#[derive(Default)]
pub(super) struct DryRunTexts {
    bodies: indexmap::IndexMap<PathBuf, String>,
    unavailable: HashSet<PathBuf>,
    /// the paths the main config has had for these files, also once a pass has
    /// taken a file out of it
    main_paths: HashSet<PathBuf>,
    pub(super) changes: config::DryRunChanges,
}

impl DryRunTexts {
    /// The paths of the config file that an entry calls `target`, or `None`
    /// when the simulation does not follow that file. The first one is the main
    /// config's.
    fn config_paths(
        &mut self,
        config: &Config,
        target: &std::path::Path,
    ) -> Option<indexmap::IndexSet<PathBuf>> {
        let paths =
            config.bootstrap_config_paths(target, self.bodies.keys().chain(&self.unavailable));
        std::iter::once(target)
            .chain(paths.iter().map(PathBuf::as_path))
            .any(|path| is_simulated_config_target(config, path))
            .then(|| self.main_path_first(paths))
    }

    /// The same file keeps the path that it first had in the main config, so a
    /// pass that writes a file puts it where an earlier one took it out.
    fn main_path_first(
        &mut self,
        mut paths: indexmap::IndexSet<PathBuf>,
    ) -> indexmap::IndexSet<PathBuf> {
        if let Some(i) = paths.iter().position(|path| self.main_paths.contains(path)) {
            paths.move_index(i, 0);
        } else if let Some(path) = paths.first() {
            self.main_paths.insert(path.clone());
        }
        paths
    }

    /// Take a file out of the simulated config. `body` is the text a later edit
    /// starts from, or `None` when it is not known.
    fn remove(
        &mut self,
        config_files: &mut config::ConfigMap,
        paths: indexmap::IndexSet<PathBuf>,
        body: Option<&str>,
    ) {
        for path in paths {
            config_files.shift_remove(&path);
            self.changes.root_files.shift_remove(&path);
            self.changes.removed.insert(path.clone());
            if let Some(body) = body {
                self.unavailable.remove(&path);
                self.bodies.insert(path, body.to_string());
            } else {
                self.unavailable.insert(path);
            }
        }
    }

    /// Put a file with this text into the simulated config: once into the main
    /// config, and into a bootstrap root under the path the root has for it.
    fn write(
        &mut self,
        config_files: &mut config::ConfigMap,
        paths: indexmap::IndexSet<PathBuf>,
        body: &str,
    ) -> Result<()> {
        let parsed = paths
            .into_iter()
            .map(|path| Ok((parse_mise_config_body(&path, body)?, path)))
            .collect::<Result<Vec<_>>>()?;
        for (i, (cf, path)) in parsed.into_iter().enumerate() {
            self.unavailable.remove(&path);
            self.changes.removed.remove(&path);
            self.bodies.insert(path.clone(), body.to_string());
            if i == 0 {
                self.changes.root_files.shift_remove(&path);
                config_files.insert(path, cf);
            } else {
                self.changes.root_files.insert(path, cf);
            }
        }
        Ok(())
    }
}

/// The config files after a dotfiles pass. `texts` keeps the simulated text of
/// each config target, so a later pass edits what an earlier one would have
/// written rather than the file on disk.
pub(super) fn simulate_dotfiles_dry_run(
    config: &Config,
    files: &[FileRequest],
    edits: &[system::edits::EditRequest],
    texts: &mut DryRunTexts,
) -> Result<config::ConfigMap> {
    let mut config_files = config.config_files.clone();
    for file in files {
        let Some(paths) = texts.config_paths(config, &file.target) else {
            continue;
        };
        if file.mode == FileMode::Absent {
            // removed by the apply; a later edit starts from an empty file
            texts.remove(&mut config_files, paths, Some(""));
            continue;
        }
        if file.mode != FileMode::Content && !file.source.is_file() {
            continue;
        }
        // a template is rendered only with the renderer that cannot run
        // commands, read the environment or files, or resolve secrets, so a
        // preview has no side effects. A template that needs more is not
        // rendered: its target leaves the simulation, as the file on disk may
        // be stale
        let rendered = if file.mode == FileMode::Template {
            match system::files::render_template_for_oci(config, file) {
                Ok(body) => Some(body),
                Err(err) => {
                    texts.remove(&mut config_files, paths, None);
                    debug!(
                        "bootstrap: template config target {} not rendered in dry-run config \
                         simulation: {err}",
                        file.target.display()
                    );
                    continue;
                }
            }
        } else {
            None
        };
        let contents = if let Some(body) = rendered {
            Ok(body)
        } else if file.mode == system::files::FileMode::Content {
            Ok(file.content.clone().expect("inline content"))
        } else {
            crate::file::read_to_string(&file.source)
        };
        match contents {
            Ok(body) => {
                if let Err(err) = texts.write(&mut config_files, paths, &body) {
                    warn!(
                        "[dotfiles].\"{}\": failed to parse config source {}: {err}",
                        file.target_raw,
                        file.source.display()
                    );
                }
            }
            Err(err) => {
                warn!(
                    "[dotfiles].\"{}\": failed to read config source {}: {err}",
                    file.target_raw,
                    file.source.display()
                );
            }
        }
    }
    for edit in edits {
        let Some(paths) = texts.config_paths(config, &edit.path) else {
            continue;
        };
        if paths.iter().any(|path| texts.unavailable.contains(path)) {
            debug!(
                "bootstrap: edit for config target {} skipped in dry-run config simulation \
                 because the preceding file template was not rendered",
                edit.path.display()
            );
            continue;
        }
        let body = match paths.iter().find_map(|path| texts.bodies.get(path)) {
            Some(body) => body.clone(),
            None if edit.path.exists() => match crate::file::read_to_string(&edit.path) {
                Ok(body) => body,
                Err(err) => {
                    warn!(
                        "[dotfiles].\"{}\": failed to read config target {}: {err}",
                        edit.config_key(),
                        edit.path.display()
                    );
                    continue;
                }
            },
            None => String::new(),
        };
        match system::edits::apply_dry_run_to_string(config, edit, &body) {
            Ok(Some(body)) => {
                if let Err(err) = texts.write(&mut config_files, paths, &body) {
                    warn!(
                        "[dotfiles].\"{}\": failed to parse edited config target {}: {err}",
                        edit.config_key(),
                        edit.path.display()
                    );
                }
            }
            Ok(None) => {
                debug!(
                    "bootstrap: edited config target {} skipped in dry-run config simulation \
                     because the edit requires template rendering",
                    edit.path.display()
                );
            }
            Err(err) => {
                warn!(
                    "[dotfiles].\"{}\": failed to simulate config edit for {}: {err}",
                    edit.config_key(),
                    edit.path.display()
                );
            }
        }
    }
    Ok(config_files)
}

fn parse_mise_config_body(
    path: &std::path::Path,
    body: &str,
) -> Result<Arc<dyn config::config_file::ConfigFile>> {
    Ok(Arc::new(
        config::config_file::mise_toml::MiseToml::from_str(body, path)?,
    ))
}

/// Whether a dotfile target is mise configuration: a conventional config path
/// or a file this run already loaded.
pub(super) fn is_config_target(config: &Config, path: &std::path::Path) -> bool {
    is_mise_config_target(path) || config.config_files.contains_key(path)
}

/// A config target the dry-run simulation can parse as TOML: a loaded
/// `.tool-versions` or idiomatic version file is not.
fn is_simulated_config_target(config: &Config, path: &std::path::Path) -> bool {
    is_config_target(config, path)
        && (!is_miserc_filename(path) || config.config_files.contains_key(path))
        && (!config.config_files.contains_key(path)
            || path.extension().is_some_and(|ext| ext == "toml")
            || config::config_file::is_mise_toml_filename(path))
}

/// A miserc file has its own schema (`env` is a list there), so the preview
/// must not read it as a config file. `miserc.toml` is one only directly in a
/// config directory: in `conf.d/` it is an ordinary config fragment.
fn is_miserc_filename(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    match name {
        ".miserc.toml" | ".miserc.local.toml" => true,
        "miserc.toml" | "miserc.local.toml" => path.parent().is_some_and(|parent| {
            parent == *dirs::CONFIG || parent == *dirs::SYSTEM_CONFIG || parent.ends_with(".config")
        }),
        _ => false,
    }
}

fn is_mise_config_target(path: &std::path::Path) -> bool {
    [
        &*crate::env::MISE_GLOBAL_CONFIG_FILE,
        &*crate::env::MISE_SYSTEM_CONFIG_FILE,
    ]
    .into_iter()
    .any(|file| file.as_deref() == Some(path))
        || path.starts_with(*dirs::CONFIG)
        || path.starts_with(*dirs::SYSTEM_CONFIG)
        || config::DEFAULT_CONFIG_FILENAMES.iter().any(|filename| {
            filename.ends_with(".toml") && !filename.contains('*') && path.ends_with(filename)
        })
        || (path.extension().is_some_and(|ext| ext == "toml")
            && path
                .parent()
                .is_some_and(|parent| parent.ends_with(".config/mise/conf.d")))
}

const DECLINED: &str = "dotfiles apply declined";

pub(super) fn declined() -> Summary {
    Summary {
        message: Some(DECLINED.into()),
    }
}

pub(super) fn is_declined(summary: &Summary) -> bool {
    summary.message.as_deref() == Some(DECLINED)
}

pub(crate) async fn run_dotfiles_apply(cmd: DotfilesApply) -> Result<()> {
    // one operation around both hook phases and the apply itself, so a
    // hook that edits a tracked file is inside the checkpoint pair
    let dry_run = cmd.dry_run();
    OperationScope::wrap("dotfiles apply", dry_run, async move {
        let mut config = Config::get().await?;
        let hooks = system::hooks_from_config(&config);
        if bootstrap_hooks_enabled() {
            let run = |hook: &&BootstrapHook| hook_part(hook.phase) == BootstrapPart::Dotfiles;
            check_accounts(hooks.iter().filter(run))?;
        }
        run_bootstrap_hooks(&config, &hooks, BootstrapHookPhase::PreDotfiles, dry_run).await?;
        // mise's own configuration is written first and read again, so a
        // rule it adds applies in this run instead of the next one. A dry
        // run previews that write, then plans the rest against the sources
        // it would write.
        // resolved once, before either pass writes, so the first pass cannot
        // change which commands run
        let reload = system::history::config::reload_commands()?;
        let Some(done) =
            cmd.run_config_entries(&config, &reload, |path| is_config_target(&config, path))?
        else {
            return Ok(());
        };
        let mut first_pass_files = vec![];
        let apply_config = if dry_run {
            let (files, edits) = cmd.requests(&config)?;
            first_pass_files = files.clone();
            let mut texts = DryRunTexts::default();
            let config_files = simulate_dotfiles_dry_run(&config, &files, &edits, &mut texts)?;
            config.with_bootstrap_dry_run_config_files(config_files, &texts.changes)?
        } else {
            Config::reset().await?
        };
        let (files, edits) = cmd.requests_after_config(&apply_config)?;
        if !cmd.run_inner(apply_config, &reload, Some(&done)).await? {
            return Ok(());
        }
        let hooks = if dry_run {
            // the files the first pass would write count too, even when the
            // new config no longer lists them
            first_pass_files.extend(files);
            let mut texts = DryRunTexts::default();
            let config_files =
                simulate_dotfiles_dry_run(&config, &first_pass_files, &edits, &mut texts)?;
            config = config.with_bootstrap_dry_run_config_files(config_files, &texts.changes)?;
            system::hooks_from_config(&config)
        } else {
            config = Config::reset().await?;
            system::hooks_from_config(&config)
        };
        run_bootstrap_hooks(&config, &hooks, BootstrapHookPhase::PostDotfiles, dry_run).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that one pass removes and a later one writes goes back to the
    /// path the main config had for it, whatever path the later pass finds first.
    #[test]
    fn test_dry_run_write_after_a_removal_keeps_the_main_path() {
        let [linked, real] = ["/link/mise.toml", "/root/mise.toml"].map(PathBuf::from);
        let mut texts = DryRunTexts::default();
        let mut config_files = config::ConfigMap::new();

        let paths = texts.main_path_first([linked.clone(), real.clone()].into());
        texts
            .write(&mut config_files, paths.clone(), "[vars]\nx = \"old\"\n")
            .unwrap();
        texts.remove(&mut config_files, paths, Some(""));
        assert!(config_files.is_empty());
        assert!(texts.changes.root_files.is_empty());
        assert_eq!(texts.changes.removed.len(), 2);

        let paths = texts.main_path_first([real.clone(), linked.clone()].into());
        texts
            .write(&mut config_files, paths, "[vars]\nx = \"new\"\n")
            .unwrap();
        assert!(config_files.keys().eq([&linked]));
        assert!(texts.changes.root_files.keys().eq([&real]));
        assert!(texts.changes.removed.is_empty());
    }
}
