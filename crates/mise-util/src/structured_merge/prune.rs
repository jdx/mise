//! Take keys a merge wrote back out of a file once its source no longer sets
//! them.
//!
//! The caller keeps [`owned_keys`] of the source it merged last. When a key
//! leaves the source, [`prune`] removes it from the target if it still holds
//! the recorded value, and reports it as changed otherwise. A table goes only
//! when removing such keys is what emptied it.
//!
//! What to remove is decided on parsed values, the same way for every format.
//! Each format then edits its own text, and the result is parsed again and
//! compared with what was decided, so an edit that would reach further (a
//! YAML anchor, say) is refused instead of written.

use super::*;
use crate::hash::hash_sha256_to_str;
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use toml_edit::Table;

/// A key a merge source sets: where it is, and a digest of its value. The
/// value itself may be a secret, so it is never kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedKey {
    /// one segment per table; an INI key is `[section, key]`, with an empty
    /// section for the keys before the first header
    pub path: Vec<String>,
    /// empty when the value cannot be told apart from a similar one, so it
    /// never counts as unchanged
    pub digest: String,
}

impl OwnedKey {
    /// The key as shown to a user, such as `plugins."old@market".enabled`.
    pub fn display(&self) -> String {
        display_path(&self.path)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// the target's new text, the same bytes when nothing was removed
    pub text: String,
    /// the recorded keys that were removed, as shown to a user
    pub removed: Vec<String>,
    /// the recorded keys that stay because their value is no longer the
    /// recorded one
    pub changed: Vec<String>,
}

/// A document as tables of leaves. A leaf is the value written in one
/// canonical way, so equal values compare equal however they are spelled.
#[derive(Debug, Clone, PartialEq)]
enum Node {
    Table(Tree),
    Leaf(String),
}

type Tree = IndexMap<String, Node>;

/// What an empty table counts as when a source declares one.
const EMPTY_TABLE: &str = "{}";

/// Starts the text of a leaf that does not say everything about its value.
const UNSURE: char = '\0';

/// Every key `source` sets, tables descended into. An empty table is a key of
/// its own.
pub fn owned_keys(format: Format, source: &str) -> Result<Vec<OwnedKey>> {
    let mut keys = vec![];
    collect_keys(&tree(format, source, "source")?, &mut vec![], &mut keys);
    Ok(keys)
}

/// The `recorded` keys none of the `sources` sets any more.
pub fn retired(format: Format, recorded: &[OwnedKey], sources: &[&str]) -> Result<Vec<OwnedKey>> {
    let kept = kept_keys(format, sources)?;
    Ok(recorded
        .iter()
        .filter(|key| !is_set(&key.path, &kept))
        .cloned()
        .collect())
}

/// The [`retired`] keys `target` still has: those that hold the recorded value,
/// and those that hold another one, or one that cannot be compared.
pub fn compare(
    format: Format,
    target: &str,
    recorded: &[OwnedKey],
    sources: &[&str],
) -> Result<(Vec<OwnedKey>, Vec<OwnedKey>)> {
    let target = tree(format, target, "target")?;
    Ok(retired(format, recorded, sources)?
        .into_iter()
        .filter(|key| lookup(&target, &key.path).is_some())
        .partition(|key| {
            !key.digest.is_empty()
                && lookup(&target, &key.path).is_some_and(|node| digest(node) == key.digest)
        }))
}

/// Remove from `target` the `recorded` keys none of the `sources` sets any
/// more, where they still hold the recorded value.
pub fn prune(
    format: Format,
    target: &str,
    recorded: &[OwnedKey],
    sources: &[&str],
) -> Result<Pruned> {
    let (held, changed) = compare(format, target, recorded, sources)?;
    let mut out = Pruned {
        text: target.to_string(),
        removed: held.iter().map(OwnedKey::display).collect(),
        changed: changed.iter().map(OwnedKey::display).collect(),
    };
    if held.is_empty() {
        return Ok(out);
    }
    let kept = kept_keys(format, sources)?;
    let removed: Vec<_> = held.into_iter().map(|key| key.path).collect();
    let mut left = tree(format, target, "target")?;
    for path in &removed {
        take(&mut left, path);
    }
    // a table these keys filled goes with them, unless a source declares it
    let declared = |path: &[String]| kept.iter().any(|(key, _)| key.starts_with(path));
    let mut paths: IndexSet<Vec<String>> = IndexSet::new();
    for mut path in removed {
        while let [parent @ .., _] = path.as_slice()
            && !parent.is_empty()
            && !declared(parent)
        {
            match lookup(&left, parent) {
                Some(Node::Table(table)) if table.is_empty() => {
                    take(&mut left, parent);
                }
                // already gone with a sibling
                None => {}
                Some(_) => break,
            }
            path.pop();
        }
        paths.insert(path);
    }
    let paths: Vec<&[String]> = paths
        .iter()
        .filter(|path| {
            !paths
                .iter()
                .any(|other| other.len() < path.len() && path.starts_with(other))
        })
        .map(Vec::as_slice)
        .collect();
    let text = match format {
        Format::Json => remove_json(target, &paths)?,
        Format::Jsonc => remove_jsonc(target, &paths)?,
        Format::Toml => remove_toml(target, &paths)?,
        Format::Yaml => remove_yaml(target, &paths)?,
        Format::Ini => ini_merge::remove(target, &paths)?,
    };
    let same = tree(format, &text, "target")
        .is_ok_and(|found| without_empty(&found) == without_empty(&left));
    if !same {
        bail!(
            "removing {} from the {} target in place would change other values, \
             for example through an anchor and its aliases; edit this file by hand",
            out.removed.join(", "),
            format.name()
        );
    }
    out.text = text;
    Ok(out)
}

/// The keys `sources` set, and whether each is an empty table.
fn kept_keys(format: Format, sources: &[&str]) -> Result<Vec<(Vec<String>, bool)>> {
    let empty = digest_text(EMPTY_TABLE);
    let mut kept = vec![];
    for source in sources {
        kept.extend(
            owned_keys(format, source)?
                .into_iter()
                .map(|key| (key.path, key.digest == empty)),
        );
    }
    Ok(kept)
}

/// Whether a source sets the key at `path`: that key, one inside it, or a
/// value in place of a table that held it. An empty table sets nothing inside.
fn is_set(path: &[String], kept: &[(Vec<String>, bool)]) -> bool {
    kept.iter()
        .any(|(key, empty)| key.starts_with(path) || !empty && path.starts_with(key))
}

fn collect_keys(tree: &Tree, prefix: &mut Vec<String>, keys: &mut Vec<OwnedKey>) {
    for (name, node) in tree {
        prefix.push(name.clone());
        match node {
            Node::Table(table) if !table.is_empty() => collect_keys(table, prefix, keys),
            _ => keys.push(OwnedKey {
                path: prefix.clone(),
                digest: digest(node),
            }),
        }
        prefix.pop();
    }
}

fn digest(node: &Node) -> String {
    match node {
        Node::Leaf(value) if value.starts_with(UNSURE) => String::new(),
        Node::Leaf(value) => digest_text(value),
        Node::Table(table) if table.is_empty() => digest_text(EMPTY_TABLE),
        // no recorded key is a table with keys in it
        Node::Table(_) => String::new(),
    }
}

fn digest_text(value: &str) -> String {
    hash_sha256_to_str(value)
}

fn lookup<'a>(tree: &'a Tree, path: &[String]) -> Option<&'a Node> {
    let (first, rest) = path.split_first()?;
    let node = tree.get(first)?;
    match node {
        _ if rest.is_empty() => Some(node),
        Node::Table(table) => lookup(table, rest),
        Node::Leaf(_) => None,
    }
}

