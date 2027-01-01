use super::super::install;
use super::{cache::Cache, fetches};
use crate::ui::resolve_progress;
use jdix_nix_build::{BuildError, FetchedSources, FlakeClosure, LocalFlake, Request, SourceCache};
use jdix_store::{derivation::FixedHash, identity};
use jdx_err::{Result, WrapErr};
use std::io::{self, Read};

pub(super) fn fetch_pinned(lock: &str, cache: &Cache, offline: bool) -> Result<FetchedSources> {
    use sha2::{Digest, Sha256};
    or_in_memory(lock, cache, || {
        let mut send = transport(offline);
        FetchedSources::fetch_with(
            lock,
            Sha256::digest(lock).into(),
            cache,
            |request: &Request<'_>| {
                if !offline {
                    resolve_progress::status("downloading nixpkgs (only the first time)");
                }
                send(request)
            },
        )
    })
    .map_err(Failed::report)
}

/// Why inputs could not be fetched.
struct Failed {
    err: BuildError,
    /// If that was in memory: why not through files, and what helps.
    in_memory: Option<String>,
}

impl Failed {
    fn report(self) -> jdx_err::Report {
        let err = jdx_err::Report::from(self.err);
        match self.in_memory {
            Some(why) => err.wrap_err(why),
            None => err,
        }
    }
}

/// Fetch the large inputs of `lock` through files in `cache`, or in memory if that fails.
/// The files are gone by then, and what is in the cache already is not fetched again.
fn or_in_memory<T>(
    lock: &str,
    cache: &Cache,
    mut fetch: impl FnMut() -> Result<T, BuildError>,
) -> Result<T, Failed> {
    let first = match fetch() {
        Err(BuildError::Io(err)) if cache.use_memory() => err,
        result => {
            return result.map_err(|err| Failed {
                err,
                in_memory: None,
            });
        }
    };
    debug!("fetching flake inputs again in memory: {first}");
    let missing = !all_cached(lock, cache);
    fetch().map_err(|err| {
        let mut why = no_files(&first);
        // An input in the cache is read from its file and needs no more space, whatever its
        // size. But that has to be news, and a damaged one would be unpacked again.
        if missing && all_cached(lock, cache) && !err.to_string().contains("damaged") {
            why.push_str(
                ". All inputs are in mise's cache now, so running the command again can help",
            );
        }
        Failed {
            err,
            in_memory: Some(why),
        }
    })
}

/// Why large inputs were unpacked in memory, where less is allowed. `err` names the folder.
pub(super) fn no_files(err: &io::Error) -> String {
    format!(
        "large flake inputs were unpacked in memory, because files could not be used: {}",
        super::lock::shown(&err.to_string())
    )
}

/// Whether the cache has every input that `lock` pins by its contents.
fn all_cached(lock: &str, cache: &Cache) -> bool {
    let Ok(lock) = serde_json::from_str::<serde_json::Value>(lock) else {
        return false;
    };
    let nodes = lock["nodes"].as_object().into_iter().flatten();
    let mut hashes = nodes.filter_map(|(_, node)| node["locked"]["narHash"].as_str());
    hashes.all(|hash| matches!(cache.open_file(hash), Ok(Some(_))))
}

pub(super) fn fetch(project: &LocalFlake, cache: &Cache, offline: bool) -> Result<FetchedSources> {
    fetch_with(project, cache, transport(offline))
}

/// [fetch] before an evaluation. If its result is `sandboxed` in any case and the sandbox doesn't
/// work here, this fails before the first download, which can take minutes. Without a download,
/// what is wrong with the flake itself comes first, and [super::sandbox::check] follows later.
pub(super) fn fetch_for(
    project: &LocalFlake,
    cache: &Cache,
    offline: bool,
    sandboxed: bool,
) -> Result<FetchedSources> {
    let mut send = transport(offline);
    let mut unchecked = sandboxed && !offline;
    let mut refused = None;
    let fetched = fetch_with(project, cache, |request| {
        if unchecked && let Err(error) = super::sandbox::check() {
            refused = Some(error);
            return Err(io::Error::other("the sandbox does not work here"));
        }
        unchecked = false;
        send(request)
    });
    match refused {
        Some(refused) => Err(refused),
        None => fetched.wrap_err("verifying locked flake inputs"),
    }
}

