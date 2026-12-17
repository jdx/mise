use super::*;
use crate::task::RunEntry;
use itertools::Itertools;
use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn test_prefer_windows_file_task_siblings_keeps_windows_native_script() {
    let file_tasks = vec![
        Task {
            name: "pkl:gen".to_string(),
            config_source: PathBuf::from("mise-tasks/pkl/gen"),
            ..Default::default()
        },
        Task {
            name: "pkl:gen.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/pkl/gen.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "pkl:gen");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/pkl/gen.ps1")
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_ignores_non_windows_extension() {
    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            ..Default::default()
        },
        Task {
            name: "hello.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.sh"),
            ..Default::default()
        },
    ];

    let names = prefer_windows_file_task_siblings_inner(file_tasks)
        .into_iter()
        .map(|task| task.name)
        .collect_vec();

    assert_eq!(names, vec!["hello", "hello.sh"]);
}

#[test]
fn test_prefer_windows_file_task_siblings_preserves_toml_overlay_stem() {
    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            file: Some(PathBuf::from("mise-tasks/hello")),
            ..Default::default()
        },
        Task {
            name: "hello.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.ps1"),
            file: Some(PathBuf::from("mise-tasks/hello.ps1")),
            ..Default::default()
        },
    ];
    let config_tasks = vec![Task {
        name: "hello".to_string(),
        description: "windows task metadata".to_string(),
        ..Default::default()
    }];

    let tasks = merge_file_and_config_tasks(
        prefer_windows_file_task_siblings_inner(file_tasks),
        config_tasks,
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/hello.ps1")
    );
    assert_eq!(tasks[0].description, "windows task metadata");
}

/// A file task built the way discovery builds one: the name carries the
/// script's extension and `file` points at the script.
fn file_task(name: &str) -> Task {
    Task {
        name: name.to_string(),
        config_source: PathBuf::from(format!("mise-tasks/{name}")),
        file: Some(PathBuf::from(format!("mise-tasks/{name}"))),
        name_from_file: true,
        ..Default::default()
    }
}

/// A `[tasks.<name>]` block carrying no command of its own.
fn inline_overlay(name: &str) -> Task {
    Task {
        name: name.to_string(),
        config_source: PathBuf::from("mise.toml"),
        ..Default::default()
    }
}

fn inline_task(name: &str, run: &str) -> Task {
    Task {
        run: vec![RunEntry::Script(run.to_string())],
        ..inline_overlay(name)
    }
}

#[test]
fn test_stripped_name_block_overlays_file_task() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![Task {
            name: "hello".to_string(),
            description: "overlaid".to_string(),
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(tasks[0].description, "overlaid");
}

#[test]
fn test_stripped_name_block_overlays_every_file_task_sharing_the_stem() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh"), file_task("hello.js")],
        vec![Task {
            name: "hello".to_string(),
            description: "overlaid".to_string(),
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 2);
    for task in &tasks {
        assert_eq!(task.description, "overlaid");
    }
}

#[test]
fn test_stripped_name_block_defers_to_an_inline_command_with_the_same_name() {
    // `mise.local.toml` contributes metadata, `mise.toml` the command. The
    // metadata block must overlay that inline base, not the file task, or
    // the base below it is dropped. The command also claims `hello.sh`,
    // since `[tasks.hello]` names that script.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![
            Task {
                name: "hello".to_string(),
                description: "from local".to_string(),
                ..Default::default()
            },
            Task {
                name: "hello".to_string(),
                run: vec![RunEntry::Script("echo inline".to_string())],
                ..Default::default()
            },
        ],
    );

    let inline = tasks.iter().find(|t| t.name == "hello").unwrap();
    assert_eq!(inline.description, "from local");
    assert_eq!(
        inline.run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
    assert!(
        !tasks.iter().any(|t| t.name == "hello.sh"),
        "the command claims the script its name reaches"
    );
}

#[test]
fn test_stripped_name_overlay_matches_the_block_name_against_the_stem_only() {
    // "my.app" is a task name that happens to contain a dot, not `my` with
    // an extension, so it must not reach `my.sh`.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("my.sh")],
        vec![Task {
            name: "my.app".to_string(),
            description: "unrelated".to_string(),
            ..Default::default()
        }],
    );

    let names = tasks.iter().map(|t| t.name.as_str()).sorted().collect_vec();
    assert_eq!(names, vec!["my.app", "my.sh"]);
}

