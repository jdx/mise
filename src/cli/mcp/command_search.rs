//! What the `list_commands` tool answers: every mise command, or the ones that match a query.
//!
//! A model pays for every byte of the answer, and usually asks about one command. The query is
//! either a command line it is about to run or a few words for what it wants to do, so a command
//! is found by its path, its aliases and its help text.

use itertools::Itertools;
use serde_json::{Value, json};
use std::cmp::Reverse;

/// The most commands a query returns. More than this is a query too broad to be of use.
const MAX_MATCHES: usize = 30;

/// How many commands an answer is filled up to with the ones only their long help relates to
/// the query.
const LONG_HELP_MATCHES: usize = 6;

/// Words that say nothing about which command is meant.
const FILLER: &[&str] = &[
    "a", "all", "an", "and", "are", "can", "command", "commands", "do", "does", "for", "from",
    "how", "i", "in", "is", "it", "me", "mise", "my", "of", "on", "or", "please", "project",
    "that", "the", "this", "to", "up", "want", "what", "with",
];

struct Command<'a> {
    /// From the root, without `mise`.
    path: Vec<&'a str>,
    /// Hidden itself, or below a command that is.
    hidden: bool,
    /// The lowercase words of its own name and aliases.
    own_words: Vec<String>,
    /// Those of the commands above it.
    parent_words: Vec<String>,
    help_words: Vec<String>,
    /// Those of the long help, which mentions much that the command is not about.
    long_help_words: Vec<String>,
    cmd: &'a usage::SpecCommand,
}

/// The answer to `list_commands`. Empty fields are left out, so a command with no `effect` is
/// one whose effect is not declared.
pub(super) fn list(root: &usage::SpecCommand, query: Option<&str>, include_hidden: bool) -> Value {
    let commands = flatten(root);
    let visible = |c: &&Command| include_hidden || !c.hidden;
    let Some(query) = query.map(str::trim).filter(|q| !q.is_empty()) else {
        let all = commands
            .iter()
            .filter(visible)
            .map(|c| c.to_json(include_hidden))
            .collect_vec();
        return json!({ "bin": "mise", "commands": all });
    };

    let words = query_words(query);
    // A command that is spelled out is the answer even if it is hidden: the client is about to
    // run it.
    let spelled = spelled_command(root, query);
    let is_command_line = spelled.as_ref().is_some_and(|(_, line)| *line);
    let exact = spelled.and_then(|(path, _)| commands.iter().position(|c| c.path == path));
    let find = |long_help: bool| {
        let mut matches = commands
            .iter()
            .enumerate()
            .filter(|(i, c)| exact == Some(*i) || visible(c))
            // For a command line, only the command and what is below it matter.
            .filter(|(_, c)| match exact {
                Some(exact) if is_command_line => c.path.starts_with(&commands[exact].path),
                _ => true,
            })
            .map(|(i, c)| {
                let scores = words.iter().map(|w| c.score(w, long_help));
                let (matched, score) = scores
                    .filter(|s| *s > 0)
                    .fold((0, 0), |(n, sum), s| (n + 1, sum + s));
                (exact == Some(i), matched, score + c.name_bonus(&words), c)
            })
            .collect_vec();
        // Commands that match every word, or else those that match the most of them.
        let most = matches.iter().map(|(_, n, ..)| *n).max().unwrap_or(0);
        matches.retain(|(exact, n, ..)| is_command_line || *exact || (most > 0 && *n == most));
        matches.sort_by_key(|(exact, _, score, c)| (Reverse((*exact, *score)), c.path.len()));
        (most, matches)
    };
    let (mut most, mut matches) = find(false);
    // Long help mentions much, so it only fills up a short answer, with the commands that it
    // relates to the whole query.
    let every_word = |most| most == words.len();
    if exact.is_none() && (!every_word(most) || matches.len() < LONG_HELP_MATCHES) {
        let (most_long, more) = find(true);
        if every_word(most_long) {
            if !every_word(most) {
                matches.clear();
            }
            let known = matches.iter().map(|(.., c)| &c.path).cloned().collect_vec();
            let room = LONG_HELP_MATCHES.saturating_sub(matches.len());
            let new = more.into_iter().filter(|(.., c)| !known.contains(&c.path));
            matches.extend(new.take(room));
            most = most_long;
        }
    }
    if matches.is_empty() {
        let names = root.subcommands.iter().filter(|(_, sub)| !sub.hide);
        return json!({
            "bin": "mise",
            "commands": [],
            "note": "Nothing matches. Try other words, or one of these top-level commands.",
            "top_level": names.map(|(name, _)| name).collect_vec(),
        });
    }

    let mut answer = json!({
        "bin": "mise",
        "commands": matches
            .iter()
            .take(MAX_MATCHES)
            .map(|(.., c)| c.to_json(true))
            .collect_vec(),
    });
    let left_out = matches.len().saturating_sub(MAX_MATCHES);
    if left_out > 0 {
        answer["note"] = json!(format!(
            "{left_out} more commands match. Use a more specific query to see them."
        ));
    } else if exact.is_none() && most < words.len() {
        answer["note"] = json!("No command matches every word. These match some of them.");
    }
    answer
}

