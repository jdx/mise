//! Owners and access control lists of Windows files, and what this process may do to them.
//!
//! A security descriptor is read and written as SDDL, Windows' text form of it, so the only
//! binary structures here are the ones Windows allocates and frees itself.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock, PoisonError};

use jdx_err::{Result, WrapErr, bail};
use mise_config::managed_files::{Acl, AclAccess};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_OWNER,
    ERROR_NONE_MAPPED, ERROR_PRIVILEGE_NOT_HELD, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LUID,
    LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACL, AccessCheck, AdjustTokenPrivileges, CheckTokenMembership, CreatePrivateObjectSecurityEx,
    DACL_SECURITY_INFORMATION, DestroyPrivateObjectSecurity, DuplicateToken, GENERIC_MAPPING,
    GROUP_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
    LUID_AND_ATTRIBUTES, LookupAccountNameW, LookupAccountSidW, LookupPrivilegeValueW,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_PRIVILEGE_ENABLED, SECURITY_ATTRIBUTES, SEF_AVOID_OWNER_CHECK, SEF_AVOID_PRIVILEGE_CHECK,
    SEF_DACL_AUTO_INHERIT, SecurityIdentification, SidTypeAlias, SidTypeGroup, SidTypeUser,
    SidTypeWellKnownGroup, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TOKEN_USER, TokenUser, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(crate) const READ_CONTROL: u32 = 0x0002_0000;
pub(crate) const WRITE_DAC: u32 = 0x0004_0000;
pub(crate) const WRITE_OWNER: u32 = 0x0008_0000;
pub(crate) const DELETE: u32 = 0x0001_0000;
pub(crate) const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// Full access for the owner alone, for a file or directory until it gets its own list.
const OWNER_ONLY: &str = "D:P(A;;FA;;;OW)";

/// The access that lets an account turn a directory into a link, or a link into another one:
/// `FILE_WRITE_DATA`, `FILE_WRITE_ATTRIBUTES`, `DELETE`, `WRITE_DAC`, `WRITE_OWNER`, and the
/// generic rights that contain them.
const RETARGETS: u32 = 0x2 | 0x100 | DELETE | WRITE_DAC | WRITE_OWNER | 0x1000_0000 | 0x4000_0000;

const LOCAL_SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// Stands for whoever owns the file, in an entry of its access list.
const OWNER_RIGHTS: &str = "S-1-3-4";
/// Stands for whoever creates something in a directory, in an inherited entry.
const CREATOR_OWNER: &str = "S-1-3-0";

/// An account's security identifier in its `S-1-...` form.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Sid(String);

impl Sid {
    /// The account called `name`, or the one a `S-1-...` identifier names, which is taken as
    /// given even when no account has it. `None` when there is no such account.
    pub(crate) fn lookup(name: &str) -> Result<Option<Self>> {
        if Self::is_written(name) {
            return Ok(Some(
                Self::parse(name).wrap_err_with(|| format!("'{name}' is not a valid SID"))?,
            ));
        }
        let wide_name = wide(OsStr::new(name))?;
        let mut sid = vec![];
        let mut domain = vec![];
        loop {
            let mut sid_len = std::mem::size_of_val(sid.as_slice()) as u32;
            let mut domain_len = domain.len() as u32;
            let mut kind = 0;
            // SAFETY: the buffers have the lengths passed, and `u32` aligns a SID
            let found = unsafe {
                LookupAccountNameW(
                    null(),
                    wide_name.as_ptr(),
                    sid.as_mut_ptr() as PSID,
                    &mut sid_len,
                    domain.as_mut_ptr(),
                    &mut domain_len,
                    &mut kind,
                )
            } != 0;
            if found {
                // A computer or domain has a SID too, but cannot be given access.
                return Ok([
                    SidTypeUser,
                    SidTypeGroup,
                    SidTypeAlias,
                    SidTypeWellKnownGroup,
                ]
                .contains(&kind)
                // SAFETY: the call filled the buffer with a valid SID
                .then(|| unsafe { Self::from_raw(sid.as_mut_ptr() as PSID) })
                .transpose()?);
            }
            // SAFETY: reads this thread's last error
            match unsafe { GetLastError() } {
                ERROR_NONE_MAPPED => return Ok(None),
                ERROR_INSUFFICIENT_BUFFER if sid.is_empty() => {
                    sid = vec![0u32; (sid_len as usize).div_ceil(4)];
                    domain = vec![0u16; domain_len as usize];
                }
                error => {
                    return Err(io::Error::from_raw_os_error(error as i32))
                        .wrap_err_with(|| format!("failed to look up the account '{name}'"));
                }
            }
        }
    }

