//! What build scripts say, read without running them: versions written out as
//! text, and repositories. A script is a program, in Groovy or Kotlin, so what it
//! works out is not known here.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::cli::deps::upgrade::maven::repo::Package;

/// The name of something with a version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Name {
    Library(Package),
    Plugin(String),
}

impl Name {
    pub(super) fn plugin(id: &str) -> Option<Self> {
        Package::new(id, id).map(|package| Self::Plugin(package.group))
    }

    /// The one that `name`, as mise shows it, stands for.
    pub(super) fn parse(name: &str) -> Option<Self> {
        match Package::parse(name) {
            Some(package) => Some(Self::Library(package)),
            None => Self::plugin(name),
        }
    }

    /// Where it is in a repository. A plugin has a package that leads to it.
    pub(super) fn package(&self) -> Option<Package> {
        match self {
            Self::Library(package) => Some(package.clone()),
            Self::Plugin(id) => Package::new(id, &format!("{id}.gradle.plugin")),
        }
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Library(package) => package.fmt(f),
            Self::Plugin(id) => id.fmt(f),
        }
    }
}

/// A version written out in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub name: Name,
    pub version: String,
    pub span: Range<usize>,
}

/// Whether `text` is one version, and not a range or `latest.release`.
pub(super) fn is_version(text: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+');
    text.bytes().all(plain)
        && text.starts_with(|c: char| c.is_ascii_digit() || matches!(c, 'v' | 'r'))
        && text.bytes().any(|b| b.is_ascii_digit())
        && !text.ends_with('+')
        && !text.to_ascii_uppercase().ends_with("-SNAPSHOT")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    /// What is between the quotes, whether it can have variables in it, and
    /// where it starts.
    Text(String, bool, usize),
    Mark(char),
}

/// The length of the comment that `text` starts with. In Kotlin, one can have others
/// inside.
fn comment(text: &str, nested: bool) -> usize {
    let (mut at, mut depth) = (0, 0);
    while at < text.len() {
        let rest = &text.as_bytes()[at..];
        if rest.starts_with(b"/*") && (nested || depth == 0) {
            depth += 1;
            at += 2;
        } else if rest.starts_with(b"*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                break;
            }
        } else {
            at += 1;
        }
    }
    at
}

/// The tokens of a script, without its comments.
fn tokens(source: &str, is_kotlin: bool) -> Vec<Token> {
    let mut tokens = vec![];
    let mut at = 0;
    while let Some(char) = source[at..].chars().next() {
        let rest = &source[at..];
        if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            at += comment(rest, is_kotlin);
        } else if char == '"' || char == '\'' {
            let long = [r#"""""#, "'''"].into_iter().find(|q| rest.starts_with(q));
            let quote = long.unwrap_or(&rest[..1]);
            let start = at + quote.len();
            let mut end = start;
            loop {
                let rest = &source[end..];
                if rest.is_empty() || rest.starts_with(quote) {
                    break;
                }
                if long.is_none() && rest.starts_with('\n') {
                    break;
                }
                let mut chars = rest.chars();
                let escaped = chars.next() == Some('\\');
                end += 1;
                if escaped {
                    end += chars.next().map_or(0, char::len_utf8);
                } else {
                    while !source.is_char_boundary(end) {
                        end += 1;
                    }
                }
            }
            let text = source[start..end].to_string();
            tokens.push(Token::Text(text, char == '"', start));
            at = (end + quote.len()).min(source.len());
            while !source.is_char_boundary(at) {
                at += 1;
            }
        } else if char.is_alphanumeric() || char == '_' {
            let is_word = |c: char| c.is_alphanumeric() || c == '_';
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].to_string()));
            at += end;
        } else {
            if !char.is_whitespace() || char == '\n' {
                tokens.push(Token::Mark(char));
            }
            at += char.len_utf8();
        }
    }
    tokens
}

/// The name that opens each block, such as `dependencies` for
/// `dependencies { .. }` and `maven` for `maven("..") { .. }`. For
/// `configure<Type> { .. }`, it is the type.
fn opener(tokens: &[Token]) -> &str {
    let mut depth = 0;
    for token in tokens.iter().rev() {
        match token {
            Token::Mark(')') => depth += 1,
            Token::Mark('(') => depth -= 1,
            Token::Word(word) if depth == 0 => return word,
            Token::Mark('\n' | '>') if depth == 0 => {}
            _ if depth == 0 => return "",
            _ => {}
        }
    }
    ""
}

/// The marks that are still open after `tokens`, the last one first, with where they
/// are. It ends at a block.
fn opened(tokens: &[Token]) -> impl Iterator<Item = (usize, char)> {
    let mut depth = 0;
    let marks = tokens.iter().enumerate().rev();
    let marks = marks.filter_map(move |(at, token)| match token {
        Token::Mark(')' | ']' | '}') => {
            depth += 1;
            None
        }
        Token::Mark('(' | '[' | '{') if depth > 0 => {
            depth -= 1;
            None
        }
        Token::Mark(mark @ ('(' | '[' | '{')) => Some((at, *mark)),
        _ => None,
    });
    marks.take_while(|(_, mark)| *mark != '{')
}

/// Whether what follows `tokens` is an argument of `apply`, which can be on several
/// lines.
fn is_applied(tokens: &[Token]) -> bool {
    // Where the statement goes on before the brackets it is in.
    let start = opened(tokens).last().map_or(tokens.len(), |(at, _)| at);
    let mut next = &Token::Mark(',');
    for token in tokens[..start].iter().rev() {
        match token {
            Token::Word(word) if word == "apply" => return true,
            Token::Mark('{' | '}' | ';') => return false,
            // apply plugin: "a",
            //     from: "b"
            Token::Mark('\n') if start < tokens.len() => return false,
            Token::Mark('\n') => next = token,
            Token::Mark(',' | ':') => next = token,
            _ if *next == Token::Mark('\n') => return false,
            _ => {}
        }
    }
    false
}

/// Whether `name`, after `tokens`, is a key of a map that can hold variables.
fn is_entry(tokens: &[Token], name: &Token) -> bool {
    let of_package = ["group", "name", "version"];
    opened(tokens).next().is_some_and(|(_, mark)| mark == '[')
        && !matches!(name, Token::Word(name) if of_package.contains(&name.as_str()))
}

/// Whether what follows `tokens` is an argument with a name.
fn is_argument(tokens: &[Token]) -> bool {
    let mut before = tokens.iter().rev();
    let before = before.find(|token| **token != Token::Mark('\n'));
    matches!(before, Some(Token::Mark('(' | ',')))
}

