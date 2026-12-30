//! Portable Python tool environments, wheel-only except for the packages
//! `allow_builds` names. uv owns dependency resolution; mise owns lock
//! persistence, interpreter selection, and executable exposure.
use super::*;
use crate::errors::Error;
use crate::lockfile::{GraphRef, NativeGraph, UvLock};
use jdx_err::WrapErr;
use mise_util::env::env_key_eq;
use mise_util::env_value::EnvValue;
use std::collections::BTreeSet;
use std::path::PathBuf;

const MIN_UV_VERSION: &str = "0.12.10";
const PROJECT_NAME: &str = "mise-pypi-tool-environment";
/// What `uv lock` exits with when the requirements have no solution. Any other
/// failure, such as an unreachable index, exits with 2.
const UV_NO_SOLUTION: i32 = 1;

/// The variables that tell uv which interpreter to use. Setting one is a choice mise
/// leaves to uv when it manages no Python itself.
const UV_PYTHON_SELECTION_VARS: [&str; 4] = [
    "UV_PYTHON",
    "UV_PYTHON_PREFERENCE",
    "UV_MANAGED_PYTHON",
    "UV_NO_MANAGED_PYTHON",
];

/// Prints what makes an environment built with an interpreter differ from another's.
const PYTHON_IDENTITY: &str = "import sys, sysconfig; print((sys.implementation.name, sys.version_info[:2], sysconfig.get_config_var('SOABI'), sysconfig.get_platform()))";

/// How `uv lock` and the `uv sync` replay are told which interpreter to use.
#[derive(Clone)]
enum LockPython {
    /// An interpreter that is already installed.
    Installed(OsString),
    /// A selected version that is not installed; uv fetches it when `download` is set.
    Version { request: OsString, download: bool },
    /// Nothing mise knows about: uv searches on its own, and only fetches an interpreter
    /// when `download` is set.
    Unspecified { download: bool },
}

