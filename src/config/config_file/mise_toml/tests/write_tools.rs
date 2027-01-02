//! Writing `[tools]` entries back: `replace_versions` and `remove_tool`.

use super::*;

/// Writes `body` to a `.mise.toml` in a directory of its own. Keep the directory until the test
/// is done: it is deleted when dropped.
fn write_config(body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".mise.toml");
    file::write(&p, body).unwrap();
    (dir, p)
}

/// Runs `f` with `p`, the random path from [`write_config`], replaced in its snapshots. It can be
/// shortened to start with `~`, and debug output escapes it, such as the backslashes on Windows.
fn with_stable_config_path(p: &Path, f: impl FnOnce()) {
    let paths = [p.to_string_lossy().into_owned(), file::display_path(p)]
        .into_iter()
        .flat_map(|path| [format!("{path:?}").trim_matches('"').to_string(), path])
        .map(|path| regex::escape(&path))
        .collect::<Vec<_>>();
    let filters = paths
        .iter()
        .map(|path| (path.as_str(), "[DIR]/.mise.toml"))
        .collect::<Vec<_>>();
    insta::with_settings!({filters => filters}, { f() });
}

#[tokio::test]
async fn test_replace_versions() {
    let _config = Config::get().await.unwrap();
    let (_dir, p) = write_config(indoc! {r#"
        [tools]
        node = ["16.0.0", "18.0.0"]
    "#});
    let cf = MiseToml::from_file(&p).unwrap();
    let node = "node".into();
    cf.replace_versions(
        &node,
        vec![
            ToolRequest::new(Arc::new("node".into()), "16.0.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("node".into()), "18.0.1", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    with_stable_config_path(&p, || {
        assert_debug_snapshot!(cf.to_toolset().unwrap());
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        assert_snapshot!(cf.dump().unwrap());
        assert_snapshot!(cf);
        assert_debug_snapshot!(cf);
    });
}

/// Versions are rendered as templates when the file is loaded, and `--pin` and `--bump`
/// write versions that came from a version list or release API.
#[tokio::test]
async fn test_replace_versions_rejects_template_syntax() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".template-version.mise.toml");
    let input = "[tools]\ndummy = \"1.0.0\"\n";
    file::write(&p, input).unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let ba: Arc<BackendArg> = Arc::new("dummy".into());
    for version in [
        "2.0.0{{exec(command='id')}}",
        "2.0.0-{{env.GITHUB_TOKEN}}",
        "2.0.0{%if x%}",
        "2.0.0{#x#}",
    ] {
        let tr = ToolRequest::new_version_for_test(ba.clone(), version, ToolSource::Unknown);
        let err = cf.replace_versions(&ba, vec![tr]).unwrap_err();
        assert!(err.to_string().contains("template syntax"), "{err}");
    }
    assert_eq!(cf.dump().unwrap(), input);
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_preserves_standard_tool_table() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".standard-tool-table.mise.toml");
    let input = indoc! {r#"
            # tool header comment
            [tools.dummy]
            # version explanation
            version = "1.0.0" # selector comment
            foo = "bar" # option comment

            [tools.dummy.install_env]
            # nested explanation
            FOO = "bar" # nested comment
        "#};
    file::write(&p, input).unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = BackendArg::from("dummy");
    let options = cf.tools.lock().unwrap().get(&dummy).unwrap().0[0]
        .options
        .clone()
        .unwrap();

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new(dummy.clone()),
                "2.0.0",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        input.replace("version = \"1.0.0\"", "version = \"2.0.0\"")
    );
    file::remove_file(&p).unwrap();
}