/// The place after the block or the arguments that open at `at`.
fn closing(tokens: &[Token], at: usize) -> usize {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(at) {
        match token {
            Token::Mark('{' | '(' | '[') => depth += 1,
            Token::Mark('}' | ')' | ']') => {
                depth -= 1;
                if depth <= 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// The tokens inside the block or the arguments that open at `at`, and the place
/// after them. A script can be cut off before they close.
fn inside(tokens: &[Token], at: usize) -> (&[Token], usize) {
    let end = closing(tokens, at);
    let last = match tokens.get(end - 1) {
        Some(Token::Mark('}' | ')' | ']')) if end - 1 > at => end - 1,
        _ => end,
    };
    (&tokens[at + 1..last], end)
}

/// A variable that a script or gradle.properties sets to a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Variable {
    pub name: String,
    pub value: String,
    pub span: Range<usize>,
    /// The names that count for the value.
    pub uses: Vec<String>,
}

/// A version that a variable has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Named {
    pub name: Name,
    pub variable: String,
}

/// A repository that a script names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Declared {
    /// `mavenCentral`, `google`, `gradlePluginPortal`, `mavenLocal`, `maven`, or
    /// something mise does not know.
    pub kind: String,
    pub url: Option<String>,
    pub name: Option<String>,
    pub user: Option<Secret>,
    pub password: Option<Secret>,
    /// Whether the login is in properties named after the repository.
    pub login: bool,
    /// The groups and packages it is for, when it says so in a way mise can read.
    pub only: Option<Vec<Filter>>,
    /// The ones that do not come from it.
    pub never: Vec<Filter>,
    /// Whether it says more about that, which mise cannot read.
    pub unclear: bool,
    /// Whether these come from nowhere else.
    pub exclusive: bool,
    /// Whether it is for plugins.
    pub plugins: bool,
}

/// Where a part of a login is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Secret {
    /// With whether it can have variables in it.
    Text(String, bool),
    Variable(String),
    Property(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Filter {
    Group(String),
    Below(String),
    /// The groups that a regular expression matches.
    Like(String),
    Package(String, String),
    /// The packages whose group and name two regular expressions match.
    LikePackage(String, String),
    /// Only some versions of the packages it matches.
    Versions(Box<Filter>),
}

/// Whether the regular expression `pattern` matches all of `text`.
fn is_like(pattern: &str, text: &str) -> bool {
    Regex::new(&format!("^(?:{pattern})$")).is_ok_and(|pattern| pattern.is_match(text))
}

impl Filter {
    pub(super) fn takes(&self, package: &Package) -> bool {
        match self {
            Self::Group(group) => package.group == *group,
            Self::Below(group) => {
                let rest = package.group.strip_prefix(group.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            }
            Self::Like(pattern) => is_like(pattern, &package.group),
            Self::LikePackage(group, artifact) => {
                is_like(group, &package.group) && is_like(artifact, &package.artifact)
            }
            Self::Versions(filter) => filter.takes(package),
            Self::Package(group, artifact) => {
                package.group == *group && package.artifact == *artifact
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Script {
    pub found: Vec<Found>,
    pub named: Vec<Named>,
    /// The variables that are a part of a version.
    pub parts: BTreeSet<String>,
    pub variables: Vec<Variable>,
    pub repositories: Vec<Declared>,
    /// The other scripts it takes something from, empty when that is worked out.
    pub applied: Vec<String>,
    /// The versions of a catalog in it, with what has them. None is for something else.
    pub catalog: Vec<(Option<Name>, Accessor)>,
}

/// How a script names a version of a catalog: `libs.versions.log.get()` is `log` of the
/// catalog `libs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Accessor {
    pub catalog: String,
    pub version: String,
}

/// The versions of catalogs in `text`.
fn accessors(text: &str) -> Vec<Accessor> {
    static ACCESSOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(\w+)\.versions\.([\w.]+)").unwrap());
    let found = ACCESSOR.captures_iter(text).map(|caps| {
        let name = caps[2].trim_end_matches('.');
        Accessor {
            catalog: caps[1].to_string(),
            version: name.strip_suffix(".get").unwrap_or(name).to_string(),
        }
    });
    found.collect()
}

/// The same when it is all of `text`.
fn accessor(text: &str) -> Option<Accessor> {
    let text = text.strip_suffix("()").unwrap_or(text);
    let plain = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let found = accessors(text).pop();
    found.filter(|_| text.chars().all(plain))
}

/// The variable that is all of `text`, as `$name` or `${name}`.
fn variable(text: &str) -> Option<&str> {
    let name = text.strip_prefix('$')?;
    let name = name
        .strip_prefix('{')
        .map_or(Some(name), |name| name.strip_suffix('}'))?;
    let name = name.strip_prefix("rootProject.").unwrap_or(name);
    let name = name.strip_prefix("project.").unwrap_or(name);
    let name = name.strip_prefix("ext.").unwrap_or(name);
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    (!name.is_empty() && name.chars().all(is_name)).then_some(name)
}

/// The names in the `$name` and `${..}` of `text`, whatever is done with them.
fn names_in(text: &str) -> Vec<String> {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    let parts = text.split('$').skip(1);
    let parts = parts.map(|rest| match rest.strip_prefix('{') {
        Some(rest) => rest.split('}').next().unwrap_or_default(),
        None => {
            let end = rest.find(|c| !is_name(c) && c != '.');
            &rest[..end.unwrap_or(rest.len())]
        }
    });
    let names = parts.flat_map(|part| part.split(|c| !is_name(c)));
    let names = names.filter(|name| !name.is_empty());
    names.map(str::to_string).collect()
}

impl Script {
    fn add(&mut self, name: Option<Name>, version: &str, dynamic: bool, start: usize) {
        let Some(name) = name else {
            self.count(version);
            return;
        };
        let inner = version.strip_prefix("${").and_then(|v| v.strip_suffix('}'));
        if let Some(accessor) = inner.filter(|_| dynamic).and_then(accessor) {
            self.catalog.push((Some(name), accessor));
            return;
        }
        if is_version(version) {
            self.found.push(Found {
                name,
                version: version.to_string(),
                span: start..start + version.len(),
            });
        } else if let Some(variable) = variable(version).filter(|_| dynamic) {
            self.named.push(Named {
                name,
                variable: variable.to_string(),
            });
        } else if dynamic {
            self.count(version);
        }
    }

    /// Records what is in `text`.
    fn count(&mut self, text: &str) {
        self.parts.extend(names_in(text));
        let found = accessors(text).into_iter();
        self.catalog.extend(found.map(|accessor| (None, accessor)));
    }

    /// What `value` says for the version of `name`.
    fn add_value(&mut self, name: Option<Name>, value: Option<&Token>) {
        match value {
            Some(Token::Text(text, dynamic, start)) => self.add(name, text, *dynamic, *start),
            Some(Token::Word(word)) => self.add(name, &format!("${word}"), true, 0),
            _ => {}
        }
    }

    /// Reads `source`, of the file at `path`.
    pub(super) fn read(path: &Path, source: &str) -> Self {
        let is_kotlin = path.extension().is_some_and(|extension| extension == "kts");
        let tokens = tokens(source, is_kotlin);
        let mut script = Self::default();
        let mut blocks: Vec<String> = vec![];
        let mut at = 0;
        while at < tokens.len() {
            let token = &tokens[at];
            match token {
                Token::Mark('{') => blocks.push(opener(&tokens[..at]).to_string()),
                Token::Mark('}') => {
                    blocks.pop();
                }
                _ => {}
            }
            let within = |names: &[&str]| blocks.iter().any(|name| names.contains(&name.as_str()));
            if matches!(token, Token::Mark('{'))
                && blocks.last().is_some_and(|name| name == "repositories")
                // Where the project publishes to is not where it takes from.
                && !within(&["publishing", "PublishingExtension", "uploadArchives"])
            {
                let (inner, end) = inside(&tokens, at);
                // Another address can have other versions.
                for token in inner {
                    match token {
                        Token::Word(word) => script.parts.extend([word.clone()]),
                        Token::Text(text, ..) => script.count(text),
                        Token::Mark(_) => {}
                    }
                }
                let plugins = within(&["pluginManagement"]);
                let first = script.repositories.len();
                repositories(inner, &mut script.repositories);
                for repo in &mut script.repositories[first..] {
                    repo.plugins = plugins;
                }
                blocks.pop();
                at = end;
                continue;
            }
            // From another place, which can add anything.
            if let Token::Word(word) | Token::Text(word, ..) = token
                && word == "from"
                && (is_applied(&tokens[..at]) || within(&["apply"]))
            {
                let value = tokens[at + 1..].iter();
                let value = value.skip_while(|t| matches!(t, Token::Mark('=' | ':' | '\n')));
                let value = value.take_while(|t| !matches!(t, Token::Mark('\n' | ',' | ';')));
                let value: Vec<_> = value.cloned().collect();
                script
                    .applied
                    .push(text(&value).unwrap_or_default().to_string());
            }
            let of_packages = within(&[
                "dependencies",
                "constraints",
                "resolutionStrategy",
                "imports",
            ]);
            // A module for a plugin comes from the repositories of plugins, and its name
            // does not say so. It stays, with the variables it has.
            if of_packages && within(&["pluginManagement"]) {
                match token {
                    Token::Word(word) => script.parts.extend([word.clone()]),
                    Token::Text(text, ..) => script.count(text),
                    Token::Mark(_) => {}
                }
            } else if of_packages {
                script.dependency(&tokens, at);
            }
            if within(&["plugins"]) {
                script.plugin(&tokens, at);
            }
            // The version of the project itself is not to change with a package.
            let first = tokens[..at].last();
            if *token == Token::Word("version".into())
                && first.is_none_or(|t| matches!(t, Token::Mark('\n' | ';' | '{' | '.')))
                && blocks
                    .iter()
                    .all(|name| name == "allprojects" || name == "subprojects")
            {
                script.count_rest(&tokens, at + 1);
            }
            // The parts of a package are no variables.
            let is_declared = tokens[..at]
                .last()
                .is_some_and(|t| matches!(t, Token::Word(word) if word == "val" || word == "var"));
            let is_part = match tokens.get(at + 1) {
                // val name: Type = "value"
                Some(Token::Mark(':')) if is_declared => false,
                Some(Token::Mark(':')) => of_packages || !is_entry(&tokens[..at], token),
                Some(Token::Mark('=')) => is_argument(&tokens[..at]),
                _ => false,
            };
            if !is_part {
                script.variable(&tokens, at);
            }
            at += 1;
        }
        script
    }

    /// Records the names from `at` to the end of the statement.
    fn count_rest(&mut self, tokens: &[Token], at: usize) {
        let mut last = tokens.get(at);
        // The words with what is between them, to find those of a catalog.
        let mut code = String::new();
        for (i, token) in tokens.iter().enumerate().skip(at) {
            if *token == Token::Mark('\n') {
                let next = tokens[i..]
                    .iter()
                    .find(|token| **token != Token::Mark('\n'));
                let goes_on = |token: &Token| matches!(token, Token::Mark('+' | '.' | ','));
                if !last.is_some_and(goes_on) && !next.is_some_and(goes_on) {
                    break;
                }
                continue;
            }
            match token {
                Token::Word(word) => {
                    self.parts.extend([word.clone()]);
                    code.push_str(word);
                }
                Token::Text(text, ..) => {
                    self.count(text);
                    code.push(' ');
                }
                Token::Mark(mark) => code.push(*mark),
            }
            last = Some(token);
        }
        let found = accessors(&code).into_iter();
        self.catalog.extend(found.map(|accessor| (None, accessor)));
    }

    /// Whether the text at `at` is a part of one that the script puts together. What
    /// is in it then has to stay, also elsewhere.
    fn is_joined(&mut self, tokens: &[Token], at: usize) -> bool {
        // The sign can be on another line.
        let is = |token: Option<&Token>, marks: &[char]| {
            token.is_some_and(|t| matches!(t, Token::Mark(mark) if marks.contains(mark)))
        };
        let shown = |token: &&Token| **token != Token::Mark('\n');
        let joined = is(tokens[..at].iter().rev().find(shown), &['+'])
            || is(tokens[at + 1..].iter().find(shown), &['+', '.']);
        if joined {
            self.count_rest(tokens, at);
        }
        joined
    }

    fn dependency(&mut self, tokens: &[Token], at: usize) {
        match &tokens[at] {
            Token::Text(text, ..) if text.contains(':') && self.is_joined(tokens, at) => {}
            Token::Text(text, dynamic, start) => {
                // One without a version, or with something else in it.
                if *dynamic && text.matches(':').count() == 1 {
                    self.count(text);
                }
                let mut parts = text.splitn(3, ':');
                if let (Some(group), Some(artifact), Some(rest)) =
                    (parts.next(), parts.next(), parts.next())
                {
                    // A classifier or a type can follow.
                    let version = rest.split([':', '@']).next().unwrap_or_default();
                    if *dynamic {
                        for part in [group, artifact, &rest[version.len()..]] {
                            self.count(part);
                        }
                    }
                    let start = start + text.len() - rest.len();
                    let name = Package::new(group, artifact).map(Name::Library);
                    self.add(name, version, *dynamic, start);
                    return;
                }
                // implementation("group", "name", "version")
                if let [
                    Token::Mark('('),
                    Token::Text(group, ..),
                    Token::Mark(','),
                    Token::Text(name, ..),
                    Token::Mark(','),
                    version,
                    next,
                ] = &tokens[at.saturating_sub(1)..(at + 6).min(tokens.len())]
                {
                    match next {
                        Token::Mark(')' | ',') => {
                            let name = Package::new(group, name).map(Name::Library);
                            self.add_value(name, Some(version));
                        }
                        _ => self.count_rest(tokens, at),
                    }
                }
            }
            // group: "group", name: "name", version: "version"
            Token::Word(word) if word == "group" => {
                let line: Vec<_> = tokens[at..]
                    .iter()
                    .filter(|token| **token != Token::Mark('\n'))
                    .take(12)
                    .collect();
                if let [
                    _,
                    Token::Mark(':' | '='),
                    Token::Text(group, ..),
                    Token::Mark(','),
                    Token::Word(second),
                    Token::Mark(':' | '='),
                    Token::Text(name, ..),
                    Token::Mark(','),
                    Token::Word(third),
                    Token::Mark(':' | '='),
                    version,
                    rest @ ..,
                ] = line.as_slice()
                    && second == "name"
                    && third == "version"
                {
                    match rest {
                        [Token::Mark('+' | '.')] => self.count_rest(tokens, at),
                        _ => {
                            let name = Package::new(group, name).map(Name::Library);
                            self.add_value(name, Some(version));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// `id("name") version "1.0"`, and `kotlin("jvm") version "1.0"`.
    fn plugin(&mut self, tokens: &[Token], at: usize) {
        let Token::Word(word) = &tokens[at] else {
            return;
        };
        let prefix = match word.as_str() {
            "id" => "",
            "kotlin" => "org.jetbrains.kotlin.",
            _ => return,
        };
        let line = tokens[at + 1..].iter();
        let line = line.take_while(|token| **token != Token::Mark('\n'));
        let mut line = line.filter(|token| !matches!(token, Token::Mark('(' | ')' | '.')));
        if let Some(Token::Text(id, ..)) = line.next()
            && line.next() == Some(&Token::Word("version".into()))
        {
            let version = line.next();
            let name = Name::plugin(&format!("{prefix}{id}"));
            // libs.versions.name.get()
            let rest = [version].into_iter().flatten().chain(line.clone());
            let words = rest.clone().map_while(|token| match token {
                Token::Word(word) if word != "apply" => Some(word.as_str()),
                _ => None,
            });
            let words = words.collect::<Vec<_>>();
            if let Some(accessor) = accessor(&words.join(".")) {
                let next = rest.clone().nth(words.len());
                let ends = |t: &Token| matches!(t, Token::Word(_) | Token::Mark(';' | '}'));
                match name.filter(|_| next.is_none_or(ends)) {
                    Some(name) => self.catalog.push((Some(name), accessor)),
                    None => self.count_rest(tokens, at),
                }
                return;
            }
            match line.next() {
                Some(Token::Mark('+')) => self.count_rest(tokens, at),
                _ => self.add_value(name, version),
            }
        }
    }

    /// `name = "value"`, `set("name", "value")` and `val name by extra("value")`.
    fn variable(&mut self, tokens: &[Token], at: usize) {
        // val name: Type = "value"
        let before = at.checked_sub(1).map(|at| &tokens[at]);
        if before.is_some_and(|t| matches!(t, Token::Word(word) if word == "val" || word == "var"))
            && tokens.get(at + 1) == Some(&Token::Mark(':'))
        {
            let line = tokens[at + 2..].iter();
            let line = line.take_while(|token| **token != Token::Mark('\n'));
            let is_set = |t: &&Token| **t == Token::Mark('=') || **t == Token::Word("by".into());
            let rest = line.skip_while(|token| !is_set(token));
            let plain: Vec<_> = tokens[at..=at].iter().chain(rest).cloned().collect();
            return self.variable(&plain, 0);
        }
        let mut add = |name: &str, value: &str, start: usize| {
            let mut uses = names_in(value);
            // Worked out from what the line has.
            if value.is_empty() {
                let line = tokens[at + 1..].iter();
                let line = line.take_while(|token| **token != Token::Mark('\n'));
                uses.extend(line.flat_map(|token| match token {
                    Token::Word(word) => vec![word.clone()],
                    Token::Text(text, ..) => names_in(text),
                    Token::Mark(_) => vec![],
                }));
            }
            self.variables.push(Variable {
                uses,
                name: name.to_string(),
                value: value.to_string(),
                span: start..start + value.len(),
            });
        };
        let end = |at: usize| {
            let next = tokens.get(at);
            next.is_none_or(|next| matches!(next, Token::Mark('\n' | ';' | '}' | ',' | ']' | ')')))
        };
        match &tokens[at..] {
            [
                Token::Word(name),
                Token::Mark('=' | ':'),
                Token::Text(value, _, start),
                ..,
            ] if end(at + 3) => {
                add(name, value, *start);
            }
            // Something worked out, which makes the name one with two values.
            [Token::Word(name), Token::Mark('='), next, ..] if *next != Token::Mark('=') => {
                add(name, "", 0);
            }
            [Token::Word(name), Token::Mark('+'), Token::Mark('='), ..] => add(name, "", 0),
            [
                Token::Word(set),
                Token::Mark('('),
                Token::Text(name, ..),
                Token::Mark(','),
                Token::Text(value, _, start),
                Token::Mark(')'),
                ..,
            ] if set == "set" => add(name, value, *start),
            [
                Token::Word(name),
                Token::Word(by),
                Token::Word(extra),
                Token::Mark('('),
                Token::Text(value, _, start),
                Token::Mark(')'),
                ..,
            ] if by == "by" && extra == "extra" => add(name, value, *start),
            _ => {}
        }
    }
}

/// The text that `tokens` say, when it is one that is written out.
fn text(tokens: &[Token]) -> Option<&str> {
    let mut texts = tokens.iter().filter_map(|token| match token {
        Token::Text(text, ..) => Some(text.as_str()),
        _ => None,
    });
    let first = texts.next()?;
    let plus = tokens.contains(&Token::Mark('+'));
    (texts.next().is_none() && !plus).then_some(first)
}

/// The address that `tokens` say, when nothing is worked out from what is written.
fn address(tokens: &[Token]) -> Option<&str> {
    const PLAIN: [&str; 9] = [
        "uri", "url", "URI", "URL", "create", "new", "java", "net", "toURI",
    ];
    let plain = |token: &Token| match token {
        Token::Word(word) => PLAIN.contains(&word.as_str()),
        _ => true,
    };
    text(tokens).filter(|text| !text.contains('\\') && tokens.iter().all(plain))
}

fn secret(tokens: &[Token]) -> Option<Secret> {
    let text = text(tokens)?.to_string();
    let calls = |names: &[&str]| {
        let mut tokens = tokens.iter();
        tokens.any(|token| matches!(token, Token::Word(word) if names.contains(&word.as_str())))
    };
    if calls(&["getenv", "environmentVariable"]) {
        Some(Secret::Variable(text))
    } else if calls(&["gradleProperty", "property", "findProperty", "providers"]) {
        Some(Secret::Property(text))
    } else {
        let mut others = tokens.iter().filter(|t| matches!(t, Token::Word(_)));
        let dynamic = |token: &Token| matches!(token, Token::Text(_, true, _));
        let dynamic = tokens.iter().any(dynamic);
        others
            .next()
            .is_none()
            .then_some(Secret::Text(text, dynamic))
    }
}

/// The calls that add a repository without a block of their own.
const KNOWN: [&str; 7] = [
    "maven",
    "mavenCentral",
    "mavenLocal",
    "google",
    "gradlePluginPortal",
    "ivy",
    "flatDir",
];

/// Reads the inside of a `repositories` block.
fn repositories(tokens: &[Token], found: &mut Vec<Declared>) {
    let mut variables: BTreeMap<&str, Vec<Declared>> = BTreeMap::new();
    let mut at = 0;
    while at < tokens.len() {
        let Token::Word(kind) = &tokens[at] else {
            at += 1;
            continue;
        };
        // A variable for the lines below, which can be a repository.
        if matches!(kind.as_str(), "val" | "var" | "def") {
            let (mut end, mut calls, mut start) = (at + 1, false, None);
            while end < tokens.len() && tokens[end] != Token::Mark('\n') {
                match &tokens[end] {
                    Token::Mark('=') if start.is_none() => start = Some(end + 1),
                    Token::Mark(mark @ ('{' | '(')) => {
                        calls |= *mark == '{';
                        end = inside(tokens, end).1;
                        continue;
                    }
                    Token::Word(word) => calls |= KNOWN.contains(&word.as_str()),
                    _ => {}
                }
                end += 1;
            }
            if calls {
                let first = found.len();
                repositories(&tokens[start.unwrap_or(at + 1)..end], found);
                if let Some(Token::Word(name)) = tokens.get(at + 1) {
                    variables.insert(name, found[first..].to_vec());
                }
            }
            at = end;
            continue;
        }
        // The arguments, and the block, that belong to the word.
        let mut end = at + 1;
        let (mut args, mut body): (&[Token], &[Token]) = (&[], &[]);
        if tokens.get(end) == Some(&Token::Mark('(')) {
            let (inner, close) = inside(tokens, end);
            args = inner;
            end = close;
        }
        if tokens.get(end) == Some(&Token::Mark('{')) {
            let (inner, close) = inside(tokens, end);
            body = inner;
            end = close;
        }
        match kind.as_str() {
            // What these hold is read as if it were here.
            "if" | "else" => repositories(body, found),
            "exclusiveContent" => {
                let only = filters(body, "include");
                let mut first = found.len();
                for name in ["forRepository", "forRepositories"] {
                    if let Some((args, body)) = call(body, name) {
                        repositories(args, found);
                        repositories(body, found);
                        let named = args.iter().chain(body).filter_map(|token| match token {
                            Token::Word(word) => variables.get(word.as_str()),
                            _ => None,
                        });
                        // It has that filter from here on, not only here.
                        for repo in named.flatten() {
                            let known = found[..first].iter().position(|known| known == repo);
                            if let Some(at) = known {
                                found.remove(at);
                                first -= 1;
                            }
                            found.push(repo.clone());
                        }
                    }
                }
                // One that mise does not see still has these packages alone.
                if found.len() == first {
                    found.push(Declared {
                        kind: "maven".into(),
                        ..Default::default()
                    });
                }
                for repo in &mut found[first..] {
                    repo.exclusive = true;
                    repo.unclear |= only.is_none();
                    repo.only = only.clone().filter(|only| !only.is_empty());
                }
            }
            _ if end == at + 1 => {}
            _ => found.push(declared(kind, args, body)),
        }
        at = end;
    }
}

/// The arguments and the block of the call of `name` in `tokens`.
fn call<'a>(tokens: &'a [Token], name: &str) -> Option<(&'a [Token], &'a [Token])> {
    let at = tokens
        .iter()
        .position(|token| matches!(token, Token::Word(word) if word == name))?;
    let mut end = at + 1;
    let (mut args, mut body): (&[Token], &[Token]) = (&[], &[]);
    if tokens.get(end) == Some(&Token::Mark('(')) {
        let (inner, close) = inside(tokens, end);
        args = inner;
        end = close;
    }
    if tokens.get(end) == Some(&Token::Mark('{')) {
        let (inner, _) = inside(tokens, end);
        body = inner;
    }
    Some((args, body))
}

/// What the calls in `tokens` that start with `verb`, `include` or `exclude`, name,
/// or None when there is one that mise cannot read.
fn filters(tokens: &[Token], verb: &str) -> Option<Vec<Filter>> {
    let mut filters = vec![];
    for (at, token) in tokens.iter().enumerate() {
        let Token::Word(word) = token else { continue };
        let Some(what) = word.strip_prefix(verb) else {
            continue;
        };
        let args = tokens[at + 1..].iter();
        let args = args.take_while(|t| !matches!(t, Token::Mark('\n' | ')' | ';' | '}')));
        let plain = |t: &Token| matches!(t, Token::Text(..) | Token::Mark('(' | ','));
        let is_known = |t: &Token| match t {
            // Of the escapes, only that of a backslash.
            Token::Text(text, dynamic, _) => {
                !(*dynamic && text.contains('$')) && !text.replace("\\\\", "").contains('\\')
            }
            _ => true,
        };
        if !args.clone().all(|token| plain(token) && is_known(token)) {
            return None;
        }
        let mut args = args.filter_map(|token| match token {
            Token::Text(text, ..) => Some(text.replace("\\\\", "\\")),
            _ => None,
        });
        let first = args.next()?;
        filters.push(match what {
            "Group" => Filter::Group(first),
            "GroupAndSubgroups" => Filter::Below(first),
            "GroupByRegex" if Regex::new(&first).is_ok() => Filter::Like(first),
            "Module" => Filter::Package(first, args.next()?),
            "Version" => Filter::Versions(Box::new(Filter::Package(first, args.next()?))),
            "ModuleByRegex" | "VersionByRegex" => {
                let artifact = args.next()?;
                if [&first, &artifact].iter().any(|p| Regex::new(p).is_err()) {
                    return None;
                }
                let filter = Filter::LikePackage(first, artifact);
                match what {
                    "ModuleByRegex" => filter,
                    _ => Filter::Versions(Box::new(filter)),
                }
            }
            _ => return None,
        });
    }
    Some(filters)
}

fn declared(kind: &str, args: &[Token], body: &[Token]) -> Declared {
    let (only, never) = (filters(body, "include"), filters(body, "exclude"));
    let mut repo = Declared {
        kind: kind.to_string(),
        url: address(args).map(str::to_string),
        unclear: only.is_none() || never.is_none(),
        only: only.filter(|only| !only.is_empty()),
        never: never.unwrap_or_default(),
        ..Default::default()
    };
    let mut depth = 0;
    for (at, token) in body.iter().enumerate() {
        match token {
            Token::Mark('{') => depth += 1,
            Token::Mark('}') => depth -= 1,
            _ => {}
        }
        let Token::Word(word) = token else { continue };
        let value = body[at + 1..].iter();
        let value = value.take_while(|t| !matches!(t, Token::Mark('\n' | ';' | '}' | '{')));
        let value: Vec<_> = value.cloned().collect();
        match word.as_str() {
            "url" | "setUrl" if depth == 0 => {
                repo.url = address(&value).map(str::to_string);
                // Not where one of that kind is otherwise.
                if repo.url.is_none() {
                    repo.kind = "maven".into();
                }
            }
            "name" if depth == 0 => repo.name = text(&value).map(str::to_string),
            "username" => repo.user = secret(&value),
            "password" => repo.password = secret(&value),
            "PasswordCredentials" => repo.login = true,
            _ => {}
        }
    }
    repo
}

/// `text` of a properties file with its escapes worked out.
fn unescaped(text: &str) -> String {
    let mut units: Vec<u16> = vec![];
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('\\') {
        units.extend(before.encode_utf16());
        let code = after.strip_prefix('u').and_then(|code| code.get(..4));
        if let Some(unit) = code.and_then(|code| u16::from_str_radix(code, 16).ok()) {
            units.push(unit);
            rest = &after[5..];
            continue;
        }
        let mut chars = after.chars();
        let char = chars.next().map(|char| match char {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'f' => '\u{c}',
            other => other,
        });
        units.extend(
            char.iter()
                .flat_map(|c| c.encode_utf16(&mut [0; 2]).to_vec()),
        );
        rest = chars.as_str();
    }
    units.extend(rest.encode_utf16());
    String::from_utf16_lossy(&units)
}

/// Where the first of `ends` is in `text` that no backslash is for.
fn unescaped_at(text: &str, ends: &[char]) -> Option<usize> {
    let mut is_escaped = false;
    text.char_indices().find_map(|(at, char)| {
        let is_end = !is_escaped && ends.contains(&char);
        is_escaped = !is_escaped && char == '\\';
        is_end.then_some(at)
    })
}

/// What Java takes for space in a properties file.
const SPACE: [char; 3] = [' ', '\t', '\u{c}'];

/// The variables of a gradle.properties file, as Java reads them. What a value has
/// where it is can differ from it, and one that goes over lines is at no place.
pub(super) fn properties(source: &str) -> Vec<Variable> {
    let mut found = vec![];
    let mut lines = source.split_inclusive('\n');
    let mut start = 0;
    while let Some(line) = lines.next() {
        let at = start;
        start += line.len();
        let first = line.trim_start_matches(SPACE);
        let indent = line.len() - first.len();
        let mut text = first.trim_end_matches(['\r', '\n']).to_string();
        if text.is_empty() || text.starts_with(['#', '!']) {
            continue;
        }
        let mut is_one_line = true;
        // One that ends with a backslash goes on in the next line.
        while text.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1 {
            text.pop();
            is_one_line = false;
            let Some(next) = lines.next() else { break };
            start += next.len();
            let next = next.trim_start_matches(SPACE);
            text.push_str(next.trim_end_matches(['\r', '\n']));
        }
        // A name ends at the first of these, and can have space around the sign.
        let end = unescaped_at(&text, &['=', ':', ' ', '\t', '\u{c}']).unwrap_or(text.len());
        let (key, rest) = text.split_at(end);
        let rest = rest.trim_start_matches(SPACE);
        let rest = rest.strip_prefix(['=', ':']).unwrap_or(rest);
        // Space at the end is part of it.
        let value = rest.trim_start_matches(SPACE);
        let offset = at + indent + text.len() - value.len();
        let span = if is_one_line {
            offset..offset + value.len()
        } else {
            at..at
        };
        found.push(Variable {
            uses: vec![],
            name: unescaped(key),
            value: unescaped(value),
            span,
        });
    }
    found
}

/// The lines of a properties file as they are written, escapes and all.
pub(super) fn raw_properties(source: &str) -> Vec<Variable> {
    let mut found = vec![];
    let mut start = 0;
    for line in source.split_inclusive('\n') {
        let at = start;
        start += line.len();
        if line.trim_start().starts_with(['#', '!']) {
            continue;
        }
        // A name ends at the first of these, and can have space around the sign.
        let key = line.trim_start();
        let Some(end) = key.find(['=', ':', ' ', '\t']) else {
            continue;
        };
        let (key, rest) = key.split_at(end);
        let rest = rest.trim_start();
        let rest = rest.strip_prefix(['=', ':']).unwrap_or(rest).trim_start();
        let offset = line.len() - rest.len();
        let value = rest.trim_end();
        found.push(Variable {
            uses: vec![],
            name: key.to_string(),
            value: value.to_string(),
            span: at + offset..at + offset + value.len(),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use itertools::Itertools;

    use super::*;

    impl Script {
        pub(in super::super) fn parse(source: &str) -> Self {
            Self::read(Path::new("build.gradle"), source)
        }
    }

    #[test]
    fn only_kotlin_has_comments_in_comments() {
        let count = |path: &str, text: &str| {
            let source = format!("{text}\ndependencies {{ implementation(\"a:b:1.0\") }} /* */");
            Script::read(Path::new(path), &source).found.len()
        };
        for (text, groovy, kotlin) in [
            ("/* a /* b */", 1, 0),
            ("/* a /* b */ c */", 1, 1),
            ("/* é */", 1, 1),
            ("/*/ a", 0, 0),
        ] {
            assert_eq!(count("build.gradle", text), groovy, "{text}");
            assert_eq!(count("build.gradle.kts", text), kotlin, "{text}");
        }
    }

    #[test]
    fn a_module_for_a_plugin_stays() {
        let rules = r#"resolutionStrategy { eachPlugin {
            useModule("com.corp:build:1.0")
            useModule("com.corp:build:$corpVersion")
            useVersion(otherVersion)
        } }"#;
        let script = Script::parse(&format!("pluginManagement {{ {rules} }}"));
        assert!(script.found.is_empty() && script.named.is_empty());
        for name in ["corpVersion", "otherVersion"] {
            assert!(script.parts.contains(name), "{name}");
        }
        // Those of a project come from where its libraries do.
        assert_eq!(Script::parse(rules).found.len(), 1);
    }

    #[test]
    fn a_version_that_is_put_together_stays() {
        for (text, count) in [
            (r#"implementation("a:b:1.0")"#, 1),
            (r#"implementation("a:b:1.0") { transitive = false }"#, 1),
            (r#"implementation("a:b:1.0" + "-jre")"#, 0),
            (r#"implementation("a:b:" + v)"#, 0),
            (r#"implementation("x" + "a:b:1.0")"#, 0),
            (r#"implementation("a:b:1.0".trim())"#, 0),
            (
                r#"implementation(group: "a", name: "b", version: "1.0")"#,
                1,
            ),
            (
                r#"implementation(group: "a", name: "b", version: "1.0" + v)"#,
                0,
            ),
        ] {
            let script = Script::parse(&format!("dependencies {{\n{text}\n}}"));
            assert_eq!(script.found.len(), count, "{text}");
            assert_eq!(script.parts.contains("v"), text.contains("+ v"), "{text}");
        }
    }

    #[test]
    fn the_names_in_a_text_are_found() {
        assert_eq!(
            names_in("$rootProject.ext.log-a"),
            ["rootProject", "ext", "log"]
        );
        assert_eq!(names_in("1.${v + suffix}.$b"), ["v", "suffix", "b"]);
        assert!(names_in("1.0").is_empty());
        let script = Script::parse("var v = \"1.0\"\nv += \"-jre\"\nval w = v + \"$x\"");
        let variables = script.variables.iter();
        let found = variables.map(|v| (v.name.as_str(), v.value.as_str(), v.uses.join(" ")));
        assert_eq!(
            found.collect_vec(),
            [
                ("v", "1.0", String::new()),
                ("v", "", String::new()),
                ("w", "", "v x".to_string())
            ]
        );
    }

    #[test]
    fn a_variable_with_a_type_is_read() {
        let source = "val a: String = \"1.0\"\nval b: String by extra(\"2.0\")\nvar c: String? = a";
        let script = Script::parse(source);
        let named = |name: &str| script.variables.iter().find(|v| v.name == name).unwrap();
        assert_eq!(&source[named("a").span.clone()], "1.0");
        assert_eq!(&source[named("b").span.clone()], "2.0");
        assert_eq!(
            (named("c").value.as_str(), named("c").uses.join(" ")),
            ("", "a".into())
        );
    }

    #[test]
    fn a_filter_that_is_not_clear_is_told_apart() {
        let read = |text: &str| {
            let text = format!(
                "repositories {{ maven {{ url = \"https://a.example\"\ncontent {{\n{text}\n}} }} }}"
            );
            let repo = Script::parse(&text).repositories.remove(0);
            (repo.only, repo.never.len(), repo.unclear)
        };
        assert_eq!(read(""), (None, 0, false));
        assert_eq!(
            read("excludeGroup(\"a\")\nexcludeGroup(other)"),
            (None, 0, true)
        );
        assert_eq!(read("includeGroup(other)"), (None, 0, true));
        assert_eq!(read("includeGroup(\"com.\" + other)"), (None, 0, true));
        assert_eq!(read("includeGroup(\"com.$other\")"), (None, 0, true));
        assert_eq!(
            read("includeVersion(\"a\", \"$b\", \"1.0\")"),
            (None, 0, true)
        );
        let (only, _, unclear) = read(r#"includeVersion("a", "b", "1.0")"#);
        let only = only.unwrap();
        assert!(!unclear && matches!(only.as_slice(), [Filter::Versions(_)]));
        assert!(only[0].takes(&Package::parse("a:b").unwrap()));
        let (only, ..) = read(r#"includeModuleByRegex("a\\..*", "b.*")"#);
        let only = only.unwrap();
        assert!(only[0].takes(&Package::parse("a.c:bd").unwrap()));
        assert!(!only[0].takes(&Package::parse("ac:bd").unwrap()));
    }

    #[test]
    fn an_address_that_is_worked_out_is_not_known() {
        let url = |text: &str| {
            let script = Script::parse(&format!("repositories {{ maven {{\n{text}\n}} }}"));
            script.repositories[0].url.clone()
        };
        let known = Some("https://a.example".to_string());
        assert_eq!(url(r#"url = uri("https://a.example")"#), known);
        assert_eq!(url(r#"url 'https://a.example'"#), known);
        assert_eq!(url(r#"url = URI.create("https://a.example")"#), known);
        assert_eq!(url(r#"url = uri("https://a.example").resolve(path)"#), None);
        let script = "repositories { mavenCentral { url = uri(mirror) } }";
        let repos = Script::parse(script).repositories;
        assert_eq!((repos[0].kind.as_str(), &repos[0].url), ("maven", &None));
    }

    fn found(source: &str) -> (Vec<String>, Vec<String>) {
        let script = Script::parse(source);
        let found = script.found.iter().map(|found| {
            assert_eq!(source[found.span.clone()], found.version);
            format!("{} {}", found.name, found.version)
        });
        let named = script.named.iter();
        let named = named.map(|named| format!("{} {}", named.name, named.variable));
        (found.collect(), named.collect())
    }

    #[test]
    fn a_groovy_script_names_its_packages() {
        let source = r#"
plugins {
    id 'java' // id 'no' version '1.0'
    id 'com.diffplug.spotless' version '6.25.0' apply false
}
ext { log = '2.0.1' }
def junit = "5.10.0"
version = '1.2.3'
dependencies {
    implementation 'com.google.guava:guava:32.0-jre'
    implementation "org.slf4j:slf4j-api:$log"
    implementation "org.slf4j:slf4j-simple:${rootProject.ext.log}"
    /* implementation 'a:commented:1.0' */
    api group: 'org.apache', name: 'commons', version: '3.12'
    testImplementation platform("org.junit:junit-bom:$junit")
    runtimeOnly 'a:range:[1.0,2.0)'
    runtimeOnly 'a:open:1.+'
    runtimeOnly 'a:strict:1.0!!'
    runtimeOnly 'a:zip:1.1:sources@zip'
    implementation project(':lib')
}
println 'x:y:1.0'
"#;
        let (found, named) = found(source);
        assert_eq!(
            found,
            [
                "com.diffplug.spotless 6.25.0",
                "com.google.guava:guava 32.0-jre",
                "org.apache:commons 3.12",
                "a:zip 1.1",
            ]
        );
        assert_eq!(
            named,
            [
                "org.slf4j:slf4j-api log",
                "org.slf4j:slf4j-simple log",
                "org.junit:junit-bom junit"
            ]
        );
        let variables = Script::parse(source).variables;
        let log = variables.iter().find(|v| v.name == "log").unwrap();
        assert_eq!(&source[log.span.clone()], "2.0.1");
    }

    #[test]
    fn a_kotlin_script_names_its_packages() {
        let source = r#"
plugins {
    kotlin("jvm") version "2.0.0"
    id("org.shadow").version("8.1.1")
    alias(libs.plugins.spotless)
}
val ktor by extra("2.3.0")
dependencies {
    implementation("io.ktor:ktor-core:$ktor")
    implementation("com.acme", "lib", "1.4")
    implementation(group = "com.acme", name = "other", version = ktor)
}
"#;
        let (found, named) = found(source);
        assert_eq!(
            found,
            [
                "org.jetbrains.kotlin.jvm 2.0.0",
                "org.shadow 8.1.1",
                "com.acme:lib 1.4"
            ]
        );
        assert_eq!(named, ["io.ktor:ktor-core ktor", "com.acme:other ktor"]);
    }

    #[test]
    fn the_parts_of_a_package_are_no_variables() {
        let names = |source: &str| {
            let variables = Script::parse(source).variables.into_iter();
            variables.map(|variable| variable.name).collect::<Vec<_>>()
        };
        let none = [""; 0];
        let map = "dependencies { api group: 'a', name: 'b', version: '1.0' }";
        assert_eq!(names(map), none);
        let map = "dependencies { api([group: 'a', name: 'b', version: '1.0']) }";
        assert_eq!(names(map), none);
        let named = "dependencies { api(group = \"a\", name = \"b\",\n version = \"1.0\") }";
        assert_eq!(names(named), none);
        assert_eq!(names("def l = [b: [group: 'a', name: 'b']]"), ["l"]);
        assert_eq!(names("apply plugin: 'java'"), none);
        assert_eq!(
            names("ext = [\n  ktor: '1.0',\n  log: '2.0'\n]"),
            ["ext", "ktor", "log"]
        );
        assert_eq!(names("ext { ktor = '1.0' }"), ["ktor"]);
    }

    #[test]
    fn an_escape_makes_a_filter_unclear() {
        let read = |filter: &str| {
            let source = format!("repositories {{ google {{ content {{ {filter} }} }} }}");
            let repo = Script::parse(&source).repositories.remove(0);
            (repo.unclear, repo.only.is_some())
        };
        assert_eq!(read(r#"includeGroup("com.corp")"#), (false, true));
        assert_eq!(read(r#"includeGroupByRegex("com\\.corp")"#), (false, true));
        assert_eq!(read(r#"includeGroup("com.\u0063orp")"#), (true, false));
        let source = r#"repositories { maven("https://\u0061.example") }"#;
        assert_eq!(Script::parse(source).repositories[0].url, None);
    }

    #[test]
    fn repositories_are_read() {
        let source = r#"
pluginManagement { repositories { gradlePluginPortal() } }
dependencyResolutionManagement {
    repositories {
        val corpUrl = providers.gradleProperty("corpUrl")
        mavenCentral { content { excludeGroupByRegex("com\\.corp.*") } }
        google { content { includeGroupAndSubgroups("androidx") } }
        maven("https://a.example/m2")
        maven {
            name = "corp"
            url = uri("https://corp.example/m2")
            credentials {
                username = System.getenv("CORP_USER")
                password = providers.gradleProperty("corpPassword").get()
            }
        }
        maven { url = uri(corpUrl) }
        exclusiveContent {
            forRepository { maven { url 'https://b.example' } }
            filter { includeModule("b", "c") }
        }
        corp()
    }
}
publishing { repositories { maven { url = "https://out.example" } } }
configure<PublishingExtension> { repositories { maven("https://out.example") } }
apply from: 'https://c.example/more.gradle'
"#;
        let script = Script::parse(source);
        assert_eq!(script.applied, ["https://c.example/more.gradle"]);
        for source in [
            "apply from: 'a.gradle'",
            "apply(from = \"a.gradle\")",
            "apply(\n    from = \"a.gradle\"\n)",
            "apply(\n    from =\n        \"a.gradle\",\n)",
            "apply plugin: 'java',\n    from: 'a.gradle'",
            "apply([from: 'a.gradle'])",
            "apply(mapOf(\"from\" to \"a.gradle\"))",
            "apply {\n    from(\"a.gradle\")\n}",
        ] {
            assert_eq!(Script::parse(source).applied, ["a.gradle"], "{source}");
        }
        for source in [
            "apply plugin: 'java'\ncopy(from: 'a')",
            "apply plugin: 'java'\ntask.from 'a'",
            "apply(plugin = \"java\")\ntasks.jar { from(\"a\") }",
        ] {
            assert_eq!(Script::parse(source).applied, [""; 0], "{source}");
        }
        assert_eq!(Script::parse("apply from: 'a' + b").applied, [""]);
        let repos = script.repositories;
        let kinds = repos.iter().map(|repo| repo.kind.as_str());
        assert_eq!(
            kinds.collect::<Vec<_>>(),
            [
                "gradlePluginPortal",
                "mavenCentral",
                "google",
                "maven",
                "maven",
                "maven",
                "maven",
                "corp"
            ]
        );
        assert!(repos[0].plugins && !repos[1].plugins);
        assert_eq!(repos[2].only, Some(vec![Filter::Below("androidx".into())]));
        let corp = |name| repos[1].never[0].takes(&Package::parse(name).unwrap());
        assert!(corp("com.corp.x:a") && !corp("com.other:a") && !corp("org.com.corp:a"));
        assert_eq!(repos[3].url.as_deref(), Some("https://a.example/m2"));
        assert_eq!(repos[4].name.as_deref(), Some("corp"));
        assert_eq!(repos[4].user, Some(Secret::Variable("CORP_USER".into())));
        assert_eq!(
            repos[4].password,
            Some(Secret::Property("corpPassword".into()))
        );
        assert_eq!(repos[5].url, None);
        assert!(repos[6].exclusive);
        assert_eq!(repos[6].url.as_deref(), Some("https://b.example"));
        assert_eq!(
            repos[6].only,
            Some(vec![Filter::Package("b".into(), "c".into())])
        );
    }

    #[test]
    fn a_repository_in_a_variable_counts() {
        let read = |text: &str| {
            let script = Script::parse(&format!("repositories {{\n{text}\n}}"));
            let repos = script.repositories.into_iter();
            repos.map(|r| (r.kind, r.url, r.exclusive)).collect_vec()
        };
        let corp = "https://corp.example/m2";
        let maven = |exclusive: bool| ("maven".to_string(), Some(corp.to_string()), exclusive);
        let central = || ("mavenCentral".to_string(), None, false);
        let block = format!("val corp = maven {{\n url = uri(\"{corp}\")\n}}\nmavenCentral()");
        assert_eq!(read(&block), [maven(false), central()]);
        let short = format!("def corp = maven(\"{corp}\")\nmavenCentral()");
        assert_eq!(read(&short), [maven(false), central()]);
        assert_eq!(
            read("val token = System.getenv(\"A\")\nmavenCentral()"),
            [central()]
        );
        let only =
            "\nexclusiveContent {\n forRepositories(corp)\n filter { includeGroup(\"g\") }\n}";
        assert_eq!(read(&(short + only)), [central(), maven(true)]);
        let own = "repositories { maven(\"https://a.example/$v\") }";
        assert!(Script::parse(own).parts.contains("v"));
        assert_eq!(read(only), [("maven".to_string(), None, true)]);
    }

    #[test]
    fn properties_are_read_the_way_java_does() {
        for (text, name, value) in [
            (r"repoPath=rel\u0065ases", "repoPath", "releases"),
            (r"repo\u0050ath : a", "repoPath", "a"),
            (
                r"url=https\://corp.example/m2",
                "url",
                "https://corp.example/m2",
            ),
            (r"a\=b=c\\d", "a=b", r"c\d"),
            ("path = a/\\\n    b/\\\r\n  c\n", "path", "a/b/c"),
            ("a=b\\", "a", "b"),
            (r"a=\ud83d\ude00\é", "a", "😀é"),
            ("name", "name", ""),
            ("a = b \t\r\n", "a", "b \t"),
            (r"a=secret\ ", "a", "secret "),
            ("\u{c}a\u{c}\u{a0}b", "a", "\u{a0}b"),
        ] {
            let found = properties(text);
            let found = found.iter().map(|v| (v.name.as_str(), v.value.as_str()));
            assert_eq!(found.collect_vec(), [(name, value)], "{text}");
        }
        let two = properties("a=1\\\\\n# b=\\\nc=3\n\n");
        let names = two.iter().map(|v| v.name.as_str());
        assert_eq!(names.collect_vec(), ["a", "c"]);
        assert_eq!(two[1].span, 14..15);
        // The text at where the value would be in one line can look like it.
        let source = "a\\\n1=1\nb=2.0\n";
        let spans = properties(source).into_iter().map(|v| &source[v.span]);
        assert_eq!(spans.collect_vec(), ["", "2.0"]);
    }

    #[test]
    fn properties_are_read() {
        let source = "# a=1\nlog.version = 2.0\nother:3\n";
        let found = properties(source);
        assert_eq!(found.len(), 2);
        assert_eq!(&source[found[0].span.clone()], "2.0");
        assert_eq!(&source[found[1].span.clone()], "3");
    }

    #[test]
    fn a_script_that_is_cut_off_is_no_trouble() {
        for source in [
            "'",
            "\"é",
            "repositories {",
            "repositories { maven(",
            "/*",
            "'\\",
            "a = ",
            "version",
        ] {
            Script::parse(source);
        }
    }
}
