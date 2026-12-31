//! Finding tasks by name, alias, glob or monorepo path.

use super::Task;
use super::task_dep::TaskDep;
use super::task_load_context::is_workspace_project_task;
use super::task_sources::TaskOutputsExt;
use crate::config;
use crate::config::env_directive::{EnvDirective, Rendered};
use crate::fuzzy::{FuzzyMatcher, FuzzyPattern};
use globset::{GlobBuilder, GlobMatcher};
use itertools::Itertools;
use jdx_err::{Result, bail, err};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::hash::Hash;

impl Task {
    pub fn is_match(&self, pat: &str) -> bool {
        if self.name == pat || self.aliases.iter().any(|i| i == pat) {
            return true;
        }

        // For pattern matching, we need to handle several cases:
        // 1. Simple pattern (e.g., "build") should match monorepo tasks (e.g., "//projects/my.app:build")
        // 2. Full pattern (e.g., "//projects/my.app:build") should only match exact path
        // 3. Known script extensions should be stripped for comparison, but only for a
        //    file task: a TOML task `lint.sh` is found only by the name it declares
        let strip = |name| {
            if self.name_from_file {
                strip_extension(name)
            } else {
                name
            }
        };

        let matches = if let Some((prefix, task_part)) = self.name.rsplit_once(':') {
            // Task name has a colon (e.g., "//projects/my.app:build.sh")
            let task_stripped = strip(task_part);

            if let Some((pat_prefix, pat_task)) = pat.rsplit_once(':') {
                // Pattern also has a colon - compare full paths
                prefix == pat_prefix && task_stripped == strip(pat_task)
            } else {
                // Pattern is simple (no colon) - just compare task names
                task_stripped == strip(pat)
            }
        } else {
            // Simple task name without colon (e.g., "build.sh")
            strip(&self.name) == strip(pat)
        };

        matches || self.is_project_alias(pat) || self.is_path_alias_name(pat)
    }

    /// Whether `pat` is one of the task's aliases behind its project path, like `//pkg:b`.
    fn is_project_alias(&self, pat: &str) -> bool {
        split_monorepo_name(&self.name)
            .zip(split_monorepo_name(pat))
            .is_some_and(|((path, _), (pat_path, alias))| {
                path == pat_path && self.aliases.iter().any(|a| a == alias)
            })
    }

    /// Whether `pat` is a file task's name under a path alias, without its script extension.
    fn is_path_alias_name(&self, pat: &str) -> bool {
        self.name_from_file
            && self
                .path_alias_names
                .iter()
                .any(|name| strip_task_name_extension(name) == pat)
    }
}

/// Extract monorepo path from a task name
/// e.g., "//projects/frontend:test" -> Some("projects/frontend")
/// e.g., "//projects/frontend:test:nested" -> Some("projects/frontend")
/// Returns None if the task name doesn't have monorepo syntax
pub fn extract_monorepo_path(name: &str) -> Option<String> {
    name.strip_prefix("//").and_then(|stripped| {
        // Find the FIRST colon after "//" prefix to handle task names with colons like "do:item-1"
        stripped.find(':').map(|idx| stripped[..idx].to_string())
    })
}

/// Split a monorepo task name into its project path and task part
/// e.g., "//projects/frontend:test:nested" -> Some(("projects/frontend", "test:nested"))
pub(crate) fn split_monorepo_name(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("//")?.split_once(':')
}

/// Build a map of task names and aliases to task references
/// For monorepo tasks, creates entries for both prefixed and unprefixed aliases
/// e.g., task "//:format" with alias "fmt" creates both "//:fmt" and "fmt"
///
/// A task's own name always wins over another task's alias. Without that, a
/// `tests` task aliased to `test` in a parent directory's config would shadow a
/// `test` task defined in the current directory's config (#13219).
pub fn build_task_ref_map<'a, I>(tasks: I) -> BTreeMap<String, &'a Task>
where
    I: Iterator<Item = (&'a String, &'a Task)> + 'a,
{
    let tasks = tasks.map(|(_, t)| t).collect_vec();
    let mut map: BTreeMap<String, &Task> = tasks
        .iter()
        .flat_map(|t| {
            t.aliases.iter().flat_map(|a| {
                // For monorepo tasks, create entries for both prefixed and unprefixed aliases
                // This allows references like "fmt" to resolve to "//:format"
                if a.starts_with("//") || is_workspace_project_task(a) {
                    vec![(a.to_string(), *t)]
                } else if let Some(path) = extract_monorepo_path(&t.name) {
                    vec![(format!("//{}:{}", path, a), *t), (a.to_string(), *t)]
                } else {
                    // Non-monorepo task, use alias as-is
                    vec![(a.to_string(), *t)]
                }
            })
        })
        .collect();
    // Names are inserted last so they replace any alias registered above.
    for t in tasks {
        map.insert(t.name.clone(), t);
    }
    map
}

/// Resolve a task dependency pattern, optionally relative to a parent task.
///
/// `:build` and bare task names resolve within the parent's project, while
/// `./...:build` and other `./`-prefixed paths resolve from the parent's
/// monorepo path.
pub fn resolve_task_pattern(pattern: &str, parent_task: Option<&Task>) -> String {
    let is_relative_path = pattern.starts_with("./");
    // Check if this is a bare task name that should be treated as relative
    let is_bare_name = !is_relative_path
        && !pattern.starts_with("//")
        && !pattern.starts_with("::")
        && !pattern.starts_with(':')
        && !is_workspace_project_task(pattern);
    let parent_is_scoped = parent_task.is_some_and(|parent| {
        parent.name.starts_with("//") || is_workspace_project_task(&parent.name)
    });

    // If pattern starts with ":", is an explicit relative path, or is a bare
    // name in monorepo context, resolve it relative to the parent.
    let should_resolve_relatively = pattern.starts_with(':') && !pattern.starts_with("::")
        || (is_relative_path && parent_task.is_some_and(|parent| parent.name.starts_with("//")))
        || (is_bare_name && parent_is_scoped);

    if should_resolve_relatively && let Some(parent) = parent_task {
        if let Some((project, _)) = parent
            .name
            .split_once('#')
            .filter(|_| is_workspace_project_task(&parent.name))
        {
            return format!("{project}#{}", pattern.strip_prefix(':').unwrap_or(pattern));
        }
        // Extract the path portion from the parent task name
        // For monorepo tasks like "//projects/frontend:test:nested", we need to extract "//projects/frontend"
        // by finding the FIRST colon after the "//" prefix, not the last one
        if let Some(stripped) = parent.name.strip_prefix("//") {
            // Find the first colon after "//" prefix
            if let Some(colon_idx) = stripped.find(':') {
                let parent_path = &stripped[..colon_idx];
                if let Some(relative_path) = pattern.strip_prefix("./") {
                    let separator = if parent_path.is_empty() || relative_path.starts_with(':') {
                        ""
                    } else {
                        "/"
                    };
                    return format!("//{parent_path}{separator}{relative_path}");
                }
                let path = format!("//{parent_path}");
                // If pattern is a bare name, add the colon prefix
                return if is_bare_name {
                    format!("{}:{}", path, pattern)
                } else {
                    format!("{}{}", path, pattern)
                };
            }
        } else if let Some((path, _)) = parent.name.rsplit_once(':') {
            // For non-monorepo tasks, use the old logic
            return format!("{}{}", path, pattern);
        }
    }
    pattern.to_string()
}

