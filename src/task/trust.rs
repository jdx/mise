//! Whether a task's definition and script are trusted, and whether only the operator wrote it.

use super::usage_script::TaskScript;
use super::{Task, task_fetcher};
use crate::config::{self, Config, SettingsExt};
use crate::file::display_path;
use jdx_err::Result;
use std::path::Path;
use std::sync::Arc;

impl Task {
    /// Whether `path`, one of this task's config sources, is the user's own rather than a
    /// project's: global or system config, a file in a global task directory, or the file
    /// this task was loaded from when global or system config's task includes reached it.
    /// Only loading sets `global` (a task definition that declares it is ignored), so it
    /// says which config named the file wherever that file is.
    fn config_source_is_global(&self, path: &Path) -> bool {
        config::is_global_config(path)
            || config::is_global_task_include_path(path)
            || (self.global && path == self.config_source)
    }

    /// Whether the user vouches for every file this task is defined in, so commands its
    /// definition names may run before `mise run`, as shell completion runs a usage spec's
    /// `complete run=` and `mount`. A `[tasks]`-only config and a template-free task file load
    /// without trust because they are inert until run; this is what tells the two apart.
    ///
    /// The user's own files count (see [`Self::config_source_is_global`]). A project's files
    /// count once the project is trusted: the file itself, its config root, or one of the
    /// root's own config files, which is what lets the root's task includes load without a
    /// check of their own. Safe mode keeps project config inert, trusted or not.
    ///
    /// The script a TOML task names with `file` is one of those files: its `#USAGE` lines are
    /// the task's usage spec. See [`Self::file_is_trusted`].
    ///
    /// A command typed on a terminal trusts the project it runs in, as it does when loading
    /// config that needs trust (see `trust_check`), so here it trusts the project of every
    /// source that is not trusted yet. A command that does not count as typed there leaves the
    /// task untrusted.
    pub async fn is_trusted(&self, config: &Arc<Config>) -> bool {
        self.definition_is_trusted(config) && self.file_is_trusted(config).await
    }

    /// [`Self::is_trusted`] for the files the task is defined in only, leaving out the script
    /// a `file` task names: what the definition alone declares, such as its `vars`, `env` and
    /// the input groups its config cascades, needs no more.
    pub(crate) fn definition_is_trusted(&self, config: &Config) -> bool {
        self.trust_typed_project_for_script();
        self.sources_are_trusted(config) || self.trust_typed_sources(config)
    }

    /// A config `mise set` wrote in an untrusted project is trusted as a file alone, which speaks
    /// for no script it names (see `vouches_for_project`). A command typed on a terminal trusts
    /// the project for that script all the same, as it would have before the write.
    fn trust_typed_project_for_script(&self) {
        use crate::config::config_file::{is_path_trusted, vouches_for_project};
        if self.file.is_none() || !self.file_needs_own_trust() {
            return;
        }
        let files_alone = self.config_sources().into_iter().filter(|path| {
            !self.config_source_is_global(path)
                && is_path_trusted(path)
                && !vouches_for_project(path)
        });
        for path in files_alone {
            if let Err(err) = config::config_file::trust_typed_task_source(path) {
                warn!("could not trust {}: {err:#}", display_path(path));
            }
        }
    }

