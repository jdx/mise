//! Tool versions that git reads as a ref.
//!
//! An `npm:`, `pypi:` or `pipx:` tool installed from a git repository passes its version to
//! git (or to the forge's API) as a ref, with or without a `ref:` prefix. A forge serves
//! commits nobody published in the repository: a pull request's head, and on GitHub any
//! commit of any fork by its id. A config that picks one picks whose code runs, so it needs
//! trust, as a `ref:` or `rev:` version does.

/// The shortest commit id git and GitHub accept.
const MIN_COMMIT_ID_LEN: usize = 4;

/// Whether `version` of the tool a config calls `tool` is a git ref that may name a commit
/// the repository's maintainers did not push to one of its branches or tags.
///
/// A name the user gave the tool hides its source, so where the name leads counts as well.
/// `[tool_alias]` is known only once every config is loaded. Before that, install state says
/// where an installed tool came from, and [`ToolRequest::ensure_trusted_git_ref`] checks what
/// is about to be installed again.
///
/// [`ToolRequest::ensure_trusted_git_ref`]: crate::toolset::ToolRequest::ensure_trusted_git_ref
pub(crate) fn names_unpublished_commit(tool: &str, version: &str) -> bool {
    // The version first: it needs no lookup, and few versions pass.
    may_be_unpublished_commit(version)
        && (is_git_source(tool) || sources_named(tool).iter().any(|full| is_git_source(full)))
}

/// Whether the tool key itself holds such a ref: `npm:github:o/r#<commit>`, which npm installs
/// for the version `latest`. What follows the `#` of a `pypi:` or `pipx:` source is no ref.
pub(crate) fn key_names_unpublished_commit(tool: &str) -> bool {
    tool.strip_prefix("npm:")
        .filter(|name| super::npm::is_git_spec(name))
        .and_then(|name| name.split_once('#'))
        // `<ref>&path:<dir>` selects a directory as well
        .is_some_and(|(_, fragment)| fragment.split('&').any(may_be_unpublished_commit))
}

