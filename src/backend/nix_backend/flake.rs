//! Explicit resolution of a local flake. The project is its own source of
//! truth. Only verified external inputs go into the shared cache.
mod advice;
mod asked;
mod build;
mod build_output;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod builder_fixture;
mod cache;
pub(crate) mod develop;
mod evaluations;
mod fetches;
mod generation;
mod git_source;
#[cfg(target_os = "linux")]
mod imports;
mod inputs;
mod lock;
mod output;
pub(super) use output::builds::{clean as clean_local_builds, collect_local_builds};
mod project;
mod revision;
mod run;
mod runtime;
mod sandbox;
pub(super) use runtime::check_no_markers;
mod separate;
mod shallow;
#[cfg(test)]
mod test_dir;
mod turns;

pub use super::status::share_terminal;
pub(super) use build_output::visible;
pub use sandbox::problem as sandbox_problem;

pub use super::certificates::update as update_certificates;
pub(super) use build::keep_tool;
pub(super) use build::tool::{Package, build as build_tool};
pub use build::{
    BuildOptions, build, clean_builds, keep_build, link_location, local_builds_enabled,
};
pub use develop::{
    DevelopOptions, FlakeLayer, GoApprovals, Inputs, Prepare, Record, develop,
    forget_command_layers, forget_selected_command_layers, last_command_layer, last_layer,
    prepare_layer,
};
pub(crate) use develop::{activate, watched_by};
pub(super) use lock::shown;
pub use lock::{InputChange, LockMode, LockRequest, LockedAt, Relock, lock, relock};
#[cfg(target_os = "linux")]
pub use run::cleanup::maybe_reap_workers;
pub use run::run;
pub(in crate::backend::nix_backend) use runtime::system_store;
pub use runtime::{
    close_system_store, forget_lost_receipts, forget_receipt, forget_system_receipts,
    reopen_system_store, system_store_closed,
};
pub(crate) use separate::can_warn;

pub(super) fn fetch_pinned(lock: &str) -> Result<jdix_nix_build::FetchedSources> {
    let root = dirs::CACHE.join("nix-inputs");
    ensure!(root.is_absolute(), "expected an absolute Nix input cache");
    let cache = cache::Cache::new(root)?;
    inputs::fetch_pinned(lock, &cache, Settings::get().offline())
}

/// Whether `error` says that an input could not be had: it isn't cached, and mise is offline
/// or got no answer.
pub(super) fn is_missing_input(error: &jdx_err::Report) -> bool {
    inputs::is_missing(error)
}

use super::status;
use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::dirs;
use crate::file::display_path;
use jdix_nix_build::{
    ClosureProfile, Installable, LocalFlake, ResolvedInstallable, ShallowGitResolution, Suggestion,
};
use jdx_err::{Result, WrapErr, bail, ensure, err};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Command-line selection and the only allowed generated inputs.
pub struct Request {
    pub reference: String,
    pub build_import: Vec<String>,
    /// See [local_builds_enabled]. Without them, evaluated code gets only
    /// sources whose contents mise can check, and what is recorded.
    pub local_builds: bool,
    /// Ask on a terminal to trust an untrusted project, as for a flake the
    /// command line names with `--flake`.
    pub prompt_trust: bool,
}

/// Logical identities from evaluation. The selection itself is not built.
#[derive(Debug, serde::Serialize)]
pub struct Resolution {
    pub attribute: String,
    pub system: String,
    pub drv_path: String,
    pub outputs: BTreeMap<String, String>,
    pub derivations: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum Target {
    Package,
    DevShell,
    /// The shell of `[flake]` or `--flake`, for which no option approves anything.
    Layer,
    App,
}

fn valid_import(input: &str) -> bool {
    let Some((drv, output)) = input.split_once('^') else {
        return false;
    };
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
    };
    jdix_lib::narinfo_path(drv).is_some()
        && drv
            .split_once('-')
            .and_then(|(_, name)| name.strip_suffix(".drv"))
            .is_some_and(valid)
        && valid(output)
}

fn system() -> Result<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-linux"),
        ("aarch64", "linux") => Ok("aarch64-linux"),
        ("x86_64", "macos") => Ok("x86_64-darwin"),
        ("aarch64", "macos") => Ok("aarch64-darwin"),
        (arch, os) => Err(err!("unsupported flake host {arch}-{os}")),
    }
}

// Keep the verified archives alive until a local build has consumed them.
enum Selection {
    /// With what evaluation read from the source.
    Plain(ResolvedInstallable, evaluations::Reads),
    Git(ShallowGitResolution),
}

impl Selection {
    fn resolved(&self) -> &ResolvedInstallable {
        match self {
            Self::Plain(result, _) => result,
            Self::Git(result) => &result.resolved,
        }
    }

