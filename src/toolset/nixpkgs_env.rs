//! What mise sets for programs from nixpkgs on macOS, which look for files that a Mac without
//! Nix doesn't have: [certificates] and [fonts].
use std::collections::BTreeSet;
use std::path::PathBuf;

use super::flake_layer::FlakeEnv;
use super::{certificates, fonts};
use crate::env_diff::EnvMap;
use mise_util::env::FONTCONFIG_FILE;

/// mise's own values in the environment of one child.
#[derive(Clone, Copy, Debug)]
pub struct Fallbacks([certificates::Fallback; 2]);

impl Fallbacks {
    /// `programs`: whether the child can run programs from nixpkgs. `packages`: all
    /// packages that these have, among which [fonts] looks for Fontconfig.
    pub(crate) fn new(programs: bool, packages: impl Iterator<Item = PathBuf>) -> Self {
        Self([
            certificates::Fallback::new(programs),
            fonts::fallback(packages),
        ])
    }

    /// Sets the variables in the child's complete `env` unless the user chose something there,
    /// and else keeps the child from inheriting them.
    pub fn decide(&mut self, env: &mut EnvMap, removed: &mut BTreeSet<String>) {
        for fallback in &mut self.0 {
            fallback.decide(env, removed);
        }
    }

    /// Takes back what [Self::decide] did, to decide again after another layer.
    /// If that layer is a sandbox that denies variables (`filtered`), what it took out
    /// stays out.
    pub fn retract(&mut self, env: &mut EnvMap, removed: &mut BTreeSet<String>, filtered: bool) {
        for fallback in &mut self.0 {
            fallback.retract(env, removed, filtered);
        }
    }

    /// `env` without mise's own values, to compare what others set.
    pub fn without(&self, env: &EnvMap) -> EnvMap {
        let mut env = env.clone();
        for name in self.supplied() {
            env.remove(name);
        }
        env
    }

    /// Adds to `baseline`, the environment that a mise in the child starts from, what the
    /// programs of the explicit flake shell `shell` need, as far as this set it.
    pub fn pass_on(&self, shell: &FlakeEnv, baseline: &mut EnvMap) {
        if self.supplied().any(|name| name == FONTCONFIG_FILE) {
            fonts::pass_on(shell.packages().into_iter(), baseline);
        }
    }

    fn supplied(&self) -> impl Iterator<Item = &'static str> {
        self.0.iter().filter_map(certificates::Fallback::supplied)
    }

    /// Decides for a `command` that inherits mise's whole environment.
    #[cfg(nix_store)]
    pub(crate) fn apply_to(
        command: &mut std::process::Command,
        packages: impl Iterator<Item = PathBuf>,
    ) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let mut env: EnvMap = crate::env::vars_safe()
            .filter(|(key, _)| !inherited_from_mise(key))
            .collect();
        let mut removed = BTreeSet::new();
        let mut fallbacks = Self::new(true, packages);
        fallbacks.decide(&mut env, &mut removed);
        for name in fallbacks.supplied() {
            command.env(name, &env[name]);
        }
        for key in removed {
            command.env_remove(key);
        }
    }
}

/// Whether `key` is one of the variables and this process got it from another mise.
pub(crate) fn inherited_from_mise(key: &str) -> bool {
    certificates::inherited_from_mise(key) || fonts::inherited_from_mise(key)
}

/// The variables with which the user chooses.
pub(crate) fn chosen_by() -> impl Iterator<Item = &'static str> {
    certificates::CHOSEN_BY.into_iter().chain(fonts::CHOSEN_BY)
}
