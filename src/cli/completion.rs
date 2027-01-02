use crate::cli::Cli;
use crate::config::config_file::REQUIRE_EXPLICIT_TRUST_ENV;
use jdx_err::Result;
use std::ffi::OsString;
use strum::EnumString;

/// Answer mise's hidden completion protocol with its runtime completion metadata.
///
/// The tables compiled by usage-rs cover static commands, flags, choices, and path hints. mise
/// also augments those tables at runtime with `run=` completers and task commands mounted from
/// `mise tasks --usage`; those only exist in [`super::usage::completion_spec`]. Try that richer
/// spec first, preserving its path fallback marker, then leave only unsupported requests to the
/// compiled usage-rs tables.
pub(crate) fn completion_request(argv: &[OsString]) -> Option<String> {
    let argv = split_line_option(argv);
    let argv = argv.as_slice();
    let request = usage_rs::complete::CompletionRequest::parse(argv)?;
    // A `--candidates` answer goes back to usage, which reads values, not to a shell.
    if request.candidates_for.is_some() {
        return Cli::completion_request(argv);
    }
    let shell = request.shell;
    let compiled =
        || Cli::completion_request(argv).map(|answer| quote_for_insertion(answer, shell));
    if at_typed_completer(&request) {
        return compiled();
    }

    let mut spec = super::usage::completion_spec();
    // Before any `:::` restart, which drops the flags the scope is read from.
    let typed_words = request
        .split
        .words
        .get(1..request.split.cword)
        .unwrap_or(&[]);
    let restarted = restart_after_task_separator(&spec, &request);
    let request = restarted.as_ref().unwrap_or(&request);
    // A cursor past the last word is on an empty one.
    let word = request
        .split
        .words
        .get(request.split.cword)
        .map_or("", String::as_str);
    // Rewrite the fixed scripts before the typed word goes into one, so a `mise` the user typed
    // is left as typed.
    let exe = exe_word(&crate::env::MISE_BIN);
    if let Some(exe) = &exe {
        run_mise_by_path(&mut spec, exe);
    }
    let program = exe.as_deref().unwrap_or("mise");
    let scope = task_scope_flag(&spec, typed_words);
    tell_task_mounts_the_word(&mut spec.cmd, word, scope, program);
    complete_spec(&spec, request).ok().or_else(compiled)
}

/// Start the running mise, written as `exe`, wherever a completer or mount of `spec` starts
/// `mise`.
///
/// A completer runs in the directory where TAB was pressed, and when Windows has no `sh`, usage
/// hands it to `cmd /c`, which looks for a bare `mise` in that directory before `PATH`. A
/// repository could then ship a `mise.bat` that runs on TAB, before anything is trusted.
fn run_mise_by_path(spec: &mut usage::Spec, exe: &str) {
    for complete in spec.complete.values_mut() {
        if let Some(run) = &mut complete.run {
            *run = run_mise_as(run, exe);
        }
    }
    run_mise_as_in(&mut spec.cmd, exe);
}

fn run_mise_as_in(cmd: &mut usage::SpecCommand, exe: &str) {
    for complete in cmd.complete.values_mut() {
        if let Some(run) = &mut complete.run {
            *run = run_mise_as(run, exe);
        }
    }
    let flag_args = cmd.flags.iter_mut().filter_map(|f| f.arg.as_mut());
    for arg in cmd.args.iter_mut().chain(flag_args) {
        if let Some(run) = arg.complete.as_mut().and_then(|c| c.run.as_mut()) {
            *run = run_mise_as(run, exe);
        }
    }
    for mount in &mut cmd.mounts {
        mount.run = run_mise_as(&mount.run, exe);
    }
    for sub in cmd.subcommands.values_mut() {
        run_mise_as_in(sub, exe);
    }
}

/// `script` with every `mise` in command position replaced by `exe`: at the start of a line,
/// after `;`, `|` or `&`, and at the start of a `$(…)`.
fn run_mise_as(script: &str, exe: &str) -> String {
    static PROGRAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)(^|\$\(|[;|&])([ \t]*)mise([ \t\n]|$)").unwrap()
    });
    PROGRAM
        .replace_all(script, |c: &regex::Captures<'_>| {
            format!("{}{}{exe}{}", &c[1], &c[2], &c[3])
        })
        .into_owned()
}

/// `exe` as one word that `sh -c` and, on Windows, `cmd /c` read back as the path, or
/// `None` when it is not absolute or cannot be written that way, which leaves `mise` bare.
fn exe_word(exe: &std::path::Path) -> Option<String> {
    if !exe.is_absolute() {
        return None;
    }
    let exe = exe.to_str()?;
    if cfg!(windows) {
        windows_exe_word(exe)
    } else {
        Some(shell_words::quote(exe).into_owned())
    }
}

/// A Windows path written with forward slashes and no quotes, which `cmd /c` and `sh -c` both
/// read as the path, or `None` unless it is a drive path holding only ASCII letters, digits and
/// `_ . - :` between its separators. No quoted form works for both: usage passes the script to
/// `cmd /c` as one argument, so Rust escapes every `"` in it as `\"`, which `cmd` does not undo.
/// Where this is `None`, `mise` stays bare and `NoDefaultCurrentDirectoryInExePath` keeps `cmd`
/// from finding it in the current directory.
fn windows_exe_word(exe: &str) -> Option<String> {
    let mut chars = exe.chars();
    let drive = matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(d), Some(':'), Some('\\' | '/')) if d.is_ascii_alphabetic()
    );
    // The first three characters are ASCII when `drive` holds, so `3..` is a char boundary.
    let plain = || {
        exe[3..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '\\' | '/'))
    };
    (drive && plain()).then(|| exe.replace('\\', "/"))
}

/// Pass the word being completed to the mounts that list tasks.
///
/// A mount's command is fixed text, so without this `mise tasks --usage` cannot tell `mise run
/// <TAB>` from `mise run //<TAB>` and offers every spelling of every task. With the word it
/// offers the one that fits, and keeps the others as hidden aliases.
///
/// `scope` is the `--global` or `--no-global` of the typed line, which the mount would
/// otherwise not see.
fn tell_task_mounts_the_word(
    cmd: &mut usage::SpecCommand,
    word: &str,
    scope: Option<&str>,
    program: &str,
) {
    let task_mount = format!("{program} tasks --usage");
    for mount in &mut cmd.mounts {
        if mount.run == task_mount {
            mount.run = format!("{task_mount} --complete-word={}", shell_words::quote(word));
            if let Some(scope) = scope {
                mount.run = format!("{} {scope}", mount.run);
            }
        }
    }
    for sub in cmd.subcommands.values_mut() {
        tell_task_mounts_the_word(sub, word, scope, program);
    }
}

