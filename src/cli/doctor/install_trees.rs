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

/// The `MISE_<TOOL>_VERSION` variable that selected a version, and its
/// value. `MISE_TOOL_VERSION` is left out: mise sets it for a tool's
/// postinstall hook, and it selects nothing in a `mise install` of its own.
fn selected_by(source: &crate::toolset::ToolSource) -> Option<(String, String)> {
    match source {
        crate::toolset::ToolSource::Environment(var, value)
            if var != crate::env::MISE_TOOL_VERSION_ENV_VAR =>
        {
            Some((var.clone(), value.clone()))
        }
        _ => None,
    }
}

/// Whether `value` can be one word of a command in any shell mise runs in
/// (sh, PowerShell, cmd.exe) as it is: no shell quotes the same way, so a
/// value that needs quoting is not put in a command at all.
fn is_plain(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '@' | ':' | '/' | '.' | '_' | '-' | '+' | '=' | ',')
        })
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
    /// this run only, and `mise install --verify` needs it too. It is said
    /// in words: no one assignment works in sh, PowerShell and cmd.exe.
    experimental_from_env: bool,
    /// The environment variable that selected this version, such as
    /// `MISE_NODE_VERSION`, and its value: `mise install` reinstalls the
    /// version only where it is set the same way.
    selected_by: Option<(String, String)>,
    audit: TreeAudit,
}

/// Check every installed version of `ts` against mise.lock, or `None` when
/// install verification is off. Fails, as `mise install` does, when
/// `verify_installs` is set without `experimental = true`: a check that was
/// asked for must not pass by checking nothing.
pub(super) fn check(config: &Arc<Config>, ts: &Toolset) -> jdx_err::Result<Option<Vec<Checked>>> {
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
                selected_by: selected_by(tv.request.source()),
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
        let mut cmd = "mise install".to_string();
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
        self.run(&self.for_target("mise install --force --verify"))
    }

    /// `cmd` given [`Self::target`], in backticks: with the target in the
    /// command when it needs no quoting, otherwise with a placeholder and the
    /// target named apart, for the user to quote for their shell.
    fn for_target(&self, cmd: &str) -> String {
        if is_plain(&self.target) {
            format!("`{cmd} {}`", self.target)
        } else {
            format!(
                "`{cmd} <tool>` (with <tool> being `{}` quoted for your shell)",
                self.target
            )
        }
    }

    /// `cmd`, a command in backticks, with the `experimental` this run took
    /// from the environment.
    fn run(&self, cmd: &str) -> String {
        let mut env = Vec::new();
        if self.experimental_from_env {
            env.push("`MISE_EXPERIMENTAL` set to 1".to_string());
        }
        if let Some((var, value)) = &self.selected_by {
            env.push(format!("`{var}` set to `{value}`"));
        }
        if env.is_empty() {
            cmd.to_string()
        } else {
            format!("{cmd} with {}", env.join(" and "))
        }
    }

    /// What to do about an install that differs: reinstall it, unless that
    /// would delete files the user put in it, which `mise install --verify`
    /// refuses to do.
    fn advice(&self, kept: Option<&String>) -> String {
        match kept {
            Some(kept) => format!(
                "a reinstall would delete {kept}; move them out of {}, or run {} to replace the install",
                self.install_path,
                self.run(&self.for_target("mise install --force")),
            ),
            None => format!(
                "run {} to reinstall it",
                self.run(&format!("`{}`", self.repair()))
            ),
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
                "{}: the installed files differ from the tree digest mise-versions gave for {platform} ({recorded}, found {actual}), which no install has confirmed; run {} without `--locked` or the `locked` setting to reinstall it from its checked artifacts and record its digest",
                self.label(),
                self.forced_repair(),
            )),
            TreeAudit::UnconfirmedUnreadable { platform, error } => Some(format!(
                "{}: cannot check the installed files against the tree digest mise-versions gave for {platform}, which no install has confirmed: {error}; run {} without `--locked` or the `locked` setting to reinstall it from its checked artifacts and record its digest",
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
        selected_by: None,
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
        assert!(c.error().unwrap().ends_with(
            "run `mise install --verify` with `MISE_EXPERIMENTAL` set to 1 to reinstall it"
        ));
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
    fn a_selector_that_needs_quoting_is_named_apart_from_the_command() {
        let mut c = checked(
            "github:o/r",
            "1.0.0",
            TreeAudit::Unconfirmed {
                platform: "linux-x64".into(),
                recorded: "v1-sha256:aa".into(),
                actual: "v1-sha256:bb".into(),
            },
        );
        c.target = "github:o/r@ref:release{1,2} && $(x)".into();
        let warning = c.warning().unwrap();
        assert!(
            warning.contains(
                "run `mise install --force --verify <tool>` (with <tool> being `github:o/r@ref:release{1,2} && $(x)` quoted for your shell) without `--locked`"
            ),
            "{warning}"
        );
    }

    #[test]
    fn only_plain_words_go_into_a_command() {
        assert!(is_plain("github:o/r@1.2"));
        assert!(is_plain("aqua:o/r@sub-1:latest"));
        for value in [
            "",
            "o/r@1 2",
            "o/r@{1,2}",
            "o/r@1*",
            "o/r@$x",
            "o/r@100%",
            "o/r@it's",
            "o/r@a\\b",
        ] {
            assert!(!is_plain(value), "{value}");
        }
    }

    #[test]
    fn the_repair_keeps_a_version_selected_by_the_environment() {
        let mut c = checked("node", "20.1.0", differs());
        c.experimental_from_env = true;
        c.selected_by = Some(("MISE_NODE_VERSION".into(), "20".into()));
        assert!(
            c.error().unwrap().ends_with(
                "run `mise install --verify` with `MISE_EXPERIMENTAL` set to 1 and `MISE_NODE_VERSION` set to `20` to reinstall it"
            ),
            "{}",
            c.error().unwrap()
        );
    }

    #[test]
    fn only_a_tool_version_variable_is_named_in_repairs() {
        use crate::toolset::ToolSource;
        assert_eq!(
            selected_by(&ToolSource::Environment(
                "MISE_NODE_VERSION".into(),
                "20".into()
            )),
            Some(("MISE_NODE_VERSION".into(), "20".into()))
        );
        assert_eq!(
            selected_by(&ToolSource::Environment(
                "MISE_TOOL_VERSION".into(),
                "20.1.0".into()
            )),
            None
        );
        assert_eq!(selected_by(&ToolSource::Unknown), None);
    }
}