impl Command<'_> {
    fn to_json(&self, hidden_aliases: bool) -> Value {
        let mut out = json!({ "command": self.path.join(" ") });
        if let Some(help) = self.cmd.help.as_deref().filter(|h| !h.is_empty()) {
            out["help"] = json!(help);
        }
        if let Some(effect) = &self.cmd.effect {
            out["effect"] = json!(effect.as_str());
        }
        let mut aliases = self.cmd.aliases.iter().collect_vec();
        if hidden_aliases {
            aliases.extend(&self.cmd.hidden_aliases);
        }
        if !aliases.is_empty() {
            out["aliases"] = json!(aliases);
        }
        if self.hidden {
            out["hidden"] = json!(true);
        }
        out
    }

    /// How well one word of the query fits this command, or 0. Its own name counts most, so
    /// `install` comes before the commands that only mention installing.
    fn score(&self, word: &str, long_help: bool) -> usize {
        let best = |words: &[String], exact, similar| {
            words
                .iter()
                .map(|w| match w == word {
                    true => exact,
                    false if is_similar(w, word) => similar,
                    false => 0,
                })
                .max()
                .unwrap_or(0)
        };
        let score = best(&self.own_words, 9, 6)
            .max(best(&self.parent_words, 3, 2))
            .max(best(&self.help_words, 3, 2));
        match long_help && score == 0 {
            true => best(&self.long_help_words, 1, 1),
            false => score,
        }
    }

    /// Extra weight when the query has the command's whole name: `run a task` is about `run`
    /// more than about `generate task-stubs`.
    fn name_bonus(&self, words: &[String]) -> usize {
        let name = split_words(self.path.last().copied().unwrap_or_default());
        match name.iter().all(|n| words.contains(n)) {
            true => 3,
            false => 0,
        }
    }
}

fn flatten(root: &usage::SpecCommand) -> Vec<Command<'_>> {
    fn walk<'a>(
        cmd: &'a usage::SpecCommand,
        path: &[&'a str],
        parent_words: &[String],
        hidden: bool,
        out: &mut Vec<Command<'a>>,
    ) {
        for (name, sub) in &cmd.subcommands {
            let path = path.iter().copied().chain([name.as_str()]).collect_vec();
            // A hidden command takes its subtree with it: clap does not propagate `hide` to
            // children, so a visible child of a hidden parent is still not a documented path.
            let hidden = hidden || sub.hide;
            let own_words = names(name, sub)
                .flat_map(split_words)
                .unique()
                .collect_vec();
            let words_below = [parent_words, &own_words].concat();
            out.push(Command {
                path: path.clone(),
                hidden,
                own_words,
                parent_words: parent_words.to_vec(),
                help_words: split_words(sub.help.as_deref().unwrap_or_default()),
                long_help_words: split_words(sub.help_long.as_deref().unwrap_or_default()),
                cmd: sub,
            });
            walk(sub, &path, &words_below, hidden, out);
        }
    }
    let mut out = vec![];
    walk(root, &[], &[], false, &mut out);
    out
}

/// Every name a command answers to.
fn names<'a>(name: &'a str, cmd: &'a usage::SpecCommand) -> impl Iterator<Item = &'a str> {
    let aliases = cmd.aliases.iter().chain(&cmd.hidden_aliases);
    std::iter::once(name).chain(aliases.map(String::as_str))
}

