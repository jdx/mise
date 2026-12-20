//! Dispatch one effective scope as a unit. Only the tagged group is portable.
//! The provider's installation inputs live for the duration of the plan.
#[cfg(nix_store)]
use super::nix;
use super::{NativeLock, Roots, package_name, spec};
use eyre::{Result, bail, ensure};
#[cfg(nix_store)]
use mise_pkg::nix::nixpkgs::Record;
use mise_pkg_core::{PackageRequest, Provider};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// Hosts without the evaluator must still preserve other platforms' pins.
#[cfg(not(nix_store))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    source_nar_hash: String,
    system: String,
    attr: String,
    output: String,
    version: String,
    drv_path: String,
    store_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NixGroup {
    pub(super) outputs: Vec<Record>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase")]
pub enum Group {
    Conda(CondaGroup),
    Nix(NixGroup),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CondaGroup {
    pub(super) channel: String,
    pub(super) lock: mise_pkg_conda::GroupLock,
}

/// An unqualified declaration can only participate in the default group.
fn explicit(key: &str) -> Result<Option<Provider>, &str> {
    match key.split_once(':') {
        None => Ok(None),
        Some(("conda", _)) => Ok(Some(Provider::Conda)),
        Some(("nix", _)) => Ok(Some(Provider::Nix)),
        Some((name, _)) => Err(name),
    }
}

pub(super) fn unavailable_provider(key: &str) -> Option<&str> {
    match explicit(key) {
        // Without the evaluator, a `nix:` group can't be resolved here, so a
        // removal leaves the rest of it unlocked, like any other provider
        // this build lacks.
        #[cfg(not(nix_store))]
        Ok(Some(Provider::Nix)) => Some("nix"),
        Ok(_) => None,
        Err(name) => Some(name),
    }
}

/// An unqualified query addresses the default provider. Never discard an
/// unrelated qualifier, including when looking up a transitive dependency.
pub fn package_key(key: &str) -> String {
    match explicit(key) {
        Ok(None | Some(Provider::Conda)) => {
            format!("conda:{}", package_name(key).to_ascii_lowercase())
        }
        _ => key.to_owned(),
    }
}

pub fn matches_name(key: &str, requested: &str) -> bool {
    package_key(key) == package_key(requested)
}

/// Select once across the effective roots, including project roots inherited
/// by a task. Never split a group or retry an unsupported explicit provider.
fn requests(roots: &Roots) -> Result<(Provider, Vec<PackageRequest>)> {
    let mut selected = None;
    let mut requests = Vec::with_capacity(roots.len());
    for (key, version) in roots {
        spec::validate_name(key)?;
        if let Some(provider) = explicit(key).map_err(|name| {
            eyre::eyre!("native package provider {name} is not available for this group")
        })? {
            ensure!(
                selected.is_none_or(|other| other == provider),
                "conflicting native package providers"
            );
            selected = Some(provider);
        }
        ensure!(
            !version.is_empty() && !version.contains(['\n', '\r', '\0']),
            "invalid package version for {key}"
        );
        requests.push(PackageRequest {
            name: package_name(key).to_owned(),
            version: version.clone(),
            outputs: Vec::new(),
        });
    }
    if selected == Some(Provider::Nix) {
        ensure!(
            roots.keys().all(|key| key.starts_with("nix:")),
            "Nix groups require an explicit nix: provider on every package"
        );
    }
    Ok((selected.unwrap_or(Provider::Conda), requests))
}

impl Group {
    fn provider(&self) -> Provider {
        match self {
            Self::Conda(_) => Provider::Conda,
            Self::Nix(_) => Provider::Nix,
        }
    }

    /// Keys include the provider so a provider switch is a removal and an addition.
    pub fn versions(&self) -> BTreeMap<String, String> {
        match self {
            Self::Nix(group) => group
                .outputs
                .iter()
                .map(|p| {
                    (
                        format!("nix:{}", p.attr),
                        format!("nix:{}@{}", p.attr, p.version),
                    )
                })
                .collect(),
            Self::Conda(group) => group
                .lock
                .packages
                .iter()
                .map(|p| {
                    (
                        format!("conda:{}", p.name.to_ascii_lowercase()),
                        format!("conda:{}@{} ({})", p.name, p.version, p.build),
                    )
                })
                .collect(),
        }
    }

    #[cfg(unix)]
    pub(super) fn compatible_source(&self) -> Result<bool> {
        match self {
            Self::Conda(group) => super::conda::same_channel(group),
            #[cfg(nix_store)]
            Self::Nix(group) => nix::same_source(group),
            #[cfg(not(nix_store))]
            Self::Nix(_) => bail!(
                "Nix packages require mise's Nix backend (Linux or macOS, built with the `nix` feature)"
            ),
        }
    }
}

impl NativeLock {
    pub(super) fn requests(&self) -> Result<Vec<PackageRequest>> {
        let (provider, requests) = requests(&self.roots)?;
        ensure!(
            provider == self.group.provider(),
            "locked native package provider differs from the requested provider"
        );
        Ok(requests)
    }

    /// Explicit `mise lock --check` can re-evaluate a source. Incidental
    /// lock reads and child activation must never take this path.
    pub(super) fn verify_for_lock_check(&self, _path: &std::path::Path) -> Result<()> {
        let requests = self.requests()?;
        match &self.group {
            #[cfg(nix_store)]
            Group::Nix(group) => nix::resolve(&requests, Some(group), None).map(|_| ()),
            #[cfg(not(nix_store))]
            Group::Nix(_) => bail!(
                "Nix packages require mise's Nix backend (Linux or macOS, built with the `nix` feature)"
            ),
            #[cfg(unix)]
            Group::Conda(group) => super::conda::check_lock(group, &requests),
            #[cfg(not(unix))]
            Group::Conda(group) => {
                for request in requests {
                    ensure!(
                        group
                            .lock
                            .packages
                            .iter()
                            .any(|p| p.name.eq_ignore_ascii_case(&request.name)),
                        "missing native package {} in {}",
                        request.name,
                        _path.display()
                    );
                }
                Ok(())
            }
        }
    }

    pub(super) fn environment(&self) -> Result<mise_pkg_core::PackageEnvironment> {
        #[cfg(unix)]
        match &self.group {
            Group::Conda(group) => Ok(mise_pkg_env::from_output_roots([
                super::conda::installed_for(group, &self.requests()?)?,
            ])?),
            #[cfg(nix_store)]
            Group::Nix(group) => nix::environment(group, &self.requests()?),
            #[cfg(not(nix_store))]
            Group::Nix(_) => bail!(
                "Nix packages require mise's Nix backend (Linux or macOS, built with the `nix` feature)"
            ),
        }
        #[cfg(not(unix))]
        bail!("native package installation requires Unix")
    }
}

pub(super) struct Resolution {
    pub(super) pin: NativeLock,
    #[cfg(unix)]
    inputs: Inputs,
}

#[cfg(unix)]
enum Inputs {
    Conda(Vec<rattler_conda_types::RepoDataRecord>),
    #[cfg(nix_store)]
    Nix(Vec<mise_pkg::nix::nixpkgs::Output>),
}

#[cfg(unix)]
impl Resolution {
    pub(super) async fn install(&self) -> Result<()> {
        match (&self.pin.group, &self.inputs) {
            (Group::Conda(group), Inputs::Conda(records)) => {
                super::conda::install(group, &self.pin.requests()?, records)
                    .await
                    .map(|_| ())
            }
            #[cfg(nix_store)]
            (Group::Nix(group), Inputs::Nix(outputs)) => nix::install(group, outputs),
            _ => bail!("mismatched native package inputs"),
        }
    }

    pub(super) fn installed(&self) -> Result<bool> {
        match (&self.pin.group, &self.inputs) {
            (Group::Conda(group), Inputs::Conda(records)) => {
                super::conda::installed(group, records)
            }
            #[cfg(nix_store)]
            (Group::Nix(group), Inputs::Nix(_)) => nix::installed(group),
            _ => bail!("mismatched native package inputs"),
        }
    }
}

#[cfg(unix)]
pub(super) async fn resolve(
    roots: &Roots,
    locked: Option<&Group>,
    before_date: Option<jiff::Timestamp>,
) -> Result<Resolution> {
    let (provider, requests) = requests(roots)?;
    ensure!(
        locked.is_none_or(|group| group.provider() == provider),
        "locked native package provider differs from the requested provider"
    );
    let (group, inputs) = match provider {
        Provider::Conda => {
            let locked = match locked {
                Some(Group::Conda(group)) => Some(group),
                _ => None,
            };
            let (group, records) = super::conda::resolve(&requests, locked, before_date).await?;
            (Group::Conda(group), Inputs::Conda(records))
        }
        #[cfg(nix_store)]
        Provider::Nix => {
            let locked = match locked {
                Some(Group::Nix(group)) => Some(group),
                _ => None,
            };
            let (group, outputs) = nix::resolve(&requests, locked, before_date)?;
            (Group::Nix(group), Inputs::Nix(outputs))
        }
        #[cfg(not(nix_store))]
        Provider::Nix => bail!(
            "Nix packages require mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        ),
        Provider::Brew => bail!("native package provider is not available"),
    };
    Ok(Resolution {
        pin: NativeLock {
            roots: roots.clone(),
            group,
        },
        inputs,
    })
}

#[cfg(not(unix))]
pub(super) async fn resolve(
    _: &Roots,
    _: Option<&Group>,
    _: Option<jiff::Timestamp>,
) -> Result<Resolution> {
    bail!("native package installation requires Unix")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lock_requires_a_known_provider_and_its_payload() {
        let mut value = json!({
            "channel": "test",
            "lock": {"platform":"linux-64", "virtual_packages":[], "packages":[]}
        });
        assert!(serde_json::from_value::<Group>(value.clone()).is_err());
        for tag in ["brew", "nix", "unknown"] {
            value["provider"] = json!(tag);
            assert!(serde_json::from_value::<Group>(value.clone()).is_err());
        }
        value["provider"] = json!("conda");
        let group: Group = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(group).unwrap(), value);
        value["flake"] = json!("unexpected");
        assert!(serde_json::from_value::<Group>(value).is_err());
    }

    #[test]
    fn select_once_after_inheriting_project_roots() {
        let project = Roots::from([("zlib".into(), ">=1".into())]);
        let mut task = project.clone();
        super::super::overlay(&mut task, &[("conda:sqlite".into(), "*".into())].into()).unwrap();
        let (provider, group) = requests(&task).unwrap();
        assert_eq!(provider, Provider::Conda);
        assert_eq!(group.len(), 2);
        assert_eq!(group[0].name, "sqlite");
        for key in ["brew:openssl@3", "nix:libxml2"] {
            let mut unsupported = task.clone();
            unsupported.insert(key.into(), "*".into());
            assert!(requests(&unsupported).is_err());
        }
        assert_eq!(requests(&project).unwrap().1.len(), 1);
    }

    #[test]
    fn lookups_preserve_provider_and_conda_name_semantics() {
        assert!(matches_name("conda:ZLIB", "zlib"));
        assert!(matches_name("zlib", "conda:ZLIB"));
        assert!(!matches_name("zlib", "nix:zlib"));
        assert!(!matches_name("brew:zlib", "conda:zlib"));
        assert!(matches_name("brew:openssl@3", "brew:openssl@3"));
    }
}
