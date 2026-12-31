//! Reconcile project requests with pins outside the toolset during an install merge.

use super::{
    Lockfile, LockfileTool, Platform, PlatformTarget, ToolRequest, ToolVersion,
    lockfile_path_for_tool_stub, same_file_path, tool_stub_path,
};
use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::pipx::SelectedPython;
use crate::config::{Config, skip_config_on_share};
use crate::file::display_path;
use crate::task::{TaskToolValue, TaskToolValueExt};
use crate::tera::contains_template_syntax;
use crate::toolset::install_state::state_short;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A request absent from the project toolset, identified by its selector and lock options.
pub(super) type ExtraBinding = (String, BTreeMap<String, String>);

/// Capture project selectors before the platform merge imports old ones.
/// Keep entry order for the final bind, including repeated requests.
pub(super) struct ProjectBindings(Vec<ProjectBinding>);

struct ProjectBinding {
    version: String,
    options: BTreeMap<String, String>,
    specifiers: BTreeSet<String>,
}

impl ProjectBindings {
    pub(super) fn capture(entries: &[LockfileTool]) -> Self {
        Self(
            entries
                .iter()
                .filter(|entry| !entry.specifiers.is_empty())
                .map(|entry| ProjectBinding {
                    version: entry.version.clone(),
                    options: entry.options.clone(),
                    specifiers: entry.specifiers.clone(),
                })
                .collect(),
        )
    }

    /// Replace inherited selectors only on rows refreshed by this project.
    /// Live task, stub and selected-Python bindings are restored afterwards.
    pub(super) fn refresh(&self, tools: &mut [LockfileTool]) {
        for tool in tools {
            let fresh = self
                .0
                .iter()
                .filter(|entry| entry.version == tool.version && entry.options == tool.options)
                .flat_map(|entry| entry.specifiers.iter().cloned())
                .collect::<BTreeSet<_>>();
            if !fresh.is_empty() {
                tool.specifiers = fresh;
            }
        }
    }

    pub(super) fn apply(self, lockfile: &mut Lockfile, short: &str) {
        if lockfile.uses_request_bindings() {
            for entry in self.0 {
                for specifier in entry.specifiers {
                    lockfile.bind_request(short, &specifier, &entry.version, &entry.options);
                }
            }
        }
    }
}

pub(super) fn for_install(
    config: &Config,
    configs: &[PathBuf],
    lockfile_path: &Path,
    lockfile: &Lockfile,
    versions: &HashMap<String, Vec<ToolVersion>>,
) -> HashMap<String, HashSet<ExtraBinding>> {
    let stubs = stub_requests(lockfile_path, lockfile);
    let mut bindings = task_tool_bindings(config, configs, lockfile);
    retain_request_bindings(&mut bindings, &stubs, lockfile);
    retain_unread_stub_bindings(&mut bindings, lockfile_path, lockfile);
    // Options can differ per platform (`compile` applies to the host only), and so can the Python
    // a tool selects, so keep every variant the lockfile can hold.
    let mut platforms = lockfile
        .all_platform_keys()
        .iter()
        .filter_map(|key| Platform::parse(key).ok())
        .collect::<Vec<_>>();
    platforms.push(Platform::current());
    for request in versions
        .values()
        .flatten()
        .map(|tv| &tv.request)
        .chain(&stubs)
    {
        // A bad `python` option must not fail an unrelated lockfile rewrite.
        let dependencies =
            match crate::backend::pipx::selected_python_dependencies(request, &platforms) {
                Ok(dependencies) => dependencies,
                Err(err) => {
                    debug!("skipping selected python of {}: {err:#}", request.ba());
                    continue;
                }
            };
        for dependency in dependencies {
            for platform in &platforms {
                let options = dependency
                    .backend()
                    .and_then(|backend| {
                        backend.locked_options(&dependency, &PlatformTarget::new(platform.clone()))
                    })
                    .unwrap_or_default();
                bindings
                    .entry(state_short(&dependency.ba().short).into_owned())
                    .or_default()
                    .insert((dependency.version(), options));
            }
        }
    }
    bindings
}