    /// A SID written as `S-1-...` or as one of SDDL's two-letter names, such as `BA`.
    fn parse(text: &str) -> io::Result<Self> {
        let text = wide(OsStr::new(text))?;
        let mut sid = null_mut();
        // SAFETY: the string is NUL-terminated; Windows allocates the SID, freed below
        check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) })?;
        // SAFETY: the call succeeded, so the pointer is a valid SID
        let parsed = unsafe { Self::from_raw(sid) };
        // SAFETY: allocated by ConvertStringSidToSidW
        unsafe { LocalFree(sid) };
        parsed
    }

    /// # Safety
    /// `sid` points to a valid SID.
    pub(crate) unsafe fn from_raw(sid: PSID) -> io::Result<Self> {
        let mut text = null_mut();
        // SAFETY: the caller vouches for the SID; Windows allocates the text
        check(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
        // SAFETY: a successful call returns a NUL-terminated string to free
        Ok(Self(unsafe { take_string(text) }))
    }

    /// Call `use_it` with the SID in the form that Windows functions take.
    pub(crate) fn with_raw<T>(&self, use_it: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
        let text = wide(OsStr::new(&self.0))?;
        let mut sid = null_mut();
        // SAFETY: as in `parse`
        check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) })?;
        let result = use_it(sid);
        // SAFETY: allocated by ConvertStringSidToSidW
        unsafe { LocalFree(sid) };
        result
    }

    pub(crate) fn administrators() -> Self {
        Self(ADMINISTRATORS.to_string())
    }

    /// Whether `text` reads as an identifier, and not as a name.
    pub(crate) fn is_written(text: &str) -> bool {
        text.get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("S-1-"))
    }

    /// Whether the account comes with Windows, as Administrator and Users do. Those that are
    /// made later are numbered from 1000.
    pub(crate) fn is_built_in(&self) -> bool {
        match self.0.strip_prefix("S-1-5-21-") {
            Some(numbers) => numbers
                .rsplit('-')
                .next()
                .and_then(|number| number.parse::<u32>().ok())
                .is_some_and(|number| number < 1000),
            None => true,
        }
    }

    /// The account's name as a person writes it, or the SID when it has none. The domain is
    /// left out for built-in and local accounts.
    pub(crate) fn name(&self) -> String {
        self.lookup_name().unwrap_or_else(|| self.0.clone())
    }

    fn lookup_name(&self) -> Option<String> {
        let text = wide(OsStr::new(&self.0)).ok()?;
        let mut sid = null_mut();
        // SAFETY: as in `parse`
        check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) }).ok()?;
        // Longer than any account or domain name.
        let (mut name, mut domain) = ([0u16; 512], [0u16; 512]);
        let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
        let mut kind = 0;
        // SAFETY: the buffers have the lengths passed, and the SID is valid
        let found = unsafe {
            LookupAccountSidW(
                null(),
                sid,
                name.as_mut_ptr(),
                &mut name_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            )
        } != 0;
        // SAFETY: allocated by ConvertStringSidToSidW
        unsafe { LocalFree(sid) };
        if !found {
            return None;
        }
        let name = String::from_utf16_lossy(&name[..name_len as usize]);
        let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
        // S-1-5-32 are the built-in groups, and S-1-5-<n> alone the well-known accounts.
        let built_in = self.0.starts_with("S-1-5-32-") || self.0.matches('-').count() < 4;
        let local = std::env::var("COMPUTERNAME")
            .is_ok_and(|computer| computer.eq_ignore_ascii_case(&domain));
        Some(if domain.is_empty() || built_in || local {
            name
        } else {
            format!("{domain}\\{name}")
        })
    }

    #[cfg(test)]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// The account this process runs as.
    pub(crate) fn current_user() -> io::Result<Self> {
        let token = ProcessToken::open(TOKEN_QUERY)?;
        // A TOKEN_USER followed by its SID, which is at most 68 bytes long
        let mut buffer = [0u64; 32];
        let mut length = 0;
        // SAFETY: the buffer is as long as stated, and `u64` aligns a TOKEN_USER
        check(unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
                &mut length,
            )
        })?;
        // SAFETY: the call wrote a TOKEN_USER whose SID points into the buffer
        unsafe { Self::from_raw((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
    }
}

/// Why a change was refused, and what to do about it.
pub(crate) const ELEVATION_HINT: &str = "it needs administrator rights, and mise does not ask for them on Windows; run it again in a terminal opened with \"Run as administrator\"";

/// Whether this process has administrator rights: run "as administrator", as a service with
/// them, or over SSH as an administrator.
///
/// `TokenElevation` does not say so: it is also set for a service that runs as a standard user,
/// for the privilege to impersonate that Windows gives every service.
pub(crate) fn is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| is_administrator().unwrap_or(false))
}

/// Whether the Administrators group counts for this process. It does not for an administrator
/// who did not confirm the prompt that Windows shows.
pub(crate) fn is_administrator() -> io::Result<bool> {
    let text = wide(OsStr::new("S-1-5-32-544"))?;
    let mut sid = null_mut();
    // SAFETY: the text is NUL-terminated and `sid` receives the result
    check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) })?;
    let mut member = 0;
    // SAFETY: the SID is valid, and no token stands for the one this process runs with
    let checked = check(unsafe { CheckTokenMembership(null_mut(), sid, &mut member) });
    // SAFETY: allocated by ConvertStringSidToSidW
    unsafe { LocalFree(sid) };
    checked.map(|()| member != 0)
}

struct ProcessToken(HANDLE);

impl ProcessToken {
    fn open(access: u32) -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: the pseudo-handle of this process needs no release
        check(unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) })?;
        Ok(Self(token))
    }
}

impl Drop for ProcessToken {
    fn drop(&mut self) {
        // SAFETY: the handle is open and closed once
        unsafe { CloseHandle(self.0) };
    }
}

/// While it lives, an elevated process may read and change files whose access list leaves
/// administrators out, and give a file any owner, as root can on Unix. Windows gives
/// administrators these privileges turned off. They are off again after it, so the commands
/// mise starts do not inherit them.
pub(crate) struct BackupPrivileges(());

/// The privileges belong to the process, so they stay on until the last of the values that need
/// them is dropped.
struct HeldPrivileges {
    holders: usize,
    /// What restores them.
    previous: Vec<TOKEN_PRIVILEGES>,
}

static HELD_PRIVILEGES: Mutex<HeldPrivileges> = Mutex::new(HeldPrivileges {
    holders: 0,
    previous: vec![],
});

impl BackupPrivileges {
    pub(crate) fn enable() -> Self {
        let mut held = HELD_PRIVILEGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.holders += 1;
        if held.holders == 1 && is_elevated() {
            held.previous = ["SeBackupPrivilege", "SeRestorePrivilege"]
                .into_iter()
                .filter_map(|name| match Self::enable_one(name) {
                    Ok(previous) => Some(previous),
                    Err(error) => {
                        debug!("could not turn on {name}: {error}");
                        None
                    }
                })
                .collect();
        }
        Self(())
    }