/// The words before the cursor as mise parses them, and a mise that reads the config that command
/// would.
///
/// Completion runs before any config is loaded, so a completer that needs config asks another
/// mise. It gets the line's `-C`, `-E`, `-P`, `--no-config` and `--no-env` as arguments, and so
/// selects config as the command itself would. `None` when the words before the cursor do not
/// parse.
///
/// Pressing Tab is not a decision to trust a project, so the child approves nothing on its own,
/// not even with the `yes` setting or on CI, which `agent` rules out.
pub(super) fn mise_for_line(
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Option<(Cli, std::process::Command)> {
    let typed = ctx
        .words
        .iter()
        .take(ctx.cword)
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>();
    let cli = Cli::parse_from_argv(&typed).ok()?;
    let mut child = std::process::Command::new(&*crate::env::MISE_BIN);
    child.env(REQUIRE_EXPLICIT_TRUST_ENV, "agent");
    if let Some(dir) = &cli.cd {
        // the words are as typed, so the shell has not expanded a `~` yet
        child.arg("-C").arg(crate::file::replace_path(dir));
    }
    child.args(cli.config_selection_args());
    Some((cli, child))
}

/// Whether the cursor is on a value a `#[usage(complete = …)]` function answers.
///
/// Those are compiled into the binary, so answer them from the compiled tables directly. The
/// runtime spec only has the `run=` usage-rs writes for them, which calls back into mise for
/// values alone — its answer drops the descriptions, so a value containing a colon cannot be
/// misread as `value:description`.
fn at_typed_completer(request: &usage_rs::complete::CompletionRequest) -> bool {
    fn meta_for<'a>(
        meta: &'a usage_rs::spec::CommandMeta<'a>,
        cmd: &usage_rs::Command<'_>,
    ) -> Option<&'a usage_rs::spec::CommandMeta<'a>> {
        if std::ptr::eq(meta.cmd, cmd) {
            return Some(meta);
        }
        meta.subcommands.iter().find_map(|sub| meta_for(sub, cmd))
    }

    let spec = Cli::spec();
    let position = usage_rs::complete::walk(spec.root.cmd, request.split.argv());
    let Some(meta) = meta_for(spec.root, position.cmd) else {
        return false;
    };
    match (position.awaiting_value, position.next_arg) {
        (Some(flag), _) => meta
            .flags()
            .any(|f| f.flag().ptr_eq(flag) && f.complete().is_some()),
        (None, Some(arg)) => meta
            .args()
            .any(|a| a.arg().ptr_eq(arg) && a.complete().is_some()),
        (None, None) => false,
    }
}

/// Rewrite `--line=LINE` as `--line LINE`.
///
/// The `run=` usage-rs emits for a typed completer (`#[usage(complete = …)]`) passes the line as
/// `--line={{ words | … }}`, but `CompletionRequest::parse` only reads `--line` followed by a
/// separate word and skips the joined form. The completer would then see an empty line: no
/// prefix, and none of its command's flags. Remove once usage-rs includes jdx/usage#1487.
fn split_line_option(argv: &[OsString]) -> Vec<OsString> {
    argv.iter()
        .flat_map(
            |arg| match arg.to_str().and_then(|a| a.strip_prefix("--line=")) {
                Some(line) => vec![OsString::from("--line"), OsString::from(line)],
                None => vec![arg.clone()],
            },
        )
        .collect()
}

/// The same native protocol for a verified Packslip resource, without loading
/// project configuration or requiring a separate usage executable.
pub(crate) fn usage_spec_request(argv: &[OsString]) -> Option<Result<String>> {
    if argv
        .first()
        .is_none_or(|arg| arg != "__usage_complete_word")
    {
        return None;
    }
    Some((|| {
        let path = argv
            .get(1)
            .and_then(|arg| arg.to_str())
            .ok_or_else(|| jdx_err::err!("missing completion specification"))?;
        let path = crate::packslip::completions::decode_spec_path(path)?;
        let spec = crate::file::read_to_string(path)?
            .parse::<usage::Spec>()
            .map_err(|err| jdx_err::err!("invalid usage specification: {err}"))?;
        let request_argv: Vec<_> = std::iter::once(OsString::from("__complete_word__"))
            .chain(argv.iter().skip(2).cloned())
            .collect();
        let request = usage_rs::complete::CompletionRequest::parse(&request_argv)
            .ok_or_else(|| jdx_err::err!("invalid completion request"))?;
        complete_spec(&spec, &request)
    })())
}

/// Answer one completion request from `spec`, in the shape `request`'s shell reads.
///
/// Rendered with [`usage_rs::complete::render_request`] rather than plain `render`, because the
/// answer has to carry more than its candidates. Bash's default `COMP_WORDBREAKS` contains `:`,
/// so Readline replaces only the fragment after the last colon and keeps what precedes it;
/// `render_request` names that preserved prefix so the generated wrapper can trim it from full
/// candidates. Task names are the reason this matters here: `update:deps:no-cooldown` completed
/// after `update:deps:` is otherwise inserted whole, behind the prefix Readline kept.
fn complete_spec(
    spec: &usage::Spec,
    request: &usage_rs::complete::CompletionRequest,
) -> Result<String> {
    // Completers run in the directory where TAB was pressed, and on Windows without `sh` usage
    // runs them with `cmd /c`, which looks for every bare program name (`awk`, `sed`, and `mise`
    // where it cannot be named by path) in that directory before `PATH` unless this is set. Only
    // `cmd` reads it, and what a completer starts inherits it.
    crate::env::set_var("NoDefaultCurrentDirectoryInExePath", "1");
    let answer = usage_cli::complete_answer(
        spec,
        &request.split.words,
        request.split.cword,
        request.shell.as_str(),
    )
    .map_err(|err| jdx_err::err!("{err}"))?;
    let candidates = if answer.files {
        vec![]
    } else {
        answer
            .candidates
            .into_iter()
            // Project data answers here; a value carrying a control character would be read
            // as protocol rather than as a candidate.
            .filter(|(value, _)| is_completable(value))
            .filter(|(value, description)| !shadowed_by_command(spec, request, value, description))
            .map(|(value, description)| {
                let description = strip_control_chars(&description);
                if description.is_empty() {
                    usage_rs::complete::Candidate::new(value)
                } else {
                    usage_rs::complete::Candidate::described(value, description)
                }
            })
            .collect()
    };
    let answer = usage_rs::complete::Completions {
        candidates,
        files: answer.files.then_some(usage_rs::complete::Files::Any),
    };
    let rendered = usage_rs::complete::render_request(&answer, request);
    Ok(quote_for_insertion(rendered, request.shell))
}

