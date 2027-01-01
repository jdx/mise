//! `mise bootstrap --from <repo> --review`: show whose code is about to run and
//! ask before mise loads any of it, then show what it would change and ask again.
//!
//! Everything up to the first question only reads files and Git metadata of the
//! checkout. Loading the configuration can already run code from it, such as a
//! template's `exec()`, so even the preview waits for that answer.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use demand::{DemandOption, Select};
use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail, err};
use serde::Deserialize;

use super::source::git_stdout;
use crate::config::SettingsExt;
use crate::config::miserc::{self, MachineEnvironments};
use crate::ui::{ctrlc, prompt, theme};

/// The environments a repository offers, each with where it comes from.
type Roles = BTreeMap<String, String>;

/// The environments the reviewed run uses.
#[derive(Debug, PartialEq)]
pub(super) enum Role {
    /// What `-E`, `MISE_ENV` or the configuration itself selects.
    Selected(Vec<String>),
    /// One picked from the menu, which the child has to be told about.
    Picked(String),
    /// Only the normal loader can tell, after the approval.
    Unchecked,
}

/// Stops before anything is cloned when nobody can answer the questions.
pub(super) fn require_terminal() -> Result<()> {
    if !prompt::can_confirm_on_terminal() {
        bail!(
            "--review asks before it runs anything, so it needs a person at a terminal; without --review, `mise bootstrap --from` does not ask"
        );
    }
    Ok(())
}

/// Selects the role, shows what was checked out and asks whether to load it.
/// `run_dir` is where the setup will run, which can differ from `checkout`.
/// `None` when the answer was no.
pub(super) async fn approve_source(
    url: &str,
    git_ref: Option<&str>,
    checkout: &Path,
    config_dir: Option<&Path>,
    run_dir: &Path,
) -> Result<Option<Role>> {
    // as the run sees it: the files above it count too
    let run_dir = future_path(run_dir)?;
    let machine = miserc::machine_environments(&run_dir, config_dir.is_some());
    let miserc = read_miserc(checkout, config_dir, &machine);
    let roles = find_roles(checkout, config_dir, &miserc);
    let args = crate::env::ARGS.read().unwrap().clone();
    let role = if let Some(names) = crate::env::arg_environment(&args) {
        // A machine role is valid for -E without becoming a choice offered
        // by the repository. --config-dir replaces the machine's global files.
        let mut global_folders = Roles::new();
        if config_dir.is_none()
            && crate::env::MISE_GLOBAL_CONFIG_FILE.is_none()
            && !crate::config::Settings::no_config()
        {
            let dir = *crate::dirs::CONFIG;
            for name in super::conf_d::manifests(true) {
                if let Some(file) = parse_miserc(dir, &dir.join(name)) {
                    global_folders.extend(file.conf.roles());
                }
            }
        }
        // `-E mca` would otherwise apply only the parts that need no role
        for name in &names {
            // a miserc that is not read yet may declare the name as a set
            if !miserc.unread
                && !roles.contains_key(name)
                && !machine.env_sets.contains_key(name)
                && !global_folders.contains_key(name)
                && !machine.above.env_sets.contains_key(name)
                && !crate::config::environment_file_above(&run_dir, name)
                // the run loads the config of this machine too
                && !crate::config::machine_has_environment_file(name, config_dir.is_some())
                && !has_unlisted_config(checkout, config_dir, &miserc, name)
            {
                bail!("{}", unknown_role(name, &roles));
            }
        }
        Role::Selected(names)
    } else if let Some(names) = crate::env::explicit_environment(&args) {
        Role::Selected(names)
    } else if miserc.unread {
        Role::Unchecked
    } else if let Some(names) = miserc.env {
        Role::Selected(names)
    } else if roles.is_empty() {
        Role::Selected(vec![])
    } else {
        match pick_role(&roles)? {
            Some(name) => Role::Picked(name),
            None => Role::Selected(vec![]),
        }
    };

    let commit = Commit::read(checkout)?;
    let signature = signature(url, &commit.sha).await;
    let mut lines = vec![
        ("repository", printable(url)),
        (
            "commit",
            match git_ref {
                Some(git_ref) => format!("{} ({})", commit.sha, printable(git_ref)),
                None => commit.sha.clone(),
            },
        ),
        (
            "",
            format!(
                "{}, by {} on {}",
                printable(&commit.subject),
                printable(&commit.author),
                printable(&commit.date)
            ),
        ),
        ("signature", signature),
    ];
    lines.push((
        "role",
        match &role {
            Role::Selected(names) if !names.is_empty() => names
                .iter()
                .map(|name| printable(name))
                .collect::<Vec<_>>()
                .join(", "),
            Role::Picked(name) => name.clone(),
            Role::Unchecked => "whatever the repository selects".to_string(),
            Role::Selected(_) => "none".to_string(),
        },
    ));
    if miserc.unread {
        lines.push((
            "",
            "not checked: .miserc.toml needs a template or can't be read".to_string(),
        ));
    }
    safe_eprintln!("This runs the setup of another repository on this machine, as you:\n");
    for (label, value) in lines {
        safe_eprintln!("  {label:<12}{value}");
    }
    safe_eprintln!("");
    let answer = prompt::confirm_on_terminal(
        "Load it and show what it would change? This can already run code from the repository.",
        false,
    )?;
    Ok(answer.is_yes().then_some(role))
}

