use std::io::{BufRead, IsTerminal};
use std::sync::Mutex;

use demand::{Confirm, Dialog, DialogButton};

use crate::ctrlc;
use crate::multi_progress_report::MultiProgressReport;
use crate::theme::get_theme;
use mise_util::env;

static MUTEX: Mutex<()> = Mutex::new(());

/// Turns every confirmation into [`Confirmation::Unavailable`] without reading
/// the terminal: the `prompt = false` setting, for a PTY nobody is watching.
pub fn set_prompts_disabled(disabled: bool) {
    env::set_prompts_disabled(disabled);
}

fn prompts_disabled() -> bool {
    env::prompts_disabled()
}

static SKIP_PROMPT: Mutex<bool> = Mutex::new(false);

/// The outcome of a confirmation prompt.
///
/// A plain `bool` cannot say the difference between a user who declined and a
/// prompt that was never answerable, so every caller that acted on "no" had to
/// re-derive the difference for itself -- and one that forgot silently attributed
/// a decision to someone who never made one. Carrying it in the return type is
/// what keeps that from being expressible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIs)]
pub enum Confirmation {
    Yes,
    No,
    /// The prompt was displayed, but stdin reached EOF before an answer was
    /// supplied. This is still a safe refusal, but it is not a user decision.
    Unanswered,
    /// The question never reached anyone: nothing was drawable on stderr, or
    /// mise is generating usage/completions.
    Unavailable,
}

/// Whether a [`Dialog`] can actually be answered.
///
/// `demand` defines interactive as stdin *and* stderr ([`demand::tty::is_tty`]),
/// and [`Confirm`] honors that -- but [`Dialog`] has no non-tty branch, so it
/// drives `Term::stderr().read_key()` unconditionally. When stderr is a terminal
/// and stdin is not (`docker run -t` without `-i`, a `script`-wrapped CI step,
/// `mise env < /dev/null`), `console` falls back to `/dev/tty` and either fails
/// with `ENXIO` -- burying the caller's real error under an errno -- or blocks
/// forever on a keypress nobody is there to type. Checking both ends keeps a
/// dialog from being drawn when nothing can answer it.
///
/// Deliberately private: callers learn that nobody could be asked from
/// [`Confirmation::Unavailable`], never by re-deriving it here.
fn can_prompt_dialog() -> bool {
    dialog_prompt_allowed(
        console::user_attended_stderr(),
        std::io::stdin().is_terminal(),
        env::__USAGE.is_some(),
    )
}

/// The decision behind [`can_prompt_dialog`], split out so it can be tested
/// without manipulating the process's file descriptors.
fn dialog_prompt_allowed(stderr_tty: bool, stdin_tty: bool, usage: bool) -> bool {
    stderr_tty && stdin_tty && !usage
}

/// [`Dialog`] and [`Confirm`] hide the cursor while they render and restore it on
/// submit and on Escape, but not when the read itself fails -- which leaves the
/// terminal with an invisible cursor. Failures here are ignored: the error that
/// got us here is the one worth reporting.
fn restore_cursor() {
    let _ = console::Term::stderr().show_cursor();
}

pub fn confirm<S: Into<String>>(message: S) -> jdx_err::Result<Confirmation> {
    confirm_with_default(message, true)
}

pub fn confirm_with_default<S: Into<String>>(
    message: S,
    default_yes: bool,
) -> jdx_err::Result<Confirmation> {
    confirm_with_labels(message, default_yes, None, None)
}

/// Whether [`confirm_on_terminal`] can reach a person, for a command that has to
/// know before it starts work that ends in such a question.
pub fn can_confirm_on_terminal() -> bool {
    !prompts_disabled() && can_prompt_dialog() && !*env::IS_CI && !*env::AI_AGENT
}

