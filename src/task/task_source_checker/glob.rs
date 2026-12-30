use super::matcher::pattern_from_path;
use super::pruner::DirPruner;
use ignore::overrides::{Override, OverrideBuilder};
use itertools::Itertools;
use jdx_err::{Result, bail};
use std::fs;
use std::path::{Component, Path, PathBuf};
use walkdir::{DirEntry, Error as WalkError, WalkDir};

/// Check if a path is a glob pattern
pub(crate) fn is_glob_pattern(path: &str) -> bool {
    // This is the character set used for glob detection by glob
    let glob_chars = ['*', '{', '}'];
    path.chars().any(|c| glob_chars.contains(&c))
}

pub(super) fn has_escaped_bracket(path: &str) -> bool {
    ["[[]", "[]]", "[?]"]
        .iter()
        .any(|escaped| path.contains(escaped))
}

const MAX_BRACE_EXPANSIONS: usize = 1024;

/// Where a scan of a glob stands with respect to a `[...]` character class, read as globset
/// reads one: a `]` just after the `[`, or after a negating `!` or `^`, is a member, a POSIX
/// class such as `[:digit:]` is one member, and the next `]` closes the class. Inside a class
/// a `\` is a member, not an escape.
#[derive(Clone, Copy, PartialEq)]
enum GlobClass {
    Outside,
    /// Just after the `[`.
    Opened,
    /// Just after `[!` or `[^`.
    Negated,
    /// Past the first member.
    Body,
    /// Just after the `-` of a range, whose end the next character is.
    RangeEnd,
}

impl GlobClass {
    /// Moves past `ch`, which `after` follows. `None` when `ch` is outside a class; otherwise
    /// the number of bytes of `after` that belong to the same member, as a POSIX class's do.
    fn step(&mut self, ch: char, after: &str) -> Option<usize> {
        let (next, extra) = match (*self, ch) {
            (GlobClass::Outside, '[') => (GlobClass::Opened, 0),
            (GlobClass::Outside, _) => return None,
            (GlobClass::Opened, '!' | '^') => (GlobClass::Negated, 0),
            (GlobClass::Body | GlobClass::RangeEnd, ']') => (GlobClass::Outside, 0),
            (GlobClass::Body, '-') => (GlobClass::RangeEnd, 0),
            (GlobClass::RangeEnd, _) => (GlobClass::Body, 0),
            (_, '[') => (GlobClass::Body, posix_class_len(after)),
            _ => (GlobClass::Body, 0),
        };
        *self = next;
        Some(extra)
    }
}

/// The length of the `:name:]` that ends a POSIX class whose `[` `after` follows, as globset
/// reads one (up to eight lowercase letters), or 0 when `after` does not start with one.
fn posix_class_len(after: &str) -> usize {
    let Some(name) = after.strip_prefix(':') else {
        return 0;
    };
    let letters = name.bytes().take_while(u8::is_ascii_lowercase).count();
    if letters <= 8 && name[letters..].starts_with(":]") {
        letters + 3
    } else {
        0
    }
}

/// Each character of `pattern` with its byte offset and whether it is glob syntax: outside a
/// character class, and neither a `\` that escapes the next character nor the character it
/// escapes. A `\` escapes only when `escapes`, as it does outside Windows.
fn glob_syntax(pattern: &str, escapes: bool) -> Vec<(usize, char, bool)> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut class = GlobClass::Outside;
    let mut escaped = false;
    let mut member_end = 0;
    for (idx, ch) in pattern.char_indices() {
        let next = idx + ch.len_utf8();
        let syntax = if idx < member_end {
            false
        } else if escaped {
            escaped = false;
            false
        } else if escapes && ch == '\\' && class == GlobClass::Outside {
            escaped = true;
            false
        } else if let Some(extra) = class.step(ch, &pattern[next..]) {
            member_end = next + extra;
            false
        } else {
            true
        };
        out.push((idx, ch, syntax));
    }
    out
}

/// Expand globset-style brace alternates before passing a pattern to `glob`.
///
/// `Override`/globset understands patterns such as `{a,b}.txt`, but the `glob`
/// crate used to enumerate task sources and outputs treats braces literally.
/// Expanding only groups with comma-separated choices lets both stages share
/// the same syntax without returning to a recursive filesystem walker. Balanced
/// braces without a comma are encoded as character classes so they keep their
/// literal meaning in both `glob` and globset.
pub(crate) fn expand_glob_braces(pattern: &str) -> Result<Vec<String>> {
    struct BraceGroup {
        start: usize,
        end: usize,
        branches: Vec<(usize, usize)>,
    }

    fn find_group(pattern: &str) -> Result<Option<BraceGroup>> {
        let mut group_start = None;
        let mut group_depth = 0;
        let mut branch_start = 0;
        let mut branches = Vec::new();

        // On Windows, backslashes are path separators rather than glob escapes.
        // Literal braces can still be expressed with a character class, e.g.
        // `[{]` and `[}]`.
        for (idx, ch, syntax) in glob_syntax(pattern, !cfg!(windows)) {
            if !syntax {
                continue;
            }
            match ch {
                '{' => {
                    if group_depth == 0 {
                        group_start = Some(idx);
                        branch_start = idx + ch.len_utf8();
                    }
                    group_depth += 1;
                }
                ',' if group_depth == 1 => {
                    branches.push((branch_start, idx));
                    branch_start = idx + ch.len_utf8();
                }
                '}' => {
                    if group_depth == 0 {
                        bail!("unopened brace alternate in glob pattern {pattern:?}");
                    }
                    group_depth -= 1;
                    if group_depth == 0 {
                        let start = group_start.unwrap();
                        if !branches.is_empty() {
                            branches.push((branch_start, idx));
                            return Ok(Some(BraceGroup {
                                start,
                                end: idx,
                                branches,
                            }));
                        }

                        // A balanced group without a top-level comma is a
                        // literal brace pair. It may still contain a nested
                        // alternate, so look inside it before continuing with
                        // the remainder of the pattern.
                        if let Some(mut nested) = find_group(&pattern[start + 1..idx])? {
                            let offset = start + 1;
                            nested.start += offset;
                            nested.end += offset;
                            for (branch_start, branch_end) in &mut nested.branches {
                                *branch_start += offset;
                                *branch_end += offset;
                            }
                            return Ok(Some(nested));
                        }
                        group_start = None;
                        branches.clear();
                    }
                }
                _ => {}
            }
        }
        if group_depth != 0 {
            bail!("unclosed brace alternate in glob pattern {pattern:?}");
        }
        Ok(None)
    }

    fn expand(pattern: &str, expanded: &mut Vec<String>) -> Result<()> {
        let Some(group) = find_group(pattern)? else {
            if expanded.len() >= MAX_BRACE_EXPANSIONS {
                bail!(
                    "glob pattern expands to more than {MAX_BRACE_EXPANSIONS} alternatives: {pattern:?}"
                );
            }
            let mut literal = String::with_capacity(pattern.len());
            for (_, ch, syntax) in glob_syntax(pattern, !cfg!(windows)) {
                match ch {
                    '{' if syntax => literal.push_str("[{]"),
                    '}' if syntax => literal.push_str("[}]"),
                    _ => literal.push(ch),
                }
            }
            expanded.push(literal);
            return Ok(());
        };

        let prefix = &pattern[..group.start];
        let suffix = &pattern[group.end + 1..];
        for (branch_start, branch_end) in group.branches {
            let branch = &pattern[branch_start..branch_end];
            // Match globset's default: empty alternatives are discarded.
            if branch.is_empty() {
                continue;
            }
            expand(&format!("{prefix}{branch}{suffix}"), expanded)?;
        }
        Ok(())
    }

    let mut expanded = Vec::new();
    expand(pattern, &mut expanded)?;
    Ok(expanded)
}

