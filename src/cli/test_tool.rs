use crate::args::ToolArg;
use crate::backend::Backend;
use crate::cmd::cmd;
use crate::config::{Config, Settings, SettingsExt};
use crate::file::display_path;
use crate::registry::{REGISTRY, RegistryTool};
use crate::tera::{contains_template_syntax, get_tera, render_str};
use crate::toolset::{InstallOptions, ToolRequest, ToolRequestSet, ToolVersion, ToolsetBuilder};
use crate::ui::time;
use crate::{dirs, env, file};
use eyre::{Result, bail, eyre};
use mise_util::env_diff::EnvMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::{collections::BTreeSet, sync::Arc};
use tokio::task::JoinSet;

/// Test that a tool installs and runs
///
/// Installs each tool and runs the `test` command from its registry entry
/// (registry/<tool>.toml), checking the output. Use it when adding or changing
/// a registry entry. The minimum release age is ignored so that new releases
/// can be tested right away.
///
/// Warning: before testing, this deletes every installed version of each tested
/// tool, along with its cache and downloads directories, so the test installs
/// from scratch. To keep your installs and caches, run it with throwaway
/// MISE_DATA_DIR and MISE_CACHE_DIR directories.
///
/// An entry's `completions` are checked as well: each command has to print a
/// completion script for each shell it lists.
///
/// Registry tools with neither a `test` entry nor `completions`, or that
/// registry/ marks as unsupported on this OS or platform, are skipped without
/// output, and the command still exits 0. Pass --include-non-defined to run
/// `<tool> --version` for tools with no `test` entry.
#[derive(Debug, Clone, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise test-tool ripgrep"###,
        help = "Reinstall ripgrep and run its registry test"
    ),
    example(
        r###"MISE_DATA_DIR=$(mktemp -d) MISE_CACHE_DIR=$(mktemp -d) mise test-tool --all-config"###,
        help = "Test every tool in the config without touching your installs"
    )
)]
pub(crate) struct TestTool {
    /// Tools to test
    #[usage(required_unless = ["all", "all_config"])]
    pub tools: Option<Vec<ToolArg>>,
    /// Test every registry tool that defines a `test` and supports this OS
    #[usage(long, short, conflicts = "tools", conflicts = "all_config")]
    pub all: bool,
    /// Number of tools to test in parallel (default 4)
    #[usage(long, short, env = "MISE_TEST_TOOL_JOBS", verbatim_doc_comment)]
    pub jobs: Option<usize>,
    /// Test all tools specified in config files
    #[usage(long, conflicts = "tools", conflicts = "all")]
    pub all_config: bool,
    /// Also test registry tools that have no `test` entry by running `<tool> --version`
    ///
    /// These always report a failure that shows the output, for use when writing
    /// a test.
    #[usage(long)]
    pub include_non_defined: bool,
    /// Connect the install commands' stdin, stdout, and stderr to the terminal
    ///
    /// Implies `--jobs=1`.
    #[usage(long, overrides = "jobs")]
    pub raw: bool,
}