fn fetch_with(
    project: &LocalFlake,
    cache: &Cache,
    mut send: impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>>,
) -> Result<FetchedSources> {
    let fetched = or_in_memory(project.lock(), cache, || {
        project.fetch_with(cache, &mut send)
    });
    fetched.map_err(|failed| {
        let input = failed_input(project.lock(), &failed.err);
        let err = failed.report();
        match input {
            Some(name) => err.wrap_err(format!("flake input '{name}'")),
            None => err,
        }
    })
}

/// The node of `lock` whose download failed with `err`, which has only the URL.
fn failed_input(lock: &str, err: &BuildError) -> Option<String> {
    let BuildError::Fetch { url, .. } = err else {
        return None;
    };
    let lock: serde_json::Value = serde_json::from_str(lock).ok()?;
    let mut nodes = lock["nodes"].as_object()?.iter();
    let (name, _) = nodes.find(|(_, node)| is_request_for(&node["locked"], url))?;
    Some(super::lock::shown(name))
}

/// Whether `url`, from an error and so without secrets, is what jdix asks for to
/// get the source `locked`. It is not for a submodule, or for a repository that a
/// redirect led to.
fn is_request_for(locked: &serde_json::Value, url: &str) -> bool {
    let text = |key: &str| locked[key].as_str();
    let kind = match text("type") {
        Some("git") => {
            let Some(base) = text("url").and_then(|url| url.split('?').next()) else {
                return false;
            };
            let base = jdix_core::redact::url(base.trim_end_matches('/'));
            return url.strip_prefix(&base).is_some_and(|endpoint| {
                matches!(
                    endpoint,
                    "/info/refs?service=git-upload-pack" | "/git-upload-pack"
                )
            });
        }
        Some(kind @ ("github" | "gitlab" | "sourcehut")) => kind,
        _ => return text("url").is_some_and(|locked| url == jdix_core::redact::url(locked)),
    };
    let (Some(owner), Some(repo), Some(rev)) = (text("owner"), text("repo"), text("rev")) else {
        return false;
    };
    let archive = match (kind, text("host")) {
        ("gitlab", host) => format!(
            "https://{}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={rev}",
            host.unwrap_or("gitlab.com")
        ),
        ("sourcehut", host) => format!(
            "https://{}/{owner}/{repo}/archive/{rev}.tar.gz",
            host.unwrap_or("git.sr.ht")
        ),
        (_, Some(host)) => format!("https://{host}/api/v3/repos/{owner}/{repo}/tarball/{rev}"),
        (_, None) => format!("https://github.com/{owner}/{repo}/archive/{rev}.tar.gz"),
    };
    url == jdix_core::redact::url(&archive)
}

/// The locked inputs to plan a local build of `closure` with, if it uses the
/// whole tree of one, as `${input}/file` does. The signed cache rarely has such
/// a tree. Other builds need no inputs, and a saved evaluation did not read
/// them, so nothing is loaded for those.
pub(super) fn for_plan(
    project: &LocalFlake,
    cache: &Cache,
    closure: &FlakeClosure,
    offline: bool,
) -> Result<Option<FetchedSources>> {
    if !uses_input(project.lock(), closure)? {
        return Ok(None);
    }
    fetch(project, cache, offline)
        .map(Some)
        .wrap_err(Unverified)
}

/// Restore a recorded build with the inputs that `load` gets from [for_plan],
/// which takes whether it must stay offline. An earlier build may have taken an
/// input's tree from the signed cache and kept it, and then restoring needs no
/// inputs. So those that are not cached are downloaded only if restoring
/// without them fails, unless `offline`. That never reads what failed to load,
/// and checks the recorded build as always.
pub(super) fn restore<T>(
    offline: bool,
    load: impl Fn(bool) -> Result<Option<FetchedSources>>,
    mut restore: impl FnMut(Option<&FetchedSources>) -> Result<T>,
) -> Result<T> {
    let failed = match load(true) {
        Ok(inputs) => return restore(inputs.as_ref()),
        Err(failed) => failed,
    };
    debug!("restoring a local Nix build without its flake inputs: {failed:#}");
    match restore(None) {
        Ok(restored) => return Ok(restored),
        Err(err) => debug!("could not restore it without them: {err:#}"),
    }
    if offline {
        return Err(failed);
    }
    restore(load(false)?.as_ref())
}

