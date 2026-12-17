//! What safe mode leaves out of the tool options it writes back: templates no trusted config
//! lent, and the urls that would be downloaded unchecked without them.

use indexmap::IndexMap;

use crate::config::config_file::ToolOptionTemplate;
use crate::config::env_directive::EnvValue;
use crate::tera::contains_template_syntax;
use crate::toolset::{ToolRequest, ToolVersionOptions};

use super::template::toml_value_has_template;

/// Drop each option of `request` that still holds template syntax and is neither given on the
/// command line (`explicit`) nor written as a template in `templates`. Safe mode keeps project
/// config other than the file being written out of `templates`, but an option such a project
/// declares can still be a template after loading: an expression that reads `version` is left
/// unrendered until the version is known. Written into another file, a later run without safe
/// mode would render it there. In a table option such as `platforms`, only the entries that
/// hold such a template are dropped.
///
/// A dropped checksum would leave its `url` to download unchecked, so a `url` beside it goes
/// too, unless another checksum is pinned there: see [`drops_unverified_url`]. What counts as a
/// checksum is what the tool's backend checks a download against
/// ([`crate::backend::options::checksum_sources`]): the s3 backend reads no `checksum_url`, so
/// one left beside its url does not keep the url.
pub(super) fn drop_unlent_templates(
    request: &mut ToolRequest,
    templates: &[ToolOptionTemplate],
    explicit: &ToolVersionOptions,
) {
    let tool = request.ba().short.clone();
    let sources = crate::backend::options::checksum_sources(&request.ba().backend_type());
    let options = request.options_mut();
    let mut dropped = vec![];
    let mut unverified = vec![];
    options.opts.retain(|k, v| {
        let written: Vec<_> = templates
            .iter()
            .filter_map(|t| t.written.opts.get(k))
            .collect();
        let keep = explicit.opts.contains_key(k)
            || keep_lent_parts(
                v,
                &written,
                std::slice::from_ref(k),
                sources,
                &mut unverified,
            );
        if !keep {
            dropped.push(k.clone());
        }
        keep
    });
    let top_checksum_dropped = drops_unverified_url(&dropped, options.opts.iter(), sources);
    if !explicit.opts.contains_key("url")
        && top_checksum_dropped
        && options.opts.shift_remove("url").is_some()
    {
        warn_unverified_url(&tool, "url");
    }
    // A platform with no checksum of its own is checked against the top-level one, as the
    // http backend looks a platform's option up there when the platform does not set it. So a
    // platform that lost its own checksum keeps its url while a top-level one is left.
    if !crate::backend::options::has_top_level_checksum(options, sources) {
        for at in drop_unverified_platform_urls(
            &mut options.opts,
            &explicit.opts,
            &dropped,
            unverified,
            top_checksum_dropped,
            sources,
        ) {
            warn_unverified_url(&tool, &at);
        }
    }
    options.core.install_env.retain(|k, v| {
        !matches!(v, EnvValue::String(s) if contains_template_syntax(s))
            || explicit.core.install_env.contains_key(k)
            || templates
                .iter()
                .any(|t| t.written.install_env.get(k) == Some(&*v))
    });
}

/// Whether to keep option value `value`, after dropping from it the table entries that hold
/// template syntax and are not written as they are in one of `written`, the same option's value
/// in each config that lent its templates. A table none of whose entries is left is dropped.
/// `at` is the path to `value` in the tool's options. A table that loses its last checksum, one
/// of `sources`, this way (see [`drops_unverified_url`]) has its path added to `unverified`, also
/// with no `url` of its own: a platform's url can be a flat key beside its table.
pub(super) fn keep_lent_parts(
    value: &mut toml::Value,
    written: &[&toml::Value],
    at: &[String],
    sources: &[&str],
    unverified: &mut Vec<Vec<String>>,
) -> bool {
    if !toml_value_has_template(value) || written.contains(&&*value) {
        return true;
    }
    let toml::Value::Table(table) = value else {
        return false;
    };
    let mut dropped = vec![];
    table.retain(|k, entry| {
        let written: Vec<_> = written
            .iter()
            .filter_map(|w| w.as_table()?.get(k))
            .collect();
        let mut entry_at = at.to_vec();
        entry_at.push(k.to_string());
        let keep = keep_lent_parts(entry, &written, &entry_at, sources, unverified);
        if !keep {
            dropped.push(k.to_string());
        }
        keep
    });
    if drops_unverified_url(&dropped, table.iter(), sources) {
        unverified.push(at.to_vec());
    }
    !table.is_empty()
}

