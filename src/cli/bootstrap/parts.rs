//! The parts of a bootstrap that `--only` and `--skip` name, and the
//! resources each part covers.

use std::collections::{HashMap, HashSet};

use heck::ToKebabCase;
use usage_rs::spec::ValueEnum;

use crate::system;
use crate::system::resources::{ResourceAction, ResourceId};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, usage_rs::ValueEnum)]
pub(super) enum BootstrapPart {
    Plugins,
    Packages,
    Accounts,
    Files,
    Ssh,
    WindowsEnvironment,
    Services,
    Firewall,
    Compose,
    Repos,
    Dotfiles,
    #[usage(name = "mise-shell-activate", alias = "shell")]
    Shell,
    #[usage(name = "macos-defaults", alias = "defaults")]
    Defaults,
    Settings,
    #[usage(name = "macos-launchd-agents", alias = "launchd")]
    Launchd,
    #[usage(name = "macos-launchd-daemons")]
    LaunchdDaemons,
    #[usage(name = "linux-systemd-units", alias = "systemd")]
    Systemd,
    User,
    Tools,
    Task,
    FinalHook,
}

impl BootstrapPart {
    // Keep this in sync with every enum variant. `--only` computes a
    // complement from ALL, so an omitted variant would always run.
    pub(super) const ALL: [Self; 21] = [
        Self::Plugins,
        Self::Packages,
        Self::Accounts,
        Self::Files,
        Self::Ssh,
        Self::WindowsEnvironment,
        Self::Services,
        Self::Firewall,
        Self::Compose,
        Self::Repos,
        Self::Dotfiles,
        Self::Shell,
        Self::Defaults,
        Self::Settings,
        Self::Launchd,
        Self::LaunchdDaemons,
        Self::Systemd,
        Self::User,
        Self::Tools,
        Self::Task,
        Self::FinalHook,
    ];
}

/// One `--only`/`--skip` word: the part it names, and the legacy alias it
/// was spelled with, if any. The aliases parse to the same part, so the
/// word is kept here to warn about the old spelling.
#[derive(Clone, Copy, Debug)]
pub(super) struct BootstrapPartArg {
    pub(super) part: BootstrapPart,
    alias: Option<&'static str>,
}

impl ValueEnum for BootstrapPartArg {
    const CHOICES: &'static [&'static str] = BootstrapPart::CHOICES;
    const ACCEPTED_CHOICES: &'static [&'static str] = BootstrapPart::ACCEPTED_CHOICES;
    const ALIASES: &'static [(&'static str, &'static str)] = BootstrapPart::ALIASES;
    const DETAILS: &'static [usage_rs::spec::ChoiceMeta<'static>] = BootstrapPart::DETAILS;
    const IGNORE_CASE: bool = BootstrapPart::IGNORE_CASE;

    fn from_choice(value: &str) -> Option<Self> {
        let part = BootstrapPart::from_choice(value)?;
        let alias = BootstrapPart::ALIASES
            .iter()
            .find(|(_, alias)| *alias == value)
            .map(|&(_, alias)| alias);
        Some(Self { part, alias })
    }
}

/// Warn about the part names `--only` and `--skip` accepted before the
/// parts were renamed, such as `launchd` for `macos-launchd-agents`.
pub(super) fn warn_legacy_part_aliases(only: &[BootstrapPartArg], skip: &[BootstrapPartArg]) {
    let renames = only
        .iter()
        .chain(skip)
        .filter_map(|arg| {
            let alias = arg.alias?;
            Some(format!(
                "`{alias}` with `{}`",
                bootstrap_part_name(&arg.part)
            ))
        })
        .collect::<indexmap::IndexSet<_>>();
    if renames.is_empty() {
        return;
    }
    deprecated_at!(
        "2026.10.4",
        "2027.10.4",
        "bootstrap.part_aliases",
        "Legacy bootstrap part names in --only/--skip are deprecated. Replace {}.",
        renames.into_iter().collect::<Vec<_>>().join(", ")
    );
}

type BootstrapPredictionGraph = HashMap<ResourceId, (ResourceAction, Vec<ResourceId>)>;