impl LockPython {
    fn apply(&self, cmd: CmdLineRunner<'static>) -> CmdLineRunner<'static> {
        match self {
            Self::Installed(python) => cmd.arg("--python").arg(python).arg("--no-python-downloads"),
            Self::Version { request, download } => {
                let cmd = cmd.arg("--python").arg(request);
                if *download {
                    cmd
                } else {
                    cmd.arg("--no-python-downloads")
                }
            }
            Self::Unspecified { download: true } => cmd,
            Self::Unspecified { download: false } => cmd.arg("--no-python-downloads"),
        }
    }
}
/// Whether a Python version is a release number uv can be asked for, as opposed to
/// `system`, a path or a ref.
fn is_plain_python_release(version: &str) -> bool {
    let mut parts = version.split('.');
    parts.clone().count() <= 3
        && parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

const DISCOVER_SCRIPTS: &str = r#"
import importlib.metadata
import json
import os
from pathlib import Path
import sys

packages = json.loads(sys.argv[1])
scripts = Path(sys.argv[2]).resolve()
# Tests preset IS_WINDOWS to exercise the Windows branch anywhere.
windows = globals().get("IS_WINDOWS", os.name == "nt")
names = set()
for package in packages:
    try:
        distribution = importlib.metadata.distribution(package)
    except importlib.metadata.PackageNotFoundError:
        # Requirements with inactive environment markers are part of the
        # portable lock but are intentionally absent from this environment.
        continue
    for entry in distribution.entry_points:
        if entry.group not in ("console_scripts", "gui_scripts"):
            continue
        if not windows:
            names.add(entry.name)
            continue
        # uv drops a trailing ".py" from the entry point name before adding
        # the executable suffix; pip keeps it. Take whichever launcher exists.
        candidates = [f"{entry.name}.exe"]
        if entry.name.endswith(".py"):
            candidates.append(f"{entry.name[:-3]}.exe")
        names.add(next((c for c in candidates if (scripts / c).is_file()), candidates[0]))
    names.update(
        path.name
        for file in distribution.files or []
        if (path := Path(distribution.locate_file(file)).resolve()).parent == scripts
        and path.is_file()
    )
print(json.dumps(sorted(names)))
"#;

impl PIPXBackend {
    pub(crate) fn uv_lock_allowed(&self, tv: &ToolVersion) -> bool {
        Settings::get().pypi.uvx != Some(false)
            && !PipxOptions::new(&tv.request.options().literal()).uvx_disabled()
            && matches!(
                self.tool_name().parse::<PipxRequest>(),
                Ok(PipxRequest::Pypi(_))
            )
    }

    /// The lockfile revision a request's uv graph requirement comes from.
    ///
    /// A version resolved from the lockfile answers to its entry, graph or
    /// not. An upgrade resolves outside the lockfile, so it only inherits the
    /// requirement from a recorded graph: version-only entries (which an
    /// upgrade of a graphless global tool writes) must stay version-only. A
    /// bump or a hand-edited pin rewrites the selector itself, which needs
    /// `replaced_entry_lockfile_version`.
    pub(crate) fn uv_lockfile_version(
        &self,
        config: &Config,
        tv: &ToolVersion,
    ) -> Result<Option<u32>> {
        if tv.resolved_from_lockfile() {
            return crate::lockfile::version_for_request(config, &tv.request);
        }
        match Self::graph_lockfile_version(config, &tv.request)? {
            Some(revision) => Ok(Some(revision)),
            None if crate::lockfile::is_one_off_request(tv) => Ok(None),
            None => Self::replaced_entry_lockfile_version(config, &tv.request),
        }
    }

    /// The lockfile revision of the entry matching `request`, if that entry
    /// records a dependency graph.
    fn graph_lockfile_version(config: &Config, request: &ToolRequest) -> Result<Option<u32>> {
        if !Settings::get().lockfile_enabled() {
            return Ok(None);
        }
        match request.lockfile_resolve(config)? {
            Some(entry) if entry.uv.is_some() => {
                crate::lockfile::version_for_request(config, request)
            }
            _ => Ok(None),
        }
    }

    /// The lockfile revision of the global entry this request replaces.
    ///
    /// An install that resolves outside the lockfile — an `upgrade --bump`
    /// or a hand-edited pin — replaces the owning global config's entry for
    /// the backend, whatever version that entry records. The replacement
    /// inherits the entry's requirement only when the backend has exactly
    /// one entry and that entry carries a uv graph; with several entries a
    /// graph-bearing sibling must never lend its graph to a version-only
    /// request, so ambiguity stays version-only, and graph creation for
    /// global tools is never implicit.
    fn replaced_entry_lockfile_version(
        config: &Config,
        request: &ToolRequest,
    ) -> Result<Option<u32>> {
        if !Settings::get().lockfile_enabled() {
            return Ok(None);
        }
        let Some(owner) = request.lockfile_source() else {
            return Ok(None);
        };
        if !owner.path().is_some_and(crate::config::is_global_config) {
            return Ok(None);
        }
        let lockfile = request.read_lockfile(config)?;
        let mut entries = lockfile
            .tools_for(&request.ba().short)
            .into_iter()
            .flatten();
        let (Some(entry), None) = (entries.next(), entries.next()) else {
            // Zero or several predecessors: stay version-only rather than guess.
            return Ok(None);
        };
        if entry.uv.is_none() {
            return Ok(None);
        }
        Ok(Some(
            lockfile.entry_lockfile_version(&request.ba().short, entry),
        ))
    }

    pub(crate) fn uv_lock_options_supported(&self, tv: &ToolVersion) -> bool {
        let raw = tv.request.options().literal();
        let opts = PipxOptions::new(&raw);
        [opts.uvx_args(), opts.pipx_args()]
            .into_iter()
            .flatten()
            .all(|s| s.trim().is_empty())
    }

    pub(crate) fn validate_lock_options(&self, tv: &ToolVersion) -> Result<()> {
        if !self.uv_lock_options_supported(tv) {
            bail!(
                "{} dependency locking does not support uvx_args or pipx_args",
                self.ba.short
            );
        }
        if !self.uv_lock_allowed(tv) {
            bail!(
                "{} has a uv dependency graph; use uv with a PyPI package to replay it",
                self.ba.short
            );
        }
        Ok(())
    }

    /// Whether installing `tv` needs a uv dependency graph: its lockfile
    /// revision records one, or a new resolution would create one.
    pub(crate) fn uv_graph_required(&self, config: &Config, tv: &ToolVersion) -> Result<bool> {
        // Index sources reach uv only through the graph's project file, so a tool
        // that sets them has no version-only install.
        if PipxOptions::new(&tv.request.options().literal()).has_index_options() {
            return Ok(true);
        }
        let revision = self.uv_lockfile_version(config, tv)?;
        Ok(revision.is_some_and(|v| v >= 2)
            || (!tv.resolved_from_lockfile()
                && Settings::get().lockfile_creation_enabled()
                && !crate::lockfile::is_one_off_request(tv))
            || crate::lockfile::generation_will_lock_graph(config, tv)?)
    }

    /// Why `--locked` refuses a version whose required uv graph is missing.
    pub(crate) fn missing_uv_graph_error(
        &self,
        config: &Config,
        tv: &ToolVersion,
    ) -> jdx_err::Report {
        self.validate_lock_options(tv).err().unwrap_or_else(|| {
            let reason = self
                .lockfile_options(
                    &tv.request,
                    &crate::backend::platform_target::PlatformTarget::from_current(),
                )
                .ok()
                .and_then(|options| {
                    crate::lockfile::ignored_graph_reason(
                        config,
                        &tv.request,
                        &tv.version,
                        &options,
                        "uv",
                    )
                });
            match reason {
                Some(reason) => jdx_err::err!(
                    "{} has no uv dependency graph mise can use: {reason}",
                    self.ba.short
                ),
                None => jdx_err::err!(
                    "{} has no uv dependency graph; run `mise lock`",
                    self.ba.short
                ),
            }
        })
    }

    /// Whether the configuration has a tool request for `uv`, whether or not it
    /// is installed. The request is not resolved: `latest` or a prefix has no
    /// installed version to resolve to yet, and still counts.
    pub(crate) async fn uv_configured(&self, config: &Arc<Config>) -> bool {
        config.get_tool_request_set().await.is_ok_and(|requests| {
            !requests
                .filter_by_tool(["uv".to_string()].into())
                .tools
                .is_empty()
        })
    }

    async fn lock_uv_program(&self, config: &Arc<Config>) -> Result<PathBuf> {
        let uv = self.spawnable_dependency(config, None, "uv").await
            .ok_or_else(|| err!("Python dependency locks require uv >= {MIN_UV_VERSION}; install it with `mise use uv`"))?;
        let output = CmdLineRunner::new(&uv).arg("--version").read().await?;
        let version = output
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| err!("cannot determine uv version"))?;
        if semver_is_older_than(version, MIN_UV_VERSION).unwrap_or(true) {
            bail!("Python dependency locks require uv >= {MIN_UV_VERSION}");
        }
        Ok(uv)
    }

    /// The version of the project's own `python` as uv can request it, when the
    /// configuration names one that is a plain release number (`3.12`, `3.12.4`).
    async fn configured_python_request(&self, config: &Arc<Config>) -> Option<String> {
        let ts = self
            .dependency_toolset_of(config, Some("python"))
            .await
            .ok()?;
        let (_, python) = ts
            .list_current_versions()
            .into_iter()
            .find(|(_, tv)| tv.ba().short == "python")?;
        is_plain_python_release(&python.version).then_some(python.version)
    }

    async fn configured_python_identity(&self, config: &Arc<Config>) -> Option<String> {
        // Resolving a version that has a uv graph ends up here, and `pipx` and `uv` can be
        // such versions too: resolving them as well would never end once they depend on
        // each other. Only python is needed.
        let ts = self
            .dependency_toolset_of(config, Some("python"))
            .await
            .ok()?;
        let (_, python) = ts
            .list_current_versions()
            .into_iter()
            .find(|(_, tv)| tv.ba().short == "python")?;
        Some(format!(
            "{}:{}:{}",
            python.ba().full(),
            python.version,
            Self::python_installation_identity(&python)
        ))
    }

    /// Which installation of Python an environment was built with. An installation of the
    /// identity layout is named by what it answers (its identity digest): the directory it
    /// sits in is only a hash of that, and its absolute path moves with the data directory.
    /// A legacy installation is identified by its path, as it always was.
    fn python_installation_identity(python: &ToolVersion) -> String {
        let install_path = python.install_path();
        if crate::install_layout::resolver::dir_name_of(&install_path).is_some()
            && let Some(identity) = crate::install_layout::resolver::identity_of(python)
        {
            return identity.digest().to_base32();
        }
        install_path.display().to_string()
    }

    pub(crate) async fn restore_uv_python(&self, config: &Arc<Config>, tv: &mut ToolVersion) {
        // A selected interpreter is part of this environment's identity, not a
        // preference for whatever Python is active in the configuration. The
        // provenance file is the only safe way to recover that identity before
        // installation. In particular, do not let a later default-Python
        // upgrade silently rebind a selected tool.
        if PipxOptions::new(&tv.request.options().literal())
            .selected_python()
            .ok()
            .flatten()
            .is_some()
        {
            // Resolve the current selected-runtime request in its owner scope.
            // A receipt describes the environment that exists on disk, but must
            // not make a later lockfile pin silently keep that old runtime.
            let dependency = super::selected_python_dependency(&tv.request)
                .ok()
                .flatten();
            if let Some(dependency) = dependency
                && let Ok(python) =
                    ToolVersion::resolve(config, dependency, &Default::default()).await
                && let Ok(backend) = python.backend()
                && let Ok(Some(path)) = backend.which(config, &python, "python").await
            {
                tv.uv_python = Some((
                    path,
                    format!(
                        "{}:{}:{}",
                        python.ba().full(),
                        python.version,
                        Self::python_installation_identity(&python)
                    ),
                ));
            }
            return;
        }
        if let Some(identity) = self.configured_python_identity(config).await {
            tv.uv_python = Some((PathBuf::new(), identity));
            return;
        }
        Self::restore_system_uv_python(tv);
    }

    fn restore_system_uv_python(tv: &mut ToolVersion) {
        // Installed environments remain usable without rediscovering a system Python.
        let prefix = format!("{}~uv~", tv.version);
        let roots = std::iter::once(tv.ba().installs_path().to_path_buf()).chain(
            crate::env::shared_install_dirs()
                .into_iter()
                .map(|root| root.join(tv.ba().tool_dir_name())),
        );
        let mut paths: Vec<PathBuf> = vec![];
        for entry in roots
            .filter_map(|root| std::fs::read_dir(root).ok())
            .flatten()
            .flatten()
        {
            if !entry.file_name().to_string_lossy().starts_with(&prefix) {
                continue;
            }
            // Under the identity layout the entry is a version link, and the environment
            // is in the installation that link names.
            let path = entry.path();
            paths.push(crate::install_layout::resolver::link_target(&path).unwrap_or(path));
        }
        // An installation whose version link is missing is still an installation.
        paths.extend(
            crate::install_layout::resolver::installs_of(tv.ba())
                .into_iter()
                .filter(|(name, _)| name.starts_with(&prefix))
                .map(|(_, dir)| dir),
        );
        for (i, path) in paths.iter().enumerate() {
            if paths[..i].iter().any(|seen| same_directory(seen, path)) {
                continue;
            }
            let Ok(contents) = crate::file::read_to_string(path.join(".mise-uv/python.json"))
            else {
                continue;
            };
            let Ok(python) = serde_json::from_str::<(PathBuf, String)>(&contents) else {
                continue;
            };
            let mut candidate = tv.clone();
            candidate.uv_python = Some(python);
            if same_directory(&candidate.install_path(), path) {
                trace!(
                    "restored the interpreter of {} from {}",
                    tv.style(),
                    path.display()
                );
                tv.uv_python = candidate.uv_python;
                return;
            }
        }
    }

    pub(crate) async fn bind_uv_python(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
    ) -> Result<()> {
        let raw = tv.request.options().literal();
        let selected = PipxOptions::new(&raw).selected_python()?;
        let (python, identity) = if selected.is_some() {
            let dependencies = ctx.dependency_context(&tv.request).await?;
            let (_, selected) = dependencies
                .toolset
                .list_current_versions()
                .into_iter()
                .find(|(_, candidate)| candidate.ba().short == "python")
                .ok_or_else(|| err!("missing selected Python dependency"))?;
            let python = dependencies
                .toolset
                .which_bin_spawnable(&ctx.config, "python")
                .await
                .ok_or_else(|| err!("selected Python dependency is not executable"))?;
            (
                python,
                format!(
                    "{}:{}:{}",
                    selected.ba().full(),
                    selected.version,
                    Self::python_installation_identity(&selected)
                ),
            )
        } else if self.uv_selects_python(&ctx.config, tv).await? {
            let python = self.uv_selected_python(ctx, tv).await?;
            let identity = Self::python_identity(&python).await?;
            (python, identity)
        } else {
            let python = self.spawnable_dependency(&ctx.config, None, "python").await
                .ok_or_else(|| err!("Python graph installs require an installed interpreter; add python to your config (`mise use python`) and run `mise install`"))?;
            let identity =
                if let Some(identity) = self.configured_python_identity(&ctx.config).await {
                    identity
                } else {
                    Self::python_identity(&python).await?
                };
            (python, identity)
        };
        tv.uv_python = Some((python, identity));
        Ok(())
    }

    async fn python_identity(python: &Path) -> Result<String> {
        let output = CmdLineRunner::new(python)
            .args(["-I", "-c", PYTHON_IDENTITY])
            .read()
            .await?;
        Ok(output.trim().to_owned())
    }

    /// Whether uv, rather than PATH, picks the interpreter of a graph: mise has no Python
    /// for the tool, and the environment uv runs with says which one uv should use.
    async fn uv_selects_python(&self, config: &Arc<Config>, tv: &ToolVersion) -> Result<bool> {
        let config_env = config.env().await?;
        let removed = &config.env_results().await?.env_remove;
        let install_env = tv.install_env();
        let set = UV_PYTHON_SELECTION_VARS.iter().any(|key| {
            child_env_value(key, &install_env, &config_env, removed, |key| {
                std::env::var(key).ok()
            })
            .is_some_and(|value| !value.is_empty())
        });
        Ok(set && self.configured_python_identity(config).await.is_none())
    }

    /// The interpreter uv uses for the locked graph of `tv`, which uv may download.
    ///
    /// An environment made in a project with the graph's Python range is the one command
    /// that applies all of uv's settings: `uv python find` ignores `UV_PYTHON` and never
    /// downloads, and `uv python install` ignores the preference.
    async fn uv_selected_python(&self, ctx: &InstallContext, tv: &ToolVersion) -> Result<PathBuf> {
        let lock = tv
            .uv_lock
            .as_ref()
            .ok_or_else(|| err!("missing uv lock"))?
            .load()?;
        let uv = self.lock_uv_program(&ctx.config).await?;
        let temp = tempfile::tempdir()?;
        crate::file::write(
            temp.path().join("pyproject.toml"),
            toml::to_string(&lock.project)?,
        )?;
        let venv = temp.path().join(".venv");
        ctx.pr.set_message("selecting Python with uv".to_owned());
        let cmd = self
            .uv_lock_command(&ctx.config, tv, &uv, temp.path())
            .await?
            .args(["venv", "--no-config"])
            .env_remove("UV_NO_PROJECT")
            .env_remove("UV_VENV_SEED");
        LockPython::Unspecified {
            download: !Settings::get().offline(),
        }
        .apply(cmd)
        .arg(&venv)
        .with_pr(ctx.pr.as_ref())
        .execute()
        .wrap_err("uv found no Python for the dependency graph")?;
        let python = if cfg!(windows) {
            // The environment holds a launcher here, not a link.
            CmdLineRunner::new(venv.join("Scripts").join("python.exe"))
                .args(["-I", "-c", "import sys; print(sys._base_executable)"])
                .read()
                .await?
                .trim()
                .into()
        } else {
            // Not `sys._base_executable`, which is the environment's own python before 3.11.
            std::fs::read_link(venv.join("bin").join("python"))?
        };
        Ok(python)
    }

    fn lock_requirement(&self, tv: &ToolVersion) -> Result<String> {
        let PipxRequest::Pypi(package) = self.tool_name().parse()? else {
            bail!("uv graph locking requires a PyPI package");
        };
        let raw = tv.request.options().literal();
        let opts = PipxOptions::new(&raw);
        Ok(format!(
            "{package}{}=={}",
            opts.extras().map(|v| format!("[{v}]")).unwrap_or_default(),
            tv.version
        ))
    }

    fn lock_requirements(&self, tv: &ToolVersion) -> Result<Vec<String>> {
        let raw = tv.request.options().literal();
        let opts = PipxOptions::new(&raw);
        let mut requirements = vec![self.lock_requirement(tv)?];
        requirements.extend(opts.with()?);
        requirements.extend(opts.expose()?);
        // uv applies a source to direct dependencies only, and rejects one for
        // anything else, so name the mistake before uv does.
        let direct = requirements
            .iter()
            .filter_map(|requirement| PipxOptions::requirement_package_name(requirement))
            .map(super::normalize_package_name)
            .collect::<Vec<_>>();
        for (normalized, (package, _)) in opts.sources()? {
            if !direct.contains(&normalized) {
                bail!(
                    "source {package} is not the tool or one of its `with` or `expose` requirements"
                );
            }
        }
        Ok(requirements)
    }

    async fn uv_lock_command(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        uv: &Path,
        project: &Path,
    ) -> Result<CmdLineRunner<'static>> {
        // Installing refuses `install_env` in safe mode (`ensure_safe_install_options`), and
        // `mise lock` starts uv without installing anything, so this is where uv gets it.
        if !tv.install_env().is_empty() {
            Settings::ensure_not_safe(&format!(
                "using tool-level install_env for {}",
                self.ba.short
            ))?;
        }
        let (own, priority) = self.get_request_registry(config, &tv.request).await?;
        let index = ToolIndex::new(&Self::registry_url_or_global(own.as_deref())?, priority)?;
        let raw = tv.request.options().literal();
        let config_env = config.env().await?;
        let removed = &config.env_results().await?.env_remove;
        let install_env = tv.install_env();
        let mut cmd = CmdLineRunner::new(uv).current_dir(project);
        for key in removed {
            cmd = cmd.env_remove(key);
        }
        let cmd = cmd
            .envs(&config_env)
            .env_values(install_env.clone())
            .env_remove("UV_PROJECT")
            .env_remove("UV_WORKING_DIR")
            .env_remove("UV_PROJECT_ENVIRONMENT")
            .env_remove("VIRTUAL_ENV");
        let mut cmd = index.configure_uv(cmd);
        // uv runs in `project`, not where the user's relative path starts.
        let python = child_env_value("UV_PYTHON", &install_env, &config_env, removed, |key| {
            std::env::var(key).ok()
        });
        if let Some(path) = python.as_deref().and_then(relative_python_path) {
            cmd = cmd.env("UV_PYTHON", std::env::current_dir()?.join(path));
        }
        // An index of the tool's `indexes` option has a name and a URL without a login, so
        // uv takes its credential from variables named for it.
        let indexes = PipxOptions::new(&raw).indexes()?;
        let named = indexes
            .iter()
            .filter_map(|table| {
                Some((
                    table.get("name").and_then(toml::Value::as_str)?,
                    table.get("url").and_then(toml::Value::as_str)?,
                ))
            })
            .collect::<Vec<_>>();
        let already_set = |key: &str| {
            (std::env::var_os(key).is_some() && !removed.iter().any(|name| env_key_eq(name, key)))
                || config_env.keys().any(|name| env_key_eq(name, key))
                || install_env.keys().any(|name| env_key_eq(name, key))
        };
        for (key, value) in named_index_login_env(&named, already_set) {
            cmd = cmd.env(key, value);
        }
        // The lock runs with `--no-config`, which also skips a `keyring-provider` in
        // the user's uv.toml, so the setting that authenticates mise's own index
        // requests has to reach uv here too.
        if keyring::enabled() {
            cmd = cmd.env("UV_KEYRING_PROVIDER", "subprocess");
        }
        Ok(cmd)
    }

