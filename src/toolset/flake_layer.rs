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
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::ToolSource;
#[cfg(nix_store)]
use crate::config::Settings;

mod library_path;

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
    /// apply all variables that carry code (see [needs_hook]). Otherwise it is
    /// data only.
    pub trusted: bool,
    /// The directory in the Nix root that holds the shell's packages or lists them.
    pub inputs: PathBuf,
    pub position: FlakePosition,
}

/// Variables with which the start-up of a language runs code from a place that nobody
/// checked, so that they would get around the check of [library_path]. So do those that
/// make a tool which comes with the language run a file, or name the pager, editor or
/// browser of only that language. jdix doesn't list them. A `python3.withPackages` or a
/// `bundlerEnv` of nixpkgs sets what it needs of these in its own programs, not in the shell.
const LANGUAGE_STARTUP: &[&str] = &[
    // The `sitecustomize` of nixpkgs' Python runs the `.pth` files in the first and takes
    // the other two for where Python is.
    "NIX_PYTHONPATH",
    "NIX_PYTHONPREFIX",
    "NIX_PYTHONEXECUTABLE",
    // Python loads compiled modules from below the first, and its standard library from the
    // second.
    "PYTHONPYCACHEPREFIX",
    "PYTHONPLATLIBDIR",
    // Python's `sysconfig` runs a module of the first, and takes the second for the source it
    // was built from. nixpkgs only sets `_PYTHON_SYSCONFIGDATA_NAME`, which is looked up as
    // any other module.
    "_PYTHON_SYSCONFIGDATA_PATH",
    "_PYTHON_PROJECT_BASE",
    // A debug build of Python imports it before anything else.
    "PYTHON_PRESITE",
    // On macOS, the virtual environment that Python starts in.
    "PYTHONEXECUTABLE",
    "__PYVENV_LAUNCHER__",
    // Adds the working directory to where Perl looks for modules.
    "PERL_USE_UNSAFE_INC",
    // Options of `perl -d`, which can name a command, and of `perldoc`, and its pagers.
    "PERLDB_OPTS",
    "PERLDOC",
    "PERLDOC_PAGER",
    "PERLDOC_SRC_PAGER",
    // RubyGems loads the first at every start of Ruby, the second in Bundler's program, and
    // runs the third, a Gemfile, in every gem's program.
    "BUNDLER_SETUP",
    "BUNDLE_BIN_PATH",
    "RUBYGEMS_GEMDEPS",
    // The config of RubyGems can name another place for gems, whose plugins `gem` runs. irb
    // runs the second as it starts.
    "GEMRC",
    "IRBRC",
    // Where `ruby -S` finds programs, and Rake its tasks. The debugger runs the commands.
    "RUBYPATH",
    "RAKEOPT",
    "RAKE_SYSTEM",
    "RUBY_DEBUG_COMMANDS",
    "RUBY_DEBUG_INIT_SCRIPT",
    "RUBY_DEBUG_OPT",
    "RI_PAGER",
    "RUBY_PAGER",
    // Node runs the compiled code there instead of the module it belongs to.
    "NODE_COMPILE_CACHE",
    // The start script of R sources a file below the first and puts the next two into
    // `LD_LIBRARY_PATH`. `Rscript` starts the R in the last.
    "R_ARCH",
    "R_JAVA_LD_LIBRARY_PATH",
    "R_LD_LIBRARY_PATH",
    "RHOME",
    // R runs the file at every start, even with `--vanilla`.
    "R_TESTS",
    // Options of `R CMD BATCH`, which can name another file to run.
    "R_BATCH_OPTIONS",
    // As `R_DEFAULT_PACKAGES` and `R_ENVIRON` in jdix's list, for `Rscript` and `R CMD`.
    "R_SCRIPT_DEFAULT_PACKAGES",
    "R_BUILD_ENVIRON",
    "R_CHECK_ENVIRON",
    // Makefiles for each package that R compiles.
    "R_MAKEVARS_SITE",
    "R_MAKEVARS_USER",
    "R_BROWSER",
    "R_PDFVIEWER",
    // Options of `javac`, which can name a processor to run, and of the JVM that writes an
    // AOT cache.
    "JDK_AOT_VM_OPTIONS",
    "JDK_JAVAC_OPTIONS",
    "JSHELLEDITOR",
];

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
///
/// Where a language looks for its libraries is among these, and [FlakeEnv::library_path]
/// decides about it.
fn needs_hook(name: &str, value: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["MISE_", "__MISE_", "__USAGE", "JDIX_"]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || MISE_DIRS.contains(&upper.as_str())
        || CI_MARKERS.contains(&upper.as_str())
        || LANGUAGE_STARTUP.contains(&upper.as_str())
        || mise_util::env::is_agent_signal(&upper)
        || library_path::names_places(name, value)
        || jdix_core::carries_code(name, value)
}

