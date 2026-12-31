//! `mise bootstrap --from <repo> --review`: show whose code is about to run and
//! ask before mise loads any of it, then show what it would change and ask again.
//!
//! Everything up to the first question only reads files and Git metadata of the
//! checkout. Loading the configuration can already run code from it, such as a
//! template's `exec()`, so even the preview waits for that answer.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use demand::{DemandOption, Select};
use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail, err};
use serde::Deserialize;

use super::source::git_stdout;
use crate::config::miserc;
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
/// `None` when the answer was no.
pub(super) async fn approve_source(
    url: &str,
    git_ref: Option<&str>,
    checkout: &Path,
    config_dir: Option<&Path>,
    edited: bool,
) -> Result<Option<Role>> {
    let global = Global::load(config_dir);
    let miserc = read_miserc(checkout, config_dir, &global.sets);
    let roles = find_roles(checkout, config_dir, &miserc.env_sets);
    let args = crate::env::ARGS.read().unwrap().clone();
    let role = if let Some(names) = crate::env::arg_environment(&args) {
        // `-E mca` would otherwise apply only the parts that need no role
        for name in &names {
            // a miserc that is not read yet may declare the name as a set
            if !miserc.unread
                && !roles.contains_key(name)
                && !global.sets.contains_key(name)
                && !has_unlisted_config(checkout, config_dir, name)
            {
                bail!("{}", unknown_role(name, &roles));
            }
        }
        Role::Selected(names)
    } else if let Some(names) = crate::env::explicit_environment(&args) {
        Role::Selected(names)
    } else if let Some(names) = miserc.env {
        // as the loader does: a project adds to what the machine selects
        let names: IndexSet<String> = global.env.into_iter().chain(names).collect();
        Role::Selected(names.into_iter().collect())
    } else if roles.is_empty() || miserc.unread {
        Role::Selected(global.env)
    } else {
        match pick_role(&roles)? {
            Some(name) => Role::Picked(name),
            None => Role::Selected(global.env),
        }
    };

    let commit = Commit::read(checkout)?;
    let signature = match github_repository(url) {
        Some(repo) => match fetch_commit(&repo, &commit.sha).await {
            Ok(remote) => remote.signature(),
            Err(err) => format!("could not be checked: {}", printable(&format!("{err:#}"))),
        },
        None => "not checked: the repository is not on github.com".to_string(),
    };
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
    if edited {
        lines.push((
            "local edits",
            "yes: files in your checkout differ from its commit".to_string(),
        ));
    }
    lines.push((
        "role",
        match &role {
            Role::Selected(names) if !names.is_empty() => names
                .iter()
                .map(|name| printable(name))
                .collect::<Vec<_>>()
                .join(", "),
            Role::Picked(name) => name.clone(),
            _ if miserc.unread => "whatever the repository selects".to_string(),
            _ => "none".to_string(),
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

/// What this machine's own miserc files select. A repository cannot drop these
/// environments or redefine these sets.
#[derive(Default)]
struct Global {
    env: Vec<String>,
    sets: IndexMap<String, Vec<String>>,
}

impl Global {
    /// Nothing with `--config-dir`, which puts the checkout's own directory in
    /// the place of the global one.
    fn load(config_dir: Option<&Path>) -> Self {
        if config_dir.is_some() {
            return Self::default();
        }
        Self {
            env: miserc::get_global_env().cloned().unwrap_or_default(),
            sets: miserc::get_global_env_sets().cloned().unwrap_or_default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct Miserc {
    /// An empty list is a selection as well: no environment.
    env: Option<Vec<String>>,
    #[serde(default)]
    env_sets: IndexMap<String, Vec<String>>,
    /// A file was left for the normal loader, after the approval.
    #[serde(skip)]
    unread: bool,
}

/// More than any real miserc file; the normal loader has limits of its own.
const MISERC_MAX_BYTES: u64 = 64 * 1024;

/// The project miserc files of the checkout, read as plain TOML: rendering
/// their templates is loading configuration, which nobody has approved yet. A
/// file that needs it is left unread.
fn read_miserc(
    checkout: &Path,
    config_dir: Option<&Path>,
    global_sets: &IndexMap<String, Vec<String>>,
) -> Miserc {
    let paths = match config_dir {
        Some(dir) => vec![checkout.join(dir).join("miserc.toml")],
        None => [".miserc.local.toml", ".miserc.toml", ".config/miserc.toml"]
            .iter()
            .map(|name| checkout.join(name))
            .collect(),
    };
    let mut merged = Miserc::default();
    for path in paths.iter().filter(|path| path.symlink_metadata().is_ok()) {
        let Some(miserc) = parse_miserc(checkout, path) else {
            merged.unread = true;
            continue;
        };
        // the first file has the highest precedence
        merged.env = merged.env.or(miserc.env);
        for (name, members) in miserc.env_sets {
            if !global_sets.contains_key(&name) {
                merged.env_sets.entry(name).or_insert(members);
            }
        }
    }
    merged
}

/// `None` for a file that is not plain TOML of the repository's own. A link out
/// of the checkout could show a private file, so it is not followed, and no
/// error from here quotes what a file holds.
fn parse_miserc(checkout: &Path, path: &Path) -> Option<Miserc> {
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
    let miserc: Miserc = toml::from_str(&text).ok()?;
    let templated = |name: &String| name.contains("{{") || name.contains("{%");
    let mut names = miserc
        .env
        .iter()
        .flatten()
        .chain(miserc.env_sets.values().flatten());
    (!names.any(templated)).then_some(miserc)
}

/// The directories that hold `config.<env>.toml` and `conf.d/`, and the
/// prefixes of `<prefix>.<env>.toml` files.
fn config_locations(config_dir: Option<&Path>) -> (Vec<std::path::PathBuf>, Vec<&'static str>) {
    match config_dir {
        Some(dir) => (vec![dir.to_path_buf()], vec![]),
        None => (
            vec![".config/mise".into(), "mise".into(), ".mise".into()],
            vec![".config/mise", "mise", ".mise"],
        ),
    }
}

/// The `<env>` part of the config files in the checkout that have one, and the
/// file. It still ends in `.local` for a file of one machine.
fn environment_files(checkout: &Path, config_dir: Option<&Path>) -> Vec<(String, String)> {
    let mut found = vec![];
    let mut scan = |dir: &Path, prefix: &str| {
        for file_name in file_names(&checkout.join(dir)) {
            if let Some(env) = env_of(&file_name, prefix) {
                let file = dir.join(&file_name).display().to_string();
                found.push((env.to_string(), file));
            }
        }
    };
    let (dirs, prefixes) = config_locations(config_dir);
    for prefix in prefixes {
        let path = Path::new(prefix);
        let dir = path.parent().unwrap_or(Path::new(""));
        scan(dir, path.file_name().unwrap().to_str().unwrap());
    }
    for dir in &dirs {
        scan(dir, "config");
        if config_dir.is_some() {
            // the global config directory takes this name as well
            scan(dir, "mise");
        }
        let conf_d = dir.join("conf.d");
        for name in file_names(&checkout.join(&conf_d)) {
            scan(&conf_d.join(name), "mise");
        }
    }
    found
}

/// Empty for anything but a directory that can be read.
fn file_names(dir: &Path) -> Vec<String> {
    dir.read_dir()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// `<env>` in `<prefix>.<env>.toml`.
fn env_of<'a>(file_name: &'a str, prefix: &str) -> Option<&'a str> {
    file_name
        .strip_prefix(prefix)?
        .strip_prefix('.')?
        .strip_suffix(".toml")
}

/// What the menu offers: sets, and environments with a config file of their
/// own. A `.local` file belongs to one machine, so it offers nothing.
fn find_roles(
    checkout: &Path,
    config_dir: Option<&Path>,
    env_sets: &IndexMap<String, Vec<String>>,
) -> Roles {
    let sets = env_sets
        .iter()
        .map(|(name, members)| (name.clone(), members.join(" + ")));
    let files = environment_files(checkout, config_dir)
        .into_iter()
        .filter(|(env, _)| env != "local" && !env.ends_with(".local"));
    let mut roles = Roles::new();
    for (name, source) in sets.chain(files) {
        if is_role_name(&name) {
            roles.entry(name).or_insert_with(|| printable(&source));
        }
    }
    roles
}

/// Whether `-E <name>` selects a file that the menu leaves out: one that ends
/// in `.local.toml`, or a fragment `conf.d/<any>.<name>.toml`. Those fragments
/// select an environment only with `env_conf_d`, and a name such as
/// `tools.v2.toml` is not a role.
fn has_unlisted_config(checkout: &Path, config_dir: Option<&Path>, name: &str) -> bool {
    let local = format!("{name}.local");
    let suffixes = [format!(".{name}.toml"), format!(".{local}.toml")];
    environment_files(checkout, config_dir)
        .iter()
        .any(|(env, _)| *env == local)
        || config_locations(config_dir).0.iter().any(|dir| {
            file_names(&checkout.join(dir).join("conf.d"))
                .iter()
                .any(|file| {
                    suffixes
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
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            let reorders = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
            if c.is_control() || reorders { '\u{fffd}' } else { c }
        })
        .take(200)
        .collect()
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

async fn fetch_commit(repo: &str, sha: &str) -> Result<RemoteCommit> {
    let api_url = crate::github::API_URL;
    let url = format!("{api_url}/repos/{repo}/commits/{sha}");
    let headers = crate::github::get_headers(&url, api_url)?;
    crate::http::HTTP_FETCH
        .json_with_headers(&url, &headers)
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
            ],
        );
        let sets = IndexMap::from([(
            "mac-ci".to_string(),
            vec!["mac".to_string(), "unattended".to_string()],
        )]);
        let roles = find_roles(dir.path(), None, &sets);
        assert_eq!(
            roles.keys().collect::<Vec<_>>(),
            ["ci", "linux", "mac", "mac-ci", "work"]
        );
        assert_eq!(roles["mac-ci"], "mac + unattended");
        assert_eq!(roles["mac"], "mise.mac.toml");
        for name in ["v2", "desk"] {
            assert!(has_unlisted_config(dir.path(), None, name), "{name}");
        }
        assert!(!has_unlisted_config(dir.path(), None, "mca"));
        assert_eq!(
            unknown_role("mca", &roles),
            r#"the repository has no role "mca"; it has: ci, linux, mac, mac-ci, work"#
        );
    }

    #[test]
    fn a_config_dir_offers_only_its_own_roles() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                "mise.other.toml",
                "dot/mise/config.work.toml",
                "dot/mise/mise.home.toml",
            ],
        );
        let roles = find_roles(dir.path(), Some(Path::new("dot/mise")), &IndexMap::new());
        assert_eq!(roles.keys().collect::<Vec<_>>(), ["home", "work"]);
    }

    #[test]
    fn miserc_is_read_only_as_plain_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".miserc.toml");
        let read = |text: &str| {
            std::fs::write(&path, text).unwrap();
            read_miserc(dir.path(), None, &IndexMap::new())
        };
        let miserc = read("env = ['x']\n[env_sets]\na = ['b']\n");
        assert_eq!(miserc.env.unwrap(), ["x"]);
        assert_eq!(miserc.env_sets["a"], ["b"]);
        assert!(!miserc.unread);
        assert_eq!(read("").env, None);

        // left for the normal loader: it renders templates and has the limits
        assert!(read("env = [\"{{ exec(command='touch ran') }}\"]").unread);
        assert!(read("{% if true %}env = ['a']{% endif %}").unread);
        assert!(read(&"#".repeat(MISERC_MAX_BYTES as usize + 1)).unread);
    }

    #[cfg(unix)]
    #[test]
    fn miserc_is_not_read_through_a_link_out_of_the_checkout() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("miserc.toml"), "env = ['secret']").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".config")).unwrap();
        let miserc = read_miserc(dir.path(), None, &IndexMap::new());
        assert!(miserc.unread);
        assert_eq!(miserc.env, None);
    }

    #[test]
    fn miserc_files_have_the_precedence_of_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".miserc.local.toml"), "env = []").unwrap();
        std::fs::write(
            dir.path().join(".miserc.toml"),
            "env = ['mac']\n[env_sets]\na = ['b']\nmine = ['c']\n",
        )
        .unwrap();
        let global = IndexMap::from([("mine".to_string(), vec!["other".to_string()])]);
        let miserc = read_miserc(dir.path(), None, &global);
        assert_eq!(miserc.env, Some(vec![]));
        assert_eq!(miserc.env_sets.keys().collect::<Vec<_>>(), ["a"]);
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