/// The tables of per-platform options, and the prefixes of their flat spellings, that the http
/// backend reads.
pub(super) const PLATFORM_TABLES: [&str; 2] = ["platforms", "platform"];

/// Removes the per-platform urls in `opts`, once no top-level checksum is left, that safe mode
/// leaves with no checksum, and returns where each was. A platform is written either as a table
/// in `platforms` (or `platform`) or as flat keys such as `platforms_linux_x64_url` (see
/// [`flat_platform_option`]); the http backend reads both. A platform keeps its url while the
/// backend's own lookup still finds one of `sources` for it
/// ([`crate::backend::options::download_is_checked`]), in either spelling and with a value it
/// reads. Otherwise it loses the url when it lost its own checksum (a flat key of `sources` in
/// `dropped`, or a table path in `unverified`), or when
/// `top_checksum_dropped`, as the url would have been checked against the top-level one. The
/// other paths in `unverified` lose their url as they are.
///
/// The http backend looks up a platform's url and its checksum each under every spelling of the
/// platform (`macos-x64`, `darwin-amd64`, ...), so the spellings are one platform here too: a
/// `darwin-arm64` url is checked against a `macos-arm64` checksum.
///
/// A url given on the command line, in `explicit`, is kept: it was not lent by another config.
pub(super) fn drop_unverified_platform_urls(
    opts: &mut IndexMap<String, toml::Value>,
    explicit: &IndexMap<String, toml::Value>,
    dropped: &[String],
    unverified: Vec<Vec<String>>,
    top_checksum_dropped: bool,
    sources: &[&str],
) -> Vec<String> {
    use crate::backend::static_helpers::preferred_platform_spelling as spelling;
    let mut removed = vec![];
    let mut lost: Vec<String> = dropped
        .iter()
        .filter_map(|k| flat_platform_option(k))
        .filter(|(_, field)| sources.contains(field))
        .map(|(platform, _)| spelling(&platform))
        .collect();
    for at in unverified {
        match at.as_slice() {
            [table, platform] if PLATFORM_TABLES.contains(&table.as_str()) => {
                lost.push(spelling(platform));
            }
            _ => {
                if remove_url_at(opts, &at) {
                    removed.push(format!("{}.url", at.join(".")));
                }
            }
        }
    }
    let with_url = platforms_with_url(opts);
    // Whether a platform's download is still checked is the http backend's own lookup, so the
    // spellings it reads and the values it ignores (a `checksum` array, say) count the same.
    let left = ToolVersionOptions {
        opts: opts.clone().into(),
        ..Default::default()
    };
    let checked = |platform: &str| {
        crate::platform::Platform::parse(platform).is_ok_and(|p| {
            let target = crate::backend::platform_target::PlatformTarget::new(p);
            crate::backend::options::download_is_checked(&left, &target, sources)
        })
    };
    let unchecked: Vec<String> = with_url
        .iter()
        .filter(|platform| (top_checksum_dropped || lost.contains(platform)) && !checked(platform))
        .cloned()
        .collect();
    for table in PLATFORM_TABLES {
        let written: Vec<String> = opts
            .get(table)
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|entries| entries.keys())
            .filter(|platform| unchecked.contains(&spelling(platform)))
            .cloned()
            .collect();
        for platform in written {
            let given = explicit
                .get(table)
                .and_then(|entries| entries.get(&platform)?.get("url"))
                .is_some();
            if !given && remove_url_at(opts, &[table.to_string(), platform.clone()]) {
                removed.push(format!("{table}.{platform}.url"));
            }
        }
    }
    opts.retain(|k, _| {
        let unchecked_url = flat_platform_option(k).is_some_and(|(platform, field)| {
            field == "url" && unchecked.contains(&spelling(&platform))
        }) && !explicit.contains_key(k);
        if unchecked_url {
            removed.push(k.clone());
        }
        !unchecked_url
    });
    // A platform with no url of its own downloads from the top-level one, as the http backend
    // falls back to it. When such a platform lost the checksum that checked it, the top-level url
    // would download it unchecked, so that url goes, unless it was given on the command line.
    // This is decided after the removals above: a platform whose own url just went falls back
    // to the top-level one too. Whether a platform has a url of its own is the backend's lookup
    // without that fallback, so a url it passes over (an array or a table, say) counts as none.
    let after = ToolVersionOptions {
        opts: opts.clone().into(),
        ..Default::default()
    };
    let has_own_url = |platform: &str| {
        crate::platform::Platform::parse(platform).is_ok_and(|p| {
            let target = crate::backend::platform_target::PlatformTarget::new(p);
            crate::backend::static_helpers::lookup_platform_key_for_target(&after, "url", &target)
                .is_some()
        })
    };
    let inherits_unchecked = lost
        .iter()
        .any(|platform| !has_own_url(platform) && !checked(platform));
    if inherits_unchecked && !explicit.contains_key("url") && opts.shift_remove("url").is_some() {
        removed.push("url".to_string());
    }
    removed
}

