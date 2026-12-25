use super::super::includes::{Include, includes};
use super::*;

/// A directory holding `files`.
fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, contents) in files {
        std::fs::write(dir.path().join(name), contents).unwrap();
    }
    dir
}

/// Renders `input` with the files of `dir` to include and a `who` variable, in
/// Tera 2 or Tera 1. `load_includes` reads the safe-mode setting, which other
/// tests change, so this holds the settings lock.
fn render_in(dir: &Path, input: &str, is_v1: bool) -> Result<String, String> {
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let mut tera = if is_v1 {
        TeraEngine::V1(Box::new(TERA1.clone()))
    } else {
        TeraEngine::V2(Box::new(TERA.clone()))
    };
    let mut context = Context::new();
    context.insert("who", "<Ada>");
    load_includes(&mut tera, input, dir)
        .and_then(|()| tera.render_str(input, &context))
        .map_err(|err| error_chain(&err))
}

fn one(name: &str) -> Include {
    Include {
        names: vec![name.to_string()],
        ignore_missing: false,
    }
}

#[test]
fn includes_render_with_the_context_in_both_engines() {
    let dir = dir_with(&[
        // the template itself never names `who`, and `.html` escapes nothing
        (
            "outer.html",
            "[{% include 'inner.tera' %}|{% include \"inner.tera\" %}]",
        ),
        ("inner.tera", "{{ who }} on {{ os() }}"),
    ]);
    let inner = format!("<Ada> on {}", locked_render("{{ os() }}"));
    for is_v1 in [false, true] {
        assert_eq!(
            render_in(dir.path(), "a {%- include \"outer.html\" -%} b", is_v1),
            Ok(format!("a[{inner}|{inner}]b"))
        );
    }
}

fn locked_render(input: &str) -> String {
    render_str(&mut locked_tera(None), input, &Context::new()).unwrap()
}

#[test]
fn an_include_finds_an_absolute_path() {
    let dir = dir_with(&[("a.tera", "a")]);
    let other = dir_with(&[]);
    let path = dir.path().join("a.tera");
    let input = format!("{{% include '{}' %}}", path.display()).replace('\\', "/");
    for is_v1 in [false, true] {
        assert_eq!(render_in(other.path(), &input, is_v1), Ok("a".into()));
    }
}

#[test]
fn a_loop_of_includes_is_an_error_that_names_the_files() {
    let dir = dir_with(&[
        ("a.tera", "{% include 'b.tera' %}"),
        ("b.tera", "{% if false %}{% include 'a.tera' %}{% endif %}"),
        ("self.tera", "{% include 'self.tera' %}"),
    ]);
    for is_v1 in [false, true] {
        let err = render_in(dir.path(), "{% include 'a.tera' %}", is_v1).unwrap_err();
        assert!(err.contains("a.tera -> b.tera -> a.tera"), "{err}");
        let err = render_in(dir.path(), "{% include 'self.tera' %}", is_v1).unwrap_err();
        assert!(err.contains("self.tera -> self.tera"), "{err}");
    }
}

#[test]
fn a_missing_include_names_its_path_and_the_file_that_includes_it() {
    let dir = dir_with(&[("a.tera", "{% include 'gone.tera' %}")]);
    let gone = dir.path().join("gone.tera").display().to_string();
    for is_v1 in [false, true] {
        let err = render_in(dir.path(), "{% include 'gone.tera' %}", is_v1).unwrap_err();
        assert_eq!(
            err,
            format!("cannot include `gone.tera`: file not found: {gone}")
        );
        let err = render_in(dir.path(), "{% include 'a.tera' %}", is_v1).unwrap_err();
        assert_eq!(
            err,
            format!("cannot include `gone.tera` from `a.tera`: file not found: {gone}")
        );
    }
}

#[test]
fn an_error_in_an_included_file_names_the_file() {
    let dir = dir_with(&[
        ("syntax.tera", "{% if %}"),
        ("undefined.tera", "{{ nothing.here }}"),
    ]);
    for is_v1 in [false, true] {
        for name in ["syntax.tera", "undefined.tera"] {
            let input = format!("{{% include '{name}' %}}");
            let err = render_in(dir.path(), &input, is_v1).unwrap_err();
            assert!(err.contains(name), "{err}");
        }
    }
}

#[test]
fn an_included_file_can_define_components() {
    let dir = dir_with(&[(
        "lib.tera",
        "{% component greet(name) %}hi {{ name }}{% endcomponent %}",
    )]);
    assert_eq!(
        render_in(
            dir.path(),
            "{% include 'lib.tera' %}{{ <greet name={who} /> }}",
            false
        ),
        Ok("hi <Ada>".into())
    );
}

#[test]
fn tera_1_includes_the_first_file_that_exists() {
    let dir = dir_with(&[("a.tera", "a"), ("b.tera", "b")]);
    let render = |input| render_in(dir.path(), input, true);
    assert_eq!(
        render("{% include ['gone.tera', 'b.tera', 'a.tera'] %}"),
        Ok("b".into())
    );
    assert_eq!(
        render("-{% include 'gone.tera' ignore missing %}-"),
        Ok("--".into())
    );
    let err = render("{% include ['gone.tera', 'lost.tera'] %}").unwrap_err();
    assert!(
        err.contains("cannot include `gone.tera`, `lost.tera`"),
        "{err}"
    );
}

#[test]
fn only_include_tags_are_loaded() {
    let input = "{# {% include 'comment' %} #}\
        {% raw %}{% include 'raw' %}{% endraw %}\
        {{ \"{% include 'string' %}\" }}\
        {% if who == \"%} {% include 'condition' %}\" %}{%- include 'yes' -%}\
        {% else %}{% for i in [1] %}{%\n include\n \"also\" %}{% endfor %}{% endif %}\
        include 'text'";
    for is_v1 in [false, true] {
        assert_eq!(includes(input, is_v1), [one("yes"), one("also")]);
    }
    // Tera 2 alone has escapes, and Tera 1 alone needs its macros searched
    assert_eq!(
        includes(r#"{% include "a\"b\\c" %}"#, false),
        [one("a\"b\\c")]
    );
    // an escape Tera 2 rejects is left for it to report
    let invalid = r#"{% include "a\qb" %}"#;
    assert_eq!(includes(invalid, false), []);
    let err = render_in(Path::new("/"), invalid, false).unwrap_err();
    assert!(err.contains("unexpected escape character"), "{err}");
    assert_eq!(
        includes(
            "{% macro m() %}{% include 'macro' %}{% endmacro %}\
             {% filter upper %}{% include 'filter' %}{% endfilter %}",
            true
        ),
        [one("macro"), one("filter")]
    );
}

#[test]
fn oci_templates_refuse_includes() {
    for tera in [
        TeraEngine::V2(Box::default()),
        TeraEngine::V1(Box::default()),
    ] {
        assert!(refuse_includes_for_oci(&tera, "{# include #}").is_ok());
        let err = refuse_includes_for_oci(&tera, "{% include 'a.tera' %}").unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot include `a.tera`: host file access is disabled for OCI dotfile templates"
        );
    }
}
