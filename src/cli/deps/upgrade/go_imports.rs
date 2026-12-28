//! The import declarations of a Go file, and where each path is in it. A new
//! major version of a module has another path, so an update to one edits them.
//! Nothing else in a file is read as an import, such as a string or a comment
//! that looks like one.

use std::collections::BTreeMap;
use std::ops::Range;

use super::group::go_unquote;

/// An import path, and where its string literal is in the file, quotes included.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Import {
    pub path: String,
    span: Range<usize>,
}

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    Text(Range<usize>),
    Symbol(char),
}

/// Reads the tokens at the start of a file, which is all that imports need.
struct Tokens<'a> {
    source: &'a str,
    at: usize,
}

impl<'a> Tokens<'a> {
    /// The next token, or none at the end. An error is text Go would not read
    /// either.
    fn next(&mut self) -> Result<Option<Token<'a>>, ()> {
        loop {
            let rest = &self.source[self.at..];
            let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
            self.at += rest.len() - trimmed.len();
            if trimmed.starts_with("//") {
                self.at += trimmed.find('\n').unwrap_or(trimmed.len());
            } else if let Some(comment) = trimmed.strip_prefix("/*") {
                self.at += comment.find("*/").ok_or(())? + 4;
            } else {
                break;
            }
        }
        let start = self.at;
        let rest = &self.source[start..];
        let Some(first) = rest.chars().next() else {
            return Ok(None);
        };
        let is_word = |c: char| c == '_' || c.is_alphanumeric();
        let len = match first {
            '`' => rest[1..].find('`').ok_or(())? + 2,
            '"' => {
                let mut escaped = false;
                let end = rest[1..].find(|c| {
                    let ends = !escaped && (c == '"' || c == '\n');
                    escaped = !escaped && c == '\\';
                    ends
                });
                let end = end.filter(|end| rest[1 + end..].starts_with('"'));
                end.ok_or(())? + 2
            }
            c if is_word(c) => rest.find(|c| !is_word(c)).unwrap_or(rest.len()),
            c => c.len_utf8(),
        };
        self.at += len;
        Ok(Some(match first {
            '`' | '"' => Token::Text(start..self.at),
            c if is_word(c) => Token::Word(&rest[..len]),
            c => Token::Symbol(c),
        }))
    }
}

/// The imports of the Go file `source`. None when it does not begin as a Go
/// file does, such as a template for one.
pub(super) fn imports(source: &str) -> Option<Vec<Import>> {
    let at = if source.starts_with('\u{feff}') { 3 } else { 0 };
    let mut tokens = Tokens { source, at };
    let mut next = || tokens.next().ok();
    let (Some(Token::Word("package")), Some(Token::Word(_))) = (next()?, next()?) else {
        return None;
    };
    let mut found = vec![];
    let mut import = |span: Range<usize>| {
        // Go leaves carriage returns out of raw strings.
        let path = go_unquote(&source[span.clone()])?.replace('\r', "");
        found.push(Import { path, span });
        Some(())
    };
    // Every import comes before the first other declaration.
    loop {
        match next()? {
            Some(Token::Symbol(';')) => {}
            Some(Token::Word("import")) => match next()?? {
                Token::Symbol('(') => loop {
                    match next()?? {
                        Token::Symbol(')') => break,
                        Token::Symbol(';') => {}
                        Token::Text(span) => import(span)?,
                        Token::Word(_) | Token::Symbol('.') => match next()?? {
                            Token::Text(span) => import(span)?,
                            _ => return None,
                        },
                        Token::Symbol(_) => return None,
                    }
                },
                Token::Text(span) => import(span)?,
                Token::Word(_) | Token::Symbol('.') => match next()?? {
                    Token::Text(span) => import(span)?,
                    _ => return None,
                },
                Token::Symbol(_) => return None,
            },
            _ => return Some(found),
        }
    }
}

/// `source` with the paths of `imports` that `moves` has replaced, in the same
/// quotes.
pub(super) fn rewrite(
    source: &str,
    imports: &[Import],
    moves: &BTreeMap<String, String>,
) -> String {
    let mut result = source.to_string();
    for import in imports.iter().rev() {
        if let Some(path) = moves.get(&import.path) {
            let quote = &source[import.span.start..=import.span.start];
            result.replace_range(import.span.clone(), &format!("{quote}{path}{quote}"));
        }
    }
    result
}

