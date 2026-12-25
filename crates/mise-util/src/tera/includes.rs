//! `{% include "file" %}` in dotfile templates. Tera only includes templates it
//! already holds, so the files a template names are loaded before it renders.

use std::io::ErrorKind;
use std::path::Path;

use indexmap::IndexMap;
use tera::TeraResult;

use super::{
    OCI_FILE_MESSAGE, TeraEngine, error_chain, raw_block_end, safe_mode, template_tag_end_for,
    tera_err, track_tera_file,
};

/// An `{% include %}` tag. Tera 1 takes several names, of which it includes the
/// first that exists, and may ignore that none does.
#[derive(Debug, PartialEq)]
pub(super) struct Include {
    pub(super) names: Vec<String>,
    pub(super) ignore_missing: bool,
}

/// Loads the files that `input` includes, and those they include, into `tera`,
/// for [`super::render_str`] to include. Paths resolve in `dir`, as they do for
/// `read_file()`, in an included file too. Call it once every function a
/// template may use is registered: Tera 2 looks them up when it loads a file.
///
/// Like `read_file()`, this is refused in safe mode.
pub fn load_includes(tera: &mut TeraEngine, input: &str, dir: &Path) -> TeraResult<()> {
    if safe_mode() {
        return refuse_includes(
            tera,
            input,
            "include is disabled in safe mode (MISE_SAFE=1)",
        );
    }
    let mut loader = Loader {
        dir,
        is_v1: tera.is_v1(),
        files: IndexMap::new(),
    };
    loader.load(input, &mut vec![])?;
    if loader.files.is_empty() {
        return Ok(());
    }
    match tera {
        TeraEngine::V2(tera) => tera.add_raw_templates(loader.files),
        TeraEngine::V1(tera) => tera
            .add_raw_templates(loader.files)
            // callers print the message alone, and Tera 1 keeps the cause apart from it
            .map_err(|err| tera_err(error_chain(&tera::Error::chain(err.to_string(), err)))),
    }
}

/// [`load_includes`] for [`super::get_tera_for_oci`], which reads no host files.
pub fn refuse_includes_for_oci(tera: &TeraEngine, input: &str) -> TeraResult<()> {
    refuse_includes(tera, input, OCI_FILE_MESSAGE)
}

fn refuse_includes(tera: &TeraEngine, input: &str, why: &str) -> TeraResult<()> {
    match includes(input, tera.is_v1()).first() {
        Some(include) => Err(tera_err(format!(
            "cannot include `{}`: {why}",
            include.names.join("`, `")
        ))),
        None => Ok(()),
    }
}

struct Loader<'a> {
    dir: &'a Path,
    is_v1: bool,
    /// contents by the name an include tag gives
    files: IndexMap<String, String>,
}

impl Loader<'_> {
    /// `parents` are the included files that led to `input`, outermost first.
    fn load(&mut self, input: &str, parents: &mut Vec<String>) -> TeraResult<()> {
        for include in includes(input, self.is_v1) {
            let mut missing = vec![];
            let mut found = false;
            for name in include.names {
                // Tera 2 reports a loop in its own terms, and Tera 1 would never stop
                if let Some(start) = parents.iter().position(|parent| *parent == name) {
                    let chain = parents[start..].join(" -> ");
                    return Err(tera_err(format!(
                        "templates include each other in a loop: {chain} -> {name}"
                    )));
                }
                if !self.files.contains_key(&name) {
                    let path = self.dir.join(&name);
                    track_tera_file(&path);
                    let contents = match std::fs::read_to_string(&path) {
                        Ok(contents) => contents,
                        Err(err) if err.kind() == ErrorKind::NotFound => {
                            missing.push((name, path));
                            continue;
                        }
                        Err(err) => {
                            return Err(tera_err(format!(
                                "cannot include `{name}`{}: failed to read {}: {err}",
                                included_from(parents),
                                path.display()
                            )));
                        }
                    };
                    self.files.insert(name.clone(), contents.clone());
                    parents.push(name);
                    self.load(&contents, parents)?;
                    parents.pop();
                }
                found = true;
                break;
            }
            if !found && !include.ignore_missing {
                let (names, paths): (Vec<_>, Vec<_>) = missing
                    .into_iter()
                    .map(|(name, path)| (name, path.display().to_string()))
                    .unzip();
                return Err(tera_err(format!(
                    "cannot include `{}`{}: file not found: {}",
                    names.join("`, `"),
                    included_from(parents),
                    paths.join(", ")
                )));
            }
        }
        Ok(())
    }
}

