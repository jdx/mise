//! Shared by build.rs (bundled registry) and the floating registry loader.

/// Positive selectors allow Windows x64 emulation. Both '=' and '!' compare
/// against the actual target, using canonical OS and architecture names.
pub(crate) fn matches_platform<S: AsRef<str>>(selectors: &[S], os: &str, arch: &str) -> bool {
    let exact = |s: &str| s == os || s == arch || s.split_once('-') == Some((os, arch));
    let mut has_positive = false;
    let mut included = false;
    for selector in selectors {
        let s = selector.as_ref();
        if let Some(excluded) = s.strip_prefix('!') {
            if exact(excluded) {
                return false;
            }
        } else {
            has_positive = true;
            included |= match s.strip_prefix('=') {
                Some(target) => exact(target),
                None => {
                    exact(s)
                        || (os == "windows"
                            && arch == "arm64"
                            && matches!(s, "x64" | "windows-x64"))
                }
            };
        }
    }
    !has_positive || included
}

/// Check each distinct target the selectors can distinguish. Include the
/// emulation case and a representative for unmentioned OSes and architectures
/// so that exclusion-only lists can still overlap on other targets.
pub(crate) fn platforms_disjoint<S: AsRef<str>>(a: &[S], b: &[S]) -> bool {
    let mut oses = vec!["windows", ""];
    let mut arches = vec!["arm64", ""];
    for selector in a.iter().chain(b) {
        let s = selector.as_ref().trim_start_matches(['!', '=']);
        match s.split_once('-') {
            Some((os, arch)) => {
                oses.push(os);
                arches.push(arch);
            }
            None if matches!(s, "x64" | "arm64" | "x86" | "loongarch64" | "riscv64") => {
                arches.push(s)
            }
            None => oses.push(s),
        }
    }
    !oses.iter().any(|os| {
        arches
            .iter()
            .any(|arch| matches_platform(a, os, arch) && matches_platform(b, os, arch))
    })
}
