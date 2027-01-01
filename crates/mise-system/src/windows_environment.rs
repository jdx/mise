//! `[bootstrap.windows.environment]`: environment variables and `Path` entries of the whole
//! machine, which Windows keeps in the registry and gives to every account.
//!
//! Anyone can read them. Changing them needs a process with administrator rights.

#[cfg(any(windows, test))]
use std::io;

use jdx_err::Result;
#[cfg(any(windows, test))]
use jdx_err::bail;
#[cfg(windows)]
use jdx_err::err;
#[cfg(any(windows, test))]
use mise_config::bootstrap::WindowsEnvironmentValue;

use crate::host::Config;
use crate::resources::ResourcePlan;
#[cfg(any(windows, test))]
use crate::resources::{ResourceAction, ResourceId};
#[cfg(windows)]
use crate::templating::TemplatedExt;

/// The resource kind of a variable.
pub const VARIABLE: &str = "windows-environment";
/// The resource kind of an entry of the machine's `Path`.
pub const PATH_ENTRY: &str = "windows-path";

/// The most UTF-16 units that Windows takes in one variable.
#[cfg(any(windows, test))]
const MAX_VALUE: usize = 32_766;

/// What the config declares, rendered and merged across its files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Environment {
    /// Each variable with its value, or none to remove it.
    variables: Vec<(String, Option<String>)>,
    path: Vec<String>,
}

impl Environment {
    pub fn is_empty(&self) -> bool {
        self.variables.is_empty() && self.path.is_empty()
    }

    #[cfg(any(windows, test))]
    fn variable(&self, name: &str) -> Option<&Option<String>> {
        self.variables
            .iter()
            .find(|(other, _)| same_name(other, name))
            .map(|(_, value)| value)
    }

    #[cfg(any(windows, test))]
    fn add_path(&mut self, entry: String) {
        if !self
            .path
            .iter()
            .any(|other| comparable(other) == comparable(&entry))
        {
            self.path.push(entry);
        }
    }
}

/// The merged `[bootstrap.windows.environment]`. Within one config hierarchy the most local config
/// that sets a variable wins, and the `Path` entries of all configs add up, local ones first.
/// Other systems than Windows leave the section alone.
#[cfg(not(windows))]
pub fn from_config(config: &Config) -> Result<Environment> {
    let declared = config.bootstrap_config_maps().iter().any(|config_files| {
        config_files.values().any(|cf| {
            cf.bootstrap_config().is_some_and(|bootstrap| {
                let environment = bootstrap.windows.environment;
                !environment.variables.is_empty() || !environment.path.is_empty()
            })
        })
    });
    if declared {
        warn_once!("ignoring [bootstrap.windows.environment] on non-Windows host");
    }
    Ok(Environment::default())
}

#[cfg(windows)]
pub fn from_config(config: &Config) -> Result<Environment> {
    let mut merged = Environment::default();
    for config_files in config.bootstrap_config_maps() {
        let mut root = Environment::default();
        // config_files is ordered local -> global
        for cf in config_files.values() {
            let Some(bootstrap) = cf.bootstrap_config() else {
                continue;
            };
            let path = cf.get_path();
            let invalid = |error| {
                err!(
                    "[bootstrap.windows.environment] in {}: {error}",
                    path.display()
                )
            };
            let variables = bootstrap.windows.environment.variables;
            validate_names(variables.keys()).map_err(invalid)?;
            for (name, value) in variables {
                if root.variable(&name).is_some() {
                    continue;
                }
                let value = variable_value(value.render(config, path)?);
                validate_variable(&name, value.as_deref()).map_err(invalid)?;
                root.variables.push((name, value));
            }
            for entry in bootstrap.windows.environment.path {
                let entry = entry.render(config, path)?;
                validate_path_entry(&entry).map_err(invalid)?;
                root.add_path(entry);
            }
        }
        merged.merge_root(root)?;
    }
    Ok(merged)
}