    /// Passes uv the config file the tool's options need, written to `dir`.
    fn with_uv_config_file(
        tv: &ToolVersion,
        dir: &Path,
        cmd: CmdLineRunner<'static>,
    ) -> Result<CmdLineRunner<'static>> {
        let raw = tv.request.options().literal();
        let Some(uv_config) = PipxOptions::new(&raw).uv_config_file()? else {
            return Ok(cmd);
        };
        // Not named uv.toml: uv must read it only because it is passed here.
        let path = dir.join("mise-uv-config.toml");
        crate::file::write(&path, toml::to_string(&uv_config)?)?;
        Ok(cmd.arg("--config-file").arg(path))
    }

    /// The Python range a published release declares, or an empty string when it
    /// declares none. `allow_sdist` lets a release without wheels answer with its
    /// source distribution.
    async fn release_python_requirement(
        &self,
        registry: &str,
        package: &str,
        version: &str,
        allow_sdist: bool,
    ) -> Result<String> {
        // JSON release metadata supplies the Python constraint without running a
        // build backend. Simple-only indexes expose it on file links.
        if is_json_api(registry) {
            let url = registry.replace("{}", &format!("{package}/{version}"));
            let (url, headers) = keyring::index_request(registry, &url).await?;
            let metadata: Value = HTTP_FETCH.json_with_headers(url, &headers).await?;
            Ok(metadata
                .pointer("/info/requires_python")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned())
        } else {
            let (url, headers) =
                keyring::index_request(registry, &registry.replace("{}", package)).await?;
            let html = HTTP_FETCH.get_html_with_headers(url, &headers).await?;
            simple_index_python_requirement(package, version, &html, allow_sdist)
        }
    }

    /// Keeps the release-age cutoff from rejecting the locked tool's own release
    /// when its index does not date it.
    ///
    /// PEP 700 upload times are optional, and mise's version selection allows a
    /// release it cannot date (`VersionInfo::filter_by_date`), while uv treats a
    /// file without one as newer than any `--exclude-newer`. The two have to agree
    /// for the version mise picked, or `mise lock` would choose a release its own
    /// graph lock then rejects. Only that package is exempt: a dated release, or
    /// a dependency, keeps the cutoff, and an undated dependency stays held back.
    ///
    /// The version list says nothing about any other index, so the tool keeps the
    /// cutoff when it comes from one: another `registry_url` than the list was read
    /// from, or a named index that `sources` pins it to.
    pub(super) async fn uv_exempt_undated_release(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Vec<OsString> {
        if tv.before_date.is_none() {
            return vec![];
        }
        let Ok(PipxRequest::Pypi(package)) = self.tool_name().parse() else {
            return vec![];
        };
        let (Ok(listed), Ok((own, _))) = (
            self.get_registry_url(config).await,
            self.get_request_registry(config, &tv.request).await,
        ) else {
            return vec![];
        };
        let same_index = Self::registry_url_or_global(own.as_deref())
            .and_then(|own| {
                let root = self.root_registry(tv, &own)?;
                lists_index(&listed, &root, root != own)
            })
            .unwrap_or(false);
        if !same_index {
            debug!(
                "not exempting {package} {} from the release-age cutoff: it does not come from the registry versions are listed from",
                tv.version
            );
            return vec![];
        }
        // A pinned prerelease is a valid selection whatever `prerelease` says, so
        // list with prereleases included to find it.
        let mut opts = tv.request.options().literal();
        opts.opts
            .insert("prerelease".into(), toml::Value::String("true".into()));
        let versions = match self
            .list_remote_versions_with_info_with_selection_options(config, &opts, false)
            .await
        {
            Ok(versions) => versions,
            Err(err) => {
                debug!(
                    "cannot check whether {package} {} is dated: {err:#}",
                    tv.version
                );
                return vec![];
            }
        };
        let undated = versions
            .iter()
            .find(|v| v.version == tv.version)
            .is_some_and(|v| v.created_at_timestamp().is_none());
        if !undated {
            return vec![];
        }
        debug!(
            "{package} {} has no upload time; exempting it from the release-age cutoff",
            tv.version
        );
        vec![
            "--exclude-newer-package".into(),
            format!("{package}=false").into(),
        ]
    }

    /// The registry template the tool itself comes from: that of the named index
    /// `sources` pins it to, else `registry`.
    fn root_registry(&self, tv: &ToolVersion, registry: &str) -> Result<String> {
        let tool_options = tv.request.options().literal();
        let options = PipxOptions::new(&tool_options);
        let Some(url) = options.source_index_url(&self.tool_name())? else {
            return Ok(registry.to_string());
        };
        Ok(format!("{}/{{}}/", url.trim_end_matches('/')))
    }

    /// The installed interpreter a tool's `python` option selects when none was bound
    /// to the version: the lockfile may pin a patch release that is not installed
    /// while another one matching the selector is, so look at the installed ones too.
    async fn installed_selected_python(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Option<PathBuf> {
        let dependency = super::selected_python_dependency(&tv.request)
            .ok()
            .flatten()?;
        let unlocked = crate::toolset::ResolveOptions {
            use_locked_version: false,
            ..Default::default()
        };
        for opts in [Default::default(), unlocked] {
            if let Ok(python) = ToolVersion::resolve(config, dependency.clone(), &opts).await
                && let Ok(backend) = python.backend()
                && let Ok(Some(path)) = backend.which(config, &python, "python").await
            {
                return Some(path);
            }
        }
        None
    }

    /// The interpreter uv resolves and replays a graph against. An installed
    /// interpreter is passed by path and never replaced. A selected Python that
    /// is not installed yet is passed as its version, which uv may download for
    /// the resolution alone: `mise lock` does not install tools, and a
    /// download-free uv would otherwise skip the graph on a fresh checkout.
    async fn lock_python(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<(LockPython, LockPython)> {
        let bound = match &tv.uv_python {
            Some((python, _)) if !python.as_os_str().is_empty() => Some(python.clone()),
            _ => None,
        };
        if let Some(selector) =
            PipxOptions::new(&tv.request.options().literal()).selected_python()?
        {
            let bound = match bound {
                Some(path) => Some(path),
                None => self.installed_selected_python(config, tv).await,
            };
            let python = match bound {
                Some(path) => LockPython::Installed(path.into()),
                None => LockPython::Version {
                    request: selector.request_version().into(),
                    download: !Settings::get().offline(),
                },
            };
            return Ok((python.clone(), python));
        }
        // Only mise's own Python is handed to `uv lock`, so a Python on PATH or a
        // `UV_PYTHON` the user set still decides when mise has none. The replay uses the
        // one install does.
        let configured = match bound {
            Some(path) => Some(path),
            None => match self.dependency_toolset(config).await {
                Ok(toolset) => toolset.which_bin_spawnable(config, "python").await,
                Err(_) => None,
            },
        };
        let replay = match &configured {
            Some(path) => Some(path.clone()),
            None => self.spawnable_dependency(config, None, "python").await,
        };
        let installed = |path: Option<PathBuf>| match path {
            Some(path) => LockPython::Installed(path.into()),
            None => LockPython::Unspecified { download: false },
        };
        // `replay` may be a Python found on PATH, which is the very thing to avoid here.
        if configured.is_none()
            && let Some(request) = self.configured_python_request(config).await
        {
            // The project asks for a Python that is not installed. Guessing from PATH
            // would lock a graph for an unrelated interpreter, so let uv fetch the
            // requested one for the resolution, as it does for a per-tool selector.
            let python = LockPython::Version {
                request: request.into(),
                download: !Settings::get().offline(),
            };
            return Ok((python.clone(), python));
        }
        if configured.is_none() && self.uv_selects_python(config, tv).await? {
            let python = LockPython::Unspecified {
                download: !Settings::get().offline(),
            };
            return Ok((python.clone(), python));
        }
        Ok((installed(configured), installed(replay)))
    }

    pub(crate) async fn resolve_uv_lock(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<GraphRef<UvLock>> {
        // In safe mode a project's tool gets no credential for a host its config named, and
        // generating a graph is that tool's work like installing it is: the same scope.
        crate::toolset::with_safe_mode_tool_scope(&self.ba, self.resolve_uv_lock_scoped(config, tv))
            .await
    }

    /// The `uv lock` of the project in `dir`, with `build_args` deciding what it
    /// may build to read metadata.
    async fn uv_resolution_command(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        uv: &Path,
        dir: &Path,
        python: &LockPython,
        build_args: &[String],
    ) -> Result<CmdLineRunner<'static>> {
        let mut cmd = self
            .uv_lock_command(config, tv, uv, dir)
            .await?
            .args(["lock", "--no-config"])
            .args(build_args)
            .args(Self::uv_exclude_newer_args(tv.before_date));
        let exemption = self.uv_exempt_undated_release(config, tv).await;
        if !exemption.is_empty() {
            let (own, priority) = self.get_request_registry(config, &tv.request).await?;
            let index = ToolIndex::new(&Self::registry_url_or_global(own.as_deref())?, priority)?;
            let env = config.env().await?;
            let uv_index = uv_index_of(tv, env.get("UV_INDEX"));
            cmd = index.exempt(cmd, exemption, uv_index.as_deref());
        }
        cmd = Self::with_uv_config_file(tv, dir, python.apply(cmd))?;
        let raw = tv.request.options().literal();
        if let Some(value) = PipxOptions::new(&raw).dependency_prereleases()? {
            cmd = cmd.args(["--prerelease", value]);
        }
        Ok(cmd)
    }

    async fn resolve_uv_lock_scoped(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<GraphRef<UvLock>> {
        self.validate_lock_options(tv)?;
        let uv = self.lock_uv_program(config).await?;
        let (own, priority) = self.get_request_registry(config, &tv.request).await?;
        let registry = Self::registry_url_or_global(own.as_deref())?;
        let requirements = self.lock_requirements(tv)?;
        let sources = PipxOptions::new(&tv.request.options().literal()).sources()?;
        let allow_builds = PipxOptions::new(&tv.request.options().literal()).allow_builds()?;
        // A tool pinned to its own index is looked up there: its name must never
        // reach the registry, which may not host it at all.
        let root_registry = self.root_registry(tv, &registry)?;
        let root_pinned = root_registry != registry;
        let root_package = if root_pinned {
            super::normalize_package_name(&self.tool_name())
        } else {
            self.tool_name()
        };
        let root = match self
            .release_python_requirement(
                &root_registry,
                &root_package,
                &tv.version,
                allow_builds.allows(&super::normalize_package_name(&root_package)),
            )
            .await
        {
            Ok(root) => root,
            // The index may need credentials that only uv reads (UV_INDEX_*), so the
            // range is best-effort there; the `python` option narrows it by hand.
            Err(err) if root_pinned => {
                debug!("no requires-python from the pinned index: {err:#}");
                String::new()
            }
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("failed to lock {}", self.ba.short));
            }
        };
        let mut constraints = vec![">=3.8".to_string()];
        if let Some(selector) =
            PipxOptions::new(&tv.request.options().literal()).selected_python()?
        {
            constraints.push(selector.requires_python());
        }
        constraints.extend(python_constraint(&root));
        // In `priority` mode a pinned injection the registry does not host comes from
        // the global index, so its release is looked up there too.
        let fallback = (priority
            && uv_index_url(&registry)? != uv_index_url(&global_registry_url())?)
        .then(global_registry_url);
        // Everything in `with` and `expose` shares the sidecar's interpreter, so a
        // pinned injection with a narrower floor narrows the whole project. uv
        // spreads an unpinned requirement across the range by itself, and a marker
        // can switch a requirement off for part of it, so neither one applies here.
        for requirement in requirements.iter().skip(1) {
            let Some((package, version)) = pinned_requirement(requirement) else {
                continue;
            };
            // A package pinned to its own index is not looked up on the registry:
            // that would send its name to an index that must never serve it.
            if sources.contains_key(&super::normalize_package_name(package)) {
                continue;
            }
            let allow_sdist = allow_builds.allows(&super::normalize_package_name(package));
            let mut release = self
                .release_python_requirement(&registry, package, version, allow_sdist)
                .await;
            // Only a registry that does not host the project falls through; one that
            // hosts it with unreadable metadata is the index uv will take it from.
            if let Err(err) = &release
                && err.downcast_ref::<InconsistentPythonMetadata>().is_none()
                && let Some(fallback) = &fallback
            {
                release = self
                    .release_python_requirement(fallback, package, version, allow_sdist)
                    .await;
            }
            match release {
                Ok(value) => constraints.extend(python_constraint(&value)),
                // uv reports an unusable requirement far better than a partial
                // lookup can, so an unreadable release just leaves the range alone.
                Err(err) => debug!("no Python metadata for {requirement}: {err:#}"),
            }
        }
        constraints.dedup();
        let requires_python = constraints.join(",");
        let mut project = toml::Table::new();
        project.insert(
            "project".into(),
            toml::toml! {
                name = PROJECT_NAME
                version = "0.0.0"
                requires-python = requires_python
                dependencies = requirements
            }
            .into(),
        );
        if let Some(tool) = PipxOptions::new(&tv.request.options().literal()).uv_project_tool()? {
            project.insert("tool".into(), tool.into());
        }
        let temp = tempfile::tempdir()?;
        crate::file::write(
            temp.path().join("pyproject.toml"),
            toml::to_string(&project)?,
        )?;
        // Resolve and replay against the interpreter the install will bind, not
        // whichever Python uv happens to find on PATH.
        let (lock_python, replay_python) = self.lock_python(config, tv).await?;
        // Reading the metadata of a source distribution can run its build, so try
        // without any first: a package that has wheels for some platform locks
        // that way, and its source distribution is recorded with them. Safe mode
        // never runs a build here.
        let wheels_only = AllowBuilds::None.lock_args();
        let mut resolved = false;
        if allow_builds != AllowBuilds::None && !Settings::safe_mode() {
            let attempt = self
                .uv_resolution_command(config, tv, &uv, temp.path(), &lock_python, &wheels_only)
                .await?
                .with_on_stderr(|line| debug!("{line}"))
                .execute();
            match attempt {
                Ok(()) => resolved = true,
                // Only a graph that does not resolve is a reason to allow builds:
                // a network or interpreter error says nothing about wheels.
                Err(err) if Error::get_exit_status(&err) != Some(UV_NO_SOLUTION) => {
                    return Err(err);
                }
                Err(err) => debug!(
                    "{} does not lock from wheels alone, allowing builds: {err:#}",
                    self.ba.short
                ),
            }
        }
        if !resolved {
            let build_args = if Settings::safe_mode() {
                wheels_only
            } else {
                allow_builds.lock_args()
            };
            let cmd = self
                .uv_resolution_command(config, tv, &uv, temp.path(), &lock_python, &build_args)
                .await?;
            self.execute_uv_resolution(cmd)?;
        }
        let graph_text = crate::file::read_to_string(temp.path().join("uv.lock"))?;
        let graph: toml::Table = graph_text.parse()?;
        // `uv lock` resolves for every platform and interpreter, but the install
        // replays the graph on this one and builds only what `allow_builds` names,
        // so a graph that cannot be installed here must fail now instead of at the
        // next `mise install`. The dry run itself builds nothing.
        let replay = self
            .uv_lock_command(config, tv, &uv, temp.path())
            .await?
            .args([
                "sync",
                "--frozen",
                "--no-config",
                "--no-install-project",
                "--dry-run",
            ])
            .args(allow_builds.sync_args(graph_package_names(&graph)))
            .env("UV_PROJECT_ENVIRONMENT", temp.path().join(".venv"))
            .env_remove("UV_EXCLUDE_NEWER");
        replay_python
            .apply(replay)
            .execute()
            .wrap_err("the dependency graph cannot be installed without building distributions that `allow_builds` does not name")?;
        if let Some(requires_python) = graph.get("requires-python") {
            project
                .get_mut("project")
                .unwrap()
                .as_table_mut()
                .unwrap()
                .insert("requires-python".into(), requires_python.clone());
        }
        let lock = UvLock {
            project,
            graph,
            graph_text,
        };
        self.validate_uv_lock(tv, &lock)?;
        Ok(lock.into())
    }

    pub(crate) fn validate_uv_lock(&self, tv: &ToolVersion, lock: &UvLock) -> Result<()> {
        self.validate_lock_options(tv)?;
        let project = lock
            .project
            .get("project")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| err!("missing uv project"))?;
        let expected = self
            .lock_requirements(tv)?
            .into_iter()
            .map(toml::Value::String)
            .collect::<Vec<_>>();
        if project.get("dependencies").and_then(toml::Value::as_array) != Some(&expected)
            || project.get("name").and_then(toml::Value::as_str) != Some(PROJECT_NAME)
            || project.get("requires-python") != lock.graph.get("requires-python")
            || lock.project.get("tool")
                != PipxOptions::new(&tv.request.options().literal())
                    .uv_project_tool()?
                    .map(toml::Value::Table)
                    .as_ref()
        {
            bail!(
                "Python lock does not match the requested tool; run `mise lock --bump {}`",
                self.ba.short
            );
        }
        let packages = lock
            .graph
            .get("package")
            .and_then(toml::Value::as_array)
            .ok_or_else(|| err!("missing uv packages"))?;
        let allow_builds = PipxOptions::new(&tv.request.options().literal()).allow_builds()?;
        let mut root = false;
        let mut virtual_root = false;
        for package in packages {
            let package = package
                .as_table()
                .ok_or_else(|| err!("invalid uv package"))?;
            let name = package
                .get("name")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| err!("missing uv package name"))?;
            let source = package
                .get("source")
                .and_then(toml::Value::as_table)
                .ok_or_else(|| err!("missing uv package source"))?;
            if name == PROJECT_NAME
                && source.get("virtual").and_then(toml::Value::as_str) == Some(".")
            {
                let requirements = package
                    .get("metadata")
                    .and_then(|m| m.get("requires-dist"))
                    .and_then(toml::Value::as_array)
                    .ok_or_else(|| err!("missing uv root requirements"))?;
                let raw = tv.request.options().literal();
                let extras = PipxOptions::new(&raw)
                    .extras()
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Self::normalize_package_name)
                    .collect::<std::collections::BTreeSet<_>>();
                let root_name = Self::normalize_package_name(&self.tool_name());
                let root_specifier = format!("=={}", tv.version);
                let root_requirement = requirements.iter().find(|requirement| {
                    requirement.get("name").and_then(toml::Value::as_str)
                        == Some(root_name.as_str())
                        && requirement.get("specifier").and_then(toml::Value::as_str)
                            == Some(root_specifier.as_str())
                });
                let locked_extras = root_requirement
                    .and_then(|requirement| requirement.get("extras"))
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(toml::Value::as_str)
                    .map(|extra| Self::normalize_package_name(extra.trim()))
                    .collect::<std::collections::BTreeSet<_>>();
                if requirements.len() != expected.len()
                    || root_requirement.is_none()
                    || extras != locked_extras
                {
                    bail!(
                        "uv graph root requirements do not match the requested package and extras"
                    );
                }
                virtual_root = true;
                continue;
            }
            if source.len() != 1 || !source.contains_key("registry") {
                bail!("Python locks support registry wheels only");
            }
            if name == Self::normalize_package_name(&self.tool_name())
                && package.get("version").and_then(toml::Value::as_str) == Some(&tv.version)
            {
                root = true;
            }
            let wheels = package
                .get("wheels")
                .and_then(toml::Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            // uv verifies what it builds against the hash too. Without the option
            // the source distribution is never used, so nothing is asked of it.
            let sdist = package
                .get("sdist")
                .filter(|_| allow_builds.allows(&Self::normalize_package_name(name)));
            if wheels.is_empty() && sdist.is_none() {
                bail!(
                    "{name} has no published wheels; Python graph locks require wheels, or `allow_builds` to name a package that has a source distribution"
                );
            }
            if !wheels.iter().all(has_sha256) {
                bail!("{name} has a wheel without a SHA256 hash");
            }
            if !sdist.is_none_or(has_sha256) {
                bail!("{name} has a source distribution without a SHA256 hash");
            }
        }
        if !root || !virtual_root {
            bail!("Python lock is missing the requested root package");
        }
        validate_portable_urls(&toml::Value::Table(lock.graph.clone()))?;
        // No arbitrary project settings or build systems are accepted from a lockfile.
        // The only other table is the `tool` one the tool's options generate, which
        // was already compared with them above.
        if lock.project.len() != 1 + usize::from(lock.project.contains_key("tool"))
            || project.len() != 4
        {
            bail!("unsupported Python lock project settings");
        }
        Ok(())
    }

    pub(super) async fn install_uv_lock(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
    ) -> Result<()> {
        let lock = tv
            .uv_lock
            .as_ref()
            .ok_or_else(|| err!("missing uv lock"))?
            .load()?;
        self.validate_uv_lock(tv, lock)?;
        let uv = self.lock_uv_program(&ctx.config).await?;
        let (python, _) = tv.uv_python.as_ref().ok_or_else(|| {
            err!(
                "Python graph installs require an installed interpreter; add python to your config (`mise use python`) and run `mise install`"
            )
        })?;
        let project = tv.install_path().join(".mise-uv");
        crate::file::create_dir_all(&project)?;
        crate::file::write(
            project.join("python.json"),
            serde_json::to_string(&tv.uv_python.as_ref().unwrap())?,
        )?;
        crate::file::write(
            project.join("pyproject.toml"),
            toml::to_string(&lock.project)?,
        )?;
        crate::file::write(project.join("uv.lock"), lock.graph_text()?)?;
        ctx.pr
            .set_message("installing frozen Python dependencies".to_owned());
        let raw = tv.request.options().literal();
        let build_args = PipxOptions::new(&raw)
            .allow_builds()?
            .sync_args(graph_package_names(&lock.graph));
        let mut cmd = self
            .uv_lock_command(&ctx.config, tv, &uv, &project)
            .await?
            .args([
                "sync",
                "--frozen",
                "--no-config",
                "--no-python-downloads",
                "--no-install-project",
                "--python",
            ])
            .arg(python)
            .args(&build_args)
            .env("UV_PROJECT_ENVIRONMENT", project.join(".venv"))
            .env_remove("UV_EXCLUDE_NEWER");
        // The graph does not hold what a build itself needs, such as setuptools, so
        // uv resolves that now and the release-age cutoff has to apply to it. The
        // context has none for an exact version, which exempts only the tool.
        let before_date = tv.before_date.or(ctx.before_date);
        if build_args != AllowBuilds::None.sync_args(std::iter::empty()) && before_date.is_some() {
            cmd = cmd.args(Self::uv_exclude_newer_args(before_date));
            cmd = Self::with_uv_config_file(tv, &project, cmd)?;
        }
        self.execute_uv_resolution(cmd.with_pr(ctx.pr.as_ref()))?;
        let scripts = project
            .join(".venv")
            .join(if cfg!(windows) { "Scripts" } else { "bin" });
        let python = scripts.join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });
        let packages = self.locked_entry_point_packages(tv, lock)?;
        let packages = serde_json::to_string(&packages)?;
        let names = CmdLineRunner::new(python)
            .args(["-I", "-c", DISCOVER_SCRIPTS, &packages])
            .arg(&scripts)
            .read()
            .await?;
        let names: Vec<String> = serde_json::from_str(names.trim())?;
        if names.is_empty() {
            bail!("{} exposes no executable scripts", self.ba.short);
        }
        let bin = tv.install_path().join("bin");
        crate::file::create_dir_all(&bin)?;
        for name in names {
            if !crate::file::is_plain_file_name(&name) {
                bail!("invalid Python entry point name");
            }
            crate::file::make_symlink_or_copy(&scripts.join(&name), &bin.join(&name))?;
        }
        Ok(())
    }

    fn locked_entry_point_packages(&self, tv: &ToolVersion, lock: &UvLock) -> Result<Vec<String>> {
        let root_requirement = lock
            .project
            .get("project")
            .and_then(toml::Value::as_table)
            .and_then(|project| project.get("dependencies"))
            .and_then(toml::Value::as_array)
            .and_then(|dependencies| dependencies.first())
            .and_then(toml::Value::as_str)
            .ok_or_else(|| err!("missing locked Python root requirement"))?;
        let root = PipxOptions::requirement_package_name(root_requirement)
            .ok_or_else(|| err!("invalid locked Python root requirement"))?;
        let raw = tv.request.options().literal();
        let mut packages = vec![root.to_string()];
        packages.extend(PipxOptions::new(&raw).exposed_package_names()?);
        Ok(packages)
    }
}