/// The path of the command that `query` spells, through aliases too, and whether the query is
/// a command line. One that starts with `mise` is, and the words after the command are its
/// arguments. Without that they make the query a description, such as `run tests in ci`.
fn spelled_command<'a>(root: &'a usage::SpecCommand, query: &str) -> Option<(Vec<&'a str>, bool)> {
    let words = split_line(query, !cfg!(windows));
    let mut words = words.iter().map(String::as_str).peekable();
    let is_command_line = words.next_if_eq(&"mise").is_some();
    let mut cmd = root;
    let mut path = vec![];
    while let Some(word) = words.peek() {
        if *word == "--" {
            // Only arguments follow.
            break;
        }
        if word.starts_with('-') {
            // The value of a flag can look like a command, as in `mise -C ls uninstall node`.
            if takes_next_word(root, cmd, word) {
                words.next();
            }
            words.next();
            continue;
        }
        let Some((name, sub)) = cmd.subcommands.get_key_value(*word).or_else(|| {
            let mut subcommands = cmd.subcommands.iter();
            subcommands.find(|(name, sub)| names(name, sub).contains(word))
        }) else {
            break;
        };
        words.next();
        path.push(name.as_str());
        cmd = sub;
    }
    if is_command_line && path.is_empty() && words.peek().is_some() {
        // `mise build` is short for `mise run build`. It can also be a description that starts
        // with `mise`, so the other matches stay.
        let (run, _) = root.subcommands.get_key_value("run")?;
        return Some((vec![run], false));
    }
    let complete = is_command_line || words.peek().is_none();
    (complete && !path.is_empty()).then_some((path, is_command_line))
}

/// The words of a command line, as a shell splits them if `is_posix`.
///
/// It may as well be a description, so this never fails. What a POSIX shell would refuse, and
/// every line on Windows, where a backslash is part of a path, is split at spaces. Then a quote
/// counts only at the start of a word or in a flag, and only if it is closed.
fn split_line(line: &str, is_posix: bool) -> Vec<String> {
    if is_posix && let Ok(words) = shell_words::split(line) {
        return words;
    }
    let mut words = vec![];
    let mut word: Option<String> = None;
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c.is_whitespace() {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_default();
        let opens = word.is_empty() || word.starts_with('-');
        if matches!(c, '"' | '\'')
            && opens
            && let Some((quoted, after)) = split_quoted(rest, c, is_posix)
        {
            word.push_str(&quoted);
            rest = after;
        } else if c == '\\'
            && is_posix
            && let Some(next) = rest.chars().next()
            && (next.is_whitespace() || matches!(next, '"' | '\'' | '\\'))
        {
            word.push(next);
            rest = &rest[next.len_utf8()..];
        } else {
            word.push(c);
        }
    }
    words.extend(word);
    words
}

/// What is before the closing `quote` in `text`, and what is after it. A backslash escapes the
/// quote or itself in double quotes, and nothing in single ones.
fn split_quoted(text: &str, quote: char, escapes: bool) -> Option<(String, &str)> {
    let mut quoted = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == quote {
            return Some((quoted, chars.as_str()));
        }
        let mut next = chars.clone();
        match next.next() {
            Some(escaped @ ('"' | '\\')) if c == '\\' && quote == '"' && escapes => {
                quoted.push(escaped);
                chars = next;
            }
            _ => quoted.push(c),
        }
    }
    None
}

/// Whether `word`, a flag of `cmd` or a global one, has its value in the word after it.
fn takes_next_word(root: &usage::SpecCommand, cmd: &usage::SpecCommand, word: &str) -> bool {
    let flags = || cmd.flags.iter().chain(&root.flags);
    if let Some(long) = word.strip_prefix("--") {
        return flags()
            .find(|f| f.long.iter().chain(&f.hidden_aliases).any(|l| l == long))
            .is_some_and(|f| f.arg.is_some());
    }
    // In `-qC` the value of `-C` is the next word, and in `-Cdir` it is the rest of this one.
    let shorts = word.trim_start_matches('-');
    shorts
        .char_indices()
        .find(|(_, c)| {
            flags().any(|f| {
                f.arg.is_some() && f.short.iter().chain(&f.hidden_short_aliases).contains(c)
            })
        })
        .is_some_and(|(i, c)| i + c.len_utf8() == shorts.len())
}

/// The words of `query` to look for, without flags and filler unless there is nothing else.
fn query_words(query: &str) -> Vec<String> {
    let flagless = query.split_whitespace().filter(|w| !w.starts_with('-'));
    let words = flagless
        .flat_map(split_words)
        .filter(|w| !FILLER.contains(&w.as_str()))
        .unique()
        .collect_vec();
    match words.is_empty() {
        true => split_words(query).into_iter().unique().collect(),
        false => words,
    }
}

