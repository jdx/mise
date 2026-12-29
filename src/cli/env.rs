use jdx_err::Result;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crate::args::ToolArg;
use crate::config::Config;
use crate::config::env_name_matches;
use crate::env_diff::EnvMap;
use crate::github::oauth::{EXPORT_MARKER_ENV, is_export_marker};
use crate::hook_env::replay;
use crate::shell::{ShellType, get_shell};
use crate::toolset::{InstallOptions, ResolveOptions, Toolset, ToolsetBuilder};
use indexmap::IndexSet;
use mise_util::env::env_key_eq;

/// Print the environment for the current configuration
///
/// Evaluate the shell output to load tools and variables once, without installing
/// prompt hooks. Changing directories afterward does not recompute this environment.
/// Use `mise exec -- command` to apply it to one child process instead.
///
/// JSON, dotenv, and shell output contain actual variable values, including secrets.
/// `--redacted` selects variables marked for redaction; it does not mask their values.
/// Tools you pass as TOOL@VERSION arguments are installed first if they are missing;
/// missing tools from the config are reported, not installed.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "e",
    verbatim_doc_comment,
    example(
        r#"eval "$(mise env -s bash)""#,
        help = "Load the environment once into the current bash session"
    ),
    example(r#"eval "$(mise env -s zsh)""#, help = "Same, for zsh"),
    example("mise env -s fish | source", help = "Same, for fish"),
    example("execx($(mise env -s xonsh))", help = "Same, for xonsh"),
    example("mise env --json", help = "Print the variables as JSON"),
    example(
        "mise env --paths",
        help = "List the PATH entries mise manages, such as tool bin directories"
    ),
    example(
        "mise env --dotenv > .env",
        help = "Write a dotenv file; it contains secret values"
    )
)]
pub(crate) struct Env {
    /// Tools to include in addition to those in the config, such as `node@24`
    #[usage(value_name = "TOOL@VERSION")]
    tool: Vec<ToolArg>,

    /// Output in dotenv format
    ///
    /// Values are quoted and escaped where needed so mise reads them back unchanged. Tools that
    /// do not interpret quotes, such as Docker `--env-file`, receive them literally.
    #[usage(long, short = 'D', overrides = "shell")]
    dotenv: bool,

    /// Output in JSON format
    #[usage(long, short = 'J', overrides = "shell")]
    json: bool,

    /// Shell type to generate environment variables for
    #[usage(long, short, overrides = "json", value_enum)]
    shell: Option<ShellType>,

    /// Output in JSON format with additional information (source, tool)
    #[usage(long, overrides = "shell")]
    json_extended: bool,

    /// Only include variables marked for redaction; their values are printed unmasked
    #[usage(long)]
    redacted: bool,

    /// Only show values of environment variables
    #[usage(long)]
    values: bool,

    /// Print the PATH entries mise manages, in PATH order, one per line
    #[usage(long)]
    paths: bool,

    /// Require prior trust for agent environment lookups, even in CI
    #[usage(long, hide = true)]
    require_trust: bool,

    #[usage(flatten)]
    flake: crate::cli::flake_args::FlakeArgs,
}

