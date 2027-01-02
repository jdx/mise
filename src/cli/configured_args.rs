//! Matches tools named on the command line with the names the config gives them.
//!
//! `BackendArg` equality compares names, so `fzf` and `aqua:junegunn/fzf` are two
//! tools even though the registry's `fzf` is that backend. A command that only acts
//! on configured tools has to find the config's name first, or it finds nothing.

use std::collections::HashSet;

use itertools::Itertools;
use jdx_err::{Result, bail};

use crate::args::{BackendArg, ToolArg, strip_opts};
use crate::toolset::install_state;

/// Whether `named` means the backend `configured` installs from.
///
/// Options written into a backend, such as an alias of
/// `github:owner/repo[rename_exe=tool]`, are ignored: someone naming the backend need
/// not repeat them. The name of an alias is not an identity either: one called `fzf`
/// can install something else. The name of an installed plugin is, since nothing else
/// ties `vfox:tiny` to the registry entry it came from.
fn names_backend_of(named: &BackendArg, configured: &BackendArg) -> bool {
    let identities = |ba: &BackendArg| -> HashSet<String> {
        // The registry lists a few backends with options, so look up both spellings.
        [ba.full(), ba.full_without_opts()]
            .into_iter()
            .flat_map(|full| BackendArg::new(full.clone(), Some(full)).all_fulls())
            .map(|full| strip_opts(&full))
            .chain(ba.is_provided_by_plugin().then(|| ba.short.clone()))
            .collect()
    };
    // An asdf backend called "plugin" drops the suffix when resolving
    // plugin:<name>. Never turn that selector into a request for "plugin".
    if named.short.starts_with("plugin:") {
        return configured.full_without_opts() == named.short;
    }
    !identities(named).is_disjoint(&identities(configured))
}

/// Tools named on the command line, under the names the config gives them.
#[derive(Debug, Default)]
pub(super) struct ConfiguredArgs {
    pub tools: Vec<ToolArg>,
    /// The tools among `tools` that the command has nothing to do for, as they
    /// were named.
    unmatched: Vec<ToolArg>,
}

impl ConfiguredArgs {
    /// `inactive` also accepts installed tools that no config asks for.
    ///
    /// A bare name that means several configured tools selects all of them. One
    /// with a version has to mean a single tool.
    pub(super) fn new<'a>(
        configured: impl IntoIterator<Item = &'a BackendArg>,
        args: &[ToolArg],
        inactive: bool,
    ) -> Result<Self> {
        let mut found = Self::default();
        if args.is_empty() {
            return Ok(found);
        }
        let configured = configured.into_iter().collect_vec();
        let installed = if inactive {
            install_state::list_tools()
                .values()
                .map(|tool| BackendArg::from(tool.clone()))
                .collect_vec()
        } else {
            vec![]
        };
        for arg in args {
            let mut names = matching_names(&configured, &arg.ba);
            // A named version is installed for the configured tool.
            if arg.tvr.is_none() && !names.contains(&arg.ba.short) {
                names.extend(matching_names(&installed.iter().collect_vec(), &arg.ba));
            }
            let names = names.into_iter().unique().collect_vec();
            match names.as_slice() {
                [] => {
                    // A version named here is a request of its own.
                    if arg.tvr.is_none() {
                        found.unmatched.push(arg.clone());
                    }
                    found.tools.push(arg.clone());
                }
                [_, _, ..] if arg.tvr.is_some() => bail!(ambiguous(&arg.ba, &names)),
                names => {
                    for name in names {
                        found.tools.push(renamed(arg, name)?);
                    }
                }
            }
        }
        Ok(found)
    }

    pub(super) fn all_matched(&self) -> bool {
        self.unmatched.is_empty()
    }

    /// Says which tools were not looked at, so that finding no update for them does
    /// not read as their being up to date.
    pub(super) fn check_unmatched<'a>(
        &self,
        configured: impl IntoIterator<Item = &'a BackendArg>,
    ) -> Result<()> {
        let configured = configured.into_iter().collect_vec();
        let mut warned = HashSet::new();
        for arg in &self.unmatched {
            // Only reject a plugin selector after both plugin and tool
            // matching (including tasks and inactive installations) failed.
            if arg.short.starts_with("plugin:") {
                bail!(
                    "{} is not configured as a tool or bootstrap plugin in this scope",
                    arg.short
                );
            }
            if !warned.insert(&arg.ba.short) {
                continue;
            }
            let similar = configured
                .iter()
                .filter(|ba| ba.matches_bin_name(&arg.ba.short))
                .map(|ba| format!("`{}`", ba.short))
                .unique()
                .join(", ");
            let hint = if similar.is_empty() {
                String::new()
            } else {
                format!("; did you mean {similar}?")
            };
            warn!(
                "{} is not configured here, so it was not checked for updates{hint}",
                arg.ba
            );
        }
        Ok(())
    }
}

