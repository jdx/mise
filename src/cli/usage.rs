use crate::cli::Cli;
use eyre::Result;

/// Generate a usage CLI spec
///
/// See https://usage.jdx.dev for more information on this specification.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment, hide = true)]
pub(crate) struct Usage {}

fn prepare_task_runner(command: &mut usage::SpecCommand) {
    command.args.clear();
    for flag in &mut command.flags {
        flag.conflicts.retain(|selector| selector != "TASK");
        flag.requires.retain(|selector| selector != "TASK");
        flag.required_if.retain(|selector| selector != "TASK");
        flag.required_unless.retain(|selector| selector != "TASK");
    }
    let mut mount = usage::SpecMount::new("mise tasks --usage".to_string());
    mount.synopsis = Some("[TASK] [ARGS]…".to_string());
    command.mounts.push(mount);
    command.restart_token = Some(":::".to_string());
}

/// Complete a forwarded command line the way a shell does: the command word from the commands on
/// `PATH`, and every word after it from files.
///
/// A completer is named after the argument it completes, and `exec`'s `-c --command <COMMAND>`
/// flag shares that name with the `-- COMMAND` positional, so the flag's `type=command` would
/// otherwise answer for every word of the command line and, being a closed set, offer nothing for
/// `mise x -- ls src/<Tab>`. Declared on the argument, the completer cannot be shadowed.
fn complete_forwarded_commands(cmd: &mut usage::SpecCommand) {
    for arg in &mut cmd.args {
        if arg.name == "COMMAND"
            && arg.var
            && arg.double_dash != usage::SpecDoubleDashChoices::Optional
        {
            let mut complete = usage::SpecComplete::new("command");
            complete.type_ = Some("command_args".to_string());
            arg.complete = Some(complete);
        }
    }
    for sub in cmd.subcommands.values_mut() {
        complete_forwarded_commands(sub);
    }
}

/// Complete the `manager:package` arguments of `bootstrap packages upgrade` and `apply` from
/// `[bootstrap.packages]`.
///
/// Set on these two commands only: `use`, `where` and `deps add` also take a `PACKAGE`, which
/// need not be one the config already declares.
fn complete_configured_packages(cmd: &mut usage::SpecCommand) {
    let Some(packages) = cmd
        .subcommands
        .get_mut("bootstrap")
        .and_then(|bootstrap| bootstrap.subcommands.get_mut("packages"))
    else {
        return;
    };
    for name in ["apply", "upgrade"] {
        let args = packages.subcommands.get_mut(name).into_iter();
        for arg in args.flat_map(|sub| &mut sub.args) {
            let mut complete = usage::SpecComplete::new("package");
            complete.run = Some("mise bootstrap packages status --complete".to_string());
            arg.complete = Some(complete);
        }
    }
}

/// mise's own usage spec, with everything clap cannot express applied.
///
/// Shared with `mise mcp`, which answers "what does this command do" from the
/// same `effect=` data this prints. Two constructions would drift, and the one
/// an agent reads is the one that must not.
pub(super) fn spec() -> usage::Spec {
    {
        let mut spec: usage::Spec = Cli::to_kdl().parse().expect("generated mise usage spec");

        // Enable "naked" task completions: `mise foo` completes like `mise run foo`
        spec.default_subcommand = Some("run".to_string());

        // `run`/`tasks run` redeclare some root globals as their own non-global flags and
        // add shorts the root global lacks (`-r`/`--raw`, `-S`/`--silent`, see
        // `cli::run::Run`). Those flags used to be promoted back to global here so the
        // completion parser would still recognize them before a task name (mise#10069);
        // jdx/usage#738 makes the parser scan across any known flag, global or not, and
        // bind each word to the flag it was read as, so the promotion is no longer needed.
        if let Some(run) = spec.cmd.subcommands.get_mut("run") {
            prepare_task_runner(run);
        }

        if let Some(tasks_run) = spec
            .cmd
            .subcommands
            .get_mut("tasks")
            .and_then(|tasks| tasks.subcommands.get_mut("run"))
        {
            prepare_task_runner(tasks_run);
        }

        // Require usage >= 3.5.7, the release that stops the mounting CLI's flags from
        // being inherited into mounted task commands and keeps scanning for the task
        // across non-global `run` flags (jdx/usage#738). Older `usage` CLIs offer mise's
        // globals after a task name — where they are forwarded to the task and rejected —
        // let a global shadow a same-named task flag, dropping its choices (mise#11282),
        // and fail outright on `mise run --force <task>`. 3.5 was required for the zsh
        // colon completion fixes for task names and insert strings (jdx/usage#666,
        // jdx/usage#670).
        // Declare what each command does to the world. clap cannot express this,
        // so it is applied to the derived spec; see command_effects.
        crate::cli::command_effects::apply(&mut spec);
        complete_forwarded_commands(&mut spec.cmd);
        complete_configured_packages(&mut spec.cmd);

        spec.restamp();

        spec
    }
}

pub(super) fn completion_spec() -> usage::Spec {
    let mut spec = spec();
    let extra: usage::Spec = include_str!("../assets/mise-extra.usage.kdl")
        .parse()
        .expect("mise completion metadata should parse");
    spec.merge(extra);
    spec
}