fn stub_requests(lockfile_path: &Path, lockfile: &Lockfile) -> Vec<ToolRequest> {
    // Tool stubs are not in the toolset but lock into this file too.
    lockfile
        .tool_stubs()
        .iter()
        .filter_map(|reference| {
            let path = tool_stub_path(lockfile_path, reference);
            // A stub that moved to another lockfile selects nothing here.
            if skip_config_on_share(&path)
                || !path.is_file()
                || !lockfile_path_for_tool_stub(&path)
                    .is_some_and(|(stub_lockfile, _)| same_file_path(&stub_lockfile, lockfile_path))
            {
                return None;
            }
            crate::tool_stub::ToolStubFile::from_file(&path)
                .and_then(|stub| stub.to_tool_request(&path))
                .inspect_err(|err| debug!("skipping tool stub {}: {err:#}", display_path(&path)))
                .ok()
        })
        .collect()
}

/// `mise lock` also records task tools. A merge after installing a project
/// or task tool sees only the project toolset. Keep existing bindings for
/// tasks declared by this file's writers, without loading or rendering tasks.
pub(super) fn task_tool_bindings(
    config: &Config,
    configs: &[PathBuf],
    lockfile: &Lockfile,
) -> HashMap<String, HashSet<ExtraBinding>> {
    let mut bindings = HashMap::<String, HashSet<ExtraBinding>>::new();
    for (name, value) in config.inline_task_tools_for_lock(configs) {
        let Ok(ba) = name.parse::<BackendArg>() else {
            continue;
        };
        // A filtered lock can contain the interpreter without the task tool.
        let pipx = ba.backend_type() == BackendType::Pipx;
        if pipx && !value.has_template() {
            retain_task_python(&mut bindings, lockfile, &name, value.clone(), None);
        } else if pipx
            && !contains_template_syntax(&name)
            && let TaskToolValue::Map(map) = &value
            && let Some(toml::Value::String(selector)) = map.opts.get("python")
            && let Ok(python) = SelectedPython::parse(selector)
                .and_then(|selector| selector.request(crate::toolset::ToolSource::Argument))
        {
            // A literal interpreter does not depend on the task tool's
            // rendered version or other options. Only accept pipx selectors.
            retain_request_bindings(&mut bindings, &[python], lockfile);
        }
        let short = state_short(&ba.short);
        let Some(entries) = lockfile.tools_for(&short) else {
            continue;
        };
        let specifier = match &value {
            TaskToolValue::String(version) => version,
            TaskToolValue::Map(map) => &map.version,
        };
        // Only rendered selectors are recorded. As for tracked-config pruning,
        // never run a task's template during install to discover its value.
        let dynamic = contains_template_syntax(specifier);
        for entry in entries {
            for selector in &entry.specifiers {
                if !dynamic && selector != specifier {
                    continue;
                }
                let mut candidate = value.clone();
                if dynamic {
                    match &mut candidate {
                        TaskToolValue::String(version) => *version = selector.clone(),
                        TaskToolValue::Map(map) => map.version = selector.clone(),
                    }
                }
                // Only compare options we can derive from literal data. Never
                // pass an unrendered option through a backend.
                if !candidate.has_template()
                    && let Ok(tool) = candidate.to_tool_arg(&name)
                    && let Some(request) = tool.tvr
                    && !matches_options(entry, &request)
                {
                    continue;
                }
                if pipx && value.has_template() {
                    retain_task_python(&mut bindings, lockfile, &name, candidate, Some(entry));
                }
                bindings
                    .entry(short.to_string())
                    .or_default()
                    .insert((selector.clone(), entry.options.clone()));
            }
        }
    }
    bindings
}

fn retain_task_python(
    bindings: &mut HashMap<String, HashSet<ExtraBinding>>,
    lockfile: &Lockfile,
    name: &str,
    mut value: TaskToolValue,
    row: Option<&LockfileTool>,
) {
    // A rendered Python selector is available only on the matching task
    // row. Ignore unrelated templated options without evaluating them.
    if let Some(row) = row
        && let TaskToolValue::Map(map) = &mut value
    {
        map.opts.retain(|key, _| key == "python");
        if let Some(toml::Value::String(python)) = map.opts.get_mut("python")
            && contains_template_syntax(python)
            && let Some(locked) = row.options.get("python")
        {
            *python = locked.clone();
        }
    }
    if !value.has_template()
        && !contains_template_syntax(name)
        && let Ok(tool) = value.to_tool_arg(name)
        && let Some(request) = tool.tvr
        && let Ok(Some(python)) = crate::backend::pipx::selected_python_dependency(&request)
    {
        retain_request_bindings(bindings, &[python], lockfile);
    }
}