impl TestTool {
    pub(crate) async fn run(self) -> Result<()> {
        // Registry validation must exercise new releases immediately, including
        // the first release supported by a newly added backend.
        Settings::override_with(|s| s.minimum_release_age = Some("0".to_string()))?;
        let mut errored = vec![];
        self.github_summary(vec![
            "Tool".to_string(),
            "Duration".to_string(),
            "Status".to_string(),
        ])?;
        self.github_summary(vec![
            "---".to_string(),
            "---".to_string(),
            "---".to_string(),
        ])?;
        let mut config = Config::get().await?;

        let target_tools = self.get_target_tools(&config).await?;
        let mut targets = vec![];
        for (i, (tool, rt)) in target_tools.into_iter().enumerate() {
            let configured = configured_platform_support(&config, &tool, rt);
            if !should_test_registry_tool(rt, configured) {
                continue;
            }
            if *env::TEST_TRANCHE_COUNT > 0 && (i % *env::TEST_TRANCHE_COUNT) != *env::TEST_TRANCHE
            {
                continue;
            }
            let (cmd, expected, tools) = if let Some(test) = rt.test.as_ref() {
                (
                    Some(test.cmd.to_string()),
                    test.expected.to_string(),
                    test.tools.iter().map(|tool| tool.to_string()).collect(),
                )
            } else if self.include_non_defined {
                (
                    Some(format!("{} --version", tool.short)),
                    "__TODO__".to_string(),
                    vec![],
                )
            } else if !rt.completions.is_empty() {
                // No `test` to run, but the completion commands still have to work.
                (None, String::new(), vec![])
            } else {
                continue;
            };
            targets.push(TestToolTarget {
                index: targets.len(),
                tool,
                cmd,
                expected,
                tools,
            });
        }

        if self.run_in_process(targets.len()) {
            let mut cleaned_any = false;
            for target in &targets {
                cleaned_any |= self.clean(&target.tool)?;
            }
            if cleaned_any {
                config = Config::reset().await?;
            }
        }

        let results = self.test_targets(config, targets).await?;
        for result in results {
            if !result.output.is_empty() {
                miseprintln!("{}", result.output);
            }
            if let Some(err) = result.error {
                if !result.status_logged {
                    error!("{}: {}", result.tool, err);
                }
                errored.push(result.tool.clone());
                self.github_summary(vec![
                    result.tool,
                    time::format_duration(result.duration).to_string(),
                    ":x:".to_string(),
                ])?;
            } else {
                if !result.status_logged {
                    info!("{}: OK", result.tool);
                }
                self.github_summary(vec![
                    result.tool,
                    time::format_duration(result.duration).to_string(),
                    ":white_check_mark:".to_string(),
                ])?;
            };
        }
        if let Ok(github_summary) = env::var("GITHUB_STEP_SUMMARY") {
            let mut content: String = "\n".into();
            if !errored.is_empty() {
                content.push_str(&format!("**Failed Tools**: {}\n", errored.join(", ")));
            }
            file::append(github_summary, content)?;
        }
        if !errored.is_empty() {
            bail!("tools failed: {}", errored.join(", "));
        }
        Ok(())
    }

    async fn test_targets(
        &self,
        config: Arc<Config>,
        targets: Vec<TestToolTarget>,
    ) -> Result<Vec<TestToolResult>> {
        if self.run_in_process(targets.len()) {
            let mut results = vec![];
            for target in targets {
                let tool = target.tool.short.clone();
                let start = std::time::Instant::now();
                let result = match self
                    .test(
                        &config,
                        &target.tool,
                        target.cmd.as_deref(),
                        &target.expected,
                        &target.tools,
                    )
                    .await
                {
                    Ok(output) => TestToolResult {
                        index: target.index,
                        tool,
                        duration: start.elapsed(),
                        output,
                        error: None,
                        status_logged: false,
                    },
                    Err(err) => TestToolResult {
                        index: target.index,
                        tool,
                        duration: start.elapsed(),
                        output: String::new(),
                        error: Some(format!("{err:?}")),
                        status_logged: false,
                    },
                };
                results.push(result);
            }
            return Ok(results);
        }

        let jobs = self.jobs();
        let mut jset = JoinSet::new();
        let mut results = targets.iter().map(|_| None).collect::<Vec<_>>();

        for target in targets {
            while jset.len() >= jobs {
                Self::collect_child_result(&mut jset, &mut results).await?;
            }
            let this = self.clone();
            jset.spawn(async move {
                tokio::task::spawn_blocking(move || this.test_child(target))
                    .await
                    .map_err(|err| eyre!("task panicked: {err}"))?
            });
        }

        while !jset.is_empty() {
            Self::collect_child_result(&mut jset, &mut results).await?;
        }

        Ok(results.into_iter().flatten().collect())
    }

    async fn collect_child_result(
        jset: &mut JoinSet<Result<TestToolResult>>,
        results: &mut [Option<TestToolResult>],
    ) -> Result<()> {
        if let Some(result) = jset.join_next().await {
            let result = result??;
            let index = result.index;
            results[index] = Some(result);
        }
        Ok(())
    }