/// Names the included file whose tag failed. The caller names the template
/// itself.
fn included_from(parents: &[String]) -> String {
    match parents.last() {
        Some(parent) => format!(" from `{parent}`"),
        None => String::new(),
    }
}

/// The include tags of `template`. One that does not parse may have none
/// listed: rendering or loading it reports the syntax error.
pub(super) fn includes(template: &str, is_v1: bool) -> Vec<Include> {
    if !template.contains("include") {
        vec![]
    } else if is_v1 {
        includes_v1(template)
    } else {
        includes_v2(template)
    }
}

/// Tera 2 does not expose its parser, so this reads the tags itself, past the
/// comments, `{% raw %}` blocks and string literals that can look like one.
fn includes_v2(template: &str) -> Vec<Include> {
    let mut out = vec![];
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        rest = &rest[start..];
        if let Some(end) = raw_block_end(rest) {
            rest = &rest[end..];
            continue;
        }
        let close = match rest.as_bytes().get(1) {
            Some(b'{') => "}}",
            Some(b'%') => "%}",
            Some(b'#') => "#}",
            _ => {
                rest = &rest[1..];
                continue;
            }
        };
        // a tag with no closer is a syntax error
        let Some(end) = template_tag_end_for(rest, close, false) else {
            break;
        };
        if close == "%}"
            && let Some(name) = included_name(&rest[2..end - close.len()])
        {
            out.push(Include {
                names: vec![name],
                ignore_missing: false,
            });
        }
        rest = &rest[end..];
    }
    out
}

/// The name in the inside of a `{% include "name" %}` tag, unescaped as Tera 2
/// does.
fn included_name(tag: &str) -> Option<String> {
    let tag = tag.strip_prefix('-').unwrap_or(tag).trim_start();
    let literal = tag.strip_prefix("include")?.trim_start();
    let quote = literal
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let mut name = String::new();
    let mut chars = literal[1..].chars();
    loop {
        match chars.next()? {
            c if c == quote => return Some(name),
            '\\' => name.push(match chars.next()? {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                c @ ('"' | '\'' | '/' | '\\') => c,
                // a syntax error, which Tera reports better than a missing file
                _ => return None,
            }),
            c => name.push(c),
        }
    }
}

fn includes_v1(template: &str) -> Vec<Include> {
    use tera1::ast::Node;

    let Ok(template) = tera1::Template::new("", None, template) else {
        return vec![];
    };
    let mut out = vec![];
    // nodes left to visit, the next one last
    let mut nodes: Vec<&Node> = template.ast.iter().rev().collect();
    while let Some(node) = nodes.pop() {
        let bodies: Vec<&Vec<Node>> = match node {
            Node::Include(_, names, ignore_missing) => {
                out.push(Include {
                    names: names.clone(),
                    ignore_missing: *ignore_missing,
                });
                continue;
            }
            Node::MacroDefinition(_, definition, _) => vec![&definition.body],
            Node::FilterSection(_, section, _) => vec![&section.body],
            Node::Block(_, block, _) => vec![&block.body],
            Node::Forloop(_, forloop, _) => std::iter::once(&forloop.body)
                .chain(&forloop.empty_body)
                .collect(),
            Node::If(condition, _) => condition
                .conditions
                .iter()
                .map(|(_, _, body)| body)
                .chain(condition.otherwise.iter().map(|(_, body)| body))
                .collect(),
            _ => continue,
        };
        nodes.extend(bodies.into_iter().flatten().rev());
    }
    out
}