#[cfg(any(windows, test))]
impl Environment {
    /// Adds an independent bootstrap root, which must not give a variable another value.
    fn merge_root(&mut self, root: Self) -> Result<()> {
        for (name, value) in root.variables {
            match self.variable(&name) {
                Some(other) if *other != value => bail!(
                    "[bootstrap.windows.environment]: bootstrap config roots give {name} different \
                     values; set it in one root only"
                ),
                Some(_) => {}
                None => self.variables.push((name, value)),
            }
        }
        for entry in root.path {
            self.add_path(entry);
        }
        Ok(())
    }
}

/// As in `[env]`, `false` removes a variable.
#[cfg(any(windows, test))]
fn variable_value(value: WindowsEnvironmentValue) -> Option<String> {
    match value {
        WindowsEnvironmentValue::String(value) => Some(value),
        WindowsEnvironmentValue::Integer(value) => Some(value.to_string()),
        WindowsEnvironmentValue::Boolean(true) => Some("true".to_string()),
        WindowsEnvironmentValue::Boolean(false) => None,
    }
}

/// One file must not name a variable twice, which TOML allows in another case.
#[cfg(any(windows, test))]
fn validate_names<'a>(names: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut seen = std::collections::HashMap::new();
    for name in names {
        if let Some(other) = seen.insert(name.to_lowercase(), name) {
            bail!("{other} and {name} are the same variable");
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn validate_variable(name: &str, value: Option<&str>) -> Result<()> {
    if name.is_empty() || name.contains('=') || name.chars().any(char::is_control) {
        bail!("{name:?} is not a name for a variable");
    }
    if name.encode_utf16().count() > 255 {
        bail!("the name {name:?} is longer than 255 characters");
    }
    if same_name(name, "Path") {
        bail!("list the directories to add in `path` instead of setting {name}");
    }
    let Some(value) = value else {
        return Ok(());
    };
    if value.is_empty() {
        bail!("{name} is empty, which Windows does not keep; use false to remove it");
    }
    if value.contains('\0') {
        bail!("the value of {name} contains a NUL character");
    }
    check_length(name, value)
}

#[cfg(any(windows, test))]
fn check_length(name: &str, value: &str) -> Result<()> {
    if value.encode_utf16().count() > MAX_VALUE {
        bail!("{name} would be longer than {MAX_VALUE} characters, the most that Windows takes");
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn validate_path_entry(entry: &str) -> Result<()> {
    if entry.contains([';', '"']) || entry.chars().any(char::is_control) {
        bail!("the path {entry:?} must be one directory, without semicolons or quotes");
    }
    let bytes = entry.as_bytes();
    let on_drive = bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !on_drive && !entry.starts_with(r"\\") && !entry.starts_with('%') {
        bail!(
            r"the path {entry:?} must be absolute, such as C:\tools, or start with a variable, such as %ProgramFiles%"
        );
    }
    Ok(())
}

/// Windows does not tell names apart by case.
pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// A value in the registry.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stored {
    Missing,
    Text {
        value: String,
        /// Windows replaces names such as `%SystemRoot%` in it.
        expands: bool,
    },
    /// Not text, or text that mise could not write back unchanged.
    Other,
}

#[cfg(any(windows, test))]
impl Stored {
    fn describe(&self) -> String {
        match self {
            Self::Missing => "missing".to_string(),
            Self::Text { value, .. } => value.clone(),
            Self::Other => "not readable as text".to_string(),
        }
    }
}

#[cfg(any(windows, test))]
fn has_reference(value: &str) -> bool {
    // the text between two percent signs, so not that of `C:\100%`
    let mut names = value.split('%').skip(1).peekable();
    while let Some(name) = names.next() {
        if !name.is_empty() && names.peek().is_some() {
            return true;
        }
    }
    false
}

#[cfg(any(windows, test))]
fn variable_plan(name: &str, desired: Option<&str>, stored: &io::Result<Stored>) -> ResourcePlan {
    let (current, action) = match (stored, desired) {
        (Err(error), _) => (format!("unknown ({error})"), ResourceAction::Unknown),
        (Ok(stored), desired) => (
            stored.describe(),
            match (stored, desired) {
                (Stored::Missing, None) => ResourceAction::Noop,
                (Stored::Missing, Some(_)) => ResourceAction::Create,
                (_, None) => ResourceAction::Remove,
                (Stored::Text { value, expands }, Some(desired))
                    if value == desired && (*expands || !has_reference(desired)) =>
                {
                    ResourceAction::Noop
                }
                (_, Some(_)) => ResourceAction::Update,
            },
        ),
    };
    ResourcePlan::new(
        ResourceId::new(VARIABLE, name),
        current,
        desired.unwrap_or("missing"),
        action,
    )
}

/// The `Path` of the machine, and how Windows reads it.
#[cfg(any(windows, test))]
#[derive(Clone, Debug)]
struct MachinePath {
    value: String,
    expands: bool,
}

#[cfg(any(windows, test))]
impl MachinePath {
    fn from_stored(stored: Stored) -> Result<Self> {
        match stored {
            // A semicolon after it belongs to the entry, so nothing can be added at the end.
            Stored::Text { value, .. } if value.matches('"').count() % 2 == 1 => {
                bail!("the Path of this machine has a quote without a second one: {value}")
            }
            Stored::Text { value, expands } => Ok(Self { value, expands }),
            // Every Windows has a Path. Writing a new one over what mise cannot read would break it.
            other => bail!("the Path of this machine is {}", other.describe()),
        }
    }

    /// Whether the directory is in it. Windows replaces names only when the type of the value
    /// says so, and otherwise an entry with one leads nowhere. A name can stand for several
    /// directories.
    fn lists(&self, entry: &str, expand: impl Fn(&str) -> String) -> bool {
        let listed: std::collections::HashSet<_> = if self.expands {
            split_path(&expand(&self.value)).map(comparable).collect()
        } else {
            split_path(&self.value)
                .filter(|other| !has_reference(other))
                .map(comparable)
                .collect()
        };
        let entry = expand(entry);
        let mut wanted = split_path(&entry).peekable();
        wanted.peek().is_some() && wanted.all(|entry| listed.contains(&comparable(entry)))
    }

    /// Adds the directory at the end, unless it is there. The rest stays as it is.
    fn add(&mut self, entry: &str, expand: impl Fn(&str) -> String) -> bool {
        if self.lists(entry, &expand) {
            return false;
        }
        if has_reference(entry) && !self.expands {
            // Entries with a name start to work too, and one can be this directory.
            self.expands = true;
            if self.lists(entry, &expand) {
                return true;
            }
        }
        self.value.truncate(self.value.trim_end_matches(';').len());
        if !self.value.is_empty() {
            self.value.push(';');
        }
        self.value.push_str(entry);
        true
    }

    /// Adds what is missing, and returns which entries that were. An error means that the value
    /// must not be written.
    fn add_all(
        &mut self,
        entries: &[String],
        expand: impl Fn(&str) -> String,
    ) -> Result<Vec<bool>> {
        let added: Vec<_> = entries
            .iter()
            .map(|entry| self.add(entry, &expand))
            .collect();
        if added.contains(&true) {
            check_length("Path", &self.value)?;
            // or each run would add it again
            if let Some(entry) = entries.iter().find(|entry| !self.lists(entry, &expand)) {
                bail!(
                    "{entry} would not be found in Path, which gets too long or has an open quote once Windows replaces the names in it"
                );
            }
        }
        Ok(added)
    }
}

/// One plan for each entry. An entry that names the directory of an earlier one adds nothing.
#[cfg(any(windows, test))]
fn path_plans(
    entries: &[String],
    stored: Result<Stored>,
    expand: impl Fn(&str) -> String,
) -> Vec<ResourcePlan> {
    let added = stored
        .and_then(MachinePath::from_stored)
        .and_then(|mut path| path.add_all(entries, &expand));
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            // Path is written once, so what stops one entry stops them all.
            let (current, action) = match &added {
                Err(error) => (format!("unknown ({error})"), ResourceAction::Unknown),
                Ok(added) if added[index] => ("missing".to_string(), ResourceAction::Create),
                Ok(_) => ("present".to_string(), ResourceAction::Noop),
            };
            ResourcePlan::new(
                ResourceId::new(PATH_ENTRY, entry),
                current,
                "present",
                action,
            )
        })
        .collect()
}

/// Names that Windows sets to the same value for every account without keeping them with the
/// variables of the machine.
#[cfg(any(windows, test))]
const SAME_FOR_EVERYONE: &[&str] = &[
    "ALLUSERSPROFILE",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "COMPUTERNAME",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PUBLIC",
    "SystemDrive",
    "SystemRoot",
];

/// The text with each `%NAME%` that `lookup` knows replaced, the way Windows does it: the second
/// percent sign of an unknown name can start the next one. What is left once the text is longer
/// than Windows allows stays as it is.
#[cfg(any(windows, test))]
fn expand_with(text: &str, lookup: &impl Fn(&str) -> Option<String>) -> String {
    let mut budget = MAX_VALUE;
    let mut expanded = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('%') {
        expanded.push_str(before);
        let value = after.split_once('%').and_then(|(name, after)| {
            let value = lookup(name)?;
            budget = budget.checked_sub(value.encode_utf16().count())?;
            Some((value, after))
        });
        rest = if let Some((value, after)) = value {
            expanded.push_str(&value);
            after
        } else {
            expanded.push('%');
            after
        };
    }
    expanded + rest
}

/// The entries of a `Path`. A semicolon between quotes belongs to an entry.
#[cfg(any(windows, test))]
fn split_path(path: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    path.split(move |c| {
        quoted ^= c == '"';
        c == ';' && !quoted
    })
    .filter(|entry| !entry.trim().is_empty())
}

/// A directory in the form in which equal ones are the same text.
#[cfg(any(windows, test))]
fn comparable(entry: &str) -> String {
    let entry = entry
        .replace('"', "")
        .replace('/', "\\")
        .trim()
        .to_lowercase();
    let directory = entry.trim_end_matches('\\');
    if directory.ends_with(':') && directory != entry {
        // `C:\` is the root of the drive, and `C:` the current directory on it
        format!("{directory}\\")
    } else {
        directory.to_string()
    }
}

/// How each declared variable and `Path` entry compares with the machine. Changes nothing.
#[cfg(not(windows))]
pub fn plans(_environment: &Environment) -> Vec<ResourcePlan> {
    vec![]
}

#[cfg(windows)]
pub fn plans(environment: &Environment) -> Vec<ResourcePlan> {
    let mut plans = environment
        .variables
        .iter()
        .map(|(name, value)| variable_plan(name, value.as_deref(), &registry::read(name)))
        .collect::<Vec<_>>();
    if !environment.path.is_empty() {
        plans.extend(path_plans(
            &environment.path,
            registry::read("Path").map_err(Into::into),
            |text| expand(environment, text),
        ));
    }
    let elevated = crate::windows_security::is_elevated();
    for plan in &mut plans {
        plan.needs_sudo = plan.action.is_change() && !elevated;
    }
    plans
}

/// The text as an account without variables of its own gets it once the config is applied. The
/// variables of this process can differ from those of the machine, so they do not count.
///
/// A name whose own value has names stays as it is. Windows replaces those in the same pass as the
/// ones in `Path`, in an order that it does not promise, so what the name leads to is not certain.
#[cfg(windows)]
fn expand(environment: &Environment, text: &str) -> String {
    let lookup = |name: &str| {
        match environment.variable(name) {
            Some(Some(text)) => {
                return (!has_reference(text)).then(|| text.clone());
            }
            // Windows still sets its own names, to a value that is not known while another one
            // hides it.
            Some(None) => match registry::read(name) {
                Ok(Stored::Missing) => {}
                _ => return None,
            },
            None => {
                if let Ok(Stored::Text { value, expands }) = registry::read(name) {
                    return (!expands || !has_reference(&value)).then_some(value);
                }
            }
        }
        SAME_FOR_EVERYONE
            .iter()
            .any(|other| same_name(other, name))
            .then(|| std::env::var(name).ok())
            .flatten()
    };
    expand_with(text, &lookup)
}

/// Makes the machine match, or with `dry_run` only says what would change.
#[cfg(not(windows))]
pub fn apply(_environment: &Environment, _dry_run: bool) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
pub fn apply(environment: &Environment, dry_run: bool) -> Result<()> {
    use crate::windows_security::{ELEVATION_HINT, is_elevated};

    let plans = plans(environment);
    for plan in &plans {
        let what = describe(plan);
        match plan.action {
            ResourceAction::Noop => info!("windows-environment: {what} already {}", plan.desired),
            ResourceAction::Unknown if dry_run => {
                warn!("windows-environment: {what} is {}", plan.current)
            }
            ResourceAction::Unknown => bail!("cannot change {what}: {}", plan.current),
            _ => info!(
                "windows-environment: {}{what}: {} -> {}",
                if dry_run { "would change " } else { "" },
                plan.current,
                plan.desired
            ),
        }
    }
    if dry_run || !plans.iter().any(|plan| plan.action.is_change()) {
        return Ok(());
    }
    if !is_elevated() {
        bail!("cannot change the environment of the machine: {ELEVATION_HINT}");
    }
    let written = write(environment, &plans);
    // also after an error, which may have come after the first changes
    registry::announce();
    written?;
    if let Some(plan) = self::plans(environment)
        .iter()
        .find(|plan| plan.action != ResourceAction::Noop)
    {
        bail!("{} is {} after the change", describe(plan), plan.current);
    }
    info!("windows-environment: programs that are already running keep the old environment");
    Ok(())
}

#[cfg(windows)]
fn describe(plan: &ResourcePlan) -> String {
    if plan.id.kind == PATH_ENTRY {
        format!("Path entry {}", plan.id.name)
    } else {
        plan.id.name.clone()
    }
}

#[cfg(windows)]
fn write(environment: &Environment, plans: &[ResourcePlan]) -> Result<()> {
    let changes = |kind: &str, name: &str| {
        plans
            .iter()
            .any(|plan| plan.id.kind == kind && plan.id.name == name && plan.action.is_change())
    };
    for (name, value) in &environment.variables {
        if !changes(VARIABLE, name) {
            continue;
        }
        match value {
            Some(value) => registry::write(name, value, has_reference(value)),
            None => registry::remove(name),
        }
        .map_err(|error| err!("cannot change {name}: {error}"))?;
    }
    if !environment
        .path
        .iter()
        .any(|entry| changes(PATH_ENTRY, entry))
    {
        return Ok(());
    }
    // Read again, so that what an installer added in the meantime stays.
    let stored = registry::read("Path").map_err(|error| err!("cannot read Path: {error}"))?;
    let mut path = MachinePath::from_stored(stored)?;
    let added = path.add_all(&environment.path, |text| expand(environment, text))?;
    if !added.contains(&true) {
        return Ok(());
    }
    registry::write("Path", &path.value, path.expands)
        .map_err(|error| err!("cannot change Path: {error}"))
}

#[cfg(windows)]
mod registry {
    use std::ffi::OsStr;
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, REG_EXPAND_SZ, REG_SZ, RRF_NOEXPAND, RRF_RT_ANY, RegDeleteKeyValueW,
        RegGetValueW, RegSetKeyValueW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    use super::Stored;
    use crate::windows_security::wide;

    fn key() -> io::Result<Vec<u16>> {
        wide(OsStr::new(
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ))
    }

    fn result(status: u32) -> io::Result<()> {
        if status == ERROR_SUCCESS {
            return Ok(());
        }
        Err(io::Error::from_raw_os_error(status as i32))
    }

    pub(super) fn read(name: &str) -> io::Result<Stored> {
        let key = key()?;
        let name = wide(OsStr::new(name))?;
        let mut buffer = vec![0u16; 1024];
        loop {
            let mut kind = 0;
            let mut size = (buffer.len() * 2) as u32;
            // SAFETY: the names are NUL-terminated, and the buffer has the given size in bytes
            let status = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_ANY | RRF_NOEXPAND,
                    &mut kind,
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match status {
                ERROR_FILE_NOT_FOUND => return Ok(Stored::Missing),
                ERROR_MORE_DATA => {
                    // it can have grown since, so this also makes room by itself
                    let length = (size as usize).div_ceil(2).max(buffer.len() * 2);
                    buffer.resize(length, 0);
                    continue;
                }
                status => result(status)?,
            }
            if kind != REG_SZ && kind != REG_EXPAND_SZ {
                return Ok(Stored::Other);
            }
            let text = &buffer[..size as usize / 2];
            let end = text
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(text.len());
            return Ok(match String::from_utf16(&text[..end]) {
                Ok(value) => Stored::Text {
                    value,
                    expands: kind == REG_EXPAND_SZ,
                },
                Err(_) => Stored::Other,
            });
        }
    }

    pub(super) fn write(name: &str, value: &str, expands: bool) -> io::Result<()> {
        let key = key()?;
        let name = wide(OsStr::new(name))?;
        let value = wide(OsStr::new(value))?;
        // SAFETY: the texts are NUL-terminated, and the value has the given size in bytes
        result(unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                if expands { REG_EXPAND_SZ } else { REG_SZ },
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        })
    }

    pub(super) fn remove(name: &str) -> io::Result<()> {
        let key = key()?;
        let name = wide(OsStr::new(name))?;
        // SAFETY: the names are NUL-terminated
        result(unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr()) })
    }

    /// Tells the desktop, so that the programs it starts from now on get the new environment.
    pub(super) fn announce() {
        let Ok(what) = wide(OsStr::new("Environment")) else {
            return;
        };
        // SAFETY: the text is NUL-terminated and outlives the call, and no result is asked for
        let sent = unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                what.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                1000,
                null_mut(),
            )
        };
        if sent == 0 {
            debug!(
                "cannot tell running programs about the environment: {}",
                io::Error::last_os_error()
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // These only look at the computer.

        #[test]
        fn reads_the_environment_of_this_machine() {
            let environment = super::super::Environment::default();
            let expand = |text: &str| super::super::expand(&environment, text);
            let path = super::super::MachinePath::from_stored(read("pAtH").unwrap()).unwrap();
            let system = expand(r"%SystemRoot%\System32");
            assert!(!system.contains('%'));
            assert!(path.lists(&system, expand));
            // Without a value of the machine, removing it leaves the one that Windows sets.
            if read("SystemRoot").unwrap() == Stored::Missing {
                let environment = super::super::Environment {
                    variables: vec![("SystemRoot".to_string(), None)],
                    ..Default::default()
                };
                assert_eq!(
                    super::super::expand(&environment, r"%SystemRoot%\System32"),
                    system
                );
            }
            assert_eq!(read("MISE_NO_SUCH_VARIABLE").unwrap(), Stored::Missing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str, expands: bool) -> io::Result<Stored> {
        Ok(Stored::Text {
            value: value.to_string(),
            expands,
        })
    }

    #[test]
    fn plans_variables() {
        use ResourceAction::*;
        for (desired, stored, expected) in [
            (Some("a"), Ok(Stored::Missing), Create),
            (Some("a"), text("a", false), Noop),
            (Some("a"), text("a", true), Noop),
            (Some("a"), text("A", false), Update),
            (Some("a"), Ok(Stored::Other), Update),
            // without the other type, Windows would leave the name in the value
            (Some("%TEMP%"), text("%TEMP%", false), Update),
            (Some("%TEMP%"), text("%TEMP%", true), Noop),
            (None, Ok(Stored::Missing), Noop),
            (None, text("a", false), Remove),
            (Some("a"), Err(io::Error::other("denied")), Unknown),
        ] {
            let plan = variable_plan("X", desired, &stored);
            assert_eq!(plan.action, expected, "{desired:?} {stored:?}");
        }
    }

    fn expand(text: &str) -> String {
        let lookup = |name: &str| {
            Some(match name {
                "ProgramFiles" => r"C:\Program Files".to_string(),
                "LITERAL" => r"%ProgramFiles%\sdk".to_string(),
                "SEVERAL" => r"C:\one;C:\two".to_string(),
                "LONG" => "x".repeat(1000),
                "WIDE" => format!(r"C:\{}", "工具".repeat(90)),
                "QUOTE" => "\"C:\\q".to_string(),
                _ => return None,
            })
        };
        expand_with(text, &lookup)
    }

    fn path(value: &str, expands: bool) -> MachinePath {
        MachinePath {
            value: value.to_string(),
            expands,
        }
    }

    #[test]
    fn replaces_names() {
        for (text, expected) in [
            (r"%ProgramFiles%\a;%NOPE%\x", r"C:\Program Files\a;%NOPE%\x"),
            ("100%", "100%"),
            // as ExpandEnvironmentStrings does
            ("%NOPE%ProgramFiles%", r"%NOPEC:\Program Files"),
            (r"%LITERAL%\bin", r"%ProgramFiles%\sdk\bin"),
            ("", ""),
        ] {
            assert_eq!(expand(text), expected, "{text}");
        }
        assert!(expand(&"%LONG%".repeat(100)).len() < 40_000);
    }

    #[test]
    fn finds_entries_of_the_path() {
        let path = path(
            r#"C:\Windows;;"C:\a;b\";%ProgramFiles%\Git\cmd;C:\Tools\;%NOPE%\x"#,
            true,
        );
        for entry in [
            r"c:\windows",
            "C:/Tools",
            r"C:\Tools\",
            r"%ProgramFiles%\Git\cmd",
            r"C:\Program Files\Git\cmd\",
            r"%nope%\x",
        ] {
            assert!(path.lists(entry, expand), "{entry}");
        }
        for entry in [r"C:\Tool", r"C:\a", r"b\", r"C:\Windows\System32"] {
            assert!(!path.lists(entry, expand), "{entry}");
        }
    }

    #[test]
    fn a_name_can_stand_for_several_directories() {
        let mut machine = path(r"%SEVERAL%;C:\Windows", true);
        assert!(machine.lists(r"C:\one", expand));
        assert!(machine.lists(r"C:\two\", expand));
        assert!(!machine.add("%SEVERAL%", expand));
        let mut machine = path(r"C:\one", true);
        assert!(machine.add("%SEVERAL%", expand));
        assert!(machine.lists("%SEVERAL%", expand));
    }

    #[test]
    fn refuses_a_path_with_an_open_quote() {
        let stored = |value| MachinePath::from_stored(text(value, true).unwrap());
        assert!(stored("\"C:\\a").is_err());
        assert!(stored("\"C:\\a;b\";C:\\c").is_ok());
    }

    #[test]
    fn plans_only_entries_that_are_found_afterwards() {
        let action = |stored: &str, entry: &str| {
            let stored = text(stored, true).map_err(Into::into);
            path_plans(&[entry.to_string()], stored, expand)[0].action
        };
        // too long in bytes, but not in the units that Windows counts
        let wide = r"%WIDE%\d;".repeat(100);
        assert_eq!(action(&wide, r"%WIDE%\sdk"), ResourceAction::Create);
        let long = "%LONG%;".repeat(100);
        assert_eq!(action(&long, r"%LONG%\sdk"), ResourceAction::Unknown);
        assert_eq!(action("%QUOTE%", r"C:\a"), ResourceAction::Unknown);
    }

    #[test]
    fn a_drive_is_not_its_root() {
        assert!(!path("C:", true).lists(r"C:\", expand));
        assert!(!path(r"C:\", true).lists("C:", expand));
        assert!(path(r"C:\", true).lists("c:/", expand));
    }

    #[test]
    fn names_in_a_path_that_does_not_expand_lead_nowhere() {
        let mut path = path(r"C:\a;%ProgramFiles%\b", false);
        assert!(path.lists(r"C:\A", expand));
        assert!(!path.lists(r"C:\Program Files\b", expand));
        // the entry that is there works once the type changes
        assert!(path.add(r"%ProgramFiles%\b", expand));
        assert!(path.expands);
        assert_eq!(path.value, r"C:\a;%ProgramFiles%\b");
        assert!(path.lists(r"C:\Program Files\b", expand));
        assert!(!path.add(r"%ProgramFiles%\b", expand));
    }

    #[test]
    fn adds_entries_at_the_end() {
        let mut machine = path(r"C:\a;;C:\b;", false);
        assert!(!machine.add(r"c:\B\", expand));
        assert!(machine.add(r"C:\c", expand));
        assert_eq!(machine.value, r"C:\a;;C:\b;C:\c");
        assert!(!machine.expands);
        let mut empty = path("", true);
        empty.add(r"C:\c", expand);
        assert_eq!(empty.value, r"C:\c");
    }

    #[test]
    fn plans_each_directory_once() {
        let entries = [
            r"%ProgramFiles%\LLVM",
            r"C:\Program Files\LLVM",
            r"C:\Windows",
        ]
        .map(str::to_string);
        let actions = |stored| {
            path_plans(&entries, stored, expand)
                .iter()
                .map(|plan| plan.action)
                .collect::<Vec<_>>()
        };
        use ResourceAction::*;
        let stored = text(r"C:\Windows", true).map_err(Into::into);
        assert_eq!(actions(stored), [Create, Noop, Noop]);
        let stored = text(&"a".repeat(MAX_VALUE - 5), true).map_err(Into::into);
        assert_eq!(actions(stored), [Unknown; 3]);
        // only the last one does not fit, but none is written
        let stored = text(&"a".repeat(MAX_VALUE - 25), true).map_err(Into::into);
        assert_eq!(actions(stored), [Unknown; 3]);
        // never replaced by one with only the declared entries
        for stored in [Ok(Stored::Missing), Ok(Stored::Other)] {
            assert_eq!(actions(stored), [Unknown; 3]);
        }
    }

    #[test]
    fn refuses_what_windows_does_not_take() {
        validate_variable("CARGO_HOME", Some(r"W:\cargo")).unwrap();
        validate_variable("ProgramFiles(x86)", None).unwrap();
        for (name, value) in [
            ("", Some("a")),
            ("A=B", Some("a")),
            ("PATH", Some(r"C:\a")),
            ("path", None),
            ("A", Some("")),
            ("A", Some("a\0b")),
        ] {
            assert!(
                validate_variable(name, value).is_err(),
                "{name:?} {value:?}"
            );
        }
        assert!(validate_variable("A", Some(&"a".repeat(MAX_VALUE + 1))).is_err());

        for entry in [
            r"C:\tools",
            "C:/tools",
            r"\\server\share",
            r"%ProgramFiles%\x",
        ] {
            validate_path_entry(entry).unwrap();
        }
        for entry in ["", "tools", r"\tools", "C:tools", r"C:\a;C:\b", "\"C:\\a\""] {
            assert!(validate_path_entry(entry).is_err(), "{entry:?}");
        }
    }

    #[test]
    fn a_percent_sign_alone_is_no_reference() {
        for (value, expected) in [
            (r"%SDK%\bin", true),
            (r"C:\a%b%", true),
            ("%%SDK%", true),
            (r"C:\100%", false),
            ("a%%b", false),
            ("", false),
        ] {
            assert_eq!(has_reference(value), expected, "{value}");
        }
    }

    #[test]
    fn refuses_a_variable_in_two_cases() {
        let names = |names: [&str; 2]| validate_names(names.map(str::to_string).iter());
        assert!(names(["JAVA_HOME", "Java_Home"]).is_err());
        assert!(names(["JAVA_HOME", "JAVA_HOME2"]).is_ok());
    }

    #[test]
    fn merges_roots() {
        let environment = |value: &str, path: &str| Environment {
            variables: vec![("A".to_string(), Some(value.to_string()))],
            path: vec![path.to_string()],
        };
        let mut merged = environment("1", r"C:\a");
        merged.merge_root(environment("1", r"c:\A\")).unwrap();
        assert_eq!(merged, environment("1", r"C:\a"));
        merged.merge_root(environment("1", r"C:\b")).unwrap();
        assert_eq!(merged.path, [r"C:\a", r"C:\b"]);
        assert!(merged.merge_root(environment("2", r"C:\a")).is_err());
    }

    #[test]
    fn false_removes_a_variable() {
        use WindowsEnvironmentValue::*;
        assert_eq!(variable_value(Boolean(false)), None);
        assert_eq!(variable_value(Boolean(true)).as_deref(), Some("true"));
        assert_eq!(variable_value(Integer(1)).as_deref(), Some("1"));
        assert_eq!(
            variable_value(String("false".to_string())).as_deref(),
            Some("false")
        );
    }
}
