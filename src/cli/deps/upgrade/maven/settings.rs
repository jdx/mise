//! The parts of Maven's settings.xml that say where packages come from: mirrors,
//! logins and the repositories of active profiles.
//! <https://maven.apache.org/settings.html>
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr};
use roxmltree::Node;

use super::super::tools::Tools;
use super::super::xml;
use super::pom;
use super::repo::{Login, Place, Repo};

struct Mirror {
    id: String,
    url: String,
    of: Vec<String>,
}

#[derive(Default)]
pub(super) struct Settings {
    mirrors: Vec<Mirror>,
    logins: BTreeMap<String, Login>,
    active: Vec<String>,
    pub repositories: pom::Repositories,
}

/// `text` with the variables it names as `${env.NAME}`, or None when one is not
/// set or is something else.
fn expand(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut expanded = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        let (name, after) = after.split_once('}')?;
        expanded.push_str(before);
        expanded.push_str(&env(name.strip_prefix("env.")?)?);
        rest = after;
    }
    expanded.push_str(rest);
    Some(expanded)
}

fn is_local(place: &Place) -> bool {
    match place {
        Place::Folder(_) => true,
        Place::Remote(url) => matches!(url.host_str(), Some("localhost" | "127.0.0.1")),
        Place::Unknown(_) => false,
    }
}

impl Mirror {
    /// Whether it is for `repo`, with a pattern or only by its id.
    fn is_for(&self, repo: &Repo, patterns: bool) -> bool {
        let is_http = matches!(&repo.place, Place::Remote(url) if url.scheme() == "http");
        let mut found = false;
        for pattern in &self.of {
            if let Some(id) = pattern.strip_prefix('!') {
                if id == repo.id {
                    return false;
                }
                continue;
            }
            found |= *pattern == repo.id
                || patterns
                    && match pattern.as_str() {
                        "*" => true,
                        "external:*" => !is_local(&repo.place),
                        "external:http:*" => is_http && !is_local(&repo.place),
                        _ => false,
                    };
        }
        found
    }
}

impl Settings {
    /// Reads `text`, in which the profiles in `active` are active too.
    fn parse(text: &str, env: &dyn Fn(&str) -> Option<String>, active: &[String]) -> Result<Self> {
        let doc = xml::parse(text)?;
        let root = doc.root_element();
        let mut settings = Self::default();
        let value = |node: Node, name: &str| {
            let child = node.children().find(|c| c.tag_name().name() == name)?;
            expand(child.text()?.trim(), env)
        };
        let entries = |list: &'static str, name: &'static str| {
            xml::children(root, list).flat_map(move |list| xml::children(list, name))
        };
        for mirror in entries("mirrors", "mirror") {
            let id = value(mirror, "id").unwrap_or_default();
            // One mise cannot read still has what it mirrors.
            let url = xml::children(mirror, "url").next();
            let url = value(mirror, "url")
                .or_else(|| Some(url?.text()?.trim().to_string()))
                .unwrap_or_default();
            // Maven's own settings have one like that for plain HTTP.
            let url = match value(mirror, "blocked").as_deref() {
                Some("true") => "blocked".into(),
                _ => url,
            };
            let of = value(mirror, "mirrorOf").unwrap_or_default();
            let of = of.split(',').map(|id| id.trim().to_string()).collect();
            settings.mirrors.push(Mirror { id, url, of });
        }
        for server in entries("servers", "server") {
            let Some(id) = value(server, "id") else {
                continue;
            };
            let mut login = Login::default();
            if let (Some(user), Some(password)) =
                (value(server, "username"), value(server, "password"))
            {
                // One in braces is encrypted, for Maven on this machine.
                if !(password.starts_with('{') && password.ends_with('}')) {
                    login = Login::basic(&user, &password);
                }
            }
            let headers = xml::children(server, "configuration")
                .flat_map(|node| xml::children(node, "httpHeaders"))
                .flat_map(|node| xml::children(node, "property"));
            for header in headers {
                if let (Some(name), Some(value)) = (value(header, "name"), value(header, "value")) {
                    login.add(&name, &value);
                }
            }
            settings.logins.insert(id, login);
        }
        let own = entries("activeProfiles", "activeProfile");
        let own = own.filter_map(|node| Some(node.text()?.trim().to_string()));
        settings.active = own.chain(active.iter().cloned()).collect();
        for profile in entries("profiles", "profile") {
            // By the machine or a property, which mise does not work out, counts as
            // active: without its repositories, the name of a private package could
            // go to a public one.
            let by_itself = xml::children(profile, "activation")
                .flat_map(|node| node.children().filter(Node::is_element))
                .any(|node| {
                    node.tag_name().name() != "activeByDefault"
                        || node.text().is_some_and(|text| text.trim() == "true")
                });
            if by_itself || value(profile, "id").is_some_and(|id| settings.active.contains(&id)) {
                let expanded = |url: &str| expand(url, env).unwrap_or_else(|| url.to_string());
                let found = pom::repositories(profile, &expanded);
                settings.repositories.extend(found);
            }
        }
        Ok(settings)
    }

