//! `mise bootstrap --from <repo> --review`: show whose code is about to run and
//! ask before mise loads any of it, then show what it would change and ask again.
//!
//! Everything up to the first question only reads files and Git metadata of the
//! checkout. Loading the configuration can already run code from it, such as a
//! template's `exec()`, so even the preview waits for that answer.

use std::collections::BTreeMap;
use std::path::Path;

use demand::{DemandOption, Select};
use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail, err};
use serde::Deserialize;

use super::source::git_stdout;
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
    None,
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
) -> Result<Option<Role>> {
    let miserc = read_miserc(checkout, config_dir)?;
    let roles = find_roles(checkout, config_dir, &miserc.env_sets);
    let args = crate::env::ARGS.read().unwrap().clone();
    let role = if let Some(names) = crate::env::arg_environment(&args) {
        // `-E mca` would otherwise apply only the parts that need no role
        for name in &names {
            if !roles.contains_key(name) && !has_flat_fragment(checkout, config_dir, name) {
                bail!("{}", unknown_role(name, &roles));
            }
        }
        Role::Selected(names)
    } else if let Some(names) = crate::env::explicit_environment(&args) {
        Role::Selected(names)
    } else if !miserc.env.is_empty() {
        Role::Selected(miserc.env)
    } else if roles.is_empty() {
        Role::None
    } else {
        pick_role(&roles)?
    };

    let commit = Commit::read(checkout)?;
    let signature = match github_repository(url) {
        Some(repo) => match fetch_commit(&repo, &commit.sha).await {
            Ok(remote) => remote.signature(),
            Err(err) => format!("could not be checked: {}", printable(&format!("{err:#}"))),
        },
        None => "not checked: the repository is not on github.com".to_string(),
    };
    let edited = git_stdout(checkout, ["status", "--porcelain"]).is_none_or(|out| !out.is_empty());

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
            "yes: files in the checkout differ from this commit".to_string(),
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
            _ => "none".to_string(),
        },
    ));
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

fn pick_role(roles: &Roles) -> Result<Role> {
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
            .description("only what applies to every machine"),
    );
    ctrlc::show_cursor_after_ctrl_c();
    match select.run() {
        Ok("") => Ok(Role::None),
        Ok(name) => Ok(Role::Picked(name.to_string())),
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

#[derive(Debug, Default, Deserialize)]
struct Miserc {
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    env_sets: IndexMap<String, Vec<String>>,
}

/// The project miserc files of the checkout, read as plain TOML: rendering
/// their templates is loading configuration, which nobody has approved yet.
fn read_miserc(checkout: &Path, config_dir: Option<&Path>) -> Result<Miserc> {
    let paths = match config_dir {
        Some(dir) => vec![checkout.join(dir).join("miserc.toml")],
        None => [".miserc.local.toml", ".miserc.toml", ".config/miserc.toml"]
            .iter()
            .map(|name| checkout.join(name))
            .collect(),
    };
    let mut merged = Miserc::default();
    for path in paths.iter().filter(|path| path.is_file()) {
        let text = std::fs::read_to_string(path)?;
        let miserc: Miserc =
            toml::from_str(&text).wrap_err_with(|| format!("could not read {}", path.display()))?;
        if merged.env.is_empty() {
            merged.env = miserc.env;
        }
        for (name, members) in miserc.env_sets {
            merged.env_sets.entry(name).or_insert(members);
        }
    }
    Ok(merged)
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

/// Every name `-E` can select in the checkout: sets, and environments with a
/// config file of their own.
fn find_roles(
    checkout: &Path,
    config_dir: Option<&Path>,
    env_sets: &IndexMap<String, Vec<String>>,
) -> Roles {
    let mut roles = Roles::new();
    let mut add = |name: &str, source: String| {
        if is_role_name(name) {
            roles.entry(name.to_string()).or_insert(source);
        }
    };
    for (name, members) in env_sets {
        add(name, printable(&members.join(" + ")));
    }
    let (dirs, prefixes) = config_locations(config_dir);
    let mut scan = |dir: &Path, prefix: &str| {
        let Ok(entries) = checkout.join(dir).read_dir() else {
            return;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str().and_then(|name| env_of(name, prefix)) else {
                continue;
            };
            let source = dir.join(&file_name).display().to_string();
            add(name, printable(source.trim_start_matches("./")));
        }
    };
    for prefix in prefixes {
        let path = Path::new(prefix);
        let dir = path.parent().unwrap_or(Path::new(""));
        scan(dir, path.file_name().unwrap().to_str().unwrap());
    }
    for dir in &dirs {
        scan(dir, "config");
        let conf_d = dir.join("conf.d");
        for entry in checkout
            .join(&conf_d)
            .read_dir()
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry.path().is_dir() {
                scan(&conf_d.join(entry.file_name()), "mise");
            }
        }
    }
    roles
}

/// `<env>` in `<prefix>.<env>.toml`. A `.local` file belongs to one machine, so
/// it offers nothing.
fn env_of<'a>(file_name: &'a str, prefix: &str) -> Option<&'a str> {
    let env = file_name
        .strip_prefix(prefix)?
        .strip_prefix('.')?
        .strip_suffix(".toml")?;
    (env != "local" && !env.ends_with(".local")).then_some(env)
}

/// Whether `conf.d/<any>.<name>.toml` exists. Those fragments select an
/// environment only with `env_conf_d`, and a name such as `tools.v2.toml` is
/// not a role, so the menu leaves them out and `-E` accepts them.
fn has_flat_fragment(checkout: &Path, config_dir: Option<&Path>, name: &str) -> bool {
    let suffix = format!(".{name}.toml");
    config_locations(config_dir).0.iter().any(|dir| {
        checkout
            .join(dir)
            .join("conf.d")
            .read_dir()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|file| file.len() > suffix.len() && file.ends_with(&suffix))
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
    /// Whose key signed the commit, as GitHub verified it. GitHub's own key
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
            Some(login) => format!("verified by GitHub: signed by {}", printable(login)),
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
        assert!(has_flat_fragment(dir.path(), None, "v2"));
        assert!(!has_flat_fragment(dir.path(), None, "mca"));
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
            &["mise.other.toml", "dot/mise/config.work.toml"],
        );
        let roles = find_roles(dir.path(), Some(Path::new("dot/mise")), &IndexMap::new());
        assert_eq!(roles.keys().collect::<Vec<_>>(), ["work"]);
    }

    #[test]
    fn miserc_is_read_without_rendering_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".miserc.toml"),
            "env = [\"{{ exec(command='touch ran') }}\"]\n[env_sets]\na = [\"b\"]\n",
        )
        .unwrap();
        let miserc = read_miserc(dir.path(), None).unwrap();
        assert_eq!(miserc.env, ["{{ exec(command='touch ran') }}"]);
        assert_eq!(miserc.env_sets["a"], ["b"]);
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
            "verified by GitHub: signed by you"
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
