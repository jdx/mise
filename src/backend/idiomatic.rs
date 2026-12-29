//! Parsing idiomatic version files (`.nvmrc`, `.python-version`, ...) the registry declares.

use std::path::Path;

use super::version_list;
use crate::file;
use crate::registry::RegistryIdiomaticFile;
use jdx_err::Result;

/// Normalize idiomatic file contents by removing comments and empty lines.
/// Full-line and inline comments are supported by .python-version, .nvmrc, etc.
pub(crate) fn normalize_idiomatic_contents(contents: &str) -> String {
    // Dropping a byte-order mark is normalisation too, and this is the only place every
    // plain-text idiomatic reader passes through. `trim` below does not do it: U+FEFF does not
    // carry the Unicode `White_Space` property, so the mark would ride along into the version and
    // out into a download URL. See `file::strip_utf8_bom`.
    file::strip_utf8_bom(contents)
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();

            // Skip empty lines or lines that are entirely comments
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }

            // Find an inline comment marked by a `#` preceded by whitespace, preserving valid `#` chars in versions like `tool#tag`
            let comment_idx = trimmed.char_indices().find_map(|(i, c)| {
                if c == '#' && trimmed[..i].ends_with(char::is_whitespace) {
                    Some(i)
                } else {
                    None
                }
            });

            // Strip the inline comment if found, otherwise retain the whole trimmed string
            let without_inline = if let Some(idx) = comment_idx {
                trimmed[..idx].trim()
            } else {
                trimmed
            };

            // Double check the line hasn't become empty after stripping the comment
            if without_inline.is_empty() {
                None
            } else {
                Some(without_inline)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_registry_idiomatic_file(
    path: &Path,
    spec: &RegistryIdiomaticFile,
) -> Result<Option<Vec<String>>> {
    if !spec.has_parser() {
        return Ok(None);
    }
    let contents = file::read_to_string(path)?;
    // These parsers see the raw body rather than `normalize_idiomatic_contents`, so the mark has
    // to come off here: an anchored pattern such as `(?m)^\s*version\s*:` simply stops matching.
    let contents = file::strip_utf8_bom(&contents);
    version_list::parse_version_list(
        contents,
        spec.version_regex,
        spec.version_json_path,
        spec.version_expr,
    )
    .map(Some)
}

pub(super) fn parse_matching_registry_idiomatic_file(
    path: &Path,
    specs: &[RegistryIdiomaticFile],
) -> Result<Option<Vec<String>>> {
    match specs
        .iter()
        .filter(|spec| path.ends_with(spec.path))
        .max_by_key(|spec| Path::new(spec.path).components().count())
        .filter(|spec| spec.has_parser())
    {
        Some(spec) => parse_registry_idiomatic_file(path, spec),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    #[test]
    fn test_normalize_idiomatic_contents() {
        assert_eq!(normalize_idiomatic_contents("tool # and a comment"), "tool");
        assert_eq!(normalize_idiomatic_contents("tool#tag"), "tool#tag");
        assert_eq!(
            normalize_idiomatic_contents("tool#tag # comment"),
            "tool#tag"
        );
        assert_eq!(normalize_idiomatic_contents("   # full line comment"), "");
        assert_eq!(
            normalize_idiomatic_contents("3.12.3\n3.11.11"),
            "3.12.3\n3.11.11"
        );
        assert_eq!(
            normalize_idiomatic_contents("3.12.3 # inline\n# comment\n3.11.11"),
            "3.12.3\n3.11.11"
        );
        assert_eq!(
            normalize_idiomatic_contents("# full line comment\n3.14.2 # inline comment\n   \n\n"),
            "3.14.2"
        );
        // A byte-order mark is what Notepad leaves at the front of a file. `trim` does not remove
        // it, so without the strip the version below carries the mark into a download URL.
        assert_eq!(normalize_idiomatic_contents("\u{feff}20.0.0"), "20.0.0");
        // Only a *leading* mark is a mark; anywhere else it is content and must survive.
        assert_eq!(
            normalize_idiomatic_contents("20.0.0\n\u{feff}18.0.0"),
            "20.0.0\n\u{feff}18.0.0"
        );
    }

    #[test]
    fn test_parse_registry_idiomatic_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.json");
        fs::write(
            &path,
            r#"{"releases":[{"channel":"beta","version":"2.0.0"},{"channel":"stable","version":"1.2.3"}]}"#,
        )
        .unwrap();
        let spec = RegistryIdiomaticFile {
            path: "tool.json",
            version_regex: None,
            version_json_path: Some(".releases[?channel=stable].version"),
            version_expr: None,
        };

        assert_eq!(
            parse_registry_idiomatic_file(&path, &spec).unwrap(),
            Some(vec!["1.2.3".to_string()])
        );
    }

    #[test]
    fn test_parse_matching_registry_idiomatic_file_uses_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subdir/tool.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"version":"1.2.3"}"#).unwrap();
        let specs = [RegistryIdiomaticFile {
            path: "subdir/tool.json",
            version_regex: None,
            version_json_path: Some(".version"),
            version_expr: None,
        }];

        assert_eq!(
            parse_matching_registry_idiomatic_file(&path, &specs).unwrap(),
            Some(vec!["1.2.3".to_string()])
        );
    }

    #[test]
    fn test_parse_matching_registry_idiomatic_file_overrides_package_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(&path, r#"{"tool":{"version":"4.5.6"}}"#).unwrap();
        let specs = [RegistryIdiomaticFile {
            path: "package.json",
            version_regex: None,
            version_json_path: Some(".tool.version"),
            version_expr: None,
        }];

        assert_eq!(
            parse_matching_registry_idiomatic_file(&path, &specs).unwrap(),
            Some(vec!["4.5.6".to_string()])
        );
    }

    #[test]
    fn test_registry_idiomatic_file_without_parser_uses_backend_fallback() {
        let spec = RegistryIdiomaticFile {
            path: ".tool-version",
            version_regex: None,
            version_json_path: None,
            version_expr: None,
        };

        assert_eq!(
            parse_registry_idiomatic_file(Path::new("does-not-need-to-exist"), &spec).unwrap(),
            None
        );
    }
}
