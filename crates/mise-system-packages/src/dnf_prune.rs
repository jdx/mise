//! `mise bootstrap packages prune` for dnf.
//!
//! The removal set is computed from the rpm database without touching dnf's
//! install reasons: everything the packages to keep need stays, including weak
//! dependencies, and the rest goes. rpm then checks that the removal breaks no
//! dependency. That works the same for dnf4 and dnf5, and a preview changes
//! nothing.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;

use eyre::{Result, WrapErr, bail};
use mise_ui::sudo;

use crate::pacman_prune::PrunePackage;

/// Never removed, even when undeclared: the package manager, what mise needs to
/// run it, mise itself, and the distribution's release package. dnf's own
/// protected packages and installed kernels are added to these.
const ALWAYS_KEEP: &[&str] = &["dnf", "dnf5", "rpm", "sudo", "mise", "system-release"];

const PROTECTED_DIRS: &[&str] = &["/etc/dnf/protected.d", "/etc/yum/protected.d"];

/// One record per line, tagged by its first character.
const QUERY: &str = "P\t%{NAME}\t%{ARCH}\t%{EVR}\n\
                     [V\t%{PROVIDENAME}\n]\
                     [R\t%{REQUIRENAME}\n]\
                     [W\t%{RECOMMENDNAME}\n]\
                     [S\t%{SUPPLEMENTNAME}\n]\
                     [F\t%{FILENAMES}\n]";

#[derive(Debug, Default, Clone)]
struct LocalPackage {
    name: String,
    arch: String,
    version: String,
    /// capabilities and files
    provides: Vec<String>,
    /// hard and weak dependencies
    requires: Vec<String>,
    supplements: Vec<String>,
}

/// The installed packages that neither `keep` nor anything kept needs, sorted
/// by name. `keep` holds package and capability names, and `@group` or
/// `@^environment` names.
pub async fn prune_plan(keep: &[String]) -> Result<Vec<PrunePackage>> {
    let mut names = vec![];
    for name in keep {
        match name.strip_prefix('@') {
            Some(group) => names.extend(group_members(group.trim_start_matches('^')).await?),
            None => names.push(name.clone()),
        }
    }
    names.extend(ALWAYS_KEEP.iter().map(|name| name.to_string()));
    names.extend(protected_packages()?);
    let packages = parse_packages(
        &output("rpm", &["-qa", "--qf", QUERY])
            .await
            .wrap_err("failed to read the rpm database")?,
    );
    let plan = plan(&packages, &names);
    if !plan.is_empty() {
        let mut args = vec!["-e", "--test", "--allmatches"];
        let specs = specs(&plan);
        args.extend(specs.iter().map(String::as_str));
        output("rpm", &args)
            .await
            .wrap_err("removing the undeclared packages would break a dependency")?;
    }
    Ok(plan)
}

/// Remove the planned packages in one transaction. Without
/// `clean_requirements_on_remove`, dnf takes nothing beyond the plan.
pub fn apply_prune_plan(plan: &[PrunePackage]) -> Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    let mut args = [
        "remove",
        "-y",
        "--setopt=clean_requirements_on_remove=False",
    ]
    .map(str::to_string)
    .to_vec();
    args.extend(specs(plan));
    sudo::run("dnf", &args, &[])
}

/// `name.arch` of each planned package, once each.
fn specs(plan: &[PrunePackage]) -> Vec<String> {
    // the plan is sorted, so installs of several versions are adjacent
    let mut specs = plan.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    specs.dedup();
    specs
}