/// Options are rendered when the file is loaded. Rewriting an entry writes each option as the
/// template it was written as, not the secret it renders to.
#[tokio::test]
async fn test_replace_versions_keeps_option_templates() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".option-templates.mise.toml");
    let dummy = BackendArg::from("dummy");
    let env = "[env]\nTOKEN = \"s3cr3t\"\n\n";
    for tools in [
        indoc! {r#"
                [tools]
                dummy = { version = "1.0.0", url = "https://{{ env.TOKEN }}@example.com", headers = { auth = "{{ env.TOKEN }}" }, install_env = { AUTH = "{{ env.TOKEN }}" } }
            "#},
        indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                url = "https://{{ env.TOKEN }}@example.com"
                headers = { auth = "{{ env.TOKEN }}" }
                install_env = { AUTH = "{{ env.TOKEN }}" }
            "#},
        indoc! {r#"
                [tools]
                dummy = [{ version = "1.0.0", url = "https://{{ env.TOKEN }}@example.com" }, { version = "1.0.0", os = ["plan9"], install_env = { AUTH = "{{ env.TOKEN }}" } }]
            "#},
    ] {
        file::write(&p, format!("{env}{tools}")).unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        // the requests as every caller has them: rendered
        let versions = cf.to_tool_request_set().unwrap().tools[&dummy]
            .iter()
            .map(|tr| {
                let options = tr.options();
                assert!(format!("{options:?}").contains("s3cr3t"));
                let ba = Arc::new(dummy.clone());
                ToolRequest::new_with_options(ba, "2.0.0", options, ToolSource::Unknown).unwrap()
            })
            .collect();

        cf.replace_versions(&dummy, versions).unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            format!("{env}{}", tools.replace("1.0.0", "2.0.0"))
        );
    }
    file::remove_file(&p).unwrap();
}

/// Two entries whose templates render to the same value each keep their own template.
#[tokio::test]
async fn test_replace_versions_keeps_each_entrys_option_template() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".option-templates-per-entry.mise.toml");
    let dummy = BackendArg::from("dummy");
    let input = indoc! {r#"
            [env]
            A = "same"
            B = "same"

            [tools]
            dummy = [{ version = "1.0.0", install_env = { AUTH = "{{ env.A }}" } }, { version = "2.0.0", install_env = { AUTH = "{{ env.B }}" } }]
        "#};
    file::write(&p, input).unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    // what `mise unuse dummy@1.0.0` writes back: the remaining, rendered request
    let remaining = cf.to_tool_request_set().unwrap().tools[&dummy]
        .iter()
        .filter(|tr| tr.version() == "2.0.0")
        .cloned()
        .collect_vec();
    assert_eq!(remaining.len(), 1);

    cf.replace_versions(&dummy, remaining).unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
                [env]
                A = "same"
                B = "same"

                [tools]
                dummy = { version = "2.0.0", install_env = { AUTH = "{{ env.B }}" } }
            "#}
    );
    file::remove_file(&p).unwrap();
}