/// Whether a source of `closure` is the tree of an input in `lock`. The path
/// of a source follows from its name and the hash of its contents.
fn uses_input(lock: &str, closure: &FlakeClosure) -> Result<bool> {
    let lock: serde_json::Value = serde_json::from_str(lock)?;
    let hashes: Vec<[u8; 32]> = lock["nodes"]
        .as_object()
        .into_iter()
        .flat_map(|nodes| nodes.values())
        .filter_map(|node| node["locked"]["narHash"].as_str())
        .filter_map(|hash| FixedHash::parse_sha256(hash, None, Some("recursive")).ok())
        .filter_map(|hash| match hash {
            FixedHash::Nar(digest) => Some(digest),
            _ => None,
        })
        .collect();
    Ok(closure
        .sources
        .iter()
        // Evaluation already supplies these.
        .filter(|path| !closure.generated_sources.contains_key(*path))
        .filter_map(|path| {
            let (_, name) = path.strip_prefix("/nix/store/")?.split_once('-')?;
            Some((path, name))
        })
        .any(|(path, name)| {
            hashes
                .iter()
                .any(|hash| identity::nar(name, *hash, &[]).is_ok_and(|input| input == *path))
        }))
}

/// Not having the inputs of a build, whether they are missing or wrong.
#[derive(Debug, thiserror::Error)]
#[error("verifying locked flake inputs for a local build")]
pub(super) struct Unverified;

/// Whether `err` is about an input that isn't what the lock says, so that a new
/// build would need it, too.
pub(super) fn is_wrong(err: &jdx_err::Report) -> bool {
    err.is::<Unverified>() && !is_missing(err)
}

/// An input that is not cached, in offline mode.
#[derive(Debug, thiserror::Error)]
#[error("missing locked flake input in offline mode")]
struct Missing;

/// Whether `err`, from [for_plan], says that an input could not be had: it isn't
/// cached, and mise is offline or got no answer. Nothing was received that could
/// be wrong.
pub(super) fn is_missing(err: &jdx_err::Report) -> bool {
    err.chain()
        .any(|cause| match cause.downcast_ref::<BuildError>() {
            Some(BuildError::Fetch { source, .. }) => {
                source
                    .get_ref()
                    .is_some_and(|source| source.is::<Missing>())
                    || super::super::hosted::is_outage(source)
            }
            _ => false,
        })
}

/// GitHub and NixOS releases have a direct way of their own. Every other URL,
/// which `flake.lock` pins by hash, goes through [fetches::locked_inputs].
fn transport(offline: bool) -> impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> {
    // A warm cache needs no client. Keep Git independent of ambient proxies.
    let mut archives = None;
    let mut git = None;
    let mut others = None;
    move |request| {
        if offline {
            return Err(io::Error::other(Missing));
        }
        if request.headers.is_empty() && request.body.is_none() {
            if let Some((origin, key)) = archive_location(request.url) {
                let client = match archives.as_ref() {
                    Some(client) => client,
                    None => archives.insert(install::client().map_err(io::Error::other)?),
                };
                return install::download(client, origin, &key);
            }
        } else if is_github_git(request.url, request.body.is_some()) {
            let client = match git.as_ref() {
                Some(client) => client,
                None => git.insert(
                    mise_tls::build_client(|| install::client_builder().no_proxy())
                        .map_err(io::Error::other)?,
                ),
            };
            return install::send(upload_pack(
                client,
                request.url,
                request.headers,
                request.body,
            )?);
        }
        others.get_or_insert_with(fetches::locked_inputs)(request)
    }
}

