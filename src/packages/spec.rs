//! Native package names are independent of tool names and backend URLs.
use eyre::{Result, bail, ensure};

fn formula_suffix(suffix: &str) -> bool {
    suffix
        .split('.')
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Check a declaration key separately from its opaque version requirement.
pub(super) fn validate_name(key: &str) -> Result<()> {
    let name = match key.split_once(':') {
        None => key,
        Some(("conda" | "nix", name)) => name,
        Some(("brew", name)) => match name.split_once('@') {
            Some((name, suffix)) if formula_suffix(suffix) => name,
            _ => name,
        },
        Some(_) => bail!("invalid package provider, expected conda, brew or nix"),
    };
    ensure!(
        name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && !name.contains("..")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)),
        "invalid package name, expected [provider:]name"
    );
    Ok(())
}
