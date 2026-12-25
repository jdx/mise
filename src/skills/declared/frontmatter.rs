//! The `frontmatter` and `frontmatter_remove` of a `[skills]` entry, applied to
//! the YAML at the top of a skill's SKILL.md. The rest of the file, and
//! the keys the entry does not name, stay as upstream wrote them.

use std::path::Path;

use eyre::{Result, WrapErr, ensure, eyre};
use mise_config::skills::SkillDecl;
use mise_util::{yaml, yaml_merge};

use crate::file;

/// What the changed copy of a skill depends on besides its patches. Empty
/// without changes, so that a copy that is only patched keeps its place.
pub(super) fn digest_parts(decl: &SkillDecl) -> Vec<String> {
    if !decl.changes_frontmatter() {
        return vec![];
    }
    ["frontmatter".to_string(), decl.frontmatter.to_string()]
        .into_iter()
        .chain(decl.frontmatter_remove.iter().cloned())
        .collect()
}

/// Make the changes `decl` asks for to the SKILL.md in `skill_dir`.
pub(super) fn apply(skill_dir: &Path, decl: &SkillDecl) -> Result<()> {
    if !decl.changes_frontmatter() {
        return Ok(());
    }
    let path = skill_dir.join("SKILL.md");
    let text = file::read_to_string(&path)?;
    let changed = change(&text, decl)?;
    if changed != text {
        file::write(&path, changed)?;
    }
    Ok(())
}

fn change(text: &str, decl: &SkillDecl) -> Result<String> {
    let (set, remove) = (&decl.frontmatter, &decl.frontmatter_remove);
    let (open, block, rest) = split(text)
        .ok_or_else(|| eyre!("its SKILL.md does not start with a `---` frontmatter block"))?;
    let crlf = open.ends_with("\r\n");
    let mut changed = block.replace("\r\n", "\n");
    // agents forgive some YAML that cannot be edited safely, such as an
    // unquoted value holding `: `
    yaml::from_str::<yaml::Value>(&changed).map_err(|e| {
        // only a fetched skill takes patches
        let instead = match decl.is_local() {
            true => "",
            false => "; change it with `patches` instead",
        };
        eyre!("the frontmatter of its SKILL.md is not valid YAML{instead}: {e}")
    })?;
    if !set.is_empty() {
        let source = yaml::to_string(&to_yaml(&toml::Value::Table(set.clone())))?;
        changed = yaml_merge::merge_yaml(&changed, &source)
            .wrap_err("could not set keys in the frontmatter of its SKILL.md")?;
    }
    if !remove.is_empty() {
        changed = yaml_merge::remove_yaml_keys(&changed, remove)
            .wrap_err("could not remove keys from the frontmatter of its SKILL.md")?;
    }
    if !changed.is_empty() && !changed.ends_with('\n') {
        changed.push('\n');
    }
    if crlf {
        changed = changed.replace('\n', "\r\n");
    }
    Ok(format!("{open}{changed}{rest}"))
}

/// A key the entry sets or removes whose upstream value is not what it was.
#[derive(Debug, PartialEq)]
pub(super) struct Drift {
    /// The key, with the keys of the tables it is in: `metadata.owner`.
    pub key: String,
    /// The setting that hides the change.
    pub setting: &'static str,
    /// The upstream values, as JSON so that none reaches the terminal raw.
    pub old: Option<String>,
    pub new: Option<String>,
}

/// What upstream changed between the SKILL.md `old` and `new` in the keys that
/// `decl` overrides, which the changed copy would not show. Nothing when either
/// has no frontmatter to read.
pub(super) fn drift(old: &str, new: &str, decl: &SkillDecl) -> Result<Vec<Drift>> {
    let (old, new) = (parse(old)?, parse(new)?);
    let mut found = vec![];
    for key in &decl.frontmatter_remove {
        let (old, new) = (old.get(key.as_str()), new.get(key.as_str()));
        if old != new {
            found.push(Drift::new(key.clone(), "frontmatter_remove", old, new));
        }
    }
    if let yaml::Value::Mapping(set) = to_yaml(&toml::Value::Table(decl.frontmatter.clone())) {
        compare(&set, Some(&old), Some(&new), "", &mut found);
    }
    Ok(found)
}

