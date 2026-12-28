//! A key sealed by the TPM, made with `ssh-tpm-keygen` and served to ssh by
//! `ssh-tpm-agent`.
//!
//! `~/.ssh/<name>.tpm` is the private key, encrypted to this machine's TPM.
//! `~/.ssh/<name>.pub` is its public half. There is no `~/.ssh/<name>`:
//! `IdentityFile ~/.ssh/<name>` reads the `.pub` file next to it, and ssh
//! asks the agent for that key.

use super::*;

const TPM_HEADER: &str = "-----BEGIN TSS2 PRIVATE KEY-----";

/// Whether the TPM key file in `pem` holds the public half `key`. The
/// file keeps the public half in the clear, next to the sealed private one.
fn holds_public_key(pem: &str, key: &AuthorizedKey) -> bool {
    use base64::Engine;
    let decode = |text: &str| base64::prelude::BASE64_STANDARD.decode(text).ok();
    let body = pem
        .lines()
        .skip_while(|line| line.trim() != TPM_HEADER)
        .skip(1)
        .take_while(|line| !line.starts_with("-----"))
        .map(str::trim)
        .collect::<String>();
    let (Some(body), Some(blob)) = (decode(&body), decode(&key.blob)) else {
        return false;
    };
    // Both kinds of key a TPM makes end in the number that identifies them,
    // y of an ECDSA point or the RSA modulus.
    let Some(end) = blob.len().checked_sub(32).map(|start| &blob[start..]) else {
        return false;
    };
    body.windows(end.len()).any(|window| window == end)
}

