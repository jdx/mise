use std::collections::HashMap;

use itertools::Itertools;

use crate::config::Settings;
use crate::registry::REGISTRY;

pub(crate) type Shorthands = HashMap<String, Vec<String>>;

/// The asdf and vfox backends of every registry tool that has one. Walking the
/// whole registry through `backends()` would check every tool for a
/// MISE_BACKENDS_* override and filter every backend it lists, so unless an
/// override may apply this asks each tool for its plugin backends directly.
fn registry_shorthands(has_backend_overrides: bool) -> Shorthands {
    let is_plugin_backend = |full: &str| full.starts_with("asdf:") || full.starts_with("vfox:");
    REGISTRY
        .iter()
        .map(|(id, rt)| {
            let fulls = if has_backend_overrides {
                rt.backends()
                    .into_iter()
                    .filter(|f| is_plugin_backend(f))
                    .collect_vec()
            } else {
                rt.registry_backends_where(is_plugin_backend)
            };
            (
                id.to_string(),
                fulls.into_iter().map(|f| f.to_string()).collect_vec(),
            )
        })
        .filter(|(_, fulls)| !fulls.is_empty())
        .collect()
}

pub(crate) fn get_shorthands(settings: &Settings) -> Shorthands {
    let mut shorthands = HashMap::new();
    if !settings.disable_default_registry {
        shorthands.extend(registry_shorthands(crate::registry::has_backend_overrides()));
    };
    shorthands
}

#[cfg(test)]
mod tests {
    use crate::config::{Config, SettingsExt};

    use super::*;

    #[tokio::test]
    async fn test_registry_shorthands_matches_every_registry_tool() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        Settings::reset(None);
        // Every registry tool's allowed backends, filtered to plugin backends
        // afterwards: what `backends()` returns when no override is set. The
        // shortcut must agree without depending on this process's overrides.
        let expected: Shorthands = REGISTRY
            .iter()
            .map(|(id, rt)| {
                (
                    id.to_string(),
                    rt.registry_backends_where(|_| true)
                        .iter()
                        .filter(|f| f.starts_with("asdf:") || f.starts_with("vfox:"))
                        .map(|f| f.to_string())
                        .collect_vec(),
                )
            })
            .filter(|(_, fulls)| !fulls.is_empty())
            .collect();
        assert!(!expected.is_empty());
        assert_eq!(registry_shorthands(false), expected);
    }
}