/// Splits off the leading directories an absolute `pattern` shares with `task_cwd`, which are
/// names even where they hold glob syntax: `{{ config_root }}` writes them into a pattern.
/// The first part is empty for a relative pattern, and the second keeps the separator. Any
/// separator the platform has matches any other, so a Windows path may be written with `/`.
pub(super) fn split_literal_dirs<'a>(task_cwd: &Path, pattern: &'a str) -> (&'a str, &'a str) {
    task_cwd
        .ancestors()
        .filter(|dir| dir.is_absolute() && dir.file_name().is_some())
        .find_map(|dir| {
            let mut rest = pattern.chars();
            let same = |a: char, b: char| {
                a == b || (std::path::is_separator(a) && std::path::is_separator(b))
            };
            if !dir
                .to_str()?
                .chars()
                .all(|c| rest.next().is_some_and(|r| same(c, r)))
            {
                return None;
            }
            let rest = rest.as_str();
            rest.starts_with(std::path::is_separator)
                .then(|| pattern.split_at(pattern.len() - rest.len()))
        })
        .unwrap_or(("", pattern))
}

/// [`expand_glob_braces`] for an entry of a task that runs in `task_cwd`, keeping braces in
/// the names of the directories the entry shares with it.
pub(crate) fn expand_source_braces(task_cwd: &Path, pattern: &str) -> Result<Vec<String>> {
    let (dirs, rest) = split_literal_dirs(task_cwd, pattern);
    Ok(expand_glob_braces(rest)?
        .into_iter()
        .map(|alternative| format!("{dirs}{alternative}"))
        .collect())
}

/// Expands a trailing `**` to `**/*` so enumeration reaches files.
///
/// The `glob` crate matches a trailing `**` against directories only, while the
/// `ignore`/`globset` matcher built from the same entry matches the files
/// underneath it per gitignore semantics. Enumeration therefore never offers
/// the files the matcher would have accepted, and because everything it does
/// offer matches, nothing looks rejected and no diagnostic fires.
///
/// A `**` in the interior of a pattern (`src/**/foo.rs`) already spans
/// directories correctly and is left alone.
///
/// Separators are tested with [`std::path::is_separator`], matching how `glob`
/// itself decides whether a `**` forms its own path component. `\` is a
/// separator on Windows, so `src\**` carries the same defect there, while on
/// unix that string is an escape and `glob` rejects it outright.
pub(crate) fn expand_trailing_globstar(pattern: &str) -> String {
    let trailing_globstar = pattern == "**"
        || pattern.strip_suffix("**").is_some_and(|head| {
            head.chars()
                .next_back()
                .is_some_and(std::path::is_separator)
        });
    if trailing_globstar {
        format!("{pattern}/*")
    } else {
        pattern.to_string()
    }
}

/// Brace-expands `pattern` for file enumeration, expanding a trailing `**` in
/// each alternative so enumeration reaches files.
///
/// Enumeration callers use this rather than [`expand_glob_braces`] directly,
/// because the expansion has to happen per alternative: `{src/**,dist}` carries
/// its `**` inside the braces, where a check on the whole pattern cannot see
/// it. Matcher construction deliberately keeps calling [`expand_glob_braces`],
/// since `globset` already matches the files under a trailing `**` and
/// rewriting there would change what the matcher selects rather than what
/// enumeration offers.
pub(crate) fn expand_enumeration_patterns(pattern: &str) -> Result<Vec<String>> {
    Ok(expand_glob_braces(pattern)?
        .into_iter()
        .map(|alternative| expand_trailing_globstar(&alternative))
        .collect())
}

/// Returns the include-side glob patterns from `sources`, suitable for file
/// enumeration via [`expand_enumeration_patterns`]. `!`-prefixed entries are
/// dropped (they only constrain matching, not enumeration); `\!`-prefixed
/// entries have the escape removed so they can be globbed as literal
/// `!`-prefixed paths.
pub(crate) fn source_glob_patterns(sources: &[String]) -> Vec<String> {
    sources
        .iter()
        .filter_map(|s| {
            if s.starts_with('!') {
                None
            } else if let Some(rest) = s.strip_prefix("\\!") {
                Some(format!("!{rest}"))
            } else {
                Some(s.clone())
            }
        })
        .collect()
}

