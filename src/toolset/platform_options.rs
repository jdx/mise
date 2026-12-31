//! Tool options that a config's templates render another way for another platform.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use jdx_err::Result;

use crate::backend::platform_target::PlatformTarget;
use crate::tera::contains_template_syntax;
use crate::toolset::ToolVersionOptions;

/// A call of a template function whose result depends on the platform. It may also match text
/// that is no call, which only costs a render that changes nothing.
static PLATFORM_FN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\b(os|arch|os_family|libc|avx2)\s*\(").unwrap());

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
type ForTarget = dyn Fn(&PlatformTarget) -> Result<BTreeMap<String, toml::Value>> + Send + Sync;

/// The options of one tool in a config whose templates call `os()`, `arch()` or another
/// function that depends on the platform. The config is rendered for this machine, so
/// `mise lock` renders these again for each other platform it locks. That is the whole template
/// with everything it can read in the config, so conditions and filters on `os()` work too,
/// which a backend's own render of a leftover `{{ os() }}` could not offer.
pub(crate) struct PlatformOptions {
    /// Rendered as the config loaded, as the tool's request has them.
    rendered: BTreeMap<String, toml::Value>,
    for_target: Box<ForTarget>,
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
    pub(crate) fn new<'a>(
        written: Vec<(String, toml::Value)>,
        rendered: impl Fn(&str) -> Option<&'a toml::Value>,
        render: impl Fn(&str, &mut toml::Value, &PlatformTarget) -> Result<()> + Send + Sync + 'static,
    ) -> Option<Arc<Self>> {
        if written.is_empty() {
            return None;
        }
        let rendered = written
            .iter()
            .filter_map(|(key, _)| Some((key.clone(), rendered(key)?.clone())))
            .collect();
        // Each platform is rendered once, since a template can run a command.
        let by_target: Mutex<BTreeMap<String, BTreeMap<String, toml::Value>>> = Default::default();
        let for_target = move |target: &PlatformTarget| {
            let mut by_target = by_target.lock().unwrap();
            let platform = target.to_key();
            if let Some(options) = by_target.get(&platform) {
                return Ok(options.clone());
            }
            let mut options = BTreeMap::new();
            for (key, written) in &written {
                let mut value = written.clone();
                render(key, &mut value, target)?;
                options.insert(key.clone(), value);
            }
            by_target.insert(platform, options.clone());
            Ok(options)
        };
        Some(Arc::new(Self {
            rendered,
            for_target: Box::new(for_target),
        }))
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