/// The packages of a uv graph other than mise's own project.
fn graph_package_names(graph: &toml::Table) -> impl Iterator<Item = &str> {
    graph
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|package| package.get("name")?.as_str())
        .filter(|name| *name != PROJECT_NAME)
}

/// Whether an artifact of a uv graph carries a well-formed SHA256 hash.
fn has_sha256(artifact: &toml::Value) -> bool {
    artifact
        .get("hash")
        .and_then(toml::Value::as_str)
        .and_then(|hash| hash.strip_prefix("sha256:"))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// What `uv_lock_command` leaves `key` set to: the tool's `install_env`, else the
/// configuration, else the variable mise itself runs with. `false` in either of the first
/// two unsets it. Names compare as the platform compares them, and the last of several
/// spellings of one name wins, as it does for the command.
fn child_env_value(
    key: &str,
    install_env: &IndexMap<String, EnvValue>,
    config_env: &IndexMap<String, String>,
    removed: &BTreeSet<String>,
    inherited: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    if let Some((_, value)) = install_env
        .iter()
        .rev()
        .find(|(name, _)| env_key_eq(name, key))
    {
        return value.clone().into_string();
    }
    if let Some((_, value)) = config_env
        .iter()
        .rev()
        .find(|(name, _)| env_key_eq(name, key))
    {
        return Some(value.clone());
    }
    if removed.iter().any(|name| env_key_eq(name, key)) {
        return None;
    }
    inherited(key)
}

/// A `UV_PYTHON` that is a relative path, as opposed to an absolute one or a request such
/// as `3.12`, `>=3.11` or `python3`, which have no separator and do not start with a dot.
fn relative_python_path(request: &str) -> Option<&Path> {
    let path = Path::new(request);
    let is_path = request.starts_with('.') || request.contains(std::path::is_separator);
    (is_path && !path.has_root() && !path.is_absolute()).then_some(path)
}

/// The package and exact version of a requirement that pins one release across the
/// whole interpreter range, or `None` when the requirement cannot narrow it.
fn pinned_requirement(requirement: &str) -> Option<(&str, &str)> {
    let requirement = requirement.trim();
    // A direct URL reference has no index entry to read metadata from.
    if requirement.contains('@') {
        return None;
    }
    let (specifier, marker) = requirement.split_once(';').unwrap_or((requirement, ""));
    // A marker that tests the interpreter drops the requirement below its own
    // floor, so the release cannot constrain the project. Every other marker
    // leaves the requirement in place across the whole range.
    if [
        "python_version",
        "python_full_version",
        "implementation_version",
    ]
    .iter()
    .any(|variable| marker.contains(variable))
    {
        return None;
    }
    let specifier = specifier.trim();
    let package = PipxOptions::requirement_package_name(specifier)?;
    let mut rest = specifier[package.len()..].trim_start();
    if let Some(extras) = rest.strip_prefix('[') {
        rest = extras.split_once(']')?.1.trim_start();
    }
    // One `==` clause pins the release whatever the surrounding clauses allow.
    rest.split(',')
        .filter_map(|clause| clause.trim().strip_prefix("=="))
        .map(str::trim)
        // `===` is arbitrary equality and a wildcard spans releases.
        .find(|version| {
            !version.is_empty()
                && !version.starts_with('=')
                && !version.contains('*')
                && !version.contains(char::is_whitespace)
        })
        .map(|version| (package, version))
}

fn python_constraint(requires_python: &str) -> Option<String> {
    let requires_python = requires_python.trim();
    (!requires_python.is_empty()).then(|| requires_python.to_string())
}

fn simple_index_python_requirement(
    package: &str,
    version: &str,
    html: &str,
    allow_sdist: bool,
) -> Result<String> {
    let links = regex!(r#"(?is)<a\s+(?:[^"'<>]|"[^"]*"|'[^']*')*>"#);
    let href = regex!(r#"(?i)href\s*=\s*["']([^"']+)["']"#);
    let python = regex!(r#"(?i)data-requires-python\s*=\s*["']([^"']*)["']"#);
    let mut wheels = std::collections::BTreeSet::new();
    let mut sdists = std::collections::BTreeSet::new();
    for link in links.find_iter(html) {
        let Some(url) = href.captures(link.as_str()).and_then(|c| c.get(1)) else {
            continue;
        };
        let Some(filename) = PIPXBackend::distribution_filename_from_url(url.as_str()) else {
            continue;
        };
        // uv also builds legacy `.zip` source distributions. Version listing leaves
        // them out, since `demo-1.0.win32.zip` would read as a version there; here
        // only the exact version matches.
        let filename = match filename.strip_suffix(".zip") {
            Some(stem) => format!("{stem}.tar.gz"),
            None => filename,
        };
        if PIPXBackend::version_from_distribution_filename(package, &filename).as_deref()
            == Some(version)
        {
            let constraints = if filename.ends_with(".whl") {
                &mut wheels
            } else {
                &mut sdists
            };
            let value = python
                .captures(link.as_str())
                .and_then(|c| c.get(1))
                .map(|v| v.as_str())
                .unwrap_or("");
            constraints.insert(
                value
                    .replace("&gt;", ">")
                    .replace("&lt;", "<")
                    .replace("&amp;", "&"),
            );
        }
    }
    let constraints = if wheels.is_empty() && allow_sdist {
        sdists
    } else {
        wheels
    };
    if constraints.len() != 1 {
        return Err(InconsistentPythonMetadata(package.to_string()).into());
    }
    Ok(constraints.into_iter().next().unwrap())
}

/// An index hosts the project, but its wheels of the release do not agree on (or do not
/// include) a Python requirement. Distinct from a project the index does not host.
#[derive(Debug)]
struct InconsistentPythonMetadata(String);

impl std::fmt::Display for InconsistentPythonMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "package {} requires consistent Python metadata on published wheels to generate a portable lock",
            self.0
        )
    }
}

impl std::error::Error for InconsistentPythonMetadata {}

/// The indexes uv searches for a tool: the one its registry URL names, and with
/// `registry_index = "priority"` the global one after it. Locking and version-only
/// installs both point uv at them through here, so the two cannot disagree.
pub(super) struct ToolIndex {
    pub(super) url: String,
    /// The index searched second under `priority`, which can be `url` itself. `None`
    /// when `url` replaces the default index.
    pub(super) fallback: Option<String>,
}

impl ToolIndex {
    pub(super) fn new(registry: &str, priority: bool) -> Result<Self> {
        let url = uv_index_url(registry)?;
        let default_index = uv_index_url(&global_registry_url())?;
        let fallback = priority.then_some(default_index);
        Ok(Self { url, fallback })
    }

    /// Whether a second, different index is searched.
    pub(super) fn has_other_fallback(&self) -> bool {
        self.fallback
            .as_ref()
            .is_some_and(|fallback| *fallback != self.url)
    }

    /// Whether `url` is the default index, which uv searches after any other.
    pub(super) fn replaces_default(&self) -> bool {
        self.fallback.is_none()
    }

    /// Adds the release-age exemption to a uv command. uv exempts a package
    /// whichever index supplies it, so the registry is searched for it first: a
    /// registry that only replaces the default index would come after `uv_index`
    /// and the indexes of `uv.toml`. `priority` already puts it first.
    pub(super) fn exempt<'a>(
        &self,
        cmd: CmdLineRunner<'a>,
        exemption: Vec<OsString>,
        uv_index: Option<&str>,
    ) -> CmdLineRunner<'a> {
        let cmd = cmd.args(exemption);
        if !self.replaces_default() {
            return cmd;
        }
        cmd.env(
            "UV_INDEX",
            index_ahead_of(&index_with_login(&self.url), uv_index),
        )
        .env("UV_INDEX_STRATEGY", "first-index")
    }

    pub(super) fn configure_uv<'a>(&self, cmd: CmdLineRunner<'a>) -> CmdLineRunner<'a> {
        match &self.fallback {
            // The registry is searched first and the global index (PyPI unless
            // `pypi.registry_url` says otherwise) only for projects the registry does
            // not host. `first-index` takes each project from the first index that has
            // it, so a project on the registry never comes from anywhere else, and it
            // is pinned because `install_env` could otherwise pick `unsafe-best-match`.
            // Extra indexes would be searched before the default index, so they and the
            // deprecated spelling of the default index are dropped to keep that order.
            Some(fallback) => cmd
                .env("UV_INDEX", index_with_login(&self.url))
                .env("UV_DEFAULT_INDEX", index_with_login(fallback))
                .env("UV_INDEX_STRATEGY", "first-index")
                .env_remove("UV_EXTRA_INDEX_URL")
                .env_remove("UV_INDEX_URL"),
            // The registry replaces the default index, so every dependency has to
            // come from it.
            None => cmd.env("UV_DEFAULT_INDEX", index_with_login(&self.url)),
        }
    }
}