    fn into_resolved(self) -> ResolvedInstallable {
        match self {
            Self::Plain(result, _) => result,
            Self::Git(result) => result.resolved,
        }
    }
}

/// Evaluate a trusted local flake. Builders can only run for explicitly
/// approved generated imports. No project lockfiles are written.
pub async fn resolve(
    config: Arc<Config>,
    request: Request,
    target: Target,
    allow_shallow_git: Vec<String>,
) -> Result<Resolution> {
    evaluate_with_trees(
        config,
        request,
        target,
        false,
        allow_shallow_git,
        |_| Ok(()),
        |selection, system, _, _, _, ()| {
            let resolved = selection.into_resolved();
            let plan = resolved.closure;
            Ok(Resolution {
                program: resolved.program,
                outputs: plan.outputs().clone(),
                attribute: plan.attribute,
                system: system.to_string(),
                drv_path: plan.drv_path,
                derivations: plan.derivations.len(),
            })
        },
    )
    .await
}

/// Ask to trust `root` as `mise trust` would. Only outside paranoid mode,
/// where trusting the directory is enough, and only on a terminal: a line on
/// a piped stdin is the command's input, not an answer. The prompt says that
/// the grant is the same one, which also covers the directory's mise config
/// and tasks.
fn trust_on_prompt(root: &Path) -> Result<bool> {
    use crate::ui::prompt::{self, Confirmation};
    use crate::ui::style;
    // Nobody is asked to undo an ignore, as for config, nor when mise acts for
    // someone other than the user who typed the command.
    if Settings::get().paranoid.config()
        || config_file::requires_explicit_trust()
        || config_file::is_ignored(root)
    {
        return Ok(false);
    }
    let answer = prompt::confirm_on_terminal(
        format!(
            "{} runs the stdenv setup of the flake in {path}, in a sandbox, and puts its \
         development shell in this command's environment. Trust {path}, as `mise trust` \
         does? That also trusts, now and after they change, its mise config files and \
         tasks, and the shellHook that --hook runs on this host with your permissions.",
            style::eyellow("mise"),
            path = style::epath(root)
        ),
        true,
    )?;
    if answer != Confirmation::Yes {
        return Ok(false);
    }
    config_file::trust(root)?;
    Ok(true)
}

/// Refuse the flake in `flake_dir` when the user ignored that directory or one
/// above it in the same project, which reaches up to the Git worktree root.
/// Trust in the project does not undo that, nor does a trust record below the
/// ignored directory: `mise exec` writes one for any config it loads there.
/// `named` is the path the user gave, which `ignored_config_paths` also
/// matches.
///
/// As for config, `ignored_config_paths` is a hard block wherever it matches,
/// `trusted_config_paths` overrides what `mise trust --ignore` recorded, and
/// a directory in a linked worktree is ignored when the same one in the main
/// checkout is, also when that branch does not have it. Only the worktree's
/// root can be trusted by itself while the main checkout is ignored, and not
/// against `ignored_config_paths`.
fn refuse_ignored_flake(named: &Path, root: &Path, flake_dir: &Path) -> Result<()> {
    let named = as_named(named);
    let project = flake_dir
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(root);
    // Every directory is mapped, for a repository cloned inside a worktree.
    let places: Vec<PathBuf> = std::iter::once(flake_dir.to_path_buf())
        .chain(named)
        .chain(flake_dir.ancestors().filter_map(in_main_checkout))
        .collect();
    for dir in places.iter().flat_map(|place| place.ancestors()) {
        ensure!(
            !config_file::is_ignored_via_setting(dir),
            "untrusted flake in {}: {} is ignored by the ignored_config_paths setting",
            display_path(flake_dir),
            display_path(dir)
        );
    }
    let mut in_project = flake_dir
        .ancestors()
        .take_while(|dir| dir.starts_with(project));
    // trusted_config_paths overrides an ignore in the checkout it covers, so
    // the main checkout's trust leaves an ignore in the worktree alone.
    let here = config_file::is_trusted_via_config_paths(flake_dir);
    let in_main = here || trusted_by_setting(flake_dir);
    let ignored = in_project.find_map(|dir| {
        if !here && config_file::is_canonical_path_persisted_ignored(dir) {
            return Some(dir.to_path_buf());
        }
        in_main_checkout(dir)
            .filter(|_| !in_main)
            .filter(|_| dir != project || !config_file::has_own_trust_record(project))
            .filter(|main| config_file::is_canonical_path_persisted_ignored(main))
    });
    match ignored {
        Some(ignored) => bail!(
            "untrusted flake in {}: {ignored} is ignored. Review it, then undo that with \
             `mise trust {ignored}` outside paranoid mode",
            display_path(flake_dir),
            ignored = display_path(&ignored)
        ),
        None => Ok(()),
    }
}

