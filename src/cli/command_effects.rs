//! What each mise command does to the world.
//!
//! mise's usage spec is derived from clap, and clap has no way to express this,
//! so the classification lives here and is applied in [`crate::cli::usage`].
//! Keeping it in one table is deliberate: a safety classification is much easier
//! to review as a single list than as annotations scattered over sixty files.
//!
//! The three values are defined by the usage spec:
//!
//! - `read` — only inspects state; running it twice is the same as running it
//!   once, and not running it changes nothing.
//! - `write` — creates or modifies state, but removes nothing the user cannot
//!   recreate.
//! - `destructive` — removes something the user installed or configured, where
//!   getting it back means redoing work. Deserves a confirmation prompt.
//!
//! **Installing a declared tool version is not an effect.** Almost anything
//! that resolves a toolset — `env`, `activate`, `exec`, `hook-env` — may
//! install a version the config already asks for. That is mise doing its job:
//! it is idempotent, mise recreates it on demand, and it changes nothing the
//! user authored. Counting it would make nearly every command `write` and
//! leave the field with no signal at all. What counts is a change to something
//! the user manages — their config, their files, their installed toolset as a
//! deliberate act. `install` and `use` are `write` because installing is the
//! point, not a precondition.
//!
//! The same reasoning covers the cache: `cache clear` is `write` rather than
//! `destructive` because mise refills it without the user doing anything.
//!
//! **An unlisted command means "unknown", not "safe".** Consumers treat the
//! absence of a value as "ask", so leaving a command out is the conservative
//! choice and mislabeling one `read` is the dangerous one. Commands that run
//! user-supplied code have no fixed effect at all and are listed in
//! [`UNCLASSIFIED`] with the reason.

use std::collections::HashMap;

use usage::SpecCommandEffect::{self, Destructive, Read, Write};

