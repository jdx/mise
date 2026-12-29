//! `mise bootstrap packages prune` for apt.
//!
//! apt decides what is unneeded. mise simulates `apt-get autoremove` against a
//! temporary copy of apt's auto-installed list in which every package is
//! automatic except the ones to keep, so nothing changes until the removal is
//! confirmed, and apt's own protections (essential and required packages,
//! `APT::NeverAutoRemove`) apply.

use std::collections::HashSet;
use std::io::Write;
use std::process::Stdio;

use jdx_err::{Result, WrapErr, bail};
use mise_ui::sudo;

use crate::pacman_prune::PrunePackage;

/// Never removed, even when undeclared: the package manager, what mise needs to
/// run it, and mise itself.
const ALWAYS_KEEP: &[&str] = &["apt", "sudo", "mise"];

#[derive(Debug, PartialEq, Eq)]
struct LocalPackage {
    name: String,
    arch: String,
    provides: Vec<String>,
}

/// The installed packages that neither `keep` nor anything kept needs, sorted
/// by name. `keep` holds package names, optionally `name:arch`, and virtual
/// package names.
pub async fn prune_plan(keep: &[String]) -> Result<Vec<PrunePackage>> {
    let packages = parse_dpkg_packages(
        &output(
            "dpkg-query",
            &[
                "-W".to_string(),
                "-f".to_string(),
                "${db:Status-Abbrev}|${Package}|${Architecture}|${Provides}\n".to_string(),
            ],
        )
        .await?,
    );
    let native = output("dpkg", &["--print-architecture".to_string()]).await?;
    let mut states = tempfile::NamedTempFile::new()?;
    states.write_all(extended_states(&packages, keep, native.trim()).as_bytes())?;
    states.flush()?;
    let plan = simulate(&[
        "-o".to_string(),
        format!("Dir::State::extended_states={}", states.path().display()),
        "autoremove".to_string(),
    ])
    .await?;
    if plan.is_empty() {
        return Ok(plan);
    }
    check_removal(&plan).await?;
    Ok(plan)
}

/// Removing by name must take exactly the planned packages.
async fn check_removal(plan: &[PrunePackage]) -> Result<()> {
    let removal = simulate(&remove_args(plan)).await?;
    let names = |plan: &[PrunePackage]| plan.iter().map(|p| p.name.clone()).collect::<HashSet<_>>();
    if names(&removal) != names(plan) {
        let mut differ = names(&removal)
            .symmetric_difference(&names(plan))
            .cloned()
            .collect::<Vec<_>>();
        differ.sort();
        bail!(
            "apt-get remove would not remove exactly the previewed packages, so nothing was \
             removed: {}",
            differ.join(", ")
        );
    }
    Ok(())
}

/// Remove the planned packages in one transaction. Configuration files stay,
/// as they do for `apt-get remove`.
pub async fn apply_prune_plan(plan: &[PrunePackage]) -> Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    // another transaction may have run while the plan waited to be confirmed
    check_removal(plan).await?;
    let mut args = vec!["-y".to_string()];
    args.extend(remove_args(plan));
    sudo::run(
        "apt-get",
        &args,
        &[("DEBIAN_FRONTEND".into(), "noninteractive".into())],
    )
}

fn remove_args(plan: &[PrunePackage]) -> Vec<String> {
    remove_names_args(plan.iter().map(|p| p.name.clone()))
}

/// `apt-get remove` of exactly `names`: no autoremove of other packages and no
/// purge of configuration files, whatever apt.conf says.
pub(crate) fn remove_names_args(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut args = [
        "-o",
        "APT::Get::AutomaticRemove=false",
        "-o",
        "APT::Get::Purge=false",
        "remove",
        "--",
    ]
    .map(str::to_string)
    .to_vec();
    args.extend(names);
    args
}

/// The packages `apt-get remove` of `names` would take with it besides
/// `names` themselves, such as packages that depend on them. Simulated, so it
/// needs no root.
pub(crate) async fn removed_besides(names: &[String]) -> Result<Vec<PrunePackage>> {
    let removal = simulate(&remove_names_args(names.iter().cloned())).await?;
    let native = output("dpkg", &["--print-architecture".to_string()]).await?;
    Ok(besides(removal, names, native.trim()))
}

/// The entries of `removal` that none of `names` asked for, architecture
/// included. apt prints a package of the native architecture, or of `all`,
/// without its `:arch`, and a name without one asks for the native
/// architecture, so `libfoo` and `libfoo:<native>` are the same package while
/// `libfoo:i386` is another.
fn besides(removal: Vec<PrunePackage>, names: &[String], native: &str) -> Vec<PrunePackage> {
    let qualified = |name: &str| match name.split_once(':') {
        None => format!("{name}:{native}"),
        Some((bare, "all")) => format!("{bare}:{native}"),
        Some(_) => name.to_string(),
    };
    let asked = names
        .iter()
        .map(|name| qualified(name))
        .collect::<HashSet<_>>();
    removal
        .into_iter()
        .filter(|p| !asked.contains(&qualified(&p.name)))
        .collect()
}

