//! Editing `[env]`: `mise set` and `mise unset`.

use super::*;

#[tokio::test]
async fn test_update_env_preserves_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".env-comments.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [env]
            # keep this comment
            FOO = "bar" # keep me
            "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.update_env("FOO", "baz").unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# keep this comment"),
        "comment above the variable should survive: {dump}"
    );
    assert!(
        dump.contains(r#"FOO = "baz" # keep me"#),
        "comment after the value should survive: {dump}"
    );
    file::remove_file(&p).unwrap();
}

/// Writes `contents` to a config file named `name`, runs `edit` on it and returns what
/// `edit` returned along with the file as it would be saved.
async fn edit_env_file<T>(
    name: &str,
    contents: &str,
    edit: impl FnOnce(&mut MiseToml) -> T,
) -> (T, String) {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(name);
    file::write(&p, contents).unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    let result = edit(&mut cf);
    let dump = cf.dump().unwrap();
    file::remove_file(&p).unwrap();
    (result, dump)
}

const ENV_GROUPS: &str = indoc! {r#"
        # first group
        [[env]]
        STAGE = "one" # stage one
        ONLY_FIRST = "a"

        # second group
        [[env]]
        # the stage that wins
        STAGE = "two" # stage two
        ONLY_SECOND = "b"

        [tools]
        node = "20"
    "#};

#[tokio::test]
async fn test_update_env_groups_adds_new_key_to_last_group() {
    let (result, dump) = edit_env_file(".env-groups-new.mise.toml", ENV_GROUPS, |cf| {
        cf.update_env("NEW", "1")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                # first group
                [[env]]
                STAGE = "one" # stage one
                ONLY_FIRST = "a"

                # second group
                [[env]]
                # the stage that wins
                STAGE = "two" # stage two
                ONLY_SECOND = "b"
                NEW = "1"

                [tools]
                node = "20"
            "#}
    );
}

#[tokio::test]
async fn test_update_env_groups_updates_last_group_that_sets_key() {
    let (result, dump) = edit_env_file(".env-groups-update.mise.toml", ENV_GROUPS, |cf| {
        // set in both groups: the second one is the one mise uses
        cf.update_env("STAGE", "three")?;
        // set in the first group only: updated where it is, not added to the last group
        cf.update_env("ONLY_FIRST", "z")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                # first group
                [[env]]
                STAGE = "one" # stage one
                ONLY_FIRST = "z"

                # second group
                [[env]]
                # the stage that wins
                STAGE = "three" # stage two
                ONLY_SECOND = "b"

                [tools]
                node = "20"
            "#}
    );
}

#[tokio::test]
async fn test_update_env_age_groups() {
    let (result, dump) = edit_env_file(".env-groups-age.mise.toml", ENV_GROUPS, |cf| {
        cf.update_env_age("STAGE", "ciphertext", None)
    })
    .await;
    result.unwrap();
    assert!(
        dump.contains(r#"STAGE = "one" # stage one"#),
        "the first group should be left alone: {dump}"
    );
    assert!(
        dump.contains(r#"STAGE = { age = "ciphertext" } # stage two"#),
        "the second group should hold the encrypted value: {dump}"
    );
}

/// The entries for `key` in `dump`, as mise loads them.
fn loaded_env(dump: &str, key: &str) -> Vec<EnvDirective> {
    let doc = dump.parse::<DocumentMut>().unwrap();
    let entries = load_env(&doc).unwrap().0.into_iter();
    entries
        .filter(|entry| match entry {
            EnvDirective::Val(k, ..) | EnvDirective::Age { key: k, .. } => k == key,
            _ => false,
        })
        .collect()
}

/// `STAGE` has `tools = true` in the first group and is plain in the second. mise applies
/// the first group's entry last, so `early` is the value it exports.
const ENV_GROUPS_TOOLS: &str = indoc! {r#"
        [[env]]
        STAGE = { value = "early", tools = true } # after the tools load

        [[env]]
        STAGE = "late"
    "#};

#[tokio::test]
async fn test_update_env_groups_updates_the_tools_entry() {
    let (result, dump) = edit_env_file(".env-groups-tools.mise.toml", ENV_GROUPS_TOOLS, |cf| {
        cf.update_env("STAGE", "written")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                STAGE = { value = "written", tools = true } # after the tools load

                [[env]]
                STAGE = "late"
            "#}
    );
}

#[tokio::test]
async fn test_update_env_groups_updates_the_last_tools_entry() {
    let contents = indoc! {r#"
            [[env]]
            STAGE = { value = "one", tools = true }

            [[env]]
            STAGE = { value = "two", tools = true }
            OTHER = "kept"

            [[env]]
            STAGE = "three"
        "#};
    let (result, dump) = edit_env_file(".env-groups-tools-last.mise.toml", contents, |cf| {
        cf.update_env("STAGE", "written")?;
        // no group sets it with `tools = true`: the last group that sets it, as before
        cf.update_env("OTHER", "plain")?;
        cf.update_env("NEW", "1")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                STAGE = { value = "one", tools = true }

                [[env]]
                STAGE = { value = "written", tools = true }
                OTHER = "plain"

                [[env]]
                STAGE = "three"
                NEW = "1"
            "#}
    );
}

#[tokio::test]
async fn test_update_env_keeps_tools_in_a_single_table() {
    let contents = "[env]\nSTAGE = { value = \"one\", tools = true }\n";
    let (result, dump) = edit_env_file(".env-tools-single.mise.toml", contents, |cf| {
        cf.update_env("STAGE", "two")
    })
    .await;
    result.unwrap();
    assert_eq!(dump, "[env]\nSTAGE = { value = \"two\", tools = true }\n");
}

#[tokio::test]
async fn test_update_env_age_groups_updates_the_tools_entry() {
    // every shape `mise set --age-encrypt` writes has to load as `tools = true`, and be
    // found as the entry to rewrite by the next edit
    for (format, written) in [
        (None, r#"{ age = "ciphertext", tools = true }"#),
        (
            Some(AgeFormat::Zstd),
            r#"{ age = { value = "ciphertext", format = "zstd", tools = true } }"#,
        ),
    ] {
        let (result, dump) =
            edit_env_file(".env-groups-tools-age.mise.toml", ENV_GROUPS_TOOLS, |cf| {
                cf.update_env_age("STAGE", "ciphertext", format)
            })
            .await;
        result.unwrap();
        let rewritten = formatdoc! {r#"
                [[env]]
                STAGE = {written} # after the tools load

                [[env]]
                STAGE = "late"
            "#};
        assert_eq!(dump, rewritten);
        let loaded = loaded_env(&dump, "STAGE");
        assert!(
            matches!(&loaded[0], EnvDirective::Age { value, options, .. }
                if value == "ciphertext" && options.tools),
            "the first group should load as an encrypted `tools = true` entry: {loaded:?}"
        );

        let (result, dump) = edit_env_file(".env-groups-tools-age.mise.toml", &rewritten, |cf| {
            cf.update_env("STAGE", "written")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                    [[env]]
                    STAGE = { value = "written", tools = true } # after the tools load

                    [[env]]
                    STAGE = "late"
                "#}
        );
    }
}

#[tokio::test]
async fn test_remove_env_groups_removes_key_from_every_group() {
    let (result, dump) = edit_env_file(".env-groups-remove.mise.toml", ENV_GROUPS, |cf| {
        cf.remove_env("STAGE")?;
        cf.remove_env("NOT_SET")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                # first group
                [[env]]
                ONLY_FIRST = "a"

                # second group
                [[env]]
                ONLY_SECOND = "b"

                [tools]
                node = "20"
            "#}
    );
}

#[tokio::test]
async fn test_remove_env_nested_key() {
    let contents = indoc! {r#"
            [[env]]
            _.path = "./bin"
            _.file = ".env"
            STAGE = "one"

            [[env]]
            "dotted.name" = "x"
            KEEP = "y"

            # set by `mise set _.path=./scripts`
            [env._]
            path = "./scripts"
        "#};
    let (result, dump) = edit_env_file(".env-remove-nested.mise.toml", contents, |cf| {
        // removed from both groups; the second group's `_` table has nothing left
        cf.remove_env("_.path")?;
        // a key whose name holds a `.` is still removed
        cf.remove_env("dotted.name")?;
        // not a table, so there is nothing below it to remove
        cf.remove_env("STAGE.nested")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                _.file = ".env"
                STAGE = "one"

                [[env]]
                KEEP = "y"
            "#}
    );
}

/// A variable can be named with a `.`, next to a table the same dots would descend into.
const ENV_EXACT_NAME: &str = indoc! {r#"
        [[env]]
        "FOO.value" = "literal" # exact
        FOO = { value = "keep", redact = true }

        [[env]]
        FOO = { value = "kept", redact = true }
    "#};

#[tokio::test]
async fn test_remove_env_exact_name_wins_over_nested_key() {
    let (result, dump) = edit_env_file(".env-remove-exact.mise.toml", ENV_EXACT_NAME, |cf| {
        cf.remove_env("FOO.value")
    })
    .await;
    result.unwrap();
    // `value` inside `FOO` stays, in the group that had the exact name and the one without
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                FOO = { value = "keep", redact = true }

                [[env]]
                FOO = { value = "kept", redact = true }
            "#}
    );
}

#[tokio::test]
async fn test_update_env_exact_name_wins_over_nested_key() {
    let (result, dump) = edit_env_file(".env-update-exact.mise.toml", ENV_EXACT_NAME, |cf| {
        cf.update_env("FOO.value", "changed")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                "FOO.value" = "changed" # exact
                FOO = { value = "keep", redact = true }

                [[env]]
                FOO = { value = "kept", redact = true }
            "#}
    );
}

#[tokio::test]
async fn test_remove_env_nested_key_inline() {
    let contents = "env = { _ = { path = \"./bin\", file = \".env\" }, A = \"1\" }\n";
    let (result, dump) = edit_env_file(".env-remove-nested-inline.mise.toml", contents, |cf| {
        cf.remove_env("_.file")
    })
    .await;
    result.unwrap();
    assert_eq!(dump, "env = { _ = { path = \"./bin\" }, A = \"1\" }\n");

    let (result, dump) = edit_env_file(".env-remove-nested-inline.mise.toml", &dump, |cf| {
        cf.remove_env("_.path")
    })
    .await;
    result.unwrap();
    assert_eq!(dump, "env = { A = \"1\" }\n");
}

#[tokio::test]
async fn test_update_env_nested_key_in_groups() {
    let contents = indoc! {r#"
            [[env]]
            _.path = "./bin"

            [[env]]
            STAGE = "two"
        "#};
    let (result, dump) = edit_env_file(".env-groups-nested.mise.toml", contents, |cf| {
        // `_.path` is set in the first group, `_.file` in none
        cf.update_env("_.path", "./scripts")?;
        cf.update_env("_.file", ".env")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                _.path = "./scripts"

                [[env]]
                STAGE = "two"

                [env._]
                file = ".env"
            "#}
    );
}

#[tokio::test]
async fn test_update_env_inline_table() {
    let contents = "env = { STAGE = \"one\" }\n";
    let (result, dump) = edit_env_file(".env-inline.mise.toml", contents, |cf| {
        cf.update_env("STAGE", "two")?;
        cf.update_env("NEW", "1")?;
        cf.remove_env("NEW")?;
        cf.update_env("OTHER", "2")?;
        cf.update_env("_.file", ".env")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        "env = { STAGE = \"two\", OTHER = \"2\", _ = { file = \".env\" } }\n"
    );
}

#[tokio::test]
async fn test_update_env_inline_groups() {
    let contents = "env = [{ STAGE = \"one\", A = \"a\" }, { STAGE = \"two\" }]\n";
    let (result, dump) = edit_env_file(".env-inline-groups.mise.toml", contents, |cf| {
        cf.update_env("STAGE", "three")?;
        cf.update_env("NEW", "1")?;
        cf.remove_env("A")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        "env = [{ STAGE = \"one\" }, { STAGE = \"three\", NEW = \"1\" }]\n"
    );
}

#[tokio::test]
async fn test_update_env_empty_list_is_an_error() {
    let (result, dump) = edit_env_file(".env-empty-list.mise.toml", "env = []\n", |cf| {
        cf.remove_env("STAGE")?;
        cf.update_env("STAGE", "one")
    })
    .await;
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains(".env-empty-list.mise.toml") && err.contains("empty list"),
        "the error should name the file and the problem: {err}"
    );
    assert_eq!(dump, "env = []\n");
}

#[tokio::test]
async fn test_update_env_through_a_value_is_an_error() {
    let contents = "[[env]]\nSTAGE = \"one\"\n";
    let (result, dump) = edit_env_file(".env-not-a-table.mise.toml", contents, |cf| {
        cf.update_env("STAGE.nested", "x")
    })
    .await;
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains(".env-not-a-table.mise.toml") && err.contains("`STAGE` is not a table"),
        "the error should name the file and the key: {err}"
    );
    assert_eq!(dump, contents);
}

/// Each `FOO` loads as written, and stops loading once `value` is taken out or put in.
const ENV_OPTIONS: &str = indoc! {r#"
        [[env]]
        FOO = { value = "one", tools = true }

        [[env]]
        BAR = { required = true }
    "#};

#[tokio::test]
async fn test_remove_env_that_leaves_env_unloadable_is_an_error() {
    let (result, dump) = edit_env_file(".env-unset-unloadable.mise.toml", ENV_OPTIONS, |cf| {
        cf.remove_env("FOO.value")
    })
    .await;
    let err = format!("{:#}", result.unwrap_err());
    assert!(
        err.contains("cannot unset FOO.value in")
            && err.contains(".env-unset-unloadable.mise.toml")
            && err.contains("'FOO' has no value"),
        "the error should name the key, the file and the problem: {err}"
    );
    assert_eq!(dump, ENV_OPTIONS);

    // an option can go: what is left still loads
    let (result, dump) = edit_env_file(".env-unset-unloadable.mise.toml", ENV_OPTIONS, |cf| {
        cf.remove_env("FOO.tools")
    })
    .await;
    result.unwrap();
    assert_eq!(
        dump,
        indoc! {r#"
                [[env]]
                FOO = { value = "one" }

                [[env]]
                BAR = { required = true }
            "#}
    );
}

#[tokio::test]
async fn test_update_env_that_leaves_env_unloadable_is_an_error() {
    let (result, dump) = edit_env_file(".env-set-unloadable.mise.toml", ENV_OPTIONS, |cf| {
        cf.update_env("BAR.value", "x")
    })
    .await;
    let err = format!("{:#}", result.unwrap_err());
    assert!(
        err.contains("cannot set BAR.value in")
            && err.contains(".env-set-unloadable.mise.toml")
            && err.contains("cannot have both 'value' and 'required'"),
        "the error should name the key, the file and the problem: {err}"
    );
    assert_eq!(dump, ENV_OPTIONS);
}