/// What the files of one key say, before the TPM is asked anything.
fn state_of_files(
    path: &Path,
    plain_exists: bool,
    sealed: Option<&str>,
    public: Option<&str>,
) -> KeyState {
    let sealed_path = with_suffix(path, ".tpm");
    let public_path = with_suffix(path, ".pub");
    let blocked = |reason: String| KeyState::Blocked { reason };
    if plain_exists {
        return blocked(format!(
            "{} exists, and ssh would use it instead of the key in the TPM; move it away or set another name",
            path.display()
        ));
    }
    let Some(sealed) = sealed else {
        return match public {
            Some(_) => blocked(format!(
                "{} exists without {}; move it away or set another name",
                public_path.display(),
                sealed_path.display()
            )),
            None => KeyState::Missing { obstacle: None },
        };
    };
    if !sealed.trim_start().starts_with(TPM_HEADER) {
        return blocked(format!(
            "{} is not a TPM key; move it away or set another name",
            sealed_path.display()
        ));
    }
    let Some(public) = public else {
        return KeyState::Incomplete {
            missing: public_path.display().to_string(),
        };
    };
    match parse_public_file(public) {
        Some(key) if holds_public_key(sealed, &key) => KeyState::Present {
            public_key: key.line(),
        },
        _ => blocked(format!(
            "{} is not the public half of {}; move it away and run the apply again",
            public_path.display(),
            sealed_path.display()
        )),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) use linux::*;

#[cfg(all(unix, not(target_os = "macos")))]
mod linux {
    use std::os::unix::fs::MetadataExt;

    use nix::unistd::Uid;

    use super::super::account::Account;
    use super::*;

    /// The TPM behind the kernel's resource manager, which `ssh-tpm-keygen` opens.
    const DEVICE: &str = "/dev/tpmrm0";
    const KEY_TYPE: &str = "ecdsa-sha2-nistp256";

    pub(in super::super) fn check_account(_uid: Uid) -> Result<()> {
        Ok(())
    }

    /// Root enters no session on Linux.
    pub(in super::super) fn enter_session(_uid: Uid) -> Vec<String> {
        vec![]
    }

    /// Whether to reach your own key through the helper: `[bootstrap.users]`
    /// may just have added you to the TPM's group, which a session that was
    /// already open does not have. The helper takes the groups from the
    /// account database.
    pub(in super::super) fn needs_helper(account: &Account, mode: Mode) -> Result<Option<String>> {
        if mode == Mode::Inspect || can_open_device() {
            return Ok(None);
        }
        let (Ok(device), Some(user)) = (
            std::fs::metadata(DEVICE),
            mise_util::unix_accounts::user_by_name(&account.name)?,
        ) else {
            return Ok(None);
        };
        let groups = crate::account_tools::supplementary_groups(&account.name, user.gid.as_raw())?;
        Ok(groups.contains(&device.gid()).then(|| {
            format!(
                "'{}' may open {DEVICE}, but this session started before it was allowed to; log in again, or let mise use sudo",
                account.name
            )
        }))
    }

    fn can_open_device() -> bool {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(DEVICE)
            .is_ok()
    }

    /// Why this account cannot use the TPM, if it cannot.
    fn device_obstacle(account: &Account) -> Option<String> {
        let device = match std::fs::metadata(DEVICE) {
            Ok(device) => device,
            Err(_) => {
                return Some(format!(
                    "this machine has no TPM 2.0 that Linux can use ({DEVICE} does not exist), and mise does not fall back to a key on disk"
                ));
            }
        };
        if can_open_device() {
            return None;
        }
        let group =
            mise_util::unix_accounts::group_by_gid(nix::unistd::Gid::from_raw(device.gid()))
                .ok()
                .flatten()
                .map(|group| group.name);
        Some(match group {
            Some(group) if group != "root" => format!(
                "'{}' may not open {DEVICE}; add it to the group {group}, for example with groups = [\"{group}\"] in [bootstrap.users.{}]",
                account.name, account.name
            ),
            _ => format!(
                "'{}' may not open {DEVICE}, which belongs to root; install your distribution's TPM udev rules (tpm-udev on Debian and Ubuntu, tpm2-tss elsewhere)",
                account.name
            ),
        })
    }

    fn keygen(account: &Account) -> Result<PathBuf> {
        which::which_in("ssh-tpm-keygen", Some(&account.search_path), "/").map_err(|_| {
            eyre::eyre!(
                "ssh-tpm-keygen is not in {}; install ssh-tpm-agent, for example with [bootstrap.packages]",
                account.search_path
            )
        })
    }

    fn read(path: &Path) -> Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).wrap_err_with(|| format!("failed to read {}", path.display())),
        }
    }

    pub(in super::super) fn inspect(account: &Account, name: &str) -> Result<KeyState> {
        let path = account.ssh_directory().join(name);
        let state = state_of_files(
            &path,
            path.symlink_metadata().is_ok(),
            read(&with_suffix(&path, ".tpm"))?.as_deref(),
            read(&with_suffix(&path, ".pub"))?.as_deref(),
        );
        Ok(match state {
            KeyState::Missing { .. } => KeyState::Missing {
                // Membership that only a new session has is not an obstacle:
                // `needs_helper` gets around it.
                obstacle: match needs_helper(account, Mode::Create)? {
                    Some(_) => None,
                    None => device_obstacle(account)
                        .or_else(|| keygen(account).err().map(|error| error.to_string())),
                },
            },
            state => state,
        })
    }

    pub(in super::super) fn create(account: &Account, name: &str, state: &KeyState) -> Result<()> {
        let path = account.ssh_directory().join(name);
        let sealed_path = with_suffix(&path, ".tpm");
        let public_path = with_suffix(&path, ".pub");
        let keygen = keygen(account)?;
        let run = |args: &[&str]| -> Result<String> {
            let output = account.output(&keygen, args, "")?;
            if !output.status.success() {
                if let Some(obstacle) = device_obstacle(account) {
                    bail!(obstacle);
                }
                bail!(
                    "ssh-tpm-keygen failed with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        if let KeyState::Incomplete { .. } = state {
            let text = run(&["--print-pubkey", &sealed_path.to_string_lossy()])?;
            let Some(key) = parse_public_file(&text) else {
                bail!(
                    "ssh-tpm-keygen printed no public key for {}",
                    sealed_path.display()
                );
            };
            return account.write_public(&public_path, &key);
        }
        // Never at the final path: given a file that exists and nobody to
        // ask, ssh-tpm-keygen overwrites it.
        let directory = account.temporary_directory()?;
        let temporary = directory.path().join(name);
        run(&[
            "-t",
            "ecdsa",
            "-b",
            "256",
            "-N",
            "",
            "-C",
            &account.comment(),
            "-f",
            &temporary.to_string_lossy(),
        ])?;
        let sealed = with_suffix(&temporary, ".tpm");
        let read = |path: &Path| read(path).map(Option::unwrap_or_default);
        let key = parse_public_file(&read(&with_suffix(&temporary, ".pub"))?);
        let Some(key) = key.filter(|key| key.kind == KEY_TYPE) else {
            bail!("ssh-tpm-keygen wrote no {KEY_TYPE} public key");
        };
        if !holds_public_key(&read(&sealed)?, &key) {
            bail!("ssh-tpm-keygen did not write a TPM key");
        }
        account.link(&sealed, &sealed_path)?;
        account.write_public(&public_path, &key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    const PUBLIC: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBDF8ui0ORl/Abze/g20BYijE4hFFtXr6pII+T5NyQBsfwp8cemP10sSOp7+a7r4mAMDMRX74VnzU+QD5x+Nv1tU= deploy@host";

    /// A file shaped like a TPM key: the public point somewhere in the DER.
    fn sealed() -> String {
        let blob = base64::prelude::BASE64_STANDARD
            .decode(PUBLIC.split(' ').nth(1).unwrap())
            .unwrap();
        let (x, y) = blob[blob.len() - 64..].split_at(32);
        let der = [b"\x30\x82head".as_slice(), x, b"\x00\x20", y, b"sealed"].concat();
        format!(
            "{TPM_HEADER}\n{}\n-----END TSS2 PRIVATE KEY-----\n",
            base64::prelude::BASE64_STANDARD.encode(der)
        )
    }

    fn state(plain: bool, sealed: Option<&str>, public: Option<&str>) -> KeyState {
        state_of_files(
            Path::new("/home/deploy/.ssh/id_hardware"),
            plain,
            sealed,
            public,
        )
    }

    fn reason(state: KeyState) -> String {
        match state {
            KeyState::Blocked { reason } => reason,
            state => panic!("not blocked: {state:?}"),
        }
    }

    #[test]
    fn a_sealed_key_and_its_public_half_are_present() {
        assert_eq!(
            state(false, Some(&sealed()), Some(PUBLIC)),
            KeyState::Present {
                public_key: PUBLIC.to_string()
            }
        );
        assert_eq!(
            state(false, Some(&sealed()), None),
            KeyState::Incomplete {
                missing: "/home/deploy/.ssh/id_hardware.pub".to_string()
            }
        );
        assert_eq!(
            state(false, None, None),
            KeyState::Missing { obstacle: None }
        );
    }

    #[test]
    fn anything_else_in_the_way_is_left_alone() {
        // ssh would read a plain file before it asks the agent
        assert!(reason(state(true, Some(&sealed()), Some(PUBLIC))).contains("instead of the key"));
        assert!(reason(state(false, None, Some(PUBLIC))).contains("exists without"));
        assert!(
            reason(state(
                false,
                Some("-----BEGIN OPENSSH PRIVATE KEY-----\n"),
                Some(PUBLIC)
            ))
            .contains("not a TPM key")
        );
        // another key's public half: other machines would authorize that one
        let other = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGrCgOX3fem7z4AnoHLzs4kVO22ddEXKT4IftvImZwkXGw4Werm+d8imYJtxkcGBj/hnmdt9Llxz0ik1dqsJr/g= x";
        assert!(reason(state(false, Some(&sealed()), Some(other))).contains("not the public half"));
        assert!(
            reason(state(false, Some(&sealed()), Some("junk"))).contains("not the public half")
        );
    }
}
