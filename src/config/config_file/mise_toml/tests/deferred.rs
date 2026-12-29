//! Keeping the template code a backend renders out of the config-load render.

use super::*;
use test_log::test;

#[test]
fn test_shield_leaves_text_without_an_expression_alone() {
    for input in ["", "1.2.3", "version", "{ version | upper }", "}}version{"] {
        let (out, deferred) = shield_version_expressions(input).unwrap();
        assert_eq!(out, input);
        assert!(deferred.exprs.is_empty(), "{input}");
    }
}

/// A deferred raw block trims the whitespace its `-` markers ask for, as rendering the block
/// does, and its body reaches the backend's render as written.
#[test]
fn test_shielded_raw_block_keeps_whitespace_control() {
    use crate::tera::{TeraEngine, render_str};
    let ctx = tera::Context::new();
    for input in [
        "a \n{%- raw -%}\n {{ version }} \n{%- endraw -%}\n b",
        "a \n{% raw -%}\n {{ version }} \n{%- endraw %}\n b",
        "a \n{%- raw %}\n {{ version }} \n{% endraw -%}\n b",
        "a\n{% raw %} {{ version }} {% endraw %}\nb",
    ] {
        for mut tera in [
            TeraEngine::V1(Box::default()),
            TeraEngine::V2(Box::default()),
        ] {
            let direct = render_str(&mut tera, input, &ctx).unwrap();
            let shielded = render_option_for_backend(shield_raw_blocks(input), |s| {
                Ok(render_str(&mut tera, s, &ctx)?)
            })
            .unwrap();
            assert_eq!(shielded, direct, "{input:?}");
        }
    }
}

#[test]
fn test_shield_ignores_quoted_version() {
    let (out, deferred) =
        shield_version_expressions("{{ vars['version'] }}/{{ version | upper }}").unwrap();
    assert_eq!(deferred.exprs, vec!["{{ version | upper }}"]);
    assert!(out.starts_with("{{ vars['version'] }}/"));

    let (_, deferred) = shield_version_expressions("{{ (`'` ~ version ~ `'`) | upper }}").unwrap();
    assert_eq!(deferred.exprs.len(), 1);
}

/// Text that the config-load render substitutes stays data even when it spells a
/// placeholder of the shape that stands for deferred code.
#[test]
fn test_substituted_text_cannot_forge_a_deferred_placeholder() {
    let input = "{{ env.X }}/{{ version | upper }}";
    let rendered = render_option_for_backend(shield_version_expressions(input), |s| {
        Ok(s.replace("{{ env.X }}", "__mise_deferred_version_expression_0__"))
    })
    .unwrap();
    assert_eq!(
        rendered,
        "__mise_deferred_version_expression_0__/{{ version | upper }}"
    );
}

