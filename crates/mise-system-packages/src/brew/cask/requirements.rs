//! Whether a cask can run on this machine: its `depends_on` `macos`,
//! `maximum_macos` and `arch`.
//!
//! The metadata is the one of the platform variation that is installed, since
//! `cask_from_api_json` merges that first. A requirement mise cannot read counts
//! as unmet: replacing a working app with a build that may not start is worse
//! than leaving a cask alone.

use std::sync::LazyLock;

use super::*;

/// The machine a requirement is checked against.
struct Host {
    os: HostOs,
    /// The processors whose casks run here, in Homebrew's words.
    archs: Vec<&'static str>,
}

enum HostOs {
    /// The `sw_vers` version, or `None` when it could not be read.
    Macos(Option<String>),
    /// Not a Mac. Only font casks install there, and those do not care which
    /// macOS they were packaged for.
    Other,
}

static HOST: LazyLock<Host> = LazyLock::new(|| Host {
    os: if cfg!(target_os = "macos") {
        HostOs::Macos(super::super::tag::macos_version().map(str::to_string))
    } else {
        HostOs::Other
    },
    archs: match std::env::consts::ARCH {
        "aarch64" => vec!["arm"],
        // an Intel mise on Apple Silicon sees an Intel processor
        "x86_64" if runs_under_rosetta() => vec!["intel", "arm"],
        "x86_64" => vec!["intel"],
        _ => vec![],
    },
});

fn runs_under_rosetta() -> bool {
    cfg!(target_os = "macos")
        && mise_util::cmd::cmd("sysctl", ["-n", "sysctl.proc_translated"])
            .stderr_null()
            .read()
            .is_ok_and(|translated| translated.trim() == "1")
}

/// Why the cask's own requirements rule out this machine, as the rest of a
/// sentence that starts with the cask or its version.
pub(super) fn unmet_requirement(cask: &Cask) -> Option<String> {
    unmet_on(&cask.depends_on, &HOST)
}

/// Why this cask cannot be installed here, including because a cask it depends
/// on can't be. A dependency that is installed already is no obstacle, and one
/// whose metadata cannot be read is left for the install to report.
pub(super) async fn blocked_reason(cask: &Cask, provision_ruby: bool) -> Option<String> {
    check(cask, provision_ruby, &mut Vec::new()).await
}

/// Whether [`blocked_reason`] has no answer yet because a dependency's tap
/// definition needs a Ruby this machine does not have. A cask that mise leaves
/// alone whatever its dependencies say needs none.
pub(super) async fn needs_ruby(cask: &Cask) -> bool {
    if !platform_installs(cask) || !matches!(homebrew_installed_version(&cask.token), Ok(None)) {
        return false;
    }
    let mut unread = Vec::new();
    check(cask, false, &mut unread).await.is_none()
        && unread.iter().any(super::super::tap::RubyRequired::caused)
}

/// Does the work of [`blocked_reason`], and adds the errors of dependencies
/// that could not be read to `unread`.
async fn check(
    cask: &Cask,
    provision_ruby: bool,
    unread: &mut Vec<jdx_err::Report>,
) -> Option<String> {
    if let Some(reason) = unmet_requirement(cask) {
        return Some(reason);
    }
    // The install refuses these whatever the dependencies say. An installed
    // version still has to be kept, so that one needs the answer.
    if matches!(mise_installed_cask_version(cask), Ok(None))
        && cask_artifacts(cask).is_ok_and(|artifacts| artifacts.app_target_paths_for(cask).is_err())
    {
        return None;
    }
    let mut seen = BTreeSet::from([cask.token.clone()]);
    let mut pending = cask.depends_on.cask.clone();
    while let Some(name) = pending.pop() {
        let request = PackageRequest {
            name,
            version: None,
            tap_url: None,
            desired: crate::PackageDesiredState::Present,
        };
        let dependency = match fetch_cask(&request, provision_ruby).await {
            Ok(dependency) => dependency,
            Err(err) => {
                debug!("brew-cask:{}: {err:#}", request.name);
                unread.push(err);
                continue;
            }
        };
        if !seen.insert(dependency.token.clone())
            || !matches!(homebrew_installed_version(&dependency.token), Ok(None))
            || !matches!(mise_installed_cask_version(&dependency), Ok(None))
        {
            continue;
        }
        if let Some(reason) = unmet_requirement(&dependency) {
            return Some(format!(
                "depends on the cask {}, which {reason}",
                dependency.token
            ));
        }
        pending.extend(dependency.depends_on.cask);
    }
    None
}