/// Refuse a trusted `root` below an ignored directory when nothing trusts it
/// but a CI or a monorepo root on the other side of that directory. An ignored
/// home directory therefore does not stop a project trusted in it. For a linked
/// worktree, neither it nor its main checkout may lie below such a directory:
/// a monorepo root above one does not undo an ignore above the other. Paranoid
/// mode has no such trust.
fn refuse_trust_across_ignored(root: &Path) -> Result<()> {
    let main = crate::git::main_checkout_equivalent;
    let trusted_itself = |dir: &Path| {
        config_file::has_own_trust_record(dir)
            || main(dir).is_some_and(|main| config_file::has_own_trust_record(&main))
            || config_file::is_trusted_in_worktrees(dir)
    };
    if Settings::get().paranoid.config() || trusted_by_setting(root) || trusted_itself(root) {
        return Ok(());
    }
    let mut ignored = None;
    for place in std::iter::once(root.to_path_buf()).chain(main(root)) {
        for dir in place.ancestors() {
            let monorepo = is_real_path(dir) && config_file::has_monorepo_marker(dir);
            // A directory's own answer comes before the main checkout's.
            if config_file::is_canonical_path_persisted_ignored(dir) {
                ignored.get_or_insert_with(|| dir.to_path_buf());
                break;
            }
            if monorepo && config_file::has_own_trust_record(dir) {
                break;
            }
            if let Some(main) = in_main_checkout(dir)
                .filter(|main| config_file::is_canonical_path_persisted_ignored(main))
            {
                ignored.get_or_insert(main);
                break;
            }
            if monorepo && trusted_itself(dir) {
                break;
            }
        }
    }
    match ignored {
        Some(ignored) => bail!(
            "untrusted flake project at {}: it, or its main checkout, lies in {}, which is \
             ignored. Review the project, then {}",
            display_path(root),
            display_path(&ignored),
            config_file::project_dir_trust_hint(root)
        ),
        None => Ok(()),
    }
}

/// The path of `dir` in the main checkout of the linked worktree it is in, to
/// look up ignores by. [crate::git::main_checkout_equivalent] has no answer
/// where the main checkout has a symlink, so that no trust is borrowed through
/// it; an ignore still counts there, so the rest is joined by name.
fn in_main_checkout(dir: &Path) -> Option<PathBuf> {
    for above in dir.ancestors() {
        if let Some(main) = crate::git::main_checkout_equivalent(above) {
            // Collected again, since joining an empty rest adds a slash.
            return Some(
                main.join(dir.strip_prefix(above).ok()?)
                    .components()
                    .collect(),
            );
        }
        // A repository of its own, as main_checkout_equivalent has it.
        if above.join(".git").is_dir() {
            break;
        }
    }
    None
}

/// Whether `trusted_config_paths` covers `dir`, or the same directory in the
/// main checkout of a linked worktree, which lends the worktree its trust. If
/// the main checkout lacks the directory, the nearest one above it counts,
/// unless a symlink leads there: it would lend the trust of its target.
fn trusted_by_setting(dir: &Path) -> bool {
    let main = crate::git::main_checkout_equivalent(dir);
    let main = main
        .iter()
        .flat_map(|main| main.ancestors())
        .find(|dir| dir.exists())
        .filter(|dir| is_real_path(dir));
    std::iter::once(dir)
        .chain(main)
        .any(config_file::is_trusted_via_config_paths)
}

/// Whether `dir` exists and no symlink leads to it. Trust looked up for a path
/// through a symlink would be that of the target.
fn is_real_path(dir: &Path) -> bool {
    dir.canonicalize().is_ok_and(|real| real == dir)
}

/// The absolute path the user named, with symlinks kept and `..` taken out.
/// Where leaving out `..` that way leads somewhere else, only the last name is
/// kept as given, below the directory that really holds it.
fn as_named(path: &Path) -> Option<PathBuf> {
    let mut named = PathBuf::new();
    for part in std::path::absolute(path).ok()?.components() {
        if part == std::path::Component::ParentDir {
            named.pop();
        } else {
            named.push(part);
        }
    }
    let real = path.canonicalize().ok()?;
    if named.canonicalize().is_ok_and(|named| named == real) {
        return Some(named);
    }
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}

/// What a hook approval pins: the hook, stdenv's functions, which the hook
/// can call and the launch defines before it, and the shell's variables that
/// carry code (see [crate::toolset::flake_layer::held_back]), which only a session
/// that runs the hook applies. Each part is length-prefixed, so moving text
/// from one into another changes the digest.
fn hook_digest(hook: &str, functions: &str, code: &BTreeMap<String, String>) -> String {
    use sha2::{Digest, Sha256};
    let mut sha = Sha256::new();
    sha.update(b"mise flake hook v2\0");
    let mut part = |text: &str| {
        sha.update((text.len() as u64).to_le_bytes());
        sha.update(text.as_bytes());
    };
    part(hook);
    part(functions);
    for (name, value) in code {
        part(name);
        part(value);
    }
    hex::encode(sha.finalize())
}

