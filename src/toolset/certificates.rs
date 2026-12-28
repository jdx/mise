//! Where the programs of nixpkgs find certificate authorities on macOS.
//!
//! OpenSSL from nixpkgs takes `NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`, [NIXPKGS]
//! and [NIX_PROFILE], in this order, and GnuTLS the first and the third. A Mac
//! without Nix has neither file, so Git, curl, Python and others refuse every
//! server. macOS has [SYSTEM], which is what a flake shell gets. It is years old and lacks
//! authorities that websites use now, so with a `nix:` tool they get [NIX_CERTIFICATES], the
//! list of nixpkgs itself, if an install put it there. This only looks for the file.
//!
//! `NIX_SSL_CERT_FILE` is read by programs from nixpkgs only. Others, such as
//! those written in Go, stop using the keychain with `SSL_CERT_FILE`.
//!
//! [Fallback] decides this for one child once its environment is complete, so
//! that no `[env]` directive takes mise's value for the user's. A nested mise
//! finds it in `__MISE_DIFF`, as it does everything mise sets.
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use crate::env;
use crate::env_diff::EnvMap;

use mise_util::env::{
    CERTIFICATES_CHOSEN_BY, MACOS_CERTIFICATES as SYSTEM, NIX_CERTIFICATES, NIX_SSL_CERT_FILE,
    is_own_certificates,
};

/// The variables with which the user chooses the certificates.
pub(crate) const CHOSEN_BY: [&str; 3] = [
    NIX_SSL_CERT_FILE,
    CERTIFICATES_CHOSEN_BY[0],
    CERTIFICATES_CHOSEN_BY[1],
];

const NIXPKGS: &str = "/etc/ssl/certs/ca-certificates.crt";
const NIX_PROFILE: &str = "/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt";

/// Whether programs from nixpkgs find no certificates here, and macOS has some.
pub(crate) fn only_system_file() -> bool {
    cfg!(target_os = "macos") && only_system_file_of(|path| path.exists())
}

fn only_system_file_of(exists: impl Fn(&Path) -> bool) -> bool {
    exists(Path::new(SYSTEM))
        && ![NIXPKGS, NIX_PROFILE]
            .iter()
            .any(|path| exists(Path::new(path)))
}

/// Whose programs a child can run, of those that need mise's certificates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Programs {
    /// `nix:` tools, maybe with a flake shell.
    Tools,
    /// Only those of a flake.
    Flake,
}

/// The file for them, where [only_system_file] is true.
fn file_for(programs: Programs) -> &'static str {
    file_if(programs, NIX_CERTIFICATES.is_file())
}

fn file_if(programs: Programs, installed: bool) -> &'static str {
    match NIX_CERTIFICATES.to_str() {
        Some(file) if installed && programs == Programs::Tools => file,
        _ => SYSTEM,
    }
}

/// Whether a `nix:` tool gets the certificates of nixpkgs, for what depends on it.
pub(crate) fn has_nixpkgs_list() -> bool {
    cfg!(target_os = "macos") && NIX_CERTIFICATES.is_file()
}

/// mise's `NIX_SSL_CERT_FILE` in the environment of one child.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fallback {
    /// The file, if the child needs one.
    file: Option<&'static str>,
    supplied: bool,
    unset: bool,
    /// A sandbox took it out.
    denied: bool,
}

/// What [Fallback::decide] reads besides the child's environment.
struct Inherited<'a> {
    /// The caller chose certificates with this variable, see [is_choice].
    caller_has: &'a dyn Fn(&str) -> bool,
    /// This process got its value from another mise, or from jdix.
    supplied: bool,
    /// The caller has it from jdix.
    jdix: bool,
    /// So the child can run programs of jdix too, which need this file.
    keep: Option<&'static str>,
}

impl Fallback {
    /// `programs`: what the child can run from nixpkgs, if anything.
    pub(crate) fn new(programs: Option<Programs>) -> Self {
        Self {
            file: programs.filter(|_| only_system_file()).map(file_for),
            ..Self::default()
        }
    }

