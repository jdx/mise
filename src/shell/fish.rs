#![allow(unknown_lints)]
use std::borrow::Cow;
use std::fmt::{Display, Formatter};

use crate::config::Settings;
use crate::env::{self};
use crate::shell::{self, ActivateOptions, Shell};
use indoc::formatdoc;
use itertools::Itertools;

#[derive(Default)]
pub(super) struct Fish {}

impl Fish {}

impl Shell for Fish {
    fn activate(&self, opts: ActivateOptions) -> String {
        let exe = opts.exe;
        let flags = opts.flags;

        let exe = exe.to_string_lossy();
        let exe = escape(crate::windows_posix::executable_for_shell(&exe));
        let description = "'Update mise environment when changing directories'";
        let mut out = String::new();

        out.push_str(&shell::build_deactivation_script(self));

        out.push_str(&self.format_activate_prelude(&opts.prelude));
        let completions = if opts.completions {
            out.push_str(indoc::indoc! {r#"
                set -g __mise_completions
                if status is-interactive
                    set -g -- __mise_completions --completions
                end
            "#});
            " $__mise_completions"
        } else {
            ""
        };

        // much of this is from direnv
        // https://github.com/direnv/direnv/blob/cb5222442cb9804b1574954999f6073cc636eff0/internal/cmd/shell_fish.go#L14-L36
        out.push_str(&formatdoc! {r#"
            set -gx MISE_SHELL fish
            if not set -q __MISE_ORIG_PATH
                set -gx __MISE_ORIG_PATH $PATH
            end

            function mise
              if test (count $argv) -eq 0
                command {exe}
                return
              end

              set command $argv[1]
              set -e argv[1]

              if contains -- --help $argv
                command {exe} "$command" $argv
                return $status
              end

              switch "$command"
              case deactivate shell sh
                # if help is requested, don't eval
                if contains -- -h $argv
                  command {exe} "$command" $argv
                else if contains -- --help $argv
                  command {exe} "$command" $argv
                else
                  source (command {exe} "$command" $argv |psub)
                end
              case '*'
                command {exe} "$command" $argv
              end
            end
        "#});

        if !opts.no_hook_env {
            out.push_str(&formatdoc! {r#"

            function __mise_env_eval --description {description};
                {exe} hook-env{flags}{completions} --shell-pid $fish_pid -s fish $argv | source;

                if test "$mise_fish_mode" != "disable_arrow";
                    function __mise_cd_hook --on-variable PWD --description {description};
                        if test "$mise_fish_mode" = "eval_after_arrow";
                            set -g __mise_env_again 0;
                        else;
                            {exe} hook-env{flags}{completions} --shell-pid $fish_pid -s fish | source;
                        end;
                    end;
                end;
            end;

            function __mise_env_eval_on_prompt --on-event fish_prompt --description {description};
                if set -q __mise_skip_first_prompt_pwd;
                    set -l activate_pwd "$__mise_skip_first_prompt_pwd";
                    set -e __mise_skip_first_prompt_pwd;
                    if test "$PWD" = "$activate_pwd";
                        return;
                    end;
                end;

                __mise_env_eval;
            end;

            function __mise_env_eval_2 --on-event fish_preexec --description {description};
                if set -q __mise_env_again;
                    set -e __mise_env_again;
                    {exe} hook-env{flags}{completions} --shell-pid $fish_pid -s fish | source;
                    echo;
                end;

                if test "$mise_fish_mode" = "eval_after_arrow";
                    functions --erase __mise_cd_hook;
                end;
            end;

            # `mise activate fish | source` leaves the drained pipe on stdin here, so hand
            # commands run by `hook-env`, such as `tty`, the terminal from stderr instead.
            if not isatty stdin; and isatty stderr;
                __mise_env_eval --force <&2;
            else;
                __mise_env_eval --force;
            end;
            set -g __mise_skip_first_prompt_pwd "$PWD"
        "#});
        }
        if Settings::get().not_found_auto_install {
            out.push_str(&formatdoc! {r#"
            if functions -q fish_command_not_found; and not functions -q __mise_fish_command_not_found
                functions -e __mise_fish_command_not_found
                functions -c fish_command_not_found __mise_fish_command_not_found
            end

            function fish_command_not_found
                if string match -qrv -- '^(?:.*/)?(?:mise|mise-[^/]*)$' $argv[1] &&
                    {exe} hook-not-found -s fish -- $argv[1]
                    {exe} hook-env{flags}{completions} --shell-pid $fish_pid -s fish | source
                else if functions -q __mise_fish_command_not_found
                    __mise_fish_command_not_found $argv
                else
                    __fish_default_command_not_found_handler $argv
                end
            end
            "#});
        }

        out
    }

    fn deactivate(&self) -> String {
        formatdoc! {r#"
          functions --erase __mise_env_eval
          functions --erase __mise_env_eval_on_prompt
          functions --erase __mise_env_eval_2
          functions --erase __mise_cd_hook
          functions --erase mise
          set -e __mise_skip_first_prompt_pwd
          set -e MISE_SHELL
          set -e __MISE_DIFF
          set -e __MISE_SESSION
        "#}
    }

    fn set_env(&self, key: &str, v: &str) -> String {
        if !is_fish_name(key) {
            debug!("not exporting {key:?}: it is not a fish variable name");
            return String::new();
        }
        if cfg!(windows) && key == "__MISE_ORIG_PATH" {
            // An opaque native snapshot, not a Fish path list. MSYS must not
            // reinterpret it before mise reads it back.
            return format!("set --unpath -gx __MISE_ORIG_PATH {}\n", escape(v.into()));
        }
        let k = if env::is_path_key(key) {
            "PATH".into()
        } else {
            escape(key.into())
        };
        // Fish keeps PATH as a list, so the value is split on the host's separator -- `;` on
        // Windows, `:` on unix -- the way `prepend_env` below already does it. Splitting on `:`
        // unconditionally severed every Windows drive letter from its path, and matching on the
        // literal name missed `Path`, which is how Windows itself spells it.
        //
        // Empty entries are dropped, as they are in `prepend_env` and in `env::split_colon_list`:
        // an empty element of a fish list is the current directory, and a Windows PATH ending in
        // `;` -- the usual shape -- yields one from `split_paths`.
        if env::is_path_key(key) || !cfg!(windows) && key == "__MISE_ORIG_PATH" {
            let paths = crate::windows_posix::windows_path_entries_for_shell(v)
                .into_iter()
                .filter_map(|p| {
                    if p.is_empty() {
                        None
                    } else {
                        Some(escape(p.into()))
                    }
                })
                .join(" ");
            format!("set -gx {k} {paths}\n")
        } else {
            let v = if key == "MANPATH" {
                crate::windows_posix::windows_manpath_for_shell(v)
            } else {
                v.into()
            };
            let v = escape(v);
            format!("set -gx {k} {v}\n")
        }
    }

    fn prepend_env(&self, key: &str, value: &str) -> String {
        if !is_fish_name(key) {
            debug!("not exporting {key:?}: it is not a fish variable name");
            return String::new();
        }
        let k = escape(key.into());

        match key {
            env_key if env::is_path_key(env_key) => {
                crate::windows_posix::windows_path_entries_for_shell(value)
                    .into_iter()
                    .filter_map(|path| {
                        if path.is_empty() {
                            None
                        } else {
                            Some(format!(
                                "fish_add_path --global --path {}\n",
                                escape(path.into())
                            ))
                        }
                    })
                    .collect::<String>()
            }
            _ => {
                let v = escape(value.into());
                format!("set -gx {k} {v} ${k}\n")
            }
        }
    }

    fn move_prepend_env(&self, key: &str, value: &str) -> String {
        match key {
            env_key if env::is_path_key(env_key) => {
                crate::windows_posix::windows_path_entries_for_shell(value)
                    .into_iter()
                    .filter_map(|path| {
                        if path.is_empty() {
                            None
                        } else {
                            Some(format!(
                                "fish_add_path --global --move --path {}\n",
                                escape(path.into())
                            ))
                        }
                    })
                    .collect::<String>()
            }
            _ => self.prepend_env(key, value),
        }
    }

    fn supports_move_path(&self) -> bool {
        true
    }

    fn unset_env(&self, k: &str) -> String {
        if !is_fish_name(k) {
            return String::new();
        }
        format!("set -e {k}\n", k = escape(k.into()))
    }

    fn set_alias(&self, name: &str, cmd: &str) -> String {
        let name = escape(name.into());
        let cmd = escape(cmd.into());
        format!("complete -e {name}\nalias {name} {cmd}\n")
    }

    fn unset_alias(&self, name: &str) -> String {
        let name = escape(name.into());
        format!("complete -e {name}\nfunctions -e {name}\n")
    }
}

impl Display for Fish {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "fish")
    }
}

/// Whether fish can hold `name` as a variable: one or more letters, digits and `_`, in any
/// order. fish refuses any other name with an error at every prompt, and reads `x[1]` as an
/// element of `x`. Names come from env files and `[env]` tables, which take any string, so one
/// fish could not hold is left out of the script.
fn is_fish_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c == '_' || c.is_alphanumeric())
}

/// Quote `input` for fish, leaving it bare when it needs no quoting.
///
/// Inside `'...'` fish reads exactly two escapes: `\'` is a quote and `\\` is a backslash. Any
/// other backslash, and everything else including a newline, is literal.
/// `shell_escape::unix::escape` was writing bash's rules instead -- `'` as `'\''` and a
/// backslash copied through unchanged -- so a value holding `\'` came out as `'…\'\''…'`, which
/// fish reads as two escaped quotes and then the end of the string, and whatever followed ran
/// as commands when the output was sourced. A value ending in `\` left its string open.
///
/// A backslash is doubled only where fish would otherwise read it as an escape: before a `\`,
/// before a `'`, or at the end of the value, where it would escape the closing quote. Any other
/// backslash is already literal, so a Windows path is written exactly as before.
///
/// The signature is `shell_escape`'s so the call sites are unchanged.
pub fn escape(input: Cow<'_, str>) -> Cow<'_, str> {
    if !input.is_empty() && !input.contains(needs_quoting) {
        return input;
    }
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => out.push_str("\\'"),
            '\\' if matches!(chars.peek(), None | Some('\\' | '\'')) => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('\'');
    Cow::Owned(out)
}

/// Whether `ch` forces its string to be quoted.
///
/// Deliberately the set `shell_escape` used, not fish's own bareword set. Quoting something fish
/// would have accepted bare is harmless, and keeping the decision fixed means this change is
/// only about how a quoted value is written.
fn needs_quoting(ch: char) -> bool {
    !matches!(ch, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '=' | '/' | ',' | '.' | '+')
}

#[cfg(all(test, not(windows)))]
mod tests {
    use insta::assert_snapshot;
    use std::path::Path;
    use test_log::test;

    use crate::test::replace_path;

    use super::*;

    #[test]
    fn test_activate() {
        // Unset __MISE_ORIG_PATH to avoid PATH restoration logic in output
        unsafe {
            std::env::remove_var("__MISE_ORIG_PATH");
            std::env::remove_var("__MISE_DIFF");
        }

        let fish = Fish::default();
        let exe = Path::new("/some/dir/mise");
        let opts = ActivateOptions {
            exe: exe.to_path_buf(),
            flags: " --status".into(),
            no_hook_env: false,
            completions: false,
            prelude: vec![],
        };
        assert_snapshot!(fish.activate(opts));
    }

    #[test]
    fn test_set_env() {
        assert_snapshot!(Fish::default().set_env("FOO", "1"));
    }

    /// The regression guard for the Windows fix. On unix `env::split_paths` splits on `:` and
    /// `env::is_path_key` is `key == "PATH"`, so both are the identity on what this did before --
    /// the only unix output that moves is a value with an empty segment, pinned below. Written
    /// out rather than snapshotted so the expected string is next to the claim.
    #[test]
    fn a_colon_list_still_becomes_one_fish_element_per_directory() {
        assert_eq!(
            Fish::default().set_env("PATH", "/some/dir:/2/dir"),
            "set -gx PATH /some/dir /2/dir\n"
        );
    }

    /// `Path` is PATH on Windows and a variable of its own on unix -- which is the distinction
    /// `env::is_path_key` exists to make. Without this, folding every spelling everywhere would
    /// look like a fix.
    #[test]
    fn another_spelling_of_path_is_not_path_here() {
        assert_eq!(
            Fish::default().set_env("Path", "/a:/b"),
            "set -gx Path '/a:/b'\n"
        );
    }

    /// The one place unix output does move. An empty element of a fish list is the current
    /// directory, so `PATH=/a::/b` used to put the cwd on PATH; `prepend_env` below and
    /// `env::split_colon_list` already drop these.
    #[test]
    fn an_empty_segment_does_not_become_the_current_directory() {
        assert_eq!(
            Fish::default().set_env("PATH", "/a::/b"),
            "set -gx PATH /a /b\n"
        );
    }

    #[test]
    fn original_path_is_emitted_as_a_fish_path_list() {
        assert_eq!(
            Fish::default().set_env("__MISE_ORIG_PATH", "/a path:/say'hi"),
            concat!(r"set -gx __MISE_ORIG_PATH '/a path' '/say\'hi'", "\n")
        );
    }

    /// A directory name reaches `set_env` through `JAVA_HOME`, `PATH` and the hook variables
    /// `MISE_ORIGINAL_CWD`/`MISE_PREVIOUS_DIR`, and a `\'` in it was written as `\'\''`: fish
    /// read that as two escaped quotes and a closing one, and ran the rest of the value. Now
    /// the backslash is doubled and the quote escaped, so fish reads back exactly the value.
    #[test]
    fn a_backslash_before_a_quote_stays_inside_the_string() {
        assert_eq!(
            Fish::default().set_env("FOO", r"x\'; touch PWNED; #"),
            concat!(r"set -gx FOO 'x\\\'; touch PWNED; #'", "\n")
        );
        assert_eq!(
            Fish::default().prepend_env("PATH", r"/c\'; touch PWNED; #/bin"),
            concat!(
                r"fish_add_path --global --path '/c\\\'; touch PWNED; #/bin'",
                "\n"
            )
        );
    }

    /// The other shape of the same bug: a value ending in `\` used to leave its string open, so
    /// the next emitted line was swallowed into it.
    #[test]
    fn a_trailing_backslash_does_not_leave_the_string_open() {
        assert_eq!(
            Fish::default().set_env("FOO", r"ends\"),
            concat!(r"set -gx FOO 'ends\\'", "\n")
        );
    }

    /// A backslash fish would not read as an escape is written as it is.
    #[test]
    fn other_backslashes_are_left_alone() {
        assert_eq!(escape(r"a\b\\c".into()), r"'a\b\\\c'");
    }

    #[test]
    fn test_prepend_env() {
        let sh = Fish::default();
        assert_snapshot!(replace_path(&sh.prepend_env("PATH", "/some/dir:/2/dir")));
    }

    #[test]
    fn test_move_prepend_env() {
        let sh = Fish::default();
        assert_snapshot!(replace_path(
            &sh.move_prepend_env("PATH", "/some/dir:/2/dir")
        ));
    }

    #[test]
    fn test_unset_env() {
        assert_snapshot!(Fish::default().unset_env("FOO"));
    }

    #[test]
    fn a_name_that_is_not_a_fish_variable_is_left_out() {
        let sh = Fish::default();
        for name in [
            "DIRSTACK[$(touch marker)]",
            "x[1]",
            "a.b",
            "a-b",
            "A:B",
            "a b",
            "a\u{0301}",
            "a\u{200d}",
            "",
        ] {
            assert_eq!(sh.set_env(name, "1"), "", "{name:?}");
            assert_eq!(sh.prepend_env(name, "/dir"), "", "{name:?}");
            assert_eq!(sh.unset_env(name), "", "{name:?}");
        }
        for name in [
            "FOO_1", "_a", "1abc", "9", "é", "Ωmega", "\u{b2}", "a\u{663}",
        ] {
            let k = escape(name.into());
            assert_eq!(sh.set_env(name, "1"), format!("set -gx {k} 1\n"));
            assert_eq!(sh.unset_env(name), format!("set -e {k}\n"));
        }
    }

    #[test]
    fn test_deactivate() {
        let deactivate = Fish::default().deactivate();
        assert_snapshot!(replace_path(&deactivate));
    }
}

/// A sibling of the module above rather than tests inside it: that one is `not(windows)` whole,
/// and Windows is the platform these are about.
#[cfg(all(test, windows))]
mod windows_tests {
    use test_log::test;

    use super::*;

    /// The reproduction. `mise env -s fish` on Windows printed
    /// `set -gx PATH C '\a\bin;C' '\b\bin'` -- every drive letter severed from its path, because
    /// the split was on `:` while a Windows PATH is separated by `;`.
    #[test]
    fn a_windows_path_becomes_one_fish_element_per_directory() {
        assert_eq!(
            Fish::default().set_env("PATH", r"C:\a\bin;C:\b\bin"),
            concat!(r"set -gx PATH 'C:\a\bin' 'C:\b\bin'", "\n")
        );
    }

    /// The other half, and the reason for `env::is_path_key` rather than `key == "PATH"`:
    /// `Path` is how Windows itself writes it, and it names the same variable. Matching on the
    /// literal name left it in the scalar branch as `set -gx Path 'C:\a\bin;C:\b\bin'`.
    #[test]
    fn the_windows_spelling_of_path_takes_the_list_branch_too() {
        assert_eq!(
            Fish::default().set_env("Path", r"C:\a\bin;C:\b\bin"),
            concat!(r"set -gx PATH 'C:\a\bin' 'C:\b\bin'", "\n")
        );
    }

    /// A Windows PATH usually ends in `;`, and `split_paths` yields an empty entry for it --
    /// measured, not assumed. An empty element of a fish list is the current directory.
    #[test]
    fn a_trailing_separator_does_not_add_the_current_directory() {
        assert_eq!(
            Fish::default().set_env("PATH", r"C:\a\bin;"),
            concat!(r"set -gx PATH 'C:\a\bin'", "\n")
        );
    }

    /// The control. Only PATH is a list; any other variable holding a `;` has to survive whole,
    /// or this would read as "mise now splits everything on the path separator".
    #[test]
    fn a_semicolon_in_any_other_variable_is_left_alone() {
        assert_eq!(Fish::default().set_env("FOO", "a;b"), "set -gx FOO 'a;b'\n");
    }
}