/// Build a glob iterator that follows valid directory symlinks but detects
/// ancestor loops instead of recursively expanding them forever.
///
/// The walk searches its base directory recursively, so non-globstar
/// patterns are capped at their component depth to preserve `glob`'s
/// component-by-component expansion semantics. Literal prefixes that do not
/// exist yet are moved into the pattern so they produce zero matches instead
/// of a traversal error.
pub(crate) fn glob_walk(pattern: &Path, case_insensitive: bool) -> Result<GlobWalker> {
    glob_walk_pruned(pattern, case_insensitive, &DirPruner::none())
}

/// Like [`glob_walk`], but never enters a directory that `pruner` says every
/// path below is excluded from.
pub(crate) fn glob_walk_pruned(
    pattern: &Path,
    case_insensitive: bool,
    pruner: &DirPruner,
) -> Result<GlobWalker> {
    let (base, glob_pattern, max_depth) = split_walk_pattern(Path::new(""), pattern)?;
    build_glob_walker(
        base,
        vec![glob_spec(glob_pattern, max_depth, case_insensitive)?],
        pruner,
    )
}

/// Like [`glob_walk_pruned`] for several patterns at once: patterns that start from the same
/// base directory share one traversal, so the cost of a walk does not grow with the number
/// of patterns. Each walker yields the entries any of its patterns selects. A relative
/// pattern starts from `root`, a directory taken as it is named, even when its name holds
/// glob metacharacters.
pub(crate) fn glob_walk_many(
    root: &Path,
    patterns: &[PathBuf],
    case_insensitive: bool,
    pruner: &DirPruner,
) -> Result<Vec<GlobWalker>> {
    let mut by_base: Vec<(PathBuf, Vec<GlobSpec>)> = vec![];
    for pattern in patterns {
        // An absolute pattern can name the same directories, as `{{ config_root }}` does in a
        // task that runs in a subdirectory. Those it shares with `root` are literal too.
        let shared = if pattern.is_absolute() {
            root.components()
                .zip(pattern.components())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a)
                .collect()
        } else {
            root.to_path_buf()
        };
        let pattern = pattern.strip_prefix(&shared).unwrap_or(pattern);
        let (base, glob_pattern, max_depth) = split_walk_pattern(&shared, pattern)?;
        let spec = glob_spec(glob_pattern, max_depth, case_insensitive)?;
        match by_base.iter_mut().find(|(b, _)| *b == base) {
            Some((_, specs)) => specs.push(spec),
            None => by_base.push((base, vec![spec])),
        }
    }
    by_base
        .into_iter()
        .map(|(base, specs)| build_glob_walker(base, specs, pruner))
        .collect()
}

/// Splits a pattern into the directory to walk, the glob relative to it, and the depth
/// limit (`None` when the pattern has a `**`). A relative pattern is taken from `root`, no
/// part of which is glob syntax.
fn split_walk_pattern(root: &Path, pattern: &Path) -> Result<(PathBuf, String, Option<usize>)> {
    fn has_metacharacters(component: &str) -> bool {
        let mut escaped = false;
        for ch in component.chars() {
            if escaped {
                escaped = false;
            } else if ch == '\\' && !cfg!(windows) {
                escaped = true;
            } else if matches!(ch, '*' | '?' | '[') {
                return true;
            }
        }
        false
    }

    // Pushing the root of an absolute pattern replaces `root`.
    let mut base = root.to_path_buf();
    let mut glob_pattern = PathBuf::new();
    let mut globbing = false;
    let mut recursive = false;
    let mut pattern_depth = 0;

    for component in pattern.components() {
        if component == Component::CurDir && !base.as_os_str().is_empty() {
            continue;
        }
        let text = component.as_os_str().to_string_lossy();
        // The `?` of a verbatim Windows prefix (`\\?\C:`) is no glob syntax.
        if !globbing && matches!(component, Component::Normal(_)) && has_metacharacters(&text) {
            globbing = true;
        }
        if globbing {
            recursive |= text == "**";
            pattern_depth += 1;
            glob_pattern.push(component);
        } else {
            base.push(component);
        }
    }

    // `task_source_files` also resolves statically named sources through this
    // helper. Walk the parent in that case because globwalk intentionally does
    // not yield its traversal root.
    if !globbing && let Some(file_name) = base.file_name().map(|name| name.to_os_string()) {
        base.pop();
        glob_pattern.push(file_name);
        pattern_depth = 1;
    }

    while !base.as_os_str().is_empty() && !base.exists() {
        let Some(file_name) = base.file_name().map(|name| name.to_os_string()) else {
            break;
        };
        base.pop();
        let mut prefixed_pattern = PathBuf::from(file_name);
        prefixed_pattern.push(glob_pattern);
        glob_pattern = prefixed_pattern;
        pattern_depth += 1;
    }

    let Some(glob_pattern) = pattern_from_path(&glob_pattern) else {
        bail!("glob pattern is not valid UTF-8: {}", pattern.display());
    };
    Ok((base, glob_pattern, (!recursive).then_some(pattern_depth)))
}

/// Walks `base` for the entries `pattern`, a glob relative to it, selects. `base` is a directory
/// taken as it is named, even when its name holds glob metacharacters, and as with
/// [`glob_walk`] a `*` stays within one directory and only `**` descends. `pattern` separates
/// components with `/`, and on Windows also with `\`.
/// A trailing separator selects directories, as it does in a shell.
pub(crate) fn glob_walk_in(base: &Path, pattern: &str) -> Result<GlobWalker> {
    let components = glob_components(pattern, cfg!(windows));
    let max_depth = (!components.contains(&"**")).then_some(components.len());
    let mut glob = components.join("/");
    if pattern.ends_with('/') || (cfg!(windows) && pattern.ends_with('\\')) {
        glob.push('/');
    }
    build_glob_walker(
        base.to_path_buf(),
        vec![glob_spec(glob, max_depth, false)?],
        &DirPruner::none(),
    )
}