// Only the two read-only Git protocol v2 endpoints. The fetcher supplies
// protocol headers and a packet-line body, never arbitrary lock headers.
fn is_github_git(url: &str, upload: bool) -> bool {
    let suffix = if upload {
        "/git-upload-pack"
    } else {
        "/info/refs?service=git-upload-pack"
    };
    let Some((owner, repo)) = url
        .strip_prefix("https://github.com/")
        .and_then(|s| s.strip_suffix(suffix))
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    github_component(owner)
        && owner.len() <= 39
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && !owner.contains(['.', '_'])
        && github_component(repo.strip_suffix(".git").unwrap_or(repo))
}

// Call only after the exact endpoint has been authorized for this fetcher.
pub(super) fn upload_pack(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> io::Result<reqwest::RequestBuilder> {
    let mut request = match body {
        None => client.get(url),
        Some(bytes) => client.post(url).body(bytes.to_vec()),
    };
    for &(name, value) in headers {
        if !matches!(
            (name, value),
            ("Git-Protocol", "version=2")
                | ("Content-Type", "application/x-git-upload-pack-request")
                | ("Accept", "application/x-git-upload-pack-result")
        ) {
            return Err(io::Error::other("invalid Git upload-pack headers"));
        }
        request = request.header(name, value);
    }
    Ok(request)
}

fn github_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Fetch the locked release directly. Never resolve a moving channel. The
// evaluator checks the revision and pin.
fn archive_location(url: &str) -> Option<(&'static str, String)> {
    const RELEASES: &str = "https://releases.nixos.org";
    if let Some(key) = jdix_nix_build::nixos_release_path(url) {
        return Some((RELEASES, key.to_owned()));
    }
    Some(("https://codeload.github.com", github_archive(url)?))
}

// Avoid following redirects, and take only a pinned archive without a query,
// credentials, a ref name or an encoded path.
fn github_archive(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://github.com/")?;
    let mut fields = path.split('/');
    let (Some(owner), Some(repo), Some("archive"), Some(file), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return None;
    };
    let revision = file.strip_suffix(".tar.gz")?;
    if !github_component(owner)
        || !github_component(repo)
        || revision.len() != 40
        || !revision.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(format!("{owner}/{repo}/tar.gz/{revision}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_in_memory_says_why_files_were_not_used() -> Result<()> {
        let lock = r#"{"nodes": {
            "big": {"locked": {"narHash": "sha256-big="}},
            "new": {"locked": {"narHash": "sha256-new="}},
            "near": {"locked": {"path": "./near", "type": "path"}},
            "root": {"inputs": {}}
        }}"#;
        let full = || io::Error::new(io::ErrorKind::StorageFull, "no room in /cache");
        let limit = r#"cached source node "big": exceeds the remaining byte budget"#;
        let again = "running the command again can help";
        // What is cached before, what the attempt in memory adds, its error, and whether
        // the same command finds everything in the cache then.
        for (before, added, second, helps) in [
            (&["big"][..], &["new"][..], limit, true),
            (
                &["big"],
                &["new"],
                "big is damaged and was not replaced",
                false,
            ),
            (&["big"], &[], limit, false),
            (&[], &["new"], limit, false),
            (&["big", "new"], &[], limit, false),
        ] {
            let dir = tempfile::tempdir()?;
            let cache = Cache::new(dir.path().join("inputs"))?;
            let store = |names: &[&str]| -> io::Result<()> {
                let mut names = names.iter();
                names.try_for_each(|name| cache.store(&format!("sha256-{name}="), b"nar"))
            };
            store(before)?;
            let attempts = std::cell::Cell::new(0);
            let failed = or_in_memory(lock, &cache, || -> Result<(), BuildError> {
                attempts.set(attempts.get() + 1);
                if cache.spool().is_some() {
                    return Err(full().into());
                }
                store(added)?;
                Err(BuildError::Invalid(second.into()))
            });
            let text = format!("{:#}", failed.map_err(Failed::report).unwrap_err());
            assert_eq!(attempts.get(), 2);
            assert!(text.contains("no room in /cache"), "{text}");
            assert!(text.contains(second), "{text}");
            assert_eq!(text.contains(again), helps, "{before:?} {added:?}: {text}");
        }

        // The usual errors stay as they are: another reason, and one in memory from the start.
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        let report = |err: fn() -> BuildError| {
            let failed = or_in_memory(lock, &cache, || Err::<(), _>(err()));
            failed.map_err(Failed::report).unwrap_err().to_string()
        };
        let refused = || BuildError::Invalid("refused".into());
        assert_eq!(report(refused), refused().to_string());
        assert!(cache.use_memory());
        assert_eq!(
            report(|| io::Error::other("cut").into()),
            "private build I/O: cut"
        );
        // And in memory it can work.
        let cache = Cache::new(dir.path().join("inputs"))?;
        let fetched = or_in_memory(lock, &cache, || match cache.spool() {
            Some(_) => Err(full().into()),
            None => Ok(1),
        });
        assert!(matches!(fetched, Ok(1)));
        Ok(())
    }

    #[test]
    fn a_build_loads_the_locked_inputs_only_for_an_input_tree() -> Result<()> {
        use jdix_nix_build::{Installable, SourceCache};
        use jdix_store::source::{nar_from_files, nar_hash};
        let nar = nar_from_files([("value", b"42".as_slice(), false)])?;
        let hash = nar_hash(&nar);
        let project = tempfile::tempdir()?;
        std::fs::write(
            project.path().join("flake.nix"),
            r#"{
              inputs.data = { url = "github:example/data"; flake = false; };
              outputs = { self, data }: {
                packages.x86_64-linux = builtins.mapAttrs (name: value: derivation {
                  inherit name value;
                  system = "x86_64-linux";
                  builder = "/never-built";
                }) {
                  tree = "${data}/value";
                  renamed = builtins.path { path = data; name = "renamed"; };
                  text = builtins.readFile "${data}/value";
                  own = "${self}/flake.nix";
                };
              };
            }"#,
        )?;
        let source = serde_json::json!({"type": "github", "owner": "example", "repo": "data"});
        let mut locked = source.clone();
        locked["rev"] = "a".repeat(40).into();
        locked["lastModified"] = 1_000_000_000.into();
        locked["narHash"] = hash.as_str().into();
        std::fs::write(
            project.path().join("flake.lock"),
            serde_json::to_vec(&serde_json::json!({
                "version": 7,
                "root": "root",
                "nodes": {
                    "root": {"inputs": {"data": "data"}},
                    "data": {"original": source, "locked": locked, "flake": false},
                },
            }))?,
        )?;
        let snapshot = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        cache.store(&hash, &nar)?;
        let empty = Cache::new(dir.path().join("empty"))?;
        let damaged = Cache::new(dir.path().join("damaged"))?;
        damaged.store(&hash, &nar)?;
        for file in std::fs::read_dir(dir.path().join("damaged"))? {
            std::fs::write(file?.path(), "damaged")?;
        }
        let inputs = fetch(&snapshot, &cache, true)?;
        for (name, used) in [
            ("tree", true),
            // Evaluation exports this copy itself.
            ("renamed", false),
            ("text", false),
            ("own", false),
        ] {
            let resolved = snapshot.resolve_installable(
                &inputs,
                "x86_64-linux",
                Installable::Package(name),
            )?;
            let closure = &resolved.closure;
            let planned = for_plan(&snapshot, &cache, closure, true)?;
            assert_eq!(planned.is_some(), used, "{name}");
            // Without the input, only a build that uses it fails.
            for (cache, wrong) in [(&empty, false), (&damaged, true)] {
                let failed = for_plan(&snapshot, cache, closure, true).err();
                assert_eq!(failed.is_some(), used, "{name}");
                if let Some(err) = failed {
                    let err = err.wrap_err("context");
                    assert_eq!(is_wrong(&err), wrong, "{err:#}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn an_error_names_the_input_whose_url_it_has() {
        let forge = |kind: &str, owner: &str, repo: &str| serde_json::json!({"type": kind, "owner": owner, "repo": repo, "rev": "abc"});
        let at = |kind: &str, url: &str| serde_json::json!({"type": kind, "url": url});
        let nodes = [
            ("archive", at("tarball", "https://h.example/a.tgz")),
            ("longer", at("tarball", "https://h.example/a.tgz.missing")),
            ("secret", at("file", "https://h.example/f?token=hunter2")),
            ("nix", at("git", "https://h.example/nix")),
            ("nixpkgs", at("git", "https://h.example/nixpkgs/")),
            ("hub", forge("github", "o", "lib")),
            ("hub-longer", forge("github", "o", "lib2")),
            ("hub-other", forge("github", "foo", "lib2")),
            ("lab", forge("gitlab", "o", "lib")),
            ("hut", forge("sourcehut", "~o", "lib")),
            // The revision of the first is in the name of both.
            ("named", forge("github", "o", "lib-abc")),
            ("named-newer", {
                let mut locked = forge("github", "o", "lib-abc");
                locked["rev"] = "def".into();
                locked
            }),
            ("enterprise", {
                let mut locked = forge("github", "o", "lib");
                locked["host"] = "git.example".into();
                locked
            }),
        ];
        let locked =
            |(name, locked): (&str, _)| (name.to_owned(), serde_json::json!({"locked": locked}));
        let nodes: serde_json::Map<_, _> = nodes.into_iter().map(locked).collect();
        let lock = serde_json::json!({"nodes": nodes}).to_string();
        let refs = "/info/refs?service=git-upload-pack";
        for (url, name) in [
            ("https://h.example/a.tgz", Some("archive")),
            ("https://h.example/a.tgz.missing", Some("longer")),
            ("https://h.example/a.tgz.other", None),
            ("https://h.example/f?token=hunter2", Some("secret")),
            (&format!("https://h.example/nix{refs}"), Some("nix")),
            (&format!("https://h.example/nixpkgs{refs}"), Some("nixpkgs")),
            ("https://h.example/nixpkgs/git-upload-pack", Some("nixpkgs")),
            // A submodule.
            (&format!("https://h.example/nix/sub{refs}"), None),
            ("https://github.com/o/lib/archive/abc.tar.gz", Some("hub")),
            (
                "https://github.com/o/lib2/archive/abc.tar.gz",
                Some("hub-longer"),
            ),
            (
                "https://github.com/foo/lib2/archive/abc.tar.gz",
                Some("hub-other"),
            ),
            (
                "https://gitlab.com/api/v4/projects/o%2Flib/repository/archive.tar.gz?sha=abc",
                Some("lab"),
            ),
            ("https://git.sr.ht/~o/lib/archive/abc.tar.gz", Some("hut")),
            (
                "https://github.com/o/lib-abc/archive/abc.tar.gz",
                Some("named"),
            ),
            (
                "https://github.com/o/lib-abc/archive/def.tar.gz",
                Some("named-newer"),
            ),
            (
                "https://git.example/api/v3/repos/o/lib/tarball/abc",
                Some("enterprise"),
            ),
        ] {
            let source = io::Error::other("failed");
            // As jdix makes the error.
            let url = jdix_core::redact::url(url);
            let err = BuildError::Fetch { url, source };
            assert_eq!(failed_input(&lock, &err).as_deref(), name, "{err}");
        }
    }

    #[test]
    fn only_an_input_that_nobody_sent_is_missing() {
        use super::super::super::install::HttpStatus;
        let status = |code: u16| {
            let code = reqwest::StatusCode::from_u16(code).unwrap();
            io::Error::other(HttpStatus(code))
        };
        for (source, missing) in [
            (io::Error::other(Missing), true),
            (status(503), true),
            (status(302), false),
            (io::Error::other("certificate"), false),
            (io::ErrorKind::InvalidData.into(), false),
        ] {
            let url = "https://github.com/example/data".into();
            let err = BuildError::Fetch { url, source };
            assert_eq!(is_missing(&jdx_err::Report::from(err)), missing);
        }
        assert!(!is_missing(&jdx_err::err!("missing")));
    }

    #[test]
    fn an_input_is_downloaded_only_if_restoring_without_it_fails() {
        use std::cell::Cell;
        let downloads = Cell::new(0);
        let missing = |offline: bool| {
            downloads.update(|count| count + usize::from(!offline));
            Err(jdx_err::err!("missing input, offline: {offline}"))
        };
        for offline in [true, false] {
            let restored = restore(offline, missing, |inputs| {
                assert!(inputs.is_none());
                Ok(42)
            });
            assert_eq!(restored.unwrap(), 42);
        }
        assert_eq!(downloads.get(), 0);
        let changed = |_: Option<&FetchedSources>| Err::<(), _>(jdx_err::err!("changed receipt"));
        for (offline, count) in [(true, 0), (false, 1)] {
            let failed = restore(offline, missing, changed).unwrap_err();
            let expected = format!("missing input, offline: {offline}");
            assert_eq!(failed.to_string(), expected);
            assert_eq!(downloads.get(), count);
        }
        // Once it is there, the build is restored with it.
        let tries = Cell::new(0);
        let downloaded = |offline: bool| if offline { missing(offline) } else { Ok(None) };
        let restored = restore(false, downloaded, |_| {
            tries.update(|count| count + 1);
            if tries.get() == 1 {
                changed(None)
            } else {
                Ok(())
            }
        });
        restored.unwrap();
        let failed = restore(false, |_| Ok(None), changed).unwrap_err();
        assert_eq!(failed.to_string(), "changed receipt");
    }

    #[test]
    fn locked_channel_archives_use_only_release_paths() {
        let origin = "https://releases.nixos.org";
        for key in [
            "nixos/25.05/nixos-25.05.813814.ac62194c3917/nixexprs.tar.xz",
            "nixos/26.05/nixos-26.05.16066.5d67bbb77f88/nixexprs.tar.zst",
        ] {
            let url = format!("{origin}/{key}");
            assert_eq!(archive_location(&url).unwrap(), (origin, key.to_owned()));
            assert!(archive_location(&url.replace("/nixos-", "/nixos-24.11.")).is_none());
            assert!(archive_location(&url.replace("/nixos/", "/nixos/unstable/")).is_none());
        }
        let mismatched =
            format!("{origin}/nixos/25.11/nixos-25.05.813814.ac62194c3917/nixexprs.tar.xz");
        assert!(archive_location(&mismatched).is_none());
        let release = "26.11pre1118975.2074cc672349";
        for path in ["nixpkgs/nixpkgs-", "nixos/unstable/nixos-"] {
            for ext in ["xz", "zst"] {
                let key = format!("{path}{release}/nixexprs.tar.{ext}");
                let url = format!("{origin}/{key}");
                assert_eq!(archive_location(&url).unwrap(), (origin, key));
                for bad in [
                    url.replace(origin, "https://channels.nixos.org"),
                    url.replace(origin, "https://releases.nixos.org@other.invalid"),
                    url.replace(origin, "https://releases.nixos.org.example"),
                    url.replace(release, "latest"),
                    url.replace(release, "26.11pre1.123456789abc/%2e%2e"),
                    url.replace(release, "26.11pre1.123456789abc/.."),
                    url.replace("nixexprs", "other"),
                    format!("{url}?token=ignored"),
                    format!("{url}#fragment"),
                ] {
                    assert!(archive_location(&bad).is_none(), "{bad}");
                }
            }
        }
    }

    #[test]
    fn only_pinned_public_github_inputs_use_the_transport() {
        let rev = "42f17a57f4f6e33b3de3dca0a2a5ea5233169d02";
        let url = format!("https://github.com/NixOS/nixpkgs/archive/{rev}.tar.gz");
        assert_eq!(
            github_archive(&url).unwrap(),
            format!("NixOS/nixpkgs/tar.gz/{rev}")
        );
        for bad in [
            url.replace("github.com", "github.com.evil.invalid"),
            url.replace("github.com", "github.com@127.0.0.1"),
            url.replace("NixOS", ".."),
            url.replace("NixOS", "%2E%2E"),
            url.replace("nixpkgs", "nested/repo"),
            url.replace("nixpkgs", "repo?key=something"),
            url.replace(rev, "main"),
            format!("{url}#fragment"),
        ] {
            assert!(github_archive(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn github_smart_http_preserves_git_packets_and_restricts_endpoints() -> Result<()> {
        let client = reqwest::Client::builder().no_proxy().build()?;
        let base = "https://github.com/sample-org/tool.git";
        let refs = format!("{base}/info/refs?service=git-upload-pack");
        let upload = format!("{base}/git-upload-pack");
        let protocol = ("Git-Protocol", "version=2");
        let get = upload_pack(&client, &refs, &[protocol], None)?.build()?;
        assert_eq!(get.method(), reqwest::Method::GET);
        assert_eq!(get.url().as_str(), refs);
        assert_eq!(get.headers()["Git-Protocol"], "version=2");
        let headers = [
            ("Content-Type", "application/x-git-upload-pack-request"),
            ("Accept", "application/x-git-upload-pack-result"),
            protocol,
        ];
        let packet = b"0012command=fetch\n0000";
        let post = upload_pack(&client, &upload, &headers, Some(packet))?.build()?;
        assert_eq!(post.method(), reqwest::Method::POST);
        assert_eq!(post.url().as_str(), upload);
        assert_eq!(post.body().unwrap().as_bytes().unwrap(), packet);
        assert_eq!(post.headers().len(), headers.len());
        for (name, value) in headers {
            assert_eq!(post.headers()[name], value);
        }
        let bad_header = [("Authorization", "bad")];
        assert!(upload_pack(&client, &refs, &bad_header, None).is_err());
        assert!(is_github_git(&refs, false) && is_github_git(&upload, true));
        assert!(is_github_git(&refs.replace(".git/", "/"), false));
        assert!(!is_github_git(&refs, true) && !is_github_git(&upload, false));
        for bad in [
            refs.replace("https:", "http:"),
            refs.replace("github.com", "github.com.evil.invalid"),
            refs.replace("github.com", "github.com@127.0.0.1"),
            refs.replace("github.com", "user@github.com"),
            refs.replace("github.com", "github.com:443"),
            refs.replace("sample-org", ".."),
            refs.replace("tool.git", "nested/tool.git"),
            refs.replace("tool.git", "%2E%2E"),
            refs.replace("tool.git", "tool?query"),
            refs.replace("git-upload-pack", "git-receive-pack"),
            format!("{refs}&other=true"),
        ] {
            assert!(!is_github_git(&bad, false), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn offline_git_inputs_require_an_authenticated_cached_tree() -> Result<()> {
        use jdix_nix_build::SourceCache;
        use jdix_store::source::{nar_from_files, nar_hash};
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        let nar = nar_from_files([("file", b"content".as_slice(), false)])?;
        let hash = nar_hash(&nar);
        let url = "https://github.com/sample-org/tool.git";
        let rev = "42f17a57f4f6e33b3de3dca0a2a5ea5233169d02";
        let lock = serde_json::json!({
            "version":7, "root":"root", "nodes":{
                "root":{"inputs":{"tool":"tool"}},
                "tool":{"flake":false,"original":{"type":"git","url":url},
                    "locked":{"type":"git","url":url,"rev":rev,"narHash":hash}}
            }
        })
        .to_string();
        let root = dir.path().join("project");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("flake.lock"), &lock)?;
        std::fs::write(
            root.join("flake.nix"),
            r#"{
            inputs.tool.url = "git+https://github.com/sample-org/tool.git";
            inputs.tool.flake = false;
            outputs = { self, tool }: {};
        }"#,
        )?;
        let project = LocalFlake::snapshot(&root, |_| true)?;
        let miss = fetch(&project, &cache, true).err().unwrap();
        assert!(format!("{miss:#}").contains("offline mode"));
        assert!(fetch_pinned(&lock, &cache, true).is_err());
        cache.store(&hash, &nar)?;
        for sources in [
            fetch_pinned(&lock, &cache, true)?,
            fetch(&project, &cache, true)?,
        ] {
            assert_eq!(sources.downloads(), 0);
            assert_eq!(*sources.archives()?["tool"], *nar);
            assert_eq!(sources.git_source_info("tool").unwrap().rev, rev);
        }
        cache.store(
            &hash,
            &nar_from_files([("file", b"changed".as_slice(), false)])?,
        )?;
        assert!(fetch_pinned(&lock, &cache, true).is_err());
        assert!(fetch(&project, &cache, true).is_err());
        Ok(())
    }
}