/// Asks whether to apply what the preview showed.
pub(super) fn approve_changes() -> Result<bool> {
    Ok(prompt::confirm_on_terminal("Apply these changes?", false)?.is_yes())
}

/// `None` for no role.
fn pick_role(roles: &Roles) -> Result<Option<String>> {
    let theme = theme::get_theme();
    let mut select = Select::new("Role")
        .description("Which part of the repository to set up")
        .theme(&theme);
    for (name, source) in roles {
        select = select.option(
            DemandOption::new(name.as_str())
                .label(name)
                .description(source),
        );
    }
    // no role has an empty name
    select = select.option(
        DemandOption::new("")
            .label("no role")
            .description("only what needs no role"),
    );
    ctrlc::show_cursor_after_ctrl_c();
    match select.run() {
        Ok("") => Ok(None),
        Ok(name) => Ok(Some(name.to_string())),
        Err(err) => {
            let _ = console::Term::stderr().show_cursor();
            Err(err!(err))
        }
    }
}

fn unknown_role(name: &str, roles: &Roles) -> String {
    let name = printable(name);
    if roles.is_empty() {
        return format!("the repository has no role {name:?}; it declares none");
    }
    let known = roles.keys().cloned().collect::<Vec<_>>().join(", ");
    format!("the repository has no role {name:?}; it has: {known}")
}

/// What the miserc files say, with the precedence of the loader.
#[derive(Debug, Default)]
struct Miserc {
    folder_roles: Roles,
    /// The environments a run without `-E` gets. An empty list is a selection
    /// as well: no environment.
    env: Option<Vec<String>>,
    /// The sets of the repository, without those the machine defines.
    env_sets: IndexMap<String, Vec<String>>,
    /// Whether `conf.d/<any>.<env>.toml` selects an environment, for the
    /// project's directories and for the global config directory.
    env_conf_d: bool,
    global_env_conf_d: bool,
    /// A file was left for the normal loader, after the approval.
    unread: bool,
}

#[derive(Debug, Default, Deserialize)]
struct MisercFile {
    #[serde(default)]
    conf: super::conf_d::Conf,
    env: Option<Vec<String>>,
    #[serde(default)]
    env_sets: IndexMap<String, Vec<String>>,
    env_conf_d: Option<bool>,
}

/// More than any real miserc file; the normal loader has limits of its own.
const MISERC_MAX_BYTES: u64 = 64 * 1024;

