//! Register lazy completion loaders in activated shells, for the commands a packslip
//! release ships a completion for and those `[completions]` declares one for. Nothing
//! here executes a publisher's generator or a declared command; that remains a
//! tab-completion action.

use std::collections::BTreeSet;
use std::sync::Arc;

use usage_rs::complete::Shell;

use crate::config::{Config, Settings};
use crate::toolset::Toolset;

/// Keep native paths intact while passing them through shell source as ASCII.
pub fn encode_spec_path(path: &std::path::Path) -> String {
    use base64::Engine;
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(windows)]
    let bytes: Vec<_> = {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn decode_spec_path(encoded: &str) -> jdx_err::Result<std::path::PathBuf> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded)?;
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(bytes)
    };
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStringExt;
        if !bytes.len().is_multiple_of(2) {
            jdx_err::bail!("invalid completion specification path");
        }
        let (pairs, _) = bytes.as_chunks::<2>();
        let wide: Vec<_> = pairs.iter().map(|b| u16::from_le_bytes(*b)).collect();
        std::ffi::OsString::from_wide(&wide)
    };
    Ok(path.into())
}

/// Drop a zsh registration that is still waiting for `compdef`.
const DROP_PENDING_ZSH: &str = "if typeset -f __mise_pending_completions >/dev/null; then precmd_functions=(\"${(@)precmd_functions:#__mise_pending_completions}\"); unfunction __mise_pending_completions; fi\n";

pub(crate) fn clear(shell: &str) -> &'static str {
    match shell {
        "zsh" => {
            concat!(
                "if typeset -f __mise_pending_completions >/dev/null; then precmd_functions=(\"${(@)precmd_functions:#__mise_pending_completions}\"); unfunction __mise_pending_completions; fi\n",
                "if typeset -f __mise_clear_completions >/dev/null; then __mise_clear_completions; unset -f __mise_clear_completions; fi\n"
            )
        }
        "bash" => {
            "if typeset -f __mise_clear_completions >/dev/null; then __mise_clear_completions; unset -f __mise_clear_completions; fi\n"
        }
        "fish" => {
            "if functions -q __mise_clear_completions; __mise_clear_completions; functions -e __mise_clear_completions; end\n"
        }
        "pwsh" => {
            "if (Test-Path Function:__mise_clear_completions) { __mise_clear_completions; Remove-Item Function:__mise_clear_completions }\n"
        }
        _ => "",
    }
}

pub async fn activate(
    config: &Arc<Config>,
    ts: &Toolset,
    shell: &str,
    session: &mut crate::hook_env::HookEnvSession,
) -> String {
    let Some(completion_shell) = Shell::from_name(shell) else {
        return String::new();
    };
    if !matches!(
        completion_shell,
        Shell::Bash | Shell::Zsh | Shell::Fish | Shell::PowerShell
    ) {
        return String::new();
    }
    let mut commands = BTreeSet::new();
    for (_, tv) in ts.list_current_installed_versions(config) {
        let install = tv.install_path();
        let statement = match super::statement(&install) {
            Ok(Some(statement)) => statement,
            Ok(None) => continue,
            Err(err) => {
                debug!("cannot load completions for {}: {err:#}", tv.short());
                continue;
            }
        };
        let artifact = crate::backend::packslip::selected_artifact(
            &statement,
            &install,
            tv.request.options().get_string("variant").as_deref(),
        );
        for name in super::completed_commands(
            &statement,
            &install,
            completion_shell.as_str(),
            artifact.as_ref(),
        ) {
            if mise_config::completions::is_command_name(name) {
                commands.insert(name.to_string());
            }
        }
    }
    crate::tool_completions::select_commands(
        config,
        ts,
        completion_shell.as_str(),
        &mut commands,
        session,
    )
    .await;
    let settings = Settings::get();
    // Only tool completions can trigger compinit. For mise alone, wait for
    // the shell's usual compinit instead of running it on every startup.
    let compinit = settings.packslip.compinit && !commands.is_empty();
    let builtin = settings.experimental_enabled(&mise_config::experimental::COMPLETIONS)
        && !commands.contains("mise")
        && crate::tool_completions::ensure_not_off(config, "mise", completion_shell.as_str())
            .is_ok();
    if builtin {
        commands.insert("mise".into());
    }
    registration(shell, completion_shell, &commands, compinit, builtin)
}