/// The non-empty components of a relative glob, split at `/` and, when `windows`, at `\`,
/// where it is a separator rather than an escape. A separator inside a character class does
/// not split, since the matcher never lets a class match one: `dev[a/**/b]*.env` is one
/// component.
fn glob_components(pattern: &str, windows: bool) -> Vec<&str> {
    let mut components = vec![];
    let mut start = 0;
    let mut class = GlobClass::Outside;
    let mut escaped = false;
    let mut member_end = 0;
    for (idx, ch) in pattern.char_indices() {
        let next = idx + ch.len_utf8();
        if idx < member_end {
            continue;
        }
        if class == GlobClass::Outside && (ch == '/' || (windows && ch == '\\')) {
            // an escaped `/` still separates: the matcher reads it as one
            escaped = false;
            components.push(&pattern[start..idx]);
            start = next;
        } else if escaped {
            escaped = false;
        } else if !windows && ch == '\\' && class == GlobClass::Outside {
            escaped = true;
        } else if let Some(extra) = class.step(ch, &pattern[next..]) {
            member_end = next + extra;
        }
    }
    components.push(&pattern[start..]);
    components.retain(|c| !c.is_empty());
    components
}

/// `pattern` as a gitignore line ([`OverrideBuilder::add`]) that keeps its trailing spaces. A
/// gitignore line drops them unless the last one is escaped, so `*.test ` would select `a.test`;
/// this escapes that space, unless the pattern already does.
pub(super) fn keep_trailing_space(pattern: &str) -> std::borrow::Cow<'_, str> {
    let Some(body) = pattern.strip_suffix(' ') else {
        return pattern.into();
    };
    let backslashes = body.len() - body.trim_end_matches('\\').len();
    if backslashes % 2 == 1 {
        return pattern.into();
    }
    format!("{body}\\ ").into()
}

/// One pattern of a walk: what it matches, which directories can hold a match, and how deep
/// it reaches.
struct GlobSpec {
    glob_pattern: String,
    max_depth: Option<usize>,
    case_insensitive: bool,
    /// One matcher per leading pattern component, ending before the first
    /// `**`. `None` marks a component that failed to compile, which is never
    /// used to rule a directory out.
    prefix: Vec<Option<globset::GlobMatcher>>,
}

fn glob_spec(
    glob_pattern: String,
    max_depth: Option<usize>,
    case_insensitive: bool,
) -> Result<GlobSpec> {
    // Components before the first `**` match one directory level each, so a
    // directory at that depth whose name fails its component can hold no
    // match. A lone component is unanchored (it matches at any depth), and is
    // capped by the depth limit instead.
    let components = glob_pattern.split('/').collect_vec();
    let prefix_len = components
        .iter()
        .position(|component| *component == "**")
        .unwrap_or(components.len());
    let prefix = if components.len() > 1 && !glob_pattern.contains('[') {
        // A character class can contain `/`, which would shift the components.
        components[..prefix_len]
            .iter()
            .map(|component| {
                globset::GlobBuilder::new(component)
                    .case_insensitive(case_insensitive)
                    .literal_separator(true)
                    .build()
                    .ok()
                    .map(|glob| glob.compile_matcher())
            })
            .collect()
    } else {
        vec![]
    };
    Ok(GlobSpec {
        glob_pattern,
        max_depth,
        case_insensitive,
        prefix,
    })
}

fn build_glob_walker(
    base: PathBuf,
    specs: Vec<GlobSpec>,
    pruner: &DirPruner,
) -> Result<GlobWalker> {
    let mut patterns = Vec::with_capacity(specs.len());
    for spec in specs {
        // globwalk treats a lone `*` as a gitignore pattern that matches at any
        // depth; anchor it so it only matches directly under the base.
        let mut override_pattern = if spec.glob_pattern == "*" {
            "/*".to_string()
        } else {
            spec.glob_pattern.clone()
        };
        // In a gitignore line a leading `!` negates and a leading `#` starts a
        // comment, which adds no rule; escaped, each is a character of a name.
        if override_pattern.starts_with(['!', '#']) {
            override_pattern.insert(0, '\\');
        }
        let mut overrides = OverrideBuilder::new(&base);
        overrides.case_insensitive(spec.case_insensitive)?;
        overrides.add(&keep_trailing_space(&override_pattern))?;
        patterns.push(WalkPattern {
            overrides: overrides.build()?,
            prefix: spec.prefix,
            max_depth: spec.max_depth,
        });
    }

    let mut walker = WalkDir::new(&base)
        .follow_links(true)
        .sort_by(|a, b| a.file_name().cmp(b.file_name()));
    // One unbounded pattern lifts the cap for the whole walk.
    if let Some(max_depth) = patterns
        .iter()
        .map(|pattern| pattern.max_depth)
        .collect::<Option<Vec<_>>>()
        .and_then(|depths| depths.into_iter().max())
    {
        walker = walker.max_depth(max_depth);
    }
    Ok(GlobWalker {
        base,
        patterns,
        walker: walker.into_iter(),
        pruner: pruner.clone(),
        pruned: false,
    })
}

struct WalkPattern {
    overrides: Override,
    max_depth: Option<usize>,
    prefix: Vec<Option<globset::GlobMatcher>>,
}

/// Walks a directory tree and yields the entries a glob selects, without
/// entering directories that the pattern's leading components rule out.
///
/// `globwalk` enters every directory below its base unless the pattern ignores
/// it, which a positive pattern never does. For `packages/*/src/**/*` that
/// meant reading every `packages/*/node_modules` although only `src` can match.
pub(crate) struct GlobWalker {
    base: PathBuf,
    patterns: Vec<WalkPattern>,
    walker: walkdir::IntoIter,
    pruner: DirPruner,
    pruned: bool,
}

impl GlobWalker {
    /// Whether the walk skipped a directory because of its pruner.
    pub(crate) fn pruned(&self) -> bool {
        self.pruned
    }

    /// Whether some pattern can still match below this directory: it reaches deeper than the
    /// directory, and every leading component of the directory's path, not just the last,
    /// passes that pattern's own prefix.
    fn directory_may_match(&self, entry: &DirEntry) -> bool {
        let depth = entry.depth();
        let relative = entry.path().strip_prefix(&self.base).ok();
        self.patterns.iter().any(|pattern| {
            if pattern.max_depth.is_some_and(|max| depth >= max) {
                return false;
            }
            let Some(relative) = relative else {
                return true;
            };
            relative
                .components()
                .zip(&pattern.prefix)
                .all(|(component, matcher)| {
                    matcher
                        .as_ref()
                        .is_none_or(|matcher| matcher.is_match(component.as_os_str()))
                })
        })
    }
}