fn split_words(text: &str) -> Vec<String> {
    text.replace("'s ", " ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let word = w.to_lowercase();
            // The help text and the command names use both forms.
            match word.as_str() {
                "environment" | "environments" => "env".to_string(),
                "variable" | "variables" | "vars" => "var".to_string(),
                "configuration" => "config".to_string(),
                "delete" | "deletes" | "deleted" => "remove".to_string(),
                "update" | "updates" => "upgrade".to_string(),
                "directory" | "directories" => "dir".to_string(),
                _ => word,
            }
        })
        .collect()
}

/// Whether two words are forms of one, such as `install` and `installed` or `removes` and
/// `removing`, or `word` is the start of `candidate`, such as `comp` and `completion`.
fn is_similar(candidate: &str, word: &str) -> bool {
    let shared = candidate
        .chars()
        .zip(word.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let rest_of_word = word.chars().count() - shared;
    let rest_of_candidate = candidate.chars().count() - shared;
    if rest_of_word == 0 {
        return shared >= 3;
    }
    let needed = if rest_of_candidate == 0 { 4 } else { 5 };
    shared >= needed && rest_of_word <= 3 && rest_of_candidate <= 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::LazyLock;

    // Building it takes most of a test's time.
    static ROOT: LazyLock<usage::SpecCommand> = LazyLock::new(|| crate::cli::usage::spec().cmd);

    fn answer(query: &str) -> Value {
        list(&ROOT, Some(query), false)
    }

    fn paths(answer: &Value) -> Vec<&str> {
        let commands = answer["commands"].as_array().unwrap();
        commands
            .iter()
            .map(|c| c["command"].as_str().unwrap())
            .collect()
    }

    fn first(query: &str) -> String {
        let answer = answer(query);
        paths(&answer)
            .first()
            .unwrap_or_else(|| panic!("{query:?} finds nothing"))
            .to_string()
    }

    #[test]
    fn a_command_is_found_by_its_path() {
        for query in [
            "tasks ls",
            "mise tasks ls",
            "mise tasks ls --json",
            "TASKS LS",
        ] {
            assert_eq!(first(query), "tasks ls", "{query:?}");
        }
        assert_eq!(first("install"), "install");
        assert_eq!(first("mise install node@22"), "install");
    }

    #[test]
    fn a_command_line_gets_only_that_command_and_its_subcommands() {
        assert_eq!(paths(&answer("mise install node@22")), ["install"]);
        let answer = answer("mise config");
        assert_eq!(paths(&answer)[0], "config");
        assert!(paths(&answer).contains(&"config get"));
        assert!(paths(&answer).iter().all(|p| p.starts_with("config")));
        assert!(answer["note"].is_null(), "{answer}");
    }

    #[test]
    fn a_flags_value_is_not_the_command() {
        for query in [
            "mise -C ls uninstall node",
            "mise --cd ls uninstall node",
            "mise -qC ls uninstall node",
            "mise -Cls uninstall node",
            "mise --cd=ls uninstall node",
            "mise -q uninstall --cd ls node",
            "mise -C 'my ls' uninstall node",
            "mise --cd=\"my ls\" uninstall node",
            "mise -C 'my ls' uninstall node # it's old",
        ] {
            let answer = answer(query);
            assert_eq!(paths(&answer), ["uninstall"], "{query:?}");
            assert_eq!(answer["commands"][0]["effect"], "destructive");
        }
        assert_eq!(first("mise tasks -C ls ls"), "tasks ls");
    }

    #[test]
    fn a_line_is_split_at_what_separates_its_words() {
        let split = |line, is_posix| split_line(line, is_posix).join("|");
        assert_eq!(split(r"-C my\ ls  rm", true), "-C|my ls|rm");
        assert_eq!(split(r"-C C:\ls\ rm", false), r"-C|C:\ls\|rm");
        assert_eq!(split(r#"-C"my ls" rm"#, true), "-Cmy ls|rm");
        assert_eq!(split(r#"-C"my ls" rm"#, false), "-Cmy ls|rm");
        assert_eq!(split(r#"-C "C:\my ls\" rm"#, false), r"-C|C:\my ls\|rm");
        assert_eq!(split("--cd='my ls' rm", true), "--cd=my ls|rm");
        assert_eq!(split(r#"-C "a\" ls \"b" rm"#, true), r#"-C|a" ls "b|rm"#);
        assert_eq!(split(r#"-C "a\\" rm"#, true), r"-C|a\|rm");
        assert_eq!(split(r"-C 'a\' rm", true), r"-C|a\|rm");
        assert_eq!(split("  ", true), "");
        // None of these is valid for a shell.
        assert_eq!(split("the project's tasks", true), "the|project's|tasks");
        assert_eq!(split(r"-C my\ ls it's", true), "-C|my ls|it's");
        assert_eq!(split(r#"-C "a\" ls" it's"#, true), r#"-C|a" ls|it's"#);
    }

    #[test]
    fn words_after_a_double_dash_are_arguments() {
        let answer = answer("mise tasks -- rm");
        assert_eq!(answer["commands"][0]["command"], "tasks");
        assert_eq!(answer["commands"][0]["effect"], "read");
    }

    #[test]
    fn a_word_that_is_no_command_runs_a_task() {
        let answer = answer("mise build");
        assert_eq!(answer["commands"][0]["command"], "run");
        assert!(answer["commands"][0].get("effect").is_none(), "{answer}");
    }

    #[test]
    fn filler_is_not_a_command() {
        for word in FILLER {
            assert!(!ROOT.subcommands.contains_key(*word), "{word}");
        }
    }

    #[test]
    fn a_command_is_found_by_its_aliases() {
        assert_eq!(first("mise i node"), "install");
        assert_eq!(first("mise t ls"), "tasks ls");
        let answer = answer("rm");
        let unuse = answer["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["command"] == "unuse")
            .unwrap();
        assert!(
            unuse["aliases"].as_array().unwrap().contains(&json!("rm")),
            "{unuse}"
        );
    }

    #[test]
    fn a_command_is_found_by_what_it_does() {
        for (query, command) in [
            ("remove tool", "uninstall"),
            ("how do I remove an installed tool", "uninstall"),
            ("unused versions", "prune"),
            ("list tasks", "tasks ls"),
            ("list this project's tasks", "tasks ls"),
            ("environment variables", "set"),
            ("environment variables", "env"),
            ("delete a tool", "uninstall"),
            ("update tools", "upgrade"),
            ("add a tool to the project", "use"),
        ] {
            let answer = answer(query);
            assert!(
                paths(&answer).contains(&command),
                "{query:?}: {:?}",
                paths(&answer)
            );
        }
    }

    #[test]
    fn the_command_the_query_is_about_comes_first() {
        assert_eq!(first("how do I run a task"), "run");
        assert_eq!(first("upgrade tools"), "upgrade");
        assert_eq!(first("list installed tools"), "ls");
    }

    #[test]
    fn every_match_keeps_its_effect() {
        let answer = answer("prune");
        let prune = &answer["commands"][0];
        assert_eq!(prune["command"], "prune");
        assert_eq!(prune["effect"], "destructive");
    }

    #[test]
    fn an_exact_hidden_command_is_found_and_marked() {
        let answer = answer("mise hook-env -s bash");
        assert_eq!(answer["commands"][0]["command"], "hook-env");
        assert_eq!(answer["commands"][0]["hidden"], true);
        // Words alone do not turn up what help hides.
        assert!(
            !paths(&super::list(&ROOT, Some("launchd agents"), false))
                .contains(&"bootstrap launchd")
        );
    }

    #[test]
    fn words_that_no_command_has_together_match_the_closest() {
        let answer = answer("install zzzz");
        assert_eq!(paths(&answer)[0], "install");
        assert!(answer["note"].is_string(), "{answer}");
    }

    #[test]
    fn no_match_says_what_there_is() {
        for query in ["zzzz", "??"] {
            let answer = answer(query);
            assert!(paths(&answer).is_empty(), "{answer}");
            assert!(answer["note"].is_string(), "{answer}");
            let top_level = answer["top_level"].as_array().unwrap();
            assert!(top_level.contains(&json!("install")), "{answer}");
            assert!(!top_level.contains(&json!("hook-env")), "{answer}");
            assert!(answer.to_string().len() < 1500, "{answer}");
        }
    }

    #[test]
    fn a_broad_query_is_cut_and_says_so() {
        let answer = answer("bootstrap");
        assert_eq!(paths(&answer).len(), MAX_MATCHES);
        assert_eq!(paths(&answer)[0], "bootstrap");
        let note = answer["note"].as_str().unwrap();
        assert!(note.contains("more commands match"), "{note}");
    }

    #[test]
    fn a_blank_query_lists_everything() {
        assert_eq!(list(&ROOT, Some(" "), false), list(&ROOT, None, false));
    }

    #[test]
    fn empty_fields_are_left_out() {
        let answer = list(&ROOT, None, true);
        for command in answer["commands"].as_array().unwrap() {
            for (key, value) in command.as_object().unwrap() {
                let empty = value.is_null()
                    || value == false
                    || value == ""
                    || value.as_array().is_some_and(Vec::is_empty);
                assert!(!empty, "{key}: {command}");
            }
        }
    }
}