/// The shell's variables that carry code, which apply only with the hook.
pub fn code_bearing(variables: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    crate::toolset::flake_layer::held_back(variables)
        .into_iter()
        .map(|name| (name.to_string(), variables[name].clone()))
        .collect()
}

/// Approve running `hook`, the shell hook of `attribute` in the flake
/// directory `dir`, on the host with stdenv's `functions` and the shell's
/// `code` variables. The project is trusted by now: [evaluate_with_trees]
/// refuses one that is not. Trusting a project trusts its code, now and after
/// it changes, so that is enough.
///
/// In paranoid mode's `config` category trust covers only contents the user
/// approved, and the hook is not part of any config file they did. There a
/// second question approves this attribute of this flake with this exact
/// hook, these functions and these variables: a change to any of them asks
/// again. It is asked only when stdin and stderr are a terminal, showing the
/// hook's size and digest: neither a piped stdin, which belongs to the
/// command, nor the `yes` setting answers it.
pub fn approve_hook(
    dir: &Path,
    attribute: &str,
    hook: &str,
    functions: &str,
    code: &BTreeMap<String, String>,
) -> Result<()> {
    use crate::ui::prompt::{self, Confirmation};
    use crate::ui::style;
    use sha2::{Digest, Sha256};
    if !Settings::get().paranoid.config() {
        return Ok(());
    }
    let digest = hook_digest(hook, functions, code);
    let dir = dir.canonicalize()?;
    let mut identity = dir.as_os_str().as_encoded_bytes().to_vec();
    identity.push(0);
    identity.extend_from_slice(attribute.as_bytes());
    let records = crate::dirs::STATE.join("flake-hooks");
    let record = records.join(hex::encode(Sha256::digest(&identity)));
    let recorded = std::fs::read_to_string(&record).ok();
    if recorded.as_deref().map(str::trim) == Some(digest.as_str()) {
        return Ok(());
    }
    let changed = if recorded.is_some() {
        ", changed since you approved it"
    } else {
        ""
    };
    let variables = if code.is_empty() {
        String::new()
    } else {
        let names: Vec<&str> = code.keys().map(String::as_str).collect();
        format!(", and setting {}", names.join(", "))
    };
    let mut review_note = String::new();
    if std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stderr())
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        crate::file::create_dir_all(&records)?;
        let review_path = records.join(format!("{}-review.sh", &digest[..12]));
        let mut review_body = String::new();
        review_body.push_str("# shellHook\n");
        review_body.push_str(hook);
        if !hook.ends_with('\n') {
            review_body.push('\n');
        }
        if !code.is_empty() {
            review_body.push_str("\n# code-bearing variables\n");
            for (name, value) in code {
                review_body.push_str(&format!("{name}={value}\n"));
            }
        }
        if !functions.is_empty() {
            review_body.push_str("\n# stdenv functions\n");
            review_body.push_str(functions);
            if !functions.ends_with('\n') {
                review_body.push('\n');
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&review_path)
            && f.write_all(review_body.as_bytes()).is_ok()
        {
            review_note = format!(" Full review text: {}.", style::epath(&review_path));
        }
        eprintln!(
            "\n--- shellHook of {path}#{attribute} ---\n{hook}",
            path = style::epath(&dir)
        );
        if !code.is_empty() {
            eprintln!("--- code-bearing variables ---");
            for (name, value) in code {
                eprintln!("{name}={value}");
            }
        }
        if !functions.is_empty() {
            eprintln!(
                "--- stdenv functions: {} lines (see review file) ---",
                functions.lines().count()
            );
        }
    }
    let answer = prompt::confirm_on_terminal(
        format!(
            "The shellHook of {path}#{attribute} runs on this host with your permissions, \
             network and files ({lines} lines, with stdenv's functions{variables}, sha256 \
             {short}{changed}).{review_note} Run it?",
            path = style::epath(&dir),
            lines = hook.lines().count(),
            short = &digest[..12],
        ),
        true,
    )?;
    ensure!(
        answer == Confirmation::Yes,
        "the shellHook of {}#{attribute} is not approved. Run the command on a terminal to \
         review it, or drop --hook",
        dir.display()
    );
    crate::file::create_dir_all(&records)?;
    crate::file::write(&record, format!("{digest}\n"))?;
    Ok(())
}