/// Whether a tool wrote `source`, by the comment Go gives such files, which
/// comes before the package clause.
pub(super) fn is_generated(source: &str) -> bool {
    let at = if source.starts_with('\u{feff}') { 3 } else { 0 };
    let mut tokens = Tokens { source, at };
    let header = match tokens.next() {
        Ok(Some(Token::Word(word))) => &source[at..tokens.at - word.len()],
        _ => &source[at..],
    };
    header.lines().any(|line| {
        line.trim()
            .strip_prefix("// Code generated ")
            .is_some_and(|rest| rest.ends_with(" DO NOT EDIT."))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(source: &str) -> Option<Vec<String>> {
        let imports = imports(source)?;
        Some(imports.into_iter().map(|import| import.path).collect())
    }

    #[test]
    fn only_import_declarations_are_read() {
        let source = r#"//go:build linux && !cgo

/* import "example.com/comment" */
package app // import "example.com/app"

/*
#include <stdio.h>
*/
import "C"
import "example.com/one"; import two "example.com/two"
import (
	. "example.com/dot"
	_ "example.com/blank" // "example.com/trailing"
	`example.com/raw`

	named /* why */ "example.com/named"
)
import ()

const text = `
import "example.com/text"
`

func f() { _ = "example.com/string" }
"#;
        assert_eq!(
            paths(source).unwrap(),
            [
                "C",
                "example.com/one",
                "example.com/two",
                "example.com/dot",
                "example.com/blank",
                "example.com/raw",
                "example.com/named",
            ]
        );
        assert_eq!(paths("package app").unwrap(), [""; 0]);
        assert_eq!(
            paths("\u{feff}package app;import(\"a\";\"b\")").unwrap(),
            ["a", "b"]
        );
    }

    #[test]
    fn a_file_that_is_not_go_has_no_answer() {
        for source in [
            "",
            "package {{.Name}}\nimport \"a\"\n",
            "import \"a\"\n",
            "package a\nimport {{.Path}}\n",
            "package a\nimport \"a\n\"\n",
            "package a\n/* import \"a\"\n",
            "package a\nimport (\n\"a\"\n",
        ] {
            assert_eq!(paths(source), None, "{source:?}");
        }
    }

    #[test]
    fn a_rewrite_changes_nothing_but_the_paths() {
        let split = "package a\n\nimport `example.com/\rx`\n";
        assert_eq!(imports(split).unwrap()[0].path, "example.com/x");
        let source = "package a\r\n\r\nimport (\r\n\tx \"example.com/x\" // example.com/x\r\n\t`example.com/x/sub`\r\n\t\"example.com/xy\"\r\n)\r\n\r\nconst s = \"example.com/x\"\r\n";
        let moves = [
            ("example.com/x", "example.com/x/v2"),
            ("example.com/x/sub", "example.com/x/v2/sub"),
        ];
        let moves = moves.map(|(from, to)| (from.to_string(), to.to_string()));
        let imports = imports(source).unwrap();
        assert_eq!(
            rewrite(source, &imports, &moves.into()),
            "package a\r\n\r\nimport (\r\n\tx \"example.com/x/v2\" // example.com/x\r\n\t`example.com/x/v2/sub`\r\n\t\"example.com/xy\"\r\n)\r\n\r\nconst s = \"example.com/x\"\r\n"
        );
    }

    #[test]
    fn generated_files_say_so_before_the_package() {
        assert!(is_generated(
            "// Copyright\n\n// Code generated by mockgen. DO NOT EDIT.\r\n\npackage a\n"
        ));
        assert!(!is_generated(
            "package a\n\n// Code generated by x. DO NOT EDIT.\n"
        ));
        assert!(is_generated(
            "\u{feff}// Code generated by x. DO NOT EDIT.\npackage a\n"
        ));
        assert!(is_generated(
            "/*\npackage a\n*/\n\t// Code generated by x. DO NOT EDIT.\npackage a\n"
        ));
        assert!(!is_generated(
            "package\ta\n// Code generated by x. DO NOT EDIT.\n"
        ));
        assert!(!is_generated("// Code generated by hand.\npackage a\n"));
    }
}
