//! The `install_trees` section of `mise doctor`: with install verification on,
//! how each installed tool compares with the `tree` digest mise.lock records
//! for this platform. It only reads: nothing is reinstalled or written.

use std::sync::Arc;

use crate::config::Config;
use crate::install_tree::{self, TreeAudit};
use crate::toolset::Toolset;

/// Why an install that differs from a digest from mise-versions is kept.
const UNCONFIRMED: &str =
    "its files differ from a tree digest from mise-versions that no install has confirmed yet";

/// Why an install that cannot be checked against a digest from mise-versions
/// is kept.
const UNCONFIRMED_UNREADABLE: &str = "its files cannot be checked against a tree digest from mise-versions that no install has confirmed yet";

/// `value` as one word of a command for the user's shell: as it is when it
/// holds nothing a shell treats specially, otherwise quoted for `sh`, where
/// single quotes also stop brace expansion, or for cmd.exe on Windows, where
/// `'` is not a quote.
fn shell_word(value: &str) -> String {
    shell_word_for(value, cfg!(windows))
}

/// [`shell_word`] for cmd.exe when `windows`, for `sh` otherwise.
fn shell_word_for(value: &str, windows: bool) -> String {
    let plain = !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '@' | ':' | '/' | '.' | '_' | '-' | '+' | '=' | ',')
        });
    if plain {
        value.to_string()
    } else if windows {
        mise_util::path::escape_arg_for_cmd_line(value)
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// What the check found for one installed version.
pub(super) struct Checked {
    tool: String,
    version: String,
    /// What `mise install --force` is given to reinstall this version alone:
    /// the tool's short name, which also clears a mise-versions mark from
    /// mise.lock, or when other versions of the tool are current, which
    /// forcing the bare name would replace too, with `@` and the version as
    /// configured: `mise install` takes a tool's options from the configured
    /// request whose selector is the one given, so a resolved version that
    /// is no selector would lose them.
    target: String,
    /// Where it is installed, as mise shows paths.
    install_path: String,
    /// `lazy = true`: a bare `mise install` leaves it out.
    lazy: bool,
    /// `experimental` came from `MISE_EXPERIMENTAL`, which may be set for
    /// this run only, and `mise install --verify` needs it too.
    experimental_from_env: bool,
    audit: TreeAudit,
}

/// Check every installed version of `ts` against mise.lock, or `None` when
/// install verification is off. Fails, as `mise install` does, when
/// `verify_installs` is set without `experimental = true`: a check that was
/// asked for must not pass by checking nothing.
pub(super) fn check(config: &Arc<Config>, ts: &Toolset) -> eyre::Result<Option<Vec<Checked>>> {
    install_tree::ensure_available(false)?;
    if !install_tree::enabled(false) {
        return Ok(None);
    }
    let experimental_from_env = crate::env::var_os("MISE_EXPERIMENTAL").is_some();
    let installed = ts.list_current_installed_versions(config);
    let mut versions = std::collections::HashMap::<String, usize>::new();
    for (backend, _) in &installed {
        *versions.entry(backend.ba().to_string()).or_default() += 1;
    }
    Ok(Some(
        installed
            .into_iter()
            .map(|(backend, tv)| Checked {
                tool: backend.ba().to_string(),
                version: tv.version.clone(),
                target: if versions[&backend.ba().to_string()] > 1 {
                    format!("{}@{}", tv.ba().short, tv.request.version())
                } else {
                    tv.ba().short.clone()
                },
                install_path: crate::file::display_path(tv.install_path()),
                lazy: tv.request.options().lazy == Some(true),
                experimental_from_env,
                audit: backend.audit_installed_tree(&tv),
            })
            .collect(),
    ))
}

impl Checked {
    /// The tool and version, as `mise install` takes them.
    pub(super) fn label(&self) -> String {
        format!("{}@{}", self.tool, self.version)
    }

    /// The `mise install` that repairs this install from the configuration,
    /// with the options the tool is configured with. With `--verify` it
    /// reinstalls what differs from mise.lock and records what it confirms,
    /// whether or not `verify_installs` is on for that run.
    fn repair(&self) -> String {
        let mut cmd = self.mise_install();
        cmd.push_str(" --verify");
        if self.lazy {
            cmd.push_str(" --include-lazy");
        }
        cmd
    }

    /// The `mise install --force` that reinstalls this tool alone, with its
    /// configured options, and records its digest. Forcing every configured
    /// tool would also replace installs that hold the user's files, such as
    /// node's global npm packages; a named tool is installed even when lazy.
    fn forced_repair(&self) -> String {
        format!(
            "{} --force --verify {}",
            self.mise_install(),
            shell_word(&self.target)
        )
    }

    /// `mise install`, with the `experimental` this run took from the
    /// environment.
    fn mise_install(&self) -> String {
        let mut cmd = String::new();
        if self.experimental_from_env {
            cmd.push_str("MISE_EXPERIMENTAL=1 ");
        }
        cmd.push_str("mise install");
        cmd
    }

    /// What to do about an install that differs: reinstall it, unless that
    /// would delete files the user put in it, which `mise install --verify`
    /// refuses to do.
    fn advice(&self, kept: Option<&String>) -> String {
        match kept {
            Some(kept) => format!(
                "a reinstall would delete {kept}; move them out of {}, or run `{} --force {}` to replace the install",
                self.install_path,
                self.mise_install(),
                shell_word(&self.target),
            ),
            None => format!("run `{}` to reinstall it", self.repair()),
        }
    }

    /// The result as one line of the `install_trees` section.
    pub(super) fn status(&self) -> String {
        match &self.audit {
            TreeAudit::Verified => "verified".to_string(),
            TreeAudit::NotVerified(why) => format!("not verified: {why}"),
            TreeAudit::Unconfirmed { .. } => format!("not verified: {UNCONFIRMED}"),
            TreeAudit::UnconfirmedUnreadable { .. } => {
                format!("not verified: {UNCONFIRMED_UNREADABLE}")
            }
            TreeAudit::Differs { .. } => "differs from mise.lock".to_string(),
            TreeAudit::Unreadable { .. } => "cannot be read".to_string(),
        }
    }

    /// A problem that makes `mise doctor` fail, for an install that differs.
    pub(super) fn error(&self) -> Option<String> {
        let tool = self.label();
        match &self.audit {
            TreeAudit::Differs {
                platform,
                recorded,
                actual,
                kept,
            } => Some(format!(
                "{tool}: the installed files differ from mise.lock (tree {recorded} for {platform}, found {actual}); {}",
                self.advice(kept.as_ref())
            )),
            TreeAudit::Unreadable { error, kept, .. } => Some(format!(
                "{tool}: cannot check the installed files against mise.lock: {error}; {}",
                self.advice(kept.as_ref())
            )),
            _ => None,
        }
    }

    /// A warning for an install that differs from a digest no install has
    /// confirmed, which `mise install` keeps.
    pub(super) fn warning(&self) -> Option<String> {
        match &self.audit {
            TreeAudit::Unconfirmed {
                platform,
                recorded,
                actual,
            } => Some(format!(
                "{}: the installed files differ from the tree digest mise-versions gave for {platform} ({recorded}, found {actual}), which no install has confirmed; run `{}` without `--locked` or the `locked` setting to reinstall it from its checked artifacts and record its digest",
                self.label(),
                self.forced_repair(),
            )),
            TreeAudit::UnconfirmedUnreadable { platform, error } => Some(format!(
                "{}: cannot check the installed files against the tree digest mise-versions gave for {platform}, which no install has confirmed: {error}; run `{}` without `--locked` or the `locked` setting to reinstall it from its checked artifacts and record its digest",
                self.label(),
                self.forced_repair(),
            )),
            _ => None,
        }
    }

    /// The result as one entry of `install_trees` in `mise doctor --json`.
    pub(super) fn json(&self) -> serde_json::Value {
        let mut out = match &self.audit {
            TreeAudit::Verified => serde_json::json!({ "status": "verified" }),
            TreeAudit::NotVerified(why) => {
                serde_json::json!({ "status": "not_verified", "reason": why })
            }
            TreeAudit::Unconfirmed {
                platform,
                recorded,
                actual,
            } => serde_json::json!({
                "status": "not_verified",
                "reason": UNCONFIRMED,
                "platform": platform,
                "recorded": recorded,
                "actual": actual,
            }),
            TreeAudit::UnconfirmedUnreadable { platform, error } => serde_json::json!({
                "status": "not_verified",
                "reason": UNCONFIRMED_UNREADABLE,
                "platform": platform,
                "error": error,
            }),
            TreeAudit::Differs {
                platform,
                recorded,
                actual,
                kept,
            } => {
                let mut out = serde_json::json!({
                    "status": "differs",
                    "platform": platform,
                    "recorded": recorded,
                    "actual": actual,
                });
                if let Some(kept) = kept {
                    out["kept"] = kept.clone().into();
                }
                out
            }
            TreeAudit::Unreadable {
                platform,
                error,
                kept,
            } => {
                let mut out = serde_json::json!({
                    "status": "differs",
                    "platform": platform,
                    "error": error,
                });
                if let Some(kept) = kept {
                    out["kept"] = kept.clone().into();
                }
                out
            }
        };
        out["tool"] = self.tool.clone().into();
        out["version"] = self.version.clone().into();
        out
    }
}

/// For tests: a result without reading an install.
#[cfg(test)]
pub(super) fn checked(tool: &str, version: &str, audit: TreeAudit) -> Checked {
    Checked {
        tool: tool.to_string(),
        version: version.to_string(),
        target: tool.to_string(),
        install_path: format!("~/.local/share/mise/installs/{tool}/{version}"),
        lazy: false,
        experimental_from_env: false,
        audit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn differs() -> TreeAudit {
        TreeAudit::Differs {
            platform: "linux-x64".into(),
            recorded: "v1-sha256:aa".into(),
            actual: "v1-sha256:bb".into(),
            kept: None,
        }
    }

    #[test]
    fn a_differing_install_is_a_problem() {
        let c = checked("github:o/r", "1.0.0", differs());
        assert_eq!(c.status(), "differs from mise.lock");
        assert_eq!(
            c.error().unwrap(),
            "github:o/r@1.0.0: the installed files differ from mise.lock (tree v1-sha256:aa for linux-x64, found v1-sha256:bb); run `mise install --verify` to reinstall it"
        );
        assert!(c.warning().is_none());
        assert_eq!(
            c.json(),
            serde_json::json!({
                "tool": "github:o/r",
                "version": "1.0.0",
                "status": "differs",
                "platform": "linux-x64",
                "recorded": "v1-sha256:aa",
                "actual": "v1-sha256:bb",
            })
        );
    }

    #[test]
    fn an_unreadable_install_is_a_problem() {
        let c = checked(
            "github:o/r",
            "1.0.0",
            TreeAudit::Unreadable {
                platform: "linux-x64".into(),
                error: "permission denied".into(),
                kept: None,
            },
        );
        assert!(c.error().unwrap().contains("permission denied"));
        assert_eq!(c.json()["status"], "differs");
    }

    #[test]
    fn an_unconfirmed_digest_only_warns() {
        let c = checked(
            "github:o/r",
            "1.0.0",
            TreeAudit::Unconfirmed {
                platform: "linux-x64".into(),
                recorded: "v1-sha256:aa".into(),
                actual: "v1-sha256:bb".into(),
            },
        );
        assert!(c.error().is_none());
        assert!(
            c.warning()
                .unwrap()
                .contains("run `mise install --force --verify github:o/r` without `--locked`")
        );
        assert_eq!(c.status(), format!("not verified: {UNCONFIRMED}"));
        assert_eq!(c.json()["status"], "not_verified");
        assert_eq!(c.json()["reason"], UNCONFIRMED);
    }

    #[test]
    fn verified_and_unchecked_installs_are_listed() {
        let c = checked("github:o/r", "1.0.0", TreeAudit::Verified);
        assert_eq!(c.status(), "verified");
        assert!(c.error().is_none() && c.warning().is_none());
        assert_eq!(
            c.json(),
            serde_json::json!({ "tool": "github:o/r", "version": "1.0.0", "status": "verified" })
        );
        let c = checked(
            "npm:p",
            "3.0.0",
            TreeAudit::NotVerified("its backend is not covered"),
        );
        assert_eq!(c.status(), "not verified: its backend is not covered");
        assert_eq!(c.json()["reason"], "its backend is not covered");
        assert!(c.error().is_none());
    }

    #[test]
    fn a_lazy_tool_is_repaired_with_include_lazy() {
        let mut c = checked("github:o/r", "1.0.0", differs());
        c.lazy = true;
        assert!(
            c.error()
                .unwrap()
                .ends_with("run `mise install --verify --include-lazy` to reinstall it")
        );
    }

    #[test]
    fn the_repair_keeps_experimental_from_the_environment() {
        let mut c = checked("github:o/r", "1.0.0", differs());
        c.experimental_from_env = true;
        assert!(
            c.error()
                .unwrap()
                .ends_with("run `MISE_EXPERIMENTAL=1 mise install --verify` to reinstall it")
        );
    }

    #[test]
    fn an_install_with_kept_files_is_not_reinstalled() {
        let c = checked(
            "go",
            "1.25.0",
            TreeAudit::Differs {
                platform: "linux-x64".into(),
                recorded: "v1-sha256:aa".into(),
                actual: "v1-sha256:bb".into(),
                kept: Some("bin/gopls".into()),
            },
        );
        assert_eq!(
            c.error().unwrap(),
            "go@1.25.0: the installed files differ from mise.lock (tree v1-sha256:aa for linux-x64, found v1-sha256:bb); a reinstall would delete bin/gopls; move them out of ~/.local/share/mise/installs/go/1.25.0, or run `mise install --force go` to replace the install"
        );
        assert_eq!(c.json()["kept"], "bin/gopls");
    }

    #[test]
    fn an_unreadable_install_with_an_unconfirmed_digest_only_warns() {
        let c = checked(
            "github:o/r",
            "1.0.0",
            TreeAudit::UnconfirmedUnreadable {
                platform: "linux-x64".into(),
                error: "permission denied".into(),
            },
        );
        assert!(c.error().is_none());
        let warning = c.warning().unwrap();
        assert!(warning.contains("permission denied"), "{warning}");
        assert!(
            warning.contains("run `mise install --force --verify github:o/r` without `--locked`"),
            "{warning}"
        );
        assert_eq!(
            c.status(),
            format!("not verified: {UNCONFIRMED_UNREADABLE}")
        );
        assert_eq!(c.json()["status"], "not_verified");
        assert_eq!(c.json()["error"], "permission denied");
    }

    #[test]
    fn a_forced_repair_names_the_version_when_others_are_current() {
        let mut c = checked(
            "github:o/r",
            "1.0.0",
            TreeAudit::Differs {
                platform: "linux-x64".into(),
                recorded: "v1-sha256:aa".into(),
                actual: "v1-sha256:bb".into(),
                kept: Some("bin/tool".into()),
            },
        );
        c.target = "github:o/r@1".into();
        let error = c.error().unwrap();
        assert!(
            error.contains("run `mise install --force github:o/r@1` to replace the install"),
            "{error}"
        );
    }

    #[test]
    fn a_forced_repair_quotes_the_selector_for_the_shell() {
        let mut c = checked(
            "github:o/r",
            "1.0.0",
            TreeAudit::Unconfirmed {
                platform: "linux-x64".into(),
                recorded: "v1-sha256:aa".into(),
                actual: "v1-sha256:bb".into(),
            },
        );
        c.target = "github:o/r@prefix:1 && x".into();
        let warning = c.warning().unwrap();
        let quoted = shell_word("github:o/r@prefix:1 && x");
        assert_ne!(quoted, "github:o/r@prefix:1 && x");
        assert!(
            warning.contains(&format!("run `mise install --force --verify {quoted}`")),
            "{warning}"
        );
    }

    #[test]
    fn a_shell_word_quotes_braces_and_globs_for_sh() {
        assert_eq!(shell_word_for("github:o/r@1.2", false), "github:o/r@1.2");
        assert_eq!(
            shell_word_for("github:o/r@ref:release{1,2}", false),
            "'github:o/r@ref:release{1,2}'"
        );
        assert_eq!(shell_word_for("o/r@1*", false), "'o/r@1*'");
        assert_eq!(shell_word_for("o/r@it's", false), "'o/r@it'\\''s'");
    }

    #[test]
    fn a_shell_word_uses_cmd_quoting_on_windows() {
        assert_eq!(shell_word_for("github:o/r@1.2", true), "github:o/r@1.2");
        for value in ["o/r@prefix:1 && x", "o/r@it's", "o/r@100%"] {
            let quoted = shell_word_for(value, true);
            assert_eq!(
                quoted,
                mise_util::path::escape_arg_for_cmd_line(value),
                "{value}"
            );
            assert!(!quoted.starts_with('\''), "{quoted}");
        }
    }
}