/// The miserc files of the checkout, read as plain TOML: rendering their
/// templates is loading configuration, which nobody has approved yet. A file
/// that needs it is left unread.
///
/// A project file adds to the environments that the system and global files
/// select, and cannot redefine their sets. With `--config-dir`, that directory
/// is the global one, and the checkout's own project files still load.
fn read_miserc(
    checkout: &Path,
    config_dir: Option<&Path>,
    machine: &MachineEnvironments,
) -> Miserc {
    let mut unread = false;
    let mut folder_roles = Roles::new();
    // `paths` start with the highest precedence
    let mut merge = |paths: Vec<PathBuf>| {
        let mut merged = MisercFile::default();
        for path in paths {
            let path = checkout.join(path);
            if path.symlink_metadata().is_err() {
                continue;
            }
            let Some(file) = parse_miserc(checkout, &path) else {
                unread = true;
                continue;
            };
            folder_roles.extend(file.conf.roles());
            merged.env = merged.env.or(file.env);
            merged.env_conf_d = merged.env_conf_d.or(file.env_conf_d);
            for (name, members) in file.env_sets {
                merged.env_sets.entry(name).or_insert(members);
            }
        }
        merged
    };
    let project = merge(vec![
        ".miserc.local.toml".into(),
        ".miserc.toml".into(),
        ".config/miserc.toml".into(),
    ]);
    let global = merge(config_dir.map_or(vec![], |dir| {
        vec![dir.join("miserc.local.toml"), dir.join("miserc.toml")]
    }));

    let global_env = global.env.or(machine.env.clone());
    let global_env_conf_d = global.env_conf_d.or(machine.env_conf_d);
    let project_env = project.env.or(machine.above.env.clone());
    let project_env_conf_d = project.env_conf_d.or(machine.above.env_conf_d);
    let mut env_sets = global.env_sets;
    for (name, members) in project.env_sets {
        let taken = machine.env_sets.contains_key(&name)
            || global_env.as_ref().is_some_and(|env| env.contains(&name));
        if !taken {
            env_sets.entry(name).or_insert(members);
        }
    }
    let env = match (global_env, project_env) {
        (Some(global), Some(project)) => {
            let names: IndexSet<String> = global.into_iter().chain(project).collect();
            Some(names.into_iter().collect())
        }
        (global, project) => project.or(global),
    };
    Miserc {
        folder_roles,
        env,
        env_sets,
        env_conf_d: crate::env::env_conf_d_given(project_env_conf_d.or(global_env_conf_d)),
        global_env_conf_d: crate::env::env_conf_d_given(global_env_conf_d),
        unread,
    }
}

/// `None` for a file that is not plain TOML of the repository's own. A link out
/// of the checkout could show a private file, so it is not followed, and no
/// error from here quotes what a file holds.
fn parse_miserc(checkout: &Path, path: &Path) -> Option<MisercFile> {
    let real = path.canonicalize().ok()?;
    if !real.starts_with(checkout.canonicalize().ok()?) || !real.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(real)
        .ok()?
        .take(MISERC_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MISERC_MAX_BYTES {
        return None;
    }
    // The loader renders the text before it parses it, so a tag counts anywhere,
    // also in a comment.
    if crate::tera::contains_template_syntax(&text) {
        return None;
    }
    toml::from_str(&text).ok()
}

/// The directories that hold `config.<env>.toml` and `conf.d/`, with whether it
/// is the global config directory.
fn config_dirs(config_dir: Option<&Path>) -> Vec<(PathBuf, bool)> {
    [".config/mise", "mise", ".mise"]
        .iter()
        .map(|dir| (dir.into(), false))
        .chain(config_dir.map(|dir| (dir.to_path_buf(), true)))
        .collect()
}

/// The `<env>` part of the config files in the checkout that have one, and the
/// file. It still ends in `.local` for a file of one machine.
fn environment_files(
    checkout: &Path,
    config_dir: Option<&Path>,
    miserc: &Miserc,
) -> Vec<(String, String)> {
    let mut found = vec![];
    let mut scan = |dir: &Path, env_of: &dyn Fn(&str) -> Option<String>| {
        for file_name in file_names(checkout, dir) {
            if let Some(env) = env_of(&file_name) {
                found.push((env, dir.join(&file_name).display().to_string()));
            }
        }
    };
    for (dir, prefix) in [(".config", "mise"), ("", "mise"), ("", ".mise")] {
        scan(Path::new(dir), &|name| env_of(name, prefix));
    }
    for (dir, is_global) in config_dirs(config_dir) {
        scan(&dir, &|name| env_of(name, "config"));
        if is_global {
            // the global config directory takes this name as well
            scan(&dir, &|name| env_of(name, "mise"));
        }
        let conf_d = dir.join("conf.d");
        // the loader skips hidden folders and fragments
        for name in file_names(checkout, &conf_d) {
            if name.starts_with('.') {
                continue;
            }
            scan(&conf_d.join(name), &|name| env_of(name, "mise"));
        }
        let dotted = if is_global {
            miserc.global_env_conf_d
        } else {
            miserc.env_conf_d
        };
        if dotted {
            scan(&conf_d, &env_of_fragment);
        }
    }
    found
}

/// `<env>` in `conf.d/<any>.<env>.toml`, with a `.local` that follows it. As in
/// the loader, everything after the first dot is the environment.
fn env_of_fragment(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".toml")?;
    let (stem, local) = match stem.strip_suffix(".local") {
        Some(stem) => (stem, ".local"),
        None => (stem, ""),
    };
    let (any, env) = stem.split_once('.')?;
    (!any.is_empty() && !any.starts_with('.')).then(|| format!("{env}{local}"))
}

