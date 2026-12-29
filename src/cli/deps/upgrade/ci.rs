//! The providers that scan a repository for workflows and Dockerfiles, and
//! the walk over its files they share.
pub(super) mod actions;
pub(super) mod docker;
mod kubernetes;

use std::path::{Path, PathBuf};

use jdx_err::Result;

fn workflow(path: &Path) -> bool {
    path.parent() == Some(Path::new(".github/workflows"))
        && matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("yml" | "yaml")
        )
}

/// The files under `root` in order, without the ones `--exclude-path` names.
pub(super) fn included(root: &Path, exclude_path: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut paths = files(root, false).collect::<Result<Vec<_>>>()?;
    paths.retain(|path| {
        !exclude_path
            .iter()
            .any(|p| path.starts_with(p.strip_prefix(".").unwrap_or(p)))
    });
    paths.sort();
    Ok(paths)
}

/// Everything in the project at `root` that Git does not ignore, except for
/// what other projects own.
pub(super) fn walk(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|entry| {
            entry.depth() == 0
                || (!matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".claude" | ".codex" | "node_modules" | "vendor" | "target")
                ) && !(entry.file_type().is_some_and(|ty| ty.is_dir())
                    && entry.path().join(".git").exists()))
        })
        .build()
}

pub(super) fn files(root: &Path, actions: bool) -> impl Iterator<Item = Result<PathBuf>> + '_ {
    walk(root).filter_map(move |entry| match entry {
        Ok(entry) if actions && entry.file_type()?.is_symlink() => {
            let path = entry.path().strip_prefix(root).expect("walked below root");
            if (path == Path::new(".github") || path == Path::new(".github/workflows"))
                || workflow(path)
                || actions::is_config(path)
                || matches!(
                    path.file_name().and_then(|s| s.to_str()),
                    Some("action.yml" | "action.yaml" | "actions.lock")
                )
                || entry.path().join("action.yml").is_file()
                || entry.path().join("action.yaml").is_file()
            {
                Some(Err(jdx_err::err!(
                    "refusing to follow symlink {}",
                    path.display()
                )))
            } else {
                None
            }
        }
        Ok(entry) if entry.file_type()?.is_file() => Some(Ok(entry
            .into_path()
            .strip_prefix(root)
            .expect("walked below root")
            .to_owned())),
        Ok(_) => None,
        Err(err) => Some(Err(err.into())),
    })
}