fn take(tree: &mut Tree, path: &[String]) {
    match path {
        [] => {}
        [last] => {
            tree.shift_remove(last);
        }
        [first, rest @ ..] => {
            if let Some(Node::Table(table)) = tree.get_mut(first) {
                take(table, rest);
            }
        }
    }
}

fn without_empty(tree: &Tree) -> Tree {
    tree.iter()
        .filter_map(|(key, node)| match node {
            Node::Table(table) => {
                let table = without_empty(table);
                (!table.is_empty()).then(|| (key.clone(), Node::Table(table)))
            }
            Node::Leaf(_) => Some((key.clone(), node.clone())),
        })
        .collect()
}

/// `a.b`, with a segment that is more than a bare word quoted and an INI key
/// outside any section shown by its name alone.
fn display_path(path: &[String]) -> String {
    path.iter()
        .filter(|segment| !segment.is_empty() || path.len() == 1)
        .map(|segment| {
            let bare = !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
            if bare {
                segment.clone()
            } else {
                Value::from(segment.as_str()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn tree(format: Format, text: &str, what: &str) -> Result<Tree> {
    if format == Format::Ini {
        return Ok(ini_merge::values(text, what)?
            .into_iter()
            .map(|(section, keys)| {
                let keys = keys
                    .into_iter()
                    .map(|(key, value)| {
                        // a key with no `=` is not a key with an empty value
                        let value = value.map_or("none".to_string(), |v| format!("={v}"));
                        (key, Node::Leaf(value))
                    })
                    .collect();
                (section, Node::Table(keys))
            })
            .collect());
    }
    Ok(match parse(format, text, what, true)? {
        Doc::Json(Value::Object(map)) => map
            .iter()
            .map(|(key, value)| (key.clone(), json_node(value)))
            .collect(),
        Doc::Toml(table) => toml_tree(&table),
        Doc::YamlValues(map) => {
            let mut tree = yaml_tree(&map)?;
            // parsed values drop tags, so `!secret a` would equal `a`
            match yaml_features(text) {
                // the tree with the tags does not resolve aliases, so any value
                // may have a tag that is not seen here
                (true, true) => tree
                    .values_mut()
                    .for_each(|node| mark_unsure(node, "tags and aliases")),
                (true, false) => {
                    if let Doc::YamlTree(Some(doc)) = parse(format, text, what, false)? {
                        add_yaml_tags(&mut tree, &doc.root);
                    }
                }
                _ => {}
            }
            tree
        }
        _ => unreachable!("parsed as a table of the format"),
    })
}

fn json_node(value: &Value) -> Node {
    match value {
        Value::Object(map) => Node::Table(
            map.iter()
                .map(|(key, value)| (key.clone(), json_node(value)))
                .collect(),
        ),
        _ => Node::Leaf(canonical_json(value)),
    }
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => list(items.iter().map(canonical_json)),
        Value::Object(map) => table(map.iter().map(|(k, v)| (quoted(k), canonical_json(v)))),
        _ => value.to_string(),
    }
}

fn toml_tree(table: &toml::Table) -> Tree {
    table
        .iter()
        .map(|(key, value)| {
            let node = match value {
                toml::Value::Table(table) => Node::Table(toml_tree(table)),
                _ => Node::Leaf(canonical_toml(value)),
            };
            (key.clone(), node)
        })
        .collect()
}

fn canonical_toml(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => quoted(s),
        toml::Value::Array(items) => list(items.iter().map(canonical_toml)),
        toml::Value::Table(map) => table(map.iter().map(|(k, v)| (quoted(k), canonical_toml(v)))),
        // numbers, booleans and dates, each spelled unlike the others
        _ => value.to_string(),
    }
}

fn yaml_tree(map: &yaml::Mapping) -> Result<Tree> {
    let mut tree = Tree::new();
    for (key, value) in map {
        let mut node = match value {
            yaml::Value::Mapping(map) => Node::Table(yaml_tree(map)?),
            _ => Node::Leaf(canonical_yaml(value)),
        };
        // a path does not tell `1` from `"1"`
        if !matches!(key, yaml::Value::String(_)) {
            mark_unsure(&mut node, "key");
        }
        let name = yaml_key(key);
        if tree.insert(name.clone(), node).is_some() {
            bail!("the YAML mapping has keys that differ only in type: {name}");
        }
    }
    Ok(tree)
}

fn yaml_key(key: &yaml::Value) -> String {
    match key {
        yaml::Value::String(name) => name.clone(),
        _ => canonical_yaml(key),
    }
}

fn canonical_yaml(value: &yaml::Value) -> String {
    match value {
        yaml::Value::Null => "null".to_string(),
        yaml::Value::Bool(b) => b.to_string(),
        yaml::Value::Number(n) => n.to_string(),
        yaml::Value::String(s) => quoted(s),
        yaml::Value::Sequence(items) => list(items.iter().map(canonical_yaml)),
        yaml::Value::Mapping(map) => table(
            map.iter()
                .map(|(k, v)| (canonical_yaml(k), canonical_yaml(v))),
        ),
    }
}

/// Mark every value in `node` as one that cannot be compared, because of
/// `why`, which still counts when two trees are.
fn mark_unsure(node: &mut Node, why: &str) {
    match node {
        Node::Table(table) if !table.is_empty() => {
            table.values_mut().for_each(|node| mark_unsure(node, why));
        }
        Node::Table(_) => *node = Node::Leaf(format!("{UNSURE}{EMPTY_TABLE} {why}")),
        Node::Leaf(value) => *value = format!("{UNSURE}{value} {why}"),
    }
}

/// Add the tag of each scalar to its leaf. A tag on a mapping, or on
/// something inside a sequence, leaves the value unsure instead.
fn add_yaml_tags(tree: &mut Tree, map: &yaml_edit::Mapping) {
    let mut nodes: IndexMap<String, yaml_edit::YamlNode> = map
        .iter()
        .filter_map(|(key, value)| Some((yaml_node_name(&key)?, value)))
        .collect();
    for (name, node) in tree {
        let Some(value) = nodes.swap_remove(name) else {
            mark_unsure(node, "tag");
            continue;
        };
        if let (Node::Table(table), yaml_edit::YamlNode::Mapping(map)) = (&mut *node, &value) {
            add_yaml_tags(table, map);
            continue;
        }
        let text = value.to_string();
        let tags: Vec<_> = yaml_edit::lex(&text)
            .into_iter()
            .filter(|(kind, _)| *kind == yaml_edit::SyntaxKind::TAG)
            .map(|(_, tag)| tag)
            .collect();
        match node {
            _ if tags.is_empty() => {}
            // text is quoted, so only a list starts this way
            Node::Leaf(leaf) if !leaf.starts_with('[') => {
                leaf.push(' ');
                leaf.push_str(&tags.join(" "));
            }
            _ => mark_unsure(node, &tags.join(" ")),
        }
    }
}

fn yaml_node_name(key: &yaml_edit::YamlNode) -> Option<String> {
    key.as_scalar().map(|scalar| scalar.as_string())
}

fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

fn list(items: impl Iterator<Item = String>) -> String {
    format!("[{}]", items.collect::<Vec<_>>().join(","))
}

/// Entries in key order, since a table's order is not part of its value.
fn table(entries: impl Iterator<Item = (String, String)>) -> String {
    let mut entries: Vec<_> = entries.map(|(k, v)| format!("{k}:{v}")).collect();
    entries.sort();
    format!("{{{}}}", entries.join(","))
}

fn remove_json(target: &str, paths: &[&[String]]) -> Result<String> {
    let existing: IndexMap<String, Box<RawValue>> =
        serde_json::from_str(target).map_err(|e| eyre!("failed to parse the JSON target: {e}"))?;
    let mut out = String::new();
    let left = remove_json_keys(existing, paths)?;
    print_json_object(&left, 0, &json_indent(target), &mut out)?;
    if target.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn remove_json_keys(
    existing: IndexMap<String, Box<RawValue>>,
    paths: &[&[String]],
) -> Result<IndexMap<String, JsonNode>> {
    let mut left = IndexMap::new();
    for (key, raw) in existing {
        let inside: Vec<&[String]> = paths
            .iter()
            .filter_map(|path| path.split_first())
            .filter(|(first, _)| **first == key)
            .map(|(_, rest)| rest)
            .collect();
        if inside.iter().any(|rest| rest.is_empty()) {
            continue;
        }
        let node = if inside.is_empty() {
            JsonNode::Raw(raw)
        } else {
            JsonNode::Object(remove_json_keys(serde_json::from_str(raw.get())?, &inside)?)
        };
        left.insert(key, node);
    }
    Ok(left)
}

fn remove_jsonc(target: &str, paths: &[&[String]]) -> Result<String> {
    let root = parse_jsonc(target).map_err(|e| eyre!("failed to parse the JSONC target: {e}"))?;
    for path in paths {
        let Some((last, tables)) = path.split_last() else {
            continue;
        };
        let object = tables.iter().try_fold(root.object_value(), |object, key| {
            Some(effective_jsonc_prop(&object?, key)?.object_value())
        });
        let Some(Some(object)) = object else { continue };
        // every one of a repeated key, or an earlier value would take effect
        for prop in object.properties() {
            if prop.decoded_name().as_deref() == Some(last) {
                prop.remove();
            }
        }
    }
    Ok(root.to_string())
}

fn remove_yaml(target: &str, paths: &[&[String]]) -> Result<String> {
    let file = yaml_edit::YamlFile::from_str(target)
        .map_err(|e| eyre!("failed to parse the YAML target: {e}"))?;
    for path in paths {
        let Some(root) = root_mapping(&file, "target", false)? else {
            break;
        };
        let Some((last, tables)) = path.split_last() else {
            continue;
        };
        let find = |map: &yaml_edit::Mapping, name: &str| {
            map.keys()
                .find(|key| yaml_node_name(key).as_deref() == Some(name))
        };
        let map = tables.iter().try_fold(root, |map, name| {
            map.get(find(&map, name)?)?.as_mapping().cloned()
        });
        if let Some(map) = map
            && let Some(key) = find(&map, last)
        {
            map.remove(key);
        }
    }
    Ok(file.to_string())
}

fn remove_toml(target: &str, paths: &[&[String]]) -> Result<String> {
    let mut doc = target
        .parse::<DocumentMut>()
        .map_err(|e| eyre!("failed to parse the TOML target: {e}"))?;
    for path in paths {
        let Some((last, tables)) = path.split_last() else {
            continue;
        };
        let mut parent: &mut dyn TableLike = doc.as_table_mut();
        let mut found = true;
        // where the removed text was, to find what comes after it
        let mut position = None;
        for name in tables {
            // checked first, as a borrow returned from a loop cannot be retried
            if parent
                .get(name)
                .is_none_or(|item| item.as_table_like().is_none())
            {
                found = false;
                break;
            }
            let item = parent.get_mut(name).expect("checked above");
            if let Some(table) = item.as_table() {
                position = table.position().or(position);
            }
            parent = item.as_table_like_mut().expect("checked above");
        }
        if !found {
            continue;
        }
        let index = parent.iter().position(|(key, _)| key == last);
        let above_key = parent
            .key(last)
            .and_then(|key| key.leaf_decor().prefix()?.as_str().map(str::to_string));
        let Some(removed) = parent.remove(last) else {
            continue;
        };
        let mut comments = String::new();
        match &removed {
            Item::Table(_) | Item::ArrayOfTables(_) => {
                let mut headers = vec![];
                each_table(&removed, &mut |table| {
                    let above = table.decor().prefix().and_then(|prefix| prefix.as_str());
                    headers.push((table.position(), above.unwrap_or_default().to_string()));
                });
                headers.sort_by_key(|(at, _)| *at);
                position = headers.iter().filter_map(|(at, _)| *at).max().or(position);
                for (_, above) in &headers {
                    comments.push_str(detached_comments(above));
                }
            }
            _ => {
                comments.push_str(detached_comments(above_key.as_deref().unwrap_or_default()));
                // the next line of the same table takes the comments
                let next = index
                    .and_then(|index| parent.iter().nth(index))
                    .filter(|(_, item)| item.is_value())
                    .map(|(key, _)| key.to_string());
                if !comments.is_empty()
                    && let Some(mut key) = next.and_then(|next| parent.key_mut(&next))
                {
                    let decor = key.leaf_decor_mut();
                    let own = decor.prefix().and_then(|prefix| prefix.as_str());
                    let prefix = format!("{comments}{}", own.unwrap_or_default());
                    decor.set_prefix(prefix);
                    comments.clear();
                }
            }
        }
        if !comments.is_empty() {
            prepend_after(&mut doc, position, &comments);
        }
    }
    let out = doc.to_string();
    // the first line's blank separator is no longer between anything
    Ok(if target.starts_with(['\n', '\r']) {
        out
    } else {
        out.trim_start_matches(['\n', '\r']).to_string()
    })
}

/// The comments in `above`, the text before a key or header, that a blank line
/// sets apart from it. They describe the file and not the key, so they stay
/// when it goes.
fn detached_comments(above: &str) -> &str {
    let mut end = 0;
    let mut at = 0;
    for line in above.split_inclusive('\n') {
        at += line.len();
        if line.trim().is_empty() && line.ends_with('\n') {
            end = at;
        }
    }
    let detached = &above[..end];
    if detached.contains('#') { detached } else { "" }
}

/// Every table with a header in `item`, itself included.
fn each_table(item: &Item, visit: &mut dyn FnMut(&Table)) {
    match item {
        Item::Table(table) => {
            visit(table);
            for (_, item) in table.iter() {
                each_table(item, visit);
            }
        }
        Item::ArrayOfTables(tables) => {
            for table in tables.iter() {
                visit(table);
                for (_, item) in table.iter() {
                    each_table(item, visit);
                }
            }
        }
        _ => {}
    }
}

/// Put `comments` above the first header after `position`, or at the end of
/// the document when there is none.
fn prepend_after(doc: &mut DocumentMut, position: Option<isize>, comments: &str) {
    let mut next: Option<isize> = None;
    each_table(&Item::Table(doc.as_table().clone()), &mut |table| {
        if let Some(at) = table.position()
            && !table.is_implicit()
            && position.is_none_or(|position| at > position)
            && next.is_none_or(|next| at < next)
        {
            next = Some(at);
        }
    });
    let placed = next.is_some_and(|next| prepend_at(doc.as_table_mut(), next, comments));
    if !placed {
        let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
        doc.set_trailing(format!("{comments}{trailing}"));
    }
}

fn prepend_at(table: &mut Table, position: isize, comments: &str) -> bool {
    if table.position() == Some(position) && !table.is_implicit() {
        let decor = table.decor_mut();
        let own = decor.prefix().and_then(|prefix| prefix.as_str());
        let prefix = format!("{comments}{}", own.unwrap_or_default());
        decor.set_prefix(prefix);
        return true;
    }
    table.iter_mut().any(|(_, item)| match item {
        Item::Table(table) => prepend_at(table, position, comments),
        Item::ArrayOfTables(tables) => tables
            .iter_mut()
            .any(|table| prepend_at(table, position, comments)),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    /// Merge `before`, then prune what `after` no longer sets.
    fn retire(format: Format, target: &str, before: &str, after: &str) -> Pruned {
        let merged = merge(format, target, before).unwrap();
        let recorded = owned_keys(format, before).unwrap();
        let merged = merge(format, &merged, after).unwrap();
        prune(format, &merged, &recorded, &[after]).unwrap()
    }

    const FORMATS: [Format; 5] = [
        Format::Json,
        Format::Jsonc,
        Format::Toml,
        Format::Yaml,
        Format::Ini,
    ];

    #[test]
    fn a_retired_toml_table_goes_and_the_rest_stays() {
        let target = "# codex\n\n[plugins.\"app@market\"]\nenabled = true # mine\n";
        let before = "model = \"gpt-5\"\n\n[plugins.\"old@market\"]\nenabled = true\n";
        let pruned = retire(Format::Toml, target, before, "model = \"gpt-5\"\n");
        assert_eq!(pruned.removed, ["plugins.\"old@market\".enabled"]);
        assert_eq!(pruned.changed, [] as [&str; 0]);
        assert!(!pruned.text.contains("old@market"), "{}", pruned.text);
        assert!(
            pruned
                .text
                .contains("[plugins.\"app@market\"]\nenabled = true # mine\n"),
            "{}",
            pruned.text
        );
        assert!(pruned.text.contains("# codex\n"), "{}", pruned.text);
    }

    #[test]
    fn toml_keeps_comments_set_apart_from_the_removed_key() {
        let recorded = owned_keys(Format::Toml, "a = 1\nb.c = 1\n[t]\nx = 1\n").unwrap();
        // the file's own header moves to the next key, the key's comment goes
        let text = "# my file\n\n# about a\na = 1\nz = 2\n";
        assert_eq!(
            prune(Format::Toml, text, &recorded, &[]).unwrap().text,
            "# my file\n\nz = 2\n"
        );
        // or to the next header
        let text = "# my file\n\na = 1\n\n[z]\nk = 1\n";
        assert_eq!(
            prune(Format::Toml, text, &recorded, &[]).unwrap().text,
            "# my file\n\n\n[z]\nk = 1\n"
        );
        // or stays at the end
        let text = "z = 1\n\n# keep\n\n[t]\nx = 1\n";
        assert_eq!(
            prune(Format::Toml, text, &recorded, &[]).unwrap().text,
            "z = 1\n\n# keep\n\n"
        );
        // dotted keys and inline tables
        assert_eq!(
            prune(Format::Toml, "b.c = 1\nb.d = 2\n", &recorded, &[])
                .unwrap()
                .text,
            "b.d = 2\n"
        );
        assert_eq!(
            prune(Format::Toml, "b = { c = 1 }\nz = 1\n", &recorded, &[])
                .unwrap()
                .text,
            "z = 1\n"
        );
    }

    #[test]
    fn json_drops_the_key_and_the_tables_it_emptied() {
        let target =
            "{\n    \"n\": 1e3,\n    \"mcp\": {\n        \"app\": {\"on\": true}\n    }\n}\n";
        let before = r#"{"model": "x", "mcp": {"old": {"cmd": ["a"]}}, "gone": {"a": {"b": 1}}}"#;
        let pruned = retire(Format::Json, target, before, r#"{"model": "x"}"#);
        assert_eq!(pruned.removed, ["mcp.old.cmd", "gone.a.b"]);
        assert_eq!(
            pruned.text,
            "{\n    \"n\": 1e3,\n    \"mcp\": {\n        \"app\": {\"on\": true}\n    },\n    \"model\": \"x\"\n}\n"
        );
    }

    #[test]
    fn jsonc_keeps_comments_and_removes_a_repeated_key_everywhere() {
        let target = "{\n  // editor\n  \"size\": 14, // px\n  \"old\": 1,\n  \"old\": 1,\n  /* last */\n  \"z\": true,\n}\n";
        let recorded = owned_keys(Format::Jsonc, r#"{"old": 1}"#).unwrap();
        let pruned = prune(Format::Jsonc, target, &recorded, &["{}"]).unwrap();
        assert_eq!(pruned.removed, ["old"]);
        assert!(!pruned.text.contains("old"), "{}", pruned.text);
        for kept in [
            "// editor",
            "\"size\": 14, // px",
            "/* last */",
            "\"z\": true,",
        ] {
            assert!(pruned.text.contains(kept), "{kept}: {}", pruned.text);
        }
    }

    #[test]
    fn yaml_keeps_comments_order_and_siblings() {
        let target = "# app\ntheme: dark # mine\nroles:\n  app: a\nlast: 1\n";
        let before = "roles:\n  old: b\ngone:\n  deep:\n    x: 1\n";
        let pruned = retire(Format::Yaml, target, before, "roles: {}\n");
        assert_eq!(pruned.removed, ["roles.old", "gone.deep.x"]);
        assert_eq!(pruned.text, target);
    }

    #[test]
    fn yaml_tags_and_aliases_are_part_of_the_value() {
        let recorded = owned_keys(Format::Yaml, "k: !secret a\n").unwrap();
        let pruned = prune(Format::Yaml, "k: a\nz: 1\n", &recorded, &[]).unwrap();
        assert_eq!(pruned.changed, ["k"]);
        let pruned = prune(Format::Yaml, "k: !secret a\nz: 1\n", &recorded, &[]).unwrap();
        assert_eq!(pruned.text, "z: 1\n");
        // where a tag is inside a list, or that a mapping has one, is not
        // compared, so these stay
        for (source, target) in [
            ("k: [!secret a, a]\n", "k: [a, !secret a]\n"),
            ("k: [!secret a]\n", "k: [!secret a]\n"),
            ("k: {a: 1}\n", "k: !set {a: 1}\n"),
            ("k: !set {a: 1}\n", "k: {a: 1}\n"),
            ("k:\n  a: 1\n", "k: !set\n  a: 1\n"),
        ] {
            let recorded = owned_keys(Format::Yaml, source).unwrap();
            let pruned = prune(Format::Yaml, target, &recorded, &[]).unwrap();
            assert_eq!(pruned.removed, [""; 0], "{source} {target}");
            assert_eq!(pruned.changed.len(), 1, "{source} {target}");
            assert_eq!(pruned.text, target);
        }
        // with aliases as well, any value may have a tag, so all stay
        let both = "x: 1\nbase: &b !secret a\nkid: *b\n";
        let recorded = owned_keys(Format::Yaml, "x: 1\nkid: a\n").unwrap();
        let pruned = prune(Format::Yaml, both, &recorded, &[]).unwrap();
        assert_eq!(pruned.changed, ["x", "kid"]);
        assert_eq!(pruned.text, both);
        // and a source like that still says which keys it sets
        let pruned = prune(Format::Yaml, "x: 1\nkid: a\n", &recorded, &[both]).unwrap();
        assert_eq!(pruned.changed.len() + pruned.removed.len(), 0);
        assert_eq!(owned_keys(Format::Yaml, both).unwrap().len(), 3);
        // the alias keeps its value when the anchor it named goes
        let recorded = owned_keys(Format::Yaml, "base: {x: 1}\n").unwrap();
        let pruned = prune(Format::Yaml, "base: &b {x: 1}\nkid: *b\n", &recorded, &[]).unwrap();
        assert_eq!(
            tree(Format::Yaml, &pruned.text, "target").unwrap(),
            tree(Format::Yaml, "kid: {x: 1}\n", "target").unwrap()
        );
        // a key inside the anchor would go from the alias too
        let text = "base: &b {x: 1, y: 2}\nkid: *b\n";
        let err = prune(Format::Yaml, text, &recorded, &[]).unwrap_err();
        assert!(err.to_string().contains("edit this file by hand"), "{err}");
    }

    #[test]
    fn a_yaml_key_that_is_not_text_stays() {
        for (source, target) in [
            ("1: old\n", "\"1\": old\n"),
            ("\"1\": old\n", "1: old\n"),
            ("1: old\n", "1: old\n"),
            ("true: {a: {}}\n", "\"true\": {a: {}}\n"),
        ] {
            let recorded = owned_keys(Format::Yaml, source).unwrap();
            let pruned = prune(Format::Yaml, target, &recorded, &[]).unwrap();
            assert_eq!(pruned.text, target, "{source}");
            assert_eq!(pruned.changed.len(), 1, "{source}");
        }
        // one elsewhere in the file does not get in the way
        let recorded = owned_keys(Format::Yaml, "k: 1\n").unwrap();
        let pruned = prune(Format::Yaml, "80: web\nk: 1\n", &recorded, &[]).unwrap();
        assert_eq!(pruned.text, "80: web\n");
    }

    #[test]
    fn ini_removes_keys_and_sections_it_emptied() {
        let target = "; mine\n[global]\ntimeout = 60\n";
        let before = "[global]\nretries = 3\n\n[old]\na = 1\nb = 2\n";
        let pruned = retire(Format::Ini, target, before, "[global]\ntimeout = 60\n");
        assert_eq!(pruned.removed, ["global.retries", "old.a", "old.b"]);
        assert_eq!(pruned.text, target);
        // a section holding a comment is not only the merge's
        let recorded = owned_keys(Format::Ini, "[old]\na = 1\n").unwrap();
        let text = "[old]\n; note\na = 1\n\n; about next\n[next]\nb = 1\n";
        assert_eq!(
            prune(Format::Ini, text, &recorded, &[]).unwrap().text,
            "[old]\n; note\n\n; about next\n[next]\nb = 1\n"
        );
        let recorded = owned_keys(Format::Ini, "top = 1\n").unwrap();
        assert_eq!(recorded[0].display(), "top");
        assert_eq!(
            prune(Format::Ini, "top = 1\n[a]\nb = 1\n", &recorded, &[])
                .unwrap()
                .text,
            "[a]\nb = 1\n"
        );
    }

    /// `(before, edited, after)`: the source, the target with `t.k` changed by
    /// the application, and the source without `t.k`.
    fn edited(format: Format) -> [&'static str; 3] {
        match format {
            Format::Json | Format::Jsonc => [
                r#"{"t": {"k": 1, "j": 1}}"#,
                r#"{"t": {"k": 2, "j": 1}}"#,
                r#"{"t": {"j": 1}}"#,
            ],
            Format::Toml => ["[t]\nk = 1\nj = 1\n", "[t]\nk = 2\nj = 1\n", "[t]\nj = 1\n"],
            Format::Yaml => [
                "t:\n  k: 1\n  j: 1\n",
                "t:\n  k: 2\n  j: 1\n",
                "t:\n  j: 1\n",
            ],
            Format::Ini => ["[t]\nk = 1\nj = 1\n", "[t]\nk = 2\nj = 1\n", "[t]\nj = 1\n"],
        }
    }

    #[test]
    fn a_changed_value_stays_and_is_named() {
        for format in FORMATS {
            let [before, edited, after] = edited(format);
            let recorded = owned_keys(format, before).unwrap();
            let pruned = prune(format, edited, &recorded, &[after]).unwrap();
            assert_eq!(pruned.text, edited, "{format:?}");
            assert_eq!(pruned.changed, ["t.k"], "{format:?}");
            assert!(pruned.removed.is_empty(), "{format:?}");
        }
    }

    #[test]
    fn a_key_another_source_sets_stays() {
        for format in FORMATS {
            let [before, _, after] = edited(format);
            let recorded = owned_keys(format, before).unwrap();
            let pruned = prune(format, before, &recorded, &[after, before]).unwrap();
            assert_eq!(pruned.text, before, "{format:?}");
            assert!(pruned.removed.is_empty(), "{format:?}");
            // a key already gone needs nothing either
            let pruned = prune(format, after, &recorded, &[after]).unwrap();
            assert_eq!(pruned.text, after, "{format:?}");
            assert!(pruned.changed.is_empty(), "{format:?}");
        }
    }

    #[test]
    fn everything_can_be_retired() {
        for format in FORMATS {
            let [before, ..] = edited(format);
            let recorded = owned_keys(format, before).unwrap();
            let pruned = prune(format, before, &recorded, &[""]).unwrap();
            assert_eq!(pruned.removed, ["t.k", "t.j"], "{format:?}");
            assert!(
                tree(format, &pruned.text, "target").unwrap().is_empty(),
                "{format:?}: {}",
                pruned.text
            );
        }
    }

    #[test]
    fn a_table_a_source_still_declares_stays() {
        let recorded = owned_keys(Format::Toml, "[t]\nk = 1\n").unwrap();
        let pruned = prune(Format::Toml, "[t]\nk = 1\n", &recorded, &["[t]\n"]).unwrap();
        assert_eq!(pruned.removed, ["t.k"]);
        assert_eq!(pruned.text, "[t]\n");
        // a value that became a table is still set
        assert_eq!(
            retired(Format::Toml, &recorded, &["t.k.deeper = 1\n"]).unwrap(),
            []
        );
    }

    #[test]
    fn equal_values_share_a_digest_however_they_are_written() {
        let digests = |format, text: &str| -> Vec<String> {
            owned_keys(format, text)
                .unwrap()
                .into_iter()
                .map(|key| key.digest)
                .collect()
        };
        assert_eq!(
            digests(Format::Toml, "a = [{ x = 1, y = 'z' }]\n"),
            digests(Format::Toml, "[[a]]\ny = \"z\"\nx = 1\n")
        );
        assert_eq!(
            digests(Format::Yaml, "a: [1, 'b']\n"),
            digests(Format::Yaml, "a:\n  - 1\n  - b\n")
        );
        assert_ne!(
            digests(Format::Yaml, "a: 1\n"),
            digests(Format::Yaml, "a: '1'\n")
        );
    }
}
