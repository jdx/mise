//! The parts of Maven's settings.xml that say where packages come from: mirrors,
//! logins and the repositories of active profiles.
//! <https://maven.apache.org/settings.html>
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail, ensure, err};
use roxmltree::Node;

use super::super::tools::{Tools, is_there};
use super::super::xml;
use super::pom;
use super::repo::{Login, Place, Repo};

struct Mirror {
    id: String,
    url: String,
    of: Vec<String>,
}

/// In a list of profiles, stands for all of them.
const ANY: &str = "*";

#[derive(Default)]
pub(super) struct Settings {
    mirrors: Vec<Mirror>,
    logins: BTreeMap<String, Login>,
    pub repositories: pom::Repositories,
    /// The properties that the maven.config sets.
    pub given: BTreeMap<String, String>,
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
    /// The profiles that `text` turns on, in any of the files.
    fn active(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>> {
        let doc = xml::parse(text)?;
        let lists = xml::children(doc.root_element(), "activeProfiles");
        let names = lists.flat_map(|list| xml::children(list, "activeProfile"));
        let names = names.filter_map(|node| node.text());
        // Any profile can be the one with a name that is not known.
        Ok(names
            .map(|name| expand(name.trim(), env).unwrap_or_else(|| ANY.into()))
            .collect())
    }

    /// Reads `text`, with the repositories of the profiles in `active`.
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
            // One that mise cannot read can be for any.
            let named = xml::children(mirror, "mirrorOf").next().is_some();
            let of = value(mirror, "mirrorOf");
            let of = of.unwrap_or_else(|| if named { "*".into() } else { String::new() });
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
        let is_active = |id: String| active.iter().any(|name| *name == id || name == ANY);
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
            if by_itself || value(profile, "id").is_some_and(is_active) {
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
        // The first one counts, but the last one for a property.
        let args = tools.var(ARGS).unwrap_or_default();
        let given = given(root, &args)?;
        let config = [words(&args), self::args(&config(root)?)].concat();
        let user = match named(&config, ["-s", "--settings"])? {
            Some(path) => Some(root.join(path)),
            None => own()?,
        };
        let global = match named(&config, ["-gs", "--global-settings"])? {
            Some(path) => Some(root.join(path)),
            None => installed(tools)?,
        };
        let env = |name: &str| tools.var(name);
        let mut active = profiles(&config);
        let mut texts = vec![];
        for path in [user, global].into_iter().flatten() {
            let what = || format!("reading {}", path.display());
            let (text, _) = xml::decoded(std::fs::read(&path).wrap_err_with(what)?);
            active.extend(Self::active(&text, &env).wrap_err_with(what)?);
            texts.push((path, text));
        }
        let mut settings = Self {
            given,
            ..Self::default()
        };
        for (path, text) in texts {
            let read = Self::parse(&text, &env, &active);
            settings.extend(read.wrap_err_with(|| format!("reading {}", path.display()))?);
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
        if let Some(login) = self.logins.get(&repo.id).filter(|_| !repo.fetched) {
            repo.login = login.clone();
        }
        repo
    }
}

/// Where Gradle's `mavenLocal()` can be. An error when the settings may name one that
/// mise cannot make out. Gradle takes those of an installation from `M2_HOME` alone,
/// and only when those of the user name none.
pub(super) fn local(tools: &Tools) -> Result<Vec<PathBuf>> {
    let home = &*crate::dirs::HOME;
    let mut found = vec![home.join(".m2/repository")];
    for is_own in [true, false] {
        let path = match is_own {
            true => own()?,
            false => match tools.var("M2_HOME") {
                Some(home) => existing(Path::new(&home).join("conf/settings.xml"))?,
                None => None,
            },
        };
        let Some(path) = path else { continue };
        let what = || format!("reading {}", path.display());
        let (text, _) = xml::decoded(std::fs::read(&path).wrap_err_with(what)?);
        let named = local_in(&text, home, &|name| tools.var(name));
        let named = named.wrap_err_with(what)?;
        if !named.is_empty() {
            found.extend(named);
            break;
        }
    }
    Ok(found)
}

/// The folders that `text`, a settings file, names.
fn local_in(text: &str, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<PathBuf>> {
    let doc = xml::parse(text)?;
    let mut found = vec![];
    for node in xml::children(doc.root_element(), "localRepository") {
        let text = xml::inner(node);
        let text = text.trim().replace("${user.home}", &home.to_string_lossy());
        if text.is_empty() {
            continue;
        }
        let Some(path) = expand(&text, env) else {
            bail!("mise cannot work out its localRepository, {text}");
        };
        found.push(PathBuf::from(path));
    }
    Ok(found)
}

/// The settings of the user.
fn own() -> Result<Option<PathBuf>> {
    existing(crate::dirs::HOME.join(".m2/settings.xml"))
}

fn existing(path: PathBuf) -> Result<Option<PathBuf>> {
    Ok(is_there(&path)?.then_some(path))
}

/// The settings that came with the Maven the project would run.
fn installed(tools: &Tools) -> Result<Option<PathBuf>> {
    let program = tools.program("mvn");
    let program = program.and_then(|path| dunce::canonicalize(path).ok());
    let home = program.and_then(|path| Some(path.parent()?.parent()?.to_owned()));
    let named = ["MAVEN_HOME", "M2_HOME"].map(|name| tools.var(name).map(PathBuf::from));
    let homes = [home].into_iter().chain(named).flatten();
    // Homebrew has it one level down.
    let files = homes.flat_map(|home| {
        ["conf/settings.xml", "libexec/conf/settings.xml"].map(|file| home.join(file))
    });
    for file in files {
        if is_there(&file)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// The text of the maven.config for the project at `root`. Maven looks for its
/// directory above a module too.
fn config(root: &Path) -> Result<String> {
    let mut above = root.ancestors();
    let top = above.find(|dir| dir.join(".mvn").is_dir());
    match std::fs::read_to_string(top.unwrap_or(root).join(".mvn/maven.config")) {
        Ok(config) => Ok(config),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err).wrap_err("reading .mvn/maven.config"),
    }
}

/// The variable with arguments for Maven, which count over those of a maven.config.
pub(super) const ARGS: &str = "MAVEN_ARGS";

/// The properties that a maven.config and `args` set, over what the project says.
pub(super) fn given(root: &Path, args: &str) -> Result<BTreeMap<String, String>> {
    let mut given = defined(&self::args(&config(root)?));
    given.extend(defined(&words(args)));
    Ok(given)
}

fn defined(args: &[String]) -> BTreeMap<String, String> {
    let mut args = args.iter().map(String::as_str);
    let mut given = BTreeMap::new();
    while let Some(arg) = args.next() {
        let text = match arg {
            "-D" | "--define" => args.next(),
            _ => arg.strip_prefix("--define=").or(arg.strip_prefix("-D")),
        };
        if let Some(text) = text {
            // One without a value is `true`.
            let (name, value) = text.split_once('=').unwrap_or((text, "true"));
            given.insert(name.trim().to_string(), value.trim().to_string());
        }
    }
    given
}

/// The arguments in the variable. The script of Maven splits it at spaces, whatever the
/// quotes.
fn words(args: &str) -> Vec<String> {
    args.split_whitespace().map(str::to_string).collect()
}

/// The arguments in a maven.config. Maven 3.9 has one in each line, and older ones
/// have any number, so what follows one that is no flag belongs to it.
fn args(config: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![];
    for line in config
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
    {
        for (at, word) in line.split_whitespace().enumerate() {
            match args.last_mut() {
                Some(last) if at > 0 && !word.starts_with('-') => {
                    if last.starts_with('-') && !last.contains('=') {
                        args.push(word.to_string());
                    } else {
                        last.push(' ');
                        last.push_str(word);
                    }
                }
                _ => args.push(word.to_string()),
            }
        }
    }
    args
}

/// The profiles that `args` turn on.
fn profiles(args: &[String]) -> Vec<String> {
    let mut args = args.iter().map(String::as_str);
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

/// The settings file that `args` name with one of `flags`. Maven does not run with
/// a flag that names none.
fn named(args: &[String], flags: [&str; 2]) -> Result<Option<PathBuf>> {
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if flags.contains(&arg) {
            let path = args.next().filter(|path| !path.is_empty());
            let path = path.ok_or_else(|| err!("no file follows {arg} for Maven"))?;
            return Ok(Some(path.into()));
        }
        // What follows a short one can be attached to it.
        let value = |flag: &&str| {
            let rest = arg.strip_prefix(*flag)?;
            rest.strip_prefix('=')
                .or((!flag.starts_with("--")).then_some(rest))
        };
        if let Some(path) = flags.iter().find_map(value) {
            ensure!(!path.is_empty(), "no file follows {arg} for Maven");
            return Ok(Some(path.into()));
        }
    }
    Ok(None)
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
    fn a_local_repository_that_is_not_clear_is_an_error() {
        let home = Path::new("/home/me");
        let env = |name: &str| (name == "M2").then(|| "/m2".to_string());
        let read = |text: &str| local_in(&format!("<settings>{text}</settings>"), home, &env);
        let named = |text: &str| read(&format!("<localRepository>{text}</localRepository>"));
        assert!(read("").unwrap().is_empty());
        assert!(named(" ").unwrap().is_empty());
        let known = named("<!-- a -->${user.home}/a").unwrap();
        assert_eq!(known, [PathBuf::from("/home/me/a")]);
        assert_eq!(named("${env.M2}/a").unwrap(), [PathBuf::from("/m2/a")]);
        assert!(named("${env.OTHER}/a").is_err());
        assert!(named("${other}/a").is_err());
        assert!(read("<localRepository>").is_err());
    }

    /// `text`, with the profiles it turns on and `more`.
    fn read(text: &str, env: &dyn Fn(&str) -> Option<String>, more: &[String]) -> Settings {
        let mut active = Settings::active(text, env).unwrap();
        active.extend_from_slice(more);
        Settings::parse(text, env, &active).unwrap()
    }

    #[test]
    fn a_profile_can_be_on_by_a_variable() {
        let text = SETTINGS.replace("<activeProfile>on<", "<activeProfile>${env.P}<");
        let count = |value: Option<&str>| {
            let settings = read(&text, &|_| value.map(str::to_string), &[]);
            settings.repositories.packages.len()
        };
        assert_eq!(count(Some("off")), 1);
        assert_eq!(count(Some("none")), 0);
        // It can be any of them.
        assert_eq!(count(None), 2);
    }

    #[test]
    fn a_mirror_takes_the_place_of_a_repository() {
        let env = |name: &str| (name == "TOKEN").then(|| "secret".to_string());
        let settings = read(SETTINGS, &env, &[]);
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
        let read = |text: &str, active: &[String]| read(text, &|_| None, active);
        let mirrors = |id: &str, url: &str| {
            format!(
                "<settings><mirrors><mirror><id>{id}</id><mirrorOf>*</mirrorOf><url>{url}</url></mirror></mirrors></settings>"
            )
        };
        let mut user = read(&mirrors("a", "https://user.example"), &[]);
        user.extend(read(&mirrors("a", "https://global.example"), &[]));
        let repo = user.applied(Repo::central());
        assert!(repo.place == Repo::new("a", "https://user.example").place);
        // The user can turn on a profile that the installation has.
        let global = read(SETTINGS, &["off".into()]);
        assert_eq!(global.repositories.packages.len(), 2);
        let blocked = "<settings><mirrors><mirror><id>no</id><mirrorOf>external:http:*</mirrorOf><url>http://0.0.0.0/</url><blocked>true</blocked></mirror></mirrors></settings>";
        let blocked = read(blocked, &[]);
        let repo = blocked.applied(Repo::new("x", "http://corp.example"));
        assert!(matches!(repo.place, Place::Unknown(_)));
        assert!(blocked.applied(Repo::central()).is_public());
    }

    #[test]
    fn a_profile_can_be_on_without_being_listed() {
        let count = |activation: &str, active: &[String]| {
            let text = SETTINGS.replace("<id>off</id>", &format!("<id>off</id>{activation}"));
            let settings = read(&text, &|_| None, active);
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
        assert_eq!(count("", &profiles(&args("-T4\n-Pa,off,-on"))), 2);
        assert_eq!(
            profiles(&args("-P a,!b,?c --activate-profiles=d")),
            ["a", "c", "d"]
        );
    }

    #[test]
    fn a_config_can_set_properties() {
        let given = defined(&args("-Da=1 -D b=2\n--define=c=x y\n-Dd\n-T4"));
        let given = given.iter().map(|(name, value)| format!("{name}={value}"));
        assert_eq!(given.collect::<Vec<_>>(), ["a=1", "b=2", "c=x y", "d=true"]);
        // The last one counts, and those of the variable over the file.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".mvn")).unwrap();
        std::fs::write(
            dir.path().join(".mvn/maven.config"),
            "-Da=1\n-Da=2\n-Db=1\n",
        )
        .unwrap();
        let given = super::given(dir.path(), "-Db=2 -Db=3").unwrap();
        let given = given.iter().map(|(name, value)| format!("{name}={value}"));
        assert_eq!(given.collect::<Vec<_>>(), ["a=2", "b=3"]);
    }

    #[test]
    fn a_goal_can_follow_the_arguments_of_the_variable() {
        let args = words("-s my.xml verify -P corp clean -Da=1 install");
        let user = named(&args, ["-s", "--settings"]).unwrap();
        assert_eq!(user, Some("my.xml".into()));
        assert_eq!(profiles(&args), ["corp"]);
        assert_eq!(defined(&args)["a"], "1");
    }

    #[test]
    fn a_config_can_name_the_settings() {
        let read = |config: &str| named(&args(config), ["-s", "--settings"]);
        for cut in ["-T4\n-s", "--settings", "--settings=", "-s="] {
            assert!(read(cut).is_err(), "{cut}");
        }
        let user = |config: &str| read(config).unwrap();
        assert_eq!(user("# -s old.xml\n-T4"), None);
        assert_eq!(user("-T 4 -s\nmy own.xml"), Some("my own.xml".into()));
        assert_eq!(user("-s my own.xml -B"), Some("my own.xml".into()));
        assert_eq!(
            user("-T4\n-s .mvn/settings.xml"),
            Some(".mvn/settings.xml".into())
        );
        assert_eq!(user("--settings=x.xml"), Some("x.xml".into()));
        assert_eq!(user("-T4 -gs y.xml"), None);
        assert_eq!(user("-gsy.xml\n-s/opt/x.xml"), Some("/opt/x.xml".into()));
    }
}