#[test]
fn test_dependency_group_is_the_base_when_no_command_shares_its_name() {
    // Nothing below contributes a command, so the group is the base the
    // metadata-only block above it overlays. It used to be dropped, leaving
    // the name a task with no executable content.
    let tasks = merge_file_and_config_tasks(
        vec![],
        vec![
            Task {
                name: "hello".to_string(),
                description: "from local".to_string(),
                ..Default::default()
            },
            Task {
                name: "hello".to_string(),
                depends: vec!["lint".to_string().into()],
                ..Default::default()
            },
        ],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].description, "from local");
    assert_eq!(
        tasks[0]
            .depends
            .iter()
            .map(|d| d.task.as_str())
            .collect_vec(),
        vec!["lint"]
    );
}

#[test]
fn test_dependency_group_stays_an_overlay_on_a_lower_precedence_command() {
    // The documented inline layering rule: a block with only `depends` on
    // top of a command-bearing block of the same name contributes its
    // dependency to that command rather than replacing it.
    let tasks = merge_file_and_config_tasks(
        vec![],
        vec![
            Task {
                name: "x".to_string(),
                depends: vec!["a".to_string().into()],
                ..Default::default()
            },
            Task {
                name: "x".to_string(),
                run: vec![RunEntry::Script("echo x".to_string())],
                ..Default::default()
            },
        ],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run, vec![RunEntry::Script("echo x".to_string())]);
    assert_eq!(
        tasks[0]
            .depends
            .iter()
            .map(|d| d.task.as_str())
            .collect_vec(),
        vec!["a"]
    );
}

#[test]
fn test_mixed_overlay_spellings_keep_the_higher_precedence_block() {
    // `[tasks.hello]` and `[tasks."hello.sh"]` reach the same file task
    // under different names, so the lower-precedence spelling must neither
    // overwrite the higher one nor survive as a task shadowing the script.
    for (high, low) in [("hello.sh", "hello"), ("hello", "hello.sh")] {
        let tasks = merge_file_and_config_tasks(
            vec![file_task("hello.sh")],
            vec![
                Task {
                    name: high.to_string(),
                    description: "high".to_string(),
                    ..Default::default()
                },
                Task {
                    name: low.to_string(),
                    description: "low".to_string(),
                    ..Default::default()
                },
            ],
        );

        assert_eq!(tasks.len(), 1, "{high} over {low}");
        assert_eq!(tasks[0].name, "hello.sh", "{high} over {low}");
        assert_eq!(tasks[0].description, "high", "{high} over {low}");
    }
}

#[test]
fn test_every_dependency_field_stays_an_overlay_on_a_lower_command() {
    // Guards the split between `metadata_only` and
    // `task_has_executable_content`. Folding them together drops the
    // command here, so each dependency field is checked, not just
    // `depends`.
    for field in ["depends", "depends_post", "wait_for"] {
        let mut overlay = Task {
            name: "x".to_string(),
            ..Default::default()
        };
        let dep = vec!["a".to_string().into()];
        match field {
            "depends" => overlay.depends = dep,
            "depends_post" => overlay.depends_post = dep,
            _ => overlay.wait_for = dep,
        }

        let tasks = merge_file_and_config_tasks(
            vec![],
            vec![
                overlay,
                Task {
                    name: "x".to_string(),
                    run: vec![RunEntry::Script("echo x".to_string())],
                    ..Default::default()
                },
            ],
        );

        assert_eq!(tasks.len(), 1, "{field}");
        assert_eq!(
            tasks[0].run,
            vec![RunEntry::Script("echo x".to_string())],
            "{field} dropped the command"
        );
        let kept = match field {
            "depends" => &tasks[0].depends,
            "depends_post" => &tasks[0].depends_post,
            _ => &tasks[0].wait_for,
        };
        assert_eq!(
            kept.iter().map(|d| d.task.as_str()).collect_vec(),
            vec!["a"],
            "{field} dropped the dependency"
        );
    }
}