    fn test_child(&self, target: TestToolTarget) -> Result<TestToolResult> {
        let start = std::time::Instant::now();
        let exe = std::env::current_exe()?;
        let mut args = vec![
            "test-tool".to_string(),
            "--jobs=1".to_string(),
            target.tool.to_string(),
        ];
        if self.include_non_defined {
            args.insert(1, "--include-non-defined".to_string());
        }

        let res = cmd(exe, args)
            .env_remove("GITHUB_STEP_SUMMARY")
            .env_remove("TEST_TRANCHE")
            .env_remove("TEST_TRANCHE_COUNT")
            .stderr_to_stdout()
            .stdout_capture()
            .unchecked()
            .run()?;
        let output = String::from_utf8(res.stdout)?.trim_end().to_string();
        let error = match res.status.code() {
            Some(0) => None,
            Some(code) => Some(format!("command failed: exit code {code}")),
            None => Some("command failed: terminated by signal".to_string()),
        };
        Ok(TestToolResult {
            index: target.index,
            tool: target.tool.short,
            duration: start.elapsed(),
            output,
            error,
            status_logged: true,
        })
    }

    async fn get_target_tools(
        &self,
        config: &Arc<Config>,
    ) -> Result<Vec<(ToolArg, &RegistryTool)>> {
        if let Some(tools) = &self.tools {
            let mut targets = Vec::new();
            let mut not_found = Vec::new();
            for tool_arg in tools {
                if let Some(rt) = REGISTRY.get(tool_arg.short.as_str()) {
                    targets.push((tool_arg.clone(), rt));
                } else {
                    not_found.push(tool_arg.short.clone());
                }
            }
            if !not_found.is_empty() {
                bail!("tools not found: {}", not_found.join(", "));
            }
            Ok(targets)
        } else if self.all {
            REGISTRY
                .iter()
                .filter(|(short, rt)| rt.short == *short) // Filter out aliases
                .map(|(short, rt)| short.parse().map(|s| (s, rt)))
                .collect()
        } else if self.all_config {
            let ts = ToolsetBuilder::new().build(config).await?;
            let config_tools = ts
                .versions
                .keys()
                .map(|t| t.short.clone())
                .collect::<BTreeSet<_>>();
            let mut targets = Vec::new();
            for tool in config_tools {
                if let Some(rt) = REGISTRY.get(tool.as_str()) {
                    targets.push((tool.parse()?, rt));
                }
            }
            Ok(targets)
        } else {
            unreachable!()
        }
    }

    fn github_summary(&self, parts: Vec<String>) -> Result<()> {
        if let Ok(github_summary) = env::var("GITHUB_STEP_SUMMARY") {
            file::append(github_summary, format!("| {} |\n", parts.join(" | ")))?;
        }
        Ok(())
    }

    fn jobs(&self) -> usize {
        if self.raw {
            1
        } else {
            crate::jobs::resolve(4, self.jobs)
        }
    }

    fn run_in_process(&self, target_count: usize) -> bool {
        self.jobs() == 1 || target_count <= 1
    }

    fn clean(&self, tool: &ToolArg) -> Result<bool> {
        // First, clean all backend data by removing directories
        let pr = crate::ui::multi_progress_report::MultiProgressReport::get()
            .add(&format!("cleaning {}", tool.short));

        let mut cleaned_any = false;

        // Remove entire installs directory for this tool
        if tool.ba.installs_path().exists() {
            info!(
                "Removing installs directory: {}",
                tool.ba.installs_path().display()
            );
            file::remove_all(tool.ba.installs_path())?;
            cleaned_any = true;
        }

        // Clear cache directory (contains metadata)
        if tool.ba.cache_path().exists() {
            info!(
                "Removing cache directory: {}",
                tool.ba.cache_path().display()
            );
            file::remove_all(tool.ba.cache_path())?;
            cleaned_any = true;
        }

        // Clear downloads directory
        if tool.ba.downloads_path().exists() {
            info!(
                "Removing downloads directory: {}",
                tool.ba.downloads_path().display()
            );
            file::remove_all(tool.ba.downloads_path())?;
            cleaned_any = true;
        }

        pr.finish();
        Ok(cleaned_any)
    }