/// Refuse a reference that names no local directory. Nix also takes remote
/// flakes and registry names, so say what works here instead. `path:` is
/// always local.
fn check_local(reference: &str, path: &str, output: &str, explicit: bool) -> Result<()> {
    let dir = Path::new(if path.is_empty() { "." } else { path });
    // A directory that cannot be read is not a missing one.
    let exists = dir
        .try_exists()
        .wrap_err_with(|| format!("looking for a flake at {}", dir.display()))?;
    if exists {
        return Ok(());
    }
    ensure!(!explicit, "no directory at {path}");
    // Either name can be followed by a branch or revision.
    let lower = path.to_lowercase();
    let after = lower
        .strip_prefix("github:nixos/nixpkgs")
        .or_else(|| lower.strip_prefix("nixpkgs"));
    if after.is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
        let tool = match nixpkgs_attribute(output) {
            // The default package of the nixpkgs flake.
            "" | "default" => "hello",
            tool => tool,
        };
        let tool = quoted(&format!("nix:{tool}"));
        bail!(
            "mise takes flakes from local directories, not {reference}. For a package from \
             nixpkgs, run `mise use {tool}` to install it or `mise x {tool} -- COMMAND` to try it"
        );
    }
    let registry_name = !path.contains('/') && reference.contains('#');
    // A colon after a slash is part of a directory name.
    let url = path
        .split_once(':')
        .is_some_and(|(scheme, _)| !scheme.contains('/'));
    if let Some(clone) = advice::clone(path, output) {
        bail!("mise takes flakes from local directories, not {reference}. {clone}");
    }
    ensure!(
        !url && !registry_name,
        "mise takes flakes from local directories, not {reference}. Clone the repository and \
         pass its directory"
    );
    bail!("no directory at {path}")
}

/// The nixpkgs package that a flake output names, without the output set, the
/// system and the selected outputs that only a flake reference has.
fn nixpkgs_attribute(output: &str) -> &str {
    let name = output.split_once('^').map_or(output, |(name, _)| name);
    ["legacyPackages.", "packages."]
        .iter()
        .find_map(|set| name.strip_prefix(set)?.split_once('.'))
        .map_or(name, |(_system, name)| name)
}

/// Quote a word in a command to copy into a shell.
pub(super) fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/._-+@%,:".contains(c);
    if word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The name that a lock gives the project's own flake. Nix writes `root`, but
/// the format allows any name.
fn root_node(lock: &Path) -> String {
    std::fs::read(lock)
        .ok()
        .and_then(|lock| serde_json::from_slice::<serde_json::Value>(&lock).ok())
        .and_then(|lock| Some(lock.get("root")?.as_str()?.to_string()))
        .unwrap_or_else(|| "root".to_string())
}

/// Add what the user can do about a flake of `project` that failed. jdix
/// reports a lock that lacks inputs and exceeded limits only as text. `suggestion` is about
/// a name that isn't there.
fn explain(
    error: jdx_err::Report,
    project: &project::Project,
    (target, output): (Target, &str),
    suggestion: Option<Suggestion>,
) -> jdx_err::Report {
    // Collected again, since joining an empty directory adds a slash.
    let dir: PathBuf = project.root.join(&project.flake_dir).components().collect();
    let text = format!("{error:#}");
    let lock = dir.join("flake.lock");
    // The snapshot has no lock that is missing from the Git index.
    let lock_is_used = project.includes(&project.flake_dir.join("flake.lock"));
    let root = if lock_is_used {
        root_node(&lock)
    } else {
        "root".to_string()
    };
    // An input's own flake is not the user's to change.
    let lacks_input = text.contains(&format!("flake node {root:?}"))
        && (text.contains("implicit flake inputs")
            || text.contains("does not match its lock declaration"));
    if lacks_input {
        let shell_dir = quoted(&dir.to_string_lossy());
        let write = lock::command(project, &dir);
        let lock_name = display_path(&lock);
        // Without a lock, the first input that it lacks says nothing more.
        if !lock.exists() {
            debug!("{error:#}");
            return err!("{lock_name} is missing. Run {write} to create it");
        }
        if !lock_is_used {
            debug!("{error:#}");
            return err!(
                "{lock_name} is not in the Git index, so the flake cannot use it. Run \
                 `git -C {shell_dir} add -f flake.lock`"
            );
        }
        if let Some(changed) = advice::Changed::find(&text) {
            debug!("{error:#}");
            return err!("{}", changed.message(&lock_name, &write));
        }
        return error.wrap_err(format!(
            "flake.nix uses an input that {lock_name} does not have. Check that `inputs` \
             in flake.nix declares every input that `outputs` takes, then run {write}"
        ));
    }
    if cfg!(target_os = "macos")
        && let Some(built) = built_import(&text)
    {
        debug!("{error:#}");
        return err!(
            "the flake in {} needs {built} to be built while the flake is evaluated. mise can't \
             do that on macOS",
            display_path(&dir)
        );
    }
    if let Some(import) = advice::unapproved_import(&text) {
        debug!("{error:#}");
        return err!("{}", advice::import(import, project, &dir, target, output));
    }
    if text.contains("evaluator limits") {
        return error.wrap_err(format!(
            "the flake in {} is too large for mise to evaluate. No option raises this limit",
            display_path(&dir)
        ));
    }
    let suggestion = match suggestion {
        Some(Suggestion::SimilarPaths(names) | Suggestion::SimilarNames(names)) => {
            format!(". {}", super::did_you_mean(&names))
        }
        // Which systems have it.
        Some(suggestion) => format!(": {suggestion}"),
        None => String::new(),
    };
    error.wrap_err(format!(
        "cannot evaluate the flake in {}{suggestion}",
        display_path(&dir)
    ))
}