/// Commands whose effect is fixed, keyed by their full path under `mise`.
pub(super) const EFFECTS: &[(&str, SpecCommandEffect)] = &[
    // Root-only helper: `mise install --system` streams a prepared tool
    // archive into it through sudo and it replaces files under the system
    // installs directory.
    ("__publish-system-install", Destructive),
    // Run by a shim or `mise x` for a global `auto_update` tool: the same
    // upgrade `mise upgrade <tool>` performs.
    ("__tool-update", Write),
    ("activate", Read),
    // Sends tool names and versions to OSV.dev; changes nothing.
    ("audit", Read),
    ("backends", Read),
    ("backends ls", Read),
    // Rewrites lock entries and reinstalls the same versions from another
    // backend, like `upgrade`; nothing is left uninstalled.
    ("backends switch", Write),
    ("bin-paths", Read),
    ("bootstrap", Destructive),
    ("bootstrap __account-tools-plan", Destructive),
    ("bootstrap __apply-account-plan", Destructive),
    ("bootstrap __apply-firewall-plan", Destructive),
    ("bootstrap __apply-service-plan", Destructive),
    ("bootstrap __apply-system-plan", Destructive),
    // Applies one bootstrap part as the account a root bootstrap acts for.
    ("bootstrap __as-user", Destructive),
    ("bootstrap __inspect-firewall-plan", Read),
    ("bootstrap __inspect-system-files", Read),
    ("bootstrap __install-command-line-tools", Write),
    ("bootstrap __read-authorized-keys", Read),
    // Creates a key that is missing; replaces and deletes nothing.
    ("bootstrap __ssh-hardware-key", Write),
    ("bootstrap accounts", Read),
    ("bootstrap accounts apply", Destructive),
    ("bootstrap accounts status", Read),
    ("bootstrap config-roots", Read),
    ("bootstrap compose", Read),
    ("bootstrap compose apply", Destructive),
    ("bootstrap compose status", Read),
    ("bootstrap dotfiles", Read),
    ("bootstrap files", Read),
    ("bootstrap files apply", Destructive),
    ("bootstrap files status", Read),
    ("bootstrap firewall", Read),
    ("bootstrap firewall apply", Destructive),
    ("bootstrap firewall status", Read),
    ("bootstrap services", Read),
    ("bootstrap services apply", Destructive),
    ("bootstrap services remove", Destructive),
    ("bootstrap services status", Read),
    ("bootstrap ssh", Read),
    // Listens on a socket in ~/.ssh and signs with the keys there.
    ("bootstrap ssh agent", Write),
    ("bootstrap ssh apply", Destructive),
    ("bootstrap ssh status", Read),
    // Hidden compatibility spellings of the nested macos/linux subcommands.
    ("bootstrap launchd", Read),
    ("bootstrap launchd apply", Write),
    ("bootstrap launchd status", Read),
    ("bootstrap macos-defaults", Read),
    ("bootstrap macos-defaults apply", Write),
    ("bootstrap macos-defaults status", Read),
    ("bootstrap systemd", Read),
    ("bootstrap systemd apply", Write),
    ("bootstrap systemd status", Read),
    ("bootstrap dotfiles add", Write),
    // Removes `mode = "absent"` targets, `--prune` orphans and empty
    // `remove_empty` templates, and can replace modified copies.
    ("bootstrap dotfiles apply", Destructive),
    ("bootstrap dotfiles conflicts", Read),
    ("bootstrap dotfiles diff", Read),
    ("bootstrap dotfiles edit", Write),
    ("bootstrap dotfiles exclude", Write),
    ("bootstrap dotfiles files", Read),
    ("bootstrap dotfiles history", Read),
    ("bootstrap dotfiles history describe", Write),
    ("bootstrap dotfiles history diff", Read),
    ("bootstrap dotfiles history ls", Read),
    ("bootstrap dotfiles history purge", Destructive),
    ("bootstrap dotfiles history show", Read),
    ("bootstrap dotfiles include", Write),
    ("bootstrap dotfiles notify", Write),
    ("bootstrap dotfiles origin", Destructive),
    ("bootstrap dotfiles origin set", Write),
    ("bootstrap dotfiles paths", Read),
    ("bootstrap dotfiles pull", Destructive),
    ("bootstrap dotfiles rollback", Destructive),
    ("bootstrap dotfiles recover", Destructive),
    ("bootstrap dotfiles save", Write),
    ("bootstrap dotfiles status", Read),
    ("bootstrap dotfiles sync", Write),
    ("bootstrap dotfiles track", Write),
    ("bootstrap dotfiles unapply", Destructive),
    ("bootstrap dotfiles undo", Destructive),
    ("bootstrap dotfiles untrack", Write),
    ("bootstrap dotfiles watch", Write),
    ("bootstrap linux", Read),
    ("bootstrap linux systemd-units", Read),
    ("bootstrap linux systemd-units apply", Write),
    ("bootstrap linux systemd-units status", Read),
    ("bootstrap macos", Read),
    ("bootstrap macos command-line-tools", Read),
    ("bootstrap macos command-line-tools apply", Write),
    ("bootstrap macos command-line-tools status", Read),
    ("bootstrap macos defaults", Read),
    ("bootstrap macos defaults apply", Write),
    ("bootstrap macos defaults status", Read),
    ("bootstrap macos launchd-agents", Read),
    ("bootstrap macos launchd-agents apply", Write),
    ("bootstrap macos launchd-agents status", Read),
    ("bootstrap macos launchd-daemons", Read),
    ("bootstrap macos launchd-daemons apply", Write),
    ("bootstrap macos launchd-daemons status", Read),
    ("bootstrap mise-shell-activate", Read),
    ("bootstrap mise-shell-activate apply", Write),
    ("bootstrap mise-shell-activate status", Read),
    // Grants one peer read access or sends a snapshot.
    ("bootstrap offer", Write),
    ("bootstrap packages", Read),
    ("bootstrap packages apply", Destructive),
    ("bootstrap packages export", Read),
    ("bootstrap packages import", Write),
    ("bootstrap packages outdated", Read),
    // Uninstalls system packages that are no longer declared.
    ("bootstrap packages prune", Destructive),
    ("bootstrap packages status", Read),
    ("bootstrap packages upgrade", Write),
    ("bootstrap packages use", Write),
    ("bootstrap packages where", Read),
    ("bootstrap plan", Read),
    ("bootstrap plugins", Read),
    ("bootstrap plugins apply", Write),
    ("bootstrap plugins status", Read),
    ("bootstrap pull", Read),
    // Installs a root service that applies a repository's bootstrap on a timer.
    ("bootstrap pull install", Destructive),
    ("bootstrap pull key", Write),
    // Applies a pinned repository's bootstrap, hooks and tasks as root.
    ("bootstrap pull run", Destructive),
    ("bootstrap pull status", Read),
    // Removes the service, and with --purge its state and checkout.
    ("bootstrap pull uninstall", Destructive),
    // Runs the configured bootstrap, including destructive resource states and
    // arbitrary project hooks/tasks, on another machine.
    ("bootstrap remote", Destructive),
    // connects and plans in a staging directory it removes; changes nothing on the host
    ("bootstrap remote status", Read),
    ("bootstrap repos", Read),
    ("bootstrap repos apply", Write),
    ("bootstrap repos status", Read),
    ("bootstrap repos update", Write),
    ("bootstrap secrets", Read),
    ("bootstrap secrets status", Read),
    ("bootstrap settings", Read),
    // Runs bootstrap settings plugins' SettingsWrite hooks.
    ("bootstrap settings apply", Write),
    ("bootstrap settings status", Read),
    // Applies the received project with the same effects as bootstrap.
    ("bootstrap setup", Destructive),
    ("bootstrap status", Read),
    ("bootstrap unapply", Destructive),
    // Changes the current user's login shell.
    ("bootstrap user", Read),
    ("bootstrap user apply", Write),
    ("bootstrap user status", Read),
    ("cache", Read),
    // The cache is regenerated automatically, so clearing it costs the user
    // nothing but time — `write` rather than `destructive`.
    ("cache clear", Write),
    ("cache path", Read),
    ("cache prune", Write),
    ("cache task", Read),
    ("completion", Read),
    ("config", Read),
    ("config explain", Read),
    ("config get", Read),
    ("config ls", Read),
    ("config set", Write),
    ("config unset", Write),
    ("current", Read),
    ("deactivate", Read),
    ("daemons", Read),
    ("daemons register", Write),
    ("daemons ls", Read),
    ("daemons providers", Read),
    ("daemons providers ls", Read),
    // Deletes the state and database data of projects that no longer exist.
    ("daemons prune", Destructive),
    ("daemons status", Read),
    ("daemons urls", Read),
    // Bare `mise deps` defaults to `deps install` and runs install steps.
    ("deps", Write),
    ("deps add", Write),
    ("deps install", Write),
    ("deps remove", Destructive),
    ("deps upgrade", Write),
    ("direnv", Read),
    ("direnv activate", Read),
    // Writing the file *is* the command — `File::create` under MISE_TMP_DIR.
    // The temp location does not make it a read: unlike `env`, where an
    // install is incidental to printing, producing a file is the whole job.
    ("direnv envrc", Write),
    ("doctor", Read),
    ("doctor path", Read),
    ("dotfiles", Read),
    ("dotfiles add", Write),
    // Same as `bootstrap dotfiles apply`: it can delete and replace files.
    ("dotfiles apply", Destructive),
    ("dotfiles conflicts", Read),
    ("dotfiles diff", Read),
    ("dotfiles edit", Write),
    ("dotfiles exclude", Write),
    ("dotfiles files", Read),
    ("dotfiles history", Read),
    ("dotfiles history describe", Write),
    ("dotfiles history diff", Read),
    ("dotfiles history ls", Read),
    ("dotfiles history purge", Destructive),
    ("dotfiles history show", Read),
    ("dotfiles include", Write),
    ("dotfiles notify", Write),
    ("dotfiles origin", Destructive),
    ("dotfiles origin set", Write),
    ("dotfiles paths", Read),
    ("dotfiles pull", Destructive),
    ("dotfiles recover", Destructive),
    ("dotfiles rollback", Destructive),
    ("dotfiles save", Write),
    ("dotfiles status", Read),
    ("dotfiles sync", Write),
    ("dotfiles track", Write),
    ("dotfiles unapply", Destructive),
    ("dotfiles undo", Destructive),
    ("dotfiles untrack", Write),
    ("dotfiles watch", Write),
    // Without a terminal, or with --yes, it writes a starter template; --force
    // lets that template replace an existing config.
    ("edit", Destructive),
    ("env", Read),
    ("fmt", Write),
    ("generate", Read),
    // Deprecated spelling of `generate install-script`.
    ("generate bootstrap", Write),
    // Runs `mise edit`, so --force can replace an existing config the same way.
    ("generate config", Destructive),
    ("generate devcontainer", Write),
    ("generate git-pre-commit", Write),
    ("generate github-action", Write),
    ("generate install-script", Write),
    ("generate task-docs", Write),
    ("generate task-stubs", Write),
    ("generate tool-stub", Write),
    ("github", Read),
    ("github token", Read),
    // Writes the global config after setting the version.
    ("global", Write),
    ("hook-env", Read),
    // Unlike `env` or `activate`, this installs a tool that no config asked
    // for: with not_found_auto_install set it resolves an unknown command name
    // against the registry and installs it. That is a new tool on disk from a
    // typo, not a declared version being realized.
    ("hook-not-found", Write),
    // Removes the mise CLI and every tool, plugin and cache it owns.
    ("implode", Destructive),
    ("install", Write),
    // Deletes the contents of a non-empty destination after a confirmation,
    // which can be any files the user put there.
    ("install-into", Destructive),
    ("installs", Read),
    ("installs ls", Read),
    ("installs migrate", Write),
    ("installs select", Write),
    ("latest", Read),
    ("link", Write),
    ("lock", Write),
    ("local", Write),
    ("ls", Read),
    ("ls-remote", Read),
    ("lsp", Read),
    ("nix", Read),
    ("nix lock", Write),
    ("nix store", Read),
    // Forgets one cached flake receipt so the next run substitutes a fresh one.
    ("nix store forget-receipt", Write),
    // Deletes unreferenced store objects; reinstalling downloads them again.
    ("nix store gc", Destructive),
    // Moves a damaged object out of the store; the installs that link it
    // need a reinstall.
    ("nix store repair", Destructive),
    ("nix update", Write),
    ("oci", Read),
    ("oci build", Write),
    ("oci push", Write),
    ("outdated", Read),
    ("packages", Read),
    ("packages add", Write),
    ("packages ls", Read),
    ("packages remove", Destructive),
    ("packages upgrade", Write),
    ("packages why", Read),
    ("packslip", Read),
    ("packslip forget", Write),
    ("packslip pins", Read),
    ("patrons", Read),
    ("plugins", Read),
    ("plugins install", Write),
    ("plugins link", Write),
    ("plugins ls", Read),
    ("plugins ls-remote", Read),
    ("plugins uninstall", Destructive),
    ("plugins update", Write),
    ("prune", Destructive),
    ("registry", Read),
    ("reshim", Write),
    ("sbom", Read),
    ("search", Read),
    ("secrets", Read),
    ("secrets ls", Read),
    ("self-update", Write),
    ("set", Write),
    // Bare `mise settings` lists, but `mise settings foo bar` and
    // `mise settings foo=bar` both route to `settings set` and write config.
    //
    // usage 4 can raise an effect from an argument being *present*, which
    // covers the two-argument form — but not `foo=bar`, where the trigger is
    // the value of `[SETTING]` rather than whether `[VALUE]` was given. Since
    // one of the two writing forms cannot be expressed, the command keeps
    // `write` as its floor: labelling it `read` would report `read` for
    // `mise settings foo=bar`, which is the dangerous direction.
    ("settings", Write),
    ("settings add", Write),
    ("settings get", Read),
    ("settings ls", Read),
    ("settings set", Write),
    ("settings unset", Write),
    // Emits shell code; the session change is ephemeral, and installing the
    // requested version is the same incidental install as `env` or `activate`.
    ("shell", Read),
    ("shell-alias", Read),
    ("shell-alias get", Read),
    ("shell-alias ls", Read),
    ("shell-alias set", Write),
    ("shell-alias unset", Write),
    ("skills", Read),
    ("skills add", Write),
    ("skills ls", Read),
    ("skills remove", Write),
    ("skills sync", Write),
    ("skills upgrade", Write),
    ("sponsors", Read),
    ("status", Read),
    ("sync", Read),
    ("sync node", Write),
    ("sync python", Write),
    ("sync ruby", Write),
    ("tasks", Read),
    ("tasks add", Write),
    ("tasks deps", Read),
    ("tasks edit", Write),
    ("tasks explain", Read),
    ("tasks graph", Read),
    ("tasks history", Read),
    ("tasks info", Read),
    ("tasks log", Read),
    ("tasks ls", Read),
    ("tasks plan", Read),
    ("tasks rm", Destructive),
    ("tasks set", Write),
    ("tasks validate", Read),
    ("token", Read),
    ("token forgejo", Read),
    ("token github", Read),
    ("token gitlab", Read),
    ("tool", Read),
    ("tool-alias", Read),
    ("tool-alias get", Read),
    ("tool-alias ls", Read),
    ("tool-alias set", Write),
    ("tool-alias unset", Write),
    ("trust", Write),
    ("uninstall", Destructive),
    ("unset", Write),
    ("untrust", Write),
    ("unuse", Destructive),
    ("upgrade", Write),
    ("usage", Read),
    ("vars", Write),
    ("vars ls", Read),
    ("vars prompt", Write),
    ("vars unset", Write),
    ("use", Write),
    ("version", Read),
    ("where", Read),
    ("which", Read),
];

