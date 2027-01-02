//! What to do about flakes that mise can't use as they are. jdix reports most of this only as
//! text, so this reads its messages.
use super::build::go::shell_command;
use super::develop::runs_unchanged;
use super::project::Project;
use super::{Target, quoted};
use std::path::Path;

/// How to get a flake that `path`, the part of a reference before the `#`, has on GitHub.
/// `output` is the part after it. None if this can't tell. The reference can be from the command,
/// an option or `MISE_FLAKE`, so this names no command.
pub(super) fn clone(path: &str, output: &str) -> Option<String> {
    let (scheme, rest) = path.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("github") {
        return None;
    }
    let mut parts = rest.splitn(3, '/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    let git_ref = parts.next().filter(|git_ref| !git_ref.is_empty());
    let named = |name: &str| {
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && (name.chars()).all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    // Git would take a ref with a dash in front as an option. After a `?` come parameters such as
    // `dir`, which this doesn't read.
    let unusable = |git_ref: &str| git_ref.starts_with('-') || git_ref.contains('?');
    if !named(owner) || !named(repo) || git_ref.is_some_and(unusable) {
        return None;
    }
    // As git names it.
    let folder = repo.strip_suffix(".git").unwrap_or(repo);
    let checkout = git_ref.map_or(String::new(), |git_ref| {
        // With the dashes, Git doesn't mind a file of the same name.
        format!(" && git -C {folder} checkout {} --", quoted(git_ref))
    });
    let output = match output {
        "" => String::new(),
        output => format!("#{output}"),
    };
    let flake = quoted(&format!("./{folder}{output}"));
    Some(format!(
        "Run `git clone https://github.com/{owner}/{repo}{checkout}`, review it, allow it with \
         `mise trust ./{folder}`, then use `{flake}` instead"
    ))
}

const UNAPPROVED: &str = "evaluation requires the generated input ";

/// The error for `request`, a generated input as `/nix/store/...drv^output` that nobody approved.
pub(super) fn unapproved(request: &str) -> String {
    format!("{UNAPPROVED}'{request}'")
}

/// The error for `request`, as [unapproved] has it, that no option allows. It is kept outside of
/// the text of jdix's error, where a flake can write anything with `throw`.
#[derive(Clone, Debug)]
pub(super) struct Refused {
    request: String,
    /// It goes on after "but", and ends with what the user can do.
    why: String,
}

impl Refused {
    pub(super) fn new(request: &str, why: impl Into<String>) -> Self {
        Self {
            request: request.to_owned(),
            why: why.into(),
        }
    }

    /// What the user sees. `dir` is the flake's.
    pub(super) fn message(&self, dir: &Path) -> String {
        format!(
            "the flake in {} needs {} while mise evaluates it, but {}",
            crate::file::display_path(dir),
            import_name(&self.request),
            self.why
        )
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { request, why } = self;
        write!(f, "evaluation can't get the output '{request}', but {why}")
    }
}

impl std::error::Error for Refused {}

/// The name of the derivation of a `/nix/store/...drv^output`.
fn import_name(request: &str) -> &str {
    let drv = request.split_once(".drv^").map_or(request, |(drv, _)| drv);
    drv.split_once('-').map_or(drv, |(_, name)| name)
}

/// The `request` of [unapproved], if `text` has that error.
pub(super) fn unapproved_import(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once(UNAPPROVED)?;
    let (request, _) = rest.strip_prefix('\'')?.split_once('\'')?;
    super::valid_import(request).then_some(request)
}

/// What to do about `request`, an input that has to be built while the flake is evaluated.
/// `output` is what was selected of the flake in `dir`.
pub(super) fn import(
    request: &str,
    project: &Project,
    dir: &Path,
    target: Target,
    output: &str,
) -> String {
    let name = import_name(request);
    let needs = format!(
        "the flake in {} needs {name} to be built while mise evaluates it, and mise does that only \
         if you allow it.",
        crate::file::display_path(dir)
    );
    let option = format!("--build-import '{request}'");
    match target {
        Target::Layer => {
            let command = shell_command(project, output, &format!("{option} "));
            format!(
                "{needs} {}",
                import_for_layer(&command, runs_unchanged(false))
            )
        }
        Target::Package => format!("{needs} After a review, run the command again with {option}"),
        Target::DevShell | Target::App => {
            format!("{needs} After a review, run the command again with {option} before any `--`")
        }
    }
}

/// What to do about [import] in a shell of `[flake]` or `--flake`. `runs` is whether `command` can
/// run on this system.
fn import_for_layer(command: &str, runs: bool) -> String {
    let lacks = if runs {
        ""
    } else {
        ". For that, install Bubblewrap 0.10 or later and make sure that its sandbox works here"
    };
    format!(
        "[flake] and --flake have no option for that yet, and allowing it for another command \
         doesn't change that. After a review, use `{command}` for a single command. It runs in a \
         sandbox, without network access{lacks}"
    )
}

/// An input of the user's own flake.nix whose address is not the one that flake.lock was made
/// for. All of it is quoted by jdix, without credentials.
pub(super) struct Changed<'a> {
    input: &'a str,
    /// The address in flake.nix, or the input that it follows.
    declared: &'a str,
    /// The one in flake.lock. None if that doesn't have the input.
    locked: Option<&'a str>,
}

impl<'a> Changed<'a> {
    /// Read jdix's error, such as `input "dep" does not match its lock declaration: flake.nix has
    /// "path:./b", but flake.lock has "path:./a"`.
    pub(super) fn find(text: &'a str) -> Option<Self> {
        let (before, sources) =
            text.split_once(" does not match its lock declaration: flake.nix has ")?;
        let input = before.rsplit_once("input \"")?.1.strip_suffix('"')?;
        let (declared, locked) = sources.split_once(", but flake.lock ")?;
        let locked = match locked.strip_prefix("has ") {
            Some(locked) => Some(source(locked)?),
            None if locked.starts_with("does not have it") => None,
            None => return None,
        };
        Some(Self {
            input,
            declared: source(declared)?,
            locked,
        })
    }

    /// `lock` is the name of the lock, and `write` the command that updates it.
    pub(super) fn message(&self, lock: &str, write: &str) -> String {
        let Self {
            input, declared, ..
        } = self;
        let differs = match self.locked {
            Some(locked) => format!(
                "the input {input} has another address in flake.nix than when {lock} was written: \
                 now `{declared}`, before `{locked}`"
            ),
            None => format!("{lock} does not have the input {input}, `{declared}` in flake.nix"),
        };
        match short_name(declared) {
            Some(name) => format!("{differs}. {}, then run {write}", write_out(name)),
            None => format!("{differs}. Run {write} to update the lock"),
        }
    }
}

/// The address that `text` starts with, without its quotes, or `follows "input"` as it is. What
/// comes after it doesn't matter. None for one with an escaped character, which is as good as never
/// there: then jdix's own error stays.
fn source(text: &str) -> Option<&str> {
    let (before, rest) = text.split_once('"')?;
    let (address, _) = rest.split_once('"')?;
    if address.contains('\\') {
        return None;
    }
    if before.is_empty() {
        return Some(address);
    }
    text.get(..before.len() + address.len() + 2)
}

/// What to say instead of jdix's error `text`, if it can't lock an input of the user's own
/// flake.nix since only a flake registry knows its address.
pub(super) fn unlockable(text: &str) -> Option<String> {
    let (before, rest) = text.split_once("': flake registry lookups ('")?;
    let (_, input) = before.rsplit_once("input '")?;
    // An input's own flake is not the user's to change.
    if input.contains('/') {
        return None;
    }
    let (address, _) = rest.split_once("')")?;
    let name = short_name(address)?;
    Some(format!("input {input}: {}", write_out(name)))
}

/// `address` without its scheme, if it is a name for a flake registry, such as `nixpkgs` or
/// `flake:nixpkgs/nixos-unstable`.
fn short_name(address: &str) -> Option<&str> {
    let name = match address.split_once(':') {
        Some((scheme, name)) if scheme.eq_ignore_ascii_case("flake") => name,
        Some(_) => return None,
        None => address,
    };
    let named = name.starts_with(|c: char| c.is_ascii_alphanumeric());
    (named && !name.contains(char::is_whitespace)).then_some(name)
}

/// Which address to write into flake.nix instead of the short `name`.
fn write_out(name: &str) -> String {
    let instead = match name.split_once('/') {
        // Where Nix's own registry has it.
        None if name == "nixpkgs" => "`github:NixOS/nixpkgs/nixpkgs-unstable`".to_string(),
        Some(("nixpkgs", git_ref)) if !git_ref.contains(['/', '?', '#']) => {
            format!("`github:NixOS/nixpkgs/{git_ref}`")
        }
        _ => "its whole address, such as `github:OWNER/REPO`,".to_string(),
    };
    format!("mise does not look up short names such as `{name}`. Write {instead} in flake.nix")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flake_on_github_has_commands_to_get_it() {
        let run = |flake: &str| format!("`mise trust ./tool`, then use `{flake}` instead");
        let said = clone("github:example/tool", "").unwrap();
        assert!(
            said.starts_with("Run `git clone https://github.com/example/tool`, "),
            "{said}"
        );
        assert!(said.ends_with(&run("./tool")), "{said}");
        let said = clone("GitHub:example/tool/feature/a b", "cli").unwrap();
        assert!(
            said.contains(
                "`git clone https://github.com/example/tool && git -C tool checkout 'feature/a b' --`"
            ),
            "{said}"
        );
        assert!(said.ends_with(&run("'./tool#cli'")), "{said}");
        // Git leaves the ending out of the name of the folder.
        let said = clone("github:example/tool.git/main", "").unwrap();
        assert!(
            said.contains(
                "`git clone https://github.com/example/tool.git && git -C tool checkout main --`"
            ),
            "{said}"
        );
        assert!(said.ends_with(&run("./tool")), "{said}");
        for other in [
            "github:example",
            "github:example/",
            "github:example/-tool",
            "github:example/a;b",
            "github:../tool",
            "github:example/tool/--help",
            "github:example/tool?dir=sub",
            "github:example/tool/main?dir=sub",
            "gitlab:example/tool",
            "tools",
        ] {
            assert_eq!(clone(other, ""), None, "{other}");
        }
    }

    #[test]
    fn a_changed_address_is_named_with_the_one_before() {
        let said = |declared: &str, locked: &str| {
            let error = format!(
                "checking flake inputs: flake node \"root\": input \"dep\" does not match its \
                 lock declaration: flake.nix has {declared}, but flake.lock {locked}: input \"dep\" does not \
                 match its lock declaration: flake.nix has {declared}, but flake.lock {locked}"
            );
            let changed = Changed::find(&error).unwrap();
            changed.message("/p/flake.lock", "`mise nix lock /p`")
        };
        let changed = "the input dep has another address in flake.nix than when /p/flake.lock was \
                       written: now ";
        assert_eq!(
            said("\"github:a/b/2\"", "has \"github:a/b/1\""),
            format!(
                "{changed}`github:a/b/2`, before `github:a/b/1`. Run `mise nix lock /p` to \
                 update the lock"
            )
        );
        assert_eq!(
            said("follows \"other\"", "has \"path:./b\""),
            format!(
                "{changed}`follows \"other\"`, before `path:./b`. Run `mise nix lock /p` to \
                 update the lock"
            )
        );
        assert_eq!(
            said(
                "\"nixpkgs/nixos-26.05\"",
                "has \"flake:nixpkgs/nixos-25.05\""
            ),
            format!(
                "{changed}`nixpkgs/nixos-26.05`, before `flake:nixpkgs/nixos-25.05`. mise does not \
                 look up short names such as `nixpkgs/nixos-26.05`. Write \
                 `github:NixOS/nixpkgs/nixos-26.05` in flake.nix, then run `mise nix lock /p`"
            )
        );
        assert_eq!(
            said("\"path:./b\"", "does not have it"),
            "/p/flake.lock does not have the input dep, `path:./b` in flake.nix. Run \
             `mise nix lock /p` to update the lock"
        );
        let generic = "input \"dep\" does not match its lock declaration";
        assert!(Changed::find(generic).is_none());
        for odd in [r#"path:./a\"b"#, r"path:./a\\b"] {
            for (declared, locked) in [(odd, "path:./c"), ("path:./c", odd)] {
                let error = format!(
                    "input \"dep\" does not match its lock declaration: flake.nix has \
                     \"{declared}\", but flake.lock has \"{locked}\""
                );
                assert!(Changed::find(&error).is_none(), "{error}");
            }
        }
    }

    #[test]
    fn a_short_name_has_the_address_to_write() {
        let written = |name| write_out(short_name(name).unwrap());
        assert!(written("flake:nixpkgs").contains("`github:NixOS/nixpkgs/nixpkgs-unstable`"));
        assert!(written("nixpkgs/master").contains("`github:NixOS/nixpkgs/master`"));
        for other in ["nixpkgs/master/0123", "flake-utils", "nixpkgs-stable"] {
            assert!(written(other).contains("such as `github:OWNER/REPO`"));
        }
        for address in ["github:a/b", "path:./b", "./b", "/b", "follows \"b\""] {
            assert_eq!(short_name(address), None, "{address}");
        }
        let error = "not supported: input 'nixpkgs': flake registry lookups \
                     ('flake:nixpkgs/nixos-26.05'); use an explicit URL";
        assert_eq!(
            unlockable(error).unwrap(),
            "input nixpkgs: mise does not look up short names such as `nixpkgs/nixos-26.05`. \
             Write `github:NixOS/nixpkgs/nixos-26.05` in flake.nix"
        );
        assert_eq!(
            unlockable(&error.replace("'nixpkgs'", "'dep/nixpkgs'")),
            None
        );
    }

    #[test]
    fn a_command_that_cannot_run_here_has_what_it_needs() {
        assert!(import_for_layer("c", true).ends_with("without network access"));
        let said = import_for_layer("c", false);
        assert!(said.contains("use `c` for a single command"), "{said}");
        assert!(said.contains("install Bubblewrap 0.10 or later"), "{said}");
    }

    #[test]
    fn an_input_that_nobody_approved_is_found() {
        let request = "/nix/store/00000000000000000000000000000000-generated.drv^dev";
        let error = format!("cannot evaluate: {UNAPPROVED}'{request}'. More");
        assert_eq!(unapproved_import(&error), Some(request));
        let other = format!("{UNAPPROVED}'/nix/store/x.drv^dev'");
        assert_eq!(unapproved_import(&other), None);
    }

    #[test]
    fn an_input_that_nothing_allows_says_why() {
        let request = "/nix/store/00000000000000000000000000000000-rust-1.2.toml.drv^out";
        let refused = Refused::new(request, "it can't. Do this");
        assert_eq!(
            refused.message(Path::new("/project")),
            "the flake in /project needs rust-1.2.toml while mise evaluates it, but it can't. Do this"
        );
        assert_eq!(unapproved_import(&refused.to_string()), None);
    }
}