impl Usage {
    pub(crate) fn run(self) -> Result<()> {
        // 3.6 added `effect=` (jdx/usage#739), 4.0 added it on flags and args
        // (jdx/usage#742), and 6.6 added flags scoped to implicit clauses
        // (jdx/usage#1343). 6.8 added mount synopsis metadata (jdx/usage#1393).
        // 6.11 adds the `logo` node this spec now carries (jdx/usage#1455).
        // Older `usage` CLIs reject the spec outright, so this
        // moves in lockstep with the fields and layouts the spec actually carries.
        let min_version = r#"min_usage_version "6.11""#;
        miseprintln!("{min_version}\n{}", completion_spec().to_string().trim());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn example_descriptions_are_not_shell_input() {
        let spec = super::spec();
        for name in ["prune", "set", "watch", "en", "registry", "reshim"] {
            for example in &spec.cmd.subcommands[name].examples {
                for line in example.code.lines() {
                    assert!(
                        !line.starts_with("rm -rf ")
                            && !line.starts_with("Runs the ")
                            && !line.starts_with("Skip loading ")
                            && !line.starts_with("Enter value for ")
                            && line != "v20.0.0"
                            && line != "core:node"
                            && !line.ends_with("Encryption:"),
                        "{name}: {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn task_mounts_describe_arguments_without_discovery() {
        let spec = super::spec();
        for cmd in [
            &spec.cmd.subcommands["run"],
            &spec.cmd.subcommands["tasks"].subcommands["run"],
        ] {
            assert_eq!(cmd.mounts[0].synopsis.as_deref(), Some("[TASK] [ARGS]…"));
            assert!(cmd.usage.ends_with("[TASK] [ARGS]…"), "{}", cmd.usage);
            let page = usage::docs::markdown::MarkdownRenderer::new(spec.clone())
                .with_link_extension(".html")
                .render_cmd(cmd)
                .unwrap();
            assert!(page.contains("[TASK] [ARGS]…"), "{page}");
        }
    }

    #[test]
    fn command_examples_reach_cli_help_and_markdown() {
        let spec = super::spec();
        let markdown = usage::docs::markdown::MarkdownRenderer::new(spec.clone());
        for name in ["activate", "run", "install", "env", "use"] {
            let cmd = &spec.cmd.subcommands[name];
            assert!(
                !cmd.examples.is_empty(),
                "{name} has no structured examples"
            );
            let help = usage::docs::cli::render_help(&spec, cmd, true);
            assert_eq!(help.matches("Examples:").count(), 1, "{help}");
            let page = markdown.render_cmd(cmd).unwrap();
            assert_eq!(page.matches("## Examples").count(), 1, "{page}");
            for example in &cmd.examples {
                assert!(!example.code.contains("<bold>"));
                assert!(!example.code.contains('\u{1b}'));
                for line in example.code.lines() {
                    assert!(help.contains(line), "{name}: {line}");
                }
                assert!(page.contains(&example.code), "{name}: {}", example.code);
            }
        }
    }

    /// Every command page in `docs/cli` links to the file that implements the
    /// command. The link comes from `source_code_link_template` in
    /// `mise-extra.usage.kdl`, which maps command paths to files by hand, so a
    /// moved or renamed file leaves a link to nothing unless this fails.
    #[test]
    fn source_code_links_point_at_existing_files() {
        const BLOB: &str = "https://github.com/jdx/mise/blob/main/";
        // Read the committed pages, which CI keeps equal to what the template
        // renders: rendering every command here takes seconds.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let docs = root.join("docs/cli");
        // the pages live in the repository, not in the published crate
        if !docs.is_dir() {
            eprintln!("skipping: docs/cli is only in a checkout of the repository");
            return;
        }
        let mut pages = 0;
        let mut missing = vec![];
        for entry in walkdir::WalkDir::new(docs) {
            let entry = entry.unwrap();
            let page = entry.path();
            if page.extension().is_none_or(|ext| ext != "md") {
                continue;
            }
            let name = page.strip_prefix(root).unwrap().display();
            let text = std::fs::read_to_string(page).unwrap();
            let Some(line) = text
                .lines()
                .find(|line| line.starts_with("- **Source code:**"))
            else {
                // The index and the configuration page describe no one command.
                continue;
            };
            pages += 1;
            let href = line
                .rsplit_once("](")
                .and_then(|(_, href)| href.strip_suffix(')'))
                .unwrap_or_else(|| panic!("{name}: unexpected source code line: {line}"));
            let path = href
                .strip_prefix(BLOB)
                .unwrap_or_else(|| panic!("{name}: {href} is not a file on main"));
            if !root.join(path).is_file() {
                missing.push(format!("{name}: {path}"));
            }
        }
        assert!(pages > 100, "only {pages} command pages read");
        assert!(
            missing.is_empty(),
            "source code links to files that do not exist; fix the paths in \
             src/assets/mise-extra.usage.kdl and run `mise run render:usage`:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn command_examples_survive_spec_roundtrip() {
        let spec = super::spec();
        let reparsed: usage::Spec = spec.to_string().parse().unwrap();
        for name in ["activate", "run", "install", "env", "use"] {
            let expected = &spec.cmd.subcommands[name].examples;
            let actual = &reparsed.cmd.subcommands[name].examples;
            assert_eq!(actual.len(), expected.len(), "{name}");
            for (actual, expected) in actual.iter().zip(expected) {
                assert_eq!(actual.code, expected.code, "{name}");
                assert_eq!(actual.header, expected.header, "{name}");
                assert_eq!(actual.help, expected.help, "{name}");
                assert_eq!(actual.lang, expected.lang, "{name}");
            }
        }
    }

    #[test]
    fn command_examples_reach_manpage() {
        let spec = super::spec();
        let manpage = usage::docs::manpage::ManpageRenderer::new(spec.clone())
            .render()
            .unwrap();
        for name in ["activate", "run", "install", "env", "use"] {
            for example in &spec.cmd.subcommands[name].examples {
                let escaped = example.code.replace('\\', "\\\\").replace('-', "\\-");
                assert!(manpage.contains(&escaped), "{name}: {}", example.code);
            }
        }
    }
}