async fn output(program: &str, args: &[&str]) -> Result<String> {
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

#[derive(Debug, Default, PartialEq, Eq)]
struct Group {
    /// whether dnf knew the group at all; one with only optional packages
    /// has nothing to keep
    found: bool,
    packages: Vec<String>,
    /// the groups an environment requires
    groups: Vec<String>,
}

/// The packages `dnf group install` takes from a group, or from the groups of
/// an environment: mandatory, default and conditional ones.
async fn group_members(group: &str) -> Result<Vec<String>> {
    let mut queue = vec![group.to_string()];
    let mut seen = HashSet::new();
    let mut packages = vec![];
    while let Some(name) = queue.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let group = output("dnf", &["-q", "group", "info", &name])
            .await
            .map(|out| parse_group_info(&out));
        let info = match group {
            Ok(info) if info.found => info,
            // dnf5 describes environments separately, dnf4 has no such command
            group => match output("dnf", &["-q", "environment", "info", &name]).await {
                Ok(out) => parse_group_info(&out),
                Err(_) => group?,
            },
        };
        if !info.found {
            bail!("dnf does not know the group {name:?}, so what it keeps is unknown");
        }
        packages.extend(info.packages);
        queue.extend(info.groups);
    }
    Ok(packages)
}

/// Parse dnf4 (`Mandatory Packages:` followed by indented names) and dnf5
/// (`Mandatory packages   : name`, continued on `   : name` lines) output.
fn parse_group_info(output: &str) -> Group {
    #[derive(Clone, Copy)]
    enum Section {
        Packages,
        Groups,
        Other,
    }
    let mut group = Group::default();
    let mut section = Section::Other;
    for line in output.lines() {
        let (key, value) = match line.split_once(':') {
            Some((key, value)) => (key.trim(), Some(value.trim())),
            None => (line.trim(), None),
        };
        if matches!(key, "Id" | "Group" | "Environment Group") {
            group.found = true;
        }
        let item = if key.is_empty() {
            value
        } else if let Some(value) = value {
            section = match key.to_ascii_lowercase().as_str() {
                "mandatory packages" | "default packages" | "conditional packages" => {
                    Section::Packages
                }
                "mandatory groups" | "required groups" => Section::Groups,
                _ => Section::Other,
            };
            Some(value)
        } else {
            Some(key)
        };
        let Some(item) = item.filter(|item| !item.is_empty()) else {
            continue;
        };
        match section {
            Section::Packages => group.packages.push(item.to_string()),
            Section::Groups => group.groups.push(item.to_string()),
            Section::Other => {}
        }
    }
    group
}

/// The packages dnf refuses to remove.
fn protected_packages() -> Result<Vec<String>> {
    let mut names = vec![];
    for dir in PROTECTED_DIRS {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).wrap_err_with(|| format!("failed to read {dir}")),
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "conf") {
                let contents = std::fs::read_to_string(&path)
                    .wrap_err_with(|| format!("failed to read {}", path.display()))?;
                names.extend(
                    contents
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty() && !line.starts_with('#'))
                        .map(str::to_string),
                );
            }
        }
    }
    Ok(names)
}

fn parse_packages(output: &str) -> Vec<LocalPackage> {
    let mut packages: Vec<LocalPackage> = vec![];
    for line in output.lines() {
        let Some((tag, value)) = line.split_once('\t') else {
            continue;
        };
        if tag == "P" {
            let mut fields = value.split('\t');
            let mut next = || fields.next().unwrap_or_default().to_string();
            packages.push(LocalPackage {
                name: next(),
                arch: next(),
                version: next(),
                ..Default::default()
            });
        } else if let Some(package) = packages.last_mut() {
            let value = value.to_string();
            match tag {
                "V" | "F" => package.provides.push(value),
                "R" | "W" => package.requires.push(value),
                "S" => package.supplements.push(value),
                _ => {}
            }
        }
    }
    // imported signing keys are rpm database entries, not packages
    packages.retain(|p| p.name != "gpg-pubkey");
    packages
}