/// The names of the variables that carry code, for the approval of a hook, with which all
/// of them apply. Those in [SHELL_OWNED] never do, so they are left out.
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

    /// What the layer sets `name` to, if it applies the shell's `value` for it.
    fn applied<'a>(&self, name: &str, value: &'a str) -> Option<Cow<'a, str>> {
        if SHELL_OWNED.contains(&name) {
            None
        } else if self.trusted || !needs_hook(name, value) {
            Some(value.into())
        } else {
            self.library_path(name, value)
                .map(|(value, _)| Cow::from(value))
        }
    }

    /// The names of the variables that only a command with the shell's hook gets, for a
    /// warning.
    #[cfg(nix_store)]
    pub(crate) fn left_out(&self) -> Vec<&str> {
        held_back(&self.variables)
            .into_iter()
            .filter(|name| self.applied(name, &self.variables[*name]).is_none())
            .collect()
    }

    /// The places in the library paths that the layer applies without the hook, for whoever
    /// uses its environment again without this check.
    #[cfg(nix_store)]
    pub(crate) fn libraries(&self) -> Vec<PathBuf> {
        if self.trusted {
            return vec![];
        }
        self.variables
            .iter()
            .filter_map(|(name, value)| self.library_path(name, value))
            .flat_map(|(_, places)| places.into_iter().map(PathBuf::from))
            .collect()
    }

    /// The value of a library path with every link resolved, and the places in it, if each is
    /// in a package of this shell. Other programs of that language then load from there too,
    /// some of them as they start. The project is trusted by now: there is no layer for one
    /// that is not. But in paranoid mode's `config` category the user approves what a hook
    /// applies, so there these need the hook too.
    ///
    /// This looks at the files as they are now, also for a shell that was recorded before.
    #[cfg(nix_store)]
    fn library_path(&self, name: &str, value: &str) -> Option<(String, Vec<String>)> {
        use crate::backend::nix_backend::flake::develop::Packages;
        use std::path::Component;
        if !library_path::names_places(name, value) || Settings::get().paranoid.config() {
            return None;
        }
        let packages = Packages::of(&self.inputs).ok()?;
        library_path::resolve(name, value, |place| {
            let place = Path::new(place);
            // Before the file system is asked: the prompt must not wait for another one.
            if !packages.contain(place) || place.components().any(|c| c == Component::ParentDir) {
                return None;
            }
            let real = place.canonicalize().ok()?;
            let is_own = packages.contain(&real);
            let real = real.into_os_string().into_string().ok()?;
            (is_own && !real.contains('%')).then_some(real)
        })
    }

    /// All packages of the shell.
    pub(crate) fn packages(&self) -> Vec<PathBuf> {
        #[cfg(nix_store)]
        if let Ok(packages) =
            crate::backend::nix_backend::flake::develop::Packages::of(&self.inputs)
        {
            return packages.paths().collect();
        }
        vec![]
    }

    #[cfg(not(nix_store))]
    fn library_path(&self, _name: &str, _value: &str) -> Option<(String, Vec<String>)> {
        None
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
            .filter_map(|(name, value)| {
                Some((name.clone(), self.applied(name, value)?.into_owned()))
            })
            .collect();
        // jdix's policy knows only names, so name the plain numbers and the
        // library paths that [Self::applied] let through.
        let checked: Vec<&str> = variables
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
            policy: (!self.trusted).then_some(jdix_core::EnvPolicy::DenylistExcept(&checked)),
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
            inputs: PathBuf::from("/s"),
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

    /// A shell in a slot of its own Nix root, with packages in the slot and shared ones.
    #[cfg(nix_store)]
    struct Placed {
        shell: FlakeEnv,
        root: PathBuf,
        _tmp: tempfile::TempDir,
        _settings: crate::test::SettingsGuard,
    }

    #[cfg(nix_store)]
    const OWN: &str = "runtime/l/00/r/ABCDEFGHIJ-own/lib";
    #[cfg(nix_store)]
    const SHARED: &str = "runtime/i/KLMNOPQRST-shared/lib";

    #[cfg(nix_store)]
    impl Placed {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            for dir in [
                OWN,
                SHARED,
                "runtime/l/00/r/ABCDEFGHIJ-own/a:b",
                "runtime/l/00/r/ABCDEFGHIJ-own/%V",
                "runtime/l/00/new-x/ABCDEFGHIJ-own/lib",
                "runtime/l/01/r/ABCDEFGHIJ-own/lib",
                "runtime/i/ABCDEFGHIJ-other/lib",
                "runtime/i/.jdix",
                "store/00000000000000000000000000000000-tool/lib",
                "project/lib",
            ] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(root.join("runtime/l/00/shared"), "KLMNOPQRST-shared\n").unwrap();
            let mut shell = layer();
            shell.inputs = root.join("runtime/l/00");
            Self {
                shell,
                root,
                _tmp: tmp,
                _settings: crate::test::SettingsGuard::lock(),
            }
        }

        fn at(&self, path: &str) -> String {
            self.root.join(path).to_str().unwrap().to_string()
        }

        /// The variable `name` in the shell's environment, over one of the user's.
        fn set(&mut self, name: &str, value: &str) -> Option<String> {
            self.shell.variables.insert(name.into(), value.into());
            let mut env = EnvMap::new();
            let applied = self
                .shell
                .apply_variables(&mut env, &mut BTreeSet::new())
                .map(|()| env.remove(name))
                .unwrap();
            let left_out = self.shell.left_out().contains(&name);
            assert_eq!(applied.is_none(), left_out, "{name}={value}");
            self.shell.variables.remove(name);
            applied
        }
    }

    #[cfg(nix_store)]
    #[test]
    fn library_paths_in_the_shells_packages_apply_without_the_hook() {
        let mut placed = Placed::new();
        let value = format!("{}:{}", placed.at(OWN), placed.at(SHARED));
        for name in [
            "GEM_PATH",
            "NODE_PATH",
            "PERL5LIB",
            "PYTHONPATH",
            "R_LIBS_SITE",
            "RUBYLIB",
            "CLASSPATH",
        ] {
            assert_eq!(placed.set(name, &value).as_deref(), Some(&*value), "{name}");
        }
        // The user's own value is replaced, as with the hook.
        placed
            .shell
            .variables
            .insert("PYTHONPATH".into(), value.clone());
        for trusted in [false, true] {
            placed.shell.trusted = trusted;
            let mut env = map(&[("PYTHONPATH", "/home/me/lib")]);
            placed
                .shell
                .apply_variables(&mut env, &mut BTreeSet::new())
                .unwrap();
            assert_eq!(env["PYTHONPATH"], value);
        }
        // An approval of the hook still names them.
        assert_eq!(held_back(&placed.shell.variables), ["PYTHONPATH"]);
    }

    #[cfg(nix_store)]
    #[test]
    fn a_library_path_with_any_other_entry_needs_the_hook() {
        let mut placed = Placed::new();
        let own = placed.at(OWN);
        let link = |to: &str, name: &str| {
            let link = placed.root.join("runtime/l/00/r/ABCDEFGHIJ-own").join(name);
            std::os::unix::fs::symlink(placed.root.join(to), &link).unwrap();
            link.to_str().unwrap().to_string()
        };
        let in_own = link(SHARED, "in");
        std::os::unix::fs::symlink(&own, placed.root.join("project/link")).unwrap();
        let refused = [
            ("empty", String::new()),
            ("relative", "lib".into()),
            ("a link out", link("project/lib", "out")),
            (
                "a link to another shell's",
                link("runtime/i/ABCDEFGHIJ-other/lib", "other"),
            ),
            (
                "a link to a colon",
                link("runtime/l/00/r/ABCDEFGHIJ-own/a:b", "colon"),
            ),
            (
                "what R replaces",
                placed.at("runtime/l/00/r/ABCDEFGHIJ-own/%V"),
            ),
            ("missing", format!("{own}/missing")),
            ("up and back", format!("{own}/../lib")),
            ("the project", placed.at("project/lib")),
            ("a link in from the project", placed.at("project/link")),
            (
                "not of this shell",
                placed.at("runtime/i/ABCDEFGHIJ-other/lib"),
            ),
            (
                "another shell's",
                placed.at("runtime/l/01/r/ABCDEFGHIJ-own/lib"),
            ),
            (
                "unfinished",
                placed.at("runtime/l/00/new-x/ABCDEFGHIJ-own/lib"),
            ),
            (
                "another store",
                placed.at("store/00000000000000000000000000000000-tool/lib"),
            ),
            ("no package", placed.at("runtime/l/00/r")),
            ("the slot", placed.at("runtime/l/00")),
            ("the list", placed.at("runtime/l/00/shared")),
            ("all shared ones", placed.at("runtime/i")),
            ("jdix's state", placed.at("runtime/i/.jdix")),
            ("the root", placed.at("")),
            ("home", "~/lib".into()),
        ];
        for (what, entry) in refused {
            for value in [
                entry.clone(),
                format!("{own}:{entry}"),
                format!("{entry}:{own}"),
            ] {
                assert_eq!(placed.set("PYTHONPATH", &value), None, "{what}: {value}");
            }
        }
        // A link to another package of the shell is applied as where it leads.
        let shared = placed.at(SHARED);
        assert_eq!(placed.set("PYTHONPATH", &in_own), Some(shared));
        // Looked up again each time.
        assert!(placed.set("PYTHONPATH", &own).is_some());
        std::fs::remove_dir(&own).unwrap();
        assert_eq!(placed.set("PYTHONPATH", &own), None);
    }

    #[cfg(nix_store)]
    #[test]
    fn each_syntax_of_a_library_path_is_checked() {
        let mut placed = Placed::new();
        let (own, shared, project) = (placed.at(OWN), placed.at(SHARED), placed.at("project/lib"));
        let applied = [
            ("LUA_PATH", format!(";;{own}/?.lua;{shared}/?/init.lua")),
            ("LUA_CPATH_5_4", format!("{own}/?.so")),
            ("TCLLIBPATH", format!("{own} {shared}")),
            ("TCL_LIBRARY", own.clone()),
            ("TK_LIBRARY", shared.clone()),
            ("CLASSPATH", format!("{own}/*:{shared}")),
        ];
        for (name, value) in &applied {
            assert_eq!(placed.set(name, value).as_deref(), Some(&**value), "{name}");
            for other in [&*project, "lib"] {
                let value = value.replace(&own, other).replace(&shared, other);
                assert_eq!(placed.set(name, &value), None, "{name}={value}");
            }
        }
        // For the check of a saved environment.
        for (name, value) in applied {
            placed.shell.variables = map(&[(name, &value)]);
            let places = placed.shell.libraries();
            assert!(!places.is_empty(), "{name}");
            assert!(places.iter().all(|place| place.is_dir()), "{places:?}");
        }
        // Lua's own list alone names no place, so it stays with paranoid mode as well.
        placed.shell.variables = EnvMap::new();
        assert_eq!(placed.set("LUA_PATH", ";;").as_deref(), Some(";;"));
        // The user's own value stays if the shell's is left out.
        placed.shell.variables = map(&[("NODE_PATH", &project)]);
        let mut env = map(&[("NODE_PATH", "/home/me/lib")]);
        placed
            .shell
            .apply_variables(&mut env, &mut BTreeSet::new())
            .unwrap();
        assert_eq!(env["NODE_PATH"], "/home/me/lib");
    }

    #[cfg(nix_store)]
    #[test]
    fn library_paths_need_an_approved_hook_in_paranoid_mode() {
        use crate::config::settings::{SettingsExt, SettingsPartial};
        use confique::Layer;
        use mise_settings::Paranoid;
        let mut placed = Placed::new();
        let own = placed.at(OWN);
        for (paranoid, applies) in [("config", false), ("true", false), ("plugins", true)] {
            let mut partial = SettingsPartial::empty();
            partial.paranoid = Some(paranoid.parse::<Paranoid>().unwrap());
            Settings::reset(Some(partial));
            for name in ["PYTHONPATH", "NODE_PATH", "TCL_LIBRARY"] {
                let applied = placed.set(name, &own).is_some();
                assert_eq!(applied, applies, "{name} {paranoid}");
            }
            assert!(placed.set("LUA_PATH", ";;").is_some(), "{paranoid}");
        }
    }

    #[test]
    fn startup_code_of_a_language_needs_the_hook() {
        let mut layer = layer();
        // By name, so that none can get lost from the list.
        for name in [
            "R_TESTS",
            "IRBRC",
            "GEMRC",
            "NODE_COMPILE_CACHE",
            "NIX_PYTHONPATH",
        ] {
            assert!(LANGUAGE_STARTUP.contains(&name), "{name}");
        }
        for name in LANGUAGE_STARTUP {
            assert!(needs_hook(name, "1"), "{name}");
            // In a package of the shell or not: nothing checks what it leads to.
            layer.variables.insert(name.to_string(), "/s/go".into());
        }
        // What the setup hooks of nixpkgs set in ordinary shells.
        let ordinary = [
            "PYTHONNOUSERSITE",
            "PYTHONHASHSEED",
            "DETERMINISTIC_BUILD",
            "CC",
            "_PYTHON_SYSCONFIGDATA_NAME",
            "JAVA_HOME",
            "BUNDLE_GEMFILE",
        ];
        for name in ordinary {
            layer.variables.insert(name.into(), "1".into());
        }
        let mut env = EnvMap::new();
        layer
            .apply_variables(&mut env, &mut BTreeSet::new())
            .unwrap();
        for name in LANGUAGE_STARTUP {
            assert!(!env.contains_key(*name), "{name}");
        }
        for name in ordinary {
            assert_eq!(env[name], "1");
        }
    }

    #[cfg(nix_store)]
    #[test]
    fn other_variables_that_name_a_package_need_the_hook() {
        let mut placed = Placed::new();
        let own = placed.at(OWN);
        for name in [
            "BASH_ENV",
            "DYLD_LIBRARY_PATH",
            "GEM_HOME",
            "LD_LIBRARY_PATH",
            "LD_PRELOAD",
            "NODE_OPTIONS",
            "PERL5OPT",
            "PERLLIB",
            "PYTHONHOME",
            "PYTHONSTARTUP",
            "QT_PLUGIN_PATH",
            "RUBYOPT",
            "R_LIBS_USER",
            "pythonpath",
        ] {
            assert_eq!(placed.set(name, &own), None, "{name}");
        }
    }
}
