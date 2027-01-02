//! `mise bootstrap config-roots` (deprecated): the declarations in each
//! selected `[bootstrap].config_roots` root, before composition.

use std::path::PathBuf;

use jdx_err::Result;
use serde::Serialize;

use crate::config::{self, Config};
use crate::path::PathExt;
use crate::system;
use crate::system::hooks::BootstrapHookPhase;
use crate::ui::table::MiseTable;

/// Show non-composed bootstrap declarations in each selected configuration root (deprecated)
///
/// Use this to locate the origin of declarations before composition. For the
/// combined desired state and its changes, use `mise bootstrap plan`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapConfigRoots {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

#[derive(Debug, Serialize)]
struct BootstrapConfigRootsOutput {
    roots: Vec<BootstrapConfigRootOutput>,
}

#[derive(Debug, Serialize)]
struct BootstrapConfigRootOutput {
    #[serde(serialize_with = "system::resources::serialize_path")]
    config_root: PathBuf,
    environments: Vec<String>,
    declares: BootstrapConfigRootDeclarations,
}

#[derive(Debug, Default, Serialize)]
struct BootstrapConfigRootDeclarations {
    packages: BootstrapDeclarationSurface,
    repos: BootstrapDeclarationSurface,
    accounts: BootstrapDeclarationSurface,
    hooks: BootstrapHookDeclarationSurface,
}

#[derive(Debug, Default, Serialize)]
struct BootstrapDeclarationSurface {
    count: usize,
    provenance: Vec<BootstrapDeclarationOrigin>,
}

#[derive(Debug, Default, Serialize)]
struct BootstrapHookDeclarationSurface {
    count: usize,
    phases: Vec<String>,
    provenance: Vec<BootstrapDeclarationOrigin>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct BootstrapDeclarationOrigin {
    #[serde(serialize_with = "system::resources::serialize_path")]
    config: PathBuf,
    environment: Vec<String>,
}

impl BootstrapConfigRoots {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let roots = config
            .selected_bootstrap_config_maps()
            .map(|(config_root, config_files)| {
                let mut environments = vec![];
                let mut declares = BootstrapConfigRootDeclarations::default();
                let config_files = system::bootstrap_host::view_map_of(&config, config_files);
                for cf in config_files.values().rev() {
                    let environment = config::environments_for_config_path(cf.get_path());
                    for name in &environment {
                        if !environments.contains(name) {
                            environments.push(name.clone());
                        }
                    }
                    let Some(bootstrap) = cf.bootstrap_config() else {
                        continue;
                    };
                    let origin = BootstrapDeclarationOrigin {
                        config: cf.get_path().to_path_buf(),
                        environment,
                    };
                    declares.packages.add(bootstrap.packages.len(), &origin);
                    declares.repos.add(bootstrap.repos.len(), &origin);
                    declares
                        .accounts
                        .add(bootstrap.users.len() + bootstrap.groups.len(), &origin);
                    declares.hooks.add(bootstrap.hooks.keys(), &origin);
                }
                BootstrapConfigRootOutput {
                    config_root: config_root.to_path_buf(),
                    environments,
                    declares,
                }
            })
            .collect();
        let output = BootstrapConfigRootsOutput { roots };

        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&output)?);
        } else if output.roots.is_empty() {
            info!("no [bootstrap].config_roots configured");
        } else {
            let mut table = MiseTable::new(
                false,
                &[
                    "Config Root",
                    "Environments",
                    "Packages",
                    "Repos",
                    "Accounts",
                    "Hooks",
                    "Hook Phases",
                ],
            );
            for root in output.roots {
                table.add_row(vec![
                    root.config_root.display_user().to_string(),
                    root.environments.join(", "),
                    root.declares.packages.count.to_string(),
                    root.declares.repos.count.to_string(),
                    root.declares.accounts.count.to_string(),
                    root.declares.hooks.count.to_string(),
                    root.declares.hooks.phases.join(", "),
                ]);
            }
            table.print()?;
        }
        Ok(())
    }
}

impl BootstrapDeclarationSurface {
    fn add(&mut self, count: usize, origin: &BootstrapDeclarationOrigin) {
        if count == 0 {
            return;
        }
        self.count += count;
        if !self.provenance.contains(origin) {
            self.provenance.push(origin.clone());
        }
    }
}

impl BootstrapHookDeclarationSurface {
    fn add<'a>(
        &mut self,
        phases: impl IntoIterator<Item = &'a String>,
        origin: &BootstrapDeclarationOrigin,
    ) {
        let mut count = 0;
        for phase in phases {
            count += 1;
            let phase = BootstrapHookPhase::parse(phase)
                .map(|phase| phase.to_string())
                .unwrap_or_else(|| phase.clone());
            if !self.phases.contains(&phase) {
                self.phases.push(phase);
            }
        }
        if count > 0 {
            self.count += count;
            if !self.provenance.contains(origin) {
                self.provenance.push(origin.clone());
            }
        }
    }
}
