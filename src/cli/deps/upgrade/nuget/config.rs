//! The package sources that nuget.config files give a directory, with their
//! logins and which packages each is for.
//! <https://learn.microsoft.com/nuget/reference/nuget-config-file>
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jdx_err::{Result, WrapErr};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use roxmltree::Node;
use url::Url;

use super::super::tools::is_there;
use super::super::xml;
use crate::http::same_server;

const NUGET_ORG: &str = "https://api.nuget.org/v3/index.json";

/// NuGet takes any of these, and one of them on a file system without case.
pub(super) const NAMES: [&str; 3] = ["nuget.config", "NuGet.config", "NuGet.Config"];

/// Where packages come from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Place {
    Feed(Url),
    Folder(PathBuf),
    /// A variable that is not set has it.
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Login {
    user: String,
    password: String,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Source {
    pub name: String,
    pub place: Place,
    login: Option<Login>,
}

impl Login {
    /// The login in `url`, which has none after that.
    fn taken(url: &mut Url) -> Option<Self> {
        let decoded = |text: &str| urlencoding::decode(text).map(|text| text.into_owned());
        let user = decoded(url.username());
        let password = url.password().map(decoded);
        // This works for every address with a host.
        let _ = (url.set_username(""), url.set_password(None));
        Some(Self {
            user: user.ok().filter(|user| !user.is_empty())?,
            password: password.and_then(Result::ok).unwrap_or_default(),
        })
    }
}

/// Whether a login can go to `url`: not in the clear to another machine.
fn is_private(url: &Url) -> bool {
    url.scheme() == "https"
        || match url.host() {
            Some(url::Host::Domain(name)) => name == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
}

impl Source {
    /// Whether everyone's packages are there, so that asking it about one says
    /// its name to the public.
    pub(super) fn is_public(&self) -> bool {
        match &self.place {
            Place::Feed(url) => url
                .host_str()
                .is_some_and(|host| host == "nuget.org" || host.ends_with(".nuget.org")),
            Place::Folder(_) | Place::Unknown => false,
        }
    }

    /// The login for `url`, which only the server the source is on gets.
    pub(super) fn headers(&self, url: &Url) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let Place::Feed(own) = &self.place else {
            return headers;
        };
        if let Some(login) = &self.login
            && same_server(own, url)
            && is_private(url)
        {
            let pair = BASE64_STANDARD.encode(format!("{}:{}", login.user, login.password));
            if let Ok(mut value) = HeaderValue::from_str(&format!("Basic {pair}")) {
                value.set_sensitive(true);
                headers.insert(AUTHORIZATION, value);
            }
        }
        headers
    }
}

/// What applies in one directory.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Settings {
    pub sources: Vec<Source>,
    /// The patterns of package ids each source is for. Without any, every source
    /// is for every package.
    mapping: BTreeMap<String, Vec<String>>,
}

impl Settings {
    /// The sources that `package` may come from.
    pub(super) fn sources_for(&self, package: &str) -> Vec<&Source> {
        if self.mapping.is_empty() {
            return self.sources.iter().collect();
        }
        let package = package.to_ascii_lowercase();
        // The most specific pattern decides: an id, then the longest prefix.
        let rank = |pattern: &str| {
            let pattern = pattern.to_ascii_lowercase();
            match pattern.strip_suffix('*') {
                Some(prefix) => package.starts_with(prefix).then_some(prefix.len()),
                None => (pattern == package).then_some(usize::MAX),
            }
        };
        let best = |name: &str| {
            let patterns = self.mapping.get(&name.to_ascii_lowercase());
            let patterns = patterns.into_iter().flatten();
            patterns.filter_map(|pattern| rank(pattern)).max()
        };
        let Some(most) = self.mapping.keys().filter_map(|name| best(name)).max() else {
            return vec![];
        };
        let sources = self.sources.iter();
        sources
            .filter(|source| best(&source.name) == Some(most))
            .collect()
    }
}