pub(super) fn match_tasks_with_context(
    tasks: &BTreeMap<String, &Task>,
    td: &TaskDep,
    parent_task: Option<&Task>,
) -> Result<Vec<Task>> {
    // A dependency that names only tags selects from every task, like `mise run --tag`. It reads
    // the task map directly: an alias is not a pattern, so no lookup may answer for `**`.
    let tag_only = td.task.is_empty() && !td.tags.is_empty();
    let resolved_pattern = if tag_only {
        String::new()
    } else {
        resolve_task_pattern(&td.task, parent_task)
    };
    let mut candidates: Vec<&Task> = if tag_only {
        tasks.values().copied().unique().collect()
    } else {
        tasks
            .get_matching(&resolved_pattern)?
            .into_iter()
            .copied()
            .collect()
    };
    // A bare name in a monorepo task resolves to the parent's project first. When no task there
    // has that name, fall back to the unscoped name so global tasks stay reachable (#15811).
    if candidates.is_empty()
        && !tag_only
        && resolved_pattern != td.task
        && !td.task.starts_with(['/', ':', '.'])
        && !is_workspace_project_task(&td.task)
    {
        // Match only unscoped tasks: `get_matching` retries a grouped name with `//` prepended
        // when the map has monorepo keys, which would run another project's task.
        let unscoped: BTreeMap<String, &Task> = tasks
            .iter()
            .filter(|(k, t)| {
                // A scoped task is also keyed by its unscoped aliases, so check its name too.
                !k.starts_with("//")
                    && !is_workspace_project_task(k)
                    && !t.name.starts_with("//")
                    && !is_workspace_project_task(&t.name)
            })
            .map(|(k, t)| (k.clone(), *t))
            .collect();
        candidates = unscoped
            .get_matching(&td.task)?
            .into_iter()
            .copied()
            .collect();
    }
    let matches = candidates
        .into_iter()
        .filter(|t| td.tags.is_empty() || t.has_any_tag(&td.tags))
        .map(|t| {
            let mut t = t.clone();
            t.args = td.args.clone();
            // Apply env vars from dependency - these affect task identity/deduplication.
            // The declaring task rendered their templates (`TaskDep::render`), so the
            // dependency does not render the result again.
            if !td.env.is_empty() {
                let env_directives: Vec<EnvDirective> = td
                    .env
                    .iter()
                    .map(|(k, v)| EnvDirective::rendered(k.clone(), v.clone(), Rendered::Templates))
                    .collect();
                t = t.with_dependency_env(&env_directives);
                if let Some(config_root) = &t.config_root {
                    let config_root = config_root.clone();
                    t.outputs.re_render_with_env(
                        &mut t.raw_outputs,
                        &mut t.raw_path_env,
                        &td.env,
                        &config_root,
                    )?;
                }
            }
            Ok(t)
        })
        .collect::<Result<Vec<_>>>()?;
    if matches.is_empty() && !td.optional {
        let mut err_msg = if td.tags.is_empty() {
            format!("task not found: {}", td.task)
        } else if td.task.is_empty() {
            format!("no task has the tag: {}", td.tags.join(", "))
        } else {
            format!(
                "no task matching {} has the tag: {}",
                td.task,
                td.tags.join(", ")
            )
        };

        // In monorepo mode, suggest similar tasks using fuzzy matching
        if resolved_pattern.starts_with("//") {
            let mut matcher = FuzzyMatcher::default();
            let resolved_pattern = resolved_pattern.to_lowercase();
            let pattern = FuzzyPattern::new(&resolved_pattern);
            let similar: Vec<String> = tasks
                .keys()
                .filter(|k| k.starts_with("//"))
                .filter_map(|k| {
                    matcher
                        .score_pattern(&k.to_lowercase(), &pattern)
                        .map(|score| (score, k.clone()))
                })
                .sorted_by_key(|(score, _)| std::cmp::Reverse(*score))
                .take(5)
                .map(|(_, k)| k)
                .collect();

            if !similar.is_empty() {
                err_msg.push_str("\n\nDid you mean one of these?");
                for task_name in similar {
                    err_msg.push_str(&format!("\n  - {}", task_name));
                }
            }
        }

        return Err(err!(err_msg));
    };

    Ok(matches)
}

pub trait GetMatchingExt<T> {
    fn get_matching(&self, pat: &str) -> Result<Vec<&T>>;
}

/// What [`GetMatchingExt::get_matching`] needs to know about a task beyond its key.
pub trait TaskMapEntry {
    /// Whether a pattern may give `key` without its script extension ([`strip_extension`]).
    ///
    /// Only a file task's own name qualifies, so `build` finds `mise-tasks/build.sh`, also
    /// when `[monorepo.path_aliases]` shortens the project path in front of it. A TOML task's
    /// name and any other alias are matched only as written.
    fn drops_script_extension(&self, key: &str) -> bool;
}

impl TaskMapEntry for Task {
    fn drops_script_extension(&self, key: &str) -> bool {
        self.name_from_file
            && (key == self.name || self.path_alias_names.iter().any(|name| name == key))
    }
}

