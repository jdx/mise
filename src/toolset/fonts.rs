//! Where the Fontconfig of nixpkgs finds the fonts of macOS.
//!
//! It reads the file in `FONTCONFIG_FILE`, then `fonts.conf` in `FONTCONFIG_PATH`, then
//! [SYSTEM]. A Mac has no such file, and then it only knows the DejaVu font of nixpkgs. So
//! ImageMagick, FFmpeg, Inkscape and others don't find one font of the Mac. mise writes a
//! configuration of its own ([NIX_FONTS]) and names it while a tool or a flake shell with that
//! library is active.
//!
//! Every program with Fontconfig reads the variable, also one from Homebrew. So it is only set
//! where a package brings the library, and never over a choice of the user.
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::certificates::{Fallback, Variable};
use crate::env_diff::EnvMap;
use mise_util::env::{FONTCONFIG_FILE, FONTCONFIG_PATH, NIX_FONTS, is_own_fonts};

/// The variables with which the user chooses the configuration.
pub(crate) const CHOSEN_BY: [&str; 2] = [FONTCONFIG_FILE, FONTCONFIG_PATH];

/// The configuration of the machine, for example from nix-darwin.
const SYSTEM: &str = "/etc/fonts/fonts.conf";

static FONTS: Variable = Variable {
    name: FONTCONFIG_FILE,
    chosen_by: &CHOSEN_BY,
    is_own: is_own_fonts,
    // From a mise around this one, see [pass_on]. The file can be gone since.
    keep: |_| needs_file().then(own_file).flatten(),
};

/// `packages`: those of the active tools and shell. They are only asked for if needed. What
/// the user or the project chose is known later, and then the file isn't named.
pub(super) fn fallback(packages: impl Iterator<Item = PathBuf>) -> Fallback {
    let file = || {
        if !needs_file() {
            return None;
        }
        let found = Found::among(packages)?;
        match provide(&NIX_FONTS, &found) {
            Ok(()) => NIX_FONTS.to_str(),
            Err(err) => {
                debug!("cannot write {}: {err}", NIX_FONTS.display());
                None
            }
        }
    };
    Fallback::of(&FONTS, file())
}

/// Whether Fontconfig finds no configuration here.
pub(crate) fn needs_file() -> bool {
    cfg!(target_os = "macos") && !Path::new(SYSTEM).exists()
}

/// Whether [NIX_FONTS] is there, for what depends on it.
pub(crate) fn has_file() -> bool {
    cfg!(target_os = "macos") && NIX_FONTS.is_file()
}

pub(super) fn inherited_from_mise(key: &str) -> bool {
    key == FONTCONFIG_FILE && FONTS.is_inherited_from_mise()
}

/// [NIX_FONTS], if it is there.
fn own_file() -> Option<&'static str> {
    NIX_FONTS.to_str().filter(|_| has_file())
}

/// Puts mise's value into `baseline`, the environment that a mise in the child starts from.
/// That one can't compose an explicit flake shell again and keeps its programs, so it has to
/// keep the fonts too. `packages`: those of that shell alone, since that mise takes back what
/// the tools around it brought.
pub(super) fn pass_on(packages: impl Iterator<Item = PathBuf>, baseline: &mut EnvMap) {
    if let Some(file) = NIX_FONTS.to_str()
        && Found::among(packages).is_some()
    {
        baseline.insert(FONTCONFIG_FILE.into(), file.into());
    }
}

const FONT: &str = "DejaVuSans.ttf";
/// Much more than that font.
const MAX_FONT: u64 = 8 << 20;

/// Fontconfig is among the packages.
#[derive(Debug, PartialEq)]
struct Found {
    /// nixpkgs' own font, which Fontconfig falls back to.
    font: Option<PathBuf>,
}