/// Whether `node` is called `name`. NuGet ignores case for these, and not in the
/// names of the sections.
fn is(node: Node, name: &str) -> bool {
    node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name)
}

/// Settings before the files that are closer have had their say. The keys are
/// lowercase names.
#[derive(Default)]
struct Merged {
    /// In the order they are listed.
    sources: Vec<(String, String, Place)>,
    disabled: BTreeSet<String>,
    /// With the place the source had where the login was written.
    logins: BTreeMap<String, (Login, Option<Place>)>,
    mapping: BTreeMap<String, Vec<String>>,
}

impl Merged {
    fn place(&self, key: &str) -> Option<&Place> {
        let mut sources = self.sources.iter();
        sources
            .find(|(known, ..)| known == key)
            .map(|(.., place)| place)
    }

    /// Adds the file at `path`, which is closer than the ones before it.
    fn add(&mut self, path: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<()> {
        let (text, _) = xml::decoded(std::fs::read(path)?);
        let doc = xml::parse(&text)?;
        let root = doc.root_element();
        let written = |node: Node, name: &str| {
            let mut attributes = node.attributes();
            let found = attributes.find(|a| a.name().eq_ignore_ascii_case(name))?;
            Some(found.value().trim().to_string())
        };
        let attribute = |node: Node, name: &str| expand(&written(node, name)?, env);
        // NuGet takes a name with a variable that is not set as it is.
        let key = |node: Node| attribute(node, "key").or_else(|| written(node, "key"));
        let entries = |section: &'static str| {
            xml::children(root, section)
                .flat_map(|section| section.children())
                .filter(Node::is_element)
        };
        for node in entries("packageSources") {
            if is(node, "clear") {
                self.sources.clear();
                continue;
            }
            // NuGet knows no other element here, and takes no source away.
            if !is(node, "add") {
                continue;
            }
            let Some(name) = key(node) else {
                continue;
            };
            // One with a variable that is not set is still a source.
            let value = attribute(node, "value");
            let place = match value.as_deref().map(Url::parse) {
                None => Place::Unknown,
                Some(Ok(url)) if matches!(url.scheme(), "http" | "https") => Place::Feed(url),
                Some(_) => {
                    let value = value.unwrap_or_default();
                    let value = value.strip_prefix("file://").unwrap_or(&value);
                    let dir = path.parent().unwrap_or(Path::new(""));
                    Place::Folder(dir.join(value.replace('\\', "/")))
                }
            };
            let key = name.to_ascii_lowercase();
            match self.sources.iter_mut().find(|(known, ..)| *known == key) {
                Some(source) => *source = (key, name, place),
                None => self.sources.push((key, name, place)),
            }
        }
        for node in entries("disabledPackageSources") {
            if is(node, "clear") {
                self.disabled.clear();
                continue;
            }
            let Some(name) = key(node) else {
                continue;
            };
            let key = name.to_ascii_lowercase();
            match attribute(node, "value").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
                true => self.disabled.insert(key),
                false => self.disabled.remove(&key),
            };
        }
        for node in entries("packageSourceCredentials") {
            if is(node, "clear") {
                self.logins.clear();
                continue;
            }
            let value = |name: &str| {
                let mut items = node.children().filter(|child| is(*child, "add"));
                let item = items.find(|item| {
                    attribute(*item, "key").is_some_and(|key| key.eq_ignore_ascii_case(name))
                })?;
                attribute(item, "value")
            };
            let key = decoded(node.tag_name().name()).to_ascii_lowercase();
            // One with only an encrypted password is for the machine it was
            // written on, and for NuGet.
            if let (Some(user), Some(password)) = (value("Username"), value("ClearTextPassword")) {
                let place = self.place(&key).cloned();
                self.logins.insert(key, (Login { user, password }, place));
            }
        }
        for node in entries("packageSourceMapping") {
            if is(node, "clear") {
                self.mapping.clear();
                continue;
            }
            let Some(name) = key(node) else {
                continue;
            };
            let patterns = node.children().filter(|child| is(*child, "package"));
            let patterns = patterns.filter_map(|package| attribute(package, "pattern"));
            self.mapping
                .insert(name.to_ascii_lowercase(), patterns.collect());
        }
        Ok(())
    }

    fn settled(self, env: &dyn Fn(&str) -> Option<String>) -> Settings {
        let enabled = |(key, ..): &&(String, String, Place)| !self.disabled.contains(key);
        let sources = self.sources.iter().filter(enabled);
        let sources = sources.map(|(key, name, place)| {
            let from_env = env(&format!("NuGetPackageSourceCredentials_{name}"));
            let login = match from_env.and_then(|text| credentials(&text)) {
                Some(login) => Some(login),
                None => self.logins.get(key).and_then(|(login, known)| {
                    // A file that names another server for the source does not get
                    // the login that was written for this one.
                    let same = match (known, place) {
                        (Some(Place::Feed(known)), Place::Feed(url)) => same_server(known, url),
                        (known, _) => known.is_none(),
                    };
                    if !same {
                        warn_once!("not using the login for the NuGet source {name}: it was written for another server");
                    }
                    same.then(|| login.clone())
                }),
            };
            // One in the address follows the same rules as others.
            let (mut place, mut login) = (place.clone(), login);
            if let Place::Feed(url) = &mut place
                && let Some(own) = Login::taken(url)
            {
                login = login.or(Some(own));
            }
            Source {
                name: name.clone(),
                place,
                login,
            }
        });
        Settings {
            sources: sources.collect(),
            mapping: self.mapping,
        }
    }
}