/// Like [`confirm_with_default`], but only a person at a terminal can answer:
/// with stdin or stderr not a terminal, in CI or under an AI agent it returns
/// [`Confirmation::Unavailable`] without reading stdin. For approvals of code
/// that runs on the host, which must not be granted by a line piped in as
/// some command's input, nor by a CI step or an agent given a terminal. Like
/// every confirmation, the `yes` setting never answers it. This is the rule
/// jdix-ui's prompts follow.
pub fn confirm_on_terminal<S: Into<String>>(
    message: S,
    default_yes: bool,
) -> jdx_err::Result<Confirmation> {
    if !can_confirm_on_terminal() {
        DECLINED.store(true, std::sync::atomic::Ordering::Relaxed);
        return Ok(Confirmation::Unavailable);
    }
    confirm_with_default(message, default_yes)
}

/// Like [`confirm_with_default`], with optional custom labels for the two
/// answers. Typed answers (`y`/`n`) are accepted regardless of the labels, so
/// relabeling a prompt never breaks scripts that pipe an answer in.
pub fn confirm_with_labels<S: Into<String>>(
    message: S,
    default_yes: bool,
    yes_label: Option<&str>,
    no_label: Option<&str>,
) -> jdx_err::Result<Confirmation> {
    let answer = ask_confirm(message, default_yes, yes_label, no_label)?;
    if skips_work(answer) {
        DECLINED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(answer)
}

/// Callers skip the work on any answer but yes: no, EOF before an answer,
/// or no one to ask.
fn skips_work(answer: Confirmation) -> bool {
    !answer.is_yes()
}

static DECLINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a confirmation in this process got any answer but yes (no, no
/// answer, or no one to ask), so a command that carries on (`mise bootstrap`)
/// does not report the skipped work as done.
pub fn any_declined() -> bool {
    DECLINED.load(std::sync::atomic::Ordering::Relaxed)
}

fn ask_confirm<S: Into<String>>(
    message: S,
    default_yes: bool,
    yes_label: Option<&str>,
    no_label: Option<&str>,
) -> jdx_err::Result<Confirmation> {
    let _lock = MUTEX.lock().unwrap(); // Prevent multiple prompts at once
    ctrlc::show_cursor_after_ctrl_c();

    if prompts_disabled() || !console::user_attended_stderr() || env::__USAGE.is_some() {
        return Ok(Confirmation::Unavailable);
    }
    let message = message.into();
    // Held across both branches below: a prompt written to stderr is just as
    // easily overwritten by progress redraws when it is read from a pipe as when
    // it is read from the terminal. The guard is a no-op when no report is active.
    let _progress_pause = MultiProgressReport::try_get().map(|report| report.pause_progress());
    // Deliberately not `can_prompt_dialog()`: `Confirm` does have a non-tty
    // branch, so `echo y | mise ...` is a supported way to answer. What it cannot
    // do is tell EOF from a bare newline -- it discards the 0-byte return of
    // `read_line` and applies the default -- so `mise implode < /dev/null` would
    // answer "yes" to every deletion. Read the line here instead, so that no
    // answer means no.
    if !std::io::stdin().is_terminal() {
        return read_confirm_from_stdin(&message, default_yes, yes_label, no_label);
    }
    let theme = get_theme();
    let mut confirm = Confirm::new(message).selected(default_yes);
    if let Some(label) = yes_label {
        confirm = confirm.affirmative(label);
    }
    if let Some(label) = no_label {
        confirm = confirm.negative(label);
    }
    let result = confirm
        .theme(&theme)
        .run()
        .inspect_err(|_| restore_cursor())?;
    Ok(if result {
        Confirmation::Yes
    } else {
        Confirmation::No
    })
}

/// Prints `message` to stderr and reads a single answer from a non-terminal
/// stdin, which is what makes `echo y | mise ...` work without letting an
/// unanswered prompt (EOF) count as consent.
fn read_confirm_from_stdin(
    message: &str,
    default_yes: bool,
    yes_label: Option<&str>,
    no_label: Option<&str>,
) -> jdx_err::Result<Confirmation> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    match (yes_label, no_label) {
        (None, None) => safe_eprintln!("{message} {hint}"),
        _ => safe_eprintln!(
            "{message} {hint} (y = {}, n = {})",
            yes_label.unwrap_or("Yes"),
            no_label.unwrap_or("No")
        ),
    }
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line)?;
    // A 0-byte read is EOF, which is the case `demand` cannot distinguish.
    let answer = (read > 0).then_some(line.as_str());
    parse_confirm_answer(answer, default_yes)
}