/// The built-in script is already lazy: it only asks for candidates on Tab.
/// Bind that request to the binary running hook-env, even if PATH changes.
/// Keep helpers distinct from a previously installed script's functions.
fn builtin_script(shell: Shell) -> String {
    let exe = crate::shell::activation_path();
    let exe = exe.to_string_lossy();
    let word = match shell {
        Shell::PowerShell => format!("'{}'", crate::shell::pwsh_escape_sq(&exe)),
        Shell::Fish => {
            crate::shell::fish_escape(crate::windows_posix::executable_for_shell(&exe)).into_owned()
        }
        _ => shell_escape::unix::escape(crate::windows_posix::executable_for_shell(&exe))
            .into_owned(),
    };
    usage_rs::script::script("mise", shell)
        .replace("__usage_complete_mise", "__mise_builtin_completion")
        .replace("_usage_complete_mise", "__mise_builtin_completion")
        .replace(
            "'mise' __complete_word__",
            &format!("{word} __complete_word__"),
        )
}

/// The shell variable activation saves a command's previous completion in before it
/// registers the stub. The cleanup restores from it, and so does a stub that finds mise has
/// no script for the active version.
/// The zsh array of the functions the completion script of `command` defined when its
/// loader last read it.
pub(crate) fn zsh_helpers_name(command: &str) -> String {
    format!("__mise_helpers_{}", super::completion_ident(command))
}

/// The zsh associative array of the functions that were in the way of that script: ones of
/// the same names that existed before the loader read it, by name, with their bodies.
pub(crate) fn zsh_shadowed_name(command: &str) -> String {
    format!("__mise_shadowed_{}", super::completion_ident(command))
}

/// zsh that removes the functions the script of `command` defined and puts back the ones
/// that were set aside for them, leaving the shell's functions as they were before the
/// loader read the script. One line with no variable of its own outside an anonymous
/// function, so a function can hold it for several commands.
pub(crate) fn zsh_forget_helpers(command: &str) -> String {
    let helpers = zsh_helpers_name(command);
    let shadowed = zsh_shadowed_name(command);
    format!(
        "unfunction -- ${{{helpers}[@]:-}} 2>/dev/null || :; if (( ${{+{shadowed}}} )); then () {{ local name body; for name body in \"${{(@kv){shadowed}}}\"; do functions[$name]=$body; done }}; unset {shadowed}; fi"
    )
}

pub(crate) fn saved_name(command: &str) -> String {
    format!("__mise_completion_{}", crate::hash::hash_to_str(&command))
}