#[test]
fn test_wait_for_alone_overlays_the_file_task() {
    // `wait_for` orders tasks something else already scheduled and adds
    // none of its own, so a block carrying only `wait_for` is metadata.
    // Treating it as executable content left it shadowing the script as a
    // task that runs nothing -- the failure this branch exists to remove.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![Task {
            name: "hello".to_string(),
            wait_for: vec!["other".to_string().into()],
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(
        tasks[0]
            .wait_for
            .iter()
            .map(|d| d.task.as_str())
            .collect_vec(),
        vec!["other"]
    );
}

/// The name a block uses must not change what it does: `[tasks.hello]` and
/// `[tasks."hello.sh"]` are two spellings of one script.
fn merge_under_both_spellings(mut block: Task) -> Vec<Task> {
    let mut out = vec![];
    for spelling in ["hello", "hello.sh"] {
        block.name = spelling.to_string();
        let tasks = merge_file_and_config_tasks(vec![file_task("hello.sh")], vec![block.clone()]);
        assert_eq!(
            tasks.len(),
            1,
            "[tasks.\"{spelling}\"] did not overlay the script"
        );
        assert_eq!(tasks[0].name, "hello.sh", "{spelling}");
        assert_eq!(
            tasks[0].file,
            Some(PathBuf::from("mise-tasks/hello.sh")),
            "{spelling} lost the script"
        );
        out.push(tasks[0].clone());
    }
    out
}

#[test]
fn test_both_spellings_overlay_a_dependency_onto_the_script() {
    for task in merge_under_both_spellings(Task {
        depends: vec!["lint".to_string().into()],
        ..Default::default()
    }) {
        assert_eq!(
            task.depends.iter().map(|d| d.task.as_str()).collect_vec(),
            vec!["lint"]
        );
    }
}

#[test]
fn test_both_spellings_overlay_depends_post_onto_the_script() {
    for task in merge_under_both_spellings(Task {
        depends_post: vec!["post".to_string().into()],
        ..Default::default()
    }) {
        assert_eq!(
            task.depends_post
                .iter()
                .map(|d| d.task.as_str())
                .collect_vec(),
            vec!["post"]
        );
    }
}

#[test]
fn test_both_spellings_overlay_metadata_onto_the_script() {
    for task in merge_under_both_spellings(Task {
        description: "overlaid".to_string(),
        ..Default::default()
    }) {
        assert_eq!(task.description, "overlaid");
    }
}

#[test]
fn test_only_the_highest_precedence_block_reaches_the_script() {
    // A script takes one definition, not an accumulation: lower-precedence
    // blocks contribute nothing, not even additive fields (#11103). Because
    // the two spellings name one script they compete for that single slot,
    // so this holds across a mix of them just as it does for a repeat of
    // one.
    for (high, low) in [
        ("hello", "hello.sh"),
        ("hello.sh", "hello"),
        ("hello", "hello"),
        ("hello.sh", "hello.sh"),
    ] {
        let tasks = merge_file_and_config_tasks(
            vec![file_task("hello.sh")],
            vec![
                Task {
                    name: high.to_string(),
                    description: "high".to_string(),
                    ..Default::default()
                },
                Task {
                    name: low.to_string(),
                    description: "low".to_string(),
                    depends: vec!["lint".to_string().into()],
                    ..Default::default()
                },
            ],
        );

        let label = format!("{high} over {low}");
        assert_eq!(tasks.len(), 1, "{label}");
        assert_eq!(tasks[0].name, "hello.sh", "{label}");
        assert_eq!(tasks[0].description, "high", "{label}");
        assert!(
            tasks[0].depends.is_empty(),
            "{label} let a lower-precedence block contribute"
        );
    }
}

#[test]
fn test_an_inline_command_elsewhere_keeps_the_name_for_itself() {
    // `[tasks.hello] run = ...` makes `hello` a task of its own, so a
    // metadata block of that name layers onto it rather than onto the
    // script -- and the script it names is claimed by that command.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![
            Task {
                name: "hello".to_string(),
                description: "from local".to_string(),
                ..Default::default()
            },
            Task {
                name: "hello".to_string(),
                run: vec![RunEntry::Script("echo inline".to_string())],
                ..Default::default()
            },
        ],
    );

    let inline = tasks.iter().find(|t| t.name == "hello").unwrap();
    assert_eq!(inline.description, "from local");
    assert_eq!(
        inline.run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
    assert!(
        !tasks.iter().any(|t| t.name == "hello.sh"),
        "the command claims the script its name reaches"
    );
}