impl Env {
    pub(crate) async fn run(self) -> Result<()> {
        if self.require_trust {
            jdx_err::ensure!(
                crate::config::config_file::requires_agent_trust(),
                "failed to enable explicit trust"
            );
        }
        self.flake.check_next_word()?;
        let mut config = Config::get().await?;
        let mut ts = ToolsetBuilder::new()
            .with_args(&self.tool)
            .with_resolve_options(ResolveOptions::without_lockfile_warnings())
            .with_deferred_lazy_resolution()
            .with_enclosing_task_tools()
            .build(&config)
            .await?;
        // The output of `mise env` is evaluated by a shell, a script or an editor that then
        // runs commands, so a tool left out here has the same effect as in `mise x`.
        ts.require_lock_entries(&config, |_| true)?;
        let (_, missing) = ts
            .install_missing_versions(&mut config, &InstallOptions::default())
            .await?;
        // The printed environment places the shim farms on PATH for lazy
        // declarations, so evaluating it must leave working bootstrap shims
        // behind: an eval'd shell has no command-not-found handler to fall
        // back on (discussion #12678).
        crate::shims::ensure_static_shims(&config).await;
        if ts.has_lazy_declarations()
            && let Err(err) = crate::shims::ensure_lazy_shims(&missing).await
        {
            warn!("failed to create shims for lazy tools: {err:#}");
        }
        ts.notify_missing_versions(missing);

        jdx_err::ensure!(
            !self.flake.hook,
            "--hook needs a command: use mise x --flake --hook -- COMMAND"
        );
        let may_prepare = crate::flake::may_prepare(true);
        let layer = Box::pin(self.flake.prepare(&config, may_prepare)).await?;
        if let Some(layer) = &layer {
            crate::cli::flake_args::apply(layer, &mut ts);
        }
        if self.flake.flake.is_some() {
            // Nothing holds the printed paths once mise exits. A record keeps
            // those of the project's shell.
            warn!(
                "the printed environment names flake shell inputs that stay in place only \
                 until other flake shells need their slot: to keep them for a command, use \
                 mise x --flake -- COMMAND"
            );
        }

        if self.paths {
            for path in ts.managed_path_entries(&config).await? {
                miseprintln!("{}", path.display());
            }
            return Ok(());
        }

        // Pre-compute final_env when needed by --redacted or --dotenv to
        // avoid calling it twice. final_env includes the tools-only pass
        // whose redactions are not in config.env_results().
        let final_env = if self.redacted || (self.dotenv && ts.explicit_flake().is_none()) {
            Some(ts.final_env(&config).await?)
        } else {
            None
        };

        let redacted_keys = if self.redacted {
            let env_results = config.env_results().await?;
            let mut patterns = IndexSet::new();
            patterns.extend(env_results.redactions.clone());
            // `redact = false` exempts a key from `redactions` patterns everywhere else
            // (task output, CI masking), so it must not be selected here either.
            let mut exclusions = env_results.redaction_exclusions.clone();
            if let Some((_, ref tools_env_results)) = final_env {
                patterns.extend(tools_env_results.redactions.clone());
                // A tools-aware assignment overrides a config-level exclusion, as a task
                // assignment does in the task context builder.
                for key in tools_env_results.env.keys() {
                    crate::config::env_directive::remove_name(&mut exclusions, key);
                }
                exclusions.extend(tools_env_results.redaction_exclusions.iter().cloned());
            }
            patterns.extend(config.redaction_keys());
            Some(RedactedKeys {
                patterns,
                exclusions,
            })
        } else {
            None
        };

        if self.json {
            self.output_json(&config, ts, &redacted_keys).await
        } else if self.json_extended {
            self.output_extended_json(&config, ts, &redacted_keys).await
        } else if self.dotenv {
            let env = if ts.explicit_flake().is_some() {
                ts.env_with_path(&config).await?
            } else {
                final_env.unwrap().0
            };
            self.output_dotenv(env, &redacted_keys)
        } else if self.values {
            self.output_values(&config, ts, &redacted_keys).await
        } else {
            self.output_shell(&config, ts, &redacted_keys).await
        }
    }

    async fn output_json(
        &self,
        config: &Arc<Config>,
        ts: Toolset,
        redacted_keys: &Option<RedactedKeys>,
    ) -> Result<()> {
        let mut split = ts.child_env_split(config).await?;

        if let Some(keys) = redacted_keys {
            keys.retain(&mut split.env);
        }

        miseprintln!("{}", serde_json::to_string_pretty(&split.env)?);
        if replay::is_agent_env(&crate::env::ARGS.read().unwrap()) {
            replay::save_env(config, &split).await;
        }
        Ok(())
    }

    async fn output_extended_json(
        &self,
        config: &Arc<Config>,
        ts: Toolset,
        redacted_keys: &Option<RedactedKeys>,
    ) -> Result<()> {
        let mut res = BTreeMap::new();

        let layered = ts.flake.is_some();
        let env = ts.env_with_path(config).await?;
        env.iter().for_each(|(k, v)| {
            res.insert(k.to_string(), BTreeMap::from([("value", v.to_string())]));
        });

        // Only a source whose value won: a flake shell, above some or all
        // configs and tools, can replace a value without being a source here.
        let wins = |name: &str, value: &str| !layered || env.get(name).is_some_and(|v| v == value);
        config
            .env_with_sources()
            .await?
            .iter()
            .filter(|(k, v)| wins(k, &v.0))
            .for_each(|(k, v)| {
                res.insert(
                    k.to_string(),
                    BTreeMap::from([
                        ("value", v.0.to_string()),
                        ("source", v.1.to_string_lossy().into_owned()),
                    ]),
                );
            });

        let tool_map: BTreeMap<String, String> = ts
            .list_all_versions(config)
            .await?
            .into_iter()
            .map(|(b, tv)| {
                (
                    b.id().into(),
                    tv.request
                        .source()
                        .path()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "".to_string()),
                )
            })
            .collect();