/// `compinit` is whether zsh may run `compinit -i` itself when `compdef` is
/// missing. A shell whose plugin manager defers `compinit` turns it off, and
/// registration is then skipped until `compdef` exists.
fn registration(
    shell_name: &str,
    shell: Shell,
    commands: &BTreeSet<String>,
    compinit: bool,
    builtin: bool,
) -> String {
    let mut cleanup = String::new();
    // A shell restored from a snapshot can have `compdef` but a plain `_comps`
    // array; reset it and run compinit before the previous cleanup (which calls
    // `compdef`) and before registering.
    let mut output = String::new();
    if shell == Shell::Zsh {
        if !commands.is_empty() {
            output.push_str(DROP_PENDING_ZSH);
        }
        output.push_str(if commands.is_empty() {
            "if typeset -f __mise_clear_completions >/dev/null && [[ $+_comps -eq 0 || ${(t)_comps} != association* ]]; then unset _comps; autoload -Uz compinit; compinit -i; fi\n"
        } else if !compinit {
            "__mise_pending_completions() {\ntypeset -f compdef >/dev/null || return 0\ntypeset -ga precmd_functions\nprecmd_functions=(\"${(@)precmd_functions:#__mise_pending_completions}\")\nif [[ $+_comps -eq 0 || ${(t)_comps} != association* ]]; then unset _comps; autoload -Uz compinit; compinit -i; fi\n"
        } else {
            "if ! typeset -f compdef >/dev/null || [[ $+_comps -eq 0 || ${(t)_comps} != association* ]]; then unset _comps; autoload -Uz compinit; compinit -i; fi\n"
        });
    }
    if commands.is_empty() {
        output.push_str(clear(shell_name));
        return output;
    }
    // Inside the pending function the previous pending state is already gone.
    output.push_str(clear(if shell == Shell::Zsh {
        "bash"
    } else {
        shell_name
    }));
    if shell == Shell::PowerShell {
        // PowerShell exposes registration but no public lookup. Preserve the
        // existing entry when its completion table is available; if a host
        // hides it, leave its registrations alone.
        output.push_str(r#"$__mise_completion_table_ready = $false
try {
    $__mise_context = $ExecutionContext.GetType().GetField('_context', [System.Reflection.BindingFlags]'Instance,NonPublic').GetValue($ExecutionContext)
    $__mise_completion_table = $__mise_context.GetType().GetProperty('NativeArgumentCompleters', [System.Reflection.BindingFlags]'Instance,NonPublic').GetValue($__mise_context)
    $__mise_completion_table_ready = $true
} catch {}
if ($__mise_completion_table_ready) {
"#);
    }
    for command in commands {
        let own = builtin && command == "mise";
        let stub = if own {
            builtin_script(shell)
        } else if let Ok(stub) = super::stub(command, shell) {
            stub
        } else {
            continue;
        };
        let saved = saved_name(command);
        match shell {
            Shell::Bash => {
                output.push_str(&format!(
                    "{saved}=$(complete -p '{command}' 2>/dev/null || :)\n{stub}"
                ));
                if own {
                    cleanup.push_str("unset -f __mise_builtin_completion\n");
                }
                let ident = super::completion_ident(command);
                cleanup.push_str(&format!(
                    "if typeset -f __mise_complete_{ident}_restub >/dev/null; then __mise_complete_{ident}_restub; unset -f __mise_complete_{ident}_restub; fi\ncomplete -r '{command}' 2>/dev/null || :\nif [[ -n ${{{saved}:-}} ]]; then eval \"${{{saved}}}\"; fi\nunset {saved}\n"
                ));
            }
            Shell::Zsh => {
                output.push_str(&format!(
                    "typeset -g {saved}=\"${{_comps[{command}]-}}\"\ntypeset -g {saved}_function=\"${{functions[_{command}]-}}\"\n"
                ));
                if own {
                    output.push_str(&stub);
                } else {
                    output.push_str(&format!(
                        "_{command}() {{\n{stub}\n}}\ncompdef _{command} '{command}'\n"
                    ));
                }
                cleanup.push_str(&format!(
                    "if [[ -n ${{{saved}:-}} ]]; then compdef -- \"${{{saved}}}\" '{command}'; else compdef -d '{command}'; fi\nif [[ -n ${{{saved}_function:-}} ]]; then functions[_{command}]=\"${{{saved}_function}}\"; elif (( ${{+functions[_{command}]}} )); then unfunction _{command}; fi\nunset {saved} {saved}_function\n{forget}\nunset {helpers}\n",
                    forget = zsh_forget_helpers(command),
                    helpers = zsh_helpers_name(command),
                ));
            }
            Shell::Fish => {
                output.push_str(&format!(
                    "set -g {saved} (complete -c '{command}')\ncomplete -e -c '{command}'\n{stub}"
                ));
                if own {
                    cleanup.push_str("functions -e __mise_builtin_completion\n");
                }
                cleanup.push_str(&format!("complete -e -c '{command}'\nfor rule in ${saved}; eval $rule; end\nset -e {saved}\n"));
            }
            Shell::PowerShell => {
                output.push_str(&format!("$global:{saved} = if ($null -ne $__mise_completion_table) {{ $__mise_completion_table['{command}'] }} else {{ $null }}\n{stub}"));
                cleanup.push_str(&format!("Register-ArgumentCompleter -Native -CommandName '{command}' -ScriptBlock $global:{saved}\nRemove-Variable -Scope Global -Name '{saved}' -ErrorAction Ignore\n"));
            }
            _ => {}
        }
    }
    match shell {
        Shell::Fish => output.push_str(&format!(
            "function __mise_clear_completions\n{cleanup}end\n"
        )),
        Shell::PowerShell => output.push_str(&format!(
            "function global:__mise_clear_completions {{\n{cleanup}}}\n"
        )),
        _ => output.push_str(&format!("__mise_clear_completions() {{\n{cleanup}}}\n")),
    }
    if shell == Shell::Zsh && !compinit {
        // Registration is a function so a shell whose compinit runs later can
        // finish it from a prompt hook: normal prompts emit nothing here.
        output.push_str("unfunction __mise_pending_completions\n}\n__mise_pending_completions\nif typeset -f __mise_pending_completions >/dev/null; then precmd_functions+=(__mise_pending_completions); fi\n");
    }
    if shell == Shell::PowerShell {
        output.push_str("}\nRemove-Variable __mise_context, __mise_completion_table, __mise_completion_table_ready -ErrorAction Ignore\n");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn specification_paths_preserve_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/tmp/spec-\xff.kdl"));
        assert_eq!(decode_spec_path(&encode_spec_path(path)).unwrap(), path);
    }

    #[test]
    fn different_commands_have_distinct_loader_names() {
        assert_ne!(
            super::super::completion_ident("my-tool"),
            super::super::completion_ident("my_tool")
        );
    }

    #[test]
    fn zsh_cleanup_tolerates_a_missing_completion_function() {
        let commands = BTreeSet::from(["wt".to_string()]);
        let output = registration("zsh", Shell::Zsh, &commands, true, false);
        assert!(
            output.contains("elif (( ${+functions[_wt]} )); then unfunction _wt"),
            "{output}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn zsh_cleanup_runs_quietly_when_the_completion_function_is_gone() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        if which::which("zsh").is_err() {
            return;
        }
        let commands = BTreeSet::from(["wt".to_string()]);
        let output = registration("zsh", Shell::Zsh, &commands, true, false);
        // A snapshot-restored shell keeps `__mise_clear_completions` but not `_wt`.
        let script = format!(
            "setopt ksh_arrays\nautoload -Uz compinit; compinit -u -D\n{output}\nunfunction _wt\n__mise_clear_completions\n"
        );
        let mut child = Command::new("zsh")
            .arg("-f")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
    }

    #[test]
    #[cfg(unix)]
    fn zsh_cleanup_restores_a_completion_that_starts_with_a_dash() {
        use std::process::Command;
        if which::which("zsh").is_err() {
            return;
        }
        let commands = BTreeSet::from(["wt".to_string()]);
        let output = registration("zsh", Shell::Zsh, &commands, true, false);
        // zsh4humans registers its lazy completions as `-z4h-complete-<command>`.
        let script = format!(
            "autoload -Uz compinit; compinit -u -D\ncompdef -- -z4h-complete-wt wt\n{output}\n__mise_clear_completions\nprint -r -- \"$_comps[wt]\"\n"
        );
        let result = Command::new("zsh")
            .args(["-f", "-c", &script])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "-z4h-complete-wt\n"
        );
    }

    #[test]
    fn manifest_command_names_cannot_inject_shell_code() {
        for command in ["hk", "my-tool", "g++", "tool.exe"] {
            assert!(mise_config::completions::is_command_name(command));
        }
        for command in [
            "",
            "tool;touch injected",
            "tool'",
            "$(id)",
            "bin/tool",
            "tool\n",
            "-tool",
        ] {
            assert!(!mise_config::completions::is_command_name(command));
        }
    }
}
