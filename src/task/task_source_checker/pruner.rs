use super::glob::{
    expand_glob_braces, expand_source_braces, is_ancestor_link, keep_trailing_space,
};
use super::matcher::{
    SourceMatcher, lexical_normalize, normalize_parts, normalize_pattern, split_negation,
};
use crate::task::task_source_gitignore::{GitIgnored, is_gitignore_entry};
use ignore::overrides::{Override, OverrideBuilder};
use itertools::Itertools;
use jdx_err::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::{DirEntry, Error as WalkError, WalkDir};

/// Decides which directories a walk can skip because a `!` entry excludes
/// everything below them.
///
/// A directory is skipped only when an entry that excludes its whole subtree
/// matches it and no positive entry follows that entry, since the last
/// matching entry wins and a later one could include a path again. In
/// `sources` only an entry ending in `/**` excludes a subtree, because files
/// are matched by their own path (`!**/node_modules` excludes the directory
/// but not what is inside it). In `outputs` every entry covers its subtree,
/// as [`build_output_matcher`](super::matcher::build_output_matcher) adds a `/**` twin to each. Anything the pruner
/// cannot read with certainty is left out, so it only ever walks too much.
///
/// In `sources`, a `!@gitignore` entry that no positive entry follows also
/// skips the directories git ignores below the match root, the way `git
/// ls-files` and ripgrep do. Git ignores everything below such a directory
/// unless it tracks a file there, and then it does not ignore the directory.
#[derive(Clone, Default)]
pub(crate) struct DirPruner {
    root: PathBuf,
    excluded: Arc<Vec<Override>>,
    gitignored: Option<Arc<GitIgnored>>,
}

impl DirPruner {
    pub(crate) fn none() -> Self {
        Self::default()
    }

    /// The pruner for the `sources` that built `matcher`, which also tells it
    /// what git ignores.
    pub(crate) fn for_sources(
        matcher: &SourceMatcher,
        task_cwd: &Path,
        sources: &[String],
    ) -> Self {
        let (mut pruner, drops_gitignored) = Self::build(matcher.path(), task_cwd, sources, false);
        if drops_gitignored {
            pruner.gitignored = matcher.gitignored.clone();
        }
        pruner
    }

    pub(crate) fn for_outputs(root: &Path, outputs: &[String]) -> Self {
        Self::build(root, root, outputs, true).0
    }

    /// The pruner, and whether a `!@gitignore` entry drops git-ignored paths
    /// that no later entry can include again.
    fn build(
        match_root: &Path,
        task_cwd: &Path,
        entries: &[String],
        outputs: bool,
    ) -> (Self, bool) {
        let mut excluded: Vec<Override> = vec![];
        let mut drops_gitignored = false;
        let normalized_root = lexical_normalize(match_root);
        for entry in entries {
            // Dropping git-ignored files never includes a path again, so it
            // leaves the excluded directories excluded.
            if !outputs && is_gitignore_entry(entry) {
                drops_gitignored = true;
                continue;
            }
            // Read `!` the way the entry's matcher does. The source matcher
            // takes only the entry's own leading `!` as a negation, so
            // `{!a,!b}/*.png` names files that start with `!`; the output
            // matcher expands braces first.
            let alternatives = if outputs {
                expand_glob_braces(&normalize_pattern(match_root, task_cwd, entry))
            } else {
                let (prefix, body) = split_negation(entry);
                expand_source_braces(task_cwd, body).map(|alternatives| {
                    alternatives
                        .into_iter()
                        .map(|alternative| match prefix {
                            Some(prefix) => {
                                normalize_parts(match_root, task_cwd, prefix, &alternative)
                            }
                            None => alternative,
                        })
                        .collect_vec()
                })
            };
            let Ok(alternatives) = alternatives else {
                excluded.clear();
                drops_gitignored = false;
                continue;
            };
            for alternative in alternatives {
                let Some(body) = alternative.strip_prefix('!') else {
                    // A positive entry could include a path below any
                    // directory an earlier entry excluded.
                    excluded.clear();
                    drops_gitignored = false;
                    continue;
                };
                let subtree = match body.strip_suffix("/**") {
                    Some(subtree) => subtree,
                    None if outputs => body,
                    None => continue,
                };
                if subtree.is_empty()
                    || subtree == "**"
                    || subtree.ends_with('/')
                    || subtree.contains(['[', '\\'])
                {
                    continue;
                }
                // `subtree/**` is anchored, so the directory pattern is too.
                let anchored = if subtree.contains('/') {
                    subtree.to_string()
                } else {
                    format!("/{subtree}")
                };
                let mut builder = OverrideBuilder::new(&normalized_root);
                if builder.add(&keep_trailing_space(&anchored)).is_ok()
                    && let Ok(matcher) = builder.build()
                {
                    excluded.push(matcher);
                }
            }
        }
        let pruner = Self {
            root: normalized_root,
            excluded: Arc::new(excluded),
            gitignored: None,
        };
        (pruner, drops_gitignored)
    }

