//! mise's built-in task shell: `shell = "mise"` on a task, in `[task_config]` or as
//! `mise run --shell mise`.
//!
//! The shell is [`deno_task_shell`], the cross-platform subset of POSIX sh that `deno task`
//! runs `package.json` scripts with. It parses `&&`, `||`, `;`, pipes, redirects, `VAR=value`
//! prefixes, `$VAR`, `$(...)` and globs itself, and has its own `rm`, `cp`, `mv`, `mkdir`,
//! `cat`, `echo` and the like, so a task written for `sh` runs on Windows with no bash.
//!
//! mise does not run the script in its own process. The task's shell becomes the mise
//! executable with [`SUBCOMMAND`] and `-c`, and that child process runs the script. The task
//! is then an ordinary child process to the executor: its environment (with the tools on
//! `PATH`), working directory, output handling, redactions, sandbox, timeouts and signals all
//! work as they do for `sh -c`, and commands the shell starts inherit that environment.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;

use deno_task_shell::parser::{
    CommandInner, PipelineInner, Sequence, SequentialList, SimpleCommand, Word,
};
use jdx_err::Result;

use crate::config::Settings;
use crate::env;

/// What a task names as its shell to run under the built-in one.
pub const SHELL_NAME: &str = "mise";

/// The private argument the mise executable is started with to run a script under the
/// built-in shell. `main` checks for it before anything else, so it never reaches the CLI.
pub const SUBCOMMAND: &str = "__builtin-shell";

/// `shell` as given, or, when it names the built-in shell, the command that runs a script
/// under it: the mise executable, [`SUBCOMMAND`] and `-c`, which take the script as the
/// next argument as `sh -c` does.
pub(crate) fn expand(shell: Vec<String>) -> Result<Vec<String>> {
    if !names_builtin_shell(&shell) {
        return Ok(shell);
    }
    Settings::get().ensure_experimental("the built-in task shell")?;
    Ok(vec![
        env::MISE_BIN.to_string_lossy().into_owned(),
        SUBCOMMAND.to_string(),
        "-c".to_string(),
    ])
}

/// Whether a configured shell names the built-in one: `mise`, on its own.
fn names_builtin_shell(shell: &[String]) -> bool {
    matches!(shell, [name] if name == SHELL_NAME)
}

/// Whether `program` with `args` is a shell [`expand`] returned.
pub(crate) fn is_builtin_shell(program: &str, args: &[String]) -> bool {
    args.first().is_some_and(|arg| arg == SUBCOMMAND)
        && (Path::new(program) == env::MISE_BIN.as_path() || env::is_mise_path(Path::new(program)))
}

/// Turn the command [`expand`] gave for inline scripts (program first) into the one for a
/// task file, which the built-in shell reads and runs rather than running its path as a
/// command: the same, without `-c`. Any other shell is left alone.
pub(crate) fn file_args(shell: &mut Vec<String>) {
    if let Some((program, args)) = shell.split_first()
        && is_builtin_shell(program, args)
    {
        shell.truncate(2);
    }
}

/// Run the built-in shell when `args` (the process's own, program name first) start it,
/// returning the exit code. `None` when they do not.
///
/// `-c SCRIPT [ARGS...]` runs `SCRIPT`; `FILE [ARGS...]` runs the contents of `FILE`. Any
/// `ARGS` become arguments of the script's last command, as `mise run` appends a task's
/// arguments to an inline script.
pub fn try_run(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some(SUBCOMMAND) {
        return None;
    }
    Some(match run(&args[2..]) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("mise: {err}");
            1
        }
    })
}

fn run(args: &[String]) -> Result<i32> {
    let (script, forwarded) = match args {
        [flag, script, rest @ ..] if flag == "-c" => (script.clone(), rest),
        [flag] if flag == "-c" => jdx_err::bail!("-c: option requires an argument"),
        [file, rest @ ..] => (
            std::fs::read_to_string(file)
                .map_err(|err| jdx_err::err!("cannot read {file}: {err}"))?,
            rest,
        ),
        [] => jdx_err::bail!("usage: mise {SUBCOMMAND} -c SCRIPT [ARGS...] | FILE [ARGS...]"),
    };
    let list = match deno_task_shell::parser::parse(&script)
        .map_err(|err| err.to_string())
        .and_then(|list| with_args(list, forwarded))
    {
        Ok(list) => list,
        Err(err) => {
            // `sh` exits 2 on a syntax error
            eprintln!("mise: built-in shell cannot run this script: {err}");
            return Ok(2);
        }
    };
    let env_vars: HashMap<OsString, OsString> = std::env::vars_os().collect();
    let cwd = std::env::current_dir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The shell keeps its state in `Rc`s and spawns with `spawn_local`.
    let local = tokio::task::LocalSet::new();
    Ok(runtime.block_on(local.run_until(async move {
        let kill_signal = deno_task_shell::KillSignal::default();
        forward_signals(&kill_signal);
        deno_task_shell::execute(list, env_vars, cwd, HashMap::new(), kill_signal).await
    })))
}