        ts.env_from_tools(config)
            .await
            .iter()
            .filter(|(name, value, _)| wins(name, value))
            .for_each(|(name, value, tool_id)| {
                res.insert(
                    name.to_string(),
                    BTreeMap::from([
                        ("value", value.to_string()),
                        ("tool", tool_id.to_string()),
                        (
                            "source",
                            tool_map
                                .get(tool_id)
                                .cloned()
                                .unwrap_or_else(|| "unknown_source".to_string()),
                        ),
                    ]),
                );
            });

        // A config that supplies the OAuth export marker is its source, but the value mise
        // exports is that marker with the bindings of the tokens already in the environment,
        // under its one name. On Windows a config can spell the name in another case.
        let other_spellings: Vec<String> = res
            .keys()
            .filter(|k| is_export_marker(k) && *k != EXPORT_MARKER_ENV)
            .cloned()
            .collect();
        for key in other_spellings {
            if let Some(entry) = res.remove(&key) {
                res.entry(EXPORT_MARKER_ENV.to_string())
                    .or_default()
                    .extend(entry);
            }
        }
        if let (Some(entry), Some(marker)) =
            (res.get_mut(EXPORT_MARKER_ENV), env.get(EXPORT_MARKER_ENV))
        {
            entry.insert("value", marker.to_string());
        }

        if let Some(keys) = redacted_keys {
            let marker = keys.export_marker(
                res.iter()
                    .filter_map(|(k, v)| Some((k.as_str(), v.get("value")?.as_str()))),
            );
            let marker_entry = res.remove(EXPORT_MARKER_ENV);
            res.retain(|k, _| keys.matches(k));
            if let (Some(_), Some(entry)) = (marker, marker_entry) {
                res.insert(EXPORT_MARKER_ENV.to_string(), entry);
            }
        }

        miseprintln!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    async fn output_shell(
        &self,
        config: &Arc<Config>,
        ts: Toolset,
        redacted_keys: &Option<RedactedKeys>,
    ) -> Result<()> {
        let default_shell = get_shell(Some(fallback_shell())).unwrap();
        let shell = get_shell(self.shell).unwrap_or(default_shell);
        let (mut env, mut env_remove) = ts.env_with_path_and_removals(config).await?;

        if let Some(keys) = redacted_keys {
            keys.retain(&mut env);
            env_remove.retain(|k| keys.matches(k));
        }

        for k in env_remove {
            miseprint!("{}", shell.unset_env(&k))?;
        }
        for (k, v) in env {
            let k = k.to_string();
            let v = v.to_string();
            miseprint!("{}", shell.set_env(&k, &v))?;
        }
        Ok(())
    }

    fn output_dotenv(&self, mut env: EnvMap, redacted_keys: &Option<RedactedKeys>) -> Result<()> {
        // This environment did not go through the OAuth export, which does this for the others.
        crate::github::oauth::carry_inherited_bindings(&mut env);
        if let Some(keys) = redacted_keys {
            keys.retain(&mut env);
        }

        // Render everything first so one unrepresentable name does not leave a partial file.
        let lines = env
            .iter()
            .map(|(k, v)| {
                mise_dotenv::render_var_for_substitution(k, v)
                    .map_err(|e| jdx_err::err!("cannot write {k} as dotenv: {e}"))
            })
            .collect::<Result<Vec<_>>>()?;
        for line in lines {
            miseprint!("{line}\n")?;
        }
        Ok(())
    }

    async fn output_values(
        &self,
        config: &Arc<Config>,
        ts: Toolset,
        redacted_keys: &Option<RedactedKeys>,
    ) -> Result<()> {
        let mut env = ts.env_with_path(config).await?;

        // Values are printed without their names, so there is no token here
        // for a marker to bind.
        if let Some(keys) = redacted_keys {
            env.retain(|k, _| keys.matches(k));
        }

        for (_, v) in env {
            miseprintln!("{}", v);
        }
        Ok(())
    }
}

/// The keys `--redacted` selects: those matching a redaction pattern, minus the ones a
/// `redact = false` directive exempts.
struct RedactedKeys {
    patterns: IndexSet<String>,
    exclusions: BTreeSet<String>,
}

impl RedactedKeys {
    fn matches(&self, key: &str) -> bool {
        !self.exclusions.iter().any(|name| env_key_eq(name, key))
            && self
                .patterns
                .iter()
                .any(|pattern| env_name_matches(key, pattern))
    }

