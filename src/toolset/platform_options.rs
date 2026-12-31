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

/// Whether every use `template` makes of the platform is a plain `{{ os() }}`, which can be left
/// for a later render. One in a condition, a comparison or a filter has to be known at once, and
/// a tag such as `{% filter upper %}` can work on the text of any call.
pub(crate) fn only_prints_platform(template: &str) -> bool {
    !template.contains("{%") && !PLATFORM_FN.is_match(&PLAIN_CALL.replace_all(template, ""))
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

/// Renders the options that the keys name for a platform. The result can have others too.
type ForTarget =
    dyn Fn(&PlatformTarget, &[String]) -> Result<IndexMap<String, toml::Value>> + Send + Sync;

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
    /// What the templates can read.
    context: Arc<tera::Context>,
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
        context: tera::Context,
        render: impl Fn(&tera::Context, &str, &mut toml::Value, &PlatformTarget) -> Result<()>
        + Send
        + Sync
        + 'static,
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
        let context = Arc::new(context);
        let read = context.clone();
        // Each option is rendered once for a platform, since a template can run a command.
        let by_target: Mutex<BTreeMap<String, IndexMap<String, toml::Value>>> = Default::default();
        let for_target = move |target: &PlatformTarget, keys: &[String]| {
            let mut by_target = by_target.lock().unwrap();
            let options = by_target.entry(target.to_key()).or_default();
            let mut rendered = false;
            for (key, written) in templates.iter() {
                if options.contains_key(key) || !keys.contains(key) {
                    continue;
                }
                let mut value = written.clone();
                render(&read, key, &mut value, target)?;
                options.insert(key.clone(), value);
                rendered = true;
            }
            if rendered && Settings::safe_mode() {
                record_safe_mode_credential_hosts(options, project);
            }
            Ok(options.clone())
        };
        Some(Arc::new(Self {
            rendered,
            written,
            for_target: Arc::new(for_target),
            context,
        }))
    }

    /// Without those that `overridden` names: something other than the config set them.
    pub(crate) fn without(&self, overridden: impl Fn(&str) -> bool) -> Self {
        let mut options = self.clone();
        options.rendered.retain(|key, _| !overridden(key));
        options
    }

    /// Whether both render the same way everywhere: the same templates, with the same `vars` and
    /// `env`, which each task can set.
    pub(crate) fn renders_like(&self, other: &Self) -> bool {
        self.written == other.written
            && self.rendered == other.rendered
            && ["vars", "env"]
                .into_iter()
                .all(|name| self.context.get(name) == other.context.get(name))
    }

    /// Put the templates of the config back in `options` for what they rendered to.
    pub(crate) fn restore_written(&self, options: &mut ToolVersionOptions) {
        for (key, written) in self.written.iter() {
            if let Some(current) = options.opts.get_mut(key)
                && self.rendered.get(key) == Some(&*current)
            {
                *current = written.clone();
            }
        }
    }

    /// Replace the options in `options` that this config rendered with their values for
    /// `target`. One that something else set since, such as the command line, is left alone, and
    /// its template is not rendered: it may fail there, or run a command.
    pub(crate) fn apply(
        &self,
        options: &mut ToolVersionOptions,
        target: &PlatformTarget,
    ) -> Result<()> {
        let keys: Vec<String> = self
            .rendered
            .iter()
            .filter(|(key, rendered)| options.opts.get(*key) == Some(*rendered))
            .map(|(key, _)| key.clone())
            .collect();
        if keys.is_empty() {
            return Ok(());
        }
        let mut values = (self.for_target)(target, &keys)?;
        for key in keys {
            if let Some(value) = values.swap_remove(&key) {
                options.opts.insert(key, value);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_renders_only_options_in_use() {
        let text = |s: &str| toml::Value::String(s.to_string());
        let host = [
            ("asset_pattern".to_string(), text("host-asset")),
            ("bin".to_string(), text("host-bin")),
        ];
        let written = host
            .iter()
            .map(|(key, _)| (key.clone(), text("{{ os() }}")))
            .collect();
        let platform_options = PlatformOptions::new(
            written,
            |key| host.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            false,
            tera::Context::new(),
            |_, key, value, _| {
                if key == "asset_pattern" {
                    jdx_err::bail!("variable not found");
                }
                *value = toml::Value::String("target-bin".to_string());
                Ok(())
            },
        )
        .unwrap();
        let target = PlatformTarget::from_current();
        let mut options = ToolVersionOptions::default();
        options.opts.extend(host.clone());
        assert!(platform_options.apply(&mut options, &target).is_err());

        // Replaced by another value, or by the same one from somewhere else.
        for (replacement, platform_options) in [
            ("other", (*platform_options).clone()),
            (
                "host-asset",
                platform_options.without(|key| key == "asset_pattern"),
            ),
        ] {
            let mut options = ToolVersionOptions::default();
            options.opts.extend(host.clone());
            (options.opts).insert("asset_pattern".to_string(), text(replacement));
            platform_options.apply(&mut options, &target).unwrap();
            assert_eq!(options.opts["asset_pattern"], text(replacement));
            assert_eq!(options.opts["bin"], text("target-bin"));
        }
    }

    #[test]
    fn test_only_prints_platform() {
        for (template, only_prints) in [
            ("{{ os() }}-{{- arch(x64='amd64') -}}{{ libc() }}", true),
            (
                "{{ libc() }}{% if os() == 'windows' %}.exe{% endif %}",
                false,
            ),
            ("{% filter upper %}{{ arch() }}{% endfilter %}", false),
            ("{{ arch() | upper }}{{ avx2() }}", false),
        ] {
            assert_eq!(only_prints_platform(template), only_prints, "{template}");
        }
    }
}
