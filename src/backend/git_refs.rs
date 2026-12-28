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
    may_be_unpublished_commit(version) && sources_named(tool).iter().any(|full| is_git_source(full))
}

/// [`names_unpublished_commit`] for the backend an install is about to use. It is what aliases
/// and the environment led to, so nothing is looked up again: a `MISE_BACKENDS_*` variable
/// named after it would replace a tool the config calls that, not this one.
pub(crate) fn installs_unpublished_commit(backend: &str, version: &str) -> bool {
    may_be_unpublished_commit(version) && is_git_source(backend)
}

/// Whether the tool key itself holds such a ref, which is installed for the version `latest`:
/// `npm:github:o/r#<commit>`, or `pypi:git+https://host/o/r@<commit>`. What follows the `#` of a
/// `pypi:` or `pipx:` source is no ref.
pub(crate) fn key_names_unpublished_commit(tool: &str) -> bool {
    if let Some(name) = tool.strip_prefix("npm:") {
        return super::npm::is_git_spec(name)
            && name
                .split_once('#')
                .is_some_and(|(_, git_ref)| selects_unpublished_commit(git_ref));
    }
    tool.strip_prefix("pypi:")
        .or_else(|| tool.strip_prefix("pipx:"))
        .and_then(super::pipx::fetched_url)
        .is_some_and(|url| {
            // An `@` before the path ends the user name. A ref may hold slashes itself.
            let url = url.split_once("://").map_or(&*url, |(_, rest)| rest);
            url.split_once('/').is_some_and(|(_, path)| {
                path.split('@')
                    .skip(1)
                    .any(|git_ref| selects_unpublished_commit(git_ref.trim_end_matches(".git")))
            })
        })
}