/// Interprets one typed answer, matching what `demand`'s own non-tty branch
/// accepted: any prefix of "yes" or "no", an empty line for the default, and an
/// error for anything else -- silently rereading what someone typed as "no" would
/// be worse than telling them it was not understood.
///
/// `None` means stdin reached EOF without an answer -- the one case `demand`
/// gets wrong (it applies the default) and the reason this exists.
fn parse_confirm_answer(line: Option<&str>, default_yes: bool) -> jdx_err::Result<Confirmation> {
    let Some(line) = line else {
        return Ok(Confirmation::Unanswered);
    };
    let answer = line.trim().to_lowercase();
    if answer.is_empty() {
        return Ok(default_answer(default_yes));
    }
    if "yes".starts_with(&answer) {
        Ok(Confirmation::Yes)
    } else if "no".starts_with(&answer) {
        Ok(Confirmation::No)
    } else {
        jdx_err::bail!("expected y/yes or n/no, got {:?}", line.trim())
    }
}

fn default_answer(default_yes: bool) -> Confirmation {
    if default_yes {
        Confirmation::Yes
    } else {
        Confirmation::No
    }
}

/// Confirmation for an operation that cannot be undone. Nobody to ask, or no
/// answer, is an error that names `--yes`: never a silent skip, never a hang.
/// Callers handle `--yes`/`MISE_YES` before asking.
pub fn confirm_destructive<S: Into<String>>(message: S, command: &str) -> jdx_err::Result<bool> {
    match confirm_with_default(message, false)? {
        Confirmation::Yes => Ok(true),
        Confirmation::No => Ok(false),
        Confirmation::Unanswered | Confirmation::Unavailable => jdx_err::bail!(
            "{command} requires confirmation but there was nobody to ask; pass --yes to proceed non-interactively"
        ),
    }
}

/// Whether a command should ask before it changes something: neither its own `--yes` flag
/// (`yes`) nor the global one (`mise --yes ...`, `MISE_YES`, the `yes` setting) has answered,
/// and there is a terminal to draw the question on.
pub fn should_ask(yes: bool) -> bool {
    !yes && !mise_settings::Settings::get().yes && console::user_attended_stderr()
}

/// Like [`confirm`] for a caller that treats "no" as "skip this step": a question nobody
/// could be asked (`prompt = false`) is an error that names `--yes`, not a silent skip.
pub fn confirm_or_fail<S: Into<String>>(message: S, command: &str) -> jdx_err::Result<bool> {
    // `MISE_YES` and the `yes` setting are an answer given in advance, used only when there
    // is nobody to ask: an attended terminal is still asked, as before. Answering here,
    // before `confirm`, keeps an approved step from counting as declined.
    let can_ask = !prompts_disabled() && console::user_attended_stderr() && env::__USAGE.is_none();
    if !can_ask && mise_settings::Settings::get().yes {
        return Ok(true);
    }
    match confirm(message)? {
        Confirmation::Yes => Ok(true),
        Confirmation::No | Confirmation::Unanswered => Ok(false),
        Confirmation::Unavailable => jdx_err::bail!(
            "{command} requires confirmation but there was nobody to ask; pass --yes to proceed non-interactively"
        ),
    }
}

pub fn confirm_with_all<S: Into<String>>(message: S) -> jdx_err::Result<Confirmation> {
    let _lock = MUTEX.lock().unwrap(); // Prevent multiple prompts at once
    ctrlc::show_cursor_after_ctrl_c();

    if prompts_disabled() || !can_prompt_dialog() {
        return Ok(Confirmation::Unavailable);
    }

    let mut skip_prompt = SKIP_PROMPT.lock().unwrap();
    if *skip_prompt {
        return Ok(Confirmation::Yes);
    }

    let _progress_pause = MultiProgressReport::try_get().map(|report| report.pause_progress());
    let theme = get_theme();
    let answer = Dialog::new(message)
        .buttons(vec![
            DialogButton::new("Yes"),
            DialogButton::new("No"),
            DialogButton::new("All"),
        ])
        .selected_button(1)
        .theme(&theme)
        .run()
        .inspect_err(|_| restore_cursor())?;

    if answer == "All" {
        *skip_prompt = true;
    }
    Ok(dialog_answer(&answer))
}