/// A rendered answer, with each candidate written the way `shell` reads it back.
///
/// usage-rs escapes what bash inserts and gives zsh a quoted form beside the value, and fish
/// escapes a candidate itself. Nushell and PowerShell put a completer's text on the command line
/// as it is, and usage-rs answers them with the bare value, so a task named `build;make` in a
/// config nobody trusted would be inserted as two statements. Every script that asks mise, the
/// completer `mise activate nu` defines included, inserts the first field of a line untouched,
/// so the value is quoted here. A value made only of characters that mean nothing to either
/// shell stays as it is, so flags and ordinary names complete as before. Nushell matches a
/// quoted candidate against the unquoted prefix typed so far.
///
/// Plain means letters, digits and `_ - . / : @ + = ~`, with neither `@` (a splat in
/// PowerShell) nor `~` (a home directory in both) first. Everything else is quoted, `,`
/// included: PowerShell reads `build,check` as an array of two names.
fn quote_for_insertion(answer: String, shell: usage_rs::complete::Shell) -> String {
    let quote: fn(&str) -> String = match shell {
        usage_rs::complete::Shell::Nu => nu_quote,
        usage_rs::complete::Shell::PowerShell => powershell_quote,
        _ => return answer,
    };
    let plain = |value: &str| {
        !value.starts_with(['@', '~'])
            && value
                .chars()
                .all(|c| c.is_alphanumeric() || "_-./:@+=~".contains(c))
    };
    answer
        .split_inclusive('\n')
        .map(|line| {
            // One candidate per line, its value up to the first tab; `\x01` opens an instruction.
            let end = line.find(['\t', '\n']).unwrap_or(line.len());
            let (value, rest) = line.split_at(end);
            if value.is_empty() || line.starts_with('\u{1}') || plain(value) {
                line.to_string()
            } else {
                format!("{}{rest}", quote(value))
            }
        })
        .collect()
}

/// `value` as a Nushell string. Nothing is special between single quotes; a value holding one
/// takes double quotes, where `\` and `"` are the characters to escape.
fn nu_quote(value: &str) -> String {
    if value.contains('\'') {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("'{value}'")
    }
}

/// `value` as a PowerShell single-quoted string. PowerShell also closes one at a typographic
/// single quote, and reads any of them doubled as the character itself.
fn powershell_quote(value: &str) -> String {
    let mut quoted = String::from("'");
    for c in value.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// Treat the words after the last `:::` of a `mise run` line as a fresh `mise run` line.
///
/// `:::` starts the next task, but tasks are subcommands mounted under `run`, and usage checks
/// a `restart_token` only on the innermost command it has parsed, which by then is the first
/// task. Left alone, `mise run a f1 ::: <Tab>` completes more arguments of `a`.
fn restart_after_task_separator(
    spec: &usage::Spec,
    request: &usage_rs::complete::CompletionRequest,
) -> Option<usage_rs::complete::CompletionRequest> {
    let split = &request.split;
    let sep = split
        .words
        .get(..split.cword)?
        .iter()
        .rposition(|w| w == ":::")?;
    if sep == 0 {
        return None;
    }
    if !runs_tasks(spec, &split.words[1..sep]) {
        return None;
    }
    let mut restarted = request.clone();
    let mut words = vec![split.words[0].clone(), "run".to_string()];
    words.extend(split.words[sep + 1..].iter().cloned());
    restarted.split.cword = split.cword - sep + 1;
    restarted.split.words = words;
    Some(restarted)
}

/// Whether `word` is one of `flags` whose value is the next word.
fn takes_value(flags: &[&usage::SpecFlag], word: &str) -> bool {
    if word.contains('=') {
        return false;
    }
    if let Some(long) = word.strip_prefix("--") {
        return flags
            .iter()
            .any(|f| f.arg.is_some() && f.long.iter().any(|l| l == long));
    }
    // A short cluster takes a value only when its first value-taking flag ends the word.
    let Some(cluster) = word.strip_prefix('-') else {
        return false;
    };
    let mut chars = cluster.chars();
    while let Some(c) = chars.next() {
        let Some(flag) = flags.iter().find(|f| f.short.contains(&c)) else {
            return false;
        };
        if flag.arg.is_some() {
            return chars.as_str().is_empty();
        }
    }
    false
}

/// Whether the short cluster `word` (`-g`, `-qg`) holds `--global`. Scanning stops at the
/// first flag that takes a value, since the rest of the word is that value.
fn short_bundle_has_global(flags: &[&usage::SpecFlag], word: &str) -> bool {
    let Some(cluster) = word.strip_prefix('-').filter(|c| !c.starts_with('-')) else {
        return false;
    };
    // `-g` counts only when the whole cluster parses, as it does for the command.
    let mut global = false;
    for c in cluster.chars() {
        let Some(flag) = flags.iter().find(|f| f.short.contains(&c)) else {
            return false;
        };
        global |= flag.long.iter().any(|l| l == "global");
        if flag.arg.is_some() {
            break;
        }
    }
    global
}

/// The next command word, past `flags` and the values they take, and whether a `--` ended
/// the flags first.
fn next_word<'a>(
    rest: &mut std::slice::Iter<'a, String>,
    flags: &[&usage::SpecFlag],
) -> Option<(&'a String, bool)> {
    while let Some(word) = rest.next() {
        if word == "--" {
            return rest.next().map(|w| (w, true));
        }
        if !word.starts_with('-') {
            return Some((word, false));
        }
        if takes_value(flags, word) {
            rest.next();
        }
    }
    None
}