/// The absolute path that `dir` will have without links once it exists.
fn future_path(dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    let resolved = dir.ancestors().find_map(|existing| {
        let rest = dir.strip_prefix(existing).ok()?;
        let real = dunce::canonicalize(existing).ok()?;
        // joining an empty path would add a separator
        Some(if rest.as_os_str().is_empty() {
            real
        } else {
            real.join(rest)
        })
    });
    Ok(resolved.unwrap_or(dir))
}

/// The names in the directory `dir` of the checkout. Empty for anything but a
/// directory that can be read, and for one that a link puts outside the
/// checkout, since its names are not the repository's.
fn file_names(checkout: &Path, dir: &Path) -> Vec<String> {
    let inside = |real: &PathBuf| {
        checkout
            .canonicalize()
            .is_ok_and(|root| real.starts_with(root))
    };
    checkout
        .join(dir)
        .canonicalize()
        .ok()
        .filter(inside)
        .and_then(|dir| dir.read_dir().ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// `<env>` in `<prefix>.<env>.toml`.
fn env_of(file_name: &str, prefix: &str) -> Option<String> {
    file_name
        .strip_prefix(prefix)?
        .strip_prefix('.')?
        .strip_suffix(".toml")
        .map(str::to_string)
}

/// What the menu offers: sets, and environments with a config file of their
/// own. A `.local` file belongs to one machine, so it offers nothing.
fn find_roles(checkout: &Path, config_dir: Option<&Path>, miserc: &Miserc) -> Roles {
    let sets = miserc
        .env_sets
        .iter()
        .map(|(name, members)| (name.clone(), members.join(" + ")));
    let files = environment_files(checkout, config_dir, miserc)
        .into_iter()
        .filter(|(env, _)| env != "local" && !env.ends_with(".local"));
    let mut roles = Roles::new();
    for (name, source) in sets.chain(files).chain(miserc.folder_roles.clone()) {
        if is_role_name(&name) {
            roles.entry(name).or_insert_with(|| printable(&source));
        }
    }
    roles
}

/// Whether `-E <name>` selects a file that the menu leaves out: one that ends
/// in `.local.toml`, or a fragment `conf.d/<any>.<name>.toml` while
/// `env_conf_d` is off. `tools.v2.toml` is then more likely no role.
fn has_unlisted_config(
    checkout: &Path,
    config_dir: Option<&Path>,
    miserc: &Miserc,
    name: &str,
) -> bool {
    let local = format!("{name}.local");
    let suffixes = [format!(".{name}.toml"), format!(".{local}.toml")];
    environment_files(checkout, config_dir, miserc)
        .iter()
        .any(|(env, _)| *env == local)
        || config_dirs(config_dir).iter().any(|(dir, _)| {
            file_names(checkout, &dir.join("conf.d"))
                .iter()
                .any(|file| {
                    !file.starts_with('.')
                        && suffixes
                            .iter()
                            .any(|suffix| file.len() > suffix.len() && file.ends_with(suffix))
                })
        })
}

/// Names the menu can show and `-E` can take as one name.
fn is_role_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Text from the repository, without the characters that could move the cursor
/// or reorder the line and so change what the question seems to say.
pub(super) fn printable(text: &str) -> String {
    printable_chars(text).take(200).collect()
}

pub(super) fn printable_chars(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .map(|c| {
            let reorders = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
            if c.is_control() || reorders { '\u{fffd}' } else { c }
        })
}

struct Commit {
    sha: String,
    author: String,
    date: String,
    subject: String,
}

impl Commit {
    fn read(checkout: &Path) -> Result<Self> {
        let out = git_stdout(
            checkout,
            [
                "log",
                "-1",
                "--no-show-signature",
                "--no-color",
                "--format=%H%x00%an%x00%cs%x00%s",
            ],
        )
        .ok_or_else(|| err!("could not read the commit of {}", checkout.display()))?;
        let mut fields = out.split('\0').map(str::to_string);
        let mut next = || fields.next().unwrap_or_default();
        Ok(Self {
            sha: next(),
            author: next(),
            date: next(),
            subject: next(),
        })
    }
}

pub(super) async fn signature(url: &str, sha: &str) -> String {
    match github_repository(url) {
        Some(repo) => {
            let url = commit_api_url(&repo, sha);
            // a mirror's answer is not GitHub's
            if mise_util::versions_host::github_api_url_is_replaced(&url) {
                "not checked: url_replacements sends GitHub's API elsewhere".to_string()
            } else {
                match fetch_commit(&url).await {
                    Ok(remote) => remote.signature(),
                    Err(err) => {
                        format!("could not be checked: {}", printable(&format!("{err:#}")))
                    }
                }
            }
        }
        None => "not checked: the repository is not on github.com".to_string(),
    }
}

/// `OWNER/REPO` of a github.com URL.
fn github_repository(url: &str) -> Option<String> {
    let path = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))?;
    let path = path.trim_end_matches('/');
    crate::github_relay::repository(path.strip_suffix(".git").unwrap_or(path)).ok()
}