    /// Returns true when every path below the directory `dir` is excluded.
    #[cfg(test)]
    pub(crate) fn excludes(&self, dir: &Path) -> bool {
        self.excludes_from(dir, false)
    }

    /// Like `Self::excludes`, and also true when an ancestor of `dir` is
    /// excluded. A walk that starts at `dir` has not passed through its
    /// ancestors, so it must check them itself.
    fn excludes_from(&self, dir: &Path, ancestors: bool) -> bool {
        if self.excluded.is_empty() && self.gitignored.is_none() {
            return false;
        }
        let dir = lexical_normalize(dir);
        let Ok(relative) = dir.strip_prefix(&self.root) else {
            return false;
        };
        // Outside the root the source matcher may not consult git, so only
        // directories below it are skipped. Git checks the rules of every
        // ancestor itself, so a walk root needs no separate ancestor check.
        if !relative.as_os_str().is_empty()
            && self
                .gitignored
                .as_ref()
                .is_some_and(|gitignored| gitignored.can_skip_dir(&dir))
        {
            return true;
        }
        // Hand the matcher the rooted path: it strips its own root, and a
        // relative root would otherwise be stripped from the path twice.
        let excluded = |path: &Path| {
            !path.as_os_str().is_empty()
                && self
                    .excluded
                    .iter()
                    .any(|matcher| matcher.matched(self.root.join(path), true).is_whitelist())
        };
        if ancestors {
            relative.ancestors().any(excluded)
        } else {
            excluded(relative)
        }
    }

    pub(super) fn excludes_entry(&self, entry: &DirEntry) -> bool {
        self.excludes_from(entry.path(), entry.depth() == 0)
    }