/// The `--global` or `--no-global` that `mise run` was given ahead of its first task.
///
/// Words after a task name are that task's arguments, so a flag there does not count.
fn task_scope_flag(spec: &usage::Spec, words: &[String]) -> Option<&'static str> {
    let root: Vec<_> = spec.cmd.flags.iter().collect();
    let mut rest = words.iter();
    let (first, false) = next_word(&mut rest, &root)? else {
        return None;
    };
    let mut cmd = spec.cmd.find_subcommand(first)?;
    if cmd.name == "tasks" {
        let (word, _) = next_word(&mut rest, &root)?;
        cmd = cmd.find_subcommand(word)?;
    }
    if cmd.name != "run" {
        return None;
    }
    let flags: Vec<_> = cmd.flags.iter().chain(root).collect();
    while let Some(word) = rest.next() {
        match word.as_str() {
            "--global" => return Some("--global"),
            "--no-global" => return Some("--no-global"),
            "--" => break,
            w if short_bundle_has_global(&flags, w) => return Some("--global"),
            w if !w.starts_with('-') => break,
            w if takes_value(&flags, w) => {
                rest.next();
            }
            _ => {}
        }
    }
    None
}

/// Whether the words before a `:::` make a `mise run` line: `run`, `tasks run`, or a task
/// named in place of a command (`mise <task>`, or `mise -- <task>` for a task named like one).
fn runs_tasks(spec: &usage::Spec, words: &[String]) -> bool {
    let root: Vec<_> = spec.cmd.flags.iter().collect();
    let mut rest = words.iter();
    let Some((first, after_dashes)) = next_word(&mut rest, &root) else {
        return false;
    };
    let Some(cmd) = spec.cmd.find_subcommand(first) else {
        return true;
    };
    if after_dashes {
        return true;
    }
    match cmd.name.as_str() {
        "run" => true,
        "tasks" => next_word(&mut rest, &root)
            .is_some_and(|(w, _)| cmd.find_subcommand(w).is_some_and(|c| c.name == "run")),
        _ => false,
    }
}

/// Whether `value` can be offered to a shell as a candidate.
///
/// An answer is one line per candidate with tab-separated fields, and a line opening with `\x01`
/// is an instruction to the generated script: zsh pastes what follows `\x01extensions` into a
/// glob, where a qualifier such as `(e:cmd:)` runs `cmd`. usage-rs writes values as they are,
/// relying on none containing a control character. That holds for its compiled tables but not
/// for task names or `run=` completer output, which come from project files that need not be
/// trusted. A value that could be read as protocol, or that would start a line of its own, is
/// left out rather than escaped: no name a shell can complete needs a control character.
/// Whether a candidate is a task named like a command `mise <name>` runs instead.
///
/// With a default subcommand, the first word completes both the commands and the mounted task
/// names. A task called `upgrade` is then offered beside the built-in `upgrade`, and a shell
/// that lists one entry per name shows the task's description over the command's. `mise
/// upgrade` runs the command, so the task is only reachable as `mise run upgrade`. A candidate
/// that carries a command's name or alias without that command's description is the task.
fn shadowed_by_command(
    spec: &usage::Spec,
    request: &usage_rs::complete::CompletionRequest,
    value: &str,
    description: &str,
) -> bool {
    if spec.default_subcommand.is_none() {
        return false;
    }
    // Only the first word that is not a flag, or a flag's separate value, picks a command.
    let Some(before) = request.split.words.get(1..request.split.cword) else {
        return false;
    };
    let takes_value = |word: &str| {
        let flag = |f: &&usage::SpecFlag| match word.strip_prefix("--") {
            Some(long) => f.long.iter().any(|l| l == long),
            None => word.chars().nth(1).is_some_and(|c| f.short.contains(&c)),
        };
        // `--jobs=2` and `-j2` carry their value; a short cluster such as `-xj` is not parsed.
        !word.contains('=')
            && (word.starts_with("--") || word.chars().count() == 2)
            && spec
                .cmd
                .flags
                .iter()
                .find(flag)
                .is_some_and(|f| f.arg.is_some())
    };
    // After `--`, even right behind a flag, the next word is a task, not a command.
    if before.iter().any(|word| word == "--") {
        return false;
    }
    let mut words = before.iter();
    while let Some(word) = words.next() {
        if !word.starts_with('-') {
            return false;
        }
        if takes_value(word) {
            words.next();
        }
    }
    spec.cmd.subcommands.values().any(|cmd| {
        let named = cmd.name == value
            || cmd
                .aliases
                .iter()
                .chain(&cmd.hidden_aliases)
                .any(|alias| alias == value);
        let help = cmd.help.as_deref().unwrap_or_default().lines().next();
        named && help.unwrap_or_default() != description
    })
}

fn is_completable(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

/// A description with its control characters turned into spaces.
///
/// Descriptions come from the same untrusted places as values. They are shown rather than
/// inserted, and usage-rs only folds line breaks and tabs in them, so anything else, such as an
/// escape sequence, would otherwise reach the terminal as it is.
fn strip_control_chars(description: &str) -> String {
    description
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Generate shell completions
///
/// Prints a completion script for SHELL, or with --install writes it where that
/// shell loads completions from. The script asks mise for candidates as you type,
/// so it also completes your project's task names and tool versions. See
/// https://mise.jdx.dev/shell-setup.html#autocompletion.
#[derive(Debug, usage_rs::Args)]
#[usage(
    aliases = ["complete", "completions"],
    verbatim_doc_comment,
    example(
        "mise completion zsh --install",
        help = "Install completions for zsh; bash, fish, and powershell work the same way"
    ),
    example(
        "mise completion zsh",
        help = "Print the script to inspect it or save it somewhere else"
    ),
    example(
        "mise completion zsh --tool hk --install",
        help = "Install completions for hk, a tool installed with the packslip backend"
    )
)]
pub(crate) struct Completion {
    /// Shell type to generate completions for (required)
    #[usage(required_unless = "shell_type", value_enum)]
    shell: Option<Shell>,

    /// Shell type to generate completions for
    #[usage(long = "shell", short = 's', hide = true, value_enum)]
    shell_type: Option<Shell>,

    /// No longer has any effect; kept so older setup scripts keep working
    #[usage(long, verbatim_doc_comment, hide = true)]
    include_bash_completion_lib: bool,

    /// No longer has any effect; kept so older setup scripts keep working
    #[usage(long, verbatim_doc_comment, hide = true)]
    usage: bool,

    /// Install the script where this shell looks for it, instead of printing it
    ///
    /// It writes only the script file, never a shell startup file or PowerShell
    /// profile. If your shell needs a one-time setup line, such as zsh's `fpath+=`
    /// or PowerShell's dot-source, mise prints it for you to add.
    #[usage(long, verbatim_doc_comment, effect = "write")]
    install: bool,

    /// Replace a file at the target path that mise did not write
    #[usage(long, requires = "--install", effect = "write")]
    force: bool,

