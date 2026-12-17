//! Dispatch one effective scope as a unit. Only the tagged group is portable.
//! The provider's installation inputs live for the duration of the plan.
use super::{NativeLock, Roots, package_name, spec};
use eyre::{Result, bail, ensure};
use mise_pkg_core::{PackageRequest, Provider};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase")]
pub enum Group {
    Conda(CondaGroup),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CondaGroup {
    pub(super) channel: String,
    pub(super) lock: mise_pkg_conda::GroupLock,
}

/// Declarations without a qualifier do not constrain the provider of a group.
fn explicit(key: &str) -> Result<Option<Provider>, &str> {
    match key.split_once(':') {
        None => Ok(None),
        Some(("conda", _)) => Ok(Some(Provider::Conda)),
        Some((name, _)) => Err(name),
    }
}

pub(super) fn unavailable_provider(key: &str) -> Option<&str> {
    explicit(key).err()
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
    Ok((selected.unwrap_or(Provider::Conda), requests))
}

impl Group {
    fn provider(&self) -> Provider {
        match self {
            Self::Conda(_) => Provider::Conda,
        }
    }

    /// Keys include the provider so a provider switch is a removal and an addition.
    pub fn versions(&self) -> BTreeMap<String, String> {
        match self {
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
        }
    }
}

impl NativeLock {
    fn requests(&self) -> Result<Vec<PackageRequest>> {
        let (provider, requests) = requests(&self.roots)?;
        ensure!(
            provider == self.group.provider(),
            "locked native package provider differs from the requested provider"
        );
        Ok(requests)
    }

    pub(super) fn check(&self, _path: &std::path::Path) -> Result<()> {
        let requests = self.requests()?;
        match &self.group {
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
        }
    }

    pub(super) fn installed(&self) -> Result<bool> {
        match (&self.pin.group, &self.inputs) {
            (Group::Conda(group), Inputs::Conda(records)) => {
                super::conda::installed(group, records)
            }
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
    let (group, inputs) = match provider {
        Provider::Conda => {
            let locked = locked.map(|group| match group {
                Group::Conda(group) => group,
            });
            let (group, records) = super::conda::resolve(&requests, locked, before_date).await?;
            (Group::Conda(group), Inputs::Conda(records))
        }
        Provider::Nix | Provider::Brew => bail!("native package provider is not available"),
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