impl<T: TaskMapEntry + ?Sized> TaskMapEntry for &T {
    fn drops_script_extension(&self, key: &str) -> bool {
        (**self).drops_script_extension(key)
    }
}

/// Unit tests key plain names to themselves and treat each as a file task's name.
#[cfg(test)]
impl TaskMapEntry for String {
    fn drops_script_extension(&self, _key: &str) -> bool {
        true
    }
}

/// Compile a task-name glob with `:` treated as a group separator.
///
/// globset only assigns recursive semantics to `**` around path separators, so
/// task groups are normalized to `/` before matching. This makes `*` stay
/// within one group while `**` can span zero or more groups.
fn task_name_glob(pattern: &str) -> std::result::Result<GlobMatcher, globset::Error> {
    GlobBuilder::new(&pattern.replace(':', "/"))
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
}

fn task_name_matches(matcher: &GlobMatcher, name: &str, allow_ext_strip: bool) -> bool {
    matcher.is_match(name.replace(':', "/"))
        || (allow_ext_strip && matcher.is_match(strip_extension(name).replace(':', "/")))
}

/// Extensions a file task drops from its name, so `mise-tasks/build.sh` is the task `build`.
///
/// These are the scripts people write tasks in: shells, the common interpreters a shebang
/// names, and the Windows launchers mise runs directly (the default
/// `windows_executable_extensions`, which [`is_script_extension`] also consults as
/// configured). Anything else after the last dot is part of the name: a file task
/// `gen.proto` is `gen.proto`, and a TOML task `test.unit` is never shortened to `test`.
/// Compared case-insensitively, like the extension checks that launch the file.
pub(crate) const SCRIPT_EXTENSIONS: &[&str] = &[
    "bash", "bat", "cjs", "cmd", "com", "exe", "fish", "js", "ksh", "lua", "mjs", "mts", "nu",
    "php", "pl", "ps1", "py", "rb", "sh", "ts", "vbs", "zsh",
];

fn is_script_extension(ext: &str) -> bool {
    SCRIPT_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(ext))
        || config::Settings::get()
            .windows_executable_extensions
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext))
}

/// Strip a known script extension ([`SCRIPT_EXTENSIONS`]) from a task name
/// e.g., "test.js" -> "test", "build" -> "build", "test.unit" -> "test.unit"
/// Special case: hidden files like ".hidden" are preserved to avoid empty strings
pub(crate) fn strip_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        // Don't strip extension if it would result in empty string (hidden files)
        Some((stem, ext)) if !stem.is_empty() && is_script_extension(ext) => stem,
        _ => name,
    }
}

/// [`strip_extension`] for a whole task name, keeping any monorepo path prefix
/// (which may itself contain dots) intact: `//projects/my.app:build.sh` strips
/// to `//projects/my.app:build`.
pub(crate) fn strip_task_name_extension(name: &str) -> Cow<'_, str> {
    match name.split_once(':') {
        Some((path, task)) => {
            let stripped = strip_extension(task);
            if stripped.len() == task.len() {
                Cow::Borrowed(name)
            } else {
                Cow::Owned(format!("{path}:{stripped}"))
            }
        }
        None => Cow::Borrowed(strip_extension(name)),
    }
}

