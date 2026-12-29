//! Explicit grants for a single trusted root. Never infer a grant from a
//! flake, an evaluation error, a prior cache entry or a redirect.
use super::super::{install, nixpkgs};
use super::{cache::Cache, inputs};
use jdix_nix_build::{
    FetchLocation, FetchPin, LocalFlake, Request, ShallowGitCache, ShallowGitPolicy, SourceCache,
};
use jdx_err::{Result, ensure, err};
use std::collections::BTreeSet;
use std::io::{self, Read};

pub(super) struct Grants {
    root: String,
    pins: Vec<FetchPin>,
}

impl Grants {
    pub(super) fn parse(values: &[String]) -> Result<Option<Self>> {
        if values.is_empty() {
            return Ok(None);
        }
        ensure!(values.len() <= 32, "at most 32 --allow-shallow-git grants");
        let mut root = None;
        let mut pins = Vec::new();
        let mut seen = BTreeSet::new();
        for value in values {
            let invalid = || {
                err!(
                    "--allow-shallow-git expects root=SRI,url=HTTPS,rev=SHA1,lastModified=SECONDS,narHash=SRI for a public GitLab, Codeberg or SourceHut repository"
                )
            };
            let (hash, pin) = selector(value).ok_or_else(invalid)?;
            ensure!(
                *root.get_or_insert(hash) == hash,
                "conflicting --allow-shallow-git roots"
            );
            let (url, rev, _) = pin.shallow_git_tree().ok_or_else(invalid)?;
            ensure!(
                seen.insert((url.to_owned(), rev.to_owned())),
                "duplicate --allow-shallow-git repository and revision"
            );
            pins.push(pin);
        }
        Ok(root.map(|hash| Self {
            root: hash.to_owned(),
            pins,
        }))
    }

    pub(super) fn check_root(&self, root: &LocalFlake) -> Result<()> {
        ensure!(
            self.root == root.nar_hash(),
            "--allow-shallow-git root hash mismatch"
        );
        Ok(())
    }

    pub(super) fn policy<'a>(&'a self, cache: &'a Cache) -> ShallowGitPolicy<'a> {
        ShallowGitPolicy {
            root_nar_hash: &self.root,
            grants: &self.pins,
            cache,
        }
    }

    fn allowed(&self, url: &str, post: bool) -> bool {
        let suffix = if post {
            "/git-upload-pack"
        } else {
            "/info/refs?service=git-upload-pack"
        };
        url.strip_suffix(suffix).is_some_and(|repo| {
            self.pins
                .iter()
                .any(|pin| pin.shallow_git_tree().is_some_and(|(u, _, _)| u == repo))
        })
    }

    pub(super) fn transport(
        &self,
        offline: bool,
    ) -> impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> {
        let mut git = None;
        move |request| {
            if offline {
                return Err(io::Error::other(
                    "missing approved shallow Git pack in offline mode",
                ));
            }
            if !self.allowed(request.url, request.body.is_some()) {
                return Err(io::Error::other("unapproved shallow Git endpoint"));
            }
            let client = match git.as_ref() {
                Some(client) => client,
                None => git.insert(
                    mise_tls::build_client(|| install::client_builder().no_proxy())
                        .map_err(io::Error::other)?,
                ),
            };
            install::send(inputs::upload_pack(
                client,
                request.url,
                request.headers,
                request.body,
            )?)
        }
    }
}

fn selector(value: &str) -> Option<(&str, FetchPin)> {
    // The library accepts at most 4096 bytes for the URL.
    if value.len() > 4096 + 512 {
        return None;
    }
    let mut fields = value.split(',');
    let root = fields.next()?.strip_prefix("root=")?;
    nixpkgs::digest(root).ok()?;
    let url = fields.next()?.strip_prefix("url=")?;
    let rev = fields.next()?.strip_prefix("rev=")?;
    let time = fields.next()?.strip_prefix("lastModified=")?;
    let seconds = time.parse::<u64>().ok()?;
    let hash = fields.next()?.strip_prefix("narHash=")?;
    if fields.next().is_some() || seconds.to_string() != time {
        return None;
    }
    let pin = FetchPin {
        location: FetchLocation::Git {
            url: url.into(),
            rev: rev.into(),
            shallow: true,
            submodules: false,
            last_modified: Some(seconds),
            rev_count: None,
        },
        nar_hash: hash.into(),
    };
    Some((root, pin))
}