#[derive(Debug, Deserialize)]
struct RemoteCommit {
    commit: RemoteCommitDetails,
    committer: Option<Account>,
}

#[derive(Debug, Deserialize)]
struct RemoteCommitDetails {
    verification: Verification,
}

#[derive(Debug, Deserialize)]
struct Verification {
    verified: bool,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct Account {
    login: String,
}

fn commit_api_url(repo: &str, sha: &str) -> String {
    format!("{}/repos/{repo}/commits/{sha}", crate::github::API_URL)
}

async fn fetch_commit(url: &str) -> Result<RemoteCommit> {
    let headers = crate::github::get_headers(url, crate::github::API_URL)?;
    crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await
}

impl RemoteCommit {
    /// Whose key signed the commit, as GitHub verified it: a commit is verified
    /// only with a key of its committer's account. GitHub's own key
    /// signs what is committed on the site or through the API, which anybody
    /// holding a token of the account can do, so that is told apart.
    fn signature(&self) -> String {
        let verification = &self.commit.verification;
        if !verification.verified {
            return match verification.reason.as_str() {
                "unsigned" => "none".to_string(),
                reason => format!("not verified by GitHub ({})", printable(reason)),
            };
        }
        match self
            .committer
            .as_ref()
            .map(|account| account.login.as_str())
        {
            Some("web-flow") => {
                "GitHub's own, for a commit made on the site or through its API".to_string()
            }
            Some(login) => format!(
                "verified by GitHub: a key of the account {}",
                printable(login)
            ),
            None => "verified by GitHub".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }

    #[test]
    fn roles_are_the_environments_and_sets_of_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                "mise.toml",
                "mise.mac.toml",
                "mise.local.toml",
                "mise.mac.local.toml",
                "mise.desk.local.toml",
                "mise.a b.toml",
                "mise.lock",
                ".mise.linux.toml",
                "mise/config.work.toml",
                ".config/mise/conf.d/tools/mise.ci.toml",
                ".config/mise/conf.d/tools.v2.toml",
                ".config/mise/conf.d/.disabled/mise.hidden.toml",
            ],
        );
        let mut miserc = Miserc {
            env_sets: IndexMap::from([(
                "mac-ci".to_string(),
                vec!["mac".to_string(), "unattended".to_string()],
            )]),
            ..Default::default()
        };
        let roles = find_roles(dir.path(), None, &miserc);
        assert_eq!(
            roles.keys().collect::<Vec<_>>(),
            ["ci", "linux", "mac", "mac-ci", "work"]
        );
        assert_eq!(roles["mac-ci"], "mac + unattended");
        assert_eq!(roles["mac"], "mise.mac.toml");
        for name in ["v2", "desk"] {
            assert!(
                has_unlisted_config(dir.path(), None, &miserc, name),
                "{name}"
            );
        }
        assert!(!has_unlisted_config(dir.path(), None, &miserc, "mca"));
        assert_eq!(
            unknown_role("mca", &roles),
            r#"the repository has no role "mca"; it has: ci, linux, mac, mac-ci, work"#
        );