    /// An iterator over `dir` that yields every directory but does not enter
    /// the excluded ones, `dir` itself included. A directory the matcher still
    /// selects (`outputs = ["dist", "!dist/cache/**"]` selects `dist/cache`)
    /// must stay in the results so deleting it is noticed.
    pub(crate) fn walk_dir(
        &self,
        dir: &Path,
        follow_links: bool,
    ) -> impl Iterator<Item = Result<DirEntry, WalkError>> {
        let pruner = self.clone();
        let mut walker = WalkDir::new(dir).follow_links(follow_links).into_iter();
        std::iter::from_fn(move || {
            let entry = loop {
                match walker.next()? {
                    Ok(entry) if is_ancestor_link(&entry) => continue,
                    entry => break entry,
                }
            };
            if let Ok(entry) = &entry
                && entry.file_type().is_dir()
                && pruner.excludes_entry(entry)
            {
                walker.skip_current_dir();
            }
            Some(entry)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::task_source_checker::hashing::get_file_metadatas;
    use crate::task::task_source_checker::{build_source_matcher, source_glob_patterns};
    use std::fs;

    fn pruned_dirs(sources: &[&str], dirs: &[&str]) -> Vec<bool> {
        let sources = sources.iter().map(|s| s.to_string()).collect_vec();
        let root = Path::new("/project");
        let matcher = build_source_matcher(root, root, &sources);
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        dirs.iter()
            .map(|dir| pruner.excludes(&root.join(dir)))
            .collect()
    }

    #[test]
    fn pruner_skips_directories_a_trailing_globstar_exclusion_covers() {
        let sources = ["**/*.ts", "!**/node_modules/**"];
        assert_eq!(
            pruned_dirs(&sources, &["node_modules", "a/b/node_modules", "a", "src"]),
            [true, true, false, false]
        );
        assert_eq!(
            pruned_dirs(&["src/**", "!src/gen/**"], &["src/gen", "src", "gen"]),
            [true, false, false]
        );
    }

    #[test]
    fn pruner_walks_directories_a_later_entry_can_include_again() {
        let sources = ["src/**/*.ts", "!src/gen/**", "src/gen/keep.ts"];
        assert_eq!(pruned_dirs(&sources, &["src/gen"]), [false]);
        // A positive entry before the exclusion does not matter.
        let sources = ["src/**/*.ts", "!src/gen/**"];
        assert_eq!(pruned_dirs(&sources, &["src/gen"]), [true]);
    }

    #[test]
    fn pruner_does_not_skip_what_an_entry_excludes_only_by_its_own_path() {
        // `!src/gen`, `!src/*` and `!**/node_modules` exclude the paths they
        // match, but files below a matching directory are still sources.
        for entry in ["!src/gen", "!src/*", "!**/node_modules"] {
            assert_eq!(
                pruned_dirs(&["**/*.ts", entry], &["src/gen", "node_modules"]),
                [false, false],
                "{entry}"
            );
        }
    }

    #[test]
    fn pruner_keeps_unreadable_patterns_and_outside_paths_walkable() {
        assert_eq!(
            pruned_dirs(&["**/*.ts", "!dist[12]/**"], &["dist1"]),
            [false]
        );
        assert_eq!(pruned_dirs(&["**/*.ts", "!**"], &["a"]), [false]);
        let root = Path::new("/project");
        let sources = ["!/other/**".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        assert!(!pruner.excludes(Path::new("/elsewhere/other")));
    }

    #[test]
    fn pruner_for_outputs_covers_the_subtree_of_every_exclusion() {
        let root = Path::new("/project");
        let outputs = ["dist".to_string(), "!dist/.vite".to_string()];
        let pruner = DirPruner::for_outputs(root, &outputs);
        assert!(pruner.excludes(&root.join("dist/.vite")));
        assert!(!pruner.excludes(&root.join("dist")));
        assert!(!pruner.excludes(&root.join("dist/assets")));

        let outputs = ["!dist/.vite".to_string(), "dist/.vite/keep".to_string()];
        assert!(!DirPruner::for_outputs(root, &outputs).excludes(&root.join("dist/.vite")));
    }

    #[test]
    fn pruner_walk_keeps_excluded_directories_without_entering_them() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("dist/cache/inner"))?;
        fs::write(root.join("dist/a.txt"), "")?;
        fs::write(root.join("dist/cache/inner/b.txt"), "")?;
        let outputs = ["dist".to_string(), "!dist/cache/**".to_string()];
        let pruner = DirPruner::for_outputs(root, &outputs);

        let walked = pruner
            .walk_dir(&root.join("dist"), true)
            .map(|entry| entry.map(|entry| entry.into_path()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .sorted()
            .collect_vec();
        assert_eq!(
            walked,
            [
                root.join("dist"),
                root.join("dist/a.txt"),
                root.join("dist/cache"),
            ]
        );

        // Starting inside an excluded directory does not descend either.
        let inside = pruner
            .walk_dir(&root.join("dist/cache"), true)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(inside.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pruner_walk_reports_symlink_loops_only_as_errors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("dist/sub"))?;
        fs::write(root.join("dist/a.txt"), "")?;
        std::os::unix::fs::symlink("..", root.join("dist/sub/up"))?;
        let pruner = DirPruner::for_outputs(root, &["dist".to_string()]);

        let entries = pruner.walk_dir(&root.join("dist"), true).collect_vec();
        let walked = entries
            .iter()
            .filter_map(|entry| entry.as_ref().ok())
            .map(|entry| entry.path().to_path_buf())
            .sorted()
            .collect_vec();
        assert_eq!(
            walked,
            [
                root.join("dist"),
                root.join("dist/a.txt"),
                root.join("dist/sub"),
            ]
        );
        let errors = entries
            .iter()
            .filter_map(|entry| entry.as_ref().err())
            .collect_vec();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].path(), Some(root.join("dist/sub/up").as_path()));
        assert!(errors[0].loop_ancestor().is_some());
        Ok(())
    }

    #[test]
    fn pruner_skips_directories_git_ignores_when_the_entry_drops_them() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "core.excludesFile="])
                .args(args)
                .current_dir(root)
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        fs::write(root.join(".gitignore"), "deps/\nforced/\n")?;
        for file in [
            "src/logo.png",
            "deps/p1/a.png",
            "forced/kept.png",
            "forced/other.png",
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), "")?;
        }
        // Git does not ignore a directory that holds a file it tracks.
        git(&["add", "-f", "forced/kept.png"]);

        let pruned = |sources: &[&str]| {
            let sources = sources.iter().map(|s| s.to_string()).collect_vec();
            let matcher = build_source_matcher(root, root, &sources);
            let pruner = DirPruner::for_sources(&matcher, root, &sources);
            ["deps", "deps/p1", "forced", "src"]
                .map(|dir| pruner.excludes_from(&root.join(dir), true))
        };
        let anywhere = ["**/*.png", "!@gitignore"];
        assert_eq!(pruned(&anywhere), [true, true, false, false]);
        // A `!` inside braces names a file, so the entry is a positive one.
        assert_eq!(
            pruned(&["**/*.png", "!@gitignore", "{!a,!b}/*.png"]),
            [false; 4]
        );
        assert_eq!(
            pruned(&["**/*.png", "!@gitignore", "!{deps,x}/nothing/**"]),
            [true, true, false, false]
        );
        // A later `!` entry leaves git-ignored paths dropped.
        assert_eq!(
            pruned(&["**/*.png", "!@gitignore", "!src/gen/**"]),
            [true, true, false, false]
        );
        // A later positive entry can include them again, and without the
        // entry nothing is dropped.
        for sources in [
            &["**/*.png", "!@gitignore", "deps/p1/a.png"][..],
            &["!@gitignore", "**/*.png"],
            &["**/*.png"],
        ] {
            assert_eq!(pruned(sources), [false; 4], "{sources:?}");
        }

        let sources = anywhere.map(String::from);
        let matcher = build_source_matcher(root, root, &sources);
        let patterns = source_glob_patterns(&sources);
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        let names = |files: Vec<(PathBuf, fs::Metadata)>| {
            files.into_iter().map(|(path, _)| path).collect_vec()
        };
        let plain = names(get_file_metadatas(
            root,
            &patterns,
            &matcher,
            &DirPruner::none(),
        )?);
        assert_eq!(
            plain,
            [root.join("forced/kept.png"), root.join("src/logo.png")]
        );
        assert_eq!(
            names(get_file_metadatas(root, &patterns, &matcher, &pruner)?),
            plain
        );
        Ok(())
    }

    #[test]
    fn pruner_excludes_a_walk_root_below_an_excluded_ancestor() {
        let root = Path::new("/project");
        let outputs = [
            "dist".to_string(),
            "dist/cache/nested".to_string(),
            "!dist/cache/**".to_string(),
        ];
        let pruner = DirPruner::for_outputs(root, &outputs);
        assert!(pruner.excludes_from(&root.join("dist/cache/nested"), true));
        assert!(!pruner.excludes_from(&root.join("dist/cache/nested"), false));
        assert!(!pruner.excludes_from(&root.join("dist/other"), true));
    }

    #[test]
    fn pruner_with_a_relative_root_matches_paths_named_like_the_root() {
        let root = Path::new("proj");
        let outputs = ["proj/cache/nested".to_string(), "!cache/**".to_string()];
        let pruner = DirPruner::for_outputs(root, &outputs);
        // `proj/proj/cache` is `cache/nested`'s sibling directory below the root,
        // not an excluded `cache`.
        assert!(!pruner.excludes_from(&root.join("proj/cache/nested"), true));
        assert!(pruner.excludes_from(&root.join("cache/nested"), true));
    }

    #[test]
    fn pruner_root_is_normalized_like_the_paths_it_compares() {
        let outputs = ["dist".to_string(), "!dist/cache".to_string()];
        let pruner = DirPruner::for_outputs(Path::new("/project/./sub/.."), &outputs);
        assert!(pruner.excludes(Path::new("/project/dist/cache")));
    }
}