/// Follow `set` as far as it merges into upstream's tables, so that a change to
/// a key beside the ones it sets, which the copy keeps, is not reported.
fn compare(
    set: &yaml::Mapping,
    old: Option<&yaml::Value>,
    new: Option<&yaml::Value>,
    prefix: &str,
    found: &mut Vec<Drift>,
) {
    for (key, value) in set {
        let Some(name) = key.as_str() else { continue };
        let (old, new) = (old.and_then(|v| v.get(name)), new.and_then(|v| v.get(name)));
        let merges = |v: Option<&yaml::Value>| v.is_none_or(|v| v.as_mapping().is_some());
        match value {
            yaml::Value::Mapping(inner) if merges(old) && merges(new) => {
                compare(inner, old, new, &format!("{prefix}{name}."), found)
            }
            _ if old != new => found.push(Drift::new(
                format!("{prefix}{name}"),
                "frontmatter",
                old,
                new,
            )),
            _ => {}
        }
    }
}

impl Drift {
    fn new(
        key: String,
        setting: &'static str,
        old: Option<&yaml::Value>,
        new: Option<&yaml::Value>,
    ) -> Self {
        let show = |v: &yaml::Value| serde_json::to_string(v).unwrap_or_else(|_| "?".into());
        Self {
            key,
            setting,
            old: old.map(show),
            new: new.map(show),
        }
    }
}

/// The YAML at the top of `text`, or null where it has none.
fn parse(text: &str) -> Result<yaml::Value> {
    let Some((_, block, _)) = split(text) else {
        let opened = text
            .lines()
            .next()
            .is_some_and(|l| l.trim_start_matches('\u{feff}').trim_end() == "---");
        ensure!(!opened, "its frontmatter is not closed by a `---` line");
        return Ok(yaml::Value::Null);
    };
    yaml::from_str(&block.replace("\r\n", "\n"))
        .map_err(|err| eyre!("could not parse its frontmatter: {err}"))
}

/// The opening `---` line, the YAML, and everything from the closing `---`.
fn split(text: &str) -> Option<(&str, &str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let open = lines.next()?;
    if open.trim_start_matches('\u{feff}').trim_end() != "---" {
        return None;
    }
    let mut end = open.len();
    for line in lines {
        if line.trim_end() == "---" {
            return Some((open, &text[open.len()..end], &text[end..]));
        }
        end += line.len();
    }
    None
}