// Cache hashes the key before using it as a path. The domain prefix keeps
// raw Git proof material distinct from NARs, including identical NAR trees.
fn key(pin: &FetchPin) -> io::Result<String> {
    let (url, rev, time) = pin
        .shallow_git_tree()
        .ok_or_else(|| io::Error::other("invalid shallow Git cache pin"))?;
    Ok(format!(
        "git-pack-v1\0{url}\0{rev}\0{time}\0{}",
        pin.nar_hash
    ))
}

impl ShallowGitCache for Cache {
    fn open(&self, pin: &FetchPin) -> io::Result<Option<Box<dyn Read + '_>>> {
        SourceCache::open(self, &key(pin)?)
    }
    fn store(&self, pin: &FetchPin, pack: &[u8]) -> io::Result<()> {
        SourceCache::store(self, &key(pin)?, pack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: &str = "root=sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=,url=https://codeberg.org/example/grammar,rev=1111111111111111111111111111111111111111,lastModified=1700000000,narHash=sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    #[test]
    fn only_exact_independent_grants() -> Result<()> {
        assert!(Grants::parse(&[])?.is_none());
        let grants = Grants::parse(&[PIN.into()])?.unwrap();
        assert!(grants.allowed(
            "https://codeberg.org/example/grammar/info/refs?service=git-upload-pack",
            false
        ));
        let post = "https://codeberg.org/example/grammar/git-upload-pack";
        assert!(grants.allowed(post, true));
        assert!(!grants.allowed(post, false));
        assert!(!grants.allowed(&post.replace("grammar", "other"), true));
        assert!(Grants::parse(&[PIN.into(), PIN.into()]).is_err());
        assert!(
            Grants::parse(&[
                PIN.into(),
                PIN.replacen("sha256-A", "sha256-B", 1)
                    .replace("grammar", "other")
            ])
            .is_err()
        );
        for bad in [
            PIN.replace("https://", "https://token@"),
            PIN.replace("codeberg.org", "codeberg.org.invalid"),
            PIN.replace("grammar", "grammar/.."),
            PIN.replace("grammar", "grammar?ref=x"),
            PIN.replace("rev=1", "rev=A"),
            PIN.replace("1700000000", "9223372036854775808"),
            PIN.replace("1700000000", "01700000000"),
            PIN.replace("1111111111111111111111111111111111111111", "main"),
            PIN.replace("AAA=", "AAB="),
            PIN.replace("narHash", "hash"),
            format!("{PIN},submodules=true"),
        ] {
            assert!(Grants::parse(&[bad]).is_err());
        }
        Ok(())
    }

    #[test]
    fn pack_cache_is_separate_from_archives() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        let grants = Grants::parse(&[PIN.into()])?.unwrap();
        let pin = &grants.pins[0];
        SourceCache::store(&cache, &pin.nar_hash, b"archive")?;
        assert!(ShallowGitCache::open(&cache, pin)?.is_none());
        ShallowGitCache::store(&cache, pin, b"pack")?;
        let mut buf = Vec::new();
        ShallowGitCache::open(&cache, pin)?
            .unwrap()
            .read_to_end(&mut buf)?;
        assert_eq!(buf, b"pack");
        let changed = Grants::parse(&[PIN.replace("1700000000", "1700000001")])?.unwrap();
        assert!(ShallowGitCache::open(&cache, &changed.pins[0])?.is_none());
        Ok(())
    }
}