#[test]
fn test_stripped_name_overlay_keeps_the_monorepo_path_prefix() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("//projects/my.app:build.sh")],
        vec![Task {
            name: "//projects/my.app:build".to_string(),
            description: "overlaid".to_string(),
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "//projects/my.app:build.sh");
    assert_eq!(tasks[0].description, "overlaid");
}

#[test]
fn test_inline_command_replaces_a_matching_file_task() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![inline_task("hello.sh", "echo inline")],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(
        tasks[0].run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
    assert_eq!(tasks[0].file, None);
}

#[test]
fn test_inline_file_key_replaces_a_matching_file_task() {
    let redirected = Task {
        file: Some(PathBuf::from("scripts/other.sh")),
        ..inline_overlay("hello.sh")
    };

    let tasks = merge_file_and_config_tasks(vec![file_task("hello.sh")], vec![redirected]);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].file, Some(PathBuf::from("scripts/other.sh")));
}

/// A script is in the running because some config's `task_config.includes`
/// named its directory, so a block from a config below that one decorates
/// the script instead of taking it over.
#[test]
fn test_a_lower_precedence_command_still_only_overlays_a_file_task() {
    let script = Task {
        config_precedence: 0,
        ..file_task("hello.sh")
    };
    let block = Task {
        config_precedence: 1,
        description: "from a lower config".to_string(),
        ..inline_task("hello.sh", "echo inline")
    };

    let tasks = merge_file_and_config_tasks(vec![script], vec![block]);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(tasks[0].description, "from a lower config");
}

/// A command under the stem claims the scripts that stem names, so the two
/// spellings do the same thing. `mise tasks ls` shows the stem and
/// `mise run` takes it, so a script left beside the command would be
/// shadowed by exact-name matching anyway (#10393).
#[test]
fn test_a_command_under_the_stem_claims_the_scripts_it_names() {
    use crate::task::GetMatchingExt;

    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![inline_task("hello", "echo inline")],
    )
    .into_iter()
    .map(|task| (task.name.clone(), task))
    .collect::<BTreeMap<_, _>>();

    assert_eq!(tasks.keys().collect_vec(), vec!["hello"]);

    let matches = tasks.get_matching("hello").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].run, vec![RunEntry::Script("echo inline".into())]);
}

/// A stem names every script sharing it, and a command may have claimed
/// only some. A block written with that stem still configures the rest, as
/// well as the task the claimed one became.
#[test]
fn test_a_stem_block_still_reaches_the_siblings_a_command_left() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh"), file_task("hello.js")],
        vec![
            Task {
                description: "stem metadata".to_string(),
                config_precedence: 0,
                ..inline_overlay("hello")
            },
            Task {
                config_precedence: 1,
                ..inline_task("hello.sh", "echo inline")
            },
        ],
    )
    .into_iter()
    .map(|task| (task.name.clone(), task))
    .collect::<BTreeMap<_, _>>();

    assert_eq!(tasks.keys().collect_vec(), vec!["hello.js", "hello.sh"]);
    assert_eq!(
        tasks["hello.sh"].description, "stem metadata",
        "the claimant should have the stem block's metadata"
    );
    assert_eq!(
        tasks["hello.js"].description, "stem metadata",
        "the sibling the command left should have it too"
    );
    assert_eq!(
        tasks["hello.js"].file,
        Some(PathBuf::from("mise-tasks/hello.js"))
    );
}

/// A command that loses the slot claims nothing. Letting it claim a script
/// the winner's name never reached would take that script away and leave
/// nothing running it, since the block itself is then dropped.
#[test]
fn test_a_command_that_loses_the_slot_leaves_sibling_scripts_alone() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh"), file_task("hello.js")],
        vec![
            Task {
                config_precedence: 0,
                ..inline_task("hello.sh", "echo exact")
            },
            Task {
                config_precedence: 1,
                ..inline_task("hello", "echo stem")
            },
        ],
    );

    assert_eq!(
        tasks.iter().map(|t| t.name.as_str()).sorted().collect_vec(),
        vec!["hello.js", "hello.sh"],
        "the sibling the winning name never reached must survive"
    );
    let claimed = tasks.iter().find(|t| t.name == "hello.sh").unwrap();
    assert_eq!(
        claimed.run,
        vec![RunEntry::Script("echo exact".to_string())]
    );
    let sibling = tasks.iter().find(|t| t.name == "hello.js").unwrap();
    assert_eq!(sibling.file, Some(PathBuf::from("mise-tasks/hello.js")));
}