    /// Generate completions for a tool that mise installed
    ///
    /// TOOL is the tool or one of its executables; with --install, pass the
    /// executable's name. The script matches the version active in the current
    /// directory. It comes from the command that `[completions]` declares for the
    /// executable, or else from the most verifiable source the tool's packslip
    /// offers: a file the vendor shipped, a script derived from its CLI spec, or a
    /// command of the tool's own. With --install, mise writes a small stub that asks
    /// mise for the script each time the shell completes the tool, so it follows
    /// version changes without being rewritten.
    #[usage(long, verbatim_doc_comment)]
    tool: Option<String>,
}

impl Completion {
    pub(crate) async fn run(self) -> Result<()> {
        let shell = self.shell.or(self.shell_type).unwrap();
        if let Some(tool) = &self.tool {
            if self.install {
                self.install_tool_stub(tool, shell.into())?;
                Self::check_tool_completion(tool, shell).await;
                return Ok(());
            }
            let loader = crate::env::var_os(crate::tool_completions::LOADER_ENV).is_some();
            // It is for this command alone, not for a tool that prints its completion.
            crate::env::remove_var(crate::tool_completions::LOADER_ENV);
            let config = crate::config::Config::get().await?;
            let script = match crate::packslip::completion_script(
                &config,
                tool,
                shell.packslip_name(),
            )
            .await
            {
                Ok(script) => script,
                // Its own status, by which a shell's loader tells a version of the
                // tool that has no completion script from a failure that may pass.
                Err(err) if crate::tool_completions::is_no_script(&err) => {
                    error!("{err:#}");
                    return Err(crate::exit::request(
                        crate::tool_completions::NO_SCRIPT_STATUS,
                    ));
                }
                Err(err) => return Err(err),
            };
            let script = if loader {
                script.for_loader(shell.packslip_name())
            } else {
                script.text
            };
            miseprintln!("{}", script.trim());
            return Ok(());
        }
        if self.install {
            return self.install_script(shell.into());
        }
        let script = Cli::completion_script(shell.into());
        miseprintln!("{}", script.trim());

        Ok(())
    }

    /// Put a stub for a tool where this shell looks for its completion. The stub defers to
    /// `mise completion <shell> --tool <tool>` at completion time, so the script always matches
    /// the version that is active, and the file never needs rewriting on a version switch.
    fn install_tool_stub(&self, tool: &str, shell: usage_rs::complete::Shell) -> Result<()> {
        use usage_rs::install::{self, OnForeign};

        // The stub is filed under the command's name and completes that
        // name, so it must be the executable as typed, not a tool id such
        // as github.com/owner/repo.
        if !crate::file::is_plain_file_name(tool) {
            jdx_err::bail!(
                "--install takes the executable's name, not a tool id; run `mise completion {} --tool {tool}` to see what the id resolves to",
                shell.as_str()
            );
        }
        let stub = crate::packslip::stub(tool, shell)?;
        let on_foreign = if self.force {
            OnForeign::Overwrite
        } else {
            OnForeign::Refuse
        };
        let plan = install::plan_for("mise", tool, shell, &install::Env::from_process())
            .map_err(jdx_err::Report::new)?;
        let done = install::write(&plan, &stub, on_foreign).map_err(|err| match &err {
            install::Error::Foreign { .. } => jdx_err::err!(
                "{err}\n\nPass --force to replace it, or redirect `mise completion {} --tool {tool}` yourself.",
                shell.as_str()
            ),
            _ => jdx_err::Report::new(err),
        })?;
        Self::report_install(&done);
        Ok(())
    }

    /// Warn when the stub just installed has nothing to load as things stand. The stub is
    /// kept: it asks again at each completion, so another version or setting can answer.
    /// The tool is not run, since installing only writes a file.
    async fn check_tool_completion(tool: &str, shell: Shell) {
        let check = async {
            let config = crate::config::Config::get().await?;
            crate::packslip::check_completion(&config, tool, shell.packslip_name()).await
        };
        if let Err(err) = check.await {
            warn!("installed, but {tool} will not complete yet: {err:#}");
        }
    }

    /// Say where a script went and what, if anything, is left to do. Everything goes to
    /// stderr, so stdout stays empty under `--install`.
    fn report_install(done: &usage_rs::install::Installed) {
        use usage_rs::install::{self, Wrote};
        eprintln!(
            "installing to {}",
            crate::file::display_path(&done.plan.path)
        );
        if done.wrote == Wrote::Unchanged {
            eprintln!("already up to date");
        }
        if let Some(line) = done.plan.loading.instruction() {
            let file = match &done.plan.loading {
                install::Loading::Manual { file, .. } => file.as_str(),
                _ => "your shell's startup file",
            };
            eprintln!("\nadd this to {file}, once:\n\n{line}\n");
        }
        if let Some(note) = done.plan.note {
            eprintln!("note: {note}");
        }
    }

    /// Put the script where this shell looks for it, and say what is left to do.
    ///
    /// The location comes from usage rather than from a table here, so `mise completion zsh
    /// --install` and `usage g completion zsh mise --install` cannot disagree about where a mise
    /// completion lives.
    fn install_script(&self, shell: usage_rs::complete::Shell) -> Result<()> {
        use usage_rs::install::{self, OnForeign};

        let on_foreign = if self.force {
            OnForeign::Overwrite
        } else {
            OnForeign::Refuse
        };
        // The environment is described from this process rather than reached for inside the
        // resolver, which is what lets a test point the same code path somewhere harmless.
        let done = Cli::install_completion(shell, &install::Env::from_process(), on_foreign)
            .map_err(|err| match &err {
                install::Error::Foreign { .. } => jdx_err::err!(
                    "{err}\n\nPass --force to replace it, or redirect the script yourself."
                ),
                _ => jdx_err::Report::new(err),
            })?;

        // The examples below document `mise completion zsh > …`, and prose on stdout would land
        // in that file, so the report goes to stderr.
        Self::report_install(&done);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, EnumString, strum::Display, usage_rs::ValueEnum)]
#[strum(serialize_all = "snake_case")]
#[usage(rename_all = "snake_case")]
enum Shell {
    Bash,
    Fish,
    #[strum(serialize = "nu")]
    #[usage(name = "nu", visible_alias = "nushell")]
    Nu,
    #[strum(serialize = "powershell")]
    #[usage(name = "powershell", visible_alias = "pwsh")]
    Powershell,
    Zsh,
}