    async fn test(
        &self,
        config: &Arc<Config>,
        tool: &ToolArg,
        cmd: Option<&str>,
        expected: &str,
        test_tools: &[String],
    ) -> Result<String> {
        let mut config = config.clone();
        let extra_tools = test_tools
            .iter()
            .map(|tool| tool.parse())
            .collect::<Result<Vec<ToolArg>>>()?;
        let mut args = vec![tool.clone()];
        // A test that names a dependency itself (e.g. `python@3.14`) picks its version;
        // adding the unpinned dependency as well would install `latest` next to it.
        args.extend(
            tool.ba
                .backend()?
                .get_all_dependencies(false)?
                .into_iter()
                .filter(|ba| !extra_tools.iter().any(|extra| *extra.ba == *ba))
                .map(|ba| ba.to_string().parse())
                .collect::<Result<Vec<ToolArg>>>()?,
        );
        args.extend(extra_tools);
        let mut ts = ToolsetBuilder::new()
            .with_args(&args)
            .with_default_to_latest(true)
            .build(&config)
            .await?;
        // Backend dependency environments are resolved from Config. Make the
        // synthetic toolset used by test-tool visible there so runtime-backed
        // tools can use dependencies that were added only for the test.
        let mut test_tools = ToolRequestSet::new();
        for (_, version) in ts.list_current_versions() {
            let source = version.request.source().clone();
            let mut request = ToolRequest::new(
                version.request.ba().clone(),
                &version.version,
                source.clone(),
            )?;
            request.set_options(version.request.options());
            test_tools.add_version(request, &source);
        }
        config = config.with_tool_request_set(test_tools);
        let opts = InstallOptions {
            missing_args_only: false,
            jobs: self.jobs,
            raw: self.raw,
            ..Default::default()
        };
        let (_, missing) = ts.install_missing_versions(&mut config, &opts).await?;
        ts.notify_missing_versions(missing);
        let tv = require_resolved_version(
            ts.versions
                .get(tool.ba.as_ref())
                .and_then(|tvl| tvl.versions.first())
                .cloned(),
            tool,
        )?;
        let backend = tv.backend()?;
        let env = ts.env_with_path(&config).await?;
        let stdout = match cmd {
            Some(cmd) => {
                self.run_test_command(&config, &backend, &tv, &env, cmd, expected)
                    .await?
            }
            None => String::new(),
        };
        // The entry's `completions` are commands mise runs for users of the tool, so each
        // has to print a completion script for every shell it claims.
        for line in crate::tool_completions::check_registry(&config, &backend, &tv, &env).await? {
            info!("$ {line}");
        }
        Ok(stdout.trim_end().to_string())
    }

    /// Runs `cmd`, the `test` command of the registry entry of `tv`'s tool, and returns
    /// its output, which has to contain `expected`.
    async fn run_test_command(
        &self,
        config: &Arc<Config>,
        backend: &Arc<dyn Backend>,
        tv: &ToolVersion,
        env: &EnvMap,
        cmd: &str,
        expected: &str,
    ) -> Result<String> {
        let mut which_parts = cmd.split_whitespace().collect::<Vec<_>>();
        let cmd = which_parts.remove(0);
        let mut which_cmd = backend
            .which(config, tv, cmd)
            .await?
            .unwrap_or(PathBuf::from(cmd));
        if cfg!(windows) && which_cmd == Path::new("which") {
            which_cmd = PathBuf::from("where");
        }
        let cmd = format!("{} {}", which_cmd.display(), which_parts.join(" "));
        info!("$ {cmd}");
        let mut cmd = if cfg!(windows) {
            cmd!("cmd", "/C", cmd)
        } else {
            cmd!("sh", "-c", cmd)
        };
        cmd = cmd.stderr_to_stdout().stdout_capture();
        for (k, v) in env.iter() {
            cmd = cmd.env(k, v);
        }
        let res = cmd.unchecked().run()?;
        match res.status.code() {
            Some(0) => {}
            Some(code) => {
                if code == 127 {
                    // Show captured stdout (which may include stderr via 2>&1)
                    // to help diagnose dynamic linker or missing library errors
                    if let Ok(stdout) = String::from_utf8(res.stdout.clone()) {
                        let stdout = stdout.trim();
                        if !stdout.is_empty() {
                            info!("command output:\n{stdout}");
                        }
                    }
                    let bin_dirs = backend.list_bin_paths(config, tv).await?;
                    for bin_dir in &bin_dirs {
                        let bins = file::ls(bin_dir)?
                            .into_iter()
                            .filter(|p| file::is_executable(p))
                            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
                            .collect::<Vec<_>>();
                        info!(
                            "available bins in {}\n{}",
                            display_path(bin_dir),
                            bins.join("\n")
                        );
                    }
                }
                return Err(eyre!("command failed: exit code {}", code));
            }
            None => return Err(eyre!("command failed: terminated by signal")),
        }
        let expected = if contains_template_syntax(expected) {
            let mut ctx = config.tera_ctx.clone();
            ctx.insert("version", tv.display_version());
            let mut tera = get_tera(dirs::CWD.as_ref().map(|d| d.as_path()));
            render_str(&mut tera, expected, &ctx)?
        } else {
            expected.to_string()
        };
        let stdout = String::from_utf8(res.stdout)?;
        let clean_stdout = console::strip_ansi_codes(&stdout);
        if !clean_stdout.contains(&expected) {
            return Err(eyre!(
                "expected output not found: {expected}, got: {clean_stdout}"
            ));
        }
        Ok(stdout)
    }
}