/// Maps a [`Dialog`] button label to an answer. "All" is a "yes" that also
/// latches [`SKIP_PROMPT`]; the latching is the caller's job so this stays pure.
fn dialog_answer(answer: &str) -> Confirmation {
    match answer {
        "Yes" | "All" => Confirmation::Yes,
        _ => Confirmation::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_answer_but_yes_counts_as_declined() {
        assert!(!skips_work(Confirmation::Yes));
        assert!(skips_work(Confirmation::No));
        assert!(skips_work(Confirmation::Unanswered));
        assert!(skips_work(Confirmation::Unavailable));
    }

    #[test]
    fn dialog_needs_both_ends_of_the_terminal() {
        // A dialog is drawn on stderr and read from the terminal, so anything
        // less than both ends means nothing can answer it.
        assert!(dialog_prompt_allowed(true, true, false));
        assert!(!dialog_prompt_allowed(false, true, false));
        assert!(!dialog_prompt_allowed(true, false, false));
        assert!(!dialog_prompt_allowed(false, false, false));
    }

    #[test]
    fn dialog_never_shown_while_generating_usage() {
        // Completion/usage generation must never block on a prompt, even from a
        // terminal.
        assert!(!dialog_prompt_allowed(true, true, true));
        assert!(!dialog_prompt_allowed(false, true, true));
        assert!(!dialog_prompt_allowed(true, false, true));
        assert!(!dialog_prompt_allowed(false, false, true));
    }

    #[test]
    fn eof_is_not_consent() {
        // The prompt was displayed, but nobody answered. This remains distinct
        // from both an explicit decline and a prompt that could not be shown.
        assert_eq!(
            parse_confirm_answer(None, true).unwrap(),
            Confirmation::Unanswered
        );
        assert_eq!(
            parse_confirm_answer(None, false).unwrap(),
            Confirmation::Unanswered
        );
    }

    #[test]
    fn empty_line_takes_the_default() {
        for line in ["", "\n", "  \n"] {
            assert_eq!(
                parse_confirm_answer(Some(line), true).unwrap(),
                Confirmation::Yes
            );
            assert_eq!(
                parse_confirm_answer(Some(line), false).unwrap(),
                Confirmation::No
            );
        }
    }

    #[test]
    fn explicit_answers_override_the_default() {
        // Any prefix of the label answers, as `demand`'s own non-tty branch did.
        for line in ["y\n", "Y", "ye", "yes", "YES\n"] {
            assert_eq!(
                parse_confirm_answer(Some(line), false).unwrap(),
                Confirmation::Yes
            );
        }
        for line in ["n\n", "N", "no", "No\n"] {
            assert_eq!(
                parse_confirm_answer(Some(line), true).unwrap(),
                Confirmation::No
            );
        }
    }

    #[test]
    fn all_answers_yes() {
        assert_eq!(dialog_answer("Yes"), Confirmation::Yes);
        assert_eq!(dialog_answer("All"), Confirmation::Yes);
        assert_eq!(dialog_answer("No"), Confirmation::No);
        // Escape and anything unrecognized decline rather than proceed.
        assert_eq!(dialog_answer(""), Confirmation::No);
    }

    #[test]
    fn unrecognized_answers_are_an_error() {
        // Not silently a "no": the user typed something, and guessing at it is
        // how a decline gets attributed to someone who never made one.
        for line in ["maybe", "1", "yep", "sure\n"] {
            assert!(parse_confirm_answer(Some(line), true).is_err());
            assert!(parse_confirm_answer(Some(line), false).is_err());
        }
    }

    #[test]
    fn unattended_destructive_confirmation_errors() {
        // test harnesses capture stderr, so nobody can be asked
        if console::user_attended_stderr() {
            return;
        }
        let err = confirm_destructive("delete?", "mise thing").unwrap_err();
        assert!(err.to_string().contains("--yes"), "{err}");
    }
}