/// A `UV_INDEX` value that searches `index` before the indexes of `others`.
fn index_ahead_of(index: &str, others: Option<&str>) -> String {
    match others.map(str::trim).filter(|others| !others.is_empty()) {
        Some(others) => format!("{index} {others}"),
        None => index.to_string(),
    }
}

/// The `pypi.registry_url` setting, PyPI unless set: the index every tool without its own
/// `registry_url` uses.
pub(super) fn global_registry_url() -> String {
    Settings::get()
        .pypi
        .registry_url
        .clone()
        .unwrap_or_else(|| DEFAULT_REGISTRY_URL.to_string())
}

pub(super) fn uv_index_url(registry: &str) -> Result<String> {
    let (base, template) = match registry.split_once("{}") {
        Some((base, _)) => (base, true),
        None => (registry, false),
    };
    let mut url = url::Url::parse(base)?;
    if url
        .host_str()
        .is_some_and(|host| host == "pypi.org" || host.ends_with(".pypi.org"))
    {
        url.set_path("/simple/");
    } else if template && !is_json_api(registry) {
        // A simple-index template such as `<index>/{}/` names the index itself,
        // whatever its path is called (devpi's `+simple`, for one).
        let path = format!("{}/", url.path().trim_end_matches('/'));
        url.set_path(&path);
    } else {
        let path = url.path().trim_end_matches('/');
        // A JSON API at `<root>/pypi/{}/json` serves its simple index at `<root>/simple/`.
        let path = if is_json_api(registry) {
            path.strip_suffix("/pypi").unwrap_or(path)
        } else {
            path
        };
        let path = path.trim_end_matches("/simple");
        url.set_path(&format!("{path}/simple/"));
    }
    Ok(url.into())
}