impl Found {
    /// Goes by the names of the packages alone, which jdix keeps, because this runs for a
    /// prompt too.
    fn among(packages: impl Iterator<Item = PathBuf>) -> Option<Self> {
        let (mut has_library, mut font) = (false, None);
        for package in packages {
            let Some(name) = package.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if is_package(name, "fontconfig") {
                has_library = true;
            } else if font.is_none() && is_package(name, "dejavu-fonts-minimal") {
                font = Some(package.join("share/fonts/truetype").join(FONT));
            }
            if has_library && font.is_some() {
                break;
            }
        }
        has_library.then_some(Self { font })
    }
}

/// Whether `name` is a version of `package`, after jdix's own digits.
fn is_package(name: &str, package: &str) -> bool {
    name.split_once('-')
        .and_then(|(_, name)| name.strip_prefix(package)?.strip_prefix('-'))
        .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
}

/// Has the configuration at `file`, and beside it the font. Both stay when the packages go, so
/// that a program that runs keeps them. It reads them at any time, so each is always complete.
fn provide(file: &Path, found: &Found) -> io::Result<()> {
    let dir = file.parent().ok_or(io::ErrorKind::NotFound)?;
    let font = dir.join(FONT);
    if let Some(source) = &found.font
        && !font.exists()
    {
        fs::create_dir_all(dir)?;
        let mut bytes = Vec::new();
        // Programs work without it.
        let read = fs::File::open(source).and_then(|f| f.take(MAX_FONT).read_to_end(&mut bytes));
        if read.is_ok() {
            write(&font, &bytes)?;
        }
    }
    let text = configuration(dir);
    if fs::read_to_string(file).is_ok_and(|now| now == text) {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    write(file, text.as_bytes())
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::NotFound)?;
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(bytes)?;
    // Other users of the Mac may run the programs too.
    #[cfg(unix)]
    pending
        .as_file()
        .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    pending.persist(path)?;
    Ok(())
}