    /// Sets the variable in the child's complete `env` unless the user chose
    /// certificates there, and else keeps the child from inheriting it.
    pub fn decide(&mut self, env: &mut EnvMap, removed: &mut BTreeSet<String>) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let caller = &env::PRISTINE_ENV;
        let ours = caller
            .get(NIX_SSL_CERT_FILE)
            .filter(|value| !is_choice(NIX_SSL_CERT_FILE, value));
        let keep = ours.filter(|_| only_system_file()).map(|value| {
            // jdix names the file of macOS. Another mise may not be in `__MISE_DIFF`.
            let programs = if value == SYSTEM {
                Programs::Flake
            } else {
                Programs::Tools
            };
            file_for(programs)
        });
        self.decide_with(
            env,
            removed,
            Inherited {
                // A value that is no text is in neither map.
                caller_has: &|name| {
                    caller.get(name).is_some_and(|value| is_choice(name, value))
                        || env::var_os(name).is_some_and(|value| value.to_str().is_none())
                },
                supplied: env::var_os(NIX_SSL_CERT_FILE)
                    .is_some_and(|value| is_own_certificates(&value)),
                jdix: ours.is_some(),
                keep,
            },
        );
    }

    fn decide_with(
        &mut self,
        env: &mut EnvMap,
        removed: &mut BTreeSet<String>,
        inherited: Inherited<'_>,
    ) {
        let is_own = |value: &String| is_own_certificates(OsStr::new(value));
        // From jdix by way of the pristine environment, or copied by a sandbox although it was
        // removed. Otherwise `[env]` or a flake chose this file.
        let not_chosen =
            inherited.jdix || (inherited.supplied && removed.contains(NIX_SSL_CERT_FILE));
        if not_chosen && env.get(NIX_SSL_CERT_FILE).is_some_and(is_own) {
            env.remove(NIX_SSL_CERT_FILE);
        }
        // The shell of jdix keeps what jdix chose.
        let file = inherited.keep.or(self.file).filter(|_| !self.denied);
        let chosen = CHOSEN_BY.iter().any(|name| {
            env.contains_key(*name) || ((inherited.caller_has)(name) && !removed.contains(*name))
        });
        if let Some(file) = file
            && !chosen
            && !removed.contains(NIX_SSL_CERT_FILE)
        {
            env.insert(NIX_SSL_CERT_FILE.into(), file.into());
            self.supplied = true;
        } else if inherited.supplied && !env.contains_key(NIX_SSL_CERT_FILE) {
            self.unset = removed.insert(NIX_SSL_CERT_FILE.into());
        }
    }

    /// Takes back what [Self::decide] did, to decide again after another layer.
    /// If that layer is a sandbox that denies variables (`filtered`), what it took out
    /// stays out.
    pub fn retract(&mut self, env: &mut EnvMap, removed: &mut BTreeSet<String>, filtered: bool) {
        // With `unset`, a sandbox can have copied it from mise's environment.
        let kept = (self.supplied || self.unset) && env.remove(NIX_SSL_CERT_FILE).is_some();
        if self.unset {
            removed.remove(NIX_SSL_CERT_FILE);
        }
        *self = Self {
            file: self.file,
            denied: self.denied || (filtered && !kept),
            ..Self::default()
        };
    }

    /// `env` without mise's own value, to compare what others set.
    pub fn without(&self, env: &EnvMap) -> EnvMap {
        let mut env = env.clone();
        if self.supplied {
            env.remove(NIX_SSL_CERT_FILE);
        }
        env
    }

    /// Decides for a `command` that inherits mise's whole environment.
    #[cfg(nix_store)]
    pub(crate) fn apply_to(command: &mut std::process::Command) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let mut env: EnvMap = env::vars_safe()
            .filter(|(key, _)| !inherited_from_mise(key))
            .collect();
        let mut removed = BTreeSet::new();
        let mut fallback = Self::new(Some(Programs::Flake));
        fallback.decide(&mut env, &mut removed);
        if fallback.supplied {
            command.env(NIX_SSL_CERT_FILE, &env[NIX_SSL_CERT_FILE]);
        }
        for key in removed {
            command.env_remove(key);
        }
    }
}

