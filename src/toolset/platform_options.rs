//! Tool options that a config's templates render another way for another platform.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;
use jdx_err::Result;

use crate::backend::platform_target::PlatformTarget;
use crate::config::Settings;
use crate::config::settings::SettingsExt;
use crate::tera::contains_template_syntax;
use crate::toolset::{ToolVersionOptions, record_safe_mode_credential_hosts};

/// A call of a template function whose result depends on the platform. It may also match text
/// that is no call, which only costs a render that changes nothing.
static PLATFORM_FN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\b(os|arch|os_family|libc|avx2)\s*\(").unwrap());

/// An expression that is nothing but a call of such a function.
static PLAIN_CALL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\{\{-?\s*(os|arch|os_family|libc|avx2)\s*\([^(){}]*\)\s*-?\}\}").unwrap()
});

/// The platform functions that `template` calls only as a plain `{{ os() }}`, which can be left
/// for a later render. One in a condition, a comparison or a filter has to be known at once.
pub(crate) fn printed_platform_fns(template: &str) -> Vec<&'static str> {
    let rest = PLAIN_CALL.replace_all(template, "");
    let evaluated: Vec<_> = PLATFORM_FN
        .captures_iter(&rest)
        .map(|call| call.get(1).unwrap().as_str())
        .collect();
    crate::tera::PLATFORM_FNS
        .into_iter()
        .filter(|name| !evaluated.contains(name))
        .collect()
}

/// Whether a template in `value`, at any depth, may depend on the platform.
fn reads_platform(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(s) => contains_template_syntax(s) && PLATFORM_FN.is_match(s),
        toml::Value::Array(values) => values.iter().any(reads_platform),
        toml::Value::Table(table) => table.values().any(reads_platform),
        _ => false,
    }
}

/// The options among `options`, as the config has them, whose templates may depend on the
/// platform. Taken before the options are rendered, for [`PlatformOptions::new`].
pub(crate) fn written_for_platform<'a>(
    options: impl IntoIterator<Item = (&'a String, &'a toml::Value)>,
) -> Vec<(String, toml::Value)> {
    options
        .into_iter()
        .filter(|(_, value)| reads_platform(value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The options rendered for a platform.
type ForTarget = dyn Fn(&PlatformTarget) -> Result<IndexMap<String, toml::Value>> + Send + Sync;

/// The options of one tool in a config whose templates call `os()`, `arch()` or another
/// function that depends on the platform. The config is rendered for this machine, so
/// `mise lock` renders these again for each other platform it locks. That is the whole template
/// with everything it can read in the config, so conditions and filters on `os()` work too,
/// which a backend's own render of a leftover `{{ os() }}` could not offer.
#[derive(Clone)]
pub(crate) struct PlatformOptions {
    /// As the config has them.
    written: Arc<Vec<(String, toml::Value)>>,
    /// Rendered as the config loaded, as the tool's request has them.
    rendered: BTreeMap<String, toml::Value>,
    for_target: Arc<ForTarget>,
}

impl std::fmt::Debug for PlatformOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformOptions")
            .field("rendered", &self.rendered)
            .finish_non_exhaustive()
    }
}

impl PlatformOptions {
    /// `written` is from [`written_for_platform`], `rendered` looks up what each of those options
    /// rendered to, and `render` renders one of them for a platform. `None` if there are none.
    /// `project`: not only the operator's own config wrote them, so in safe mode the hosts they
    /// name get no credentials, as for the options rendered when the config loaded.
    pub(crate) fn new<'a>(
        written: Vec<(String, toml::Value)>,
        rendered: impl Fn(&str) -> Option<&'a toml::Value>,
        project: bool,
        render: impl Fn(&str, &mut toml::Value, &PlatformTarget) -> Result<()> + Send + Sync + 'static,
    ) -> Option<Arc<Self>> {
        if written.is_empty() {
            return None;
        }
        let rendered = written
            .iter()
            .filter_map(|(key, _)| Some((key.clone(), rendered(key)?.clone())))
            .collect();
        let written = Arc::new(written);
        let templates = written.clone();
        // Each platform is rendered once, since a template can run a command.
        let by_target: Mutex<BTreeMap<String, IndexMap<String, toml::Value>>> = Default::default();
        let for_target = move |target: &PlatformTarget| {
            let mut by_target = by_target.lock().unwrap();
            let platform = target.to_key();
            if let Some(options) = by_target.get(&platform) {
                return Ok(options.clone());
            }
            let mut options = IndexMap::new();
            for (key, written) in templates.iter() {
                let mut value = written.clone();
                render(key, &mut value, target)?;
                options.insert(key.clone(), value);
            }
            if Settings::safe_mode() {
                record_safe_mode_credential_hosts(&options, project);
            }
            by_target.insert(platform, options.clone());
            Ok(options)
        };
        Some(Arc::new(Self {
            rendered,
            written,
            for_target: Arc::new(for_target),
        }))
    }

    /// Without those that `overridden` names: something other than the config set them.
    pub(crate) fn without(&self, overridden: impl Fn(&str) -> bool) -> Self {
        let mut options = self.clone();
        options.rendered.retain(|key, _| !overridden(key));
        options
    }

    /// Whether the config writes the options of both the same way.
    pub(crate) fn written_like(&self, other: &Self) -> bool {
        self.written == other.written && self.rendered == other.rendered
    }

    /// Replace the options in `options` that this config rendered with their values for
    /// `target`. One that something else set since, such as the command line, is left alone.
    pub(crate) fn apply(
        &self,
        options: &mut ToolVersionOptions,
        target: &PlatformTarget,
    ) -> Result<()> {
        for (key, value) in (self.for_target)(target)? {
            if let Some(current) = options.opts.get_mut(&key)
                && self.rendered.get(&key) == Some(&*current)
            {
                *current = value;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_printed_platform_fns() {
        for (template, evaluated) in [
            ("{{ os() }}-{{- arch(x64='amd64') -}}{{ libc() }}", vec![]),
            (
                "{{ libc() }}{% if os() == 'windows' %}.exe{% endif %}",
                vec!["os"],
            ),
            (
                "{{ os() }}{% if os() == 'windows' %}.exe{% endif %}",
                vec!["os"],
            ),
            ("{{ arch() | upper }}{{ avx2() }}", vec!["arch"]),
        ] {
            let printed = printed_platform_fns(template);
            for name in crate::tera::PLATFORM_FNS {
                assert_eq!(
                    printed.contains(&name),
                    !evaluated.contains(&name),
                    "{template}"
                );
            }
        }
    }
}