/// An option given on the command line differs from what the template renders to, so it
/// still replaces the template.
#[tokio::test]
async fn test_replace_versions_writes_changed_option_over_template() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".option-template-changed.mise.toml");
    file::write(
        &p,
        indoc! {r#"
                [env]
                TOKEN = "s3cr3t"

                [tools]
                dummy = { version = "1.0.0", url = "https://{{ env.TOKEN }}@example.com", auth = "{{ env.TOKEN }}" }
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = BackendArg::from("dummy");
    let mut options = cf.to_tool_request_set().unwrap().tools[&dummy][0].options();
    options
        .opts
        .insert("url".to_string(), "https://example.org".into());

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new(dummy.clone()),
                "1.0.0",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
                [env]
                TOKEN = "s3cr3t"

                [tools]
                dummy = { version = "1.0.0", url = "https://example.org", auth = "{{ env.TOKEN }}" }
            "#}
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_updates_explicit_standard_table_options() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".standard-tool-table-explicit-options.mise.toml");
    file::write(
        &p,
        indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                foo = "bar" # option comment
                os = ["macos"] # os comment
                depends = ["old"] # depends comment

                [tools.dummy.install_env]
                FOO = "bar" # install env comment
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = BackendArg::from("dummy[foo=baz,os=linux,depends=tiny,install_env.FOO=updated]");
    let options = dummy.explicit_opts().unwrap().clone();

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new(dummy.clone()),
                "2.0.0",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
                [tools.dummy]
                version = "2.0.0"
                foo = "baz" # option comment
                os = ["linux"] # os comment
                depends = ["tiny"] # depends comment

                [tools.dummy.install_env]
                FOO = "updated" # install env comment
            "#}
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_omits_empty_explicit_standard_table_options() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".standard-tool-table-empty-options.mise.toml");
    file::write(&p, "[tools.dummy]\nversion = \"1.0.0\"\n").unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = BackendArg::from("dummy[os=[],depends=[]]");
    let options = dummy.explicit_opts().unwrap().clone();

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new(dummy.clone()),
                "2.0.0",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    assert_eq!(cf.dump().unwrap(), "[tools.dummy]\nversion = \"2.0.0\"\n");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_changes_standard_table_selector_in_place() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".standard-selector.mise.toml");
    file::write(
        &p,
        indoc! {r#"
                [tools.dummy]
                version = "1.0.0" # keep selector comment
                foo = "bar"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = BackendArg::from("dummy");
    let options = cf.tools.lock().unwrap().get(&dummy).unwrap().0[0]
        .options
        .clone()
        .unwrap();

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new(dummy.clone()),
                "prefix:2",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
                [tools.dummy]
                prefix = "2" # keep selector comment
                foo = "bar"
            "#}
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_preserves_standard_table_when_renaming_alias() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".standard-alias.mise.toml");
    file::write(
        &p,
        indoc! {r#"
                # node table comment
                [tools.nodejs]
                version = "20.0.0" # keep me

                [tools.dummy]
                version = "1.0.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node = BackendArg::from("node");

    cf.replace_versions(
        &node,
        vec![ToolRequest::new(Arc::new(node.clone()), "22.0.0", ToolSource::Unknown).unwrap()],
    )
    .unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
                # node table comment
                [tools.node]
                version = "22.0.0" # keep me

                [tools.dummy]
                version = "1.0.0"
            "#}
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_preserves_effective_duplicate_standard_table() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".duplicate-standard-tool-table.mise.toml");
    file::write(
        &p,
        indoc! {r#"
                # first spelling supplies the table position
                [tools.nodejs]
                version = "20.0.0"
                flavor = "shadowed"

                [tools.dummy]
                version = "1.0.0"

                [tools.node]
                version = "22.0.0" # effective selector
                flavor = "effective" # effective option
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node = BackendArg::from("node");

    cf.replace_versions(
        &node,
        vec![ToolRequest::new(Arc::new(node.clone()), "24.0.0", ToolSource::Unknown).unwrap()],
    )
    .unwrap();

    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
                # first spelling supplies the table position
                [tools.node]
                version = "24.0.0" # effective selector
                flavor = "effective" # effective option

                [tools.dummy]
                version = "1.0.0"
            "#}
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_converts_standard_table_for_multiple_versions() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".standard-to-array.mise.toml");
    file::write(&p, "[tools.dummy]\nversion = \"1.0.0\"\n").unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = BackendArg::from("dummy");

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new(Arc::new(dummy.clone()), "1.0.0", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new(dummy.clone()), "2.0.0", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("[\"1.0.0\", \"2.0.0\"]"),
        "both versions should be preserved: {dump}"
    );
    assert!(
        !dump.contains("[tools.dummy]"),
        "multiple versions should use array syntax: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_keeps_sorted_across_multiple_updates() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".multiple-tool-sort.mise.toml");
    file::write(&p, "[tools]\ntiny-ref = \"1\"\n").unwrap();
    let cf = MiseToml::from_file(&p).unwrap();

    for tool in ["dummy", "tiny-local", "tiny"] {
        let ba = BackendArg::from(tool);
        cf.replace_versions(
            &ba,
            vec![ToolRequest::new(Arc::new(ba.clone()), "1", ToolSource::Unknown).unwrap()],
        )
        .unwrap();
    }

    assert_eq!(
        cf.dump().unwrap(),
        "[tools]\ndummy = \"1\"\ntiny = \"1\"\ntiny-local = \"1\"\ntiny-ref = \"1\"\n"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_remove_plugin() {
    let _config = Config::get().await.unwrap();
    let (_dir, p) = write_config(indoc! {r#"
        [tools]
        node = ["16.0.0", "18.0.0"]
    "#});
    let cf = MiseToml::from_file(&p).unwrap();
    cf.remove_tool(&"node".into()).unwrap();

    with_stable_config_path(&p, || {
        assert_debug_snapshot!(cf.to_toolset().unwrap());
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        assert_snapshot!(cf.dump().unwrap());
        assert_snapshot!(cf);
        assert_debug_snapshot!(cf);
    });
}

#[tokio::test]
async fn test_replace_versions_preserves_named_core_options() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".replace-core-options.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            needs-dummy = "1.0.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let needs_dummy = "needs-dummy".into();
    let mut options = ToolVersionOptions {
        core: CoreToolOptions {
            os: Some(vec!["linux".to_string()]),
            depends: Some(vec!["dummy".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    options
        .install_env
        .insert("FOO".to_string(), EnvValue::from("bar"));

    cf.replace_versions(
        &needs_dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new("needs-dummy".into()),
                "1.0.1",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(dump.contains("depends"), "depends should be written back");
    assert!(
        dump.contains("dummy"),
        "depends value should be written back"
    );
    assert!(dump.contains("os"), "os should be written back");
    assert!(
        dump.contains("install_env"),
        "install_env should be written back"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_preserves_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".replace-comments.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            # renovate: datasource=github-releases depName=node
            node = "16.0.0" # keep me
            dummy = ["1.0.0"] # keep me too
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node = "node".into();
    cf.replace_versions(
        &node,
        vec![ToolRequest::new(Arc::new("node".into()), "18.0.0", ToolSource::Unknown).unwrap()],
    )
    .unwrap();
    let dummy = "dummy".into();
    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new(Arc::new("dummy".into()), "1.0.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("dummy".into()), "2.0.0", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# renovate: datasource=github-releases depName=node"),
        "comment above the tool should survive: {dump}"
    );
    assert!(
        dump.contains(r#"node = "18.0.0" # keep me"#),
        "comment after the version should survive: {dump}"
    );
    assert!(
        dump.contains(r#"dummy = ["1.0.1", "2.0.0"] # keep me too"#),
        "comment after a multi-version tool should survive: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_preserves_array_element_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".array-comments.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = [
              "1.0.0", # first
              "2.0.0", # second
            ]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = "dummy".into();
    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new(Arc::new("dummy".into()), "1.0.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("dummy".into()), "2.0.1", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(indoc! {r#"
                dummy = [
                  "1.0.1", # first
                  "2.0.1", # second
                ]"#}),
        "the array should keep its layout with each comment on its own element: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_array_comments_stay_positional() {
    // A comment written after an array element belongs to the decor of the element that
    // follows it, so it is tied to a position rather than to a version. Reordering the
    // versions therefore leaves the comments where the user put them, which is the same rule
    // the scalar case follows: a comment survives its value changing.
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".array-reorder.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = [
              "1.0.0", # first
              "2.0.0", # second
            ]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = "dummy".into();
    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new(Arc::new("dummy".into()), "2.0.0", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("dummy".into()), "1.0.0", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(indoc! {r#"
                dummy = [
                  "2.0.0", # first
                  "1.0.0", # second
                ]"#}),
        "comments should stay at their position rather than follow a version: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_array_count_change_still_writes() {
    // a different number of versions cannot reuse the old array's layout, so it falls back to
    // building a fresh one — the versions themselves still have to be written
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".array-count.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = ["1.0.0", "2.0.0"]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = "dummy".into();
    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new(Arc::new("dummy".into()), "1.0.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("dummy".into()), "2.0.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("dummy".into()), "3.0.0", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(r#"dummy = ["1.0.1", "2.0.1", "3.0.0"]"#),
        "all versions should be written: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_array_element_comments_survive_alias_rename() {
    // an aliased entry is renamed to the short name, and the element comments have to come
    // along. Nothing in the reuse itself states why this works: the array is looked up under
    // the spelling the file actually uses, which the alias-aware key list supplies. Reading it
    // from the short name instead would drop these comments again while every other test here
    // still passed, so pin the combination.
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".aliased-array-comments.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            nodejs = [
              "20.11.0", # first
              "22.0.0", # second
            ]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node: BackendArg = "node".into();
    cf.replace_versions(
        &node,
        vec![
            ToolRequest::new(Arc::new("node".into()), "20.11.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("node".into()), "22.1.0", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(indoc! {r#"
                node = [
                  "20.11.1", # first
                  "22.1.0", # second
                ]"#}),
        "the renamed key should keep the comments between its elements: {dump}"
    );
    assert!(
        !dump.contains("nodejs"),
        "the alias must not be left behind as a second key: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_preserves_comments_on_qualified_key() {
    // a fully-qualified entry is rewritten to its short name, and the comments have to move
    // with it: https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".qualified.mise.toml");
    let node: BackendArg = "node".into();
    let contents = formatdoc! {r#"
            [tools]
            # renovate: datasource=github-releases depName=node
            "{}" = "16.0.0" # keep me
            "#, node.full()};
    file::write(&p, contents).unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &node,
        vec![ToolRequest::new(Arc::new("node".into()), "18.0.0", ToolSource::Unknown).unwrap()],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# renovate: datasource=github-releases depName=node"),
        "comment above should survive the rename: {dump}"
    );
    assert!(
        dump.contains(r#"node = "18.0.0" # keep me"#),
        "comment after the version should survive the rename: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_renames_aliased_key() {
    // `nodejs` is an alias for `node`, so the file defines one tool and not two: the entry has
    // to be renamed in place rather than a second key added beside it, or the file ends up
    // with two keys for one tool and the later one silently wins when it is read back
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".aliased-key.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            # renovate: datasource=github-releases depName=node
            nodejs = "20.11.0" # keep me
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node: BackendArg = "node".into();
    cf.replace_versions(
        &node,
        vec![ToolRequest::new(Arc::new("node".into()), "24.16.0", ToolSource::Unknown).unwrap()],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(r#"node = "24.16.0" # keep me"#),
        "the aliased key should be renamed and keep its comment: {dump}"
    );
    assert!(
        dump.contains("# renovate: datasource=github-releases depName=node"),
        "the comment above should survive the rename: {dump}"
    );
    assert!(
        !dump.contains("nodejs"),
        "the alias must not be left behind as a second key: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_renames_aliased_key_with_array() {
    // same for a multi-version entry: the array moves to the short name rather than being
    // written out a second time
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".aliased-array.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            nodejs = ["20.11.0", "22.0.0"] # keep me
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node: BackendArg = "node".into();
    cf.replace_versions(
        &node,
        vec![
            ToolRequest::new(Arc::new("node".into()), "20.11.1", ToolSource::Unknown).unwrap(),
            ToolRequest::new(Arc::new("node".into()), "22.1.0", ToolSource::Unknown).unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(r#"node = ["20.11.1", "22.1.0"] # keep me"#),
        "the array should move to the short name: {dump}"
    );
    assert!(
        !dump.contains("nodejs"),
        "the alias must not be left behind as a second key: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_collapses_duplicate_spellings() {
    // a file damaged by the old behavior has both keys; they deserialize to one entry and the
    // later one silently wins, so the write has to leave exactly one key behind. The first key
    // in the file is the entry the file appears to define, so it supplies the decorations.
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".dupe-spellings.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            nodejs = "20.11.0" # keep me
            node = "24.16.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let node: BackendArg = "node".into();
    cf.replace_versions(
        &node,
        vec![ToolRequest::new(Arc::new("node".into()), "24.17.0", ToolSource::Unknown).unwrap()],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(r#"node = "24.17.0" # keep me"#),
        "the first key in the file supplies the decor: {dump}"
    );
    assert!(
        !dump.contains("nodejs"),
        "the duplicate spelling should be removed: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_keeps_registry_alias_key() {
    // `rg` is a registry alias for `ripgrep`, not one of the hardcoded backend aliases: the two
    // resolve to different short names, mise treats them as separate entries, and each is
    // written back under the name it was asked for
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".registry-alias.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            ripgrep = "14.1.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let rg: BackendArg = "rg".into();
    cf.replace_versions(
        &rg,
        vec![ToolRequest::new(Arc::new("rg".into()), "14.1.1", ToolSource::Unknown).unwrap()],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(r#"ripgrep = "14.1.0""#),
        "a registry alias is a different entry and must be left as written: {dump}"
    );
    assert!(
        dump.contains(r#"rg = "14.1.1""#),
        "the tool should be written under the name it was asked for: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_remove_tool_removes_aliased_key() {
    // `mise unuse nodejs` used to report success and prune the install while leaving the
    // `nodejs` key in the file, because it only ever looked for the short name
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".remove-aliased.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = "1.0.0"
            nodejs = "20.11.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.remove_tool(&"nodejs".into()).unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        !dump.contains("nodejs"),
        "the aliased key should be removed: {dump}"
    );
    assert!(
        dump.contains(r#"dummy = "1.0.0""#),
        "other tools should be left alone: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_remove_tool_removes_qualified_key() {
    // matching is done on the key as written, so this holds whatever the registry currently
    // reports as node's backend
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".remove-qualified.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            "core:node" = "20.11.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.remove_tool(&"node".into()).unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        !dump.contains("node"),
        "the qualified key should be removed: {dump}"
    );
    assert!(
        !dump.contains("[tools]"),
        "the now-empty tools table should be dropped: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_omits_empty_os() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".replace-empty-os.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = "1.0.0"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = "dummy".into();
    let options = ToolVersionOptions {
        core: CoreToolOptions {
            os: Some(vec![]),
            ..Default::default()
        },
        ..Default::default()
    };

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new("dummy".into()),
                "1.0.1",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(dump.contains(r#"dummy = "1.0.1""#));
    assert!(!dump.contains("os"), "empty os should not be written back");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_keeps_scalar_option_types() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".replace-scalar-opts.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = {{ version = "1.0.0", flag = true, count = 3, name = "true" }}
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dummy = "dummy".into();
    let mut options = ToolVersionOptions::default();
    for (k, v) in [("flag", "true"), ("count", "3"), ("name", "true")] {
        options
            .insert_option(k.to_string(), toml::Value::String(v.to_string()))
            .unwrap();
    }

    cf.replace_versions(
        &dummy,
        vec![
            ToolRequest::new_with_options(
                Arc::new("dummy".into()),
                "1.0.1",
                options,
                ToolSource::Unknown,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    let dump = cf.dump().unwrap();
    assert!(dump.contains("flag = true"), "{dump}");
    assert!(dump.contains("count = 3"), "{dump}");
    assert!(dump.contains(r#"name = "true""#), "{dump}");
    file::remove_file(&p).unwrap();
}

fn string_options(pairs: &[(&str, &str)]) -> ToolVersionOptions {
    let mut options = ToolVersionOptions::default();
    for (k, v) in pairs {
        options
            .insert_option((*k).to_string(), toml::Value::String((*v).to_string()))
            .unwrap();
    }
    options
}

fn request(version: &str, options: ToolVersionOptions) -> ToolRequest {
    ToolRequest::new_with_options(
        Arc::new("dummy".into()),
        version,
        options,
        ToolSource::Unknown,
    )
    .unwrap()
}

#[tokio::test]
async fn test_replace_versions_scalar_options_stay_with_their_array_entry() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".replace-array-scalars.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = [{{ version = "1", flag = true, count = 1_000 }}, {{ version = "2", flag = "true", count = 2 }}]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![
            request("1", string_options(&[("flag", "true"), ("count", "1000")])),
            request("2", string_options(&[("flag", "true"), ("count", "2")])),
        ],
    )
    .unwrap();
    let dump = cf.dump().unwrap();
    assert!(dump.contains("flag = true, count = 1_000"), "{dump}");
    assert!(dump.contains(r#"flag = "true", count = 2"#), "{dump}");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_duplicate_versions_do_not_share_scalars() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".replace-dup-scalars.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = [{{ version = "1", count = 1 }}, {{ version = "1", count = "1" }}, {{ version = "2" }}]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![
            request("1", string_options(&[("count", "1")])),
            request("1", string_options(&[("count", "1")])),
        ],
    )
    .unwrap();
    let dump = cf.dump().unwrap();
    assert!(!dump.contains(r#"count = "1", count"#), "{dump}");
    assert_eq!(dump.matches("count = 1").count(), 0, "{dump}");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_repeated_new_version_uses_position() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".replace-repeat-scalars.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = [{{ version = "1", count = 1 }}, {{ version = "2", count = "1" }}]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![
            request("1", string_options(&[("count", "1")])),
            request("1", string_options(&[("count", "1")])),
        ],
    )
    .unwrap();
    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(r#"{ version = "1", count = 1 }, { version = "1", count = "1" }"#),
        "{dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_mixed_array_keeps_scalar_options() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".replace-mixed-scalars.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = ["1", {{ version = "2", compile = true }}]
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![
            request("1.1", ToolVersionOptions::default()),
            request("2.1", string_options(&[("compile", "true")])),
        ],
    )
    .unwrap();
    let dump = cf.dump().unwrap();
    assert!(dump.contains("compile = true"), "{dump}");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_keeps_exponent_float_spelling() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".replace-float-scalars.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools]
            dummy = {{ version = "1.0.0", ratio = 1e3 }}
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![request("1.0.1", string_options(&[("ratio", "1000.0")]))],
    )
    .unwrap();
    let dump = cf.dump().unwrap();
    assert!(dump.contains("ratio = 1e3"), "{dump}");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_standard_table_keeps_scalar_options() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".replace-table-scalars.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tools.dummy]
            version = "1.0.0"
            flag = true
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![request("1.0.1", string_options(&[("flag", "true")]))],
    )
    .unwrap();
    let dump = cf.dump().unwrap();
    assert!(dump.contains("flag = true"), "{dump}");
    file::remove_file(&p).unwrap();
}

/// Writes `input`, bumps `dummy` to 1.1.0 as `mise upgrade --bump` does (with the options the
/// file's entry was loaded with) and returns the file.
async fn bump_dummy(file_name: &str, input: &str) -> String {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(file_name);
    file::write(&p, input).unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let options = trs.tools.values().next().unwrap()[0].options();
    cf.replace_versions(&"dummy".into(), vec![request("1.1.0", options)])
        .unwrap();
    let dump = cf.dump().unwrap();
    file::remove_file(&p).unwrap();
    dump
}

#[tokio::test]
async fn test_replace_versions_keeps_inline_table_layout() {
    let input = indoc! {r#"
        [tools]
        dummy = { version = "1.0.0", os = [
          # note
          "linux",
          "macos",
        ], note = "long enough to pass eighty characters" }
    "#};
    let dump = bump_dummy(".bump-inline-layout.mise.toml", input).await;
    assert_eq!(dump, input.replace("1.0.0", "1.1.0"));
}

#[tokio::test]
async fn test_replace_versions_keeps_tool_table_options_as_written() {
    let input = indoc! {r#"
        [tools.dummy]
        version = "1.0.0"
        os = [
          # note one
          "linux/x64",
          "macos/arm64",
        ]
        depends = "other"

        [tools.dummy.nested]
        # nested comment
        key = "value"
    "#};
    let dump = bump_dummy(".bump-table-layout.mise.toml", input).await;
    assert_eq!(dump, input.replace("1.0.0", "1.1.0"));
}

#[tokio::test]
async fn test_replace_versions_changes_only_the_new_options_of_an_inline_table() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".inline-new-options.mise.toml");
    file::write(
        &p,
        indoc! {r#"
            [tools]
            dummy = { z = "keep", version = "1.0.0", a = "old", gone = "x" } # why
        "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    cf.replace_versions(
        &"dummy".into(),
        vec![request(
            "1.1.0",
            string_options(&[("z", "keep"), ("a", "new"), ("b", "added")]),
        )],
    )
    .unwrap();
    assert_eq!(
        cf.dump().unwrap(),
        indoc! {r#"
            [tools]
            dummy = { z = "keep", version = "1.1.0", a = "new", b = "added" } # why
        "#}
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_keeps_flat_install_env_keys() {
    for (file_name, input) in [
        (
            ".bump-flat-env-inline.mise.toml",
            indoc! {r#"
                [tools]
                dummy = { version = "1.0.0", "install_env.FOO" = "bar", install_env = { BAZ = "qux" } }
            "#},
        ),
        (
            ".bump-flat-env-table.mise.toml",
            indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                "install_env.FOO" = "bar" # why
            "#},
        ),
    ] {
        let dump = bump_dummy(file_name, input).await;
        assert_eq!(dump, input.replace("1.0.0", "1.1.0"));
    }
}

#[tokio::test]
async fn test_replace_versions_takes_array_options_from_the_effective_entry() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".shadowed-array.mise.toml");
    file::write(
        &p,
        indoc! {r#"
            [tools]
            nodejs = [{ version = "20", os = ["macos"] }, { version = "22", os = ["macos"] }]
            node = [{ version = "20", os = ["linux"] }, { version = "22", os = ["linux"] }]
        "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let requests = trs.tools.values().next().unwrap().clone();
    cf.replace_versions(&"node".into(), requests).unwrap();
    let dump = cf.dump().unwrap();
    assert!(dump.contains("linux") && !dump.contains("macos"), "{dump}");
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_replace_versions_writes_both_spellings_of_an_install_env_variable() {
    let _config = Config::get().await.unwrap();
    for (file_name, input) in [
        (
            ".both-env-inline.mise.toml",
            indoc! {r#"
                [tools]
                dummy = { version = "1.0.0", "install_env.FOO" = "old", install_env = { FOO = "old" } }
            "#},
        ),
        (
            ".both-env-table.mise.toml",
            indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                "install_env.FOO" = "old"

                [tools.dummy.install_env]
                FOO = "old"
            "#},
        ),
    ] {
        let p = CWD.as_ref().unwrap().join(file_name);
        file::write(&p, input).unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let mut options = ToolVersionOptions::default();
        options
            .install_env
            .insert("FOO".to_string(), EnvValue::from("new"));
        let request = ToolRequest::new_with_options(
            Arc::new("dummy".into()),
            "1.0.0",
            options,
            ToolSource::Argument,
        )
        .unwrap();
        cf.replace_versions(&"dummy".into(), vec![request]).unwrap();
        assert_eq!(cf.dump().unwrap(), input.replace("\"old\"", "\"new\""));
        file::remove_file(&p).unwrap();
    }
}

#[tokio::test]
async fn test_replace_versions_leaves_unchanged_install_env_spellings_apart() {
    for (file_name, input) in [
        (
            ".shadowed-env-inline.mise.toml",
            indoc! {r#"
                [tools]
                dummy = { version = "1.0.0", "install_env.FOO" = "a", install_env = { FOO = "b" } }
            "#},
        ),
        (
            ".shadowed-env-table.mise.toml",
            indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                "install_env.FOO" = "a"

                [tools.dummy.install_env]
                FOO = "b"
            "#},
        ),
    ] {
        let dump = bump_dummy(file_name, input).await;
        assert_eq!(dump, input.replace("1.0.0", "1.1.0"));
    }
}