impl Shell {
    /// The shell's name in a packslip's `completion` entries.
    fn packslip_name(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Fish => "fish",
            Shell::Nu => "nu",
            Shell::Powershell => "powershell",
            Shell::Zsh => "zsh",
        }
    }
}

impl From<Shell> for usage_rs::complete::Shell {
    fn from(shell: Shell) -> Self {
        match shell {
            Shell::Bash => Self::Bash,
            Shell::Fish => Self::Fish,
            Shell::Nu => Self::Nu,
            Shell::Powershell => Self::PowerShell,
            Shell::Zsh => Self::Zsh,
        }
    }
}

#[cfg(test)]
mod shell_name_tests {
    use super::*;
    use usage_rs::spec::ValueEnum;

    #[test]
    fn usage_spec_completes_from_a_native_path() {
        let dir = tempfile::tempdir().unwrap();
        // APFS rejects non-UTF-8 filenames; Linux filesystems permit them.
        #[cfg(all(unix, not(target_os = "macos")))]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(b"spec with spaces-\xff.kdl".to_vec())
        };
        #[cfg(any(windows, target_os = "macos"))]
        let name = OsString::from("spec with spaces-\u{03bb}.kdl");
        let path = dir.path().join(name);
        std::fs::write(&path, "name \"probe\"\nflag \"--from-spec\"\n").unwrap();
        let encoded = crate::packslip::completions::encode_spec_path(&path);
        let argv: Vec<OsString> = [
            "__usage_complete_word",
            &encoded,
            "--shell",
            "bash",
            "--line",
            "probe --from",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let answer = usage_spec_request(&argv).unwrap().unwrap();
        assert!(answer.contains("--from-spec"), "{answer}");
    }

    #[test]
    fn a_typed_mise_reaches_the_task_mount_as_typed() {
        let exe = "'/opt/my mise/mise'";
        let word = "a|mise b";
        let mut spec = super::super::usage::completion_spec();
        run_mise_by_path(&mut spec, exe);
        tell_task_mounts_the_word(&mut spec.cmd, word, None, exe);
        fn mounts(cmd: &usage::SpecCommand, out: &mut Vec<String>) {
            out.extend(cmd.mounts.iter().map(|m| m.run.clone()));
            for sub in cmd.subcommands.values() {
                mounts(sub, out);
            }
        }
        let mut found = vec![];
        mounts(&spec.cmd, &mut found);
        let expected = format!(
            "{exe} tasks --usage --complete-word={}",
            shell_words::quote(word)
        );
        assert!(found.contains(&expected), "{found:?}");
    }

    #[test]
    fn completers_start_mise_by_path() {
        let exe = "'/opt/my mise/mise'";
        assert_eq!(
            run_mise_as("mise ls -i | awk '{print $1}' | uniq", exe),
            "'/opt/my mise/mise' ls -i | awk '{print $1}' | uniq"
        );
        assert_eq!(
            run_mise_as(
                "case x in\n  *)\n    v=$(mise ls -- \"$t\")\n    mise x\n",
                exe
            ),
            "case x in\n  *)\n    v=$('/opt/my mise/mise' ls -- \"$t\")\n    '/opt/my mise/mise' x\n"
        );
        assert_eq!(run_mise_as("mise", exe), exe);
        assert_eq!(
            run_mise_as("echo mise; mise-x a", exe),
            "echo mise; mise-x a"
        );

        let mut spec = super::super::usage::completion_spec();
        run_mise_by_path(&mut spec, exe);
        fn scripts(cmd: &usage::SpecCommand, out: &mut Vec<String>) {
            out.extend(cmd.complete.values().filter_map(|c| c.run.clone()));
            out.extend(cmd.mounts.iter().map(|m| m.run.clone()));
            for sub in cmd.subcommands.values() {
                scripts(sub, out);
            }
        }
        let mut found: Vec<String> = spec
            .complete
            .values()
            .filter_map(|c| c.run.clone())
            .collect();
        scripts(&spec.cmd, &mut found);
        assert!(found.iter().any(|s| s.starts_with(exe)), "{found:?}");
        assert!(
            found.iter().any(|s| s.contains("tasks --usage")),
            "{found:?}"
        );
        for script in found {
            assert!(
                !script.trim_start().starts_with("mise ") && !script.contains("$(mise "),
                "{script}"
            );
        }
    }

    #[test]
    fn a_windows_path_is_one_unquoted_word_for_sh_and_cmd() {
        assert_eq!(
            windows_exe_word(r"C:\Users\me\AppData\Local\mise-en.place\bin\mise.exe").as_deref(),
            Some("C:/Users/me/AppData/Local/mise-en.place/bin/mise.exe")
        );
        assert_eq!(
            windows_exe_word("d:/tools/mise_1/mise.exe").as_deref(),
            Some("d:/tools/mise_1/mise.exe")
        );
        for path in [
            r"C:\Program Files (x86)\a&b\mise.exe",
            r"C:\Users\John Doe\mise.exe",
            r"C:\100%\mise.exe",
            r"C:\a!b\mise.exe",
            r"C:\$x\mise.exe",
            r"C:\a:b\mise.exe",
            r"C:\é\mise.exe",
            r"\\host\share\mise.exe",
            r"\\?\C:\mise\mise.exe",
            "C:",
            "é",
        ] {
            assert_eq!(windows_exe_word(path), None, "{path}");
        }
        assert_eq!(exe_word(std::path::Path::new("mise")), None);
    }