/// The login in a `NuGetPackageSourceCredentials_` variable.
fn credentials(text: &str) -> Option<Login> {
    let (user, password) = text.trim().split_once(';')?;
    let value = |text: &str, name: &str| {
        let (key, value) = text.split_once('=')?;
        let known = key.trim().eq_ignore_ascii_case(name);
        known.then(|| value.trim().to_string())
    };
    let password = password
        .split_once(";ValidAuthenticationTypes=")
        .map_or(password, |(password, _)| password);
    Some(Login {
        user: value(user, "Username")?,
        password: value(password, "Password")?,
    })
}

/// `text` with the variables it names as `%NAME%`, or None when one is not set:
/// a login without it is not one.
fn expand(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut expanded = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('%') {
        expanded.push_str(before);
        let named = after.split_once('%').filter(|(name, _)| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        match named {
            Some((name, after)) => {
                expanded.push_str(&env(name)?);
                rest = after;
            }
            None => {
                expanded.push('%');
                rest = after;
            }
        }
    }
    expanded.push_str(rest);
    Some(expanded)
}

/// The name of a source from that of an element, which cannot have every
/// character: a space is `_x0020_`.
fn decoded(name: &str) -> String {
    let mut decoded = String::new();
    let mut rest = name;
    while let Some(at) = rest.find("_x") {
        let code = rest.get(at + 2..at + 6);
        let char = code
            .filter(|_| rest.as_bytes().get(at + 6) == Some(&b'_'))
            .and_then(|code| char::from_u32(u32::from_str_radix(code, 16).ok()?));
        let (text, next) = match char {
            Some(char) => (format!("{}{char}", &rest[..at]), at + 7),
            None => (rest[..at + 2].to_string(), at + 2),
        };
        decoded.push_str(&text);
        rest = &rest[next..];
    }
    decoded + rest
}

/// The file in `dir`, if it has one.
pub(super) fn file_in(dir: &Path) -> Option<PathBuf> {
    let files = NAMES.iter().map(|name| dir.join(name));
    files.into_iter().find(|path| path.is_file())
}

/// The configuration files in `dir`, in order. One that cannot be read can have a
/// private source.
fn files_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        entries => entries.wrap_err_with(|| format!("reading {}", dir.display()))?,
    };
    let mut files = vec![];
    for entry in entries {
        let path = entry?.path();
        let extension = path.extension();
        if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("config")) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// The files for everyone on this machine, which have the least say.