    /// Adds what `other` has and this one does not.
    fn extend(&mut self, other: Self) {
        for mirror in other.mirrors {
            if !self.mirrors.iter().any(|known| known.id == mirror.id) {
                self.mirrors.push(mirror);
            }
        }
        for (id, login) in other.logins {
            self.logins.entry(id).or_insert(login);
        }
        self.repositories.inherit(other.repositories);
    }

    /// The settings of the user and those of the Maven installation, or the ones
    /// `.mvn/maven.config` names instead.
    pub(super) fn read(root: &Path, tools: &Tools) -> Result<Self> {
        let config = std::fs::read_to_string(root.join(".mvn/maven.config")).unwrap_or_default();
        let user = match named(&config, ["-s", "--settings"]) {
            Some(path) => Some(root.join(path)),
            None => Some(crate::dirs::HOME.join(".m2/settings.xml")).filter(|p| p.is_file()),
        };
        let global = match named(&config, ["-gs", "--global-settings"]) {
            Some(path) => Some(root.join(path)),
            None => installed(tools),
        };
        let mut settings = Self {
            active: profiles(&config),
            ..Self::default()
        };
        for path in [user, global].into_iter().flatten() {
            let read = || -> Result<Self> {
                let (text, _) = xml::decoded(std::fs::read(&path)?);
                Self::parse(&text, &|name| tools.var(name), &settings.active)
            };
            let read = read().wrap_err_with(|| format!("reading {}", path.display()))?;
            let active = read.active.clone();
            settings.extend(read);
            settings.active = active;
        }
        Ok(settings)
    }

    /// `repo` as Maven reaches it: through its mirror, and with a login.
    pub(super) fn applied(&self, mut repo: Repo) -> Repo {
        let mut mirrors = self.mirrors.iter();
        let named = mirrors.clone().find(|mirror| mirror.is_for(&repo, false));
        if let Some(mirror) = named.or_else(|| mirrors.find(|mirror| mirror.is_for(&repo, true))) {
            repo = Repo::new(&mirror.id, &mirror.url);
        }
        if let Some(login) = self.logins.get(&repo.id) {
            repo.login = login.clone();
        }
        repo
    }
}

/// The settings that came with the Maven the project would run.
fn installed(tools: &Tools) -> Option<PathBuf> {
    let program = tools.program("mvn");
    let program = program.and_then(|path| dunce::canonicalize(path).ok());
    let home = program.and_then(|path| Some(path.parent()?.parent()?.to_owned()));
    let named = ["MAVEN_HOME", "M2_HOME"].map(|name| tools.var(name).map(PathBuf::from));
    let homes = [home].into_iter().chain(named).flatten();
    // Homebrew has it one level down.
    let files = homes.flat_map(|home| {
        ["conf/settings.xml", "libexec/conf/settings.xml"].map(|file| home.join(file))
    });
    files.into_iter().find(|file| file.is_file())
}

/// The profiles that a maven.config turns on.
fn profiles(config: &str) -> Vec<String> {
    let mut args = config.split_whitespace();
    let mut profiles = vec![];
    while let Some(arg) = args.next() {
        let list = match arg {
            "-P" | "--activate-profiles" => args.next(),
            _ => arg
                .strip_prefix("--activate-profiles=")
                .or(arg.strip_prefix("-P")),
        };
        let names = list.into_iter().flat_map(|list| list.split(','));
        let names = names.filter(|name| !name.starts_with(['-', '!']));
        profiles.extend(names.map(|name| name.trim_start_matches(['+', '?']).to_string()));
    }
    profiles
}