fn require_resolved_version<T>(version: Option<T>, tool: impl Display) -> Result<T> {
    version.ok_or_else(|| eyre!("no versions found for {tool}"))
}

/// Whether the backend that config or the environment gives `tool` serves
/// this OS and platform, or `None` when `tool` stays on the backends and OS limit of
/// `rt`, its registry entry. An alias to another registry tool goes by that tool's
/// platforms; a backend override or plugin URL replaces the entry's backends, so
/// only the OS limit that an install applies counts. An alias that sets only `os`
/// replaces that limit and keeps `rt`'s backends, which still have to serve this
/// platform.
fn configured_platform_support(config: &Config, tool: &ToolArg, rt: &RegistryTool) -> Option<bool> {
    if let Some(target) = tool
        .ba
        .aliased_registry_short()
        .and_then(|name| REGISTRY.get(name.as_str()))
    {
        return Some(tool.ba.is_os_supported() && target.is_supported_platform());
    }
    let configured = |short: &str| {
        config
            .all_aliases
            .get(short)
            .is_some_and(|a| a.backend.is_some())
            || config.repo_urls.contains_key(short)
    };
    // `tool.short` is already normalized the way backend resolution reads it
    // (`nodejs` is `node`), and an installed plugin takes precedence over the
    // registry's backends just as it does at install time.
    if tool.ba.has_env_backend_override()
        || configured(&tool.short)
        || crate::args::plugin_overrides_registry(&tool.short)
    {
        return Some(tool.ba.is_os_supported());
    }
    (tool.ba.alias_metadata().os.is_some())
        .then(|| tool.ba.is_os_supported() && rt.is_supported_platform())
}

/// `configured` is what [`configured_platform_support`] found; without it the
/// registry tool's own OS and platform limits decide.
fn should_test_registry_tool(tool: &RegistryTool, configured: Option<bool>) -> bool {
    configured.unwrap_or_else(|| tool.is_supported_os() && tool.is_supported_platform())
}

struct TestToolTarget {
    index: usize,
    tool: ToolArg,
    /// The entry's `test` command, or `None` for an entry that has only `completions`
    /// to check.
    cmd: Option<String>,
    expected: String,
    tools: Vec<String>,
}

struct TestToolResult {
    index: usize,
    tool: String,
    duration: std::time::Duration,
    output: String,
    error: Option<String>,
    status_logged: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_tool_version_is_an_error() {
        let err = require_resolved_version::<()>(None, "example").unwrap_err();

        assert_eq!(err.to_string(), "no versions found for example");
    }

    #[test]
    fn unsupported_os_registry_tool_is_skipped() {
        let tool = REGISTRY.get("figma-export").unwrap();

        assert_eq!(
            should_test_registry_tool(tool, None),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn registry_tool_without_a_backend_for_this_platform_is_skipped() {
        // blaze lists linux and macos, but publishes arm64 builds only.
        let tool = REGISTRY.get("blaze").unwrap();
        let arm64 = cfg!(target_arch = "aarch64");
        let os = cfg!(any(target_os = "linux", target_os = "macos"));

        assert_eq!(should_test_registry_tool(tool, None), os && arm64);
        // A backend configured for blaze replaces the registry's platforms.
        assert!(should_test_registry_tool(tool, Some(true)));
        assert!(!should_test_registry_tool(tool, Some(false)));
    }
}
