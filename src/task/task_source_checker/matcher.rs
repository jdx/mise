use super::glob::{
    expand_glob_braces, expand_source_braces, keep_trailing_space, source_glob_patterns,
    split_literal_dirs,
};
use crate::task::task_source_gitignore::{GitIgnored, is_gitignore_entry};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::{Override, OverrideBuilder};
use jdx_err::Result;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The matcher for a task's `sources`, built by [`build_source_matcher`].
///
/// Entries are evaluated in order and the last one that decides a path wins.
/// A glob entry decides the paths it matches. A `!@gitignore` entry decides
/// the paths git ignores, dropping them from what earlier entries matched, so
/// the matcher keeps the globs between two such entries in their own
/// [`Gitignore`] segment.
pub(crate) struct SourceMatcher {
    inner: Segments,
    /// The same entries anchored at a directory that also holds every entry
    /// reaching outside `inner`'s root (`../shared/**`), so that `!` and
    /// `!@gitignore` entries also apply to files found outside the root.
    /// `None` when no entry reaches outside it.
    outer: Option<Segments>,
    /// Present when `sources` has a `!@gitignore` entry and the task's
    /// directory is in a git work tree.
    pub(super) gitignored: Option<Arc<GitIgnored>>,
}

/// Glob entries anchored at `root`, split at each `!@gitignore`. Every
/// segment but the first follows one.
struct Segments {
    root: PathBuf,
    segments: Vec<Gitignore>,
}

impl SourceMatcher {
    fn empty(root: &Path) -> Self {
        Self {
            inner: Segments {
                root: root.to_path_buf(),
                segments: vec![],
            },
            outer: None,
            gitignored: None,
        }
    }

    /// Makes `!@gitignore` drop nothing. For paths Git reports as changed: it lists
    /// none that it ignores, but a tracked file whose deletion is staged or committed
    /// is no longer in the index and would look ignored.
    pub(crate) fn without_gitignore(mut self) -> Self {
        self.gitignored = None;
        self
    }

    /// The directory relative patterns are anchored at.
    pub(crate) fn path(&self) -> &Path {
        &self.inner.root
    }

    /// Whether `sources` select `path`.
    pub(crate) fn matched(&self, path: &Path, is_dir: bool) -> bool {
        self.decide(&self.inner, path, is_dir).unwrap_or(false)
    }

    /// Whether a `!` entry excludes `path`, rather than no entry selecting it.
    pub(super) fn excluded(&self, path: &Path, is_dir: bool) -> bool {
        let path = lexical_normalize(path);
        let decision = if path.is_absolute() && !path.starts_with(self.path()) {
            self.matched_outside(&path)
        } else {
            self.decide(&self.inner, &path, is_dir)
        };
        decision == Some(false)
    }

    /// Whether `sources` select `path`, an absolute path outside the root.
    /// `None` when no entry decides it.
    fn matched_outside(&self, path: &Path) -> Option<bool> {
        let outer = self.outer.as_ref()?;
        if !path.starts_with(&outer.root) {
            return None;
        }
        self.decide(outer, path, false)
    }

    fn decide(&self, segments: &Segments, path: &Path, is_dir: bool) -> Option<bool> {
        for (i, segment) in segments.segments.iter().enumerate().rev() {
            // Globs are stored inverted, the way `Override` stores them: a
            // source pattern is an ignore rule and a `!` entry a whitelist.
            match segment.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return Some(true),
                ignore::Match::Whitelist(_) => return Some(false),
                ignore::Match::None => {}
            }
            if i > 0
                && self.gitignored.as_ref().is_some_and(|gitignored| {
                    gitignored.is_ignored(&segments.root.join(path), is_dir)
                })
            {
                return Some(false);
            }
        }
        None
    }
}