    /// Turns the privilege on, returning what restores it.
    fn enable_one(name: &str) -> io::Result<TOKEN_PRIVILEGES> {
        let name = wide(OsStr::new(name))?;
        let mut id = LUID::default();
        // SAFETY: the name is NUL-terminated and `id` receives the result
        check(unsafe { LookupPrivilegeValueW(null(), name.as_ptr(), &mut id) })?;
        Self::adjust(&TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: id,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        })
    }

    fn adjust(new: &TOKEN_PRIVILEGES) -> io::Result<TOKEN_PRIVILEGES> {
        let token = ProcessToken::open(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)?;
        // Stays empty when the privilege was on already, and restoring it then does nothing.
        let mut previous = TOKEN_PRIVILEGES::default();
        let mut length = 0;
        // SAFETY: both structures hold the one privilege their size allows
        check(unsafe {
            AdjustTokenPrivileges(
                token.0,
                0,
                new,
                size_of::<TOKEN_PRIVILEGES>() as u32,
                &mut previous,
                &mut length,
            )
        })?;
        Ok(previous)
    }
}

/// Call `change` with a privilege that this process has but that is off, and turn it off again.
pub(crate) fn with_privilege<T>(
    name: &str,
    change: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let previous = BackupPrivileges::enable_one(name)?;
    let result = change();
    if let Err(error) = BackupPrivileges::adjust(&previous) {
        debug!("cannot turn {name} off again: {error}");
    }
    result
}

impl Drop for BackupPrivileges {
    fn drop(&mut self) {
        let mut held = HELD_PRIVILEGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.holders -= 1;
        if held.holders > 0 {
            return;
        }
        for previous in &std::mem::take(&mut held.previous) {
            if let Err(error) = Self::adjust(previous) {
                debug!("could not restore a privilege: {error}");
            }
        }
    }
}

/// The owner and access list to give a file; `None` leaves that part alone.
#[derive(Debug, Default)]
pub(crate) struct DesiredSecurity {
    pub(crate) owner: Option<Sid>,
    pub(crate) access: Option<AccessList>,
}

/// The access list a file is given.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AccessList {
    sddl: String,
    /// Nothing is inherited from the parent directory.
    protected: bool,
}

impl AccessList {
    /// Only what the parent directory passes on.
    #[cfg(test)]
    pub(crate) fn inherited() -> Self {
        Self {
            sddl: "D:".into(),
            protected: false,
        }
    }

    /// Exactly the declared accounts. A directory passes the same list on to its contents.
    fn declared(entries: &[(Sid, AclAccess)], directory: bool) -> Self {
        let flags = inheritance_flags(directory);
        Self {
            sddl: entries
                .iter()
                .fold("D:P".to_string(), |sddl, (Sid(sid), access)| {
                    format!("{sddl}(A;{flags};{:#x};;;{sid})", access_mask(*access))
                }),
            protected: true,
        }
    }

    /// The rights for this user, next to what the directory passes on.
    #[cfg(test)]
    pub(crate) fn inherited_and(rights: &str) -> Self {
        let Sid(user) = Sid::current_user().unwrap();
        Self {
            sddl: format!("D:(A;;{rights};;;{user})"),
            protected: false,
        }
    }

    /// The rights for this user, not passed on, and the entries, both given as text.
    #[cfg(test)]
    pub(crate) fn of_user_and(rights: &str, entries: &str) -> Self {
        let Sid(user) = Sid::current_user().unwrap();
        Self {
            sddl: format!("D:P(A;;{rights};;;{user}){entries}"),
            protected: true,
        }
    }
}

fn inheritance_flags(directory: bool) -> &'static str {
    if directory { "OICI" } else { "" }
}

/// The rights behind each level, as the Windows security dialog grants them: "Read & execute",
/// "Modify", and "Full control".
fn access_mask(access: AclAccess) -> u32 {
    match access {
        AclAccess::Read => 0x0012_00a9,
        AclAccess::Modify => 0x0013_01bf,
        AclAccess::Full => 0x001f_01ff,
    }
}

/// The accounts an entry declares, looked up. An account that does not exist is an error.
pub(crate) fn resolve(
    owner: Option<&str>,
    acl: Option<&Acl>,
    directory: bool,
) -> Result<DesiredSecurity> {
    Ok(DesiredSecurity {
        owner: owner.map(existing_account).transpose()?,
        access: acl
            .map(|acl| resolve_acl(acl).map(|entries| AccessList::declared(&entries, directory)))
            .transpose()?,
    })
}

fn existing_account(name: &str) -> Result<Sid> {
    match Sid::lookup(name)? {
        Some(sid) => Ok(sid),
        None => bail!("account '{name}' does not exist"),
    }
}

fn resolve_acl(acl: &Acl) -> Result<Vec<(Sid, AclAccess)>> {
    let mut entries: Vec<(Sid, AclAccess)> = vec![];
    for (name, access) in acl {
        let sid = existing_account(name)?;
        if entries.iter().any(|(other, _)| *other == sid) {
            bail!("acl names the account '{}' more than once", sid.name());
        }
        entries.push((sid, *access));
    }
    Ok(entries)
}

/// Who owns a file and who may access it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileSecurity {
    /// `None` when the file has no owner, which a normal file never lacks.
    owner: Option<Sid>,
    protected: bool,
    /// `None` when the file has no access list at all, which gives everyone full access.
    entries: Option<Vec<AccessEntry>>,
}

/// One entry of an access list.
#[derive(Clone, Debug, Eq, PartialEq)]
struct AccessEntry {
    sddl: String,
    /// An entry that gives access, not one that denies or audits it or that has a condition.
    allows: bool,
    flags: String,
    mask: Option<u32>,
    account: Option<Sid>,
}