/// A dependency, which may be a boolean ("rich") one such as `(a if b)`.
#[derive(Debug, PartialEq, Eq)]
enum Dependency<'a> {
    Name(&'a str),
    All(Vec<Dependency<'a>>),
    Any(Vec<Dependency<'a>>),
    /// `value if condition else other`, or `unless` with the branches swapped
    Conditional(Box<Dependency<'a>>, Option<Box<Dependency<'a>>>),
}

impl<'a> Dependency<'a> {
    fn parse(dependency: &'a str) -> Self {
        if !dependency.starts_with('(') {
            return Self::Name(dependency);
        }
        let mut tokens = vec![];
        for mut word in dependency.split_whitespace() {
            while let Some(rest) = word.strip_prefix('(') {
                tokens.push("(");
                word = rest;
            }
            // `libfoo.so.1()(64bit)` has parentheses of its own
            let mut close = 0;
            while word.ends_with(')') && word.matches(')').count() > word.matches('(').count() {
                word = &word[..word.len() - 1];
                close += 1;
            }
            tokens.push(word);
            tokens.extend(std::iter::repeat_n(")", close));
        }
        Self::parse_tokens(&mut tokens.into_iter().peekable())
    }

    fn parse_tokens(tokens: &mut std::iter::Peekable<std::vec::IntoIter<&'a str>>) -> Self {
        // a parenthesized expression, or a name with its version comparison
        let next =
            |tokens: &mut std::iter::Peekable<std::vec::IntoIter<&'a str>>| match tokens.next() {
                Some("(") => Self::parse_tokens(tokens),
                name => {
                    let comparison = |t: &&str| matches!(*t, "<" | "<=" | "=" | ">=" | ">");
                    if tokens.next_if(comparison).is_some() {
                        tokens.next();
                    }
                    Self::Name(name.unwrap_or_default())
                }
            };
        let mut operands = vec![next(tokens)];
        let mut any = false;
        while let Some(token) = tokens.next() {
            match token {
                ")" => break,
                "if" | "unless" => {
                    next(tokens); // the condition, which nothing has to satisfy
                    let value = operands.pop().unwrap_or(Self::Name(""));
                    let other = tokens.next_if_eq(&"else").map(|_| Box::new(next(tokens)));
                    operands.push(Self::Conditional(Box::new(value), other));
                }
                "without" => {
                    next(tokens);
                }
                "and" | "with" => operands.push(next(tokens)),
                "or" => {
                    any = true;
                    operands.push(next(tokens));
                }
                _ => {}
            }
        }
        match operands.len() {
            1 => operands.remove(0),
            _ if any => Self::Any(operands),
            _ => Self::All(operands),
        }
    }

    /// Every name that may have to be installed for this.
    fn names(&self, names: &mut Vec<&'a str>) {
        match self {
            Self::Name(name) => names.push(name),
            Self::All(all) | Self::Any(all) => all.iter().for_each(|d| d.names(names)),
            Self::Conditional(value, other) => {
                value.names(names);
                other.iter().for_each(|d| d.names(names));
            }
        }
    }

    fn satisfied(&self, has: &dyn Fn(&str) -> bool) -> bool {
        match self {
            Self::Name(name) => has(name),
            Self::All(all) => all.iter().all(|d| d.satisfied(has)),
            Self::Any(any) => any.iter().any(|d| d.satisfied(has)),
            Self::Conditional(value, _) => value.satisfied(has),
        }
    }
}

fn plan(packages: &[LocalPackage], keep: &[String]) -> Vec<PrunePackage> {
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_provide: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, package) in packages.iter().enumerate() {
        by_name.entry(&package.name).or_default().push(i);
        for provide in &package.provides {
            by_provide.entry(provide).or_default().push(i);
        }
    }
    // versions are ignored, so every package that could satisfy a dependency
    // counts as needed
    let providers = |name: &str| {
        by_name
            .get(name)
            .into_iter()
            .chain(by_provide.get(name))
            .flatten()
            .copied()
    };

    let mut queue = vec![];
    for name in keep {
        if let Some(named) = by_name.get(name.as_str()) {
            queue.extend(named);
        } else if let Some(provided) = by_provide.get(name.as_str()) {
            queue.extend(provided);
        } else if let Some((name, arch)) = name.rsplit_once('.') {
            queue.extend(providers(name).filter(|i| packages[*i].arch == arch));
        }
    }
    queue.extend((0..packages.len()).filter(|i| packages[*i].name.starts_with("kernel")));

    let mut kept = HashSet::new();
    let mut kept_provides: HashSet<&str> = HashSet::new();
    loop {
        while let Some(i) = queue.pop() {
            if !kept.insert(i) {
                continue;
            }
            let package = &packages[i];
            kept_provides.insert(&package.name);
            kept_provides.extend(package.provides.iter().map(String::as_str));
            for dependency in &package.requires {
                let mut names = vec![];
                Dependency::parse(dependency).names(&mut names);
                queue.extend(names.into_iter().flat_map(providers));
            }
        }
        // packages that install themselves alongside what is kept
        queue.extend((0..packages.len()).filter(|i| {
            !kept.contains(i)
                && packages[*i]
                    .supplements
                    .iter()
                    .any(|s| Dependency::parse(s).satisfied(&|name| kept_provides.contains(name)))
        }));
        if queue.is_empty() {
            break;
        }
    }

    let mut remove = packages
        .iter()
        .enumerate()
        .filter(|(i, _)| !kept.contains(i))
        .map(|(_, package)| PrunePackage {
            name: format!("{}.{}", package.name, package.arch),
            version: package.version.clone(),
        })
        .collect::<Vec<_>>();
    remove.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    remove
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: &str = "\
P\tapp\tx86_64\t2.0-1
R\tlibfoo.so.1()(64bit)
R\t/usr/bin/sh
R\trpmlib(CompressedFileNames)
W\t(weak if app)
R\t(plugin if stray)
P\tlibfoo\tx86_64\t1.0-1
V\tlibfoo.so.1()(64bit)
P\tbash\tx86_64\t5.3-1
F\t/usr/bin/sh
P\tweak\tnoarch\t1.0-1
P\tplugin\tnoarch\t1.0-1
P\tlangpack\tnoarch\t1.0-1
S\t(app and bash)
P\tunused-langpack\tnoarch\t1.0-1
S\t(stray and bash)
P\tstray\tx86_64\t1.0-1
P\tkernel-core\tx86_64\t7.0-1
P\tgpg-pubkey\t(none)\t1-1
";

    fn removed(keep: &[&str]) -> Vec<String> {
        let keep = keep.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        plan(&parse_packages(LOCAL), &keep)
            .into_iter()
            .map(|package| package.name)
            .collect()
    }

    #[test]
    fn test_plan_keeps_what_kept_packages_need() {
        assert_eq!(
            removed(&["app.x86_64"]),
            ["stray.x86_64", "unused-langpack.noarch"]
        );
    }

    #[test]
    fn test_parse_dependency() {
        let names = |dependency| {
            let mut names = vec![];
            Dependency::parse(dependency).names(&mut names);
            names
        };
        assert_eq!(names("libc.so.6()(64bit)"), ["libc.so.6()(64bit)"]);
        assert_eq!(names("(a(x86-64) = 2.44-2 if b)"), ["a(x86-64)"]);
        assert_eq!(
            names("(a or b.so()(64bit) or (c if d else e))"),
            ["a", "b.so()(64bit)", "c", "e"]
        );
        assert_eq!(names("(a unless b)"), ["a"]);
        // the comparison belongs to the condition, so `else` is still found
        assert_eq!(names("(a >= 1 if b >= 2 else c < 3)"), ["a", "c"]);
    }

    #[test]
    fn test_parse_group_info() {
        let dnf4 = "Environment Group: Server\n Description: An easy server.\n \
                    Mandatory Groups:\n   Core\n   Standard\n Optional Groups:\n   GNOME\n";
        assert_eq!(parse_group_info(dnf4).groups, ["Core", "Standard"]);
        let dnf5 = "Id                   : core\nInstalled            : no\n\
                    Mandatory packages   : audit\n                     : bash\n\
                    Default packages     : NetworkManager\n\
                    Optional packages    : buildbot\n                     : cvs\n";
        assert_eq!(
            parse_group_info(dnf5).packages,
            ["audit", "bash", "NetworkManager"]
        );
        assert!(!parse_group_info("Warning: Group nope does not exist.\n").found);
        assert!(parse_group_info("Group: Empty\n Optional Packages:\n   a\n").found);
    }
}