    fn trust_typed_sources(&self, config: &Config) -> bool {
        let untrusted = self.config_sources().into_iter().filter(|path| {
            !self.config_source_is_global(path) && !config::config_file::is_path_trusted(path)
        });
        for path in untrusted {
            match config::config_file::trust_typed_task_source(path) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(err) => {
                    warn!("could not trust {}: {err:#}", display_path(path));
                    return false;
                }
            }
        }
        self.sources_are_trusted(config)
    }

    fn sources_are_trusted(&self, config: &Config) -> bool {
        use crate::config::config_file::{is_path_trusted, is_trusted, vouches_for_project};
        let safe_mode = config::Settings::safe_mode();
        let trusted = |path: &Path| {
            self.config_source_is_global(path) || (!safe_mode && is_path_trusted(path))
        };
        let root_trusted = || {
            !safe_mode
                && self.config_root.as_deref().is_some_and(|root| {
                    is_trusted(root)
                        || config.config_files.values().chain(&self.cf).any(|cf| {
                            cf.config_root() == root
                                && !config::is_global_config(cf.get_path())
                                && vouches_for_project(cf.get_path())
                        })
                })
        };
        (trusted(&self.config_source) || root_trusted())
            && self.additional_config_sources.iter().all(|p| trusted(p))
    }

    /// Whether the script a TOML task names with `file = "..."` is covered by the trust of the
    /// config that names it, or else trusted itself.
    ///
    /// The paranoid `config` category binds a project config's trust to its own content, which
    /// does not cover a script on disk that changes without it, so there the script needs
    /// trust of its own, as a script found in a task directory does before it loads. Global
    /// config is trusted by path, and so are the scripts it names. A remote file is not a path
    /// `mise trust` can name, so it stays with the config that names it.
    async fn file_is_trusted(&self, config: &Arc<Config>) -> bool {
        if !self.file_needs_own_trust() {
            return true;
        }
        // The path the usage spec is read from. A template that does not render names no file.
        match self.file_path(config).await {
            Ok(Some(file)) => self.resolved_file_is_trusted(&file),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn file_needs_own_trust(&self) -> bool {
        !(self.file_from_discovery
            || self.remote_file_source.is_some()
            || task_fetcher::TaskFetcher::is_unfetched_remote_task(self)
            || (!config::Settings::get().paranoid.config() && !self.is_trusted_as_file_alone())
            || self
                .config_sources()
                .into_iter()
                .all(|p| self.config_source_is_global(p)))
    }

    /// Whether a config defining this task is trusted by itself, as one `mise set` wrote is, so
    /// its trust speaks for no script beside it (see `vouches_for_project`).
    fn is_trusted_as_file_alone(&self) -> bool {
        use crate::config::config_file::{is_path_trusted, vouches_for_project};
        self.config_sources().into_iter().any(|p| {
            !self.config_source_is_global(p) && is_path_trusted(p) && !vouches_for_project(p)
        })
    }

    /// Fails when paranoid mode reaches `file`, the script this task runs, through a link inside
    /// a project that leads out of it. The link is the project's to change, so no approval of the
    /// script's content can vouch for what runs; this refuses the run as loading refuses linked
    /// config ([`config::config_file::ensure_trust_can_approve`]). `trusted_config_paths` still
    /// approves it.
    pub(crate) fn ensure_linked_script_can_run(&self, file: &Path) -> Result<()> {
        if self.file_needs_own_trust() && !config::config_file::is_script_trusted(file) {
            config::config_file::ensure_script_trust_can_approve(file)?;
        }
        Ok(())
    }

    fn resolved_file_is_trusted(&self, file: &Path) -> bool {
        self.resolved_script_is_trusted(file, None)
    }

    /// [`Self::resolved_file_is_trusted`], judged for `text` when the script was read: the
    /// script's own trust is bound to its content, and the text that is parsed is the text
    /// that has to be trusted, not the file as it is when read again.
    fn resolved_script_is_trusted(&self, file: &Path, text: Option<&str>) -> bool {
        use config::config_file::{is_script_trusted, is_script_trusted_for_content};
        !self.file_needs_own_trust()
            || self.config_source_is_global(file)
            || match text {
                Some(text) => is_script_trusted_for_content(file, text),
                None => is_script_trusted(file),
            }
    }

    /// [`Self::is_trusted`] for parsing `script`, the script [`Self::file_path`] resolved and
    /// read for that parse. A `file` template can render another path each time, and the file
    /// can change between two reads, so the path that is read and the text read from it are
    /// what is checked.
    pub(crate) fn is_trusted_to_read_script(&self, config: &Config, script: &TaskScript) -> bool {
        !script.refused
            && self.definition_is_trusted(config)
            && self.resolved_script_is_trusted(&script.path, script.text.as_deref().ok())
    }

    /// Whether only the operator wrote this task: every file it is defined in is their own
    /// (see [`Self::config_source_is_global`], as trust judges it), including a task file
    /// their config's task includes name from elsewhere, and it extends no template.
    /// Applying a template records the template's file as a config source, but some tasks are
    /// built before templates are applied, and a template can come from a project.
    pub(super) fn is_operators(&self) -> bool {
        self.extends.is_none()
            && self
                .config_sources()
                .into_iter()
                .all(|path| self.config_source_is_global(path))
    }
}