impl AccessEntry {
    fn parse(sddl: &str) -> Self {
        let mut fields = sddl.split(';');
        let mut next = || fields.next().unwrap_or_default();
        let (kind, flags, rights, _, _, account) = (next(), next(), next(), next(), next(), next());
        Self {
            allows: kind == "A",
            flags: flags.to_string(),
            mask: rights_mask(rights),
            account: Sid::parse(account).ok(),
            sddl: format!("({sddl})"),
        }
    }

    fn has_flag(&self, flag: &str) -> bool {
        self.flags
            .as_bytes()
            .chunks(2)
            .any(|chunk| chunk == flag.as_bytes())
    }

    /// The entry as one of the file's own, no longer marked as inherited.
    fn as_own(&self) -> String {
        let flags = self
            .flags
            .as_bytes()
            .chunks(2)
            .filter(|flag| flag != b"ID")
            .flatten()
            .map(|byte| char::from(*byte))
            .collect::<String>();
        self.sddl
            .replacen(&format!(";{};", self.flags), &format!(";{flags};"), 1)
    }

    fn describe(&self) -> String {
        let account = match &self.account {
            Some(sid) => sid.name(),
            None => return self.sddl.clone(),
        };
        let level = [AclAccess::Read, AclAccess::Modify, AclAccess::Full]
            .into_iter()
            .find(|access| self.mask == Some(access_mask(*access)));
        match (level, self.mask) {
            (Some(level), _) if self.allows => format!("{account}={}", level.as_str()),
            (_, Some(mask)) if self.allows => format!("{account}={mask:#x}"),
            _ => self.sddl.clone(),
        }
    }
}

/// The access rights SDDL writes as a number or as two-letter names.
fn rights_mask(rights: &str) -> Option<u32> {
    if let Some(hex) = rights.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok();
    }
    if !rights.is_ascii() || !rights.len().is_multiple_of(2) {
        return None;
    }
    rights.as_bytes().chunks(2).try_fold(0, |mask, name| {
        Some(
            mask | match name {
                b"FA" => 0x001f_01ff,
                b"FR" => 0x0012_0089,
                b"FW" => 0x0012_0116,
                b"FX" => 0x0012_00a0,
                b"GA" => 0x1000_0000,
                b"GX" => 0x2000_0000,
                b"GW" => 0x4000_0000,
                b"GR" => 0x8000_0000,
                b"SD" => DELETE,
                b"RC" => READ_CONTROL,
                b"WD" => WRITE_DAC,
                b"WO" => WRITE_OWNER,
                b"CC" => 0x1,
                b"DC" => 0x2,
                b"LC" => 0x4,
                b"SW" => 0x8,
                b"RP" => 0x10,
                b"WP" => 0x20,
                b"DT" => 0x40,
                b"LO" => 0x80,
                b"CR" => 0x100,
                _ => return None,
            },
        )
    })
}

impl FileSecurity {
    /// Read them from a handle opened with `READ_CONTROL`.
    pub(crate) fn read(file: &File) -> io::Result<Self> {
        let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        read_sddl(file, information).map(|sddl| Self::parse(&sddl))
    }

