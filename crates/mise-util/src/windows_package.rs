//! Windows app packages (MSIX).
//!
//! In the process tree of a packaged app, `bindflt.sys` virtualizes `%LOCALAPPDATA%` and leaks
//! kernel pool each time a path there goes through a junction or symlink. The memory is only
//! returned by a reboot (<https://github.com/jdx/mise/issues/16387>).

use std::path::Path;

/// Whether this process should keep from going through links under `dir`: it runs inside an app
/// package and `dir` is in `%LOCALAPPDATA%`. Always false off Windows.
pub fn links_leak_under(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        in_package() && is_below(dir, &crate::env::LOCAL_APPDATA)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        false
    }
}

/// Whether the process has a package identity, which the processes a packaged desktop app starts
/// inherit unless they leave the package.
#[cfg(windows)]
fn in_package() -> bool {
    use std::sync::LazyLock;
    use windows_sys::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    static IN_PACKAGE: LazyLock<bool> = LazyLock::new(|| {
        let mut len = 0;
        // SAFETY: with a length of zero nothing is written to the null buffer; the call only
        // reports the length a package name needs, or that there is no package.
        let status = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
        status != APPMODEL_ERROR_NO_PACKAGE
    });
    *IN_PACKAGE
}

/// Whether `path` is `root` or inside it, comparing Windows spellings: either separator, any case,
/// with or without the `\\?\` prefix, with `.` and `..` resolved as Windows does, by name.
#[cfg(any(windows, test))]
fn is_below(path: &Path, root: &Path) -> bool {
    // Split by hand: off Windows, `Path` does not take `\` for a separator.
    let comparable = |p: &Path| {
        let mut p = p.to_string_lossy().to_lowercase().replace('/', "\\");
        // The extended-length and device prefixes name the same files as the plain spelling.
        if let Some(rest) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix(r"\\.\")) {
            p = match rest.strip_prefix(r"unc\") {
                Some(share) => format!(r"\\{share}"),
                None => rest.to_string(),
            };
        }
        // `..` stops at the volume: `C:`, or the server and share of a UNC path.
        let volume = if p.starts_with(r"\\") { 2 } else { 1 };
        let mut parts: Vec<String> = Vec::new();
        for part in p.split('\\') {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.len() > volume {
                        parts.pop();
                    }
                }
                part => parts.push(part.to_string()),
            }
        }
        parts
    };
    let (path, root) = (comparable(path), comparable(root));
    !root.is_empty() && path.starts_with(&root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_below_compares_windows_spellings() {
        let root = Path::new(r"C:\Users\me\AppData\Local");
        for inside in [
            r"C:\Users\me\AppData\Local",
            r"C:\Users\me\AppData\Local\mise\installs\node",
            r"c:\users\ME\appdata\local\mise",
            "C:/Users/me/AppData/Local/mise",
            r"C:\Users\me\Documents\..\AppData\.\Local\mise",
            r"C:\..\Users\me\AppData\Local\mise",
            r"\\?\C:\Users\me\AppData\Local\mise",
            r"\\.\C:\Users\me\AppData\Local\mise",
        ] {
            assert!(is_below(Path::new(inside), root), "{inside}");
        }
        for outside in [
            r"C:\Users\me\.local\share\mise",
            r"C:\Users\me\AppData\LocalLow\mise",
            r"C:\Users\me\AppData",
            r"C:\Users\me\AppData\Local\..\..\mise",
        ] {
            assert!(!is_below(Path::new(outside), root), "{outside}");
        }
        assert!(is_below(
            Path::new(r"\\server\share\..\..\me\Local\mise"),
            Path::new(r"\\server\share\me\Local")
        ));
        assert!(is_below(
            Path::new(r"\\?\UNC\server\share\me\Local\mise"),
            Path::new(r"\\server\share\me\Local")
        ));
        assert!(!is_below(root, Path::new("")));
    }
}