fn unmet_on(depends_on: &CaskDependencies, host: &Host) -> Option<String> {
    let mut reasons = Vec::new();
    if let HostOs::Macos(version) = &host.os {
        for requirement in [&depends_on.macos, &depends_on.maximum_macos]
            .into_iter()
            .flatten()
        {
            reasons.extend(unmet_macos(requirement, version.as_deref()));
        }
    }
    if let Some(requirement) = &depends_on.arch {
        reasons.extend(unmet_arch(requirement, host));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// One comparison of the host's macOS release with those the cask names.
struct MacosRule {
    comparator: String,
    releases: Vec<Vec<u32>>,
}

impl MacosRule {
    /// Like Homebrew, compares releases, not patch versions: 14.5 satisfies
    /// `<= 14`. The host is cut to as many parts as the cask names.
    fn allows(&self, host: &[u32]) -> bool {
        self.releases.iter().any(|release| {
            let host = (0..release.len())
                .map(|part| host.get(part).copied().unwrap_or(0))
                .collect::<Vec<_>>();
            match self.comparator.as_str() {
                ">=" => host >= *release,
                "<=" => host <= *release,
                ">" => host > *release,
                "<" => host < *release,
                _ => host == *release,
            }
        })
    }

    fn describe(&self) -> String {
        let releases = self
            .releases
            .iter()
            .map(|release| {
                let parts = release.iter().map(u32::to_string).collect::<Vec<_>>();
                parts.join(".")
            })
            .collect::<Vec<_>>();
        let releases = match releases.as_slice() {
            [first @ .., last] if !first.is_empty() => format!("{} or {last}", first.join(", ")),
            _ => releases.concat(),
        };
        match self.comparator.as_str() {
            ">=" => format!("macOS {releases} or later"),
            "<=" => format!("macOS {releases} or earlier"),
            ">" => format!("a macOS later than {releases}"),
            "<" => format!("a macOS earlier than {releases}"),
            _ => format!("macOS {releases}"),
        }
    }
}

/// Reads Homebrew's `{">=": ["14"]}`. An empty object means any macOS. `None`
/// when it has a shape or a comparison mise does not know.
fn macos_rules(requirement: &Value) -> Option<Vec<MacosRule>> {
    requirement
        .as_object()?
        .iter()
        .map(|(comparator, releases)| {
            let releases = releases
                .as_array()?
                .iter()
                .map(|release| parse_release(release.as_str()?))
                .collect::<Option<Vec<_>>>()?;
            let known = match comparator.as_str() {
                "==" => !releases.is_empty(),
                ">=" | "<=" | ">" | "<" => releases.len() == 1,
                _ => false,
            };
            known.then(|| MacosRule {
                comparator: comparator.clone(),
                releases,
            })
        })
        .collect()
}

/// `14.0` is the release `14`. Before macOS 11, the second number belongs to
/// the release: `10.15`.
fn parse_release(version: &str) -> Option<Vec<u32>> {
    let mut parts = version
        .trim()
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<u32>>>()?;
    let shortest = if parts[0] >= 11 { 1 } else { 2 };
    while parts.len() > shortest && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

fn unmet_macos(requirement: &Value, host: Option<&str>) -> Option<String> {
    let Some(rules) = macos_rules(requirement) else {
        return Some(format!(
            "has a macOS requirement that mise does not understand ({requirement})"
        ));
    };
    let Some(version) = host.and_then(parse_release) else {
        let rule = rules.first()?;
        return Some(format!(
            "needs {}, and mise cannot tell which macOS this Mac runs",
            rule.describe()
        ));
    };
    let rule = rules.iter().find(|rule| !rule.allows(&version))?;
    Some(format!(
        "needs {}, and this Mac runs macOS {}",
        rule.describe(),
        host.unwrap_or_default().trim()
    ))
}

/// Reads Homebrew's `[{"type": "arm", "bits": 64}]`, where one match is enough.
fn unmet_arch(requirement: &Value, host: &Host) -> Option<String> {
    let arm = match host.os {
        HostOs::Macos(_) => "Apple Silicon",
        HostOs::Other => "ARM",
    };
    let describe = |arch: &str| if arch == "arm" { arm } else { "Intel" };
    let mut wanted = Vec::new();
    let mut understood = requirement
        .as_array()
        .is_some_and(|entries| !entries.is_empty());
    for entry in requirement.as_array().into_iter().flatten() {
        let bits = entry.get("bits").map_or(Some(64), Value::as_u64);
        match (entry.get("type").and_then(Value::as_str), bits) {
            (Some(arch @ ("arm" | "intel")), Some(64)) => {
                if host.archs.contains(&arch) {
                    return None;
                }
                wanted.push(describe(arch));
            }
            _ => understood = false,
        }
    }
    if !understood {
        return Some(format!(
            "has a processor requirement that mise does not understand ({requirement})"
        ));
    }
    let actual = host
        .archs
        .first()
        .map_or(std::env::consts::ARCH, |arch| describe(arch));
    Some(format!(
        "needs a processor of type {}, and this machine has {actual}",
        wanted.join(" or ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mac(version: &str, arch: &'static str) -> Host {
        Host {
            os: HostOs::Macos(Some(version.to_string())),
            archs: vec![arch],
        }
    }

    fn unmet(depends_on: Value, host: &Host) -> Option<String> {
        unmet_on(&serde_json::from_value(depends_on).unwrap(), host)
    }

    #[test]
    fn a_newer_macos_requirement_names_both_versions() {
        let depends_on = json!({"arch": [{"type": "arm", "bits": 64}], "macos": {">=": ["27"]}});
        assert_eq!(
            unmet(depends_on.clone(), &mac("26.7.3", "arm")).as_deref(),
            Some("needs macOS 27 or later, and this Mac runs macOS 26.7.3")
        );
        assert_eq!(unmet(depends_on.clone(), &mac("27.0", "arm")), None);
        assert_eq!(unmet(depends_on, &mac("28.1", "arm")), None);
    }

    #[test]
    fn every_comparison_is_by_release_and_not_by_text() {
        for (requirement, host, met) in [
            (json!({">=": ["9"]}), "15.1", true),
            (json!({">=": ["10.15"]}), "10.15.7", true),
            (json!({">=": ["10.15"]}), "10.9.5", false),
            (json!({">=": ["10.15"]}), "11.0", true),
            (json!({">=": ["14.4"]}), "14.3.1", false),
            (json!({">=": ["14.4"]}), "14.10", true),
            (json!({"<=": ["14"]}), "14.7.1", true),
            (json!({"<=": ["14.0"]}), "14.7.1", true),
            (json!({"<=": ["14"]}), "15.0", false),
            (json!({">": ["14"]}), "14.7", false),
            (json!({">": ["14"]}), "15.0", true),
            (json!({"<": ["14"]}), "13.6", true),
            (json!({"<": ["14"]}), "14.0", false),
            (json!({"==": ["11", "12", "26"]}), "26.1", true),
            (json!({"==": ["11", "12", "26"]}), "15.1", false),
            (json!({">=": ["12"], "<=": ["14"]}), "13.1", true),
            (json!({">=": ["12"], "<=": ["14"]}), "15.1", false),
            (json!({}), "11.0", true),
            (json!(null), "11.0", true),
        ] {
            let reason = unmet(json!({"macos": requirement}), &mac(host, "arm"));
            assert_eq!(reason.is_none(), met, "{requirement} on {host}: {reason:?}");
        }
    }

    #[test]
    fn a_list_and_a_maximum_are_described() {
        assert_eq!(
            unmet(
                json!({"macos": {"==": ["11", "12", "13"]}}),
                &mac("26.0", "arm")
            )
            .as_deref(),
            Some("needs macOS 11, 12 or 13, and this Mac runs macOS 26.0")
        );
        assert_eq!(
            unmet(
                json!({"maximum_macos": {"<=": ["13"]}}),
                &mac("14.2", "arm")
            )
            .as_deref(),
            Some("needs macOS 13 or earlier, and this Mac runs macOS 14.2")
        );
    }

    #[test]
    fn one_matching_processor_is_enough() {
        let intel = json!({"arch": [{"type": "intel", "bits": 64}]});
        let both = json!({"arch": [{"type": "intel", "bits": 64}, {"type": "arm", "bits": 64}]});
        assert_eq!(unmet(intel.clone(), &mac("15.0", "intel")), None);
        assert_eq!(
            unmet(intel.clone(), &mac("15.0", "arm")).as_deref(),
            Some("needs a processor of type Intel, and this machine has Apple Silicon")
        );
        assert_eq!(unmet(both.clone(), &mac("15.0", "arm")), None);
        assert_eq!(unmet(both, &mac("15.0", "intel")), None);
        let rosetta = Host {
            os: HostOs::Macos(Some("15.0".to_string())),
            archs: vec!["intel", "arm"],
        };
        assert_eq!(unmet(intel, &rosetta), None);
        assert_eq!(
            unmet(json!({"arch": [{"type": "arm", "bits": 64}]}), &rosetta),
            None
        );
    }

    #[test]
    fn what_mise_cannot_read_is_not_met() {
        let host = mac("26.0", "arm");
        for depends_on in [
            json!({"macos": {"~>": ["14"]}}),
            json!({"macos": {">=": ["golden_gate"]}}),
            json!({"macos": {">=": []}}),
            json!({"macos": {">=": ["13", "14"]}}),
            json!({"macos": {"==": []}}),
            json!({"macos": ">= 14"}),
            json!({"maximum_macos": {"<=": "27"}}),
            json!({"arch": [{"type": "riscv", "bits": 64}]}),
            json!({"arch": [{"type": "arm", "bits": 128}]}),
            json!({"arch": "arm64"}),
            json!({"arch": []}),
        ] {
            let reason = unmet(depends_on.clone(), &host).unwrap_or_default();
            assert!(
                reason.contains("mise does not understand"),
                "{depends_on}: {reason}"
            );
        }
    }

    #[test]
    fn an_unknown_macos_version_meets_only_a_cask_that_names_none() {
        let host = Host {
            os: HostOs::Macos(None),
            archs: vec!["arm"],
        };
        assert_eq!(unmet(json!({"macos": {}}), &host), None);
        assert!(
            unmet(json!({"macos": {">=": ["12"]}}), &host)
                .is_some_and(|reason| reason.contains("cannot tell which macOS"))
        );
    }

    #[test]
    fn linux_checks_only_the_processor() {
        let host = Host {
            os: HostOs::Other,
            archs: vec!["intel"],
        };
        assert_eq!(unmet(json!({"macos": {">=": ["27"]}}), &host), None);
        assert_eq!(
            unmet(json!({"arch": [{"type": "arm", "bits": 64}]}), &host).as_deref(),
            Some("needs a processor of type ARM, and this machine has Intel")
        );
    }

    /// The requirement belongs to the variation this host installs: an older
    /// release can keep an older build that still supports it.
    #[test]
    fn the_requirement_comes_from_the_selected_variation() {
        let json = json!({
            "token": "example", "version": "2", "url": "https://example.com/2.zip",
            "depends_on": {"macos": {">=": ["26"]}},
            "variations": {"arm64_sequoia": {
                "version": "1", "url": "https://example.com/1.zip",
                "depends_on": {"macos": {">=": ["13"]}}
            }}
        });
        let host = mac("15.5", "arm");
        let older = cask_from_api_json(json.clone(), Some("arm64_sequoia")).unwrap();
        assert_eq!(unmet_on(&older.depends_on, &host), None);
        let newest = cask_from_api_json(json, None).unwrap();
        assert!(unmet_on(&newest.depends_on, &host).is_some());
    }
}