async fn simulate(args: &[String]) -> Result<Vec<PrunePackage>> {
    let mut all = vec!["-s".to_string()];
    all.extend_from_slice(args);
    parse_simulation(&output("apt-get", &all).await?)
}

async fn output(program: &str, args: &[String]) -> Result<String> {
    debug!("$ {program} {}", args.join(" "));
    let output = tokio::process::Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .await
        .wrap_err_with(|| format!("failed to run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The packages with files on the system, from the `dpkg-query` format above.
fn parse_dpkg_packages(output: &str) -> Vec<LocalPackage> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '|');
            let status = fields.next()?;
            // the second letter is the state: not installed, or only config files
            if matches!(status.chars().nth(1), None | Some('n' | 'c' | ' ')) {
                return None;
            }
            Some(LocalPackage {
                name: fields.next()?.to_string(),
                arch: fields.next()?.to_string(),
                provides: fields
                    .next()
                    .unwrap_or_default()
                    .split(',')
                    .filter_map(|p| p.split_whitespace().next())
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect()
}

/// An apt `extended_states` file that marks every package automatic except the
/// ones to keep. apt treats a package without an entry as manually installed.
fn extended_states(packages: &[LocalPackage], keep: &[String], native: &str) -> String {
    let keep = keep
        .iter()
        .map(String::as_str)
        .chain(ALWAYS_KEEP.iter().copied())
        // apt reads a name without an architecture as the native one
        .map(|name| name.split_once(':').unwrap_or((name, native)))
        .collect::<Vec<_>>();
    let mut states = String::new();
    for package in packages {
        let kept = keep.iter().any(|(name, arch)| {
            (*arch == "any" || package.arch == "all" || *arch == package.arch)
                && (*name == package.name || package.provides.iter().any(|p| p == name))
        })
            // apt only protects the running and newest kernels
            || package.name.starts_with("linux-image-")
            || package.name.starts_with("linux-headers-");
        if !kept {
            // apt files architecture-independent packages under the native one
            let arch = if package.arch == "all" {
                native
            } else {
                &package.arch
            };
            states.push_str(&format!(
                "Package: {}\nArchitecture: {arch}\nAuto-Installed: 1\n\n",
                package.name
            ));
        }
    }
    states
}

/// The removals of an `apt-get -s` run: `Remv name [version]` lines.
fn parse_simulation(output: &str) -> Result<Vec<PrunePackage>> {
    let mut plan = vec![];
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("Remv" | "Purg") => {
                let Some(name) = fields.next() else {
                    continue;
                };
                let version = fields.next().unwrap_or_default();
                plan.push(PrunePackage {
                    name: name.to_string(),
                    version: version.trim_matches(['[', ']']).to_string(),
                });
            }
            // only a broken system makes a removal install something
            Some("Inst") => bail!(
                "apt would install packages while removing; run `sudo apt-get -f install` first: \
                 {line}"
            ),
            _ => {}
        }
    }
    plan.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extended_states() {
        let packages = parse_dpkg_packages(
            "ii |app|amd64|\n\
             ii |libfoo|i386|\n\
             ii |mta|all|mail-transport-agent, other (= 1)\n\
             ii |linux-image-6.1.0-1-amd64|amd64|\n\
             ii |stray|all|\n\
             rc |gone|amd64|\n",
        );
        let keep = ["app:amd64", "libfoo:amd64", "mail-transport-agent"].map(str::to_string);
        assert_eq!(
            extended_states(&packages, &keep, "amd64"),
            "Package: libfoo\nArchitecture: i386\nAuto-Installed: 1\n\n\
             Package: stray\nArchitecture: amd64\nAuto-Installed: 1\n\n"
        );
    }

    #[test]
    fn test_parse_simulation() {
        let plan = parse_simulation(
            "Reading package lists...\nRemv tree [2.2-1]\nRemv libfoo:i386 [1.0] [app:i386 ]\n",
        )
        .unwrap();
        assert_eq!(
            plan.iter()
                .map(|p| format!("{}@{}", p.name, p.version))
                .collect::<Vec<_>>(),
            ["libfoo:i386@1.0", "tree@2.2-1"]
        );
        assert!(parse_simulation("Inst foo (1.0)\n").is_err());
    }

    #[test]
    fn removal_besides_the_requested_packages() {
        let removal = parse_simulation(
            "Remv tailscale [1.80.2]\n\
             Remv gcc:arm64 [13.2.0-7]\n\
             Remv libfoo [1.0]\n\
             Remv app [2.0] [libfoo ]\n",
        )
        .unwrap();
        let names = ["tailscale", "gcc:arm64", "libfoo:amd64"].map(str::to_string);
        let besides_names = |removal: Vec<PrunePackage>, names: &[String]| {
            besides(removal, names, "amd64")
                .into_iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(besides_names(removal, &names), ["app"]);
        // another architecture of a declared name is another package
        let removal = parse_simulation(
            "Remv libfoo [1.0]\nRemv libfoo:i386 [1.0]\nRemv gcc [13.2.0-7]\nRemv gcc:arm64 [13.2.0-7]\n",
        )
        .unwrap();
        let names = ["libfoo", "gcc:arm64"].map(str::to_string);
        assert_eq!(besides_names(removal, &names), ["gcc", "libfoo:i386"]);
    }
}