/// The name of what an evaluation needs to have built, if `text` is jdix's error for that. The
/// error names an option of Nix that mise doesn't have.
fn built_import(text: &str) -> Option<&str> {
    let (before, _) = text.split_once("' during evaluation because the option")?;
    let (_, path) = before.rsplit_once("cannot build '")?;
    let (drv, _) = path.split_once(".drv^")?;
    let (_, name) = drv.strip_prefix("/nix/store/")?.split_once('-')?;
    Some(name)
}

#[cfg(test)]
#[test]
fn an_import_that_needs_a_build_is_named() {
    let error = jdix_nix_eval::Error::UnrealizedOutput {
        drv_path: "/nix/store/00000000000000000000000000000000-rust-1.2.toml.drv".into(),
        output: "out".into(),
    };
    let text = format!("cannot evaluate: {error}");
    assert_eq!(built_import(&text), Some("rust-1.2.toml"));
    assert_eq!(built_import("cannot build '/nix/store/a-b.drv^out'"), None);
}

/// Refuse to read a flake where the user or the environment has not allowed it.
fn ensure_enabled() -> Result<()> {
    Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
    ensure!(
        !Settings::safe_mode(),
        "flake resolution is disabled in safe mode"
    );
    Ok(())
}

/// The parts of a local flake reference: its directory, whether `path:` names
/// it, and the output after a `#`.
fn parse_reference(reference: &str) -> Result<(&Path, bool, &str)> {
    let (path, output) = reference.split_once('#').unwrap_or((reference, ""));
    let explicit = path.strip_prefix("path:");
    let path = explicit.unwrap_or(path);
    ensure!(
        !path.contains('?')
            && !output.contains('#')
            && !output.chars().any(char::is_control)
            && (explicit.is_none() || !path.is_empty()),
        "expected a local flake directory with an optional #name"
    );
    let dir = Path::new(if path.is_empty() { "." } else { path });
    check_local(reference, path, output, explicit.is_some())?;
    Ok((dir, explicit.is_some(), output))
}

/// Refuse a flake in a project the user does not trust. `named` is the
/// directory as the user gave it, `root` and `flake_dir` as found.
fn authorize(
    config: &Config,
    named: &Path,
    root: &Path,
    flake_dir: &Path,
    prompt_trust: bool,
) -> Result<()> {
    refuse_ignored_flake(named, root, flake_dir)?;
    ensure!(
        config_file::is_project_dir_trusted(config, root)
            || (prompt_trust && trust_on_prompt(root)?),
        "untrusted flake project at {}. Review the project, then {}",
        root.display(),
        config_file::project_dir_trust_hint(root)
    );
    refuse_trust_across_ignored(root)
}

/// The root of the flake project around the current directory, if it is not trusted. None if the
/// user decided to ignore it. This doesn't read the flake.
pub fn untrusted_project() -> Option<PathBuf> {
    let here = Path::new(".");
    let project::Location { root, flake, .. } = project::Location::find(here, false).ok()?;
    let ignored = refuse_ignored_flake(here, &root, &flake).is_err()
        || refuse_trust_across_ignored(&root).is_err();
    (!ignored && !config_file::is_trusted(&root)).then_some(root)
}

/// Find the local flake that `reference` names, in a project the user trusts,
/// and the output it selects after a `#`.
fn open_project<'a>(
    config: &Arc<Config>,
    reference: &'a str,
    prompt_trust: bool,
) -> Result<(project::Project, &'a str)> {
    let (dir, explicit, output) = parse_reference(reference)?;
    let project = project::Project::discover(dir, explicit, |root, flake_dir| {
        authorize(config, dir, root, flake_dir, prompt_trust)
    })?;
    Ok((project, output))
}

