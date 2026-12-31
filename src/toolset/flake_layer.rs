//! A flake development shell as a layer of a command's environment.
//!
//! An explicitly selected one (`--flake`, `MISE_FLAKE`) is the top layer:
//! above the inherited environment, every tool, every `[env]` and a task's own
//! variables. Its variables win, and its `PATH` entries come first. Nothing
//! mise composes runs after it; only the shell's own hook, with `--hook`, does.
//!
//! The one a project's `[flake]` selects is the project's base: above the
//! tools of global and other outer config, and below the project's own tools
//! and every `[env]`.
use jdx_err::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::ToolSource;

type EnvMap = BTreeMap<String, String>;

/// Where a shell goes among the layers of the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlakePosition {
    /// Above everything mise composes.
    Top,
    /// Below the tools configured in or under one of these directories, which
    /// are the project's, and above those of every other config.
    Project(Vec<PathBuf>),
}

/// The captured environment of one flake development shell, already
/// filtered of sandbox-only variables. Only data: nothing here runs code.
#[derive(Debug)]
pub struct FlakeEnv {
    /// The flake's directory, for messages.
    pub root: PathBuf,
    /// The development shell's derivation path, which identifies it and
    /// everything it puts in the environment. The variables cannot: they
    /// name the host slot the inputs were placed in.
    pub shell: String,
    /// What stdenv setup exported, naming host-visible inputs.
    pub variables: EnvMap,
    /// Whether the command runs the shell's hook. Only then does the layer
    /// apply variables that carry code (see [needs_hook]). Otherwise it is
    /// data only.
    pub trusted: bool,
    pub position: FlakePosition,
}