/// Build the matcher for a task's `sources` patterns.
///
/// `match_root` is the directory the matcher is anchored at (the workspace
/// root in workspace setups, otherwise the task CWD). `task_cwd` is the
/// directory the task actually runs from. Relative patterns are resolved
/// against `task_cwd` and absolute ones taken as-is; either way the result is
/// re-expressed relative to `match_root` so every pattern lives in the same
/// namespace as the paths the matcher is asked about.
///
/// Patterns use gitignore syntax with `!` inverted (the [`Override`] convention):
/// a non-negated entry marks a file as a *source*, `!`-prefixed excludes it,
/// `\!` escapes a literal `!`, and order matters. `!@gitignore`
/// excludes the files git ignores.
pub(crate) fn build_source_matcher(
    match_root: &Path,
    task_cwd: &Path,
    sources: &[String],
) -> SourceMatcher {
    let Some(inner) = build_segments(match_root, task_cwd, sources, false) else {
        return SourceMatcher::empty(match_root);
    };
    let outer = outer_root(match_root, task_cwd, sources)
        .and_then(|root| build_segments(&root, task_cwd, sources, true));
    // Only a `!@gitignore` entry starts another segment.
    let gitignored = (inner.segments.len() > 1)
        .then(|| GitIgnored::discover_within(task_cwd, match_root).map(Arc::new))
        .flatten();
    SourceMatcher {
        inner,
        outer,
        gitignored,
    }
}

/// Build the segments of `sources` anchored at `root`, which for the `outer`
/// ones is a directory above the matcher's. `None` if the matcher cannot be
/// built. Only the inner ones warn, as both are built from the same entries.
fn build_segments(
    root: &Path,
    task_cwd: &Path,
    sources: &[String],
    outer: bool,
) -> Option<Segments> {
    let warn = !outer;
    let segment_builder = || {
        let mut builder = GitignoreBuilder::new(root);
        builder.allow_unclosed_class(false);
        builder
    };
    let mut builders = vec![segment_builder()];
    for s in sources {
        if is_gitignore_entry(s) {
            builders.push(segment_builder());
            continue;
        }
        let builder = builders.last_mut().expect("one builder");
        // Expand braces first: each alternative can reach a different
        // directory (`{../shared,src}/**`), and normalizing resolves its `..`.
        // Only the entry's own leading `!` negates it, so split it off before
        // expanding: `{!important,other}.txt` includes a file named
        // `!important.txt`. An escaped `\!` entry stays literal as written.
        let (prefix, body) = split_negation(s);
        let expanded = match expand_source_braces(task_cwd, body) {
            Ok(expanded) => expanded,
            Err(e) => {
                // Source matcher construction is infallible to callers. An
                // invalid pattern is skipped so freshness falls back to stale
                // when no sources can be enumerated.
                if warn {
                    warn!("invalid source pattern {s:?}: {e}");
                }
                continue;
            }
        };
        for alternative in expanded {
            let normalized = match prefix {
                Some(prefix) => {
                    let normalized = normalize_parts(root, task_cwd, prefix, &alternative);
                    if outer {
                        anchor_outer(prefix, normalized)
                    } else {
                        anchor_include(prefix, &alternative, normalized)
                    }
                }
                None => alternative,
            };
            if let Err(e) = builder.add_line(None, &normalized)
                && warn
            {
                warn!("invalid source pattern {s:?}: {e}");
            }
        }
    }
    match builders
        .iter()
        .map(|b| b.build())
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(segments) => Some(Segments {
            root: root.to_path_buf(),
            segments,
        }),
        Err(e) => {
            if warn {
                warn!("failed to build source matcher: {e}");
            }
            None
        }
    }
}

/// The nearest directory that holds `match_root` and the literal part of every
/// entry reaching outside it, or `None` when no entry does.
fn outer_root(match_root: &Path, task_cwd: &Path, sources: &[String]) -> Option<PathBuf> {
    let mut root = match_root.to_path_buf();
    for s in sources {
        if is_gitignore_entry(s) || s.starts_with("\\!") {
            continue;
        }
        let body = s.strip_prefix('!').unwrap_or(s);
        // Each brace alternative can reach a different directory.
        let Ok(alternatives) = expand_source_braces(task_cwd, body) else {
            continue;
        };
        for alternative in alternatives {
            if parent_dir_pops_glob(task_cwd, &alternative) {
                continue;
            }
            let base = lexical_normalize(&task_cwd.join(alternative))
                .components()
                .take_while(|c| {
                    !c.as_os_str()
                        .to_string_lossy()
                        .contains(['*', '?', '[', '{'])
                })
                .collect::<PathBuf>();
            while !base.starts_with(&root) {
                root = root.parent()?.to_path_buf();
            }
        }
    }
    (root != match_root).then_some(root)
}