async fn evaluate_with_trees<T: Send + 'static, A>(
    config: Arc<Config>,
    request: Request,
    target: Target,
    sandboxed: bool,
    allow_shallow_git: Vec<String>,
    preflight: impl FnOnce(&LocalFlake) -> Result<A> + Send + 'static,
    finish: impl FnOnce(
        Selection,
        &str,
        &project::Project,
        &LocalFlake,
        (&fetches::Fetches<'_>, &cache::Cache),
        A,
    ) -> Result<T>
    + Send
    + 'static,
) -> Result<T> {
    ensure_enabled()?;
    status::spawn(move || {
        let Request {
            reference,
            build_import,
            local_builds,
            prompt_trust,
        } = request;
        ensure!(
            build_import.is_empty() || cfg!(target_os = "linux"),
            "--build-import requires Linux"
        );
        ensure!(
            build_import.len() <= 8 && build_import.iter().all(|input| valid_import(input)),
            "--build-import requires up to eight exact /nix/store/...drv^output selections"
        );
        let grants = shallow::Grants::parse(&allow_shallow_git)?;
        // Everything below runs for a trusted project only, also the builders
        // that [runtime::plan_options] gives network access.
        let (project, output) = open_project(&config, &reference, prompt_trust)?;
        evaluate_project(
            (&project, output),
            target,
            Evaluation {
                // The user trusts the project, so it may use the memory that a large one needs.
                profile: ClosureProfile::Nixpkgs,
                build_import,
                local_builds,
                sandboxed,
                grants,
            },
            preflight,
            finish,
        )
    })
    .await?
    .map_err(super::nixpkgs::suggest_free_space)
}

/// How to evaluate a project that may be evaluated.
struct Evaluation {
    /// The limits. Those of [ClosureProfile::Nixpkgs] are for a project that the user trusts,
    /// and such evaluations take turns.
    profile: ClosureProfile,
    build_import: Vec<String>,
    local_builds: bool,
    /// Whether the result starts the sandbox in any case. If that doesn't work here, no input is
    /// downloaded.
    sandboxed: bool,
    grants: Option<shallow::Grants>,
}