/// A raw tag inside a string literal or a comment is text, so it is not deferred to the
/// backend's render, while a real block still is.
#[test]
fn test_raw_tags_in_strings_and_comments_are_not_blocks() {
    for input in [
        r#"{{ "{% raw %}{{ version }}{% endraw %}" }}"#,
        "{{ '{% raw %}x{% endraw %}' ~ \"}}\" }}",
        "{% set a = `{% raw %}x{% endraw %}` %}{{ a }}",
        "{# {% raw %}{{ version }}{% endraw %} #}",
    ] {
        let (out, deferred) = shield_raw_blocks(input).unwrap();
        assert_eq!(out, input);
        assert!(deferred.exprs.is_empty(), "{input}");
    }
    let input = r#"{{ "}}" }}{% raw %}{{ version }}{% endraw %}"#;
    let (out, deferred) = shield_raw_blocks(input).unwrap();
    assert_eq!(deferred.exprs, vec!["{{ version }}"]);
    assert!(out.starts_with(r#"{{ "}}" }}{% raw %}"#), "{out}");
    // Tera 2 reads `\"` as a quote inside the string, which still closes after it
    let input = r#"{{ "\"" }}{% raw %}{{ version }}{% endraw %}"#;
    let (_, deferred) = shield_raw_blocks(input).unwrap();
    assert_eq!(deferred.exprs, vec!["{{ version }}"]);
}

/// A substituted value that ends in `{` stays data next to the deferred code put back after
/// it, instead of joining that code's `{{` into an opener.
#[test]
fn test_trailing_brace_stays_apart_from_deferred_code() {
    use crate::tera::{TeraEngine, render_str};
    let mut ctx = tera::Context::new();
    ctx.insert("x", "a{");
    let mut backend_ctx = tera::Context::new();
    backend_ctx.insert("version", "1.2.3");
    type Shield = fn(&str) -> jdx_err::Result<(String, Deferred)>;
    for (input, shield, expected) in [
        (
            "{{ x }}{{ version | replace(from='.', to='_') }}",
            shield_version_expressions as Shield,
            "a{1_2_3",
        ),
        (
            "{{ x }}{% raw %}{{ version }}{% endraw %}",
            shield_raw_blocks,
            "a{1.2.3",
        ),
    ] {
        for mut tera in [
            TeraEngine::V1(Box::default()),
            TeraEngine::V2(Box::default()),
        ] {
            let option =
                render_option_for_backend(shield(input), |s| Ok(render_str(&mut tera, s, &ctx)?))
                    .unwrap();
            assert_eq!(
                render_str(&mut tera, &option, &backend_ctx).unwrap(),
                expected,
                "{option}"
            );
        }
    }
}

/// Each tag is read once, whatever follows it: a block after many ordinary tags is still
/// found, and raw tags that no `{% endraw %}` closes leave no block.
#[test]
fn test_raw_blocks_after_many_tags() {
    let tags = "{% if true %}x{% endif %}".repeat(2000);
    let input = format!("{tags}{{% raw %}}{{{{ version }}}}{{% endraw %}}");
    let (_, deferred) = shield_raw_blocks(&input).unwrap();
    assert_eq!(deferred.exprs, vec!["{{ version }}"]);
    let input = format!("{}{tags}", "{% raw %}".repeat(2000));
    let (out, deferred) = shield_raw_blocks(&input).unwrap();
    assert!(deferred.exprs.is_empty());
    assert_eq!(out, input);
}

/// Every block of an option that has many goes back in its place as the code it was.
#[test]
fn test_many_raw_blocks_are_put_back() {
    use crate::tera::{TeraEngine, render_str};
    let input: String = (0..3000)
        .map(|i| format!("{i}:{{% raw %}}{{{{ version }}}}{{% endraw %}};"))
        .collect();
    let mut tera = TeraEngine::V2(Box::default());
    let option = render_option_for_backend(shield_raw_blocks(&input), |s| {
        Ok(render_str(&mut tera, s, &tera::Context::new())?)
    })
    .unwrap();
    let expected: String = (0..3000)
        .map(|i| format!("{i}:{{{{ version }}}};"))
        .collect();
    assert_eq!(option, expected);
}

/// A section that acts on its body acts on a raw block in it that holds only text. A raw
/// block or a version expression in one that holds code for the backend is an error, since
/// the section would act on the marker that stands for that code and not on the code.
#[test]
fn test_raw_blocks_and_version_expressions_in_sections() {
    use crate::tera::{TeraEngine, render_str};
    let ctx = tera::Context::new();
    for (input, expected) in [
        (
            "{% filter lower %}{% raw %}RELEASE{% endraw %}{% endfilter %}",
            "release",
        ),
        (
            "{% filter upper %}a{% raw %}b{% endraw %}{% endfilter %}/{% raw %}{{ version }}{% endraw %}",
            "AB/{{ version }}",
        ),
    ] {
        for mut tera in [
            TeraEngine::V1(Box::default()),
            TeraEngine::V2(Box::default()),
        ] {
            let option = render_option_for_backend(shield_version_expressions(input), |s| {
                Ok(render_str(&mut tera, s, &ctx)?)
            })
            .unwrap();
            assert_eq!(option, expected, "{input}");
        }
    }
    for input in [
        "{% filter upper %}{% raw %}rel{{ version }}{% endraw %}{% endfilter %}",
        "{% filter lower %}x{% filter upper %}{% endfilter %}{% raw %}{{ version }}{% endraw %}{% endfilter %}",
        "{% set body %}{% raw %}{{ version }}{% endraw %}{% endset %}{{ body | upper }}",
        "{% macro m() %}{% raw %}{{ version }}{% endraw %}{% endmacro %}",
        "{% filter upper %}{{ version | replace(from='.', to='_') }}{% endfilter %}",
        "{% filter upper %}{% raw %}{{ version }}{% endraw %}",
    ] {
        let err = shield_version_expressions(input).unwrap_err().to_string();
        assert!(err.contains("is inside a `{% filter %}`"), "{input}: {err}");
    }
    // a `set` statement is no section, and neither is a filter in a string or a comment
    for input in [
        "{% set x = 1 %}{% raw %}{{ version }}{% endraw %}",
        "{{ '{% filter upper %}' }}{% raw %}{{ version }}{% endraw %}",
        "{# {% filter upper %} #}{% raw %}{{ version }}{% endraw %}",
    ] {
        let (_, deferred) = shield_version_expressions(input).unwrap();
        assert_eq!(deferred.exprs, vec!["{{ version }}"], "{input}");
    }
}

/// An expression in a comment is text, in a section too: Tera drops the comment, so the
/// option renders as the section makes it.
#[test]
fn test_a_comment_in_a_section_is_no_expression() {
    use crate::tera::{TeraEngine, render_str};
    let input = "{% filter lower %}RELEASE{# {{ version | upper }} #}{% endfilter %}";
    for mut tera in [
        TeraEngine::V1(Box::default()),
        TeraEngine::V2(Box::default()),
    ] {
        let option = render_option_for_backend(shield_version_expressions(input), |s| {
            Ok(render_str(&mut tera, s, &tera::Context::new())?)
        })
        .unwrap();
        assert_eq!(option, "release");
    }
}

/// A bare `{{ version }}` renders to the placeholder. A section that changes it is an error,
/// one that leaves it as it is keeps it for the backend, and a local `version` is a value.
#[test]
fn test_a_section_that_changes_the_version_placeholder_is_an_error() {
    use crate::tera::{TeraEngine, render_str};
    let mut ctx = tera::Context::new();
    ctx.insert("version", &crate::tera::mark_deferred("{{ version }}"));
    for mut tera in [
        TeraEngine::V1(Box::default()),
        TeraEngine::V2(Box::default()),
    ] {
        let mut render = |input: &str| {
            render_option_for_backend(shield_version_expressions(input), |s| {
                Ok(render_str(&mut tera, s, &ctx)?)
            })
        };
        let err = render("{% filter upper %}{{ version }}{% endfilter %}")
            .unwrap_err()
            .to_string();
        assert!(err.contains("a filter or section changed code"), "{err}");
        assert!(!err.contains("VERSION"), "{err}");
        assert_eq!(
            render("{% filter lower %}v{{ version }}{% endfilter %}").unwrap(),
            "v{{ version }}"
        );
        assert_eq!(
            render("{% set version = 'x' %}{% filter upper %}{{ version }}{% endfilter %}")
                .unwrap(),
            "X"
        );
    }
}

/// Whether a block or an expression is in a section is found in the same single pass, so
/// an option with many sections costs no more than its length.
#[test]
fn test_many_sections_are_scanned_once() {
    let input = "{% filter upper %}{% raw %}a{% endraw %}{{ 'b' }}{% endfilter %}".repeat(20000);
    let scan = scan_template(&input);
    assert_eq!(scan.blocks.len(), 20000);
    assert!(scan.blocks.iter().all(|(_, _, in_section)| *in_section));
    assert_eq!(scan.exprs.len(), 20000);
    assert!(scan.exprs.iter().all(|(_, in_section)| *in_section));
    let scan = scan_template("{% filter upper %}{% endfilter %}{{ version | x }}");
    assert_eq!(scan.exprs, vec![(33..50, false)]);
}

/// A raw block whose body ends in `{` cannot join substituted text after it into code: the
/// backend's render prints both as the text they were.
#[test]
fn test_raw_block_ending_in_brace_keeps_substituted_text_data() {
    use crate::tera::{TeraEngine, render_str};
    for data in ["{ version }}", "% if true %}x{% endif %}", "# c #}"] {
        let mut ctx = tera::Context::new();
        ctx.insert("env", &HashMap::from([("D", data)]));
        let mut backend_ctx = tera::Context::new();
        backend_ctx.insert("version", "1.0.0");
        for input in [
            "{% raw %}{{% endraw %}{{ env.D }}",
            "{% raw %}a{% endraw %}{% raw %}{{% endraw %}{{ env.D }}",
        ] {
            for (mut tera, mut backend) in [
                (
                    TeraEngine::V1(Box::default()),
                    TeraEngine::V1(Box::default()),
                ),
                (
                    TeraEngine::V2(Box::default()),
                    TeraEngine::V2(Box::default()),
                ),
            ] {
                let option = render_option_for_backend(shield_raw_blocks(input), |s| {
                    Ok(render_str(&mut tera, s, &ctx)?)
                })
                .unwrap();
                let rendered = render_str(&mut backend, &option, &backend_ctx).unwrap();
                let prefix = if input.contains("a{% endraw %}") {
                    "a"
                } else {
                    ""
                };
                assert_eq!(rendered, format!("{prefix}{{{data}"), "{input:?} {data:?}");
            }
        }
    }
}