/// A command that cannot outrank the scripts its stem reaches decorates
/// them, exactly as one written with a script's full name does. Left as a
/// task of its own it would shadow them under `mise run <stem>`, which is
/// the takeover the precedence rule just refused.
#[test]
fn test_a_refused_stem_command_decorates_instead_of_shadowing() {
    let script = Task {
        config_precedence: 0,
        ..file_task("hello.sh")
    };
    let block = Task {
        config_precedence: 1,
        description: "from a lower config".to_string(),
        ..inline_task("hello", "echo inline")
    };

    let tasks = merge_file_and_config_tasks(vec![script], vec![block]);

    assert_eq!(tasks.len(), 1, "the command stood up a task of its own");
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(tasks[0].description, "from a lower config");
}

/// Two spellings of one script are one definition, so a second command
/// under the other spelling loses the slot rather than standing up a task
/// beside the one that claimed the script (#11103).
#[test]
fn test_a_second_command_under_the_other_spelling_loses_the_slot() {
    for (high, low) in [("hello", "hello.sh"), ("hello.sh", "hello")] {
        let tasks = merge_file_and_config_tasks(
            vec![file_task("hello.sh")],
            vec![
                Task {
                    config_precedence: 0,
                    ..inline_task(high, "echo high")
                },
                Task {
                    config_precedence: 1,
                    ..inline_task(low, "echo low")
                },
            ],
        );

        assert_eq!(tasks.len(), 1, "[tasks.{low}] stood up a task of its own");
        assert_eq!(
            tasks[0].run,
            vec![RunEntry::Script("echo high".to_string())],
            "[tasks.{high}] should have kept the slot"
        );
    }
}

/// The stem can name more than one script, and the command speaks for all
/// of them. The full name stays the narrower claim.
#[test]
fn test_a_command_under_the_stem_claims_every_script_sharing_it() {
    let scripts = || vec![file_task("hello.sh"), file_task("hello.js")];

    let under_stem =
        merge_file_and_config_tasks(scripts(), vec![inline_task("hello", "echo inline")]);
    assert_eq!(
        under_stem.iter().map(|t| t.name.as_str()).collect_vec(),
        vec!["hello"],
        "the stem claims both scripts"
    );

    let under_full_name =
        merge_file_and_config_tasks(scripts(), vec![inline_task("hello.sh", "echo inline")]);
    assert_eq!(
        under_full_name
            .iter()
            .map(|t| t.name.as_str())
            .sorted()
            .collect_vec(),
        vec!["hello.js", "hello.sh"],
        "the full name claims only the script it spells"
    );
}