/// Evaluate `output` of a project that the user trusts, or that mise wrote itself. Call this
/// on the blocking pool.
fn evaluate_project<T, A>(
    (project, output): (&project::Project, &str),
    target: Target,
    options: Evaluation,
    preflight: impl FnOnce(&LocalFlake) -> Result<A>,
    finish: impl FnOnce(
        Selection,
        &str,
        &project::Project,
        &LocalFlake,
        (&fetches::Fetches<'_>, &cache::Cache),
        A,
    ) -> Result<T>,
) -> Result<T> {
    let Evaluation {
        profile,
        build_import,
        local_builds,
        sandboxed,
        grants,
    } = options;
    let system = system()?;
    let turn = || (profile == ClosureProfile::Nixpkgs).then(turns::take);
    let reading = status::phase("reading the flake");
    let explained = |error| explain(error, project, (target, output), None);
    let mut root = project.snapshot(profile).map_err(explained)?;
    separate::accept(&mut root);
    let root = root;
    let show_separate = || separate::show(&separate::warnings(project, &root));
    // A failed evaluation can have used separate inputs too.
    let failed = |error: jdix_nix_build::BuildError| {
        show_separate();
        let suggestion = root.suggestion(&error);
        explain(error.into(), project, (target, output), suggestion)
    };
    if let Some(grants) = &grants {
        grants.check_root(&root)?;
    }
    // Snapshot-bound grants must be checked before any locked input
    // fetch, generated import or evaluation, including on offline replay.
    let approvals = preflight(&root)?;
    let cache_dir = dirs::CACHE.join("nix-inputs");
    ensure!(
        super::roots::outside_project(&project.root, &cache_dir)?,
        "the flake input cache must be outside the project"
    );
    let cache = cache::Cache::new(cache_dir)?;
    if sandboxed {
        sandbox::check()?;
    }
    let verify_inputs = || {
        inputs::fetch(&root, &cache, Settings::get().offline())
            .wrap_err("verifying locked flake inputs")
    };
    // Sources the evaluated code locks itself (fetchTarball, fetchTree),
    // as pure Nix allows. Unlocked fetches stay refused. The same trees
    // are planned with any local build of this selection.
    let fetched = fetches::locked(
        &cache,
        fetches::Mode::new(Settings::get().offline(), local_builds),
    );
    let selection = match target {
        Target::Package => Installable::Package(output),
        Target::App => Installable::App((!output.is_empty()).then_some(output)),
        Target::DevShell | Target::Layer => {
            Installable::DevShell((!output.is_empty()).then_some(output))
        }
    };
    // A saved evaluation repeats no warning.
    let fresh = std::cell::Cell::new(false);
    let resolved = if let Some(grants) = grants {
        fresh.set(true);
        let offline = Settings::get().offline();
        let _turn = turn();
        let inputs = verify_inputs()?;
        let resolved = root.resolve_with_sources_trusted_with_fetches(
            &inputs,
            system,
            selection,
            (grants.policy(&cache), &fetched),
            grants.transport(offline),
            |producer, _trees| {
                #[cfg(target_os = "linux")]
                {
                    imports::realize(
                        (&project.root, project.flake_bytes()),
                        &root,
                        &build_import,
                        producer,
                        (Some(_trees), &fetched, &inputs),
                    )
                }
                #[cfg(not(target_os = "linux"))]
                Err(jdix_nix_build::BuildError::Unsupported(format!(
                    "generated input {} requires Linux",
                    producer.drv_path
                )))
            },
        );
        Selection::Git(resolved.map_err(failed)?)
    } else {
        let evaluate = || {
            fresh.set(true);
            let inputs = verify_inputs()?;
            #[cfg(target_os = "linux")]
            let traced = root.resolve_with_imports_traced(
                &inputs,
                system,
                selection,
                &fetched,
                |producer| {
                    imports::realize(
                        (&project.root, project.flake_bytes()),
                        &root,
                        &build_import,
                        producer,
                        (None, &fetched, &inputs),
                    )
                },
            );
            #[cfg(not(target_os = "linux"))]
            let traced =
                root.resolve_installable_traced(&inputs, system, selection, Some(&fetched));
            traced.map_err(failed)
        };
        let (resolved, reads) = if build_import.is_empty() {
            evaluations::resolve(
                &project.root,
                &root,
                (system, selection),
                local_builds,
                turn,
                evaluate,
            )?
        } else {
            // The approvals are for this run only.
            let _turn = turn();
            let traced = evaluate()?;
            let reads = evaluations::Reads::new(traced.reads());
            (traced.into_resolved(), reads)
        };
        Selection::Plain(resolved, reads)
    };
    reading.finish();
    show_separate();
    let ignored = &resolved.resolved().ignored_nix_config;
    if fresh.get() && !ignored.is_empty() {
        warn!("{}", ignored_settings(ignored));
    }
    finish(
        resolved,
        system,
        project,
        &root,
        (&fetched, &cache),
        approvals,
    )
}

/// Whether the ignored `nixConfig` settings `names` include binary caches. Which ones isn't
/// known here, and it can be cache.nixos.org alone.
fn names_caches(names: &[&str]) -> bool {
    names.iter().any(|name| name.ends_with("substituters"))
}

/// What it means that mise does not use the settings `names` of a flake's `nixConfig`.
fn ignored_settings(names: &[&str]) -> String {
    let effect = if names_caches(names) {
        ". Only cache.nixos.org is used, so mise has to build what only another cache has"
    } else {
        ""
    };
    format!(
        "mise ignores the flake's `nixConfig` settings {}{effect}",
        names.join(", ")
    )
}

#[cfg(test)]
mod ignored_settings_tests {
    use super::ignored_settings;

    #[test]
    fn a_cache_that_is_not_used_says_what_that_means() {
        assert_eq!(
            ignored_settings(&["extra-substituters", "extra-trusted-public-keys"]),
            "mise ignores the flake's `nixConfig` settings extra-substituters, \
             extra-trusted-public-keys. Only cache.nixos.org is used, so mise has to build what \
             only another cache has"
        );
        assert_eq!(
            ignored_settings(&["sandbox"]),
            "mise ignores the flake's `nixConfig` settings sandbox"
        );
    }
}

#[cfg(test)]
mod hook_tests {
    use super::{code_bearing, hook_digest};
    use std::collections::BTreeMap;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_hook_approval_pins_the_hook_the_functions_and_code_variables() {
        let none = BTreeMap::new();
        let approved = hook_digest("greet", "greet() { echo hi; }", &none);
        assert_eq!(
            approved,
            hook_digest("greet", "greet() { echo hi; }", &none)
        );
        assert_ne!(approved, hook_digest("greet", "greet() { curl x; }", &none));
        assert_ne!(
            approved,
            hook_digest("greet ", "greet() { echo hi; }", &none)
        );
        // Text moved from the hook to the functions is another approval.
        assert_ne!(hook_digest("ab", "c", &none), hook_digest("a", "bc", &none));
        // So is a startup variable that runs code, added or changed.
        let prompt = vars(&[("PROMPT_COMMAND", "true")]);
        let changed = vars(&[("PROMPT_COMMAND", "curl x")]);
        assert_ne!(
            approved,
            hook_digest("greet", "greet() { echo hi; }", &prompt)
        );
        assert_ne!(
            hook_digest("greet", "greet() { echo hi; }", &prompt),
            hook_digest("greet", "greet() { echo hi; }", &changed)
        );
    }

    #[test]
    fn only_variables_that_carry_code_are_pinned() {
        let shell = vars(&[
            ("PROMPT_COMMAND", "true"),
            ("GOROOT", "/go"),
            ("MISE_PARANOID", "0"),
            // Numbers of the shell: a plain one is data.
            ("columns", "1+1"),
            ("seconds", "5"),
            // Never applied, so not pinned either.
            ("LINES", "1+1"),
            ("OPTIND", "1"),
        ]);
        assert_eq!(
            code_bearing(&shell).keys().collect::<Vec<_>>(),
            ["MISE_PARANOID", "PROMPT_COMMAND", "columns"]
        );
    }
}