/// Commands that only exist in some builds, so they must only be classified
/// where they exist — otherwise the stale-entry test below fails there.
///
/// `bootstrap packages brew` is `#[cfg(unix)]`; `render-help` is
/// `#[cfg(debug_assertions)]`; the `nix store` system store commands exist
/// on Linux and macOS.
pub(super) const PLATFORM_EFFECTS: &[(&str, SpecCommandEffect)] = &[
    #[cfg(unix)]
    ("bootstrap packages brew", Read),
    #[cfg(unix)]
    ("bootstrap packages brew tap", Write),
    #[cfg(unix)]
    ("bootstrap packages brew untap", Write),
    #[cfg(debug_assertions)]
    ("render-help", Write),
    #[cfg(nix_platform)]
    ("nix store setup", Write),
    #[cfg(nix_platform)]
    ("nix store status", Read),
    #[cfg(nix_platform)]
    ("nix store teardown", Destructive),
];

/// Commands with no fixed effect, and why.
///
/// These run code the user supplies — a task, a tool, a shell — so their effect
/// is whatever that code does. Labeling them would be a lie in whichever
/// direction it was labeled, and `read` in particular would be dangerous.
// Only the coverage test reads this; it exists so the reason a command is
// left unclassified lives next to the decision rather than in a commit message.
#[cfg(test)]
pub(crate) const UNCLASSIFIED: &[(&str, &str)] = &[
    ("daemons logs", "can clear stored logs with --clear"),
    ("daemons start", "starts user-defined daemons"),
    ("daemons restart", "restarts user-defined daemons"),
    ("daemons stop", "runs daemon stop hooks"),
    ("daemons tui", "interactively manages daemons"),
    ("daemons __init", "initializes daemon data"),
    (
        "daemons providers start",
        "installs tools and starts shared servers",
    ),
    ("daemons providers stop", "stops shared servers"),
    ("daemons providers restart", "restarts shared servers"),
    (
        "daemons __provider-exec",
        "executes a generated provider command",
    ),
    ("daemons __resource", "provisions a shared service resource"),
    (
        "daemons __container",
        "runs a container daemon's runtime until it is stopped",
    ),
    ("asdf", "proxies whatever asdf command a plugin invoked"),
    ("bootstrap health", "runs user-defined health checks"),
    ("bootstrap __run-hook", "runs a user-defined bootstrap hook"),
    (
        "bootstrap dotfiles capture",
        "runs an arbitrary command while recording file history",
    ),
    (
        "dotfiles capture",
        "runs an arbitrary command while recording file history",
    ),
    (
        "bootstrap repos exec",
        "runs an arbitrary command in each repo",
    ),
    (
        "bootstrap __service-exec",
        "runs the command a user service declares",
    ),
    (
        "bootstrap remote exec",
        "runs an arbitrary command on remote hosts",
    ),
    ("direnv exec", "runs an arbitrary command"),
    ("doctor project", "runs project-defined diagnostic commands"),
    ("en", "starts an interactive shell"),
    ("bootstrap compose run", "runs an arbitrary Compose command"),
    ("exec", "runs an arbitrary command"),
    (
        "nix eval",
        "can run approved generator derivations with --build-import on Linux",
    ),
    (
        "nix dev",
        "runs an arbitrary command in a flake development shell",
    ),
    (
        "nix build",
        "can build missing packages in a sandbox unless --no-build",
    ),
    ("nix run", "runs an application selected by a flake"),
    ("mcp", "serves tools that run tasks on request"),
    ("oci run", "runs an arbitrary command in a container"),
    ("run", "runs project tasks"),
    ("ssh", "runs an arbitrary command on a remote host"),
    ("tasks run", "runs project tasks"),
    ("test-tool", "installs and executes a tool"),
    ("tool-stub", "executes the tool a stub points at"),
    ("watch", "runs project tasks on change"),
];