/// Keep every existing request binding when safe mode does not look at one of the tool stubs: what
/// it requests is then unknown, so each can be its.
pub(super) fn retain_unread_stub_bindings(
    bindings: &mut HashMap<String, HashSet<ExtraBinding>>,
    lockfile_path: &Path,
    lockfile: &Lockfile,
) {
    if !lockfile
        .tool_stubs()
        .iter()
        .any(|reference| skip_config_on_share(&tool_stub_path(lockfile_path, reference)))
    {
        return;
    }
    for (short, rows) in &lockfile.tools {
        let kept = bindings.entry(state_short(short).into_owned()).or_default();
        for row in rows {
            for selector in &row.specifiers {
                kept.insert((selector.clone(), row.options.clone()));
            }
        }
    }
}

/// Keep existing request bindings with matching platform options.
fn retain_request_bindings(
    bindings: &mut HashMap<String, HashSet<ExtraBinding>>,
    requests: &[ToolRequest],
    lockfile: &Lockfile,
) {
    for request in requests {
        let short = state_short(&request.ba().short);
        let selector = request.version();
        for row in lockfile.tools_for(&short).into_iter().flatten() {
            if row.specifiers.contains(&selector) && matches_options(row, request) {
                bindings
                    .entry(short.to_string())
                    .or_default()
                    .insert((selector.clone(), row.options.clone()));
            }
        }
    }
}

// A selector may have distinct platform-specific options, or a retired
// variant. Compare only against the platforms actually recorded for this row.
fn matches_options(entry: &LockfileTool, request: &ToolRequest) -> bool {
    let Ok(backend) = request.backend() else {
        return true;
    };
    let mut platforms = entry
        .platforms
        .keys()
        .chain(&entry.unsupported_platforms)
        .filter_map(|key| Platform::parse(key).ok())
        .peekable();
    let current = platforms.peek().is_none().then(Platform::current);
    platforms.chain(current).any(|platform| {
        backend
            .locked_options(request, &PlatformTarget::new(platform))
            .is_ok_and(|options| options == entry.options)
    })
}

/// Tasks, tool stubs and the Python a pipx tool selects can have their own pins.
/// Restore unbound requests and repair partial platform data for the same
/// variant. Never move a selector back from a newly locked version.
pub(super) fn preserve_extra_bindings(
    merged_tools: &mut Vec<LockfileTool>,
    existing_tools: Option<&Vec<LockfileTool>>,
    selected: &HashSet<ExtraBinding>,
) {
    let Some(existing_tools) = existing_tools else {
        return;
    };
    let binds = |tool: &LockfileTool, (specifier, options): &ExtraBinding| {
        tool.options == *options && tool.specifiers.contains(specifier)
    };
    let unlocked: HashSet<&ExtraBinding> = selected
        .iter()
        .filter(|request| !merged_tools.iter().any(|tool| binds(tool, request)))
        .collect();
    for existing in existing_tools {
        let shared = merged_tools
            .iter_mut()
            .find(|other| other.version == existing.version && other.options == existing.options);
        let bound: BTreeSet<_> = selected
            .iter()
            .filter(|request| binds(existing, request))
            .filter(|request| {
                unlocked.contains(request)
                    || shared.as_ref().is_some_and(|tool| binds(tool, request))
            })
            .map(|(specifier, _)| specifier.clone())
            .collect();
        if bound.is_empty() {
            continue;
        }
        if let Some(shared) = shared {
            shared.specifiers.extend(bound);
            // A refresh of another variant can strip a platform while leaving
            // this selector bound. Keep any result for this variant authoritative.
            for (platform, info) in &existing.platforms {
                if !shared.unsupported_platforms.contains(platform) {
                    shared
                        .platforms
                        .entry(platform.clone())
                        .or_insert_with(|| info.clone());
                }
            }
        } else {
            let mut tool = existing.clone();
            tool.specifiers = bound;
            merged_tools.push(tool);
        }
    }
}
