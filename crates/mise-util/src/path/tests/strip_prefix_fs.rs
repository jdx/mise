use super::*;

#[cfg(unix)]
#[test]
fn strips_a_prefix_as_written() {
    let rest = strip_prefix_fs(Path::new("/home/u/alt/.zshrc"), Path::new("/home/u/alt"));
    assert_eq!(rest, Some(PathBuf::from(".zshrc")));
    assert_eq!(
        strip_prefix_fs(Path::new("/home/u/alt"), Path::new("/home/u/alt/")),
        Some(PathBuf::new())
    );
    // a sibling that only shares the leading characters is outside
    assert_eq!(
        strip_prefix_fs(Path::new("/home/u/alt2/x"), Path::new("/home/u/alt")),
        None
    );
}

#[cfg(unix)]
#[test]
fn case_matters_off_windows() {
    assert_eq!(
        strip_prefix_fs(Path::new("/home/U/x"), Path::new("/home/u")),
        None
    );
}

#[cfg(windows)]
#[test]
fn ignores_case_on_windows() {
    assert_eq!(
        strip_prefix_fs(
            Path::new(r"c:\msys64\home\nate\shell\aliases.sh"),
            Path::new(r"C:\msys64\home\Nate")
        ),
        Some(PathBuf::from(r"shell\aliases.sh"))
    );
}

#[cfg(windows)]
#[test]
fn reads_a_verbatim_disk_path_as_a_plain_one() {
    assert_eq!(
        strip_prefix_fs(
            Path::new(r"\\?\C:\msys64\home\nate\.bashrc"),
            Path::new(r"C:\msys64\home\nate")
        ),
        Some(PathBuf::from(".bashrc"))
    );
}

#[cfg(windows)]
#[test]
fn keeps_unicode_case_mappings_distinct() {
    // the Kelvin sign lowercases to `k`, but Windows keeps the two names apart
    assert_eq!(
        strip_prefix_fs(
            Path::new("C:\\home\\\u{212A}ate\\x"),
            Path::new(r"C:\home\Kate")
        ),
        None
    );
}