    /// Reduces `env` to the selected variables. A GitHub OAuth token mise exported keeps the
    /// marker that binds it to its host: the output is made to be loaded into another
    /// environment, and a mise that finds the token there without its marker would take it for
    /// one the user set, for every host.
    fn retain(&self, env: &mut EnvMap) {
        let marker = self.export_marker(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        env.retain(|k, _| self.matches(k));
        if let Some(marker) = marker {
            env.insert(EXPORT_MARKER_ENV.to_string(), marker);
        }
    }

    /// The OAuth export marker among `vars`, when it binds a variable this selects.
    ///
    /// It is the whole marker, with the bindings of variables that are not selected too. A
    /// shell that evaluates the output replaces its marker with this one, and a token it still
    /// holds under another name (an export from before `github.oauth_export_env` changed) must
    /// stay bound. The marker holds no secret: a binding is a SHA-256 hash of a token, a
    /// variable name and a host, and the unfiltered output prints it as it is.
    fn export_marker<'a>(
        &self,
        vars: impl Iterator<Item = (&'a str, &'a str)> + Clone,
    ) -> Option<String> {
        let (_, marker) = vars.clone().find(|(k, _)| is_export_marker(k))?;
        crate::github::oauth::marker_for_kept(marker, vars.filter(|(k, _)| self.matches(k)))
            .map(|_| marker.to_string())
    }
}

/// The shell to emit for when there is nothing to detect from.
///
/// Detection is `MISE_SHELL`, then `SHELL`. On unix that always resolves — an unset `SHELL` falls
/// back to `sh` — so this is reached only on Windows, where PowerShell and cmd set neither and the
/// value mise would otherwise read, `COMSPEC`, names cmd.exe. mise has no cmd implementation, so
/// bash was being printed into a PowerShell session:
///
/// ```console
/// PS> mise env
/// export MY_PATH='C:\Users\me'
/// ```
///
/// pwsh is the only shell mise can emit for that a Windows user is likely to be in. It is not
/// right for a cmd user, but neither was bash, and there is no third answer available.
fn fallback_shell() -> ShellType {
    match cfg!(windows) {
        true => ShellType::Pwsh,
        false => ShellType::Bash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted_keys(patterns: &[&str]) -> RedactedKeys {
        RedactedKeys {
            patterns: patterns.iter().map(|p| p.to_string()).collect(),
            exclusions: BTreeSet::new(),
        }
    }

    /// `--redacted` output that keeps an exported OAuth token keeps the marker beside it, whole.
    #[test]
    fn redacted_output_keeps_the_marker_of_an_oauth_token_it_keeps() {
        let insert_export = crate::github::oauth::test_support::insert_export;
        let mut full = EnvMap::new();
        insert_export(&mut full, "GITHUB_TOKEN", "api.github.com", "ghu-exported");
        insert_export(
            &mut full,
            "OTHER_TOKEN",
            "github.mycompany.com",
            "ghu-other",
        );
        full.insert("DB_PASSWORD".to_string(), "hunter2".to_string());
        full.insert("EDITOR".to_string(), "vi".to_string());
        let marker = full[EXPORT_MARKER_ENV].clone();

        // The marker keeps the binding of OTHER_TOKEN, which is not printed: a shell that
        // evaluates this output may still hold that token, and its marker is replaced.
        let mut env = full.clone();
        redacted_keys(&["GITHUB_TOKEN", "DB_*"]).retain(&mut env);
        assert_eq!(
            env,
            EnvMap::from([
                ("DB_PASSWORD".to_string(), "hunter2".to_string()),
                ("GITHUB_TOKEN".to_string(), "ghu-exported".to_string()),
                (EXPORT_MARKER_ENV.to_string(), marker.clone()),
            ])
        );
        assert!(
            marker.contains(":OTHER_TOKEN:github.mycompany.com"),
            "{marker}"
        );
        assert!(!marker.contains("ghu-"), "{marker}");

        // No exported token is selected: no marker.
        let mut env = full.clone();
        redacted_keys(&["DB_*"]).retain(&mut env);
        assert_eq!(env.keys().collect::<Vec<_>>(), ["DB_PASSWORD"]);

        // The variable holds a token the user set, which the marker does not describe.
        let mut env = full.clone();
        env.insert("GITHUB_TOKEN".to_string(), "ghp-user".to_string());
        redacted_keys(&["GITHUB_TOKEN"]).retain(&mut env);
        assert_eq!(env.keys().collect::<Vec<_>>(), ["GITHUB_TOKEN"]);
    }

    /// Asserted on the output rather than on the enum, which would only restate the `cfg!` above.
    /// What matters is that the syntax is one the platform's shell can run.
    #[test]
    fn the_fallback_emits_syntax_this_platform_can_run() {
        let line = fallback_shell().as_shell().set_env("K", "V");

        if cfg!(windows) {
            // `export K=V` is what a PowerShell session used to be handed.
            assert!(!line.starts_with("export "), "{line}");
            assert!(line.contains("${Env:K}"), "{line}");
        } else {
            assert!(line.starts_with("export "), "{line}");
        }
    }
}
