//! `mise run --shard K/N`: one of N slices of the files a task lists in `shard`.
//!
//! Every shard of a CI matrix computes its slice on its own machine, so the split may depend
//! on nothing but the files: no timings, no history, no order the filesystem returned them
//! in. The files are sorted by path, with `/` separators on every platform, and dealt out in
//! turn, so the shards get counts that differ by at most one and together list every file
//! exactly once.
//!
//! mise does not know how long each file takes: that would mean reading a test framework's
//! output. Recorded task durations are per task, not per file, and they live on the machine
//! that ran the task, where the other shards cannot see them.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use jdx_err::{Result, bail};

use crate::config::Config;
use crate::task::Task;

/// The env var that names the shard a task runs, as `K/N`.
pub const SHARD_ENV: &str = "MISE_SHARD";
/// The env var that lists the task's files in this shard, one per line.
pub const SHARD_FILES_ENV: &str = "MISE_SHARD_FILES";

/// Which slice of each sharded task a run executes: shard `index` of `total`, from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shard {
    pub index: usize,
    pub total: usize,
}

impl FromStr for Shard {
    type Err = jdx_err::Report;

    fn from_str(s: &str) -> Result<Self> {
        let parsed = s
            .split_once('/')
            .and_then(|(k, n)| Some((k.trim().parse().ok()?, n.trim().parse().ok()?)));
        match parsed {
            Some((index, total)) if index >= 1 && index <= total => Ok(Shard { index, total }),
            _ => bail!(
                "invalid --shard {s:?}: expected K/N with 1 <= K <= N, such as 1/4 for the first of 4 shards"
            ),
        }
    }
}

impl fmt::Display for Shard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.index, self.total)
    }
}

impl Shard {
    /// This shard's part of `files`: sorted by path and dealt out in turn, so the slices are
    /// the same on every machine and every file lands in exactly one of them.
    pub fn slice(&self, files: Vec<String>) -> Vec<String> {
        let mut files: Vec<(String, String)> = files
            .into_iter()
            .map(|file| (file.replace('\\', "/"), file))
            .collect();
        files.sort();
        // On the original path: on Unix `a\b` and `a/b` are two files.
        files.dedup_by(|a, b| a.1 == b.1);
        files
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % self.total == self.index - 1)
            .map(|(_, (_, file))| file)
            .collect()
    }
}

/// The files a task's `shard` patterns select, relative to the task's directory where they
/// are inside it. They are matched as `sources` are, so `!` excludes.
pub async fn shard_files(task: &Task, config: &Arc<Config>) -> Result<Vec<String>> {
    let mut patterns = task.clone();
    patterns.sources = task.shard.clone();
    let files: Vec<String> =
        crate::task::task_source_checker::task_declared_source_paths_complete(&patterns, config)
            .await?
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    // MISE_SHARD_FILES holds one file per line, so a name with a newline would reach the task
    // as two wrong ones.
    if let Some(file) = files.iter().find(|file| file.contains('\n')) {
        jdx_err::bail!(
            "task {}: the `shard` file {file:?} has a newline in its name, which MISE_SHARD_FILES cannot hold",
            task.name
        );
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("tests/t{i:02}.rs")).collect()
    }

    #[test]
    fn parses_k_of_n() {
        assert_eq!(
            "3/8".parse::<Shard>().unwrap(),
            Shard { index: 3, total: 8 }
        );
        assert_eq!(
            "1/1".parse::<Shard>().unwrap(),
            Shard { index: 1, total: 1 }
        );
        for bad in ["0/3", "4/3", "3", "a/b", "1/0", "-1/3", ""] {
            assert!(bad.parse::<Shard>().is_err(), "{bad} should not parse");
        }
    }

    #[test]
    fn shards_cover_every_file_exactly_once() {
        for total in 1..=7 {
            for count in [0, 1, 5, 13, 30] {
                let mut seen: Vec<String> = (1..=total)
                    .flat_map(|index| Shard { index, total }.slice(files(count)))
                    .collect();
                seen.sort();
                assert_eq!(seen, files(count), "{count} files in {total} shards");
                let sizes: Vec<usize> = (1..=total)
                    .map(|index| Shard { index, total }.slice(files(count)).len())
                    .collect();
                let (min, max) = (sizes.iter().min(), sizes.iter().max());
                assert!(max.unwrap() - min.unwrap() <= 1, "{sizes:?}");
            }
        }
    }

    #[test]
    fn the_split_does_not_depend_on_the_order_files_were_found_in() {
        let shard = Shard { index: 2, total: 3 };
        let mut reversed = files(10);
        reversed.reverse();
        assert_eq!(shard.slice(files(10)), shard.slice(reversed));
        assert_eq!(
            shard.slice(files(10)),
            ["tests/t01.rs", "tests/t04.rs", "tests/t07.rs"]
        );
    }

    #[test]
    fn windows_separators_sort_like_unix_ones() {
        let shard = Shard { index: 1, total: 2 };
        let unix = vec!["a/b.rs".to_string(), "a-b.rs".to_string()];
        let windows = vec![r"a\b.rs".to_string(), "a-b.rs".to_string()];
        assert_eq!(shard.slice(unix), ["a-b.rs"]);
        assert_eq!(shard.slice(windows), ["a-b.rs"]);
    }

    #[test]
    fn a_backslash_name_is_a_file_of_its_own() {
        // On Unix `a\b.rs` is one file name, not `b.rs` in `a`.
        let files = vec!["a/b.rs".to_string(), r"a\b.rs".to_string()];
        let mut all: Vec<String> = (1..=2)
            .flat_map(|index| Shard { index, total: 2 }.slice(files.clone()))
            .collect();
        all.sort();
        assert_eq!(all, ["a/b.rs", r"a\b.rs"]);
    }
}