/// The directories mise keeps its config, trust records and tools under.
/// `HOME` and `XDG_CONFIG_HOME` are in jdix's own list.
const MISE_DIRS: &[&str] = &[
    "XDG_CACHE_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// The variables `ci_info` detects a CI by, where mise trusts every project.
/// Of the ones that count only together, each is here: the user's own
/// environment may have the other.
const CI_MARKERS: &[&str] = &[
    "AC_APPCIRCLE",
    "AGOLA_REPOSITORY_URL",
    "APPCENTER_BUILD_ID",
    "APPVEYOR",
    "BAMBOO_PLANKEY",
    "BITBUCKET_COMMIT",
    "BITRISE_IO",
    "BUDDY_WORKSPACE_ID",
    "BUILDER_OUTPUT",
    "BUILDKITE",
    "BUILD_ID",
    "BUILD_NUMBER",
    "CF_BUILD_ID",
    "CI",
    "CIRCLECI",
    "CIRRUS_CI",
    "CI_NAME",
    "CI_XCODE_PROJECT",
    "CM_BUILD_ID",
    "CODEBUILD_BUILD_ARN",
    "CONTINUOUS_INTEGRATION",
    "DRONE",
    "DSARI",
    "EARTHLY_CI",
    "FLOWCI_JOB_BUILD_NUM",
    "GERRIT_PROJECT",
    "GITEA_ACTIONS",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "GO_PIPELINE_LABEL",
    "HARNESS_BUILD_ID",
    "HUDSON_URL",
    "JENKINS_URL",
    "JOB_URL",
    "JX_CHART_REPOSITORY",
    "LAYERCI",
    "MAGNUM",
    "NETLIFY",
    "NEVERCODE",
    "NODE",
    "NOW_BUILDER",
    "PROW_JOB_ID",
    "RENDER",
    "RUN_ID",
    "SAILCI",
    "SCREWDRIVER",
    "SEMAPHORE",
    "STRIDER",
    "TASK_ID",
    "TEAMCITY_VERSION",
    "TF_BUILD",
    "TRAVIS",
    "VELA_BUILD_NUMBER",
    "VERCEL",
    "XCS",
];

/// Variables that belong to Bash or zsh themselves: which shell it is, and the
/// numbers it keeps. The variables of a dev shell never set them, only a hook
/// the user runs can. Every stdenv shell sets some, so there is no warning.
const SHELL_OWNED: &[&str] = &[
    // Only mise sets it.
    mise_util::user_go::HANDED_ON,
    "BASH",
    "BASHPID",
    "BAUD",
    "COLUMNS",
    "DIRSTACKSIZE",
    "EGID",
    "ERRNO",
    "EUID",
    "FUNCNEST",
    "GID",
    "HISTCMD",
    "HISTSIZE",
    "KEYTIMEOUT",
    "LINENO",
    "LINES",
    "LISTMAX",
    "LOGCHECK",
    "MAILCHECK",
    "MENUSCROLL",
    "OPTIND",
    "PERIOD",
    "PPID",
    "RANDOM",
    "REPORTMEMORY",
    "REPORTTIME",
    "SAVEHIST",
    "SECONDS",
    "SHELL",
    "SHLVL",
    "SRANDOM",
    "TMOUT",
    "TRY_BLOCK_ERROR",
    "TRY_BLOCK_INTERRUPT",
    "UID",
    "ZLE_RPROMPT_INDENT",
];

/// Whether the layer applies this variable only when the command runs the
/// shell's hook: one that carries code, or one that a mise or jdix started in
/// the shell decides trust by. A plain number carries no code, even under a
/// name that shells evaluate as one, such as `LINES`. Such a mise would take
/// `MISE_PARANOID`, `XDG_STATE_HOME` or `CI` for the user's own environment, or
/// an AI agent for a person if the shell clears the variable that tells.
///
/// This is no boundary against the flake's programs: they come first on
/// `PATH`, and whoever runs one runs the flake's code.
fn needs_hook(name: &str, value: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["MISE_", "__MISE_", "__USAGE", "JDIX_"]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || MISE_DIRS.contains(&upper.as_str())
        || CI_MARKERS.contains(&upper.as_str())
        || mise_util::env::is_agent_signal(&upper)
        || jdix_core::carries_code(name, value)
}

/// The names of the variables that only a command with the shell's hook gets,
/// for a warning or an approval. Those in [SHELL_OWNED] never apply, so they
/// are left out.
#[cfg(nix_store)]
pub(crate) fn held_back(variables: &EnvMap) -> Vec<&str> {
    variables
        .iter()
        .filter(|(name, value)| !SHELL_OWNED.contains(&name.as_str()) && needs_hook(name, value))
        .map(|(name, _)| name.as_str())
        .collect()
}

impl FlakeEnv {
    /// Whether the user selected this shell for the command itself, rather
    /// than the project for everything in it.
    pub fn is_explicit(&self) -> bool {
        self.position == FlakePosition::Top
    }

    /// Whether the layer goes above a tool that `source` configures. A tool
    /// named on the command line or in a variable is above it, as the
    /// project's own are.
    pub fn is_above(&self, source: &ToolSource) -> bool {
        let FlakePosition::Project(roots) = &self.position else {
            return true;
        };
        let Some(path) = source.path() else {
            return false;
        };
        let dir = crate::file::canonicalize_or_self(path.parent().unwrap_or(path));
        crate::config::is_global_config(path) || !roots.iter().any(|root| dir.starts_with(root))
    }

    /// Tell a mise in the environment `env` that this explicit shell is in it
    /// already: it leaves the project's `[flake]` out, and does not take
    /// another shell from an inherited `MISE_FLAKE`.
    pub fn mark(&self, env: &mut EnvMap, env_remove: &mut BTreeSet<String>) {
        use crate::flake::{EXPLICIT_ENV, FLAKE_ENV};
        env.remove(FLAKE_ENV);
        env_remove.insert(FLAKE_ENV.into());
        env_remove.remove(EXPLICIT_ENV);
        let root = self
            .root
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(&self.root);
        env.insert(EXPLICIT_ENV.into(), root.to_string_lossy().into_owned());
    }

    /// The shell's own `PATH` entries, in order, without empty entries.
    pub fn path(&self) -> Vec<PathBuf> {
        self.variables
            .get("PATH")
            .map(|value| {
                std::env::split_paths(value)
                    .filter(|path| !path.as_os_str().is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether the shell has the command `bin`.
    pub fn provides(&self, bin: &str) -> bool {
        let cwd = crate::dirs::CWD.clone().unwrap_or_default();
        std::env::join_paths(self.path())
            .is_ok_and(|path| which::which_in(bin, Some(path), cwd).is_ok())
    }

    /// Set the layer's variables over `env`, everything mise composed for
    /// the command below it, and take them out of `env_remove`: the layer
    /// wins over an `[env]` removal too. `PATH` is left to the caller, which
    /// puts [Self::path] first.
    pub fn apply_variables(
        &self,
        env: &mut EnvMap,
        env_remove: &mut BTreeSet<String>,
    ) -> Result<()> {
        let mut below: BTreeMap<OsString, OsString> = crate::env::PRISTINE_ENV
            .iter()
            .filter(|(key, _)| !env_remove.contains(*key))
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        below.extend(
            env.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        let variables: EnvMap = self
            .variables
            .iter()
            .filter(|(name, value)| {
                !SHELL_OWNED.contains(&name.as_str()) && (self.trusted || !needs_hook(name, value))
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        // jdix's policy knows only names, so name the plain numbers that
        // [needs_hook] let through.
        let numbers: Vec<&str> = variables
            .keys()
            .map(String::as_str)
            .filter(|name| jdix_core::is_code_bearing(name))
            .collect();
        let layer = jdix_env::DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: None,
            hook_path_remove: None,
            hook_removed: &[],
            policy: (!self.trusted).then_some(jdix_core::EnvPolicy::DenylistExcept(&numbers)),
        };
        for (key, value) in jdix_env::dev_shell_layer(layer, &below)?.variables {
            if key == "PATH" {
                continue;
            }
            // Captured names and values are valid UTF-8, and so is `below`.
            let (Ok(key), Ok(value)) = (key.into_string(), value.into_string()) else {
                jdx_err::bail!("invalid development shell variable");
            };
            env_remove.remove(&key);
            env.insert(key, value);
        }
        Ok(())
    }

    /// [Self::apply_variables], and put the shell's `PATH` entries ahead of
    /// `env`'s `PATH`, or the inherited one: for an environment whose `PATH`
    /// is already composed, such as a task's.
    pub(crate) fn apply(&self, env: &mut EnvMap, env_remove: &mut BTreeSet<String>) -> Result<()> {
        self.apply_variables(env, env_remove)?;
        let ours = self.path();
        if ours.is_empty() {
            return Ok(());
        }
        let below = env
            .get("PATH")
            .filter(|_| !env_remove.contains("PATH"))
            .or_else(|| crate::env::PRISTINE_ENV.get("PATH"))
            .map(|value| std::env::split_paths(value).collect::<Vec<_>>())
            .unwrap_or_default();
        let path = std::env::join_paths(
            ours.iter()
                .chain(below.iter().filter(|path| !ours.contains(path))),
        )?;
        env_remove.remove("PATH");
        env.insert("PATH".into(), path.to_string_lossy().into_owned());
        Ok(())
    }

    /// `pristine` with this layer over it: what a mise started inside the
    /// command takes as the environment it inherited. That mise has no
    /// `--flake` and cannot compose the layer again, so the `__MISE_DIFF` it
    /// undoes is computed from here and leaves the layer's values in place,
    /// while the tools and `[env]` it does recompute are still undone.
    pub fn over(&self, pristine: &EnvMap) -> Result<EnvMap> {
        let mut env = pristine.clone();
        self.apply(&mut env, &mut BTreeSet::new())?;
        self.mark(&mut env, &mut BTreeSet::new());
        Ok(env)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

// The expected values use Unix list separators.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn layer() -> FlakeEnv {
        FlakeEnv {
            root: PathBuf::from("/p"),
            shell: "/nix/store/00000000000000000000000000000000-shell.drv".into(),
            variables: map(&[
                ("PATH", "/s/go/bin::/s/coreutils/bin"),
                ("GOROOT", "/s/go/share/go"),
                ("XDG_DATA_DIRS", "/s/share"),
            ]),
            trusted: false,
            position: FlakePosition::Top,
        }
    }

    #[test]
    fn a_project_shell_is_below_the_projects_tools_only() {
        let mut shell = layer();
        let project = ToolSource::MiseToml("/p/sub/mise.toml".into());
        let outer = ToolSource::MiseToml("/mise.toml".into());
        assert!(shell.is_above(&project) && shell.is_above(&ToolSource::Argument));
        shell.position = FlakePosition::Project(vec!["/p".into()]);
        assert!(shell.is_above(&outer));
        assert!(!shell.is_above(&project));
        assert!(!shell.is_above(&ToolSource::Argument));
        assert!(!shell.is_above(&ToolSource::Environment(
            "MISE_GO_VERSION".into(),
            "1".into()
        )));
    }

    #[test]
    fn a_nested_mise_leaves_the_project_shell_out() -> Result<()> {
        use crate::flake::{EXPLICIT_ENV, FLAKE_ENV};
        let env = layer().over(&map(&[(FLAKE_ENV, "/q#ci"), ("PATH", "/usr/bin")]))?;
        assert_eq!(env[EXPLICIT_ENV], "/p");
        assert!(!env.contains_key(FLAKE_ENV));
        Ok(())
    }

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_shell_wins_over_every_layer_below_it() -> Result<()> {
        // A project tool's GOROOT, an [env] removal of XDG_DATA_DIRS and a
        // task's PATH, all below the explicit shell.
        let mut env = map(&[
            ("GOROOT", "/m/go"),
            ("RUST_LOG", "debug"),
            ("PATH", "/m/go/bin:/s/coreutils/bin:/usr/bin"),
        ]);
        let mut env_remove: BTreeSet<String> = ["XDG_DATA_DIRS".to_string()].into();
        layer().apply(&mut env, &mut env_remove)?;
        assert_eq!(env["GOROOT"], "/s/go/share/go");
        assert_eq!(env["RUST_LOG"], "debug");
        assert_eq!(env["XDG_DATA_DIRS"], "/s/share");
        assert_eq!(env["PATH"], "/s/go/bin:/s/coreutils/bin:/m/go/bin:/usr/bin");
        assert!(env_remove.is_empty());
        Ok(())
    }

    #[test]
    fn search_paths_prepend_to_the_value_below() -> Result<()> {
        let mut env = map(&[("XDG_DATA_DIRS", "/m/share")]);
        layer().apply_variables(&mut env, &mut BTreeSet::new())?;
        assert_eq!(env["XDG_DATA_DIRS"], "/s/share:/m/share");
        assert!(!env.contains_key("PATH"));
        Ok(())
    }

    #[test]
    fn variables_that_run_code_apply_only_with_the_hook() -> Result<()> {
        let mut layer = layer();
        layer.variables.insert("BASH_ENV".into(), "/s/rc".into());
        let settings = [
            "MISE_PARANOID",
            "__MISE_DIFF",
            "__USAGE",
            "JDIX_TRUST_DIR",
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "CI",
            "GITHUB_ACTIONS",
            // Each half of a pair that marks a CI.
            "JENKINS_URL",
            "BUILD_ID",
            "TASK_ID",
            "RUN_ID",
            "CLAUDECODE",
            "REPL_ID",
        ];
        for name in settings {
            layer.variables.insert(name.into(), "x".into());
        }
        layer
            .variables
            .insert("LD_PRELOAD".into(), "/s/x.so".into());
        let mut data = EnvMap::new();
        layer.apply_variables(&mut data, &mut BTreeSet::new())?;
        assert!(!data.contains_key("BASH_ENV") && !data.contains_key("LD_PRELOAD"));
        for name in settings {
            assert!(!data.contains_key(name), "{name}");
        }
        assert_eq!(data["GOROOT"], "/s/go/share/go");
        layer.trusted = true;
        let mut trusted = EnvMap::new();
        layer.apply_variables(&mut trusted, &mut BTreeSet::new())?;
        assert_eq!(trusted["BASH_ENV"], "/s/rc");
        assert_eq!(trusted["LD_PRELOAD"], "/s/x.so");
        Ok(())
    }

    #[test]
    fn variables_of_the_users_shell_never_apply() -> Result<()> {
        let mut layer = layer();
        for name in SHELL_OWNED {
            layer.variables.insert(name.to_string(), "x".into());
        }
        // Names are case-sensitive in Bash and zsh.
        layer.variables.insert("lines".into(), "3".into());
        for trusted in [false, true] {
            layer.trusted = trusted;
            let mut env = map(&[("SHELL", "/bin/zsh")]);
            layer.apply_variables(&mut env, &mut BTreeSet::new())?;
            assert_eq!(env["SHELL"], "/bin/zsh");
            assert_eq!(env["lines"], "3");
            for name in SHELL_OWNED.iter().filter(|name| **name != "SHELL") {
                assert!(!env.contains_key(*name), "{name}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_shell_number_applies_without_a_hook_only_if_it_is_one() -> Result<()> {
        let mut layer = layer();
        layer.trusted = false;
        for (name, value) in [
            ("seconds", "5"),
            ("columns", "1+1"),
            // Bash and zsh keep these themselves.
            ("OPTIND", "1"),
            ("LINES", "1+1"),
            ("BASH_ENV", "1"),
        ] {
            layer.variables.insert(name.into(), value.into());
        }
        let mut env = EnvMap::new();
        layer.apply_variables(&mut env, &mut BTreeSet::new())?;
        assert_eq!(env["seconds"], "5");
        for name in ["columns", "OPTIND", "LINES", "BASH_ENV"] {
            assert!(!env.contains_key(name), "{name}");
        }
        Ok(())
    }
}
