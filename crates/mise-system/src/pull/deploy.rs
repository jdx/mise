//! A distinct, non-interactive GitHub identity per repository. It is never
//! installed into the account's SSH config or offered to other Git commands.
use super::{Paths, tools};
use jdx_err::{Result, WrapErr, bail, err};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/githubs-ssh-key-fingerprints
const HOST: &str =
    "github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployKey {
    pub public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_id: Option<u64>,
}

pub fn github_url(name: &str) -> Result<String> {
    let repo = mise_util::github_relay::repository(name)?;
    if repo.ends_with(".git") {
        bail!("use OWNER/REPO without .git");
    }
    Ok(format!("git@github.com:{repo}.git"))
}

pub fn github_name(url: &str) -> Result<&str> {
    let name = url
        .strip_prefix("git@github.com:")
        .and_then(|v| v.strip_suffix(".git"))
        .ok_or_else(|| err!("--deploy-key needs git@github.com:owner/repo.git"))?;
    if github_url(name)? != url {
        bail!("use a lowercase GitHub SSH URL for --deploy-key");
    }
    Ok(name)
}

fn directory(paths: &Paths, url: &str) -> Result<PathBuf> {
    github_name(url)?;
    Ok(paths
        .dir
        .join(format!("deploy-{}", super::signers_digest(url))))
}

fn check_file(path: &Path) -> Result<()> {
    let meta =
        std::fs::symlink_metadata(path).wrap_err_with(|| format!("checking {}", path.display()))?;
    if !meta.is_file() {
        bail!("expected a regular file at {}", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            super::check_root_only_file(path)?;
        }
        if meta.permissions().mode() & 0o077 != 0 {
            bail!("expected a private file at {}", path.display());
        }
    }
    Ok(())
}

impl DeployKey {
    /// Caller holds the pull lock. Publish the pair together, never replace
    /// a previously registered identity (including an incomplete directory).
    pub fn generate(paths: &Paths, url: &str) -> Result<Self> {
        if !cfg!(unix) {
            bail!("deploy keys require macOS or Linux");
        }
        let dir = directory(paths, url)?;
        if !dir.try_exists()? {
            let staging = tempfile::tempdir_in(&paths.dir)?;
            super::set_mode(staging.path(), 0o700)?;
            let status = Command::new(&tools()?.ssh_keygen)
                .args([
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "mise-bootstrap",
                    "-f",
                ])
                .arg(staging.path().join("identity"))
                .stdin(Stdio::null())
                .status()?;
            if !status.success() {
                bail!("ssh-keygen failed ({status})");
            }
            super::write_file(&staging.path().join("known_hosts"), HOST, 0o600)?;
            std::fs::rename(staging.path(), &dir)?;
        }
        Self::load(paths, url)
    }

    pub fn load(paths: &Paths, url: &str) -> Result<Self> {
        let dir = directory(paths, url)?;
        let private = dir.join("identity");
        check_file(&private)?;
        let hosts = dir.join("known_hosts");
        check_file(&hosts)?;
        if std::fs::read_to_string(hosts)? != HOST {
            bail!("unexpected GitHub host key in the pull directory");
        }
        let output = Command::new(&tools()?.ssh_keygen)
            .args(["-y", "-P", "", "-f"])
            .arg(private)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            bail!("cannot read the managed SSH identity");
        }
        let key = String::from_utf8(output.stdout)?;
        if !key.starts_with("ssh-ed25519 ") {
            bail!("expected an Ed25519 deploy key");
        }
        Ok(Self {
            public_key: key.split_whitespace().take(2).collect::<Vec<_>>().join(" "),
            github_id: None,
        })
    }

    pub fn notice(&self, url: &str) -> Result<String> {
        let name = github_name(url)?;
        let id = self
            .github_id
            .map(|id| format!(" #{id}"))
            .unwrap_or_default();
        Ok(format!(
            "Revoke deploy key{id} at https://github.com/{name}/settings/keys\n{}",
            self.public_key
        ))
    }

    pub(super) fn configure(&self, paths: &Paths, url: &str, cmd: &mut Command) -> Result<()> {
        if Self::load(paths, url)?.public_key != self.public_key {
            bail!("the deploy key does not match the pinned public key");
        }
        let dir = directory(paths, url)?;
        // OpenSSH expands tokens and splits whitespace in -o options.
        let path = dir
            .to_str()
            .ok_or_else(|| err!("expected a UTF-8 key directory"))?;
        if path.contains(['%', '$', '\\', '"', '\'', '\n', '\r']) {
            bail!("unsupported SSH expansion in pull directory");
        }
        cmd.env("MISE_PULL_IDENTITY",dir.join("identity"))
            .env("MISE_PULL_HOSTS",dir.join("known_hosts"))
            .env("GIT_SSH_VARIANT","ssh")
            .env("GIT_SSH_COMMAND",r#"ssh -F /dev/null -i "$MISE_PULL_IDENTITY" -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes -o StrictHostKeyChecking=yes -o GlobalKnownHostsFile=/dev/null -o "UserKnownHostsFile=\"$MISE_PULL_HOSTS\"""#);
        Ok(())
    }
}