/// Whether the caller's shell chose certificates with this variable. Only mise and jdix
/// set `NIX_SSL_CERT_FILE` to [SYSTEM] or [NIX_CERTIFICATES]; the others never come from them.
fn is_choice(name: &str, value: &str) -> bool {
    name != NIX_SSL_CERT_FILE || !is_own_certificates(OsStr::new(value))
}

/// Whether `key` is the variable and this process got it from another mise: only
/// what mise set is in the process environment and not in the pristine one.
pub(crate) fn inherited_from_mise(key: &str) -> bool {
    cfg!(target_os = "macos")
        && key == NIX_SSL_CERT_FILE
        && !env::PRISTINE_ENV.contains_key(key)
        && env::var_os(key).is_some_and(|value| is_own_certificates(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSL_CERT_FILE: &str = CERTIFICATES_CHOSEN_BY[0];
    const SSL_CERT_DIR: &str = CERTIFICATES_CHOSEN_BY[1];
    const OWN: (&str, &str) = (SSL_CERT_FILE, "/own.pem");
    const OURS: (&str, &str) = (NIX_SSL_CERT_FILE, SYSTEM);
    const EXPLICIT: (&str, &str) = (NIX_SSL_CERT_FILE, "/etc/ssl/cert.pem");

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// On a Mac without Nix, whose shell has the variables `caller`, and mise's
    /// value too if it is `activated`.
    struct Mac {
        caller: &'static [&'static str],
        activated: bool,
        /// In a shell of jdix.
        jdix: bool,
    }

    const PLAIN: Mac = Mac {
        caller: &[],
        activated: false,
        jdix: false,
    };

    impl Mac {
        fn decide(
            &self,
            fallback: &mut Fallback,
            env: &mut EnvMap,
            removed: &mut BTreeSet<String>,
        ) {
            fallback.decide_with(
                env,
                removed,
                Inherited {
                    caller_has: &|name| self.caller.contains(&name),
                    supplied: self.activated,
                    jdix: self.jdix,
                    keep: self.jdix.then_some(SYSTEM),
                },
            );
        }

        fn child(&self, env: &[(&str, &str)], removed: &[&str]) -> (EnvMap, BTreeSet<String>) {
            let (mut env, mut removed) = (map(env), names(removed));
            self.decide(&mut needed(), &mut env, &mut removed);
            (env, removed)
        }
    }

    fn needed() -> Fallback {
        Fallback {
            file: Some(SYSTEM),
            ..Default::default()
        }
    }

    #[test]
    fn a_mac_without_nix_needs_the_file() {
        let has = |files: &'static [&str]| {
            only_system_file_of(move |path| files.iter().any(|file| Path::new(file) == path))
        };
        assert!(has(&[SYSTEM]));
        assert!(!has(&[]));
        assert!(!has(&[SYSTEM, NIXPKGS]));
        assert!(!has(&[SYSTEM, NIX_PROFILE]));
        assert_eq!(PLAIN.child(&[], &[]), (map(&[OURS]), names(&[])));
        let mut env = map(&[]);
        PLAIN.decide(&mut Fallback::default(), &mut env, &mut names(&[]));
        assert_eq!(env, map(&[]));
    }

    #[test]
    fn the_users_choice_wins() {
        for name in CHOSEN_BY {
            let own = [(name, "/own.pem")];
            assert_eq!(PLAIN.child(&own, &[]), (map(&own), names(&[])));
        }
        for caller in [&[NIX_SSL_CERT_FILE], &[SSL_CERT_FILE], &[SSL_CERT_DIR]] as [&[&str]; 3] {
            let mac = Mac {
                caller,
                activated: false,
                jdix: false,
            };
            assert_eq!(mac.child(&[], &[]), (map(&[]), names(&[])));
            if caller == [SSL_CERT_FILE] {
                // Without the caller's file the programs would find none again.
                let removed = [SSL_CERT_FILE];
                assert_eq!(mac.child(&[], &removed), (map(&[OURS]), names(&removed)));
            }
        }
        // `NIX_SSL_CERT_FILE = false` in `[env]`.
        let removed = [NIX_SSL_CERT_FILE];
        assert_eq!(PLAIN.child(&[], &removed), (map(&[]), names(&removed)));
        // The path of macOS, but from the user.
        let explicit = [EXPLICIT, OWN];
        assert_eq!(PLAIN.child(&explicit, &[]), (map(&explicit), names(&[])));
    }

    #[test]
    fn the_file_of_macos_is_a_choice_in_other_variables() {
        assert!(!is_choice(NIX_SSL_CERT_FILE, SYSTEM));
        assert!(is_choice(NIX_SSL_CERT_FILE, "/own.pem"));
        assert!(is_choice(SSL_CERT_FILE, SYSTEM));
        assert!(is_choice(SSL_CERT_DIR, SYSTEM));
    }

    #[test]
    fn nix_tools_use_the_list_of_nixpkgs_once_it_is_there() {
        let list = NIX_CERTIFICATES.to_str().unwrap();
        assert_eq!(file_if(Programs::Tools, true), list);
        assert_eq!(file_if(Programs::Tools, false), SYSTEM);
        assert_eq!(file_if(Programs::Flake, true), SYSTEM);
        assert!(!is_choice(NIX_SSL_CERT_FILE, list));
        let ours = (NIX_SSL_CERT_FILE, list);
        let decide = |mac: &Mac, env: &[(&str, &str)], removed: &[&str]| {
            let (mut env, mut removed) = (map(env), names(removed));
            let mut fallback = Fallback {
                file: Some(list),
                ..Default::default()
            };
            mac.decide(&mut fallback, &mut env, &mut removed);
            (env, removed)
        };
        let activated = Mac {
            activated: true,
            ..PLAIN
        };
        for mac in [&PLAIN, &activated] {
            assert_eq!(decide(mac, &[], &[]), (map(&[ours]), names(&[])));
            // Chosen in `[env]`: another file, the one of macOS, or none.
            for own in [(NIX_SSL_CERT_FILE, "/own.pem"), OURS, OWN] {
                assert_eq!(decide(mac, &[own], &[]).0, map(&[own]));
            }
            let removed = [NIX_SSL_CERT_FILE];
            assert_eq!(decide(mac, &[], &removed), (map(&[]), names(&removed)));
        }
        // Chosen in the shell.
        for caller in [&[NIX_SSL_CERT_FILE], &[SSL_CERT_FILE], &[SSL_CERT_DIR]] as [&[&str]; 3] {
            let mac = Mac { caller, ..PLAIN };
            assert_eq!(decide(&mac, &[], &[]), (map(&[]), names(&[])));
        }
        // In a shell of jdix, the choice of jdix.
        let jdix = Mac {
            jdix: true,
            ..activated
        };
        assert_eq!(decide(&jdix, &[OURS], &[]).0, map(&[OURS]));
    }

    #[test]
    fn a_child_does_not_inherit_what_it_overrides() {
        let mac = Mac {
            caller: &[],
            activated: true,
            jdix: false,
        };
        let removed = names(&[NIX_SSL_CERT_FILE]);
        assert_eq!(mac.child(&[OWN], &[]), (map(&[OWN]), removed));
        assert_eq!(mac.child(&[], &[]), (map(&[OURS]), names(&[])));
        assert_eq!(
            mac.child(&[OWN, EXPLICIT], &[]),
            (map(&[OWN, EXPLICIT]), names(&[]))
        );
    }

    #[test]
    fn the_same_file_from_the_project_is_a_choice() {
        // With and without programs from nixpkgs, in a plain and in an activated shell.
        for (applies, activated) in [(false, false), (false, true), (true, false), (true, true)] {
            let mac = Mac { activated, ..PLAIN };
            let (mut env, mut removed) = (map(&[OURS, OWN]), names(&[]));
            let mut fallback = Fallback {
                file: applies.then_some(SYSTEM),
                ..Default::default()
            };
            mac.decide(&mut fallback, &mut env, &mut removed);
            assert_eq!((env, removed), (map(&[OURS, OWN]), names(&[])));
            // Also when `SSL_CERT_FILE` comes later, from a secret.
            let secret = |env: &mut EnvMap, _: &mut BTreeSet<String>| env.extend(map(&[OWN]));
            let (env, removed) = again(&mac, &[OURS], false, secret);
            assert_eq!((env, removed), (map(&[OURS, OWN]), names(&[])));
        }
    }

    #[test]
    fn what_jdix_set_is_no_choice() {
        let child = |env: &[(&str, &str)]| {
            let (mut env, mut removed) = (map(env), names(&[]));
            let inherited = Inherited {
                caller_has: &|_| false,
                supplied: true,
                jdix: true,
                keep: Some(SYSTEM),
            };
            // No tool of mise is from nixpkgs.
            Fallback::default().decide_with(&mut env, &mut removed, inherited);
            (env, removed)
        };
        assert_eq!(child(&[OURS]), (map(&[OURS]), names(&[])));
        let removed = names(&[NIX_SSL_CERT_FILE]);
        assert_eq!(child(&[OURS, OWN]), (map(&[OWN]), removed));
    }

    /// Decides, lets `layer` change the environment, and decides again.
    fn again(
        mac: &Mac,
        env: &[(&str, &str)],
        filtered: bool,
        layer: impl Fn(&mut EnvMap, &mut BTreeSet<String>),
    ) -> (EnvMap, BTreeSet<String>) {
        let (mut env, mut removed, mut fallback) = (map(env), names(&[]), needed());
        mac.decide(&mut fallback, &mut env, &mut removed);
        if filtered {
            env.clear();
        }
        fallback.retract(&mut env, &mut removed, filtered);
        layer(&mut env, &mut removed);
        mac.decide(&mut fallback, &mut env, &mut removed);
        (env, removed)
    }

    #[test]
    fn a_later_layer_decides_too() {
        let nothing = |_: &mut EnvMap, _: &mut BTreeSet<String>| {};
        let secret = |env: &mut EnvMap, _: &mut BTreeSet<String>| {
            env.extend(map(&[OWN]));
        };
        for activated in [false, true] {
            let mac = Mac {
                caller: &[],
                activated,
                jdix: false,
            };
            assert_eq!(again(&mac, &[], false, nothing).0, map(&[OURS]));
            let (env, removed) = again(&mac, &[], false, secret);
            assert_eq!(env, map(&[OWN]));
            assert_eq!(removed.contains(NIX_SSL_CERT_FILE), activated);
            // The layer takes the user's file away.
            let (env, removed) = again(&mac, &[OWN], false, |env, _| {
                env.remove(SSL_CERT_FILE);
            });
            assert_eq!((env, removed), (map(&[OURS]), names(&[])));
        }
        // A sandbox that denies the variable keeps it out.
        assert_eq!(again(&PLAIN, &[], true, nothing).0, map(&[]));
        assert_eq!(again(&PLAIN, &[OWN], true, nothing).0, map(&[]));
        let jdix = Mac {
            jdix: true,
            activated: true,
            ..PLAIN
        };
        assert_eq!(again(&jdix, &[OURS], true, nothing).0, map(&[]));
        assert_eq!(again(&jdix, &[OURS], false, nothing).0, map(&[OURS]));
    }
}