/// Resolve `.` and `..` in `path` without consulting the filesystem.
///
/// Being lexical, this disagrees with `canonicalize` whenever a symlink is
/// involved: `dir/link/..` becomes `dir`, not the parent of the link's target.
/// Source matching is lexical too — gitignore globs never resolve symlinks —
/// so both sides of a comparison must be normalized the same way to stay
/// consistent with each other.
///
/// A `..` with nothing to collapse is kept in a relative path (`../x` has no
/// representation without it) and dropped in an absolute one, where `/..` is
/// `/`.
///
/// Only for paths and patterns that are *matched*. A directory the task will
/// actually run in must keep its `..` for the OS to resolve at `chdir` time, so
/// [`normalize_task_cwd`](super::normalize_task_cwd) collapses `.` alone.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let absolute = path.is_absolute();
    let mut normalized = PathBuf::new();
    let mut depth = 0usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    normalized.pop();
                    depth -= 1;
                } else if !absolute {
                    normalized.push("..");
                }
            }
            Component::Normal(part) => {
                normalized.push(part);
                depth += 1;
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Returns true when resolving `..` in `pattern` would collapse a component
/// holding a glob metacharacter.
///
/// `**/../x` has no well-defined expansion — the `..` would have to apply to
/// whatever each match of `**` resolved to — so callers leave such a pattern
/// exactly as written rather than inventing a meaning for it. The directories
/// an absolute pattern shares with `task_cwd` are names, whatever they hold.
pub(crate) fn parent_dir_pops_glob(task_cwd: &Path, pattern: &str) -> bool {
    let (_, pattern) = split_literal_dirs(task_cwd, pattern);
    let mut stack: Vec<bool> = Vec::new();
    for component in Path::new(pattern).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if stack.pop() == Some(true) => {
                return true;
            }
            Component::Normal(part) => {
                stack.push(part.to_string_lossy().contains(['*', '?', '[', '{']));
            }
            _ => {}
        }
    }
    false
}

/// Render a relative path as a gitignore pattern body.
///
/// Gitignore patterns are always `/`-separated, but `Path` renders the platform
/// separator, so on Windows a pattern rebuilt from a `PathBuf` arrives as
/// `dist\**\*.map`. `globset` reads `\` as an escape rather than a separator,
/// which silently turns the pattern into one that matches something else
/// entirely — a negated entry then stops excluding and the matcher widens.
/// Joining the components explicitly keeps the separator independent of the
/// platform the path was built on.
pub(super) fn pattern_from_path(path: &Path) -> Option<String> {
    let mut pattern = String::new();
    for component in path.components() {
        let part = component.as_os_str().to_str()?;
        if !pattern.is_empty() {
            pattern.push('/');
        }
        pattern.push_str(part);
    }
    Some(pattern)
}

