//! Where the programs of nixpkgs find certificate authorities on macOS.
//!
//! OpenSSL from nixpkgs takes `NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`, [NIXPKGS]
//! and [NIX_PROFILE], in this order, and GnuTLS the first and the third. A Mac
//! without Nix has neither file, so Git, curl, Python and others refuse every
//! server. macOS has [SYSTEM], which is what they get.
//!
//! `NIX_SSL_CERT_FILE` is read by programs from nixpkgs only. Others, such as
//! those written in Go, stop using the keychain with `SSL_CERT_FILE`.
use std::collections::BTreeSet;
use std::path::Path;

use crate::env_diff::EnvMap;

const NIX_SSL_CERT_FILE: &str = "NIX_SSL_CERT_FILE";
const SSL_CERT_FILE: &str = "SSL_CERT_FILE";
/// The variables with which the user chooses the certificates. The first one
/// wins in OpenSSL, so it must not be set over the second.
pub(crate) const CHOSEN_BY: [&str; 2] = [NIX_SSL_CERT_FILE, SSL_CERT_FILE];

const SYSTEM: &str = "/etc/ssl/cert.pem";
const NIXPKGS: &str = "/etc/ssl/certs/ca-certificates.crt";
const NIX_PROFILE: &str = "/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt";

/// Sets `NIX_SSL_CERT_FILE` in `env`, what mise adds to the `caller`'s
/// environment, if programs from nixpkgs would find no certificates. A
/// variable that `[env]` removes stays unset.
pub(crate) fn apply(env: &mut EnvMap, removed: &BTreeSet<String>, caller: &EnvMap) {
    if cfg!(target_os = "macos") && needed(env, removed, caller, |path| path.exists()) {
        env.insert(NIX_SSL_CERT_FILE.into(), SYSTEM.into());
    }
}

fn needed(
    env: &EnvMap,
    removed: &BTreeSet<String>,
    caller: &EnvMap,
    exists: impl Fn(&Path) -> bool,
) -> bool {
    let chosen = |name: &str| {
        env.contains_key(name) || (caller.contains_key(name) && !removed.contains(name))
    };
    !removed.contains(NIX_SSL_CERT_FILE)
        && !CHOSEN_BY.into_iter().any(chosen)
        && exists(Path::new(SYSTEM))
        && ![NIXPKGS, NIX_PROFILE]
            .iter()
            .any(|path| exists(Path::new(path)))
}

/// Takes what [apply] set out of `env` again where a layer above it, such as
/// a task's own variables, chooses the certificates with `SSL_CERT_FILE`.
/// `set` are the variables of that layer.
pub(crate) fn yield_to(set: impl IntoIterator<Item = impl AsRef<str>>, env: &mut EnvMap) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let [mut nix, mut ssl] = [false; 2];
    for name in set {
        nix |= name.as_ref() == NIX_SSL_CERT_FILE;
        ssl |= name.as_ref() == SSL_CERT_FILE;
    }
    if ssl
        && !nix
        && env
            .get(NIX_SSL_CERT_FILE)
            .is_some_and(|path| path == SYSTEM)
        && !crate::env::PRISTINE_ENV.contains_key(NIX_SSL_CERT_FILE)
    {
        env.remove(NIX_SSL_CERT_FILE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn mac(path: &Path) -> bool {
        path == Path::new(SYSTEM)
    }

    #[test]
    fn a_mac_without_nix_needs_the_file() {
        let (none, kept) = (EnvMap::new(), BTreeSet::new());
        assert!(needed(&none, &kept, &none, mac));
        assert!(needed(&map(&[("PATH", "/bin")]), &kept, &none, mac));
        assert!(!needed(&none, &kept, &none, |_| false));
        for found in [NIXPKGS, NIX_PROFILE] {
            let exists = |path: &Path| mac(path) || path == Path::new(found);
            assert!(!needed(&none, &kept, &none, exists));
        }
    }

    #[test]
    fn the_users_choice_wins() {
        let (none, kept) = (EnvMap::new(), BTreeSet::new());
        for name in CHOSEN_BY {
            let own = map(&[(name, "/own.pem")]);
            assert!(!needed(&own, &kept, &none, mac));
            assert!(!needed(&none, &kept, &own, mac));
        }
        // `NIX_SSL_CERT_FILE = false` in `[env]`.
        let removed = BTreeSet::from([NIX_SSL_CERT_FILE.to_string()]);
        assert!(!needed(&none, &removed, &none, mac));
        // Without the caller's file, the programs would find none again.
        let removed = BTreeSet::from(["SSL_CERT_FILE".to_string()]);
        let caller = map(&[("SSL_CERT_FILE", "/own.pem")]);
        assert!(needed(&none, &removed, &caller, mac));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_tasks_own_file_wins() {
        let ours = map(&[(NIX_SSL_CERT_FILE, SYSTEM), ("SSL_CERT_FILE", "/own.pem")]);
        let mut env = ours.clone();
        yield_to([SSL_CERT_FILE, NIX_SSL_CERT_FILE], &mut env);
        assert_eq!(env, ours);
        yield_to([SSL_CERT_FILE], &mut env);
        assert_eq!(env, map(&[("SSL_CERT_FILE", "/own.pem")]));
    }
}