/// The backends that the user's environment, aliases and installs give the name `tool`.
fn sources_named(tool: &str) -> Vec<String> {
    let short = crate::backend::unalias_backend(tool.trim());
    let alias = crate::config::is_loaded()
        .then(crate::config::Config::get_)
        .and_then(|config| config.aliased_backend(&short).map(str::to_string));
    [
        crate::args::env_backend_override(&short),
        alias,
        crate::toolset::install_state::get_tool_full(&short),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Whether the tool's version is passed to git as a ref without saying which kind it is.
/// `cargo:` git sources are not among these: they refuse a version without a prefix.
fn is_git_source(tool: &str) -> bool {
    let tool = crate::backend::unalias_backend(tool.trim());
    let tool = crate::args::split_bracketed_opts(&tool).map_or(&*tool, |(tool, _)| tool);
    if let Some(name) = tool.strip_prefix("npm:") {
        super::npm::is_git_spec(name)
    } else {
        tool.strip_prefix("pypi:")
            .or_else(|| tool.strip_prefix("pipx:"))
            .is_some_and(|name| super::pipx::fetched_url(name).is_some())
    }
}

/// Whether git or a forge may read `version` as a commit that is on no branch or tag.
///
/// The spelling cannot always tell: a tag named `20260901` also reads as an abbreviated
/// commit id. Such a version counts as a commit, since whoever writes the config can make a
/// commit whose id starts with the digits they want.
fn may_be_unpublished_commit(version: &str) -> bool {
    let version = version.trim();
    // `tag:` and `branch:` do not limit what git looks up here: the npm backend drops them.
    // `prefix:` and `sub-<n>:` fall back to the version they name. `ToolRequest` reads only the
    // first four with a dash as well: `prefix-1` is a tag's name.
    let git_ref = match version.split_once([':', '-']) {
        Some(("ref" | "rev" | "tag" | "branch", git_ref)) => git_ref,
        _ => match version.split_once(':') {
            // npm picks among the repository's tags
            Some(("semver" | "path", _)) => return false,
            Some(("prefix", version)) => version,
            Some((sub, version)) if sub.starts_with("sub-") => version,
            _ => version,
        },
    };
    // GitHub's API reads `pull/1/head` as `refs/pull/1/head`.
    let name = git_ref.strip_prefix("refs/").unwrap_or(git_ref);
    if name.starts_with("heads/") || name.starts_with("tags/") {
        return is_revision_expression(name);
    }
    name != git_ref
        || ["pull/", "pull-requests/", "merge-requests/", "changes/"]
            .iter()
            .any(|namespace| name.starts_with(namespace))
        || (name.len() >= MIN_COMMIT_ID_LEN && name.chars().all(|c| c.is_ascii_hexdigit()))
        || is_revision_expression(name)
}

/// Whether `name` holds a character git allows in no branch or tag name, so that it can only
/// be an expression that leads to a commit, such as `<commit>^0`. A leading `^` or `~` is a
/// semver range, which names no commit.
fn is_revision_expression(name: &str) -> bool {
    name.trim_start_matches(['^', '~'])
        .contains(['^', '~', ':'])
        || name.contains("@{")
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "5a457dc2a922d4c9421fa428aec5cf4a82f99d6f";

    #[test]
    fn git_sources_that_take_a_plain_ref() {
        for tool in [
            "pipx:psf/black",
            "pypi:psf/black",
            "pypi:git+https://github.com/psf/black.git",
            "pypi:git+https://github.com/o/r#subdirectory=cli",
            "core:pipx:psf/black",
            "npm:github:o/r",
            "npm:git+https://github.com/o/r.git",
        ] {
            assert!(names_unpublished_commit(tool, COMMIT), "{tool}");
            assert!(!names_unpublished_commit(tool, "v1.0.0"), "{tool}");
        }
        for tool in [
            "node",
            "pipx:black",
            "npm:prettier",
            "npm:@biomejs/biome",
            "go:github.com/o/r",
            "cargo:https://github.com/o/r",
            "github:o/r",
            // keys that name no tool reach this from a config nobody checked
            "",
            "npm:",
            "pipx:",
            "asdf:",
            "../..",
            "/",
        ] {
            assert!(!names_unpublished_commit(tool, COMMIT), "{tool}");
        }
    }

    #[test]
    fn keys_that_hold_a_ref() {
        for tool in [
            "npm:github:o/r#5a457dc2a9",
            "npm:git+https://github.com/o/r.git#refs/pull/1/head",
            "npm:github:o/r#path:/cli&5a457dc2a9",
        ] {
            assert!(key_names_unpublished_commit(tool), "{tool}");
        }
        for tool in [
            "npm:github:o/r",
            "npm:github:o/r#main",
            "npm:github:o/r#v1.0.0&path:/cli",
            "npm:github:o/r#semver:^1.0.0",
            "pypi:git+https://github.com/o/r#subdirectory=cli",
            "pipx:o/r#egg=deadbeef",
        ] {
            assert!(!key_names_unpublished_commit(tool), "{tool}");
        }
    }

    #[test]
    fn refs_that_may_name_an_unpublished_commit() {
        for version in [
            COMMIT,
            "5A457DC2A9",
            "5a45",
            "20260901",
            "refs/pull/1/head",
            "refs/merge-requests/1/head",
            "refs/remotes/fork/main",
            "pull/1/head",
            "pull/1/merge",
            "merge-requests/1/head",
            "5a457dc2a9^0",
            "5a457dc2a9~0",
            "refs/tags/v1^2",
            "v1@{1}",
            // the npm backend passes on what follows the prefix
            "tag:5a457dc2a9",
            "tag-5a457dc2a9",
            "branch:refs/pull/1/head",
            "prefix:5a457dc2a9",
            "sub-0:5a457dc2a9",
        ] {
            assert!(may_be_unpublished_commit(version), "{version}");
        }
        for version in [
            "latest",
            "1",
            "24",
            "24.3.0",
            "v1.0.0",
            "2026.9.1",
            "main",
            "feature/pull/1",
            "refs/heads/main",
            "refs/tags/v1.0.0",
            "refs/tags/20260901",
            "tag:v1.0.0",
            "branch:main",
            "prefix:24",
            "prefix-deadbeef",
            "sub-1:latest",
            "sub-deadbeef",
            "semver:^1.2.0",
            "^1.2",
            "~1.2",
        ] {
            assert!(!may_be_unpublished_commit(version), "{version}");
        }
    }
}
