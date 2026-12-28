//! Where the values of an XML file are, so that a version can change without
//! touching the rest of it.
use std::ops::Range;

use eyre::Result;
use roxmltree::{Attribute, Document, Node};

/// A value as the file has it, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Value {
    pub text: String,
    pub span: Range<usize>,
}

/// Reads `text`. A document type is refused, and with it every entity a file
/// could define: none of the files mise reads has one.
pub(super) fn parse(text: &str) -> Result<Document<'_>> {
    Ok(Document::parse(text)?)
}

/// The value in `span`, without the space around it, or None when the file does
/// not have it as it is, but with a character written as an entity.
fn literal(source: &str, span: Range<usize>, text: &str) -> Option<Value> {
    let raw = source.get(span.clone())?;
    if raw != text {
        return None;
    }
    let start = span.start + (raw.len() - raw.trim_start().len());
    let text = raw.trim();
    Some(Value {
        text: text.to_string(),
        span: start..start + text.len(),
    })
}

pub(super) fn attribute(source: &str, attribute: Attribute) -> Option<Value> {
    literal(source, attribute.range_value(), attribute.value())
}

/// The text of an element with nothing else in it.
pub(super) fn text(source: &str, node: Node) -> Option<Value> {
    let mut children = node.children();
    let child = children.next().filter(|child| child.is_text())?;
    if children.next().is_some() {
        return None;
    }
    literal(source, child.range(), child.text()?)
}

/// The elements in `node` called `name`, in any namespace.
pub(super) fn children<'a, 'i: 'a>(
    node: Node<'a, 'i>,
    name: &'a str,
) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_found_where_they_are() {
        let source = "\u{feff}<?xml version=\"1.0\"?>\r\n<a b = ' 1.0 '>\r\n  <c> 2.0\r\n</c><d>x&amp;y</d><e>1<!-- 2 --></e></a>";
        let doc = parse(source).unwrap();
        let root = doc.root_element();
        let value = attribute(source, root.attribute_node("b").unwrap()).unwrap();
        assert_eq!((value.text.as_str(), &source[value.span]), ("1.0", "1.0"));
        let find = |name| text(source, children(root, name).next().unwrap());
        assert_eq!(find("d"), None);
        assert_eq!(find("e"), None);
        let source = source.replace("\r\n</c>", "</c>");
        let doc = parse(&source).unwrap();
        let node = children(doc.root_element(), "c").next().unwrap();
        let value = text(&source, node).unwrap();
        assert_eq!(&source[value.span], "2.0");
    }

    #[test]
    fn entities_are_not_expanded() {
        let bomb = r#"<!DOCTYPE a [<!ENTITY b "c">]><a>&b;</a>"#;
        assert!(parse(bomb).is_err());
    }
}