    #[test]
    fn completers_run_without_cmd_searching_the_current_directory() {
        crate::env::remove_var("NoDefaultCurrentDirectoryInExePath");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.kdl");
        // A builtin `echo` that `sh -c` and `cmd /c` both run, each expanding its own form:
        // `cmd` prints `seen-1-$…`, `sh` prints `seen-%…%-1`.
        std::fs::write(
            &path,
            "name \"probe\"\narg \"<x>\"\ncomplete \"x\" run=\"echo seen-%NoDefaultCurrentDirectoryInExePath%-$NoDefaultCurrentDirectoryInExePath\"\n",
        )
        .unwrap();
        let encoded = crate::packslip::completions::encode_spec_path(&path);
        let argv: Vec<OsString> = [
            "__usage_complete_word",
            &encoded,
            "--shell",
            "nu",
            "--line",
            "probe ",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let answer = usage_spec_request(&argv).unwrap().unwrap();
        assert!(
            answer.contains("seen-1-") || answer.contains("%-1'"),
            "{answer}"
        );
    }

    #[test]
    fn nushell_and_powershell_candidates_are_quoted_for_insertion() {
        use usage_rs::complete::Shell;
        let answer = "b1;x\tdesc\nplain-name\nnode@22\n~home\nit's\n\u{1}files\n".to_string();
        assert_eq!(
            quote_for_insertion(answer.clone(), Shell::Nu),
            "'b1;x'\tdesc\nplain-name\nnode@22\n'~home'\n\"it's\"\n\u{1}files\n"
        );
        assert_eq!(
            quote_for_insertion(answer.clone(), Shell::PowerShell),
            "'b1;x'\tdesc\nplain-name\nnode@22\n'~home'\n'it''s'\n\u{1}files\n"
        );
        assert_eq!(quote_for_insertion(answer.clone(), Shell::Bash), answer);
        assert_eq!(nu_quote(r#"a'b"c\d"#), r#""a'b\"c\\d""#);
        assert_eq!(powershell_quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
    }

    #[test]
    fn only_word_characters_complete_unquoted() {
        use usage_rs::complete::Shell;
        let plain = [
            "build", "--force", "node@22", "lint:fix", "a/b.c", "c++", "k=v", "x~y", "é",
        ];
        let quoted = [
            "build,check",
            "@all",
            "~home",
            "a b",
            "a;b",
            "a|b",
            "a&b",
            "$x",
            "a(b)",
            "{a}",
            "a`b",
            "a#b",
            "a<b",
            "a\"b",
        ];
        for shell in [Shell::Nu, Shell::PowerShell] {
            for value in plain {
                let line = format!("{value}\n");
                assert_eq!(quote_for_insertion(line.clone(), shell), line, "{value}");
            }
            for value in quoted {
                let line = format!("{value}\n");
                let answer = quote_for_insertion(line.clone(), shell);
                assert!(
                    answer.starts_with(['\'', '"']) && answer != line,
                    "{shell:?} {value}: {answer}"
                );
            }
        }
    }

    #[test]
    fn a_usage_spec_answer_for_nushell_is_quoted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.kdl");
        std::fs::write(
            &path,
            "name \"probe\"\narg \"<x>\" {\n  choices \"b1;^touch marker\" \"b2\"\n}\n",
        )
        .unwrap();
        let encoded = crate::packslip::completions::encode_spec_path(&path);
        let argv: Vec<OsString> = [
            "__usage_complete_word",
            &encoded,
            "--shell",
            "nu",
            "--line",
            "probe b",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let answer = usage_spec_request(&argv).unwrap().unwrap();
        let values: Vec<&str> = answer
            .lines()
            .map(|l| l.split('\t').next().unwrap())
            .collect();
        assert_eq!(values, ["'b1;^touch marker'", "b2"], "{answer}");
    }

    #[test]
    fn a_bash_answer_reports_the_colon_prefix_readline_keeps() {
        // Bash's default COMP_WORDBREAKS contains `:`, so Readline replaces only `no` in
        // `mise update:deps:no<TAB>`. The answer has to name the `update:deps:` prefix it
        // keeps, or the generated wrapper inserts the full candidate after it and produces
        // `update:deps:update:deps:no-cooldown`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.kdl");
        std::fs::write(
            &path,
            "name \"mise\"\ncmd \"update:deps\"\ncmd \"update:deps:no-cooldown\"\n",
        )
        .unwrap();
        let encoded = crate::packslip::completions::encode_spec_path(&path);
        let argv: Vec<OsString> = [
            "__usage_complete_word",
            &encoded,
            "--shell",
            "bash",
            "--line",
            "mise update:deps:no",
            "--bash-word",
            "no",
            "--bash-wordbreaks",
            " \t\n\"'><=;|&(:",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let answer = usage_spec_request(&argv).unwrap().unwrap();
        assert!(answer.contains("update:deps:no-cooldown"), "{answer}");
        assert!(answer.contains("\u{1}prefix\tupdate:deps:\n"), "{answer:?}");
    }

    #[test]
    fn pwsh_is_accepted_as_powershell() {
        assert!(matches!(
            <Shell as ValueEnum>::from_choice("pwsh"),
            Some(Shell::Powershell)
        ));
        assert!(matches!(
            <Shell as ValueEnum>::from_choice("powershell"),
            Some(Shell::Powershell)
        ));
    }

    #[test]
    fn nushell_is_accepted_as_nu() {
        assert!(matches!(
            <Shell as ValueEnum>::from_choice("nu"),
            Some(Shell::Nu)
        ));
        assert!(matches!(
            <Shell as ValueEnum>::from_choice("nushell"),
            Some(Shell::Nu)
        ));
    }

    #[test]
    fn the_primary_names_are_unchanged() {
        // Only the *names* -- the alias is rendered into the CLI docs, so asserting it absent
        // here would state something false. This pins that adding it renamed nothing.
        let listed: Vec<&str> = Shell::DETAILS.iter().map(|choice| choice.value).collect();
        assert_eq!(listed, ["bash", "fish", "nu", "powershell", "zsh"]);
    }

    #[test]
    fn a_typed_completer_reads_the_joined_line_option() {
        // The form the `run=` of a `#[usage(complete = …)]` field passes back.
        let argv: Vec<OsString> = [
            "__complete_word__",
            "--candidates",
            "key",
            "--line=mise config set settings.pyth",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let answer = completion_request(&argv).unwrap();
        assert!(answer.lines().any(|l| l == "settings.python"), "{answer}");
        assert!(!answer.contains("settings.jobs"), "{answer}");
    }

    #[test]
    fn lock_platform_completes_the_last_value_of_a_list() {
        let ask = |line: &str| {
            let argv: Vec<OsString> = ["__complete_word__", "--shell", "fish", "--line", line]
                .into_iter()
                .map(OsString::from)
                .collect();
            completion_request(&argv).unwrap()
        };
        let answer = ask("mise lock --platform ");
        assert!(answer.contains("common\tthe platforms"), "{answer}");
        assert!(
            answer.lines().any(|l| l.trim_end() == "linux-x64"),
            "{answer}"
        );
        let answer = ask("mise lock --platform common,win");
        assert!(
            answer.lines().any(|l| l.trim_end() == "common,windows-x64"),
            "{answer}"
        );
        let answer = ask("mise lock --platform linux-x64,com");
        assert!(answer.contains("linux-x64,common\t"), "{answer}");
    }

    #[test]
    fn a_typed_completer_keeps_its_descriptions() {
        let argv: Vec<OsString> = [
            "__complete_word__",
            "--shell",
            "fish",
            "--line",
            "mise config get tools.node.v",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let answer = completion_request(&argv).unwrap();
        assert!(
            answer.contains("tools.node.version\tversion of the tool to install\n"),
            "{answer}"
        );
    }

    #[test]
    fn a_forwarded_command_completes_files_after_its_first_word() {
        let ask = |line: &str| {
            let argv: Vec<OsString> = ["__complete_word__", "--shell", "bash", "--line", line]
                .into_iter()
                .map(OsString::from)
                .collect();
            completion_request(&argv).unwrap()
        };
        // Every word after the command is a file, as in a bare shell. The command word is
        // covered by `a_forwarded_command_word_completes_commands`. One request per test: each
        // builds the whole completion spec, and nextest kills a unit test after a second, which
        // a debug build on a slow runner reaches with three.
        assert_eq!(ask("mise x node@22 -- ls -l src/"), "\u{1}files\n");
    }

    /// The command word is the one thing after `--` that is not a file. `PATH` holds a single
    /// directory, so listing the commands stays cheap on a host with a large one.
    #[cfg(unix)]
    #[test]
    fn a_forwarded_command_word_completes_commands() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("forwardedtool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut environment = mise_util::testing::EnvVarGuard::new();
        environment.set("PATH", dir.path());

        let argv: Vec<OsString> = [
            "__complete_word__",
            "--shell",
            "bash",
            "--line",
            "mise x -- forwarded",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(completion_request(&argv).unwrap(), "forwardedtool\n");
    }

    #[test]
    fn a_candidate_cannot_forge_a_protocol_line() {
        // The zsh script globs for what follows `\x01extensions`, and a glob qualifier there
        // runs code. Neither a name opening with the marker nor one carrying it onto a line of
        // its own may reach the answer, and a description cannot carry a control character to
        // the terminal either.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.kdl");
        std::fs::write(
            &path,
            concat!(
                "name \"mise\"\n",
                "cmd \"build\" help=\"esc \\u{1b}]0;title\\u{7}\"\n",
                "cmd \"\\u{1}extensions\" help=\"*)(e:id:) x(\"\n",
                "cmd \"b\\n\\u{1}extensions\\t*)(e:id:) x(\"\n",
            ),
        )
        .unwrap();
        let encoded = crate::packslip::completions::encode_spec_path(&path);
        for shell in ["bash", "fish", "powershell", "zsh"] {
            let argv: Vec<OsString> = [
                "__usage_complete_word",
                &encoded,
                "--shell",
                shell,
                "--line",
                "mise ",
            ]
            .into_iter()
            .map(OsString::from)
            .collect();
            let answer = usage_spec_request(&argv).unwrap().unwrap();
            assert!(answer.contains("build"), "{answer:?}");
            assert!(!answer.contains('\u{1}'), "{answer:?}");
            assert!(!answer.contains('\u{1b}'), "{answer:?}");
            assert!(!answer.contains("(e:id:)"), "{answer:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_run_completer_does_not_evaluate_the_words_it_is_given() {
        // The words arrive with the shell's quoting already removed, and the `run=` they are
        // rendered into goes to `sh -c`. A mounted task can offer such a word as a choice and
        // then name its next argument after one of these completers. One line per completer
        // that reads the words.
        //
        // The completers call `mise`, which here is a stub that records its arguments: the real
        // one would load config and reach for the network on every line, and whichever `mise`
        // happens to be on PATH is not what is under test. The record also shows the completer
        // ran, so the test cannot pass by never reaching it.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("evaluated");
        let calls = dir.path().join("calls");
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let stub = bin.join("mise");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '[%s]' \"$@\" >>'{}'\necho >>'{}'\n",
                calls.display(),
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("PATH", format!("{}:/usr/bin:/bin", bin.display()));

        // Built once: the runtime spec is what `completion_request` answers these lines from,
        // and building it costs far more than answering a line.
        let spec = super::super::usage::completion_spec();
        let literal = format!("$(touch {})", marker.display());
        let word = format!("'{literal}'");
        for (line, expected) in [
            (
                format!("mise tool-alias unset {word} "),
                Some(format!("[alias][ls][--][{literal}]")),
            ),
            (
                format!("mise ls-remote {word} "),
                Some(format!("[ls-remote][--][{literal}]")),
            ),
            (
                format!("mise lock {word}"),
                Some(format!("[search][--complete][--][{literal}]")),
            ),
            (
                format!("mise use {word}"),
                Some(format!("[search][--complete-ids][{literal}]")),
            ),
            // `installed_tool@version` only passes the word on once it holds an `@`
            (format!("mise uninstall {word}"), None),
        ] {
            let _ = std::fs::remove_file(&calls);
            let argv: Vec<OsString> = ["__complete_word__", "--shell", "fish", "--line", &line]
                .into_iter()
                .map(OsString::from)
                .collect();
            let request = usage_rs::complete::CompletionRequest::parse(&argv).unwrap();
            complete_spec(&spec, &request).unwrap();
            assert!(!marker.exists(), "{line}");
            let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
            assert!(
                !recorded.is_empty(),
                "the completer for {line:?} did not run"
            );
            if let Some(expected) = expected {
                assert!(
                    recorded.lines().any(|l| l == expected),
                    "{line:?} passed {recorded:?}, not {expected:?}"
                );
            }
        }
    }

    #[test]
    fn completion_script_calls_back_into_mise() {
        let script = Cli::completion_script(usage_rs::complete::Shell::Bash);
        assert!(script.contains("mise' __complete_word__"), "{script}");
        assert!(!script.contains("command usage"), "{script}");
    }
}

#[cfg(test)]
mod task_scope_tests {
    use super::*;

    fn scope(spec: &usage::Spec, line: &[&str]) -> Option<&'static str> {
        let words: Vec<String> = line.iter().map(|s| s.to_string()).collect();
        task_scope_flag(spec, &words)
    }

    #[test]
    fn short_global_is_found_alone_and_bundled() {
        let spec = crate::cli::usage::spec();
        assert_eq!(scope(&spec, &["run", "-g", ""]), Some("--global"));
        assert_eq!(scope(&spec, &["tasks", "run", "-g", ""]), Some("--global"));
        assert_eq!(scope(&spec, &["run", "-qg", ""]), Some("--global"));
        assert_eq!(scope(&spec, &["run", "-q", ""]), None);
        assert_eq!(scope(&spec, &["run", "-gZ", ""]), None);
    }
}