    /// Parse `O:<owner>D:<flags>(<entry>)...`.
    fn parse(sddl: &str) -> Self {
        let (owner, dacl) = sddl.split_once("D:").unwrap_or((sddl, ""));
        let (flags, entries) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
        let mut parsed = vec![];
        // A condition or an attribute puts parentheses inside an entry.
        let (mut depth, mut start) = (0, 0);
        for (index, character) in entries.char_indices() {
            match character {
                '(' => {
                    depth += 1;
                    if depth == 1 {
                        start = index + 1;
                    }
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        parsed.push(AccessEntry::parse(&entries[start..index]));
                    }
                }
                _ => {}
            }
        }
        let no_list = !sddl.contains("D:") || flags.contains("NO_ACCESS_CONTROL");
        Self {
            owner: owner.strip_prefix("O:").and_then(|o| Sid::parse(o).ok()),
            protected: !no_list && flags.contains('P'),
            entries: (!no_list).then_some(parsed),
        }
    }

    /// Whether it inherits nothing.
    pub(crate) fn is_protected(&self) -> bool {
        self.protected || self.entries.is_none()
    }

    pub(crate) fn owner(&self) -> Option<&Sid> {
        self.owner.as_ref()
    }

    /// Whether the owner and access list are the declared ones. An account that does not exist
    /// cannot match.
    pub(crate) fn matches(
        &self,
        owner: Option<&str>,
        acl: Option<&Acl>,
        directory: bool,
    ) -> Result<bool> {
        if let Some(owner) = owner
            && Sid::lookup(owner)?.as_ref() != self.owner()
        {
            return Ok(false);
        }
        let Some(acl) = acl else {
            return Ok(true);
        };
        for name in acl.keys() {
            if Sid::lookup(name)?.is_none() {
                return Ok(false);
            }
        }
        Ok(self.grants_exactly(&resolve_acl(acl)?, directory))
    }

    fn grants_exactly(&self, declared: &[(Sid, AclAccess)], directory: bool) -> bool {
        let Some(entries) = &self.entries else {
            return false;
        };
        self.protected
            && entries.len() == declared.len()
            && declared.iter().all(|(sid, access)| {
                entries.iter().any(|entry| {
                    entry.allows
                        && entry.flags == inheritance_flags(directory)
                        && entry.mask == Some(access_mask(*access))
                        && entry.account.as_ref() == Some(sid)
                })
            })
    }

    /// The entries that the parent directory does not pass on again. A list that inherits nothing
    /// can still hold entries marked as inherited, from before it was protected.
    fn own_entries<'a>(
        &self,
        entries: &'a [AccessEntry],
    ) -> impl Iterator<Item = &'a AccessEntry> + use<'a> {
        let protected = self.protected;
        entries
            .iter()
            .filter(move |entry| protected || !entry.has_flag("ID"))
    }

    /// The access list to give a file that replaces this one: its own entries, with what the
    /// parent directory passes on unless this file inherits nothing.
    pub(crate) fn access(&self) -> AccessList {
        let Some(entries) = &self.entries else {
            return AccessList {
                sddl: "D:NO_ACCESS_CONTROL".into(),
                protected: false,
            };
        };
        AccessList {
            sddl: self
                .own_entries(entries)
                .fold("D:".to_string(), |sddl, entry| sddl + &entry.as_own()),
            protected: self.protected,
        }
    }

    /// Whether an account other than `user` and the ones that run Windows can turn the file
    /// into a link or point the link it is elsewhere.
    fn others_can_retarget(&self, user: &Sid) -> bool {
        let trusted = |sid: &Sid| {
            sid == user || [LOCAL_SYSTEM, ADMINISTRATORS, TRUSTED_INSTALLER].contains(&&*sid.0)
        };
        !self.owner.as_ref().is_some_and(trusted)
            || self.entries.as_ref().is_none_or(|entries| {
                entries.iter().any(|entry| {
                    // A denial takes access away.
                    !entry.sddl.starts_with("(D;")
                        && !entry.has_flag("IO")
                        && entry.mask.is_none_or(|mask| mask & RETARGETS != 0)
                        && !entry.account.as_ref().is_some_and(|sid| {
                            trusted(sid) || [OWNER_RIGHTS, CREATOR_OWNER].contains(&&*sid.0)
                        })
                })
            })
    }

    /// A SYSTEM task must never trust a user-owned file, even one the
    /// current user owns. On ancestors, creating a sibling is harmless
    /// (both the drive root and ProgramData allow it), replacing a child
    /// is not. Also check inheritable grants on the pull directory itself.
    pub(crate) fn admin_only(&self, ancestor: bool) -> bool {
        let trusted =
            |sid: &Sid| [LOCAL_SYSTEM, ADMINISTRATORS, TRUSTED_INSTALLER].contains(&&*sid.0);
        const DELETE_CHILD: u32 = 0x40;
        let changes = if ancestor {
            DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER | 0x1000_0000 | 0x4000_0000
        } else {
            RETARGETS | DELETE_CHILD | 0x4 | 0x10
        };
        self.owner.as_ref().is_some_and(trusted)
            && self.entries.as_ref().is_some_and(|entries| {
                entries.iter().all(|entry| {
                    entry.sddl.starts_with("(D;")
                        || (ancestor && entry.has_flag("IO"))
                        || entry.mask.is_some_and(|mask| mask & changes == 0)
                        || entry.account.as_ref().is_some_and(|sid| {
                            trusted(sid) || [OWNER_RIGHTS, CREATOR_OWNER].contains(&&*sid.0)
                        })
                })
            })
    }

    /// The owner and access list as status shows them.
    pub(crate) fn describe(&self) -> String {
        let owner = self
            .owner
            .as_ref()
            .map_or_else(|| "nobody".to_string(), Sid::name);
        let Some(entries) = &self.entries else {
            return format!("owner {owner} acl everyone=full");
        };
        let own = self
            .own_entries(entries)
            .map(AccessEntry::describe)
            .collect::<Vec<_>>();
        let acl = match (own.is_empty(), self.protected) {
            (true, true) => "nobody".to_string(),
            (true, false) => "inherited".to_string(),
            (false, true) => own.join(", "),
            (false, false) => format!("inherited, {}", own.join(", ")),
        };
        format!("owner {owner} acl {acl}")
    }
}

/// The security that a file is going to have, to check access against before it has it. It is
/// SDDL with an owner, a group and an access list, all of which `AccessCheck` requires.
pub(crate) struct ExpectedSecurity(String);

const FILE_RIGHTS: GENERIC_MAPPING = GENERIC_MAPPING {
    GenericRead: 0x0012_0089,
    GenericWrite: 0x0012_0116,
    GenericExecute: 0x0012_00a0,
    GenericAll: 0x001f_01ff,
};

impl ExpectedSecurity {
    /// What the file behind a handle has now. The handle needs `READ_CONTROL`.
    pub(crate) fn of(file: &File) -> io::Result<Self> {
        let information =
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        read_sddl(file, information).map(Self)
    }

    /// A directory with the declared list, owned by `owner` or else by this user.
    pub(crate) fn declared(owner: Option<&Sid>, acl: &Acl) -> Result<Self> {
        let list = AccessList::declared(&resolve_acl(acl)?, true);
        Ok(Self(Self::with_owner(owner, &list.sddl)?))
    }

    fn with_owner(owner: Option<&Sid>, dacl: &str) -> io::Result<String> {
        let user = Sid::current_user()?;
        let Sid(owner) = owner.unwrap_or(&user);
        Ok(format!("O:{owner}G:{owner}{dacl}"))
    }

    /// What something in this directory has: what it inherits, added to the entries of its own
    /// that `existing` has. This user owns it when it does not exist yet.
    pub(crate) fn inherited(
        &self,
        existing: Option<&FileSecurity>,
        directory: bool,
    ) -> io::Result<Self> {
        let parent = Descriptor::from_sddl(&self.0)?;
        // A new directory names no list, and has this user's default one if it inherits nothing.
        let own = existing.map_or_else(String::new, |existing| existing.access().sddl);
        let owner = existing.and_then(FileSecurity::owner);
        let own = Descriptor::from_sddl(&Self::with_owner(owner, &own)?)?;
        let token = ProcessToken::open(TOKEN_QUERY)?;
        let mut child = null_mut();
        // SAFETY: the descriptors are valid, and Windows allocates the new one
        check(unsafe {
            CreatePrivateObjectSecurityEx(
                parent.0,
                own.0,
                &mut child,
                null(),
                directory.into(),
                // It is only looked at, so this user need not be allowed to set the owner.
                SEF_DACL_AUTO_INHERIT | SEF_AVOID_OWNER_CHECK | SEF_AVOID_PRIVILEGE_CHECK,
                token.0,
                &FILE_RIGHTS,
            )
        })?;
        let text = descriptor_sddl(
            child,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
        );
        // SAFETY: allocated by CreatePrivateObjectSecurityEx and freed once
        unsafe { DestroyPrivateObjectSecurity(&child) };
        text.map(Self)
    }