/// The settings file that a maven.config names with one of `flags`.
fn named(config: &str, flags: [&str; 2]) -> Option<PathBuf> {
    let mut args = config.split_whitespace();
    while let Some(arg) = args.next() {
        if flags.contains(&arg) {
            return args.next().map(PathBuf::from);
        }
        let value = |flag: &&str| arg.strip_prefix(*flag)?.strip_prefix('=');
        if let Some(path) = flags.iter().find_map(value) {
            return Some(path.into());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = r#"<settings xmlns="http://maven.apache.org/SETTINGS/1.2.0">
  <mirrors>
    <mirror><id>all</id><mirrorOf>external:*,!open</mirrorOf><url>https://all.example/m2</url></mirror>
    <mirror><id>one</id><mirrorOf>central</mirrorOf><url>https://one.example/m2</url></mirror>
  </mirrors>
  <servers>
    <server><id>one</id><username>me</username><password>${env.TOKEN}</password></server>
    <server><id>open</id><username>me</username><password>{abc=}</password></server>
  </servers>
  <profiles>
    <profile><id>on</id><repositories><repository><id>corp</id><url>https://corp.example/m2</url></repository></repositories></profile>
    <profile><id>off</id><repositories><repository><id>other</id><url>https://other.example/m2</url></repository></repositories></profile>
  </profiles>
  <activeProfiles><activeProfile>on</activeProfile></activeProfiles>
</settings>"#;

    #[test]
    fn a_mirror_takes_the_place_of_a_repository() {
        let env = |name: &str| (name == "TOKEN").then(|| "secret".to_string());
        let settings = Settings::parse(SETTINGS, &env, &[]).unwrap();
        let applied = |id: &str, url: &str| settings.applied(Repo::new(id, url));
        let central = settings.applied(Repo::central());
        assert_eq!(central.id, "one");
        assert!(central.login == Login::basic("me", "secret"));
        assert_eq!(applied("corp", "https://corp.example").id, "all");
        assert_eq!(applied("here", "http://localhost:8081").id, "here");
        let open = applied("open", "https://open.example");
        assert!(open.id == "open" && open.login == Login::default());
        let ids = settings.repositories.packages.iter().map(|repo| &repo.id);
        assert_eq!(ids.collect::<Vec<_>>(), ["corp"]);
    }

    #[test]
    fn the_user_comes_before_the_installation() {
        let read = |text: &str, active: &[String]| Settings::parse(text, &|_| None, active);
        let mirrors = |id: &str, url: &str| {
            format!(
                "<settings><mirrors><mirror><id>{id}</id><mirrorOf>*</mirrorOf><url>{url}</url></mirror></mirrors></settings>"
            )
        };
        let mut user = read(&mirrors("a", "https://user.example"), &[]).unwrap();
        user.extend(read(&mirrors("a", "https://global.example"), &[]).unwrap());
        let repo = user.applied(Repo::central());
        assert!(repo.place == Repo::new("a", "https://user.example").place);
        // The user can turn on a profile that the installation has.
        let global = read(SETTINGS, &["off".into()]).unwrap();
        assert_eq!(global.repositories.packages.len(), 2);
        let blocked = "<settings><mirrors><mirror><id>no</id><mirrorOf>external:http:*</mirrorOf><url>http://0.0.0.0/</url><blocked>true</blocked></mirror></mirrors></settings>";
        let blocked = read(blocked, &[]).unwrap();
        let repo = blocked.applied(Repo::new("x", "http://corp.example"));
        assert!(matches!(repo.place, Place::Unknown(_)));
        assert!(blocked.applied(Repo::central()).is_public());
    }

    #[test]
    fn a_profile_can_be_on_without_being_listed() {
        let count = |activation: &str, active: &[String]| {
            let text = SETTINGS.replace("<id>off</id>", &format!("<id>off</id>{activation}"));
            let settings = Settings::parse(&text, &|_| None, active).unwrap();
            settings.repositories.packages.len()
        };
        let when = |text: &str| format!("<activation>{text}</activation>");
        assert_eq!(count("", &[]), 1);
        assert_eq!(
            count(&when("<activeByDefault>false</activeByDefault>"), &[]),
            1
        );
        assert_eq!(
            count(&when("<activeByDefault>true</activeByDefault>"), &[]),
            2
        );
        assert_eq!(count(&when("<property><name>ci</name></property>"), &[]), 2);
        assert_eq!(count("", &profiles("-T4\n-Pa,off,-on")), 2);
        assert_eq!(
            profiles("-P a,!b,?c --activate-profiles=d"),
            ["a", "c", "d"]
        );
    }

    #[test]
    fn a_config_can_name_the_settings() {
        let user = |config: &str| named(config, ["-s", "--settings"]);
        assert_eq!(
            user("-T4\n-s .mvn/settings.xml"),
            Some(".mvn/settings.xml".into())
        );
        assert_eq!(user("--settings=x.xml"), Some("x.xml".into()));
        assert_eq!(user("-T4 -gs y.xml"), None);
    }
}