impl Iterator for GlobWalker {
    type Item = std::result::Result<DirEntry, WalkError>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(entry) = self.walker.next() {
            let entry = match entry {
                Ok(entry) if is_ancestor_link(&entry) => continue,
                Ok(entry) => entry,
                Err(err) => return Some(Err(err)),
            };
            let is_dir = entry.file_type().is_dir();
            // Whether to read a directory is separate from whether it is selected: a pattern
            // at its depth limit can select the directory without anything below it.
            // Skip at most once: a second `skip_current_dir` would leave the parent directory too.
            let mut skip = is_dir && !self.directory_may_match(&entry);
            if is_dir && self.pruner.excludes_entry(&entry) {
                skip = true;
                self.pruned = true;
            }
            if skip {
                self.walker.skip_current_dir();
            }
            let Ok(relative) = entry.path().strip_prefix(&self.base) else {
                continue;
            };
            if relative.as_os_str().is_empty() {
                continue;
            }
            // `Override` strips its own root, so give it the unstripped path;
            // stripping first would strip a relative root twice.
            let selected = self.patterns.iter().any(|pattern| {
                pattern.max_depth.is_none_or(|max| entry.depth() <= max)
                    && pattern
                        .overrides
                        .matched(entry.path(), is_dir)
                        .is_whitelist()
            });
            if selected {
                return Some(Ok(entry));
            }
        }
        None
    }
}

/// Whether `entry` is a followed symlink to a directory the walk is already inside.
///
/// walkdir 3 yields such a link as a directory entry and then reports the loop as
/// an error; walkdir 2 reported only the error. These walks list directories as
/// matches, so the entry is dropped and the loop error that follows it stands
/// alone, as before. The test is walkdir's own: the link resolves to the same
/// directory as one of its path's ancestors.
pub(super) fn is_ancestor_link(entry: &DirEntry) -> bool {
    if entry.depth() == 0 || !entry.path_is_symlink() || !entry.file_type().is_dir() {
        return false;
    }
    let Ok(target) = fs::canonicalize(entry.path()) else {
        return false;
    };
    entry
        .path()
        .ancestors()
        .skip(1)
        .any(|ancestor| fs::canonicalize(ancestor).is_ok_and(|ancestor| ancestor == target))
}

/// Return a successful walk entry, pruning expected errors from following
/// symlinks that loop or point to a missing target.
pub(crate) fn prune_symlink_walk_error(
    entry: std::result::Result<DirEntry, WalkError>,
) -> Result<Option<DirEntry>> {
    match entry {
        Ok(entry) => Ok(Some(entry)),
        Err(err) if symlink_walk_error_path(&err).is_some() => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Return the symlink path attached to an expected loop or missing-target
/// traversal error. Callers that only enumerate reachable files prune it;
/// artifact caching retains the symlink itself as an output root.
pub(crate) fn symlink_walk_error_path(err: &WalkError) -> Option<&Path> {
    let path = err.path()?;
    let is_symlink =
        || fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink());
    if err.loop_ancestor().is_some() && is_symlink() {
        return Some(path);
    }
    err.io_error()
        .is_some_and(|error| {
            error.kind() == std::io::ErrorKind::NotFound || is_filesystem_loop_error(error)
        })
        .then_some(path)
        .filter(|_| is_symlink())
}

#[cfg(unix)]
pub(super) fn is_filesystem_loop_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32)
}

#[cfg(windows)]
pub(super) fn is_filesystem_loop_error(error: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_CANT_RESOLVE_FILENAME, ERROR_CIRCULAR_DEPENDENCY};

    error.raw_os_error().is_some_and(|code| {
        code == ERROR_CANT_RESOLVE_FILENAME as i32 || code == ERROR_CIRCULAR_DEPENDENCY as i32
    })
}