    /// Whether this process gets all of `access`.
    pub(crate) fn allows(&self, access: u32) -> io::Result<bool> {
        let descriptor = Descriptor::from_sddl(&self.0)?;
        let token = ProcessToken::open(TOKEN_QUERY | TOKEN_DUPLICATE)?;
        let mut identity = null_mut();
        // SAFETY: the token is open, and the new one is closed by its wrapper
        check(unsafe { DuplicateToken(token.0, SecurityIdentification, &mut identity) })?;
        let identity = ProcessToken(identity);
        // Room for the few privileges a check can use
        let mut privileges = [0u64; 32];
        let mut length = size_of_val(&privileges) as u32;
        let (mut granted, mut allowed) = (0, 0);
        // SAFETY: the descriptor and token are valid, and `u64` aligns a PRIVILEGE_SET
        check(unsafe {
            AccessCheck(
                descriptor.0,
                identity.0,
                access,
                &FILE_RIGHTS,
                privileges.as_mut_ptr().cast(),
                &mut length,
                &mut granted,
                &mut allowed,
            )
        })?;
        Ok(allowed != 0)
    }
}

/// Give the file behind `file` its owner and access list. The handle needs `WRITE_OWNER` for the
/// one and `WRITE_DAC` for the other. A directory's list reaches its contents as well, as far as
/// they inherit.
pub(crate) fn set_security(file: &File, desired: &DesiredSecurity) -> io::Result<()> {
    if let Some(Sid(owner)) = &desired.owner {
        let text = wide(OsStr::new(owner))?;
        let mut sid = null_mut();
        // SAFETY: the string is NUL-terminated; Windows allocates the SID
        check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) })?;
        // SAFETY: the handle is open and the SID valid until it is freed below
        let error = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                sid,
                null_mut(),
                null(),
                null(),
            )
        };
        // SAFETY: allocated by ConvertStringSidToSidW
        unsafe { LocalFree(sid) };
        security_result(error)?;
    }
    if let Some(access) = &desired.access {
        let descriptor = Descriptor::from_sddl(&access.sddl)?;
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = null_mut();
        // SAFETY: the descriptor is valid, and the list points into it
        check(unsafe {
            GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
        })?;
        let inheritance = if access.protected {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        // SAFETY: the handle is open and the list lives as long as its descriptor
        security_result(unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | inheritance,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            )
        })?;
    }
    Ok(())
}

/// An owner this process may not give away is refused with an error of its own; report it as the
/// lack of permission it is.
fn security_result(error: u32) -> io::Result<()> {
    match error {
        0 => Ok(()),
        ERROR_INVALID_OWNER | ERROR_PRIVILEGE_NOT_HELD => {
            Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))
        }
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

/// The parts of a file's security that `information` names. The handle needs `READ_CONTROL`.
fn read_sddl(file: &File, information: u32) -> io::Result<String> {
    let mut descriptor = null_mut();
    // SAFETY: the handle is open; Windows allocates the descriptor
    let error = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            information,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let descriptor = Descriptor(descriptor);
    descriptor_sddl(descriptor.0, information)
}

fn descriptor_sddl(descriptor: PSECURITY_DESCRIPTOR, information: u32) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: callers pass a valid descriptor; Windows allocates the text
    check(unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            information,
            &mut text,
            null_mut(),
        )
    })?;
    // SAFETY: a successful call returns a NUL-terminated string to free
    Ok(unsafe { take_string(text) })
}

/// A security descriptor Windows allocated.
pub(crate) struct Descriptor(*mut core::ffi::c_void);

impl Descriptor {
    pub(crate) fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl = wide(OsStr::new(sddl))?;
        let mut descriptor = null_mut();
        // SAFETY: the string is NUL-terminated; Windows allocates the descriptor
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        Ok(Self(descriptor))
    }

    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: every descriptor here was allocated by Windows for the caller to free
        unsafe { LocalFree(self.0) };
    }
}

/// Create a file that only its owner can open, which fails when the path exists.
pub(crate) fn create_private_file(
    path: &Path,
    access: u32,
    share: u32,
    flags: u32,
) -> io::Result<File> {
    let descriptor = Descriptor::from_sddl(OWNER_ONLY)?;
    create_new_file(path, access, share, flags, Some(&descriptor))
}