/// Fontconfig appends names to those that a program asks for, and the user's rules come before
/// mise's fonts for `sans-serif` and the like. So a rule for `sans` and one for `sans-serif` both
/// apply to a program that asks for `sans`.
fn configuration(dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    let dir = dir
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut text = format!(
        r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<!-- Written by mise, for programs from nixpkgs. Changes are lost. Put yours into
     ~/.config/fontconfig/fonts.conf. -->
<fontconfig>
  <dir>/System/Library/Fonts</dir>
  <dir>/Library/Fonts</dir>
  <dir>~/Library/Fonts</dir>
  <dir prefix="xdg">fonts</dir>
  <dir>{dir}</dir>
  <cachedir prefix="xdg">fontconfig</cachedir>
  <selectfont>
    <rejectfont><glob>/System/Library/Fonts/LastResort.otf</glob></rejectfont>
  </selectfont>
"#
    );
    for (name, generic) in [
        ("mono", "monospace"),
        ("sans", "sans-serif"),
        ("sans serif", "sans-serif"),
        ("system ui", "system-ui"),
    ] {
        text += &format!(
            r#"  <match target="pattern">
    <test name="family" qual="any"><string>{name}</string></test>
    <edit name="family" mode="append" binding="same"><string>{generic}</string></edit>
  </match>
"#
        );
    }
    text += r#"  <match target="pattern">
    <test name="family" qual="all" compare="not_eq"><string>sans-serif</string></test>
    <test name="family" qual="all" compare="not_eq"><string>serif</string></test>
    <test name="family" qual="all" compare="not_eq"><string>monospace</string></test>
    <edit name="family" mode="append_last"><string>sans-serif</string></edit>
  </match>
  <include ignore_missing="yes" prefix="xdg">fontconfig/conf.d</include>
  <include ignore_missing="yes" prefix="xdg">fontconfig/fonts.conf</include>
  <alias binding="same">
    <family>emoji</family>
    <prefer><family>Apple Color Emoji</family></prefer>
  </alias>
"#;
    for (generic, fonts) in [
        ("sans-serif", ["Helvetica", "DejaVu Sans"]),
        ("system-ui", ["Helvetica", "DejaVu Sans"]),
        ("serif", ["Times New Roman", "Times"]),
        ("monospace", ["Menlo", "Courier"]),
    ] {
        let fonts = fonts
            .map(|font| format!("<family>{font}</family>"))
            .concat();
        text += &format!(
            "  <alias>\n    <family>{generic}</family>\n    <prefer>{fonts}</prefer>\n  </alias>\n"
        );
    }
    text + "</fontconfig>\n"
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn among(names: &[&str]) -> Option<Option<PathBuf>> {
        let packages = names.iter().map(|name| Path::new("/r").join(name));
        Found::among(packages).map(|found| found.font)
    }

    #[test]
    fn only_a_package_of_fontconfig_needs_the_file() {
        let font =
            PathBuf::from("/r/L-dejavu-fonts-minimal-2.37/share/fonts/truetype/DejaVuSans.ttf");
        let dejavu = "L-dejavu-fonts-minimal-2.37";
        assert_eq!(among(&["C-fontconfig-2.18.3-lib"]), Some(None));
        for names in [
            [dejavu, "ABCDEFGHIJ-fontconfig-2.18.3-lib"],
            ["C-fontconfig-2.18.3", dejavu],
        ] {
            assert_eq!(among(&names), Some(Some(font.clone())));
        }
        for names in [
            &[][..],
            &[dejavu],
            &[
                "C-fontconfig-penultimate-1",
                "D-python3.14-fontconfig-1",
                "fontconfig-2.18.3",
            ],
        ] {
            assert_eq!(among(names), None, "{names:?}");
        }
    }

    #[test]
    fn a_mise_in_an_explicit_shell_keeps_the_fonts_that_the_shell_needs() {
        let after = |package: &str| {
            let mut baseline = EnvMap::new();
            pass_on([Path::new("/r").join(package)].into_iter(), &mut baseline);
            baseline
        };
        let file = NIX_FONTS.to_str().unwrap();
        assert_eq!(after("C-fontconfig-2.18.3-lib")[FONTCONFIG_FILE], file);
        // Only a tool around it brought the library.
        assert_eq!(after("C-hello-2.12"), EnvMap::new());
        // The value is mise's own there, not a choice, and stays while the file does.
        assert!(is_own_fonts(OsStr::new(file)));
        let kept = needs_file() && has_file();
        assert_eq!((FONTS.keep)(file), kept.then_some(file));
    }

    #[test]
    fn the_configuration_and_the_font_outlive_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let (package, file) = (dir.path().join("p"), dir.path().join("a & <b>/fonts.conf"));
        let font = package.join(FONT);
        fs::create_dir(&package).unwrap();
        fs::write(&font, "font").unwrap();
        let found = Found { font: Some(font) };
        provide(&file, &found).unwrap();
        fs::remove_dir_all(&package).unwrap();
        // The font that is there stays, and a changed file is written again.
        let kept = file.with_file_name(FONT);
        for text in ["", "changed"] {
            fs::write(&file, text).unwrap();
            provide(&file, &found).unwrap();
            let text = fs::read_to_string(&file).unwrap();
            assert!(text.contains("/a &amp; &lt;b&gt;</dir>"), "{text}");
            assert!(text.ends_with("</fontconfig>\n"));
            assert_eq!(fs::read_to_string(&kept).unwrap(), "font");
        }
        // Without the font, the fonts of the Mac are still found.
        fs::remove_file(&kept).unwrap();
        fs::remove_file(&file).unwrap();
        provide(&file, &found).unwrap();
        assert!(file.is_file() && !kept.exists());
        let entries = fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn the_users_rules_come_before_the_fonts_of_mise() {
        let text = configuration(Path::new("/d"));
        let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("no {part}"));
        let user = at("fontconfig/fonts.conf</include>");
        assert!(at("<string>sans</string>") < user && user < at("<prefer>"));
    }
}