/// Whether `pattern` selects anything when walked without pruning. Callers use
/// it to tell "everything it matched was pruned" from "it matched nothing". A
/// walk error is not a match. A symlink the walk could not follow counts only when
/// `count_broken_symlinks` is set, mirroring the unpruned walk of the caller:
/// the artifact cache counts such links, the freshness checks skip them.
pub(crate) fn glob_has_entries(pattern: &Path, count_broken_symlinks: bool) -> bool {
    glob_walk(pattern, false).is_ok_and(|mut walker| {
        walker.any(|entry| match entry {
            Ok(_) => true,
            Err(err) => count_broken_symlinks && symlink_walk_error_path(&err).is_some(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `\` separates components only on Windows; elsewhere it stays in the component.
    #[test]
    fn glob_components_split_at_the_platform_separators() {
        assert_eq!(
            glob_components(r"env.d\*\local.env", true),
            ["env.d", "*", "local.env"]
        );
        assert_eq!(
            glob_components(r"env.d/*\local.env", true),
            ["env.d", "*", "local.env"]
        );
        assert_eq!(
            glob_components(r"env.d/\*.env", false),
            ["env.d", r"\*.env"]
        );
        assert_eq!(glob_components("a//**/", false), ["a", "**"]);
    }

    /// Patterns from one base share a walk, and each keeps its own depth and prefix rules.
    /// A task's `dir` can be a verbatim path, which its sources and outputs are joined to.
    #[test]
    #[cfg(windows)]
    fn glob_walk_starts_below_a_verbatim_prefix() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        assert!(root.to_string_lossy().starts_with(r"\\?\"), "{root:?}");
        fs::create_dir_all(root.join("dist"))?;
        let file = root.join("dist").join("a.js");
        fs::write(&file, "")?;
        fs::write(root.join("dist").join("a.txt"), "")?;
        for pattern in ["dist/*.js", "**/*.js", "dist/a.js"] {
            let pattern = root.join(pattern);
            let mut walkers = glob_walk_many(
                Path::new("elsewhere"),
                std::slice::from_ref(&pattern),
                false,
                &DirPruner::none(),
            )?;
            walkers.push(glob_walk(&pattern, false)?);
            for walker in walkers {
                let found: Vec<PathBuf> = walker
                    .map(|entry| entry.map(|entry| entry.into_path()))
                    .collect::<std::result::Result<_, _>>()?;
                assert_eq!(found, std::slice::from_ref(&file), "{pattern:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn glob_walk_many_shares_one_walk_per_base() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for file in [
            "a.png",
            "x/b.svg",
            "x/y/c.png",
            "x/y/d.txt",
            "p/src/e.rs",
            "p/skip/f.rs",
            "top.rs",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, "")?;
        }
        let patterns = ["**/*.png", "**/*.svg", "p/*/e.rs", "*.rs"].map(|p| root.join(p));
        let walkers = glob_walk_many(Path::new(""), &patterns, false, &DirPruner::none())?;
        // `p/*/e.rs` starts from `p`; the other three share the root walk.
        assert_eq!(walkers.len(), 2);
        let mut found = vec![];
        for walker in walkers {
            for entry in walker {
                let entry = entry?;
                if entry.file_type().is_file() {
                    found.push(
                        entry
                            .path()
                            .strip_prefix(root)?
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
        found.sort();
        assert_eq!(
            found,
            ["a.png", "p/src/e.rs", "top.rs", "x/b.svg", "x/y/c.png"]
        );
        Ok(())
    }

    /// A directory one pattern's prefix rejects stays closed even when another pattern's
    /// prefix would admit its name one level further down.
    #[test]
    fn glob_walk_many_checks_each_patterns_whole_prefix() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for file in [
            "apple/src/x/a.rs",
            "apple/tests/y/no.ts",
            "bob/tests/y/b.ts",
            "bob/src/z/no.rs",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, "")?;
        }
        // Entering either of these would fail the walk, so it shows they are skipped.
        #[cfg(unix)]
        for dir in ["apple/tests", "bob/src"] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o000))?;
        }
        fs::create_dir_all(root.join("locked"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000))?;
        }
        // `*.rs` stops at depth 1, so `locked` is never read for it either.
        let patterns = ["a*/src/**/*.rs", "b*/tests/**/*.ts", "*.rs"].map(|p| root.join(p));
        let mut seen = vec![];
        for walker in glob_walk_many(Path::new(""), &patterns, false, &DirPruner::none())? {
            for entry in walker {
                let entry = entry?;
                seen.push(
                    entry
                        .path()
                        .strip_prefix(root)?
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
        seen.sort();
        assert_eq!(seen, ["apple/src/x/a.rs", "bob/tests/y/b.ts"]);
        #[cfg(unix)]
        for dir in ["apple/tests", "bob/src", "locked"] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn glob_walk_skips_symlink_loops() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir(&tree)?;
        fs::write(tree.join("input.txt"), "input")?;
        symlink(".", tree.join("a"))?;
        symlink(".", tree.join("b"))?;

        let pattern = tree.join("**/*");
        let entries = glob_walk(&pattern, false)?.collect_vec();
        let paths = entries
            .iter()
            .filter_map(|entry| entry.as_ref().ok())
            .map(|entry| entry.path())
            .collect_vec();

        assert!(paths.contains(&tree.join("input.txt").as_path()));
        // the looping links are reported only as errors, not also as directories
        assert!(!paths.contains(&tree.join("a").as_path()), "{paths:?}");
        assert!(!paths.contains(&tree.join("b").as_path()), "{paths:?}");
        assert_eq!(entries.iter().filter(|entry| entry.is_err()).count(), 2);
        assert!(
            entries.len() < 10,
            "loop expansion was not bounded: {entries:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn glob_walk_skips_broken_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir(&tree)?;
        fs::write(tree.join("input.txt"), "input")?;
        symlink("missing", tree.join("dangling"))?;
        symlink("self", tree.join("self"))?;

        let paths = glob_walk(&tree.join("**/*"), false)?
            .filter_map(|entry| prune_symlink_walk_error(entry).transpose())
            .map(|entry| entry.map(|entry| entry.into_path()))
            .collect::<Result<Vec<_>>>()?;

        assert_eq!(paths, [tree.join("input.txt")]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn glob_walk_follows_non_looping_directory_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        let actual = temp.path().join("actual");
        fs::create_dir(&tree)?;
        fs::create_dir(&actual)?;
        fs::write(actual.join("input.txt"), "input")?;
        symlink("../actual", tree.join("linked"))?;

        let paths = glob_walk(&tree.join("**/*"), false)?
            .map(|entry| entry.map(|entry| entry.into_path()))
            .collect::<Result<Vec<_>, _>>()?;

        assert!(paths.contains(&tree.join("linked/input.txt")));
        Ok(())
    }

    #[test]
    fn glob_walk_preserves_non_recursive_depth_and_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("nested"))?;
        fs::write(tree.join("b.txt"), "b")?;
        fs::write(tree.join("a.txt"), "a")?;
        fs::write(tree.join("nested/deep.txt"), "deep")?;

        let paths = glob_walk(&tree.join("*.txt"), false)?
            .map(|entry| entry.map(|entry| entry.into_path()))
            .collect::<Result<Vec<_>, _>>()?;

        assert_eq!(paths, [tree.join("a.txt"), tree.join("b.txt")]);
        Ok(())
    }

    /// A gitignore line drops trailing spaces, so without care `*.test ` would select
    /// `a.test` rather than `a.test `.
    #[cfg(unix)]
    #[test]
    fn test_glob_walk_in_keeps_trailing_spaces() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        fs::write(dir.join("a.test"), "")?;
        fs::write(dir.join("b.test "), "")?;
        fs::write(dir.join("c.test  "), "")?;
        let walked = |pattern: &str| -> Result<Vec<PathBuf>> {
            glob_walk_in(dir, pattern)?
                .map(|entry| Ok(entry?.into_path()))
                .collect()
        };
        assert_eq!(walked("*.test ")?, [dir.join("b.test ")]);
        assert_eq!(walked("*.test  ")?, [dir.join("c.test  ")]);
        // a space the pattern already escapes is left as it is
        assert_eq!(walked("*.test\\ ")?, [dir.join("b.test ")]);
        Ok(())
    }

    fn walked(pattern: &Path) -> Result<Vec<PathBuf>> {
        glob_walk(pattern, false)?
            .map(|entry| Ok(entry?.into_path()))
            .collect()
    }

    #[test]
    fn glob_walk_does_not_enter_directories_the_prefix_rules_out() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("packages/p1/src/nested"))?;
        fs::create_dir_all(tree.join("packages/p1/node_modules/dep"))?;
        fs::create_dir_all(tree.join("packages/p2/src"))?;
        fs::write(tree.join("packages/p1/src/a.ts"), "")?;
        fs::write(tree.join("packages/p1/src/nested/b.ts"), "")?;
        fs::write(tree.join("packages/p1/node_modules/dep/c.ts"), "")?;
        fs::write(tree.join("packages/p2/src/d.ts"), "")?;

        let paths = walked(&tree.join("packages/*/src/**/*"))?;
        let files = paths.iter().filter(|p| p.is_file()).collect_vec();
        assert_eq!(
            files,
            [
                &tree.join("packages/p1/src/a.ts"),
                &tree.join("packages/p1/src/nested/b.ts"),
                &tree.join("packages/p2/src/d.ts"),
            ]
        );

        // Unreadable directories outside `src` would error if they were entered.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = tree.join("packages/p1/node_modules/dep");
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
            let result =
                glob_walk(&tree.join("packages/*/src/**/*"), false)?.collect::<Result<Vec<_>, _>>();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
            if !nix::unistd::Uid::effective().is_root() {
                assert!(result.is_ok(), "walked into node_modules: {result:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn glob_walk_still_enters_directories_after_a_globstar() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("src/deep/src"))?;
        fs::create_dir_all(tree.join("other"))?;
        fs::write(tree.join("src/deep/src/a.ts"), "")?;
        fs::write(tree.join("other/b.ts"), "")?;

        let paths = walked(&tree.join("**/src/**/*.ts"))?;
        assert_eq!(paths, [tree.join("src/deep/src/a.ts")]);
        Ok(())
    }

    #[test]
    fn glob_walk_prefix_respects_case_insensitivity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("pkg/SRC"))?;
        fs::write(tree.join("pkg/SRC/a.ts"), "")?;

        let pattern = tree.join("*/src/**/*.ts");
        assert!(glob_walk(&pattern, false)?.next().is_none());
        let paths = glob_walk(&pattern, true)?
            .map(|entry| entry.map(|entry| entry.into_path()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(paths, [tree.join("pkg/SRC/a.ts")]);
        Ok(())
    }

    #[test]
    fn glob_walk_does_not_prune_prefixes_around_character_classes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("a/src"))?;
        fs::write(tree.join("a/src/input.ts"), "")?;

        // `[ab/]` is one component for the matcher, which the prefix filter
        // must not split in two and rule `a/src` out.
        let paths = walked(&tree.join("[ab/]/src/**/*.ts"))?;
        assert!(paths.contains(&tree.join("a/src/input.ts")), "{paths:?}");
        Ok(())
    }

    #[test]
    fn glob_walk_matches_below_a_relative_base_named_like_a_match() -> Result<()> {
        let temp = tempfile::tempdir_in(".")?;
        let name = temp.path().file_name().unwrap().to_owned();
        fs::create_dir_all(temp.path().join(&name))?;
        fs::write(temp.path().join(&name).join("input.txt"), "")?;

        // The base is `<name>`, so the match sits at `<name>/<name>/input.txt`.
        let pattern = Path::new(&name).join("*/*.txt");
        let paths = walked(&pattern)?;
        assert_eq!(paths, [Path::new(&name).join(&name).join("input.txt")]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn glob_has_entries_counts_dangling_symlinks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::os::unix::fs::symlink("missing", temp.path().join("dangling.js"))?;
        assert!(glob_has_entries(&temp.path().join("*.js"), true));
        assert!(!glob_has_entries(&temp.path().join("*.js"), false));
        Ok(())
    }

    #[test]
    fn glob_has_entries_sees_matches_inside_skipped_directories() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("vendor/x"))?;
        fs::write(root.join("vendor/x/a.js"), "")?;
        assert!(glob_has_entries(&root.join("vendor/**/*.js"), false));
        assert!(!glob_has_entries(&root.join("vendor/**/*.rs"), false));
        Ok(())
    }

    #[test]
    fn glob_walk_treats_missing_literal_prefix_as_no_matches() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let entries = glob_walk(&temp.path().join("missing/**/*.txt"), false)?.collect_vec();

        assert!(entries.is_empty());
        Ok(())
    }

    /// A trailing `**` must enumerate files. The `glob` crate matches it against
    /// directories only, so without the expansion `src/**` yields subdirectories
    /// and no files at all — a `sources` entry that contributes nothing to
    /// freshness and an `outputs` entry that archives nothing.
    #[test]
    fn trailing_globstar_expands_to_reach_files() {
        assert_eq!(expand_trailing_globstar("src/**"), "src/**/*");
        assert_eq!(expand_trailing_globstar("**"), "**/*");
        assert_eq!(expand_enumeration_patterns("src/**").unwrap(), ["src/**/*"]);
    }

    /// The expansion runs on each brace alternative. `{src/**,dist/**}` ends in
    /// `}`, so a check against the whole pattern never sees the `**` and every
    /// alternative would go on enumerating directories only.
    #[test]
    fn trailing_globstar_expands_inside_brace_alternatives() {
        assert_eq!(
            expand_enumeration_patterns("{src,dist}/**").unwrap(),
            ["src/**/*", "dist/**/*"]
        );
        assert_eq!(
            expand_enumeration_patterns("{src/**,dist/**,docs/*.md}").unwrap(),
            ["src/**/*", "dist/**/*", "docs/*.md"]
        );
    }

    /// `\` is a path separator on Windows, so `src\**` is a trailing globstar
    /// there and carries the same defect. On unix the same string is an escape
    /// that `glob` rejects outright, so it must be left alone.
    #[test]
    fn trailing_globstar_follows_platform_separators() {
        if cfg!(windows) {
            assert_eq!(expand_trailing_globstar(r"src\**"), r"src\**/*");
        } else {
            assert_eq!(expand_trailing_globstar(r"src\**"), r"src\**");
        }
    }

    /// Only a *trailing* `**` is wrong. In the interior it already spans
    /// directories correctly, and rewriting it would change what the pattern
    /// selects rather than fixing what it enumerates.
    #[test]
    fn interior_globstar_and_other_patterns_are_untouched() {
        for pattern in [
            "src/**/foo.rs",
            "src/**/*.ts",
            "src/*",
            "dist",
            "src/**/*",
            "**/*",
            "a**",
        ] {
            assert_eq!(expand_trailing_globstar(pattern), pattern);
        }
    }

    #[test]
    fn glob_braces_expand_nested_and_multiple_alternates() {
        assert_eq!(
            expand_glob_braces("src/{a,{b,c}}/{one,two}.txt").unwrap(),
            [
                "src/a/one.txt",
                "src/a/two.txt",
                "src/b/one.txt",
                "src/b/two.txt",
                "src/c/one.txt",
                "src/c/two.txt",
            ]
        );
        assert_eq!(expand_glob_braces("{,a}.txt").unwrap(), ["a.txt"]);
        assert!(expand_glob_braces("src/{a,b.txt").is_err());
        assert!(expand_glob_braces(&"{a,b}".repeat(11)).is_err());
    }

    #[test]
    fn glob_braces_preserve_literal_singleton_groups() {
        assert_eq!(
            expand_glob_braces("{generated}.txt").unwrap(),
            ["[{]generated[}].txt"]
        );
        assert_eq!(
            expand_glob_braces("{generated}/{a,b}.txt").unwrap(),
            ["[{]generated[}]/a.txt", "[{]generated[}]/b.txt"]
        );
        assert_eq!(
            expand_glob_braces("{generated}.{txt,out}").unwrap(),
            ["[{]generated[}].txt", "[{]generated[}].out"]
        );
        assert_eq!(
            expand_glob_braces("{prefix-{a,b}}.txt").unwrap(),
            ["[{]prefix-a[}].txt", "[{]prefix-b[}].txt"]
        );
    }

    /// A `]` just after a class opens, or after its negation, is a member, so braces after it
    /// are still inside the class.
    #[test]
    fn glob_braces_stay_literal_in_a_class_that_starts_with_a_bracket() {
        for pattern in [
            "env/[]{a,b}]*.env",
            "env/[!]{a,b}]*.env",
            "env/[^]{a,b}]*.env",
        ] {
            assert_eq!(expand_glob_braces(pattern).unwrap(), [pattern]);
        }
        assert_eq!(
            expand_glob_braces("env/[]a]{x,y}.env").unwrap(),
            ["env/[]a]x.env", "env/[]a]y.env"]
        );
        assert_eq!(expand_glob_braces("[ab]{x,y}").unwrap(), ["[ab]x", "[ab]y"]);
    }

    /// Inside a class a `\` is a member, as globset reads it, so `[\]` is a whole class.
    #[cfg(not(windows))]
    #[test]
    fn glob_braces_take_a_backslash_in_a_class_as_a_member() {
        assert_eq!(
            expand_glob_braces(r"[\]{x,y}]").unwrap(),
            [r"[\]x]", r"[\]y]"]
        );
        let glob = globset::Glob::new(r"[\]x]").unwrap().compile_matcher();
        assert!(glob.is_match(r"\x]"));
    }

    /// A POSIX class such as `[:digit:]` is one member, so its `]` does not close the class.
    #[test]
    fn glob_braces_stay_literal_after_a_posix_class() {
        for pattern in [
            "env/[[:digit:]{a,b}]*.env",
            "env/[a[:alpha:]{a,b}]*.env",
            "env/[![:digit:]{a,b}]*.env",
        ] {
            assert_eq!(expand_glob_braces(pattern).unwrap(), [pattern], "{pattern}");
        }
        // a `[:` that is no POSIX class, and a `[` that ends a range, are single members
        assert_eq!(
            expand_glob_braces("[[:Digit]{x,y}").unwrap(),
            ["[[:Digit]x", "[[:Digit]y"]
        );
        assert_eq!(
            expand_glob_braces("[*-[:digit:]{x,y}]").unwrap(),
            ["[*-[:digit:]x]", "[*-[:digit:]y]"]
        );
        let glob = globset::Glob::new("[[:digit:]{a,b}]")
            .unwrap()
            .compile_matcher();
        assert!(glob.is_match("{"));
        assert!(glob.is_match("5"));
        assert!(!glob.is_match("x"));
    }

    /// A separator inside a class does not end a component, so a `**` in it is no globstar.
    #[test]
    fn glob_components_keep_a_class_whole() {
        assert_eq!(
            glob_components("env/dev[a/**/b]*.env", false),
            ["env", "dev[a/**/b]*.env"]
        );
        assert_eq!(
            glob_components("env/[]/]/**/x", false),
            ["env", "[]/]", "**", "x"]
        );
        assert_eq!(
            glob_components("env/[[:alpha:]/]x/y", false),
            ["env", "[[:alpha:]/]x", "y"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn glob_braces_preserve_escaped_unix_braces() {
        assert_eq!(
            expand_glob_braces(r"src/\{literal\}/[{}].txt").unwrap(),
            [r"src/\{literal\}/[{}].txt"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn glob_braces_treat_windows_backslashes_as_separators() {
        assert_eq!(
            expand_glob_braces(r"C:\build\{debug,release}\*.exe").unwrap(),
            [r"C:\build\debug\*.exe", r"C:\build\release\*.exe"]
        );
    }

    #[test]
    fn glob_patterns_drops_excludes_and_unescapes() {
        let inputs = vec![
            "src/**/*.ts".to_string(),
            "!src/**/*.test.ts".to_string(),
            "\\!literal.txt".to_string(),
            "tsconfig.json".to_string(),
        ];
        assert_eq!(
            source_glob_patterns(&inputs),
            vec!["src/**/*.ts", "!literal.txt", "tsconfig.json"],
        );
    }
}
