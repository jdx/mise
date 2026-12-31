//! The variables that name where one language looks for its libraries, and how each lists
//! the places, so that every one can be checked.

/// How a variable lists places.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(nix_store), allow(dead_code))]
enum Syntax {
    /// Directories that `:` separates.
    Directories,
    /// As these, or files, and `/*` at the end of a directory stands for each jar in it.
    ClassPath,
    /// File names that `;` separates, with `?` for the name of the module. An empty one
    /// between two others stands for Lua's own list. See [lua].
    Lua,
    /// Directories that white space separates.
    Tcl,
    /// One directory.
    One,
}

/// The syntax of the variable `name`, if it is one that the layer checks. Programs read only
/// exactly these names.
///
/// `LD_LIBRARY_PATH` and the like are left out since they reach every program, and `PERLLIB`
/// since nixpkgs doesn't set it. Bundler's variables are too: it only reads them when the user
/// runs it, and then it runs the Gemfile of the current directory anyway.
fn syntax(name: &str) -> Option<Syntax> {
    let is_version = |version: &str| {
        !version.is_empty()
            && version
                .split(['_', '.'])
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    Some(match name {
        // nixpkgs' Ruby sets it to the gems among the packages.
        "GEM_PATH"
        // For Node, which looks there last.
        | "NODE_PATH"
        // nixpkgs' Perl: the modules among them.
        | "PERL5LIB"
        // nixpkgs' Python: the `site-packages` of each.
        | "PYTHONPATH"
        // nixpkgs' R: the `library` of each. R replaces `%` and a letter in it.
        | "R_LIBS_SITE"
        // nixpkgs' Ruby: the `lib` of each gem.
        | "RUBYLIB" => Syntax::Directories,
        // nixpkgs' JDK: each jar among the packages.
        "CLASSPATH" => Syntax::ClassPath,
        // nixpkgs' Tcl: the directories with a `pkgIndex.tcl`.
        "TCLLIBPATH" => Syntax::Tcl,
        // Tcl and Tk run a file there as they start.
        "TCL_LIBRARY" | "TK_LIBRARY" => Syntax::One,
        _ => {
            // nixpkgs' Lua: the modules of each. One with a version, as in `LUA_PATH_5_4`,
            // goes before it.
            let lua = name
                .strip_prefix("LUA_PATH")
                .or_else(|| name.strip_prefix("LUA_CPATH"));
            // Tcl's modules, as in `TCL8_6_TM_PATH`.
            let tcl = name
                .strip_prefix("TCL")
                .and_then(|name| name.strip_suffix("_TM_PATH"));
            if lua.is_some_and(|rest| rest.is_empty() || rest.strip_prefix('_').is_some_and(is_version)) {
                Syntax::Lua
            } else if tcl.is_some_and(is_version) {
                Syntax::Directories
            } else {
                return None;
            }
        }
    })
}

/// Whether the layer has to check what `value` names before it applies it for `name`.
/// nixpkgs' Lua sets `;;` in each shell, which is what Lua does without the variable.
pub(super) fn names_places(name: &str, value: &str) -> bool {
    match syntax(name) {
        Some(Syntax::Lua) => value.split(';').any(|template| !template.is_empty()),
        syntax => syntax.is_some(),
    }
}

/// `value` with what `resolve` makes of each place, and these, or none if it refuses one.
/// `resolve` also gets what is no absolute path, such as an empty entry, and must refuse it.
#[cfg(nix_store)]
pub(super) fn resolve(
    name: &str,
    value: &str,
    resolve: impl Fn(&str) -> Option<String>,
) -> Option<(String, Vec<String>)> {
    let mut places = vec![];
    // The place, without characters that have a meaning in the syntax.
    let mut place = |path: &str, special: &[char]| {
        let real = resolve(path).filter(|real| !real.contains(special))?;
        places.push(real.clone());
        Some(real)
    };
    let value = match syntax(name)? {
        Syntax::Directories => {
            let entries: Option<Vec<_>> = value.split(':').map(|dir| place(dir, &[':'])).collect();
            entries?.join(":")
        }
        Syntax::ClassPath => {
            let mut entry = |entry: &str| {
                let (path, jars) = match entry.strip_suffix("/*") {
                    Some(dir) => (dir, "/*"),
                    None => (entry, ""),
                };
                Some(place(path, &[':', '*'])? + jars)
            };
            let entries: Option<Vec<_>> = value.split(':').map(&mut entry).collect();
            entries?.join(":")
        }
        Syntax::Lua => lua(value, |path| place(path, &[';', '?']))?,
        Syntax::Tcl => {
            // Between these it is a list for Tcl, too.
            let quotes = ['{', '}', '[', ']', '"', '\\', '$', ';'];
            let is_plain = |c: char| !(c.is_whitespace() || c.is_control() || quotes.contains(&c));
            let entries: Option<Vec<_>> = value
                .split([' ', '\t', '\n'])
                .filter(|dir| !dir.is_empty())
                .map(|dir| place(dir, &[]).filter(|real| real.chars().all(is_plain)))
                .collect();
            entries?.join(" ")
        }
        Syntax::One => place(value, &[])?,
    };
    Some((value, places))
}

/// For each template, the directory before the first `?` is the place, or all of it if there
/// is none. `;;` stays where it is: there Lua looks where it does without the variable, which
/// includes the current directory. Lua finds nothing for any other empty template, so those go.
#[cfg(nix_store)]
fn lua(value: &str, mut place: impl FnMut(&str) -> Option<String>) -> Option<String> {
    let mut template = |template: &str| {
        let Some((fixed, _)) = template.split_once('?') else {
            return place(template);
        };
        let (dir, _) = fixed.rsplit_once('/')?;
        let file = &template[dir.len()..];
        if file.split('/').any(|part| part == "..") {
            return None;
        }
        Some(place(dir)? + file)
    };
    let mut templates = |list: &str| -> Option<String> {
        let list = list.split(';').filter(|template| !template.is_empty());
        Some(
            list.map(&mut template)
                .collect::<Option<Vec<_>>>()?
                .join(";"),
        )
    };
    match value.split_once(";;") {
        Some((before, after)) => Some(format!("{};;{}", templates(before)?, templates(after)?)),
        None => templates(value),
    }
}

#[cfg(all(test, nix_store))]
mod tests {
    use super::*;

    /// Resolves what is below `/own`.
    fn checked(name: &str, value: &str) -> Option<String> {
        resolve(name, value, |path| {
            let rest = path.strip_prefix("/own/")?;
            (!rest.contains("..")).then(|| format!("/real/{rest}"))
        })
        .map(|(value, _)| value)
    }

    #[test]
    fn only_the_names_that_programs_read_are_checked() {
        for name in [
            "NODE_PATH",
            "LUA_PATH",
            "LUA_CPATH",
            "LUA_PATH_5_4",
            "LUA_CPATH_5_1",
            "TCL8_6_TM_PATH",
            "TCL9.0_TM_PATH",
        ] {
            assert!(names_places(name, "/x"), "{name}");
        }
        for name in [
            "node_path",
            "LUA_PATH_",
            "LUA_PATH_X",
            "LUA_PATHS",
            "LUAROCKS_CONFIG",
            "TCL_TM_PATH",
            "TCLLIB",
            "BUNDLE_GEMFILE",
            "BUNDLE_APP_CONFIG",
            "MANPATH",
        ] {
            assert!(!names_places(name, "/x"), "{name}");
        }
    }

    #[test]
    fn a_lua_path_keeps_the_place_of_the_default() {
        for (value, expected) in [
            // As nixpkgs sets it.
            (
                ";;;/own/l/?.lua;/own/l/?/init.lua",
                ";;/real/l/?.lua;/real/l/?/init.lua",
            ),
            ("/own/l/?.lua;;", "/real/l/?.lua;;"),
            ("/own/a/?.lua;;/own/b/?.lua", "/real/a/?.lua;;/real/b/?.lua"),
            // This has no default, and doesn't get one.
            ("/own/l/?.lua;", "/real/l/?.lua"),
            (";/own/l/?.lua", "/real/l/?.lua"),
            // Older Lua replaces each.
            (";;/own/l/?.lua;;", ";;/real/l/?.lua"),
            (
                "/own/l/lib?.so;/own/l/all.so",
                "/real/l/lib?.so;/real/l/all.so",
            ),
        ] {
            assert_eq!(
                checked("LUA_PATH", value).as_deref(),
                Some(expected),
                "{value}"
            );
        }
        for value in [
            "?.lua",
            "./?.lua",
            "./?.lua;;",
            "/own/l/?.lua;src/?.lua",
            "/?.lua",
            "/own?/a.lua",
            "/p/?.lua",
            "/own/l/?/../../../p/x.lua",
            "/own/../?.lua",
            "loadall.so",
        ] {
            assert_eq!(checked("LUA_PATH", value), None, "{value}");
        }
        assert!(!names_places("LUA_PATH", ";;") && !names_places("LUA_CPATH_5_4", ""));
        assert!(names_places("LUA_PATH", "?") && names_places("LUA_PATH", ";;;x"));
    }

    #[test]
    fn a_tcl_list_has_only_plain_directories() {
        let name = "TCLLIBPATH";
        let list = "  /own/a\t/own/b\n";
        assert_eq!(checked(name, list).unwrap(), "/real/a /real/b");
        assert_eq!(checked(name, "").unwrap(), "");
        for value in [
            "/own/a {}",
            "/own/a lib",
            "/own/a:/own/b {/p x}",
            "{/own/a}",
            "/own/a\\ /p",
            "/own/a\u{b}/p",
            "/own/$x",
            "\"/own/a\"",
        ] {
            assert_eq!(checked(name, value), None, "{value}");
        }
    }

    #[test]
    fn a_class_path_can_name_files_and_all_jars_of_a_directory() {
        let checked = |value| checked("CLASSPATH", value);
        assert_eq!(
            checked("/own/a.jar:/own/lib/*").as_deref(),
            Some("/real/a.jar:/real/lib/*")
        );
        for value in [
            "",
            "*",
            "/own/a.jar:",
            ":/own/a.jar",
            "/own/*/x",
            "/own/a*",
            "/p/*",
            ".",
        ] {
            assert_eq!(checked(value), None, "{value}");
        }
    }

    #[test]
    fn a_place_whose_name_means_something_else_is_refused() {
        for (name, value, real) in [
            ("NODE_PATH", "/x", "/a:b"),
            ("CLASSPATH", "/x", "/a*"),
            ("LUA_PATH", "/x/?.lua", "/a;b"),
            ("LUA_PATH", "/x/?.lua", "/a?"),
            ("TCLLIBPATH", "/x", "/a b"),
        ] {
            assert_eq!(resolve(name, value, |_| Some(real.into())), None, "{name}");
        }
        let (_, places) = resolve("LUA_PATH", "/x/?.lua;;", |_| Some("/a".into())).unwrap();
        assert_eq!(places, ["/a"]);
    }
}
