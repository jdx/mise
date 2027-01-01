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
            for (name, value) in bootstrap.windows.environment.variables {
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
#[cfg(any(windows, test))]
fn same_name(a: &str, b: &str) -> bool {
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
    value.contains('%')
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

#[cfg(any(windows, test))]
fn path_plan(
    entry: &str,
    stored: &io::Result<Stored>,
    expand: impl Fn(&str) -> String,
) -> ResourcePlan {
    let (current, action) = match stored {
        Ok(Stored::Text { value, .. }) if lists(value, entry, expand) => {
            ("present".to_string(), ResourceAction::Noop)
        }
        Ok(Stored::Text { .. }) => ("missing".to_string(), ResourceAction::Create),
        // Every Windows has a Path. Writing a new one over what mise cannot read would break it.
        Ok(other) => (
            format!("unknown (the Path of this machine is {})", other.describe()),
            ResourceAction::Unknown,
        ),
        Err(error) => (format!("unknown ({error})"), ResourceAction::Unknown),
    };
    ResourcePlan::new(
        ResourceId::new(PATH_ENTRY, entry),
        current,
        "present",
        action,
    )
}

/// Whether this `Path` has the directory, as written or once its variables are replaced.
#[cfg(any(windows, test))]
fn lists(path: &str, entry: &str, expand: impl Fn(&str) -> String) -> bool {
    split_path(path).any(|other| {
        comparable(other) == comparable(entry)
            || comparable(&expand(other)) == comparable(&expand(entry))
    })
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
    entry
        .replace('"', "")
        .replace('/', "\\")
        .trim()
        .trim_end_matches('\\')
        .to_lowercase()
}

/// This `Path` with the entries at its end. The rest stays as it is.
#[cfg(any(windows, test))]
fn with_entries(path: &str, entries: &[&str]) -> String {
    let mut path = path.trim_end_matches(';').to_string();
    for entry in entries {
        if !path.is_empty() {
            path.push(';');
        }
        path.push_str(entry);
    }
    path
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
        let stored = registry::read("Path");
        plans.extend(
            environment
                .path
                .iter()
                .map(|entry| path_plan(entry, &stored, registry::expand)),
        );
    }
    let elevated = crate::windows_security::is_elevated();
    for plan in &mut plans {
        plan.needs_sudo = plan.action.is_change() && !elevated;
    }
    plans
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
            ResourceAction::Unknown => bail!("cannot read {what}: {}", plan.current),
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
    let Stored::Text { value, expands } = stored else {
        bail!("the Path of this machine is {}", stored.describe());
    };
    let missing = environment
        .path
        .iter()
        .map(String::as_str)
        .filter(|entry| !lists(&value, entry, registry::expand))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    let path = with_entries(&value, &missing);
    check_length("Path", &path)?;
    let expands = expands || missing.iter().any(|entry| has_reference(entry));
    registry::write("Path", &path, expands).map_err(|error| err!("cannot change Path: {error}"))
}

#[cfg(windows)]
mod registry {
    use std::ffi::OsStr;
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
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

    /// The text with the variables of this process in it. Unknown ones stay as they are.
    pub(super) fn expand(text: &str) -> String {
        let Ok(source) = wide(OsStr::new(text)) else {
            return text.to_string();
        };
        // SAFETY: the text is NUL-terminated, and no buffer only asks for the size
        let length = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), null_mut(), 0) };
        let mut buffer = vec![0u16; length as usize];
        // SAFETY: the buffer has the given length
        let written =
            unsafe { ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), length) };
        if written == 0 || written > length {
            return text.to_string();
        }
        String::from_utf16_lossy(&buffer[..written as usize - 1])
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
            let Stored::Text { value, .. } = read("pAtH").unwrap() else {
                panic!("no Path");
            };
            let system = expand(r"%SystemRoot%\System32");
            assert!(!system.contains('%'));
            assert!(super::super::lists(&value, &system, expand));
            assert_eq!(read("MISE_NO_SUCH_VARIABLE").unwrap(), Stored::Missing);
        }

        #[test]
        fn leaves_unknown_variables_in_the_text() {
            assert_eq!(expand("%MISE_NO_SUCH_VARIABLE%"), "%MISE_NO_SUCH_VARIABLE%");
            assert_eq!(expand(""), "");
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

    #[test]
    fn finds_entries_of_the_path() {
        let path = r#"C:\Windows;;"C:\a;b\";%ProgramFiles%\Git\cmd;C:\Tools\"#;
        let expand = |text: &str| text.replace("%ProgramFiles%", r"C:\Program Files");
        let action = |entry| path_plan(entry, &text(path, true), expand).action;
        for entry in [
            r"c:\windows",
            "C:/Tools",
            r"C:\Tools\",
            r"%ProgramFiles%\Git\cmd",
            r"C:\Program Files\Git\cmd\",
        ] {
            assert_eq!(action(entry), ResourceAction::Noop, "{entry}");
        }
        for entry in [r"C:\Tool", r"C:\a", r"b\", r"C:\Windows\System32"] {
            assert_eq!(action(entry), ResourceAction::Create, "{entry}");
        }
        // never replaced by one with only the declared entries
        for stored in [Ok(Stored::Missing), Ok(Stored::Other)] {
            let plan = path_plan(r"C:\Tools", &stored, expand);
            assert_eq!(plan.action, ResourceAction::Unknown);
        }
    }

    #[test]
    fn adds_entries_at_the_end() {
        assert_eq!(with_entries(r"C:\a;;C:\b;", &["C:\\c"]), r"C:\a;;C:\b;C:\c");
        assert_eq!(with_entries("", &["C:\\c", "C:\\d"]), r"C:\c;C:\d");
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
