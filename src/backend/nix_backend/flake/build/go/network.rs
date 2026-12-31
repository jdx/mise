//! Builders with network access that may get Go modules on their own.
//!
//! jdix starts none if the environment or the file of `go env -w` keeps names private, but it
//! doesn't look at the config of mise. So mise refuses them here. It is better to refuse one
//! too many: with the same setting in one of those two places, jdix decides with more
//! knowledge, and has builders without a known Go run with Go's downloads turned off.
use super::{Approvals, Public, settings};
use crate::config::Config;
use jdix_nix_build::{ClosurePlan, FlakeClosure};
use jdx_err::{Result, WrapErr, bail, err};
use std::collections::BTreeSet;
use std::path::Path;

/// Variables that only builders with Go have.
const VARIABLES: [&str; 11] = [
    "GO111MODULE",
    "GOCACHE",
    "GOFLAGS",
    "GOMODCACHE",
    "GONOSUMDB",
    "GOPATH",
    "GOPRIVATE",
    "GOPROXY",
    "GOROOT",
    "GOSUMDB",
    "GOTOOLCHAIN",
];

/// Fail if `plan` runs a builder with network access that may get Go modules, and a Go setting
/// that jdix doesn't know keeps names private.
pub(in super::super::super) fn check_builders(
    go: Option<&Approvals>,
    plan: &ClosurePlan,
    closure: &FlakeClosure,
    flake: &Path,
) -> Result<()> {
    // The sources of a tool are public.
    let is_tool = go.is_some_and(|go| matches!(go.public, Some(Public::Tool(_))));
    let mut builds = plan.network_builds().iter();
    let Some(drv) = builds.find(|drv| !is_tool && may_have_go(closure, drv)) else {
        return Ok(());
    };
    let refused = || {
        format!(
            "{drv}: mise does not start its builder, which has network access and may get Go \
             modules"
        )
    };
    let config = Config::maybe_get().ok_or_else(|| err!("no config"));
    let private = config
        .and_then(|config| settings::of_flake(&config, flake))
        .and_then(|all| settings::unseen_by_builders(&all))
        .wrap_err_with(refused)?;
    if let Some(place) = private {
        bail!(
            "{}. {place} keep names of modules from proxy.golang.org, but builders don't see that. Set it for \
             Go itself too: `go env -w GOPRIVATE=<PATTERNS>`. Then a builder that needs no Go \
             modules can start",
            refused()
        );
    }
    Ok(())
}

/// Whether anything that `drv` is built with has to do with Go, by its name, or the text of
/// `drv` itself.
fn may_have_go(closure: &FlakeClosure, drv: &str) -> bool {
    let mut left = vec![drv.to_owned()];
    let mut seen = BTreeSet::new();
    while let Some(path) = left.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some(found) = closure.derivations.get(&path) else {
            return true;
        };
        if names_go(&path) || path == drv && names_go(&found.json.to_string()) {
            return true;
        }
        let inputs = &found.json["inputs"];
        let sources = inputs["srcs"].as_array().into_iter().flatten();
        if sources.flat_map(|source| source.as_str()).any(names_go) {
            return true;
        }
        let drvs = inputs["drvs"].as_object().into_iter().flatten();
        left.extend(drvs.map(|(name, _)| match name.starts_with('/') {
            true => name.clone(),
            false => format!("/nix/store/{name}"),
        }));
    }
    false
}

/// Whether `text` has a word that stands for Go or for a program that runs it.
fn names_go(text: &str) -> bool {
    const WORDS: [&str; 6] = ["golang", "gomod", "gomod2nix", "gopls", "bazel", "bazelisk"];
    let words = text.split(|c: char| !c.is_ascii_alphanumeric());
    words.into_iter().any(|word| {
        let lower = word.to_ascii_lowercase();
        // Such as go, go1 and go127.
        let version = lower.strip_prefix("go");
        VARIABLES.contains(&word)
            || WORDS.contains(&lower.as_str())
            || version.is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_is_found_by_its_words() {
        for text in [
            "/nix/store/00000000000000000000000000000000-go-1.27.5.drv",
            "tool-1-go-modules",
            "cd src && go mod download",
            r#"{"impureEnvVars":"http_proxy GOPROXY"}"#,
            "https://dl.google.com/go/go1.27.5.linux-amd64.tar.gz",
            "golang.org/x/tools",
            "go1.24-bootstrap",
        ] {
            assert!(names_go(text), "{text}");
        }
        for text in [
            "mongodb-8",
            "https://google.com/category",
            "django",
            "GOOGLE_KEY",
            "ergo",
        ] {
            assert!(!names_go(text), "{text}");
        }
    }
}