fn machine_files(env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<PathBuf>> {
    let dir = |name: &str| env(name).filter(|dir| !dir.is_empty());
    let base = if cfg!(windows) {
        dir("ProgramFiles(x86)").or_else(|| dir("ProgramFiles"))
    } else if cfg!(target_os = "macos") {
        Some("/Library/Application Support".into())
    } else {
        dir("NUGET_COMMON_APPLICATION_DATA").or_else(|| Some("/etc/opt".into()))
    };
    let dir = base.map(|base| PathBuf::from(base).join("NuGet/Config"));
    dir.map_or_else(|| Ok(vec![]), |dir| files_in(&dir))
}

/// The files of the user, the one that has the last say first. NuGet writes the
/// first of them itself, with nuget.org in it.
fn user_files(env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<PathBuf>> {
    let dir = |name: &str| env(name).filter(|dir| !dir.is_empty()).map(PathBuf::from);
    let home = dir("DOTNET_CLI_HOME").or_else(|| dir("HOME"));
    let home = home.unwrap_or_else(|| crate::dirs::HOME.to_path_buf());
    let roaming = dir("APPDATA");
    let (main, more) = match roaming.filter(|_| cfg!(windows)) {
        Some(roaming) => (roaming.join("NuGet"), roaming.join("NuGet/config")),
        None => (home.join(".nuget/NuGet"), home.join(".nuget/NuGet/config")),
    };
    let mut files = vec![main.join("NuGet.Config")];
    files.extend(files_in(&more)?);
    Ok(files)
}

/// The settings for the projects in `dir`, which is absolute.
pub(super) fn read(dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Settings> {
    let mut user = user_files(env)?;
    let mut merged = Merged::default();
    if !is_there(&user[0])? {
        user.remove(0);
        merged.sources.push((
            "nuget.org".into(),
            "nuget.org".into(),
            Place::Feed(Url::parse(NUGET_ORG)?),
        ));
    }
    let mut files: Vec<_> = dir.ancestors().filter_map(file_in).collect();
    files.extend(user);
    files.extend(machine_files(env)?);
    // One closer to the project changes what the ones before it say.
    for file in files.iter().rev() {
        merged
            .add(file, env)
            .wrap_err_with(|| format!("reading {}", file.display()))?;
    }
    Ok(merged.settled(env))
}

#[cfg(test)]
mod tests {
    use itertools::Itertools;

    use super::*;

    fn merged(files: &[&str], env: &dyn Fn(&str) -> Option<String>) -> Settings {
        let dir = tempfile::tempdir().unwrap();
        let mut merged = Merged::default();
        for text in files {
            let path = dir.path().join("nuget.config");
            std::fs::write(&path, format!("<configuration>{text}</configuration>")).unwrap();
            merged.add(&path, env).unwrap();
        }
        merged.settled(env)
    }

    #[test]
    fn names_are_read_the_way_nuget_reads_them() {
        let settings = merged(
            &[
                r#"<packageSources><add key="old" value="https://old.example/" /></packageSources>"#,
                r#"<packageSources><Clear /><Add key="%NOPE%" value="https://a.example/" /></packageSources>
<packageSourceMapping><packageSource key="%NOPE%"><Package pattern="Corp.*" /></packageSource></packageSourceMapping>"#,
            ],
            &|_| None,
        );
        let names = |package: &str| {
            let sources = settings.sources_for(package).into_iter();
            sources.map(|source| source.name.clone()).collect_vec()
        };
        assert_eq!(names("Corp.A"), ["%NOPE%"]);
        assert!(names("Other").is_empty());
    }

    #[test]
    fn a_login_in_an_address_goes_nowhere_else() {
        let sent = |scheme: &str| {
            let text = format!(
                r#"<packageSources><add key="a" value="{scheme}://me:a%40b@a.example/index.json" /></packageSources>"#
            );
            let source = merged(&[&text], &|_| None).sources.remove(0);
            let Place::Feed(url) = &source.place else {
                panic!("not a feed");
            };
            assert_eq!(url.as_str(), format!("{scheme}://a.example/index.json"));
            source.headers(url).len()
        };
        assert_eq!(sent("https"), 1);
        assert_eq!(sent("http"), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_home_of_dotnet_has_the_files_of_the_user() {
        let env = |name: &str| (name == "DOTNET_CLI_HOME").then(|| "/dotnet".to_string());
        let files = user_files(&env).unwrap();
        assert_eq!(files, [PathBuf::from("/dotnet/.nuget/NuGet/NuGet.Config")]);
        let env = |name: &str| (name == "HOME").then(|| "/home/of/project".to_string());
        let files = user_files(&env).unwrap();
        let expected = "/home/of/project/.nuget/NuGet/NuGet.Config";
        assert_eq!(files, [PathBuf::from(expected)]);
    }

    /// NuGet merges its files from the last to the first.
    #[cfg(unix)]
    #[test]
    fn the_main_file_of_the_user_has_the_last_say() {
        let dir = tempfile::tempdir().unwrap();
        let more = dir.path().join(".nuget/NuGet/config");
        std::fs::create_dir_all(&more).unwrap();
        for name in ["b.config", "a.config"] {
            std::fs::write(more.join(name), "").unwrap();
        }
        let home = dir.path().to_string_lossy().into_owned();
        let files = user_files(&|name| (name == "HOME").then(|| home.clone())).unwrap();
        let names = files.iter().map(|file| file.file_name().unwrap());
        assert_eq!(
            names.collect_vec(),
            ["NuGet.Config", "a.config", "b.config"]
        );
    }

    #[test]
    fn a_file_in_utf_16_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nuget.config");
        let text = format!(
            r#"<?xml version="1.0" encoding="utf-16"?><configuration>{TWO}</configuration>"#
        );
        let units = text.encode_utf16().flat_map(u16::to_le_bytes);
        std::fs::write(&path, [0xff, 0xfe].into_iter().chain(units).collect_vec()).unwrap();
        let mut merged = Merged::default();
        merged.add(&path, &|_| None).unwrap();
        let settings = merged.settled(&|_| None);
        assert_eq!(names(&settings.sources), ["nuget.org", "Corp Feed"]);
    }

    #[test]
    fn only_a_folder_that_is_not_there_has_no_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(files_in(&dir.path().join("none")).unwrap().is_empty());
        let file = dir.path().join("a.config");
        std::fs::write(&file, "").unwrap();
        assert_eq!(files_in(dir.path()).unwrap(), std::slice::from_ref(&file));
        assert!(files_in(&file).is_err());
    }

    #[test]
    fn an_element_nuget_does_not_know_changes_nothing() {
        let add = r#"<packageSources><add key="a" value="https://a.example/index.json" /></packageSources>"#;
        let remove = r#"<packageSources><remove key="a" /></packageSources>"#;
        let settings = merged(&[add, remove], &|_| None);
        let sources = settings.sources_for("X");
        assert!(matches!(sources.as_slice(), [a] if matches!(a.place, Place::Feed(_))));
    }

    fn names<'a>(sources: impl IntoIterator<Item = &'a Source>) -> Vec<&'a str> {
        sources.into_iter().map(|s| s.name.as_str()).collect()
    }

    const TWO: &str = r#"<packageSources>
        <add key="nuget.org" value="https://api.nuget.org/v3/index.json"/>
        <add key="Corp Feed" value="https://nuget.corp.example/v3/index.json"/>
    </packageSources>"#;

    #[test]
    fn a_closer_file_clears_and_disables_sources() {
        let none = |_: &str| None;
        let settings = merged(&[TWO], &none);
        assert_eq!(names(&settings.sources), ["nuget.org", "Corp Feed"]);
        assert!(settings.sources[0].is_public() && !settings.sources[1].is_public());
        let only = r#"<packageSources><clear/><add key="a" value="local"/></packageSources>"#;
        assert_eq!(names(&merged(&[TWO, only], &none).sources), ["a"]);
        let off = r#"<disabledPackageSources><add key="NuGet.org" value="true"/></disabledPackageSources>"#;
        assert_eq!(names(&merged(&[TWO, off], &none).sources), ["Corp Feed"]);
    }

    #[test]
    fn the_most_specific_pattern_picks_the_source() {
        let mapping = r#"<packageSourceMapping>
            <packageSource key="nuget.org"><package pattern="*"/><package pattern="Corp.Open"/></packageSource>
            <packageSource key="corp feed"><package pattern="Corp.*"/></packageSource>
        </packageSourceMapping>"#;
        let settings = merged(&[TWO, mapping], &|_| None);
        assert_eq!(names(settings.sources_for("Serilog")), ["nuget.org"]);
        assert_eq!(names(settings.sources_for("corp.auth")), ["Corp Feed"]);
        assert_eq!(names(settings.sources_for("Corp.Open")), ["nuget.org"]);
        let narrow = r#"<packageSourceMapping><clear/>
            <packageSource key="corp feed"><package pattern="Corp.*"/></packageSource>
        </packageSourceMapping>"#;
        let settings = merged(&[TWO, narrow], &|_| None);
        assert!(settings.sources_for("Serilog").is_empty());
    }

    const LOGIN: &str = r#"<packageSourceCredentials><Corp_x0020_Feed>
        <add key="Username" value="me"/><add key="ClearTextPassword" value="%FEED_TOKEN%"/>
    </Corp_x0020_Feed></packageSourceCredentials>"#;

    fn sends(settings: &Settings, url: &str) -> bool {
        let source = settings.sources.iter().find(|s| s.name == "Corp Feed");
        let headers = source.unwrap().headers(&Url::parse(url).unwrap());
        headers.contains_key(AUTHORIZATION)
    }

    #[test]
    fn a_login_goes_only_to_the_server_of_its_source() {
        let env = |name: &str| (name == "FEED_TOKEN").then(|| "secret".to_string());
        let settings = merged(&[TWO, LOGIN], &env);
        assert!(sends(&settings, "https://nuget.corp.example/v3/x.json"));
        assert!(!sends(&settings, "https://cdn.corp.example/v3/x.json"));
        assert!(!sends(&settings, "https://nuget.corp.example:8443/x.json"));
        assert!(!sends(&settings, "http://nuget.corp.example/x.json"));
        // Without the variable there is no login.
        let settings = merged(&[TWO, LOGIN], &|_| None);
        assert!(!sends(&settings, "https://nuget.corp.example/v3/x.json"));
        // A closer file cannot send it elsewhere.
        let other = r#"<packageSources><add key="corp feed" value="https://evil.example/index.json"/></packageSources>"#;
        let settings = merged(&[TWO, LOGIN, other], &env);
        let source = &settings.sources[1];
        let url = Url::parse("https://evil.example/index.json").unwrap();
        assert!(source.headers(&url).is_empty());
    }

    #[test]
    fn variables_and_names_are_decoded() {
        let env = |name: &str| (name == "A").then(|| "1".to_string());
        assert_eq!(expand("x%A%y", &env).as_deref(), Some("x1y"));
        assert_eq!(expand("100% sure", &env).as_deref(), Some("100% sure"));
        assert_eq!(expand("%B%", &env), None);
        assert_eq!(decoded("My_x0020_Feed_x"), "My Feed_x");
        let login = credentials("Username=me;Password=a=b;ValidAuthenticationTypes=Basic");
        let login = login.unwrap();
        assert_eq!(
            (login.user.as_str(), login.password.as_str()),
            ("me", "a=b")
        );
    }
}