/// The backends that `tool` may lead to: the one the user's environment selects, which hides the
/// others, or the one it spells out and those that aliases and installs give it.
fn sources_named(tool: &str) -> Vec<String> {
    let short = crate::backend::unalias_backend(tool.trim());
    if let Some(selected) = crate::args::env_backend_override(&short) {
        return vec![selected];
    }
    let alias = crate::config::is_loaded()
        .then(crate::config::Config::get_)
        .and_then(|config| config.aliased_backend(&short).map(str::to_string));
    let installed = crate::toolset::install_state::get_tool_full(&short);
    std::iter::once(short.into_owned())
        .chain(alias)
        .chain(installed)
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

/// Whether git or a forge may read a requested version as a commit that is on no branch or tag.
fn may_be_unpublished_commit(version: &str) -> bool {
    let version = version.trim();
    // `prefix:` and `sub-<n>:` fall back to the version they name. `ToolRequest` reads only the
    // other prefixes with a dash as well: `prefix-1` is a tag's name.
    let git_ref = match version.split_once('-') {
        Some(("ref" | "rev" | "tag" | "branch", git_ref)) => git_ref,
        _ => match version.split_once(':') {
            Some(("prefix", version)) => version,
            Some((sub, version)) if sub.starts_with("sub-") => version,
            _ => version,
        },
    };
    selects_unpublished_commit(git_ref)
}

/// Whether what a package manager gets as the ref of a git source may select a commit that is
/// on no branch or tag.
///
/// The spelling cannot always tell: a tag named `20260901` also reads as an abbreviated
/// commit id. Such a ref counts as a commit, since whoever writes the config can make a
/// commit whose id starts with the digits they want.
fn selects_unpublished_commit(selector: &str) -> bool {
    // npm reads `<ref>&path:<dir>` as a ref and the directory of the package.
    let selector = match selector.split_once("&path:") {
        Some((selector, dir)) if is_plain_name(dir) => selector,
        _ => selector,
    };
    // `tag:` and `branch:` do not limit what git looks up here: the npm backend drops them.
    let git_ref = match selector.split_once(':') {
        Some(("ref" | "rev" | "tag" | "branch", git_ref)) => git_ref,
        // npm picks among the repository's tags
        Some(("semver", range)) => return !range.chars().all(is_range_char),
        _ => selector,
    };
    // Any other character may belong to an expression that leads to a commit, such as
    // `<commit>^0`, or to a selector the package manager reads, such as `commit=<commit>`.
    if !is_plain_name(git_ref) {
        return true;
    }
    // Git refuses such a name, but a URL parser resolves it: uv reads `refs/heads/../pull/1/head`
    // as `refs/pull/1/head`.
    if git_ref
        .split('/')
        .any(|segment| matches!(segment, "." | ".."))
    {
        return true;
    }
    // Before `refs/tags/` counts as a tag: git reads any name with this ending as the commit.
    if is_describe_name(git_ref) {
        return true;
    }
    // GitHub's API reads `pull/1/head` as `refs/pull/1/head`.
    let name = git_ref.strip_prefix("refs/").unwrap_or(git_ref);
    if name.starts_with("heads/") || name.starts_with("tags/") {
        return false;
    }
    name != git_ref
        || ["pull/", "pull-requests/", "merge-requests/", "changes/"]
            .iter()
            .any(|namespace| name.starts_with(namespace))
        || is_commit_id(name)
}

/// Whether git may read `name` as an abbreviated or full commit id.
fn is_commit_id(name: &str) -> bool {
    name.len() >= MIN_COMMIT_ID_LEN && name.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether `name` ends like the output of `git describe`, `v1.0.0-3-g5a457dc`. When no ref has
/// that name, git looks up the commit after the `-g` and ignores what comes before it. Older
/// versions of git do so without the count too.
fn is_describe_name(name: &str) -> bool {
    name.rsplit_once("-g")
        .is_some_and(|(_, commit)| is_commit_id(commit))
}

/// Whether `name` holds only what the names of branches, tags and directories are made of.
fn is_plain_name(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_alphanumeric() || "._-+/@".contains(c))
}

fn is_range_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || " .-+*^~<>=|".contains(c)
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
    fn a_backend_from_the_environment_replaces_the_one_the_key_names() {
        let tool = "npm:github:o/git-refs-override";
        assert!(names_unpublished_commit(tool, COMMIT));
        crate::env::set_var(
            "MISE_BACKENDS_NPM_GITHUB_O_GIT_REFS_OVERRIDE",
            "npm:prettier",
        );
        assert!(!names_unpublished_commit(tool, COMMIT));
        // an alias that led to this backend still installs from it
        assert!(installs_unpublished_commit(tool, COMMIT));
        assert!(!installs_unpublished_commit(tool, "v1.0.0"));
        crate::env::remove_var("MISE_BACKENDS_NPM_GITHUB_O_GIT_REFS_OVERRIDE");
        assert!(names_unpublished_commit(tool, COMMIT));
    }

    #[test]
    fn keys_that_hold_a_ref() {
        for tool in [
            "npm:github:o/r#5a457dc2a9",
            "npm:git+https://github.com/o/r.git#refs/pull/1/head",
            "npm:github:o/r#path:/cli&5a457dc2a9",
            "npm:github:o/r#commit=5a457dc2a9",
            "npm:github:o/r#tag:5a457dc2a9",
            "npm:github:o/r#v1-1-g5a457dc2a9",
            "pypi:git+https://github.com/o/r@5a457dc2a9",
            "pipx:git+https://github.com/o/r@5a457dc2a9.git#egg=r",
            "pypi:git+https://github.com/o/r.git@refs/pull/1/head",
            "pypi:git+https://github.com/o/r.git@pull/1/head#subdirectory=cli",
            "pypi:git+ssh://git@github.com/o/r.git@refs/pull/1/head",
            "pypi:git+https://github.com/o/r.git@v1@refs/pull/1/head",
            "pipx:o/r@refs/pull/1/head",
            "pypi:git+https://github.com/o/r.git@refs/heads/../pull/1/head",
            "pipx:o/r@heads/../../other/pull/1/head",
            "npm:github:o/r#refs/tags/../pull/1/head",
        ] {
            assert!(key_names_unpublished_commit(tool), "{tool}");
        }
        for tool in [
            "npm:github:o/r",
            "npm:github:o/r#main",
            // no version, so a dash after `tag` is part of the ref's name
            "npm:github:o/r#tag-deadbeef",
            "pypi:git+https://github.com/o/r@tag-deadbeef",
            "npm:github:o/r#v1.0.0&path:/cli",
            "npm:github:o/r#semver:^1.0.0",
            "pypi:git+https://github.com/o/r#subdirectory=cli",
            "pypi:git+https://github.com/o/r@v1.0.0",
            "pypi:git+https://github.com/o/r.git@feature/x",
            "pypi:git+https://github.com/o/r.git@refs/tags/v1.0.0",
            "pypi:git+ssh://git@github.com/o/r.git",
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
            "tag-commit=5a457dc2a9",
            "tag:tag:5a457dc2a9",
            "branch:refs/pull/1/head",
            "prefix:5a457dc2a9",
            "sub-0:5a457dc2a9",
            // selectors aube and npm read in what follows the `#`
            "commit=5a457dc2a9",
            "v1&commit=5a457dc2a9",
            "tag=5a457dc2a9",
            "head:5a457dc2a9",
            "tag:commit=5a457dc2a9",
            "tag:path:/cli&commit=5a457dc2a9",
            "v1&path:/cli&commit=5a457dc2a9",
            "5a457dc2a9&path:/cli",
            "path:cli::5a457dc2a9",
            "semver:^1&commit=5a457dc2a9",
            "semver:^1::5a457dc2a9",
            "%35a457dc2a9",
            // what `git describe` prints
            "v1.0.0-3-g5a457dc2a9",
            "x-g5a457dc2a9",
            "tag:v1.0.0-3-g5a457dc2a9",
            "refs/tags/v1.0.0-3-g5a457dc2a9",
            "refs/heads/x-1-g5a45",
            // what a URL parser makes another ref of
            "refs/heads/../pull/1/head",
            "tags/../pull/1/head",
            "main/../../other",
            "refs/./pull/1/head",
            "refs/heads/..",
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
            "semver:>=1.2 <2 || 3.x",
            "v1.0.0&path:/packages/cli",
            "pkg@1.0.0",
            "v1.0.0+build",
            "v1.0.0-gamma",
            "refs/heads/v1..x",
            "feature/.x",
            "release-g5a",
            "main-g5a457dc-dirty",
        ] {
            assert!(!may_be_unpublished_commit(version), "{version}");
        }
    }
}