/// `list` with `args` added, each as one quoted word, to the arguments of its last command:
/// the one that ends `a && b | c`, and the one a trailing comment or newline follows.
///
/// They are added to the parsed script, not to its text, so a comment, a trailing `\` or a
/// newline at the end of a file cannot swallow them or make them a command of their own.
fn with_args(
    mut list: SequentialList,
    args: &[String],
) -> std::result::Result<SequentialList, String> {
    if args.is_empty() {
        return Ok(list);
    }
    let words = args.iter().map(|arg| Word::new_string(arg));
    let Some(item) = list.items.last_mut() else {
        return Err("it has no command to pass arguments to".to_string());
    };
    let mut sequence = &mut item.sequence;
    loop {
        match sequence {
            Sequence::BooleanList(list) => sequence = &mut list.next,
            Sequence::ShellVar(var) => {
                // `NAME=value args`, as `sh -c` reads the appended text: a command with
                // `NAME` in its environment
                let var = var.clone();
                *sequence = SimpleCommand {
                    env_vars: vec![var],
                    args: words.collect(),
                }
                .into();
                return Ok(list);
            }
            Sequence::Pipeline(pipeline) => {
                let mut inner = &mut pipeline.inner;
                while let PipelineInner::PipeSequence(pipe) = inner {
                    inner = &mut pipe.next;
                }
                let PipelineInner::Command(command) = inner else {
                    unreachable!("the loop above ends on a command")
                };
                let CommandInner::Simple(simple) = &mut command.inner else {
                    return Err("its last command is a subshell, which takes no arguments".into());
                };
                simple.args.extend(words);
                return Ok(list);
            }
        }
    }
}

/// `args` quoted for the built-in shell, each one a word, separated by spaces.
pub(crate) fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `arg` as one word of the built-in shell, which reads it back unchanged.
///
/// Inside `'...'` the shell takes every character as it is, but it has no `\'` outside quotes
/// (POSIX quoting writes `it's` as `'it'\''s'`), so a `'` is written as `"'"`, a double-quoted
/// single quote, between the single-quoted runs around it: `'it'"'"'s'`.
fn quote(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', r#"'"'"'"#))
}

/// Pass a SIGTERM sent to the shell alone on to the commands it started, which would
/// otherwise keep running after the shell ends.
///
/// Every other signal keeps its default action and ends the shell, as `dash` does. A
/// terminal sends SIGINT, SIGQUIT and SIGHUP to its whole foreground process group, and
/// mise sends any signal to the whole process group it gave the task
/// (`MISE_TASK_PGID_MANAGED`), so those reach the commands without the shell, and passing
/// them on would deliver them twice; a second Ctrl-C makes some programs quit without
/// cleaning up. In a group mise manages, SIGTERM is left alone for the same reason.
#[cfg(unix)]
fn forward_signals(kill_signal: &deno_task_shell::KillSignal) {
    use tokio::signal::unix::{SignalKind, signal};
    if std::env::var_os("MISE_TASK_PGID_MANAGED").is_some() {
        return;
    }
    let Ok(mut stream) = signal(SignalKind::terminate()) else {
        return;
    };
    let kill_signal = kill_signal.clone();
    tokio::task::spawn_local(async move {
        while stream.recv().await.is_some() {
            kill_signal.send(deno_task_shell::SignalKind::SIGTERM);
        }
    });
}