/// Annotate every command in the spec that has a declared effect.
pub(super) fn apply(spec: &mut usage::Spec) {
    let effects: HashMap<&str, SpecCommandEffect> =
        EFFECTS.iter().chain(PLATFORM_EFFECTS).copied().collect();
    annotate(&mut spec.cmd, &mut vec![], &effects);
}

fn annotate(
    cmd: &mut usage::SpecCommand,
    path: &mut Vec<String>,
    effects: &HashMap<&str, SpecCommandEffect>,
) {
    for (name, sub) in cmd.subcommands.iter_mut() {
        path.push(name.clone());
        if let Some(effect) = effects.get(path.join(" ").as_str()) {
            sub.effect = Some(*effect);
        }
        annotate(sub, path, effects);
        path.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Every command in the tree, hidden ones included: a hidden command is
    /// still runnable, and `bootstrap launchd`/`systemd`/`macos-defaults` are
    /// hidden compatibility spellings of commands that change system state.
    fn all_commands() -> Vec<String> {
        let spec: usage::Spec = crate::cli::Cli::to_kdl()
            .parse()
            .expect("generated mise usage spec");
        let mut out = vec![];
        collect(&spec.cmd, &mut vec![], &mut out);
        out
    }

    fn collect(cmd: &usage::SpecCommand, path: &mut Vec<String>, out: &mut Vec<String>) {
        for (name, sub) in &cmd.subcommands {
            path.push(name.clone());
            out.push(path.join(" "));
            collect(sub, path, out);
            path.pop();
        }
    }

    /// The tables are only worth having if they reach the spec. Everything
    /// else here checks the tables against the CLI; this checks that `apply`
    /// actually transfers them.
    #[test]
    fn apply_annotates_the_spec() {
        let mut spec: usage::Spec = crate::cli::Cli::to_kdl()
            .parse()
            .expect("generated mise usage spec");
        apply(&mut spec);

        let cmd = |name: &str| {
            spec.cmd
                .subcommands
                .get(name)
                .unwrap_or_else(|| panic!("no `mise {name}`"))
        };
        assert_eq!(cmd("uninstall").effect, Some(Destructive));
        assert_eq!(cmd("ls").effect, Some(Read));
        assert_eq!(cmd("use").effect, Some(Write));
        assert_eq!(cmd("nix").subcommands["build"].effect, None);
        // Nested commands are reached too.
        assert_eq!(
            cmd("plugins").subcommands["uninstall"].effect,
            Some(Destructive)
        );
        assert_eq!(
            cmd("bootstrap").subcommands["packages"].subcommands["apply"].effect,
            Some(Destructive)
        );
        // Anything in UNCLASSIFIED must be left unset, not defaulted.
        assert_eq!(cmd("run").effect, None);
        assert_eq!(cmd("exec").effect, None);
        assert_eq!(cmd("nix").subcommands["dev"].effect, None);
        assert_eq!(cmd("nix").subcommands["run"].effect, None);
    }

    /// A flag can raise what its command does, and these tables cannot say so: `annotate` walks
    /// commands. `mise completion` only reads, and `--install` writes a file — so the flag carries
    /// the effect itself, declared on the field. Asserted here so a later edit cannot quietly
    /// leave `--install` reading as safe.
    #[test]
    fn installing_a_completion_script_is_a_write() {
        let completion = crate::cli::Cli::spec()
            .root
            .subcommands
            .iter()
            .find(|command| command.cmd.name == "completion")
            .expect("completion");
        let flag = |name: &str| {
            completion
                .flags()
                .find(|f| f.flag().name() == name)
                .unwrap_or_else(|| panic!("`mise completion` has no --{name}"))
        };
        assert_eq!(
            flag("install").effect(),
            Some(usage_rs::spec::Effect::Write)
        );
        // `--force` only widens which file an install may replace, so it writes for that reason
        // rather than one of its own.
        assert_eq!(flag("force").effect(), Some(usage_rs::spec::Effect::Write));
        // And a flag that changes only what is printed stays unset.
        assert_eq!(flag("include-bash-completion-lib").effect(), None);
    }

    /// Adding a command without deciding what it does to the world is the
    /// failure mode this whole table exists to prevent, so make it a test
    /// failure rather than a silently missing annotation.
    #[test]
    fn every_visible_command_is_classified() {
        let classified: HashSet<&str> = EFFECTS
            .iter()
            .chain(PLATFORM_EFFECTS)
            .map(|(name, _)| *name)
            .chain(UNCLASSIFIED.iter().map(|(name, _)| *name))
            .collect();

        let missing: Vec<String> = all_commands()
            .into_iter()
            .filter(|cmd| !classified.contains(cmd.as_str()))
            .collect();

        assert!(
            missing.is_empty(),
            "these commands have no entry in EFFECTS or UNCLASSIFIED \
             (src/cli/command_effects.rs) — decide whether each is read, write, \
             destructive, or genuinely unclassifiable:\n  {}",
            missing.join("\n  ")
        );
    }

    /// Catches entries left behind by a renamed or removed command.
    #[test]
    fn no_classification_refers_to_a_missing_command() {
        let present: HashSet<String> = all_commands().into_iter().collect();
        let stale: Vec<&str> = EFFECTS
            .iter()
            .chain(PLATFORM_EFFECTS)
            .map(|(name, _)| *name)
            .chain(UNCLASSIFIED.iter().map(|(name, _)| *name))
            .filter(|name| !present.contains(*name))
            .collect();

        assert!(
            stale.is_empty(),
            "these entries in src/cli/command_effects.rs no longer match a \
             command:\n  {}",
            stale.join("\n  ")
        );
    }

    #[test]
    fn classifications_are_not_duplicated() {
        let mut seen = HashSet::new();
        for (name, _) in EFFECTS
            .iter()
            .chain(PLATFORM_EFFECTS)
            .map(|(n, e)| (*n, Some(*e)))
            .chain(
                UNCLASSIFIED
                    .iter()
                    .map(|(n, _)| (*n, None::<SpecCommandEffect>)),
            )
        {
            assert!(seen.insert(name), "{name} is classified twice");
        }
    }
}