/// Whether the version list read through the registry URL `listed` is that of the index
/// at `root`, comparing the indexes since one can be written as more than one URL.
///
/// A login in a URL names the account that reads the index, and accounts need not be
/// served the same releases. An index that `sources` names (`pinned`) cannot carry one,
/// so there the login of the listing URL says nothing.
fn lists_index(listed: &str, root: &str, pinned: bool) -> Result<bool> {
    let mut listed = url::Url::parse(&uv_index_url(listed)?)?;
    if pinned {
        // Neither call fails for a URL with a host, which `uv_index_url` returned.
        let _ = listed.set_username("");
        let _ = listed.set_password(None);
    }
    Ok(listed.as_str() == uv_index_url(root)?)
}

/// Whether a registry URL names the JSON API: its path ends in `/json`, whatever trailing
/// slash, query or fragment follows.
fn is_json_api(registry: &str) -> bool {
    let path = registry.split(['?', '#']).next().unwrap_or(registry);
    path.trim_end_matches('/').ends_with("/json")
}

/// Whether two paths name one directory: the same path, or the same place once links
/// (a version link, a symlinked home) are followed.
fn same_directory(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

fn validate_portable_urls(value: &toml::Value) -> Result<()> {
    match value {
        toml::Value::String(s) if s.contains("://") => {
            let url = url::Url::parse(s)?;
            if !matches!(url.scheme(), "https" | "http")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
            {
                bail!(
                    "Python locks require credential-free HTTP artifact URLs; configure authentication outside the lockfile"
                );
            }
        }
        toml::Value::Table(t) => {
            for value in t.values() {
                validate_portable_urls(value)?;
            }
        }
        toml::Value::Array(a) => {
            for value in a {
                validate_portable_urls(value)?;
            }
        }
        _ => (),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolset::ToolSource;

    #[test]
    fn relative_python_paths_are_told_from_other_requests() {
        for path in [
            "./runtime/bin/python",
            "../python",
            "venv/bin/python",
            ".venv",
        ] {
            assert_eq!(relative_python_path(path), Some(Path::new(path)));
        }
        for request in [
            "3.12",
            ">=3.11,<3.14",
            "python3",
            "cpython@3.12",
            "/usr/bin/python3",
            "",
        ] {
            assert_eq!(relative_python_path(request), None, "{request}");
        }
    }

    #[test]
    fn child_env_value_follows_what_uv_is_started_with() {
        const KEY: &str = "UV_PYTHON_PREFERENCE";
        let string = |value: &str| EnvValue::from(value.to_string());
        let install = |name: &str, value| IndexMap::from([(name.to_string(), value)]);
        let config = |name: &str| IndexMap::from([(name.to_string(), "config".to_string())]);
        let removed = |name: &str| BTreeSet::from([name.to_string()]);
        let shell = |_: &str| Some("shell".to_string());
        let none = IndexMap::new();
        let unset = IndexMap::new();
        let kept = BTreeSet::new();
        let value = |install: &_, config: &_, removed: &_| {
            child_env_value(KEY, install, config, removed, shell)
        };

        assert_eq!(value(&none, &unset, &kept).as_deref(), Some("shell"));
        assert_eq!(value(&none, &unset, &removed(KEY)), None);
        assert_eq!(value(&none, &config(KEY), &kept).as_deref(), Some("config"));
        let tool = install(KEY, string("tool"));
        assert_eq!(
            value(&tool, &config(KEY), &removed(KEY)).as_deref(),
            Some("tool")
        );

        // Windows treats another spelling as the same variable; elsewhere it is another one.
        let lower = KEY.to_lowercase();
        let expected = |windows| {
            if cfg!(windows) {
                windows
            } else {
                Some("shell")
            }
        };
        let tool = install(&lower, string("tool"));
        assert_eq!(
            value(&tool, &unset, &kept).as_deref(),
            expected(Some("tool"))
        );
        assert_eq!(
            value(&none, &config(&lower), &kept).as_deref(),
            expected(Some("config"))
        );
        assert_eq!(
            value(&none, &unset, &removed(&lower)).as_deref(),
            expected(None)
        );
        let both = IndexMap::from([
            (lower, EnvValue::Boolean(false)),
            (KEY.to_string(), string("tool")),
        ]);
        assert_eq!(value(&both, &unset, &kept).as_deref(), Some("tool"));
    }

    /// Runs `DISCOVER_SCRIPTS` as if on Windows against a fake distribution
    /// whose entry points are `entry_points` and whose `Scripts` directory holds
    /// `launchers`. Returns `None` when no system Python is available.
    fn windows_discovery(entry_points: &[&str], launchers: &[&str]) -> Option<Vec<String>> {
        let python = which::which(if cfg!(windows) {
            "python.exe"
        } else {
            "python3"
        })
        .ok()?;
        let temp = tempfile::tempdir().unwrap();
        let site = temp.path().join("site");
        let scripts = temp.path().join("Scripts");
        let dist_info = site.join("demo-1.0.dist-info");
        crate::file::create_dir_all(&dist_info).unwrap();
        crate::file::create_dir_all(&scripts).unwrap();
        crate::file::write(
            dist_info.join("METADATA"),
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0\n",
        )
        .unwrap();
        let entries: String = entry_points
            .iter()
            .map(|name| format!("{name} = demo:main\n"))
            .collect();
        crate::file::write(
            dist_info.join("entry_points.txt"),
            format!("[console_scripts]\n{entries}"),
        )
        .unwrap();
        for launcher in launchers {
            crate::file::write(scripts.join(launcher), "").unwrap();
        }
        let wrapper = format!(
            "import sys\nsys.path.insert(0, sys.argv[3])\nsys.argv = sys.argv[:3]\nexec({DISCOVER_SCRIPTS:?}, {{'IS_WINDOWS': True}})\n"
        );
        let output = std::process::Command::new(python)
            .args(["-c", &wrapper, "[\"demo\"]"])
            .arg(&scripts)
            .arg(&site)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        Some(serde_json::from_slice(&output.stdout).unwrap())
    }

    #[test]
    fn windows_discovery_finds_the_launcher_that_exists() {
        for (launchers, expected) in [
            (&["demo-diff.exe"][..], "demo-diff.exe"),
            (&["demo-diff.py.exe"][..], "demo-diff.py.exe"),
        ] {
            let Some(names) = windows_discovery(&["demo-diff.py"], launchers) else {
                return;
            };
            assert_eq!(names, [expected]);
        }
        let Some(names) = windows_discovery(&["demo"], &["demo.exe"]) else {
            return;
        };
        assert_eq!(names, ["demo.exe"]);
    }

    #[test]
    fn system_environment_discovery_needs_no_interpreter_and_matches_graph() {
        let temp = tempfile::tempdir().unwrap();
        let mut ba = BackendArg::from("pypi:demo");
        ba.set_installs_path(temp.path().to_path_buf());
        let request = ToolRequest::new(Arc::new(ba), "1.0.0", ToolSource::Argument).unwrap();
        let mut installed = ToolVersion::new(request, "1.0.0".into());
        installed.uv_lock = Some(fixture().2.into());
        installed.uv_python = Some((
            PathBuf::from("/missing/python"),
            "cpython-3.12-platform".into(),
        ));
        let project = installed.install_path().join(".mise-uv");
        crate::file::create_dir_all(&project).unwrap();
        crate::file::write(
            project.join("python.json"),
            serde_json::to_string(installed.uv_python.as_ref().unwrap()).unwrap(),
        )
        .unwrap();
        let mut resolved = installed.clone();
        resolved.uv_python = None;
        PIPXBackend::restore_system_uv_python(&mut resolved);
        assert_eq!(resolved.uv_python, installed.uv_python);
        assert_eq!(resolved.install_path(), installed.install_path());
        resolved.uv_python = None;
        let mut changed = resolved.uv_lock.as_ref().unwrap().load().unwrap().clone();
        changed.graph.insert("revision".into(), 99.into());
        resolved.uv_lock = Some(changed.into());
        PIPXBackend::restore_system_uv_python(&mut resolved);
        assert!(resolved.uv_python.is_none());
    }

    fn fixture() -> (PIPXBackend, ToolVersion, UvLock) {
        let request = ToolRequest::new(
            Arc::new(BackendArg::from("pypi:demo")),
            "1.0.0",
            ToolSource::Argument,
        )
        .unwrap();
        let tv = ToolVersion::new(request, "1.0.0".into());
        let backend = PIPXBackend::from_arg(tv.ba().clone());
        let project = toml::toml! {
            [project]
            name = "mise-pypi-tool-environment"
            version = "0.0.0"
            requires-python = ">=3.10"
            dependencies = ["demo==1.0.0"]
        };
        let graph: toml::Table = format!(
            r#"
version = 1
revision = 3
requires-python = ">=3.10"
[[package]]
name = "demo"
version = "1.0.0"
source = {{ registry = "https://pypi.org/simple/" }}
wheels = [{{ url = "https://example.org/demo.whl", hash = "sha256:{}" }}]
[[package]]
name = "mise-pypi-tool-environment"
version = "0.0.0"
source = {{ virtual = "." }}
dependencies = [{{ name = "demo" }}]
[package.metadata]
requires-dist = [{{ name = "demo", specifier = "==1.0.0" }}]
"#,
            "a".repeat(64)
        )
        .parse()
        .unwrap();
        (
            backend,
            tv,
            UvLock {
                project,
                graph,
                graph_text: String::new(),
            },
        )
    }

    #[test]
    fn extras_validation_trims_and_normalizes_names() {
        let (backend, mut tv, mut lock) = fixture();
        let mut options = tv.request.options();
        options.opts.insert("extras".into(), "postgres, S_3".into());
        tv.request.set_options(options);
        lock.project
            .get_mut("project")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .insert(
                "dependencies".into(),
                vec![toml::Value::String(backend.lock_requirement(&tv).unwrap())].into(),
            );
        let packages = lock
            .graph
            .get_mut("package")
            .unwrap()
            .as_array_mut()
            .unwrap();
        let requirement = packages[1]
            .get_mut("metadata")
            .unwrap()
            .get_mut("requires-dist")
            .unwrap()
            .as_array_mut()
            .unwrap();
        requirement[0].as_table_mut().unwrap().insert(
            "extras".into(),
            vec![
                toml::Value::String("postgres".into()),
                toml::Value::String("s-3".into()),
            ]
            .into(),
        );
        backend.validate_uv_lock(&tv, &lock).unwrap();
    }

    #[test]
    fn only_exact_pins_outside_interpreter_markers_narrow_the_range() {
        for (requirement, pinned) in [
            ("demo==1.0.0", Some(("demo", "1.0.0"))),
            ("demo == 1.0.0", Some(("demo", "1.0.0"))),
            ("demo[extra,other]==1.0.0", Some(("demo", "1.0.0"))),
            ("  demo==1.0+local  ", Some(("demo", "1.0+local"))),
            // A surrounding clause cannot widen what `==` already pinned.
            ("demo==1.0.0,!=1.0.1", Some(("demo", "1.0.0"))),
            ("demo>=1.0.0,==1.0.0", Some(("demo", "1.0.0"))),
            // A marker on anything but the interpreter keeps the requirement
            // active across the whole range.
            (
                "demo==1.0.0; sys_platform == 'linux'",
                Some(("demo", "1.0.0")),
            ),
            // uv resolves these across the range on its own.
            ("demo", None),
            ("demo>=1.0.0", None),
            ("demo==1.0.*", None),
            ("demo===1.0.0", None),
            // The interpreter marker drops this below its own floor, so the
            // release's requirement is not the project's.
            ("demo==1.0.0; python_version < '3.10'", None),
            ("demo==1.0.0; python_full_version >= '3.12.1'", None),
            // There is no index entry to read metadata from.
            (
                "demo @ https://example.org/demo-1.0.0-py3-none-any.whl",
                None,
            ),
        ] {
            assert_eq!(pinned_requirement(requirement), pinned, "{requirement}");
        }
    }

    #[test]
    fn simple_index_python_requirement_preserves_quoted_angle_brackets() {
        for requirement in [">=3.10", "&gt;=3.10"] {
            for quote in ['"', '\''] {
                let html = format!(
                    "<a href=\"demo-1.0%2Blocal-py3-none-any.whl\" data-requires-python={quote}{requirement}{quote}>wheel</a>"
                );
                assert_eq!(
                    simple_index_python_requirement("demo", "1.0+local", &html, false).unwrap(),
                    ">=3.10"
                );
            }
        }
    }

    #[test]
    fn unreadable_release_metadata_is_not_a_missing_project() {
        let html = "<a href=\"demo-1.0-py3-none-any.whl\" data-requires-python=\">=3.10\">a</a>\
                    <a href=\"demo-1.0-py2-none-any.whl\" data-requires-python=\">=3.11\">b</a>";
        let err = simple_index_python_requirement("demo", "1.0", html, true).unwrap_err();
        assert!(err.downcast_ref::<InconsistentPythonMetadata>().is_some());
    }

    #[test]
    fn an_exempted_release_is_searched_for_on_the_registry_first() {
        assert_eq!(index_ahead_of("https://a/", None), "https://a/");
        assert_eq!(index_ahead_of("https://a/", Some("  ")), "https://a/");
        assert_eq!(
            index_ahead_of("https://a/", Some("https://b/ https://c/")),
            "https://a/ https://b/ https://c/"
        );
    }

    #[test]
    fn uv_indexes_preserve_private_registry_paths() {
        for (registry, index) in [
            ("https://pypi.org/pypi/{}/json", "https://pypi.org/simple/"),
            (
                "https://test.pypi.org/pypi/{}/json",
                "https://test.pypi.org/simple/",
            ),
            (
                "https://notpypi.org/mirror/pypi/{}/json",
                "https://notpypi.org/mirror/simple/",
            ),
            (
                "https://packages.example.com/pypi/{}/json",
                "https://packages.example.com/simple/",
            ),
            (
                "https://packages.example.com/pypi/{}/json/",
                "https://packages.example.com/simple/",
            ),
            (
                "https://artifactory.example.com/artifactory/api/pypi/pypi-remote/pypi/{}/json",
                "https://artifactory.example.com/artifactory/api/pypi/pypi-remote/simple/",
            ),
            (
                "https://packages.example.com/api/{}/json",
                "https://packages.example.com/api/simple/",
            ),
            (
                "https://packages.example.com/pypi/simple/{}/",
                "https://packages.example.com/pypi/simple/",
            ),
            (
                "https://devpi.example.com/root/pypi/+simple/{}/",
                "https://devpi.example.com/root/pypi/+simple/",
            ),
            (
                "https://packages.example.com/index/{}",
                "https://packages.example.com/index/",
            ),
        ] {
            assert_eq!(uv_index_url(registry).unwrap(), index);
        }
        let filename = PIPXBackend::distribution_filename_from_url(
            "https://example.com/demo-1.0%2Blocal-py3-none-any.whl#sha256=abc",
        )
        .unwrap();
        assert_eq!(
            PIPXBackend::version_from_distribution_filename("demo", &filename).as_deref(),
            Some("1.0+local")
        );
    }

    #[test]
    fn a_listing_login_is_ignored_only_against_a_named_index() {
        let listed = "https://one@packages.example.com/simple/{}/";
        let bare = "https://packages.example.com/simple/{}/";
        let other = "https://two@packages.example.com/simple/{}/";
        assert!(lists_index(listed, listed, false).unwrap());
        assert!(!lists_index(listed, other, false).unwrap());
        assert!(!lists_index(listed, bare, false).unwrap());
        assert!(lists_index(listed, bare, true).unwrap());
        let elsewhere = "https://packages.example.com/private/{}/";
        assert!(!lists_index(listed, elsewhere, true).unwrap());
    }

    #[test]
    fn uv_lock_rejects_changed_root_and_unhashed_wheels() {
        let (backend, tv, lock) = fixture();
        backend.validate_uv_lock(&tv, &lock).unwrap();
        let mut wrong = lock.clone();
        wrong.project["project"]["dependencies"] =
            toml::Value::Array(vec!["another==1.0.0".into()]);
        assert!(backend.validate_uv_lock(&tv, &wrong).is_err());
        let mut unhashed = lock.clone();
        unhashed.graph["package"].as_array_mut().unwrap()[0]["wheels"]
            .as_array_mut()
            .unwrap()[0]
            .as_table_mut()
            .unwrap()
            .remove("hash");
        assert!(backend.validate_uv_lock(&tv, &unhashed).is_err());
        let mut source_only = lock;
        source_only.graph["package"].as_array_mut().unwrap()[0]
            .as_table_mut()
            .unwrap()
            .remove("wheels");
        assert!(backend.validate_uv_lock(&tv, &source_only).is_err());
    }

    #[test]
    fn uv_lock_takes_a_hashed_sdist_only_for_packages_allowed_to_build() {
        let (backend, mut tv, mut lock) = fixture();
        let package = lock.graph["package"].as_array_mut().unwrap()[0]
            .as_table_mut()
            .unwrap();
        package.remove("wheels");
        package.insert(
            "sdist".into(),
            toml::toml! {
                url = "https://example.org/demo.tar.gz"
                hash = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
            .into(),
        );
        assert!(backend.validate_uv_lock(&tv, &lock).is_err());
        let mut allow = |value: toml::Value| {
            let mut options = tv.request.options();
            options.opts.insert("allow_builds".into(), value);
            tv.request.set_options(options);
            tv.clone()
        };
        let other = allow("other".into());
        assert!(backend.validate_uv_lock(&other, &lock).is_err());
        for value in ["demo".into(), true.into()] {
            backend.validate_uv_lock(&allow(value), &lock).unwrap();
        }
        let mut unhashed = lock;
        unhashed.graph["package"].as_array_mut().unwrap()[0]["sdist"]
            .as_table_mut()
            .unwrap()
            .remove("hash");
        assert!(
            backend
                .validate_uv_lock(&allow("demo".into()), &unhashed)
                .is_err()
        );
    }

    #[test]
    fn an_sdist_supplies_the_python_requirement_only_without_wheels() {
        let sdist = r#"<a href="demo-1.0.tar.gz" data-requires-python=">=3.9">s</a>"#;
        let wheel = r#"<a href="demo-1.0-py3-none-any.whl" data-requires-python=">=3.10">w</a>"#;
        let requirement =
            |html: &str, allow| simple_index_python_requirement("demo", "1.0", html, allow);
        assert!(requirement(sdist, false).is_err());
        assert_eq!(requirement(sdist, true).unwrap(), ">=3.9");
        let zip = sdist.replace(".tar.gz", ".zip");
        assert_eq!(requirement(&zip, true).unwrap(), ">=3.9");
        let built_for_windows = sdist.replace(".tar.gz", ".win32.zip");
        assert!(requirement(&built_for_windows, true).is_err());
        assert_eq!(
            requirement(&format!("{sdist}{wheel}"), true).unwrap(),
            ">=3.10"
        );
    }

    #[test]
    fn locked_entry_points_use_the_distribution_name() {
        let (backend, tv, mut lock) = fixture();
        lock.project["project"]["dependencies"] =
            toml::Value::Array(vec!["azure-cli==1.0.0".into()]);
        assert_eq!(
            backend.locked_entry_point_packages(&tv, &lock).unwrap(),
            ["azure-cli"]
        );
    }

    #[test]
    fn uv_lock_identity_preserves_native_markers_and_ignores_key_order() {
        let (_, _, mut lock) = fixture();
        lock.graph.insert(
            "resolution-markers".into(),
            vec![
                "python_full_version < '3.12'",
                "python_full_version >= '3.12'",
            ]
            .into(),
        );
        let serialized = toml::to_string(&lock).unwrap();
        let reloaded: UvLock = toml::from_str(&serialized).unwrap();
        assert_eq!(lock, reloaded);
        assert_eq!(
            GraphRef::from(lock.clone()).identity(),
            GraphRef::from(reloaded).identity()
        );
        let mut changed = lock.clone();
        changed.graph.insert(
            "resolution-markers".into(),
            vec!["python_full_version < '3.13'"].into(),
        );
        assert_ne!(
            GraphRef::from(lock).identity(),
            GraphRef::from(changed).identity()
        );
    }

    #[test]
    fn plain_python_releases() {
        for version in ["3", "3.12", "3.12.4"] {
            assert!(is_plain_python_release(version), "{version}");
        }
        for version in [
            "",
            "system",
            "3.12.4.1",
            "3.13t",
            "3..2",
            "ref:main",
            "/usr/bin/python",
        ] {
            assert!(!is_plain_python_release(version), "{version}");
        }
    }

    #[test]
    fn uv_lock_rejects_credentials_and_local_sources() {
        for url in [
            "https://user:password@example.org/file.whl",
            "https://example.org/file.whl?token=secret",
            "file:///tmp/tool.whl",
        ] {
            assert!(validate_portable_urls(&url.into()).is_err());
        }
    }
}