pub(super) fn bootstrap_resource_is_skipped(
    resource: &ResourceId,
    skip: &HashSet<BootstrapPart>,
) -> bool {
    let part = match resource.kind.as_str() {
        "package" => BootstrapPart::Packages,
        "file" | "directory" => BootstrapPart::Files,
        "ssh-authorized-keys" | "ssh-config" | "ssh-hardware-key" => BootstrapPart::Ssh,
        system::windows_environment::VARIABLE | system::windows_environment::PATH_ENTRY => {
            BootstrapPart::WindowsEnvironment
        }
        "service" | "user-service" => BootstrapPart::Services,
        "compose" => BootstrapPart::Compose,
        "firewall" | "firewall-rule" => BootstrapPart::Firewall,
        "user" | "group" => BootstrapPart::Accounts,
        "repo" => BootstrapPart::Repos,
        "spotlight" => BootstrapPart::Defaults,
        "host" => BootstrapPart::Settings,
        _ => return false,
    };
    skip.contains(&part)
}

pub(super) fn bootstrap_prediction_has_skipped_change(
    resource: &ResourceId,
    resources: &BootstrapPredictionGraph,
    skip: &HashSet<BootstrapPart>,
    visited: &mut HashSet<ResourceId>,
) -> bool {
    if !visited.insert(resource.clone()) {
        return false;
    }
    let Some((_, dependencies)) = resources.get(resource) else {
        return false;
    };
    dependencies.iter().any(|dependency| {
        let dependency_changes = resources.get(dependency).is_some_and(|(action, _)| {
            matches!(
                action,
                ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove
            )
        });
        (dependency_changes && bootstrap_resource_is_skipped(dependency, skip))
            || bootstrap_prediction_has_skipped_change(dependency, resources, skip, visited)
    })
}

pub(super) fn bootstrap_part_name(part: &BootstrapPart) -> String {
    match part {
        BootstrapPart::Shell => "mise-shell-activate".to_string(),
        BootstrapPart::Defaults => "macos-defaults".to_string(),
        BootstrapPart::Launchd => "macos-launchd-agents".to_string(),
        BootstrapPart::LaunchdDaemons => "macos-launchd-daemons".to_string(),
        BootstrapPart::Systemd => "linux-systemd-units".to_string(),
        part => format!("{part:?}").to_kebab_case(),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use crate::cli::{Cli, Commands};

    #[test]
    fn skipped_parts_cover_compose_and_user_services() {
        use super::{BootstrapPart, bootstrap_resource_is_skipped};
        use crate::system::resources::ResourceId;
        let skip =
            std::collections::HashSet::from([BootstrapPart::Compose, BootstrapPart::Services]);
        for kind in ["compose", "service", "user-service"] {
            assert!(
                bootstrap_resource_is_skipped(&ResourceId::new(kind, "x"), &skip),
                "{kind}"
            );
        }
        assert!(!bootstrap_resource_is_skipped(
            &ResourceId::new("file", "/x"),
            &skip
        ));
        let spotlight = ResourceId::new("spotlight", "indexing");
        assert!(bootstrap_resource_is_skipped(
            &spotlight,
            &std::collections::HashSet::from([BootstrapPart::Defaults])
        ));
        assert!(!bootstrap_resource_is_skipped(&spotlight, &skip));
    }

    #[test]
    fn part_values_remember_a_legacy_alias() {
        use super::BootstrapPart;
        let argv = [
            "mise",
            "bootstrap",
            "--skip",
            "launchd,macos-defaults",
            "--skip=shell",
        ]
        .map(OsStr::new);
        let cli = Cli::parse_from_argv(&argv).unwrap();
        let Some(Commands::Bootstrap(parsed)) = cli.command else {
            panic!("bootstrap should be the resolved command");
        };
        let skip = parsed
            .skip
            .iter()
            .map(|arg| (arg.part, arg.alias))
            .collect::<Vec<_>>();
        assert_eq!(
            skip,
            [
                (BootstrapPart::Launchd, Some("launchd")),
                (BootstrapPart::Defaults, None),
                (BootstrapPart::Shell, Some("shell")),
            ]
        );
    }
}