/// YAML has no datetime of its own, so one is written as its text.
fn to_yaml(value: &toml::Value) -> yaml::Value {
    match value {
        toml::Value::String(s) => yaml::Value::from(s.as_str()),
        toml::Value::Integer(n) => yaml::Value::from(*n),
        toml::Value::Float(n) => yaml::Value::from(*n),
        toml::Value::Boolean(b) => yaml::Value::from(*b),
        toml::Value::Datetime(d) => yaml::Value::from(d.to_string()),
        toml::Value::Array(a) => yaml::Value::Sequence(a.iter().map(to_yaml).collect()),
        toml::Value::Table(t) => yaml::Value::Mapping(
            t.iter()
                .map(|(k, v)| (yaml::Value::from(k.as_str()), to_yaml(v)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    fn change(text: &str, set: &toml::Table, remove: &[String]) -> Result<String> {
        change_from("github:a/b", text, set, remove)
    }

    fn change_from(
        source: &str,
        text: &str,
        set: &toml::Table,
        remove: &[String],
    ) -> Result<String> {
        let mut decl = SkillDecl::new("a", source, "skills/a", None)?;
        decl.frontmatter = set.clone();
        decl.frontmatter_remove = remove.to_vec();
        super::change(text, &decl)
    }

    #[test]
    fn keys_are_set_and_removed_and_the_rest_is_kept() {
        let text = "---\nname: pdf\ndescription: >\n  Fill forms.\n  Merge files.\n# who\nmetadata:\n  author: them\nallowed-tools: Read\n---\n\n# PDF\n\n---\nbody\n";
        let set = table(
            "disable-model-invocation = true\ndescription = \"Only: PDFs\"\nmetadata = { owner = \"me\" }",
        );
        assert_eq!(
            change(text, &set, &["allowed-tools".into()]).unwrap(),
            "---\nname: pdf\n# who\ndescription: \"Only: PDFs\"\nmetadata:\n  author: them\n  owner: me\ndisable-model-invocation: true\n---\n\n# PDF\n\n---\nbody\n"
        );
    }

    #[test]
    fn values_keep_their_types_and_line_endings() {
        let set = table(
            "a = \"yes\"\nb = \"1.0\"\nc = \"null\"\nd = [\"Bash(x:*)\", \"#\"]\ne = \"two\\nlines\\n\"\nf = 2",
        );
        let text = "\u{feff}---\r\nname: x\r\n---\r\nbody\r\n";
        assert_eq!(
            change(text, &set, &[]).unwrap(),
            "\u{feff}---\r\nname: x\r\na: \"yes\"\r\nb: \"1.0\"\r\nc: \"null\"\r\nd:\r\n- Bash(x:*)\r\n- '#'\r\ne: |\r\n  two\r\n  lines\r\nf: 2\r\n---\r\nbody\r\n"
        );
    }

    #[test]
    fn removing_a_key_that_is_not_there_changes_nothing() {
        let text = "---\nname: x\n---\n";
        assert_eq!(change(text, &table(""), &["model".into()]).unwrap(), text);
    }

    #[test]
    fn frontmatter_that_is_not_yaml_is_refused() {
        let text = "---\ndescription: Use when: asked\n---\n";
        let err = change(text, &table("a = 1"), &[]).unwrap_err();
        assert!(err.to_string().contains("`patches`"), "{err}");
        // which the skill of an npm package does not take
        let err = change_from("node_modules:a", text, &table("a = 1"), &[]).unwrap_err();
        assert!(!err.to_string().contains("`patches`"), "{err}");
    }

    #[test]
    fn only_changes_to_overridden_keys_are_drift() {
        let decl: SkillDecl = toml::from_str(
            r#"
            source = "github:a/b"
            frontmatter_remove = ["license"]
            frontmatter = { description = "mine", metadata = { owner = "me" }, model = "x" }
            "#,
        )
        .unwrap();
        let old =
            "---\nname: a\ndescription: Forms.\nlicense: MIT\nmetadata:\n  author: a\n---\nbody\n";
        // the body and the keys the entry does not name may change
        let new =
            "---\nname: b\ndescription: Forms.\nlicense: MIT\nmetadata:\n  author: b\n---\nnew\n";
        assert_eq!(drift(old, new, &decl).unwrap(), vec![]);
        let new = "---\r\ndescription: All \"files\".\r\nmetadata:\r\n  owner: them\r\n---\r\n";
        let found = drift(old, new, &decl)
            .unwrap()
            .into_iter()
            .map(|d| (d.key, d.old, d.new))
            .collect::<Vec<_>>();
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            found,
            vec![
                ("license".into(), some(r#""MIT""#), None),
                (
                    "description".into(),
                    some(r#""Forms.""#),
                    some(r#""All \"files\".""#)
                ),
                ("metadata.owner".into(), None, some(r#""them""#)),
            ]
        );
        // unreadable YAML is not the same as nothing having changed
        assert!(drift("---\nname: [\n---\n", new, &decl).is_err());
        assert!(drift("---\nname: pdf\n", new, &decl).is_err());
    }

    #[test]
    fn a_skill_without_frontmatter_is_refused() {
        for text in ["# x\n", "---\nname: x\n"] {
            assert!(change(text, &table("a = 1"), &[]).is_err(), "{text:?}");
        }
    }
}