/// On Windows a `.ps1` paired with a POSIX sibling is renamed to the bare
/// stem, so the block that replaces it is the one spelled with that stem.
#[test]
fn test_inline_command_replaces_a_renamed_windows_file_task() {
    let file_tasks = prefer_windows_file_task_siblings_inner(vec![
        file_task("hello.sh"),
        file_task("hello.ps1"),
    ]);

    let tasks = merge_file_and_config_tasks(file_tasks, vec![inline_task("hello", "echo inline")]);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello");
    assert_eq!(
        tasks[0].run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_keeps_exact_stem_for_matching() {
    use crate::task::GetMatchingExt;

    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            ..Default::default()
        },
        Task {
            name: "hello.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.ps1"),
            ..Default::default()
        },
        Task {
            name: "hello.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.sh"),
            ..Default::default()
        },
    ];
    let tasks = prefer_windows_file_task_siblings_inner(file_tasks)
        .into_iter()
        .map(|task| (task.name.clone(), task))
        .collect::<BTreeMap<_, _>>();

    let matches = tasks.get_matching("hello").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0].config_source,
        PathBuf::from("mise-tasks/hello.ps1")
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_keeps_ambiguous_windows_siblings() {
    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            ..Default::default()
        },
        Task {
            name: "hello.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.ps1"),
            ..Default::default()
        },
        Task {
            name: "hello.cmd".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.cmd"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);
    let task_names = tasks.iter().map(|task| task.name.as_str()).collect_vec();
    let task_sources = tasks
        .iter()
        .map(|task| task.config_source.as_path())
        .collect_vec();

    assert_eq!(task_names, vec!["hello", "hello.ps1", "hello.cmd"]);
    assert_eq!(
        task_sources,
        vec![
            Path::new("mise-tasks/hello"),
            Path::new("mise-tasks/hello.ps1"),
            Path::new("mise-tasks/hello.cmd"),
        ]
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_scopes_to_source_family() {
    let file_tasks = vec![
        Task {
            name: "build".to_string(),
            config_source: PathBuf::from("included-tasks/build"),
            ..Default::default()
        },
        Task {
            name: "build.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);
    let task_names = tasks.iter().map(|task| task.name.as_str()).collect_vec();
    let task_sources = tasks
        .iter()
        .map(|task| task.config_source.as_path())
        .collect_vec();

    assert_eq!(task_names, vec!["build", "build.ps1"]);
    assert_eq!(
        task_sources,
        vec![
            Path::new("included-tasks/build"),
            Path::new("mise-tasks/build.ps1"),
        ]
    );
}

/// The case this function exists for.
///
/// `name_from_path` keeps the extension, so these arrive as `build.sh` and `build.ps1`; both
/// reduce to `build` once the extension is stripped, which is why they collide.
#[test]
fn test_prefer_windows_file_task_siblings_takes_over_a_posix_extension() {
    let file_tasks = vec![
        Task {
            name: "build.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.sh"),
            ..Default::default()
        },
        Task {
            name: "build.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "build");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/build.ps1")
    );
}

/// A dot inside the task name is not the extension.
///
/// `build.release.sh` is named `build.release.sh`, and `strip_task_extension` takes off only
/// the last extension — so the pair keys as `build.release` and the survivor is renamed to
/// `build.release`, not to `build`. Getting that wrong would leave `mise run build.release`
/// with nothing to resolve.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_a_dotted_task_name() {
    let file_tasks = vec![
        Task {
            name: "build.release.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.release.sh"),
            ..Default::default()
        },
        Task {
            name: "build.release.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.release.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "build.release");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/build.release.ps1")
    );
}

/// A control for the test above: taking over requires something to take over *from*. A `.sh`
/// with no Windows sibling is the common shape on a project that never had a Windows script,
/// and it has to keep working — dropping it would break every such project on Windows.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_a_lone_posix_extension() {
    let file_tasks = vec![Task {
        name: "build.sh".to_string(),
        config_source: PathBuf::from("mise-tasks/build.sh"),
        ..Default::default()
    }];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    // Name untouched as well as kept: renaming it to `build` here would invent a task the
    // POSIX-only project never had.
    assert_eq!(tasks[0].name, "build.sh");
    assert_eq!(tasks[0].config_source, PathBuf::from("mise-tasks/build.sh"));
}

/// The other control: two POSIX files are not a platform pair, so neither is Windows' to
/// prefer. Widening the POSIX side must not turn "same stem" alone into a reason to delete.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_two_posix_files() {
    let file_tasks = vec![
        Task {
            name: "build".to_string(),
            config_source: PathBuf::from("mise-tasks/build"),
            ..Default::default()
        },
        Task {
            name: "build.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.sh"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 2);
}

/// Ambiguity is unchanged by the widening: with two Windows siblings there is no basis for
/// choosing, so the `.sh` survives alongside them rather than being deleted for nothing.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_posix_when_windows_is_ambiguous() {
    let file_tasks = vec![
        Task {
            name: "build.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.sh"),
            ..Default::default()
        },
        Task {
            name: "build.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.ps1"),
            ..Default::default()
        },
        Task {
            name: "build.cmd".to_string(),
            config_source: PathBuf::from("mise-tasks/build.cmd"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 3);
    // Names untouched too: nothing was chosen, so nothing should have been renamed.
    assert_eq!(
        tasks.iter().map(|task| task.name.as_str()).collect_vec(),
        vec!["build.sh", "build.ps1", "build.cmd"]
    );
}