impl<T> GetMatchingExt<T> for BTreeMap<String, T>
where
    T: Eq + Hash + TaskMapEntry,
{
    fn get_matching(&self, pat: &str) -> Result<Vec<&T>> {
        // Exact task identities and aliases take precedence over syntax-based
        // pattern parsing. Workspace task IDs can contain both `:` and `/`
        // (for example, `node:@scope/app#build`) without being monorepo paths.
        if let Some(exact) = self.get(pat) {
            return Ok(vec![exact]);
        }
        if is_workspace_project_task(pat) {
            let (project_pattern, task_pattern) = pat.split_once('#').unwrap();
            let project_matcher = GlobBuilder::new(project_pattern)
                .literal_separator(false)
                .build()
                .map_err(|err| err!("invalid workspace task pattern {pat:?}: {err}"))?
                .compile_matcher();
            let task_matcher = task_name_glob(task_pattern)
                .map_err(|err| err!("invalid workspace task pattern {pat:?}: {err}"))?;
            return Ok(self
                .iter()
                .filter(|(name, _)| {
                    name.split_once('#').is_some_and(|(project, task)| {
                        project_matcher.is_match(project)
                            && task_name_matches(&task_matcher, task, false)
                    })
                })
                .map(|(_, task)| task)
                .unique()
                .collect());
        }

        // === Monorepo pattern matching ===
        // Only patterns starting with '//' or ':' are monorepo patterns
        // Reject patterns that look like monorepo paths but use wrong syntax (have / and : but don't start with // or :)
        if !pat.starts_with("//") && !pat.starts_with(':') {
            // Check if this looks like an attempt at a monorepo path with wrong syntax
            if pat.contains('/') && pat.contains(':') {
                bail!(
                    "relative path syntax '{}' is not supported, use '//{}'  or ':task' for current directory",
                    pat,
                    pat
                )
            }
            // If it doesn't contain glob syntax or ':', it's a simple task name
            if !pat.contains(['*', '?', '[', '{']) && !pat.contains("...") && !pat.contains(':') {
                // Prefer exact name matches; only fall back to extension-stripped
                // matches when there is no exact match. Otherwise a TOML task
                // "hello" and an auto-discovered file task "hello.sh" would both
                // match `mise run hello` and run the script twice (#10298).
                let exact: Vec<&T> = self
                    .iter()
                    .filter(|(k, _)| k.as_str() == pat)
                    .map(|(_, v)| v)
                    .collect();
                if !exact.is_empty() {
                    return Ok(exact);
                }
                return Ok(self
                    .iter()
                    .filter(|(k, v)| v.drops_script_extension(k) && strip_extension(k) == pat)
                    .map(|(_, v)| v)
                    .collect());
            }
            // Regular task patterns use `:` as their group separator. Match the
            // entire task identity here rather than treating the first group as
            // a monorepo path.
            let Some(matcher) = task_name_glob(pat).ok() else {
                return Ok(vec![]);
            };
            // Keys that match without extension stripping suppress only the
            // extension-bearing task that shares their identity, e.g. a file
            // task `hello.sh` next to a toml task `hello` (#10298). Tasks in
            // other groups keep matching through the stripped form (#13273).
            let exact_keys: HashSet<&str> = self
                .iter()
                .filter(|(name, _)| task_name_matches(&matcher, name, false))
                .map(|(name, _)| name.as_str())
                .collect();
            let matched: Vec<&T> = self
                .iter()
                .filter(|(name, task)| {
                    exact_keys.contains(name.as_str())
                        || (task_name_matches(&matcher, name, task.drops_script_extension(name))
                            && !exact_keys.contains(strip_extension(name)))
                })
                .map(|(_, task)| task)
                .unique()
                .collect();
            if !matched.is_empty() {
                return Ok(matched);
            }
            if self.keys().any(|k| k.starts_with("//")) {
                return self.get_matching(&format!("//{pat}"));
            }
            return Ok(vec![]);
        }

        // === Parse monorepo pattern ===
        let normalized_pat = if pat.starts_with("//") {
            pat.to_string()
        } else if pat.starts_with(':') {
            // Special case: :task should have been expanded before calling get_matching
            // If we reach here, it means the expansion didn't happen properly
            bail!(
                "task pattern '{pat}' is not valid here; use '{}' to run a task in the current project",
                pat.trim_start_matches(':')
            )
        } else {
            pat.to_string()
        };

        // Split pattern into path and task parts
        // Pattern format: //path/...:task* or //path:task*
        let parts: Vec<&str> = normalized_pat.splitn(2, ':').collect();
        if pat.starts_with("//") && parts.len() == 1 {
            bail!(
                "missing task name in monorepo path '{}', use '{}:<task>' or '{}:*' to run all tasks in that path",
                pat,
                pat,
                pat
            );
        }
        let (path_pattern, task_pattern) = match parts.as_slice() {
            [path, task] => (*path, *task),
            [path] => (*path, "*"),
            _ => (normalized_pat.as_str(), "*"),
        };

        // === Convert ellipsis to glob syntax ===
        // Convert ellipsis (...) to glob pattern (**)
        // //... matches everything, //foo/... matches foo and all subdirs
        let path_glob = path_pattern.replace("...", "**");
        let trailing_ellipsis_base = path_pattern
            .strip_suffix("/...")
            .map(|base| if base == "/" { "//" } else { base });

        // Task groups use `:` as their separator. The task matcher normalizes
        // that separator so `*` matches one group and `**` matches recursively.
        let task_glob = task_pattern;

        // === Build glob matchers once (performance optimization) ===
        // Build path matcher for absolute patterns
        let path_matcher = GlobBuilder::new(&path_glob)
            .literal_separator(true)
            .build()
            .ok()
            .map(|b| b.compile_matcher());
        let trailing_ellipsis_base_matcher = trailing_ellipsis_base
            .and_then(|base| GlobBuilder::new(base).literal_separator(true).build().ok())
            .map(|glob| glob.compile_matcher());

        let task_matcher = task_name_glob(task_glob).ok();

        // === Match tasks ===
        // Whether a key matches the pattern. `allow_ext_strip` enables the
        // extension-stripped fallback for the task part; we run an exact pass first
        // and only fall back to stripping when nothing matched exactly, so a toml
        // task `//pkg:hello` is not joined by a file task `//pkg:hello.sh` for the
        // pattern `//pkg:hello` (which would run the script twice — #10298). The
        // path part and wildcard (`*`) task patterns are unaffected by the flag.
        let entry_matches = |k: &str, allow_ext_strip: bool| -> bool {
            // Split task name into path and task parts
            let key_parts: Vec<&str> = k.splitn(2, ':').collect();
            let (key_path, key_task) = match key_parts.as_slice() {
                [path, task] => (*path, *task),
                [path] => (*path, ""),
                _ => (k, ""),
            };

            // Match path part with ellipsis support
            let path_matches = if let Some(ref matcher) = path_matcher {
                matcher.is_match(key_path)
                    || trailing_ellipsis_base_matcher
                        .as_ref()
                        .is_some_and(|base_matcher| base_matcher.is_match(key_path))
            } else {
                false
            };

            let task_matches = task_matcher
                .as_ref()
                .is_some_and(|matcher| task_name_matches(matcher, key_task, allow_ext_strip));

            path_matches && task_matches
        };

        // The extension-stripped form of a key, keeping any monorepo path
        // prefix (which may itself contain dots) intact.
        let stripped_key = strip_task_name_extension;

        // Keys that match without extension stripping suppress only the
        // extension-bearing task that shares their identity, e.g. a file task
        // `//pkg:hello.sh` next to a toml task `//pkg:hello` (#10298). A task
        // in another package still matches through its stripped form, so one
        // package declaring the task in toml no longer removes every other
        // package's file task from a glob (#13273).
        let exact_keys: HashSet<&str> = self
            .iter()
            .filter(|(k, _)| entry_matches(k.as_str(), false))
            .map(|(k, _)| k.as_str())
            .collect();
        Ok(self
            .iter()
            .filter(|(k, t)| {
                exact_keys.contains(k.as_str())
                    || (entry_matches(k.as_str(), t.drops_script_extension(k))
                        && !exact_keys.contains(&*stripped_key(k)))
            })
            .map(|(_, t)| t)
            .unique()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::task::Task;

    use pretty_assertions::assert_eq;

    #[test]
    fn test_resolve_task_pattern() {
        use super::resolve_task_pattern;

        // Test 1: Relative pattern with monorepo parent task
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":build", Some(&parent_task)),
            "//projects/frontend:build"
        );

        // Test 2: Relative pattern with different parent
        let parent_task = Task {
            name: "//libs/shared:lint".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":compile", Some(&parent_task)),
            "//libs/shared:compile"
        );

        // Test 3: Absolute pattern should not be modified
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("//projects/backend:build", Some(&parent_task)),
            "//projects/backend:build"
        );

        // Test 4: Simple task name with monorepo parent should resolve relatively (NEW BEHAVIOR)
        assert_eq!(
            resolve_task_pattern("build", Some(&parent_task)),
            "//projects/frontend:build"
        );

        // Test 5: Relative pattern without parent task (no resolution)
        assert_eq!(resolve_task_pattern(":build", None), ":build");

        // Test 6: Non-monorepo task - colon pattern should not resolve
        let parent_task = Task {
            name: "test".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_task_pattern(":build", Some(&parent_task)), ":build");

        // Test 6a: Non-monorepo task - bare name should not resolve
        assert_eq!(resolve_task_pattern("build", Some(&parent_task)), "build");

        // Test 7: Root monorepo task (empty path)
        let parent_task = Task {
            name: "//:root-task".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":other", Some(&parent_task)),
            "//:other"
        );

        // Test 8: Double colon should not be treated as relative
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("::global", Some(&parent_task)),
            "::global"
        );

        // Stable workspace task IDs resolve relative dependencies within the
        // same project rather than treating the provider prefix as a path.
        let parent_task = Task {
            name: "node:@scope/app#build".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":test", Some(&parent_task)),
            "node:@scope/app#test"
        );
        assert_eq!(
            resolve_task_pattern("lint", Some(&parent_task)),
            "node:@scope/app#lint"
        );
        assert_eq!(
            resolve_task_pattern("node:@scope/other#test", Some(&parent_task)),
            "node:@scope/other#test"
        );

        // Test 9: Pattern with wildcards
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":test*", Some(&parent_task)),
            "//projects/frontend:test*"
        );

        // Test 10: Deep nested path
        let parent_task = Task {
            name: "//a/b/c/d:task".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":dep", Some(&parent_task)),
            "//a/b/c/d:dep"
        );

        // Test 11: Task name with colon (e.g., "do:item-1")
        // This is the bug that was fixed - we need to split on the FIRST colon after //
        let parent_task = Task {
            name: "//submodule:do:item-1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":before", Some(&parent_task)),
            "//submodule:before"
        );

        // Test 12: Another task name with multiple colons
        let parent_task = Task {
            name: "//project:test:unit:fast".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":setup", Some(&parent_task)),
            "//project:setup"
        );

        // Test 13: Bare name without parent task (no resolution)
        assert_eq!(resolve_task_pattern("build", None), "build");

        // Test 14: Bare name with different monorepo parent
        let parent_task = Task {
            name: "//libs/shared:lint".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("compile", Some(&parent_task)),
            "//libs/shared:compile"
        );

        // Test 15: Bare name with root monorepo task
        let parent_task = Task {
            name: "//:root-task".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("other", Some(&parent_task)),
            "//:other"
        );

        // Test 16: Bare name with task containing colons
        let parent_task = Task {
            name: "//submodule:do:item-1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("before", Some(&parent_task)),
            "//submodule:before"
        );

        // Test 17: Absolute path should not be modified even with monorepo parent
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("//other/module:task", Some(&parent_task)),
            "//other/module:task"
        );

        // Test 18: Global task (::) should not be modified
        assert_eq!(
            resolve_task_pattern("::global", Some(&parent_task)),
            "::global"
        );

        // Explicit relative paths resolve from the declaring task's monorepo path.
        assert_eq!(
            resolve_task_pattern("./...:test:*", Some(&parent_task)),
            "//projects/frontend/...:test:*"
        );
        assert_eq!(
            resolve_task_pattern("./child:build", Some(&parent_task)),
            "//projects/frontend/child:build"
        );
        assert_eq!(
            resolve_task_pattern("./:build", Some(&parent_task)),
            "//projects/frontend:build"
        );

        // Root tasks resolve ./ directly beneath the monorepo root.
        let root_task = Task {
            name: "//:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("./...:test:*", Some(&root_task)),
            "//...:test:*"
        );
        assert_eq!(
            resolve_task_pattern("./:build", Some(&root_task)),
            "//:build"
        );

        // Explicit relative paths need a monorepo parent.
        let regular_task = Task {
            name: "test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("./...:test:*", Some(&regular_task)),
            "./...:test:*"
        );
        assert_eq!(resolve_task_pattern("./...:test:*", None), "./...:test:*");
    }

    #[test]
    fn test_extract_monorepo_path() {
        use super::extract_monorepo_path;

        // Test 1: Simple monorepo task
        assert_eq!(
            extract_monorepo_path("//projects/frontend:test"),
            Some("projects/frontend".to_string())
        );

        // Test 2: Root level task
        assert_eq!(extract_monorepo_path("//:root-task"), Some("".to_string()));

        // Test 3: Deep nested path
        assert_eq!(
            extract_monorepo_path("//a/b/c/d:task"),
            Some("a/b/c/d".to_string())
        );

        // Test 4: Non-monorepo task (no // prefix)
        assert_eq!(extract_monorepo_path("regular-task"), None);

        // Test 5: Task name with colon (e.g., "do:item-1")
        // This was the bug - we need to extract based on FIRST colon after //
        assert_eq!(
            extract_monorepo_path("//submodule:do:item-1"),
            Some("submodule".to_string())
        );

        // Test 6: Multiple colons in task name
        assert_eq!(
            extract_monorepo_path("//project:test:unit:fast"),
            Some("project".to_string())
        );

        // Test 7: Complex path with colons in task name
        assert_eq!(
            extract_monorepo_path("//apps/backend:build:prod"),
            Some("apps/backend".to_string())
        );
    }

    #[test]
    fn test_strip_extension() {
        use super::strip_extension;

        // Test 1: Single extension
        assert_eq!(strip_extension("task.sh"), "task");
        assert_eq!(strip_extension("build.js"), "build");
        assert_eq!(strip_extension("test.py"), "test");

        // Test 2: Multiple extensions (only strips rightmost one)
        assert_eq!(strip_extension("backup.test.js"), "backup.test");
        assert_eq!(strip_extension("build.release.sh"), "build.release");

        // Test 2b: Unknown extensions are part of the name
        assert_eq!(strip_extension("file.tar.gz"), "file.tar.gz");
        assert_eq!(strip_extension("gen.proto"), "gen.proto");

        // Test 2c: Known extensions match case-insensitively
        assert_eq!(strip_extension("BUILD.PS1"), "BUILD");

        // Test 3: No extension
        assert_eq!(strip_extension("task"), "task");
        assert_eq!(strip_extension("build"), "build");

        // Test 4: Hidden files (starting with dot)
        // Now preserved to avoid empty strings
        assert_eq!(strip_extension(".hidden"), ".hidden");
        assert_eq!(strip_extension(".gitignore"), ".gitignore");

        // Test 5: Hidden files with extension
        assert_eq!(strip_extension(".hidden.sh"), ".hidden");
        assert_eq!(strip_extension(".config.json"), ".config.json");

        // Test 6: Empty string
        assert_eq!(strip_extension(""), "");

        // Test 7: Only extension separator (preserved to avoid empty string)
        assert_eq!(strip_extension("."), ".");

        // Test 8: Multiple dots with extension
        assert_eq!(strip_extension("my.task.name.js"), "my.task.name");

        // Test 9: Path-like names (shouldn't treat / as special)
        assert_eq!(strip_extension("path/to/task.sh"), "path/to/task");
        assert_eq!(strip_extension("path/task"), "path/task");

        // Test 10: Task names with dots in the middle
        assert_eq!(strip_extension("test.unit"), "test.unit");
        assert_eq!(strip_extension("test.e2e"), "test.e2e");
        assert_eq!(strip_extension("build.prod.js"), "build.prod");
    }

    #[test]
    fn test_strip_task_name_extension() {
        use super::strip_task_name_extension;

        assert_eq!(strip_task_name_extension("hello.sh"), "hello");
        assert_eq!(strip_task_name_extension("hello"), "hello");
        // A dot in the monorepo path prefix is not an extension.
        assert_eq!(
            strip_task_name_extension("//projects/my.app:build.sh"),
            "//projects/my.app:build"
        );
        assert_eq!(
            strip_task_name_extension("//projects/my.app:build"),
            "//projects/my.app:build"
        );
        // Task groups keep their colons; only the rightmost dot goes.
        assert_eq!(
            strip_task_name_extension("//pkg:build:frontend.sh"),
            "//pkg:build:frontend"
        );
        // Hidden files keep their leading dot rather than stripping to empty.
        assert_eq!(strip_task_name_extension(".hidden"), ".hidden");
        // Only script extensions go.
        assert_eq!(
            strip_task_name_extension("//pkg:test.unit"),
            "//pkg:test.unit"
        );
    }

    #[test]
    fn test_get_matching_does_not_strip_toml_style_suffixes() {
        use super::GetMatchingExt;

        let tasks: BTreeMap<String, String> = ["test.unit", "test.e2e", "build.sh"]
            .into_iter()
            .map(|name| (name.to_string(), name.to_string()))
            .collect();

        assert!(tasks.get_matching("test").unwrap().is_empty());
        assert_eq!(tasks.get_matching("test.unit").unwrap(), vec!["test.unit"]);
        assert_eq!(tasks.get_matching("build").unwrap(), vec!["build.sh"]);
    }

    #[test]
    fn test_only_file_tasks_match_without_their_script_extension() {
        use super::GetMatchingExt;

        let task = |name: &str, name_from_file: bool| Task {
            name: name.to_string(),
            name_from_file,
            ..Default::default()
        };
        let toml_lint = task("lint.sh", false);
        let file_build = task("build.sh", true);
        let toml_pkg_lint = task("//pkg:lint.sh", false);
        let file_pkg_build = task("//pkg:build.sh", true);

        assert!(toml_lint.is_match("lint.sh"));
        assert!(!toml_lint.is_match("lint"));
        assert!(file_build.is_match("build"));
        assert!(!toml_pkg_lint.is_match("lint"));
        assert!(!toml_pkg_lint.is_match("//pkg:lint"));
        assert!(file_pkg_build.is_match("//pkg:build"));

        let map = |tasks: &[&Task]| -> BTreeMap<String, Task> {
            tasks
                .iter()
                .map(|task| (task.name.clone(), (*task).clone()))
                .collect()
        };
        let names = |tasks: &BTreeMap<String, Task>, pat: &str| {
            tasks
                .get_matching(pat)
                .unwrap()
                .into_iter()
                .map(|task| task.name.clone())
                .collect::<Vec<_>>()
        };
        let flat = map(&[&toml_lint, &file_build]);
        let pkg = map(&[&toml_pkg_lint, &file_pkg_build]);

        assert!(names(&flat, "lint").is_empty());
        assert_eq!(names(&flat, "lint.sh"), vec!["lint.sh"]);
        assert_eq!(names(&flat, "build"), vec!["build.sh"]);
        // `?` takes one character, so these globs match only a stem.
        assert!(names(&flat, "lin?").is_empty());
        assert_eq!(names(&flat, "buil?"), vec!["build.sh"]);
        assert!(names(&pkg, "//pkg:lint").is_empty());
        assert!(names(&pkg, "//pkg:lin?").is_empty());
        assert_eq!(names(&pkg, "//pkg:lint.sh"), vec!["//pkg:lint.sh"]);
        assert_eq!(names(&pkg, "//pkg:build"), vec!["//pkg:build.sh"]);
        assert_eq!(names(&pkg, "//pkg:buil?"), vec!["//pkg:build.sh"]);

        // Under a path alias (`p` for `pkg`) the same task answers to the same names. An alias
        // that is not the task's own name keeps its extension.
        let under_p = |task: &Task, name: &str| Task {
            path_alias_names: [name.to_string()].into(),
            ..task.clone()
        };
        let toml_pkg_lint = under_p(&toml_pkg_lint, "//p:lint.sh");
        let file_pkg_build = Task {
            aliases: vec!["b".to_string()],
            ..under_p(&file_pkg_build, "//p:build.sh")
        };
        let mut aliased = pkg.clone();
        aliased.insert("//p:lint.sh".into(), toml_pkg_lint.clone());
        aliased.insert("//p:build.sh".into(), file_pkg_build.clone());
        aliased.insert("//p:other.sh".into(), file_pkg_build.clone());
        aliased.insert("//written:build.sh".into(), file_pkg_build.clone());
        assert_eq!(names(&aliased, "//p:build"), vec!["//pkg:build.sh"]);
        assert_eq!(names(&aliased, "//p:buil?"), vec!["//pkg:build.sh"]);
        assert!(names(&aliased, "//p:lint").is_empty());
        assert!(names(&aliased, "//p:other").is_empty());
        assert!(names(&aliased, "//written:build").is_empty());

        // `is_match` decides whether `mise <task>` is a task at all.
        assert!(file_pkg_build.is_match("//p:build"));
        assert!(file_pkg_build.is_match("//pkg:b"));
        assert!(!file_pkg_build.is_match("//written:build"));
        assert!(!file_pkg_build.is_match("//other:b"));
        assert!(!toml_pkg_lint.is_match("//p:lint"));
    }

    #[test]
    fn test_get_matching_wildcard_does_not_match_parent() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("test".to_string(), "test".to_string());
        tasks.insert("test:foo".to_string(), "test:foo".to_string());
        tasks.insert("test:bar".to_string(), "test:bar".to_string());

        // "test:*" should match "test:foo" and "test:bar" but NOT "test" itself
        let matches = tasks.get_matching("test:*").unwrap();
        assert_eq!(
            matches,
            vec![&"test:bar".to_string(), &"test:foo".to_string()]
        );

        // Bare name "test" should still match the "test" task (implicit wildcard)
        let matches = tasks.get_matching("test").unwrap();
        assert!(matches.contains(&&"test".to_string()));
    }

    #[test]
    fn test_get_matching_respects_task_group_boundaries() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            ("test".to_string(), "test".to_string()),
            ("test:local".to_string(), "test:local".to_string()),
            (
                "test:units:local".to_string(),
                "test:units:local".to_string(),
            ),
            (
                "test:integration:local".to_string(),
                "test:integration:local".to_string(),
            ),
            (
                "test:e2e:happy:local".to_string(),
                "test:e2e:happy:local".to_string(),
            ),
        ]);

        assert_eq!(
            tasks.get_matching("test:*:local").unwrap(),
            vec![
                &"test:integration:local".to_string(),
                &"test:units:local".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("test:**:local").unwrap(),
            vec![
                &"test:e2e:happy:local".to_string(),
                &"test:integration:local".to_string(),
                &"test:local".to_string(),
                &"test:units:local".to_string(),
            ]
        );
        assert!(
            tasks
                .get_matching("test:*")
                .unwrap()
                .contains(&&"test:local".to_string())
        );
        assert!(
            !tasks
                .get_matching("test:*")
                .unwrap()
                .contains(&&"test".to_string())
        );
    }

    #[test]
    fn test_get_matching_group_globs_support_other_glob_syntax() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            (
                "generate:completions".to_string(),
                "generate:completions".to_string(),
            ),
            (
                "generate:docs:api".to_string(),
                "generate:docs:api".to_string(),
            ),
            (
                "generate:docs:api:deep".to_string(),
                "generate:docs:api:deep".to_string(),
            ),
            ("check:a".to_string(), "check:a".to_string()),
            ("check:b".to_string(), "check:b".to_string()),
            ("check:ab".to_string(), "check:ab".to_string()),
        ]);

        assert_eq!(
            tasks.get_matching("generate:{completions,docs:*}").unwrap(),
            vec![
                &"generate:completions".to_string(),
                &"generate:docs:api".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("check:?").unwrap(),
            vec![&"check:a".to_string(), &"check:b".to_string()]
        );
        assert_eq!(
            tasks.get_matching("check:[ab]").unwrap(),
            vec![&"check:a".to_string(), &"check:b".to_string()]
        );
    }

    #[test]
    fn test_get_matching_group_boundaries_in_monorepo_and_workspace_tasks() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            (
                "//pkg:test:units:local".to_string(),
                "//pkg:test:units:local".to_string(),
            ),
            (
                "//pkg:test:e2e:happy:local".to_string(),
                "//pkg:test:e2e:happy:local".to_string(),
            ),
            (
                "node:@scope/app#test:units:local".to_string(),
                "node:@scope/app#test:units:local".to_string(),
            ),
            (
                "node:@scope/app#test:e2e:happy:local".to_string(),
                "node:@scope/app#test:e2e:happy:local".to_string(),
            ),
        ]);

        assert_eq!(
            tasks.get_matching("//pkg:test:*:local").unwrap(),
            vec![&"//pkg:test:units:local".to_string()]
        );
        assert_eq!(
            tasks.get_matching("//pkg:test:**:local").unwrap(),
            vec![
                &"//pkg:test:e2e:happy:local".to_string(),
                &"//pkg:test:units:local".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("node:@scope/app#test:*:local").unwrap(),
            vec![&"node:@scope/app#test:units:local".to_string()]
        );
        assert_eq!(
            tasks.get_matching("node:@scope/app#test:**:local").unwrap(),
            vec![
                &"node:@scope/app#test:e2e:happy:local".to_string(),
                &"node:@scope/app#test:units:local".to_string(),
            ]
        );
    }

    #[test]
    fn test_get_matching_monorepo_project_without_slash_prefix() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            ("//web:build".to_string(), "//web:build".to_string()),
            ("//web:dev".to_string(), "//web:dev".to_string()),
            ("//api:build".to_string(), "//api:build".to_string()),
        ]);

        assert_eq!(
            tasks.get_matching("web:build").unwrap(),
            vec![&"//web:build".to_string()]
        );
        assert_eq!(
            tasks.get_matching("web:*").unwrap(),
            vec![&"//web:build".to_string(), &"//web:dev".to_string()]
        );
        assert_eq!(
            tasks.get_matching("api:build").unwrap(),
            vec![&"//api:build".to_string()]
        );
        assert!(tasks.get_matching("web:missing").unwrap().is_empty());
        assert!(tasks.get_matching("missing:build").unwrap().is_empty());

        // A root task whose name contains `:` still wins over the project
        // interpretation of the same pattern.
        let shadowed = BTreeMap::from([
            ("//web:build".to_string(), "//web:build".to_string()),
            ("web:build".to_string(), "web:build".to_string()),
        ]);
        assert_eq!(
            shadowed.get_matching("web:build").unwrap(),
            vec![&"web:build".to_string()]
        );

        // Outside a monorepo the pattern must not gain a `//` interpretation.
        let flat = BTreeMap::from([("test:units".to_string(), "test:units".to_string())]);
        assert!(flat.get_matching("web:build").unwrap().is_empty());
    }

    #[test]
    fn test_get_matching_prefers_exact_over_extension_stripped() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        // #10298: a TOML task "hello" and an auto-discovered file task "hello.sh"
        // coexist; `mise run hello` must match only the exact "hello", not also
        // "hello.sh" (which would run the script twice).
        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("hello".to_string(), "hello".to_string());
        tasks.insert("hello.sh".to_string(), "hello.sh".to_string());

        let matches = tasks.get_matching("hello").unwrap();
        assert_eq!(matches, vec![&"hello".to_string()]);

        // Exact match for the file task's own name still works.
        let matches = tasks.get_matching("hello.sh").unwrap();
        assert_eq!(matches, vec![&"hello.sh".to_string()]);

        // Extension-stripped fallback still applies when there is no exact match
        // (e.g. `mise run build` runs a `build.js` file task).
        let mut only_file: BTreeMap<String, String> = BTreeMap::new();
        only_file.insert("build.js".to_string(), "build.js".to_string());
        let matches = only_file.get_matching("build").unwrap();
        assert_eq!(matches, vec![&"build.js".to_string()]);
    }

    #[test]
    fn test_get_matching_prefers_exact_monorepo() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        // #10298 in monorepo form: `//pkg:hello` (toml) and `//pkg:hello.sh` (file)
        // coexist; the monorepo pattern must match only the exact task part, not
        // also the extension-stripped file task.
        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("//pkg:hello".to_string(), "//pkg:hello".to_string());
        tasks.insert("//pkg:hello.sh".to_string(), "//pkg:hello.sh".to_string());

        let matches = tasks.get_matching("//pkg:hello").unwrap();
        assert_eq!(matches, vec![&"//pkg:hello".to_string()]);

        let matches = tasks.get_matching("//pkg:hello.sh").unwrap();
        assert_eq!(matches, vec![&"//pkg:hello.sh".to_string()]);

        // Extension-stripped fallback still applies in monorepo form when there is
        // no exact match (e.g. `//pkg:migrate` resolving a `migrate.sh` file task).
        let mut only_file: BTreeMap<String, String> = BTreeMap::new();
        only_file.insert(
            "//pkg:migrate.sh".to_string(),
            "//pkg:migrate.sh".to_string(),
        );
        let matches = only_file.get_matching("//pkg:migrate").unwrap();
        assert_eq!(matches, vec![&"//pkg:migrate.sh".to_string()]);
    }

    #[test]
    fn test_get_matching_trailing_ellipsis_includes_base_path() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            ("//:test".to_string(), "//:test".to_string()),
            ("//apps/web:test".to_string(), "//apps/web:test".to_string()),
            (
                "//apps/web/e2e:test".to_string(),
                "//apps/web/e2e:test".to_string(),
            ),
            ("//apps/api:test".to_string(), "//apps/api:test".to_string()),
        ]);

        assert_eq!(
            tasks.get_matching("//apps/web/...:test").unwrap(),
            vec![
                &"//apps/web/e2e:test".to_string(),
                &"//apps/web:test".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("//...:test").unwrap(),
            vec![
                &"//:test".to_string(),
                &"//apps/api:test".to_string(),
                &"//apps/web/e2e:test".to_string(),
                &"//apps/web:test".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("//apps/*/...:test").unwrap(),
            vec![
                &"//apps/api:test".to_string(),
                &"//apps/web/e2e:test".to_string(),
                &"//apps/web:test".to_string(),
            ]
        );
    }

    #[test]
    fn test_get_matching_resolves_aliases() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("pr:remove".to_string(), "pr:remove".to_string());
        tasks.insert("prr".to_string(), "pr:remove".to_string());

        let matches = tasks.get_matching("prr").unwrap();
        assert_eq!(matches, vec![&"pr:remove".to_string()]);

        let matches = tasks.get_matching("pr:remove").unwrap();
        assert_eq!(matches, vec![&"pr:remove".to_string()]);
    }

    #[test]
    fn test_build_task_ref_map_prefers_names_over_aliases() {
        use std::collections::BTreeMap;

        use crate::task::Task;

        use super::build_task_ref_map;

        // A `tests` task aliased to `test` must not shadow a task actually
        // named `test`, regardless of which config defined it (#13219).
        let test = Task {
            name: "test".to_string(),
            ..Default::default()
        };
        let tests = Task {
            name: "tests".to_string(),
            aliases: vec!["test".to_string()],
            ..Default::default()
        };
        let tasks: BTreeMap<String, Task> = [test.clone(), tests.clone()]
            .into_iter()
            .map(|t| (t.name.clone(), t))
            .collect();

        let refs = build_task_ref_map(tasks.iter());
        assert_eq!(refs.get("test").map(|t| t.name.as_str()), Some("test"));
        assert_eq!(refs.get("tests").map(|t| t.name.as_str()), Some("tests"));

        // The alias still resolves when no task claims that name.
        let only_tests: BTreeMap<String, Task> =
            [(tests.name.clone(), tests)].into_iter().collect();
        let refs = build_task_ref_map(only_tests.iter());
        assert_eq!(refs.get("test").map(|t| t.name.as_str()), Some("tests"));
    }

    #[test]
    fn test_get_matching_workspace_task_ids() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            (
                "node:@scope/app#build".to_string(),
                "node:@scope/app#build".to_string(),
            ),
            (
                "node:@scope/app#test:unit".to_string(),
                "node:@scope/app#test:unit".to_string(),
            ),
        ]);

        assert!(
            tasks
                .get_matching("node:@scope/missing#build")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            tasks.get_matching("node:@scope/app#test:*").unwrap(),
            vec![&"node:@scope/app#test:unit".to_string()]
        );
    }

    #[test]
    fn test_get_matching_resolves_monorepo_aliases() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("//:pr:remove".to_string(), "//:pr:remove".to_string());
        tasks.insert("//:prr".to_string(), "//:pr:remove".to_string());
        tasks.insert("prr".to_string(), "//:pr:remove".to_string());

        let matches = tasks.get_matching("//:prr").unwrap();
        assert_eq!(matches, vec![&"//:pr:remove".to_string()]);

        let matches = tasks.get_matching("prr").unwrap();
        assert_eq!(matches, vec![&"//:pr:remove".to_string()]);

        let matches = tasks.get_matching("//:pr:remove").unwrap();
        assert_eq!(matches, vec![&"//:pr:remove".to_string()]);
    }
}