/// The platforms in `opts` that have a url of their own, in either spelling, each spelled as
/// [`crate::backend::static_helpers::preferred_platform_spelling`] spells it.
fn platforms_with_url(opts: &IndexMap<String, toml::Value>) -> Vec<String> {
    use crate::backend::static_helpers::preferred_platform_spelling as spelling;
    let tables = PLATFORM_TABLES
        .into_iter()
        .filter_map(|table| opts.get(table)?.as_table());
    let mut with_url: Vec<String> = tables
        .flatten()
        .filter(|(_, entry)| entry.as_table().is_some_and(|e| e.contains_key("url")))
        .map(|(platform, _)| spelling(platform))
        .collect();
    with_url.extend(
        opts.keys()
            .filter_map(|k| flat_platform_option(k))
            .filter(|(_, field)| *field == "url")
            .map(|(platform, _)| spelling(&platform)),
    );
    with_url
}

/// The platform and field of flat per-platform option `key`, which the http backend reads as
/// `platforms_<os>_<arch>_<field>` (or `platform_...`) beside the `platforms` table:
/// `("linux-x64", "url")` for `platforms_linux_x64_url`. The platform is spelled as a key of the
/// `platforms` table is; only the fields that decide whether a download is checked are read.
pub(super) fn flat_platform_option(key: &str) -> Option<(String, &'static str)> {
    let rest = PLATFORM_TABLES
        .into_iter()
        .find_map(|table| key.strip_prefix(table)?.strip_prefix('_'))?;
    let (platform, field) = ["checksum_url", "checksum", "url"]
        .into_iter()
        .find_map(|field| Some((rest.strip_suffix(field)?.strip_suffix('_')?, field)))?;
    let (os, arch) = platform.split_once('_')?;
    (!os.is_empty() && !arch.is_empty()).then(|| (format!("{os}-{arch}"), field))
}

/// Removes the `url` of the table at path `at` in `opts`, and each table on the way that is
/// left empty. Whether there was one.
fn remove_url_at(opts: &mut indexmap::IndexMap<String, toml::Value>, at: &[String]) -> bool {
    fn remove_below(value: &mut toml::Value, at: &[String]) -> bool {
        let Some(table) = value.as_table_mut() else {
            return false;
        };
        let Some((key, rest)) = at.split_first() else {
            return table.remove("url").is_some();
        };
        let Some(entry) = table.get_mut(key) else {
            return false;
        };
        let removed = remove_below(entry, rest);
        if removed && entry.as_table().is_some_and(toml::Table::is_empty) {
            table.remove(key);
        }
        removed
    }
    let Some((key, rest)) = at.split_first() else {
        return false;
    };
    let Some(value) = opts.get_mut(key) else {
        return false;
    };
    let removed = remove_below(value, rest);
    if removed && value.as_table().is_some_and(toml::Table::is_empty) {
        opts.shift_remove(key);
    }
    removed
}

/// Whether a `url` beside the `dropped` options would be left with no checksum: one of them is
/// one of `sources`, the options the tool's backend checks a download against
/// ([`crate::backend::options::checksum_sources`]), and none of the options left, `kept`, is.
/// `checksum_expr` is not one: without a `checksum_url` it has no file to read, and the http
/// backend only checks a download against its publisher's checksum when `checksum_url` is set.
pub(super) fn drops_unverified_url<'a>(
    dropped: &[String],
    mut kept: impl Iterator<Item = (&'a String, &'a toml::Value)>,
    sources: &[&str],
) -> bool {
    let is_checksum_option = |k: &String| sources.contains(&k.as_str());
    dropped.iter().any(is_checksum_option)
        && !kept.any(|(k, v)| is_checksum_option(k) && is_read_as_checksum(v))
}

/// Whether the backend reads option value `value` as a checksum: it reads a string (or another
/// scalar), and passes over an array or a table as if the option were not set.
fn is_read_as_checksum(value: &toml::Value) -> bool {
    crate::toolset::scalar_value_to_string(value).is_some()
}

fn warn_unverified_url(tool: &str, at: &str) {
    warn!(
        "not saving {tool}'s {at}: safe mode leaves out its checksum, which is a template, and without it the download would not be checked"
    );
}