/// On Windows the console sends Ctrl+C to every process attached to it, and the shell puts
/// the commands it starts in a job object that ends them when the shell is killed.
#[cfg(windows)]
fn forward_signals(_kill_signal: &deno_task_shell::KillSignal) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_mise_on_its_own_names_the_builtin_shell() {
        assert!(names_builtin_shell(&sv(&["mise"])));
        assert!(!names_builtin_shell(&sv(&["mise", "-c"])));
        assert!(!names_builtin_shell(&sv(&["bash", "-c"])));
        assert!(!names_builtin_shell(&sv(&["/usr/bin/mise"])));
    }

    #[test]
    fn other_shells_are_left_alone() {
        assert_eq!(expand(sv(&["bash", "-c"])).unwrap(), sv(&["bash", "-c"]));
    }

    #[test]
    fn file_args_drop_the_command_flag() {
        let mise = env::MISE_BIN.to_string_lossy().into_owned();
        let mut shell = sv(&[&mise, SUBCOMMAND, "-c"]);
        file_args(&mut shell);
        assert_eq!(shell, sv(&[&mise, SUBCOMMAND]));
        let mut shell = sv(&["bash", "-c"]);
        file_args(&mut shell);
        assert_eq!(shell, sv(&["bash", "-c"]));
    }

    #[test]
    fn forwarded_args_are_quoted_for_the_shell() {
        assert_eq!(join_args(&[]), "");
        assert_eq!(
            join_args(&sv(&["plain-1.0", "a b", "it's", ""])),
            r#"plain-1.0 'a b' 'it'"'"'s' ''"#
        );
    }

    /// The words of the last command of `script` once `args` are added: the shell's own
    /// parse, as literal text.
    fn last_command_words(script: &str, args: &[String]) -> Vec<String> {
        use deno_task_shell::parser::WordPart;
        let list = with_args(deno_task_shell::parser::parse(script).unwrap(), args).unwrap();
        let mut sequence = &list.items.last().unwrap().sequence;
        while let Sequence::BooleanList(list) = sequence {
            sequence = &list.next;
        }
        let Sequence::Pipeline(pipeline) = sequence else {
            panic!("a pipeline expected")
        };
        let mut inner = &pipeline.inner;
        while let PipelineInner::PipeSequence(pipe) = inner {
            inner = &pipe.next;
        }
        let PipelineInner::Command(command) = inner else {
            panic!("a command expected")
        };
        let CommandInner::Simple(simple) = &command.inner else {
            panic!("a simple command expected")
        };
        fn text(parts: &[WordPart]) -> String {
            parts
                .iter()
                .map(|part| match part {
                    WordPart::Text(text) => text.clone(),
                    WordPart::Quoted(parts) => text(parts),
                    other => panic!("{other:?} is not literal text"),
                })
                .collect()
        }
        simple.args.iter().map(|word| text(word.parts())).collect()
    }

    /// Each argument reaches the last command as one word holding exactly that argument.
    #[test]
    fn forwarded_args_reach_the_last_command_unchanged() {
        let args = sv(&[
            "a b", "it's", "''", "$HOME", "*", "a\\b", "c\"d", "`x`", "~", "{a,b}", "#x", "",
            "x;y", "\\'",
        ]);
        let mut expected = sv(&["echo"]);
        expected.extend(args.iter().cloned());
        assert_eq!(last_command_words("echo", &args), expected);
    }

    /// What ends a file, a newline or a comment, does not take the arguments.
    #[test]
    fn forwarded_args_skip_what_ends_the_file() {
        let args = sv(&["a b"]);
        // a quoted `#` is text, not a comment
        assert_eq!(
            last_command_words("echo 'a#b' \"c #d\" # note\n", &args),
            sv(&["echo", "a#b", "c #d", "a b"])
        );
        for script in ["echo got\n", "echo got # note\n", "echo got\n# footer\n"] {
            assert_eq!(
                last_command_words(script, &args),
                sv(&["echo", "got", "a b"])
            );
        }
        assert_eq!(
            last_command_words("true && echo got | cat -", &args),
            sv(&["cat", "-", "a b"])
        );
    }

    #[test]
    fn forwarded_args_need_a_simple_last_command() {
        let parse = |script| deno_task_shell::parser::parse(script).unwrap();
        assert!(with_args(parse("(echo got)"), &sv(&["x"])).is_err());
        assert!(with_args(parse("(echo got)"), &[]).is_ok());
    }

    #[test]
    fn is_builtin_shell_needs_the_subcommand() {
        let mise = env::MISE_BIN.to_string_lossy().into_owned();
        assert!(is_builtin_shell(&mise, &sv(&[SUBCOMMAND, "-c"])));
        assert!(!is_builtin_shell(&mise, &sv(&["run"])));
        assert!(!is_builtin_shell("sh", &sv(&[SUBCOMMAND, "-c"])));
    }
}