        miserc.env_conf_d = true;
        assert!(find_roles(dir.path(), None, &miserc).contains_key("v2"));
    }

    #[test]
    fn a_config_dir_adds_its_roles_to_those_of_the_project() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                "mise.other.toml",
                "dot/mise/config.work.toml",
                "dot/mise/mise.home.toml",
                "dot/mise/conf.d/a.ci.toml",
            ],
        );
        let config_dir = Some(Path::new("dot/mise"));
        let roles = |miserc: &Miserc| {
            find_roles(dir.path(), config_dir, miserc)
                .into_keys()
                .collect::<Vec<_>>()
        };
        assert_eq!(roles(&Miserc::default()), ["home", "other", "work"]);
        let miserc = Miserc {
            global_env_conf_d: true,
            ..Default::default()
        };
        assert_eq!(roles(&miserc), ["ci", "home", "other", "work"]);
    }

    #[test]
    fn fragments_name_their_environment_last() {
        for (file, env) in [
            ("packages.mac.toml", Some("mac")),
            ("packages.mac.local.toml", Some("mac.local")),
            ("tools.linux.x64.toml", Some("linux.x64")),
            ("packages.toml", None),
            (".mac.toml", None),
            ("packages.mac.md", None),
        ] {
            assert_eq!(env_of_fragment(file).as_deref(), env, "{file}");
        }
    }

    #[test]
    fn miserc_is_read_only_as_plain_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".miserc.toml");
        let read = |text: &str| {
            std::fs::write(&path, text).unwrap();
            read_miserc(dir.path(), None, &MachineEnvironments::default())
        };
        let miserc = read("env = ['x']\n[env_sets]\na = ['b']\n");
        assert_eq!(miserc.env.unwrap(), ["x"]);
        assert_eq!(miserc.env_sets["a"], ["b"]);
        assert!(!miserc.unread);
        assert_eq!(read("").env, None);

        // left for the normal loader: it renders templates and has the limits
        assert!(read("env = [\"{{ exec(command='touch ran') }}\"]").unread);
        assert!(read("{% if true %}env = ['a']{% endif %}").unread);
        let commented = read("# {% if false %}\nenv = ['a']\n# {% endif %}\n");
        assert!(commented.unread);
        assert_eq!(commented.env, None);
        assert!(read(&"#".repeat(MISERC_MAX_BYTES as usize + 1)).unread);
    }

    #[cfg(unix)]
    #[test]
    fn miserc_is_not_read_through_a_link_out_of_the_checkout() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("miserc.toml"), "env = ['secret']").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".config")).unwrap();
        let miserc = read_miserc(dir.path(), None, &MachineEnvironments::default());
        assert!(miserc.unread);
        assert_eq!(miserc.env, None);

        write(
            outside.path(),
            &["mise.secret.toml", "mise/config.secret.toml"],
        );
        let miserc = Miserc::default();
        assert!(find_roles(dir.path(), None, &miserc).is_empty());
        let config_dir = Some(Path::new(".config/mise"));
        assert!(find_roles(dir.path(), config_dir, &miserc).is_empty());
    }

    #[test]
    fn config_above_the_run_counts() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                "mise.mine.toml",
                "a/.config/mise/config.b.local.toml",
                "a/.config/mise/conf.d/team/mise.work.toml",
                "a/mise/conf.d/tools.ci.toml",
            ],
        );
        let run_dir = dir.path().join("a/not-there-yet");
        let above = crate::config::environment_file_above;
        for name in ["mine", "b", "work", "ci"] {
            assert!(above(&run_dir, name), "{name}");
        }
        assert!(!above(&run_dir, "mnie"));
        // the run's own directory is the checkout, which is looked at apart
        assert!(!above(dir.path(), "mine"));
    }

    #[cfg(unix)]
    #[test]
    fn links_above_a_future_checkout_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(
            future_path(&root.join("link/new/checkout")).unwrap(),
            root.join("real/new/checkout")
        );
        assert_eq!(future_path(&root.join("link")).unwrap(), root.join("real"));
    }

    #[test]
    fn miserc_files_have_the_precedence_of_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let names = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        write(".miserc.local.toml", "env = []");
        write(
            ".miserc.toml",
            "env = ['mac']\n[env_sets]\na = ['b']\nmine = ['c']\n",
        );
        let mut machine = MachineEnvironments {
            env_sets: IndexMap::from([("mine".to_string(), vec!["other".to_string()])]),
            ..Default::default()
        };
        let miserc = read_miserc(dir.path(), None, &machine);
        assert_eq!(miserc.env, names(&[]));
        assert_eq!(miserc.env_sets.keys().collect::<Vec<_>>(), ["a"]);

        // what the machine selects stays, and comes first
        machine.env = names(&["base"]);
        write(".miserc.local.toml", "");
        assert_eq!(
            read_miserc(dir.path(), None, &machine).env,
            names(&["base", "mac"])
        );

        // a default above the checkout counts only if the repository has none
        machine.above.env = names(&["above"]);
        assert_eq!(
            read_miserc(dir.path(), None, &machine).env,
            names(&["base", "mac"])
        );
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            read_miserc(empty.path(), None, &machine).env,
            names(&["base", "above"])
        );

        // a config directory is the global one, with its own local file
        write(
            "dot/miserc.toml",
            "env = ['shared']\n[env_sets]\ns = ['x']\n",
        );
        write("dot/miserc.local.toml", "env = ['local']");
        let miserc = read_miserc(dir.path(), Some(Path::new("dot")), &machine);
        assert_eq!(miserc.env, names(&["local", "mac"]));
        assert_eq!(miserc.env_sets.keys().collect::<Vec<_>>(), ["s", "a"]);
    }

    #[test]
    fn repository_text_cannot_rewrite_the_question() {
        assert_eq!(
            printable("a\x1b[2Jb\r\u{202e}c"),
            "a\u{fffd}[2Jb\u{fffd}\u{fffd}c"
        );
    }

    #[test]
    fn signature_names_the_signer() {
        let signature = |json: &str| {
            serde_json::from_str::<RemoteCommit>(json)
                .unwrap()
                .signature()
        };
        assert_eq!(
            signature(
                r#"{"commit":{"verification":{"verified":true,"reason":"valid"}},"committer":{"login":"you"}}"#
            ),
            "verified by GitHub: a key of the account you"
        );
        assert!(
            signature(
                r#"{"commit":{"verification":{"verified":true,"reason":"valid"}},"committer":{"login":"web-flow"}}"#
            )
            .starts_with("GitHub's own")
        );
        assert_eq!(
            signature(
                r#"{"commit":{"verification":{"verified":false,"reason":"unsigned"}},"committer":null}"#
            ),
            "none"
        );
    }

    #[test]
    fn github_urls_name_their_repository() {
        for url in [
            "https://github.com/You/setup.git",
            "https://github.com/you/setup",
            "git@github.com:you/setup.git",
        ] {
            assert_eq!(
                github_repository(url).as_deref(),
                Some("you/setup"),
                "{url}"
            );
        }
        for url in ["https://example.com/you/setup.git", "/srv/setup"] {
            assert_eq!(github_repository(url), None, "{url}");
        }
    }
}