/// Create a file, protected as given, or else as Windows protects any new file: with what the
/// directory passes on, or with this user's default list if that is nothing.
fn create_new_file(
    path: &Path,
    access: u32,
    share: u32,
    flags: u32,
    descriptor: Option<&Descriptor>,
) -> io::Result<File> {
    let path = verbatim(path)?;
    let attributes = descriptor.map(Descriptor::attributes);
    // SAFETY: the path is NUL-terminated and the attributes live for the call
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            share,
            attributes.as_ref().map_or(null(), std::ptr::from_ref),
            CREATE_NEW,
            flags | FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is new, open, and owned by nothing else
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Create a file that is protected as any other new file in its directory.
pub(crate) fn create_ordinary_file(path: &Path, access: u32, share: u32) -> io::Result<File> {
    create_new_file(path, access, share, 0, None)
}

/// Create a directory that only its owner can open.
pub(crate) fn create_private_directory(path: &Path) -> io::Result<()> {
    create_directory_with_sddl(path, OWNER_ONLY)
}

pub(crate) fn create_directory_with_sddl(path: &Path, sddl: &str) -> io::Result<()> {
    let descriptor = Descriptor::from_sddl(sddl)?;
    let path = verbatim(path)?;
    // SAFETY: the path is NUL-terminated and the attributes live for the call
    check(unsafe { CreateDirectoryW(path.as_ptr(), &descriptor.attributes()) })
}

/// Open the file, directory or link at `path` itself, never what a link points to.
pub(crate) fn open_no_follow(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Whether this process may open `path` with `access`. Only a refusal counts as no: a path that
/// is missing or in use is no reason to ask for administrator rights.
pub(crate) fn may_open(path: &Path, access: u32) -> bool {
    !matches!(
        open_no_follow(path, access, SHARE_ALL),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied
    )
}

/// Whether the link behind `link` is one another account could have made or can change.
pub(crate) fn link_is_untrusted(link: &File) -> io::Result<bool> {
    Ok(FileSecurity::read(link)?.others_can_retarget(&Sid::current_user()?))
}

/// An absolute path in the form that Windows neither shortens nor reinterprets, ending in NUL.
pub(crate) fn verbatim(path: &Path) -> io::Result<Vec<u16>> {
    let mut prefix = PathBuf::new();
    let mut rest = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(found) => match found.kind() {
                Prefix::Disk(_) => {
                    // `Path::join` would drop the `\\?\` before a drive.
                    let mut disk = std::ffi::OsString::from(r"\\?\");
                    disk.push(found.as_os_str());
                    prefix = PathBuf::from(disk);
                }
                Prefix::UNC(server, share) => {
                    let mut unc = std::ffi::OsString::from(r"\\?\UNC\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    prefix = PathBuf::from(unc);
                }
                _ => prefix = PathBuf::from(found.as_os_str()),
            },
            Component::RootDir => {}
            component => rest.push(component),
        }
    }
    let mut path = prefix.into_os_string();
    path.push(r"\");
    path.push(rest);
    wide(&path)
}

pub(crate) fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide = text.encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it contains a NUL character",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// # Safety
/// `text` is a NUL-terminated string that Windows allocated for the caller to free.
unsafe fn take_string(allocated: *mut u16) -> String {
    // SAFETY: the caller vouches for the string
    let string = unsafe { text(allocated) };
    // SAFETY: the caller vouches that the string is freed this way
    unsafe { LocalFree(allocated.cast()) };
    string
}

/// # Safety
/// `text` is a NUL-terminated string.
pub(crate) unsafe fn text(text: *const u16) -> String {
    let mut length = 0;
    // SAFETY: the string ends in a NUL, which stops the walk
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: the characters up to the NUL were just read
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

/// The last error, when a Windows function returned `FALSE`.
pub(crate) fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid(text: &str) -> Sid {
        Sid::parse(text).unwrap()
    }

    #[test]
    fn accounts_are_found_by_name_and_by_sid() {
        let administrators = Sid::lookup(ADMINISTRATORS).unwrap().unwrap();
        assert_eq!(administrators, sid("BA"));
        // The name depends on the language of Windows.
        assert_eq!(
            Sid::lookup(&administrators.name()).unwrap(),
            Some(administrators)
        );
        assert_eq!(
            Sid::lookup("mise-no-such-account-0123456789").unwrap(),
            None
        );
        // "ü" is the fourth and fifth byte
        assert_eq!(Sid::lookup("Benützer-mise-0123456789").unwrap(), None);
        // Given as is, though no account has it
        assert!(Sid::lookup("S-1-5-21-1-2-3-4567").unwrap().is_some());
        assert!(Sid::lookup("S-1-nonsense").is_err());
        let user = Sid::current_user().unwrap();
        assert_eq!(Sid::lookup(&user.0).unwrap(), Some(user));
    }

    #[test]
    fn an_account_is_listed_once() {
        let twice = Acl::from([
            ("S-1-5-18".to_string(), AclAccess::Full),
            (sid("SY").name(), AclAccess::Read),
        ]);
        let error = resolve_acl(&twice).unwrap_err().to_string();
        assert!(error.contains("more than once"), "{error}");
    }

    #[test]
    fn rights_are_read_as_numbers_and_names() {
        assert_eq!(rights_mask("0x1200a9"), Some(0x1200a9));
        assert_eq!(rights_mask("FA"), Some(0x1f01ff));
        assert_eq!(rights_mask("CCDCLC"), Some(7));
        assert_eq!(rights_mask("??"), None);
        assert_eq!(rights_mask("F"), None);
    }

    #[test]
    fn a_list_matches_only_exactly() {
        let declared = [(sid("BA"), AclAccess::Full), (sid("BU"), AclAccess::Read)];
        let matches =
            |sddl: &str, directory| FileSecurity::parse(sddl).grants_exactly(&declared, directory);
        assert!(matches("O:BAD:P(A;;FA;;;BA)(A;;0x1200a9;;;BU)", false));
        assert!(matches("O:BAD:PAI(A;;0x1200a9;;;BU)(A;;FA;;;BA)", false));
        assert!(matches(
            "O:BAD:P(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
            true
        ));
        for (sddl, directory) in [
            // inherits as well
            ("O:BAD:AI(A;;FA;;;BA)(A;;0x1200a9;;;BU)", false),
            // passes nothing on
            ("O:BAD:P(A;;FA;;;BA)(A;;0x1200a9;;;BU)", true),
            // more access, a denial, another account, one account less
            ("O:BAD:P(A;;FA;;;BA)(A;;FA;;;BU)", false),
            ("O:BAD:P(A;;FA;;;BA)(D;;0x1200a9;;;BU)", false),
            ("O:BAD:P(A;;FA;;;BA)(A;;0x1200a9;;;BU)(A;;FA;;;SY)", false),
            ("O:BAD:P(A;;FA;;;BA)", false),
            // no list at all, which lets everyone in
            ("O:BAD:NO_ACCESS_CONTROL", false),
            ("O:BA", false),
        ] {
            assert!(!matches(sddl, directory), "{sddl}");
        }
    }

    #[test]
    fn a_replacement_keeps_the_own_entries_in_order() {
        let access = |sddl: &str| FileSecurity::parse(sddl).access();
        assert_eq!(
            access("O:BAD:AI(A;ID;FA;;;BA)(A;OICIID;FA;;;SY)"),
            AccessList::inherited()
        );
        assert_eq!(
            access("O:BAD:PAI(D;;FA;;;BU)(XA;;FA;;;WD;(Exists x))(A;;FA;;;BA)"),
            AccessList {
                sddl: "D:(D;;FA;;;BU)(XA;;FA;;;WD;(Exists x))(A;;FA;;;BA)".into(),
                protected: true,
            }
        );
    }

    #[test]
    fn a_protected_list_keeps_entries_that_were_inherited() {
        let security = FileSecurity::parse("O:BAD:P(A;;FA;;;BA)(A;ID;FA;;;SY)(A;OICIID;FA;;;BU)");
        assert_eq!(
            security.access(),
            AccessList {
                sddl: "D:(A;;FA;;;BA)(A;;FA;;;SY)(A;OICI;FA;;;BU)".into(),
                protected: true,
            }
        );
        let system = sid("SY").name();
        assert!(security.describe().contains(&format!("{system}=full")));
    }

    #[test]
    fn access_is_checked_against_security_that_does_not_exist_yet() {
        let me = Sid::current_user().unwrap();
        let acl = |access| Acl::from([(me.0.clone(), access)]);
        let read_only = ExpectedSecurity::declared(Some(&me), &acl(AclAccess::Read)).unwrap();
        assert!(read_only.allows(0x1).unwrap());
        assert!(!read_only.allows(0x2).unwrap());
        // the owner can always change the list
        assert!(read_only.allows(WRITE_DAC).unwrap());

        // Inherited by what is new and what exists, unless that has an entry of its own
        for directory in [true, false] {
            let child = read_only.inherited(None, directory).unwrap();
            assert!(child.allows(0x1).unwrap());
            assert!(!child.allows(DELETE).unwrap());
        }
        let old = FileSecurity::parse(&format!("O:{0}D:AI(A;ID;FA;;;{0})", me.0));
        let child = read_only.inherited(Some(&old), false).unwrap();
        assert!(!child.allows(DELETE).unwrap());
        let own = FileSecurity::parse(&format!("O:{0}D:AI(A;;FA;;;{0})", me.0));
        let child = read_only.inherited(Some(&own), false).unwrap();
        assert!(child.allows(DELETE).unwrap());
    }

    #[test]
    fn system_tasks_refuse_user_controlled_paths() {
        let program_data = FileSecurity::parse("O:SYD:PAI(A;OICI;FA;;;BA)(A;CI;DCLCRPCR;;;BU)");
        assert!(program_data.admin_only(true));
        assert!(!program_data.admin_only(false));
        assert!(FileSecurity::parse("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)").admin_only(false));
        for unsafe_acl in [
            "O:BUD:(A;;FA;;;BA)",
            "O:BAD:NO_ACCESS_CONTROL",
            "O:SYD:(A;;DT;;;BU)",
            "O:BAD:(A;;WD;;;AU)",
        ] {
            assert!(!FileSecurity::parse(unsafe_acl).admin_only(true));
            assert!(!FileSecurity::parse(unsafe_acl).admin_only(false));
        }
        assert!(!FileSecurity::parse("O:BAD:(A;OICIIO;FA;;;BU)").admin_only(false));
    }

    #[test]
    fn only_links_nobody_else_can_change_are_trusted() {
        let user = sid("S-1-5-21-1-2-3-1001");
        let untrusted = |sddl: &str| FileSecurity::parse(sddl).others_can_retarget(&user);
        assert!(!untrusted("O:SYD:(A;;FA;;;SY)(A;;0x1200a9;;;WD)"));
        assert!(!untrusted(
            "O:S-1-5-21-1-2-3-1001D:(A;ID;FA;;;S-1-5-21-1-2-3-1001)(A;ID;FA;;;BA)"
        ));
        // entries for what is created inside, not for the link
        assert!(!untrusted("O:BAD:(A;OICIIO;FA;;;AU)(A;;FA;;;OW)"));
        assert!(untrusted("O:S-1-5-21-1-2-3-1002D:(A;;FA;;;BA)"));
        // C:\ and C:\ProgramData pass such entries on to what administrators create there
        assert!(untrusted("O:BAD:(A;ID;0x1301bf;;;AU)"));
        assert!(untrusted("O:BAD:(A;;0x100;;;BU)"));
        assert!(untrusted("O:BAD:(A;;0x2;;;BU)"));
        assert!(untrusted("O:BAD:NO_ACCESS_CONTROL"));
    }

    #[test]
    fn paths_are_written_verbatim() {
        let text = |path: &str| {
            let wide = verbatim(Path::new(path)).unwrap();
            String::from_utf16(&wide[..wide.len() - 1]).unwrap()
        };
        assert_eq!(
            text(r"C:\ProgramData/ssh\key"),
            r"\\?\C:\ProgramData\ssh\key"
        );
        assert_eq!(text(r"C:\"), r"\\?\C:\");
        assert_eq!(text(r"\\server\share\a"), r"\\?\UNC\server\share\a");
        assert_eq!(text(r"\\?\C:\a"), r"\\?\C:\a");
    }
}