/// `path` as a pattern that matches only itself: each glob metacharacter in a class of its own.
fn escape_glob(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            escaped.extend(['[', c, ']']);
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Normalise `pattern` so it is always expressed relative to `match_root`.
///
/// A relative body is resolved against `task_cwd` and an absolute one taken as
/// written; the result is then lexically normalized and stripped back to a
/// `match_root`-relative path. Relative entries therefore stay anchored at the
/// task directory while `..` climbs out of it: `match_root=/ws`,
/// `task_cwd=/ws/lib/worker`, `src/**/*.go` → `lib/worker/src/**/*.go` and
/// `../shared/*.go` → `lib/shared/*.go`.
///
/// A pattern resolving outside `match_root` is returned unchanged, as is one
/// whose `..` would collapse a glob component. Gitignore syntax cannot express
/// a path above the matcher's root; [`is_source`] passes such absolute paths
/// through without consulting the matcher instead.
pub(super) fn normalize_pattern(match_root: &Path, task_cwd: &Path, pattern: &str) -> String {
    match split_negation(pattern) {
        (Some(prefix), body) => normalize_parts(match_root, task_cwd, prefix, body),
        (None, _) => pattern.to_string(),
    }
}

/// Splits a source entry into its negation prefix (`"!"` or `""`) and body.
/// An entry starting with an escaped `\!` has no prefix to split: it is
/// returned whole with `None`, and callers keep it as written.
pub(super) fn split_negation(pattern: &str) -> (Option<&'static str>, &str) {
    if pattern.starts_with("\\!") {
        (None, pattern)
    } else if let Some(rest) = pattern.strip_prefix('!') {
        (Some("!"), rest)
    } else {
        (Some(""), pattern)
    }
}

/// Keeps a source include that names one place pinned there once
/// [`normalize_parts`] has made it relative to the matcher's root. Gitignore
/// matches a pattern without a slash at any depth, so `../../go.mod` normalized
/// to `go.mod` needs a leading slash, while a bare `go.mod` keeps matching at
/// any depth. Exclusions are left alone: `!*.log` in an input group arrives as
/// an absolute path and has to keep excluding at any depth. Outputs do not go
/// through here: artifact caches and remote tasks rely on the files they select.
fn anchor_include(prefix: &str, body: &str, normalized: String) -> String {
    if prefix.is_empty() && names_one_place(body) && !normalized.contains('/') {
        format!("/{normalized}")
    } else {
        normalized
    }
}

/// Pins an entry of the outer matcher to the directory it names. The task runs
/// below the outer root, so an entry left without a slash was written as one
/// that climbs to that root (`!../gen.ts`), not as a name to match at any depth.
fn anchor_outer(prefix: &str, normalized: String) -> String {
    match normalized.strip_prefix(prefix) {
        Some(body) if !body.contains('/') => format!("{prefix}/{body}"),
        _ => normalized,
    }
}

/// Whether an include written as `body` names one place, not a name to match at
/// any depth: it has a directory part. The `./` that [`expand_upstream_sources`]
/// puts before a leading `!` or `#` does not count.
///
/// [`expand_upstream_sources`]: crate::task::upstream_sources
pub(crate) fn names_one_place(body: &str) -> bool {
    Path::new(body).components().nth(1).is_some()
        && !body.starts_with("./!")
        && !body.starts_with("./#")
}

/// [`normalize_pattern`] for an entry already split into its negation
/// `prefix` and `body`. A `body` starting with `!` names a file, so it is
/// escaped as `\!` wherever it ends up in the result.
pub(super) fn normalize_parts(
    match_root: &Path,
    task_cwd: &Path,
    prefix: &str,
    body: &str,
) -> String {
    let raw = || {
        if body.starts_with('!') {
            format!("{prefix}\\{body}")
        } else {
            format!("{prefix}{body}")
        }
    };
    let body_path = Path::new(body);
    // Inspect the pattern as written: `task_cwd` may legitimately contain a
    // glob metacharacter as a literal directory name, and folding it in would
    // make an ordinary `../` entry look like a `..` popping a glob.
    if parent_dir_pops_glob(task_cwd, body) {
        return raw();
    }
    let body_abs = if body_path.is_absolute() {
        body_path.to_path_buf()
    } else {
        task_cwd.join(body_path)
    };
    let body_abs = lexical_normalize(&body_abs);
    let Ok(rel) = body_abs.strip_prefix(match_root) else {
        return raw();
    };
    // The directories the entry shares with `task_cwd` are names, not patterns, as they are
    // to the walk that lists the files (`glob_walk_many`).
    let cwd = lexical_normalize(task_cwd);
    let shared = body_abs
        .components()
        .zip(cwd.components())
        .take_while(|(a, b)| a == b)
        .count()
        .saturating_sub(match_root.components().count());
    let literal: PathBuf = rel.components().take(shared).collect();
    let rest: PathBuf = rel.components().skip(shared).collect();
    let (Some(literal), Some(rest)) = (pattern_from_path(&literal), pattern_from_path(&rest))
    else {
        return raw();
    };
    let rel_str = match (literal.is_empty(), rest.is_empty()) {
        (true, _) => rest,
        (false, true) => escape_glob(&literal),
        (false, false) => format!("{}/{rest}", escape_glob(&literal)),
    };
    if rel_str.is_empty() {
        return raw();
    }
    let rel_str = if rel_str.starts_with(['!', '#']) {
        format!("\\{rel_str}")
    } else {
        rel_str
    };
    format!("{prefix}{rel_str}")
}

/// Returns true iff `path` is selected as a source by `matcher`.
///
/// `path` is lexically normalized first: `glob` builds the paths it returns
/// from the raw pattern, so an enumerated file still carries the `..` that
/// [`normalize_pattern`] has already resolved out of the matcher's copy.
///
/// Absolute paths that don't fall under the matcher's root are out of
/// gitignore's domain — no pattern matches them, so the matcher would
/// silently drop a file the glob legitimately included. Trust the glob in
/// that case, unless a `!` entry excludes the path.
pub(crate) fn is_source(matcher: &SourceMatcher, path: &Path) -> bool {
    let path = lexical_normalize(path);
    if path.is_absolute() && !path.starts_with(matcher.path()) {
        return matcher.matched_outside(&path).unwrap_or(true);
    }
    matcher.matched(&path, false)
}

/// Build an ordered matcher for task output patterns.
///
/// Output entries use the same syntax as sources: `!` excludes, `\!` escapes
/// a literal leading bang, and the last matching pattern wins. Each pattern
/// also applies to descendants because a matched output directory is handled
/// recursively by freshness checks and artifact caching.
pub(crate) fn build_output_matcher(root: &Path, outputs: &[String]) -> Result<Override> {
    let mut builder = OverrideBuilder::new(root);
    for output in outputs {
        let output = normalize_pattern(root, root, output);
        // Output callers already propagate matcher errors and conservatively
        // treat the task as stale, so keep malformed patterns visible here.
        for output in expand_glob_braces(&output)? {
            builder.add(&keep_trailing_space(&output))?;
            let descendant = if let Some(body) = output.strip_prefix('!') {
                format!("!{body}/**")
            } else if let Some(body) = output.strip_prefix("\\!") {
                format!("\\!{body}/**")
            } else {
                format!("{output}/**")
            };
            if !output.ends_with("/**") {
                builder.add(&descendant)?;
            }
        }
    }
    Ok(builder.build()?)
}

/// Return the include-side output patterns used to enumerate output roots.
pub(crate) fn output_glob_patterns(outputs: &[String]) -> Vec<String> {
    source_glob_patterns(outputs)
}

/// Returns true when an output path is selected by the ordered matcher.
///
/// `path` is lexically normalized to stay in step with [`normalize_pattern`],
/// which resolves `..` out of the matcher's patterns. Output enumeration
/// resolves candidates from the raw pattern, so `outputs = ["dist/../x"]`
/// reaches here still carrying the `..` the matcher no longer holds.
pub(crate) fn is_output(matcher: &Override, path: &Path, is_dir: bool) -> bool {
    let path = lexical_normalize(path);
    if path.is_absolute() && !path.starts_with(matcher.path()) {
        return true;
    }
    matcher.matched(&path, is_dir).is_whitelist()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(sources: &[&str], path: &str) -> bool {
        let sources: Vec<String> = sources.iter().map(|s| s.to_string()).collect();
        let root = Path::new(".");
        let matcher = build_source_matcher(root, root, &sources);
        is_source(&matcher, Path::new(path))
    }

    /// Gitignore patterns are `/`-separated on every platform, but `Path`
    /// renders `\` on Windows and `globset` reads that as an escape. A pattern
    /// rebuilt from a `PathBuf` there stops meaning what it says: a negated
    /// entry no longer excludes, so the matcher widens instead of narrowing.
    /// This only bites on Windows, so it is asserted rather than left to the
    /// platform-specific tests that happen to cover it.
    #[test]
    fn patterns_stay_slash_separated_on_every_platform() {
        let joined = Path::new("dist").join("**").join("*.map");
        assert_eq!(pattern_from_path(&joined).unwrap(), "dist/**/*.map");

        let root = Path::new("/project");
        let normalized = normalize_pattern(root, root, "!dist/**/*.map");
        assert_eq!(normalized, "!dist/**/*.map");
    }

    #[test]
    fn output_matcher_excludes_and_reincludes_descendants() {
        let root = Path::new("/project");
        let patterns = vec![
            "dist".to_string(),
            "!dist/**/*.map".to_string(),
            "dist/keep.map".to_string(),
        ];
        let matcher = build_output_matcher(root, &patterns).unwrap();

        assert!(is_output(&matcher, &root.join("dist/app.js"), false));
        assert!(!is_output(&matcher, &root.join("dist/app.map"), false));
        assert!(is_output(&matcher, &root.join("dist/nested/app.js"), false));
        assert!(is_output(&matcher, &root.join("dist/keep.map"), false));
    }

    /// The output matcher keeps a pattern's trailing spaces, as the walker that finds the
    /// outputs does, so a file it found is not then left out of the output hash and cache.
    #[test]
    fn output_matcher_keeps_trailing_spaces() {
        let root = Path::new("/project");
        let matcher = build_output_matcher(root, &["dist/*.test ".to_string()]).unwrap();

        assert!(is_output(&matcher, &root.join("dist/a.test "), false));
        assert!(!is_output(&matcher, &root.join("dist/a.test"), false));
    }

    #[test]
    fn output_matcher_normalizes_absolute_patterns_under_root() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("dist/result.txt");
        let patterns = vec![format!("{}/dist/**/*", root.path().display())];
        let matcher = build_output_matcher(root.path(), &patterns).unwrap();

        assert!(is_output(&matcher, &output, false));
    }

    /// Output enumeration resolves candidates from the raw pattern, so the
    /// `..` the matcher resolved away is still present in the path it is asked
    /// about. Both sides must normalize or the output never matches and the
    /// task stays permanently stale.
    ///
    /// The pattern has to contain a slash to pin this down: a slashless
    /// gitignore pattern matches at any depth, so an un-normalized path would
    /// match on its basename alone and hide the difference.
    #[test]
    fn output_matcher_normalizes_parent_traversal() {
        let root = tempfile::tempdir().unwrap();
        let patterns = vec!["dist/../out/result.txt".to_string()];
        let matcher = build_output_matcher(root.path(), &patterns).unwrap();

        assert!(is_output(
            &matcher,
            &root.path().join("dist/../out/result.txt"),
            false
        ));
        assert!(is_output(
            &matcher,
            &root.path().join("out/result.txt"),
            false
        ));
    }

    #[test]
    fn output_globs_ignore_excludes_and_unescape_literal_bangs() {
        assert_eq!(
            output_glob_patterns(&[
                "dist".to_string(),
                "!dist/**/*.map".to_string(),
                "\\!important".to_string(),
            ]),
            ["dist", "!important"]
        );
    }

    #[test]
    fn source_and_output_matchers_support_ordered_brace_globs() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source_matcher = build_source_matcher(
            root,
            root,
            &[
                "{Cargo.toml,README.md}".to_string(),
                "!README.md".to_string(),
                "README.md".to_string(),
            ],
        );
        let output_matcher = build_output_matcher(
            root,
            &[
                "{Cargo.toml,README.md}".to_string(),
                "!README.md".to_string(),
            ],
        )
        .unwrap();

        assert!(is_source(&source_matcher, &root.join("Cargo.toml")));
        assert!(is_source(&source_matcher, &root.join("README.md")));
        assert!(is_output(&output_matcher, &root.join("Cargo.toml"), false));
        assert!(!is_output(&output_matcher, &root.join("README.md"), false));
    }

    #[test]
    fn matcher_includes_plain_pattern() {
        assert!(matches(&["src/**/*.ts"], "src/foo.ts"));
        assert!(matches(&["src/**/*.ts"], "src/sub/foo.ts"));
        assert!(!matches(&["src/**/*.ts"], "lib/foo.ts"));
    }

    #[test]
    fn matcher_negation_excludes() {
        let pats = &["src/**/*.ts", "!src/**/*.test.ts"];
        assert!(matches(pats, "src/foo.ts"));
        assert!(!matches(pats, "src/foo.test.ts"));
    }

    #[test]
    fn matcher_reincludes_after_negation() {
        // Re-inclusion semantics: a later non-negated entry wins over an
        // earlier `!`-negation, just like a gitignore whitelist.
        let pats = &["src/**/*.ts", "!src/**/*.test.ts", "src/keep.test.ts"];
        assert!(matches(pats, "src/foo.ts"));
        assert!(!matches(pats, "src/foo.test.ts"));
        assert!(matches(pats, "src/keep.test.ts"));
    }

    #[test]
    fn matcher_escaped_literal_bang() {
        let pats = &["\\!important.txt", "!ignored.txt"];
        assert!(matches(pats, "!important.txt"));
        assert!(!matches(pats, "ignored.txt"));
    }

    #[test]
    #[cfg(unix)]
    fn matcher_absolute_literal_bang_under_root() {
        let root = Path::new("/project");
        let sources = vec!["/project/!important.txt".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(is_source(&matcher, Path::new("/project/!important.txt")));
        assert!(!is_source(&matcher, Path::new("/project/other.txt")));
    }

    #[test]
    fn matcher_braced_alternative_starting_with_bang_is_a_filename() {
        let root = Path::new("/ws");
        let task_cwd = Path::new("/ws/pkg");
        let sources = vec!["{!important,other}.txt".to_string()];
        let matcher = build_source_matcher(root, task_cwd, &sources);
        assert!(is_source(&matcher, Path::new("/ws/pkg/!important.txt")));
        assert!(is_source(&matcher, Path::new("/ws/pkg/other.txt")));
        assert!(!is_source(&matcher, Path::new("/ws/pkg/third.txt")));

        let sources = vec!["**".to_string(), "!{!important,other}.txt".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(!is_source(&matcher, Path::new("/ws/!important.txt")));
        assert!(!is_source(&matcher, Path::new("/ws/other.txt")));
        assert!(is_source(&matcher, Path::new("/ws/third.txt")));
    }

    #[test]
    #[cfg(unix)]
    fn matcher_absolute_pattern_under_root() {
        // Patterns that resolve to absolute paths under the matcher root
        // (e.g. from `{{cwd}}/input` after templating) are normalized to
        // root-relative so gitignore semantics work correctly.
        // Unix-only because Windows uses `C:\...` for absolute paths and
        // `Path::is_absolute` returns false for `/proj` there.
        let root = Path::new("/proj");
        let sources = vec!["/proj/input".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(is_source(&matcher, Path::new("/proj/input")));
        assert!(!is_source(&matcher, Path::new("/proj/other")));
    }

    #[test]
    #[cfg(unix)]
    fn matcher_absolute_negation_under_root() {
        let root = Path::new("/proj");
        let sources = vec![
            "/proj/src/**/*.ts".to_string(),
            "!/proj/src/**/*.test.ts".to_string(),
        ];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(is_source(&matcher, Path::new("/proj/src/foo.ts")));
        assert!(!is_source(&matcher, Path::new("/proj/src/foo.test.ts")));
    }

    /// Regression: an absolute path outside the matcher's root must not be
    /// silently dropped. `Override::matched` returns `Match::None` for such
    /// paths and (with positive patterns present) promotes them to
    /// `Match::Ignore`, which would silently exclude legitimate sources
    /// (e.g. a workspace-root file referenced from a sub-package task).
    #[test]
    #[cfg(unix)]
    fn matcher_absolute_path_outside_root_passes_through() {
        let root = Path::new("/proj");
        let sources = vec!["/elsewhere/Cargo.toml".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(is_source(&matcher, Path::new("/elsewhere/Cargo.toml")));
    }

    /// Workspace-rooted absolute pattern in a subproject task must match files
    /// both inside and outside the subproject CWD.
    #[test]
    #[cfg(unix)]
    fn matcher_subproject_absolute_workspace_pattern() {
        let match_root = Path::new("/workspace");
        let task_cwd = Path::new("/workspace/lib/worker");
        let sources = vec!["/workspace/lib/**/*".to_string()];
        let matcher = build_source_matcher(match_root, task_cwd, &sources);
        assert!(is_source(
            &matcher,
            Path::new("/workspace/lib/worker/worker.go")
        ));
        assert!(is_source(&matcher, Path::new("/workspace/lib/shared.go")));
        assert!(!is_source(&matcher, Path::new("/workspace/other/file.go")));
    }

    /// Relative pattern in a subproject task must be anchored at the task CWD,
    /// not the workspace root.
    #[test]
    #[cfg(unix)]
    fn matcher_subproject_relative_pattern() {
        let match_root = Path::new("/workspace");
        let task_cwd = Path::new("/workspace/lib/worker");
        let sources = vec!["src/**/*.go".to_string()];
        let matcher = build_source_matcher(match_root, task_cwd, &sources);
        assert!(is_source(
            &matcher,
            Path::new("/workspace/lib/worker/src/main.go")
        ));
        assert!(!is_source(&matcher, Path::new("/workspace/src/other.go")));
    }

    /// `..` in a relative pattern climbs out of the task CWD while the pattern
    /// stays anchored inside the workspace root.
    #[test]
    #[cfg(unix)]
    fn matcher_subproject_parent_relative_pattern() {
        let match_root = Path::new("/workspace");
        let task_cwd = Path::new("/workspace/lib/worker");
        let sources = vec!["../shared/**/*.go".to_string()];
        let matcher = build_source_matcher(match_root, task_cwd, &sources);
        assert!(is_source(
            &matcher,
            Path::new("/workspace/lib/shared/util.go")
        ));
        assert!(!is_source(&matcher, Path::new("/workspace/other.go")));
    }

    /// `glob` builds its results from the raw pattern, so a `../` source
    /// enumerates paths that still contain `..`. They must survive the matcher
    /// that no longer holds one.
    #[test]
    #[cfg(unix)]
    fn matcher_accepts_enumerated_paths_containing_parent_dirs() {
        let match_root = Path::new("/workspace");
        let task_cwd = Path::new("/workspace/lib/worker");
        let sources = vec!["../shared/**/*.go".to_string()];
        let matcher = build_source_matcher(match_root, task_cwd, &sources);
        assert!(is_source(
            &matcher,
            Path::new("/workspace/lib/worker/../shared/util.go")
        ));
    }

    #[test]
    #[cfg(unix)]
    fn matcher_root_file_named_by_a_path_does_not_match_nested_files() {
        let root = Path::new("/ws");
        let task_cwd = Path::new("/ws/b");
        for source in ["../shared.txt", "/ws/shared.txt", "{../shared.txt,src/**}"] {
            let matcher = build_source_matcher(root, task_cwd, &[source.to_string()]);
            assert!(is_source(&matcher, Path::new("/ws/shared.txt")), "{source}");
            assert!(
                !is_source(&matcher, Path::new("/ws/a/shared.txt")),
                "{source}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn matcher_rooted_bare_exclusion_still_matches_at_any_depth() {
        let root = Path::new("/ws");
        let sources = vec!["src/**".to_string(), "!/ws/*.log".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(!is_source(&matcher, Path::new("/ws/src/debug.log")));
    }

    #[test]
    #[cfg(unix)]
    fn matcher_parent_pattern_above_match_root_passes_through() {
        let match_root = Path::new("/workspace");
        let task_cwd = Path::new("/workspace/lib");
        let sources = vec!["../../outside/**".to_string()];
        let matcher = build_source_matcher(match_root, task_cwd, &sources);
        assert!(is_source(&matcher, Path::new("/outside/x")));
    }

    #[test]
    #[cfg(unix)]
    fn matcher_leaves_parent_dirs_that_would_collapse_a_glob() {
        let root = Path::new("/workspace");
        let sources = vec!["**/../x".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(!is_source(&matcher, Path::new("/workspace/x")));
    }

    /// The glob guard inspects the pattern as written. A task directory may
    /// contain a glob metacharacter as a literal name, and folding it into the
    /// inspected path would make this ordinary `../` entry look like a `..`
    /// popping a glob, silently leaving the pattern unanchored.
    #[test]
    #[cfg(unix)]
    fn matcher_parent_relative_pattern_from_a_task_dir_containing_a_glob_char() {
        let match_root = Path::new("/workspace");
        let task_cwd = Path::new("/workspace/pkg*");
        let sources = vec!["../shared/**".to_string()];
        let matcher = build_source_matcher(match_root, task_cwd, &sources);
        assert!(is_source(&matcher, Path::new("/workspace/shared/util.go")));
    }

    /// `[task_config.input_groups]` anchors a group entry by joining it onto
    /// the defining config's root without normalizing, so absolute patterns
    /// reach the matcher with `..` still in them.
    #[test]
    #[cfg(unix)]
    fn matcher_normalizes_absolute_pattern_with_parent_dirs() {
        let root = Path::new("/workspace");
        let sources = vec!["/workspace/lib/../shared/x".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        assert!(is_source(&matcher, Path::new("/workspace/shared/x")));
    }

    #[test]
    fn lexical_normalize_resolves_dot_segments() {
        assert_eq!(lexical_normalize(Path::new("../x")), PathBuf::from("../x"));
        assert_eq!(
            lexical_normalize(Path::new("a/b/../c")),
            PathBuf::from("a/c")
        );
        assert_eq!(lexical_normalize(Path::new("./a")), PathBuf::from("a"));
    }

    #[test]
    #[cfg(unix)]
    fn lexical_normalize_stops_climbing_at_the_root() {
        assert_eq!(lexical_normalize(Path::new("/a/../..")), PathBuf::from("/"));
    }
}
