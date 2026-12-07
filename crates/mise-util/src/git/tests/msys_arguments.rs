//! A native Windows mise can run MSYS2's (or Cygwin's) git. That runtime
//! glob- and brace-expands the arguments of every program it starts from a
//! native process, so `<rev>^{tree}` reaches git as `<rev>^tree`. mise spells
//! its revisions without braces instead: `peel_to_commit` (`<rev>^0`) and an
//! empty path (`<rev>:`) for a commit's tree.

use super::*;
use std::path::Path;

/// Brace revision syntax whose spelling without braces is what mise uses.
const BRACE_FORMS: &[&str] = &[
    // a brace escaped in `format!`, whatever the peel
    "^{{",
    "^{commit}",
    "^{tree}",
    "^{tag}",
    "^{blob}",
    "^{object}",
    "^{/",
    "@{upstream}",
    "@{u}",
    "@{push}",
    "@{-",
];

#[test]
fn no_git_argument_uses_brace_revision_syntax() {
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let this_file = Path::new(file!()).file_name().unwrap();
    let mut found = vec![];
    for dir in ["src", "crates"] {
        for entry in walkdir::WalkDir::new(root.join(dir)) {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "rs") || path.file_name() == Some(this_file)
            {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap();
            for (number, line) in text.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if let Some(form) = BRACE_FORMS.iter().find(|form| line.contains(*form)) {
                    found.push(format!(
                        "{}:{}: {form}",
                        path.strip_prefix(root).unwrap_or(path).display(),
                        number + 1
                    ));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "MSYS2's git receives these brace-expanded; use `peel_to_commit` (`<rev>^0`), \
         `<rev>:` for a commit's tree, or `%(upstream)` instead:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_brace_free_spellings_peel_as_git_documents() {
    let tmp = tempfile::tempdir().unwrap();
    let git_in = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(tmp.path())
            .output()
            .expect("spawn git");
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap().trim().to_string(),
        )
    };
    let ok = |args: &[&str]| {
        let (success, out) = git_in(args);
        assert!(success, "git {args:?} failed");
        out
    };
    ok(&["-c", "init.defaultBranch=main", "init", "-q"]);
    ok(&["config", "user.email", "test@example.com"]);
    ok(&["config", "user.name", "Test"]);
    ok(&["config", "tag.gpgsign", "false"]);
    std::fs::write(tmp.path().join("file"), "x\n").unwrap();
    ok(&["add", "file"]);
    ok(&["commit", "-q", "-m", "first"]);
    ok(&["tag", "-a", "v1", "-m", "v1"]);
    let commit = ok(&["rev-parse", "HEAD"]);
    let tree = ok(&["write-tree"]);

    let git = Git::new(tmp.path());
    assert_eq!(git.resolve_commit("v1").unwrap().as_deref(), Some(&*commit));
    assert_eq!(git.resolve_commit(&tree).unwrap(), None);
    assert!(git.same_commit("v1", "HEAD").unwrap());
    assert_eq!(ok(&["rev-parse", &format!("{commit}:")]), tree);
    assert_eq!(ok(&["rev-parse", "v1:"]), tree);
}