/// The names `configured` has for the tool `wanted` means. The same name wins over
/// another name of the same backend: aliases of one backend are separate tools.
pub(super) fn matching_names(configured: &[&BackendArg], wanted: &BackendArg) -> Vec<String> {
    if configured.contains(&wanted) {
        return vec![wanted.short.clone()];
    }
    // Options spelled out here ask for an installation the config does not describe.
    if wanted.explicit_opts().is_some_and(|opts| !opts.is_empty()) {
        return vec![];
    }
    configured
        .iter()
        .filter(|ba| names_backend_of(wanted, ba))
        .map(|ba| ba.short.clone())
        .collect()
}

/// `arg` under the single name `configured` has for it, or `None` when it has none.
pub(super) fn sole_configured<'a>(
    configured: impl IntoIterator<Item = &'a BackendArg>,
    arg: &ToolArg,
) -> Result<Option<ToolArg>> {
    let names = matching_names(&configured.into_iter().collect_vec(), &arg.ba);
    match names.as_slice() {
        [] => Ok(None),
        [name] => renamed(arg, name).map(Some),
        names => bail!(ambiguous(&arg.ba, names)),
    }
}

fn renamed(arg: &ToolArg, name: &str) -> Result<ToolArg> {
    if arg.ba.short == name {
        return Ok(arg.clone());
    }
    match &arg.version {
        Some(version) => ToolArg::from_parts(name, version),
        None => name.parse(),
    }
}

fn ambiguous(ba: &BackendArg, names: &[String]) -> String {
    format!(
        "{ba} matches several configured tools: {}. Use one of those names instead",
        names.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(configured: &[&str], arg: &str) -> Result<ConfiguredArgs> {
        let configured = configured
            .iter()
            .map(|name| BackendArg::from(*name))
            .collect_vec();
        ConfiguredArgs::new(&configured, &[arg.parse().unwrap()], false)
    }

    fn names(found: &ConfiguredArgs) -> Vec<&str> {
        found.tools.iter().map(|t| t.ba.short.as_str()).collect()
    }

    #[test]
    fn short_name_finds_the_configured_backend() {
        let found = resolve(&["node", "aqua:junegunn/fzf"], "fzf").unwrap();
        assert_eq!(names(&found), ["aqua:junegunn/fzf"]);
        assert!(found.all_matched());
    }

    #[test]
    fn full_backend_finds_the_configured_short_name() {
        let found = resolve(&["fzf"], "aqua:junegunn/fzf").unwrap();
        assert_eq!(names(&found), ["fzf"]);
    }

    #[test]
    fn a_named_version_is_kept() {
        let found = resolve(&["aqua:junegunn/fzf"], "fzf@0.66.0").unwrap();
        assert_eq!(names(&found), ["aqua:junegunn/fzf"]);
        assert_eq!(found.tools[0].tvr.as_ref().unwrap().version(), "0.66.0");
    }

    #[test]
    fn the_same_name_wins() {
        let found = resolve(&["aqua:junegunn/fzf", "fzf"], "fzf").unwrap();
        assert_eq!(names(&found), ["fzf"]);
    }

    #[test]
    fn several_backends_of_one_tool() {
        let configured = ["aqua:bootandy/dust", "cargo:du-dust"];
        assert_eq!(names(&resolve(&configured, "dust").unwrap()), configured);
        let err = resolve(&configured, "dust@1.2.7").unwrap_err().to_string();
        assert!(err.contains("aqua:bootandy/dust, cargo:du-dust"), "{err}");
    }

    #[test]
    fn options_in_the_configured_backend_are_ignored() {
        let configured =
            BackendArg::new("kz".into(), Some("aqua:junegunn/fzf[rename_exe=kz]".into()));
        for arg in ["aqua:junegunn/fzf", "fzf"] {
            let found = ConfiguredArgs::new([&configured], &[arg.parse().unwrap()], false).unwrap();
            assert_eq!(names(&found), ["kz"]);
        }
    }

    #[test]
    fn two_backends_of_one_tool_match_when_both_have_options() {
        let alias = |name: &str, full: &str| BackendArg::new(name.into(), Some(full.into()));
        assert!(names_backend_of(
            &alias("dust", "cargo:du-dust[locked=false]"),
            &alias("aqua_dust", "aqua:bootandy/dust[rename_exe=aqua-dust]"),
        ));
    }

    #[test]
    fn an_alias_named_like_another_tool_is_not_that_tool() {
        let configured = BackendArg::new("fzf".into(), Some("aqua:jqlang/jq".into()));
        let resolve =
            |arg: &str| ConfiguredArgs::new([&configured], &[arg.parse().unwrap()], false).unwrap();
        assert!(!resolve("aqua:junegunn/fzf").all_matched());
        assert_eq!(names(&resolve("jq")), ["fzf"]);
    }

    #[test]
    fn registry_name_and_backend_match() {
        let short = BackendArg::from("tflint");
        let full = BackendArg::from("aqua:terraform-linters/tflint");
        assert!(names_backend_of(&short, &full));
        assert!(names_backend_of(&full, &short));
    }

    #[test]
    fn an_unrelated_backend_does_not_match() {
        let found = resolve(&["npm:@example/fzf"], "fzf").unwrap();
        assert_eq!(names(&found), ["fzf"]);
        assert!(!found.all_matched());
        // A version makes it a request of its own.
        assert!(resolve(&["node"], "fzf@0.66.0").unwrap().all_matched());
    }
}
