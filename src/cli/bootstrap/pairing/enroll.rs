//! Pairing handles only public keys. Root owns the fetch credential and
//! independently verifies the selected ref before it loads any configuration.
mod github;
use super::{Offer, Setup, confirm, transport, wizard};
use crate::system::pull;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use github::Registration;
use jdx_err::{Result, WrapErr, bail};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, process::Command, time::Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A length outside the old protocol's 0..=200 range. Older offers reject
/// this request before authorizing a clone.
pub(super) const PULL: u16 = u16::MAX;

#[derive(serde::Serialize, serde::Deserialize)]
struct Request {
    repo: String,
    unsigned: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Access {
    Once,
    Ongoing { signer: Option<String> },
}

async fn send(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    value: &impl serde::Serialize,
) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    if data.len() > 8192 {
        bail!("enrollment message too large");
    }
    stream.write_u16(data.len().try_into()?).await?;
    stream.write_all(&data).await?;
    stream.flush().await?;
    Ok(())
}
async fn read<T: serde::de::DeserializeOwned>(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<T> {
    let len = stream.read_u16().await? as usize;
    if len > 8192 {
        bail!("enrollment message too large");
    }
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

// Never insert options, principals, comments or a second line supplied by
// the other computer in an allowed signers file.
fn public_key(line: &str) -> Result<(String, String)> {
    let mut words = line.split_ascii_whitespace();
    let (Some(kind), Some(encoded)) = (words.next(), words.next()) else {
        bail!("expected an SSH public key");
    };
    if !matches!(
        kind,
        "ssh-ed25519"
            | "ssh-rsa"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
            | "sk-ssh-ed25519@openssh.com"
            | "sk-ecdsa-sha2-nistp256@openssh.com"
    ) || line.trim().lines().count() != 1
    {
        bail!("expected a single SSH public key");
    }
    let bytes = STANDARD.decode(encoded)?;
    if bytes.len() <= 4 + kind.len()
        || bytes[..4] != (kind.len() as u32).to_be_bytes()
        || &bytes[4..4 + kind.len()] != kind.as_bytes()
    {
        bail!("invalid SSH public key");
    }
    let fingerprint = STANDARD_NO_PAD.encode(Sha256::digest(bytes));
    Ok((format!("{kind} {encoded}"), format!("SHA256:{fingerprint}")))
}

fn signing_key(path: Option<PathBuf>) -> Result<(String, String)> {
    let path = match path {
        Some(path) => path,
        None => {
            let output = Command::new("git")
                .args(["config", "--global", "--path", "user.signingKey"])
                .output()?;
            if !output.status.success() {
                bail!("no global Git signing key; use mise bootstrap offer --signer FILE.pub");
            }
            let path = String::from_utf8(output.stdout)?;
            let path = path.trim();
            if let Some(literal) = path.strip_prefix("key::") {
                return public_key(literal);
            }
            if path.starts_with("ssh-") || path.starts_with("sk-") || path.starts_with("ecdsa-") {
                return public_key(path);
            }
            if path.ends_with(".pub") {
                path.into()
            } else {
                format!("{path}.pub").into()
            }
        }
    };
    if path.extension().is_none_or(|ext| ext != "pub") || !path.is_file() {
        bail!("specify an SSH signing public key with mise bootstrap offer --signer FILE.pub");
    }
    public_key(&std::fs::read_to_string(path)?)
}

impl Offer {
    pub(super) async fn enroll(
        &self,
        stream: &mut transport::Stream,
        deadline: Instant,
    ) -> Result<Choice> {
        let request: Request = read(stream).await?;
        let repo = wizard::repo_name(&request.repo)?;
        safe_eprintln!("This computer can add a read-only deploy key to {repo} on GitHub.");
        safe_eprintln!(
            "The other computer keeps the private key in its root-owned pull directory. It can read this entire repository and future changes until you revoke access, even while you are offline."
        );
        safe_eprintln!("It cannot push with this key. Your GitHub token stays here.");
        safe_eprintln!("Revoke access at https://github.com/{repo}/settings/keys");
        if !wizard::ongoing(deadline).await? {
            send(stream, &Access::Once).await?;
            return Ok(Choice::Once(repo));
        }
        let signer = if request.unsigned {
            safe_eprintln!("The other computer requested updates without signature verification.");
            None
        } else {
            let (key, fp) = signing_key(self.signer.clone())?;
            safe_eprintln!("Compare the SSH signing key on the other computer    {fp}");
            confirm("Offer this public signing key?", deadline).await?;
            Some(key)
        };
        send(stream, &Access::Ongoing { signer }).await?;
        let key: String = read(stream).await?;
        let (key, fp) = public_key(&key)?;
        if !key.starts_with("ssh-ed25519 ") {
            bail!("expected an Ed25519 deploy key");
        }
        Ok(Choice::Ongoing(Proposal { repo, key, fp }))
    }
}

pub(super) enum Choice {
    Once(String),
    Ongoing(Proposal),
}

pub(super) struct Proposal {
    repo: String,
    key: String,
    fp: String,
}

impl Proposal {
    // The pairing timeout must not drop a successful POST before its
    // response has supplied the ID needed for revocation. The API client
    // bounds each request independently. A second interrupt forces exit.
    pub(super) async fn register(self, mut stream: transport::Stream) -> Result<()> {
        let Self { repo, key, fp } = self;
        safe_eprintln!("Deploy key    {fp}");
        safe_eprintln!(
            "If interrupted, check https://github.com/{repo}/settings/keys for this fingerprint."
        );
        crate::ui::ctrlc::exit_on_ctrl_c(false);
        let mut pending = None;
        let id = match Registration::create(&repo, &key, &fp).await {
            Ok(grant) => {
                let id = grant.id;
                pending = Some(grant);
                safe_eprintln!(
                    "Added read-only deploy key #{id} to {repo}. Waiting for installation."
                );
                Some(id)
            }
            Err(error) => {
                safe_eprintln!(
                    "Could not confirm registration ({error}). Check https://github.com/{repo}/settings/keys for {fp}."
                );
                safe_eprintln!(
                    "An administrator can add this key manually with write access disabled:\n{key}"
                );
                safe_eprintln!("Remove a manually added key yourself if setup stops.");
                if crate::ui::ctrlc::is_cancelled() {
                    bail!("registration interrupted");
                }
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => bail!("registration interrupted"),
                    answer = confirm("Has an administrator added this read-only key?", Instant::now() + super::WINDOW) => answer?,
                }
                None
            }
        };
        let result = if crate::ui::ctrlc::is_cancelled() {
            Err(jdx_err::err!("registration interrupted"))
        } else {
            tokio::select! {
                biased;
                result = wait_for_install(&mut stream, id, &mut pending) => result,
                _ = tokio::signal::ctrl_c() => Err(jdx_err::err!("installation interrupted")),
            }
        };
        if let Some(grant) = pending {
            if let Err(error) = grant.revoke().await {
                safe_eprintln!(
                    "Could not revoke key #{} ({error}). Remove {fp} at https://github.com/{repo}/settings/keys.",
                    grant.id
                );
            } else {
                safe_eprintln!("Revoked deploy key #{} after incomplete setup.", grant.id);
            }
        }
        result
    }
}

// A lost receipt can mean the service already started. Only an explicit
// failure (or an interrupt by the offering operator) rolls back a grant
// once setup has permission to install.
async fn wait_for_install(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    id: Option<u64>,
    pending: &mut Option<Registration>,
) -> Result<()> {
    send(stream, &id).await?;
    match stream.read_u8().await {
        Ok(1) => {
            *pending = None;
            safe_eprintln!("The other computer installed automatic updates.");
            Ok(())
        }
        Ok(0) => bail!("the other computer cancelled setup or could not install automatic updates"),
        _ => {
            *pending = None;
            bail!(
                "installation outcome unknown. Access was left in place. Check sudo mise bootstrap pull status on the other computer and remove the key in GitHub Settings > Deploy keys if unused"
            )
        }
    }
}

pub(super) struct Installation {
    allowed: Option<tempfile::NamedTempFile>,
}

impl Setup {
    pub(super) fn privileged() -> Result<Command> {
        let exe = std::env::current_exe()?.canonicalize()?;
        pull::check_root_only_file(&exe).wrap_err(
            "automatic updates need a root-owned mise binary; see https://mise.jdx.dev/bootstrap/pull.html"
        )?;
        let mut cmd = if crate::system::sudo::is_root() {
            Command::new(exe)
        } else {
            let mut sudo = Command::new("/usr/bin/sudo");
            sudo.arg(exe);
            sudo
        };
        cmd.current_dir("/").args(["bootstrap", "pull"]);
        Ok(cmd)
    }

    /// Returns None only when both operators chose one-time setup instead.
    pub(super) async fn enroll(
        &self,
        stream: &mut transport::Stream,
        repo: &str,
        deadline: Instant,
    ) -> Result<Option<Installation>> {
        stream.write_u16(PULL).await?;
        send(
            stream,
            &Request {
                repo: repo.to_owned(),
                unsigned: self.skip_signature_verification,
            },
        )
        .await?;
        let Access::Ongoing { signer } = read(stream)
            .await
            .wrap_err("could not read the pull offer. Check the other terminal for errors and confirm both computers support pull enrollment")?
        else {
            confirm(
                "Only one-time access was offered. Continue without automatic updates?",
                deadline,
            )
            .await?;
            return Ok(None);
        };
        let allowed = match (self.skip_signature_verification, signer) {
            (false, Some(key)) => {
                let (key, fp) = public_key(&key)?;
                safe_eprintln!("SSH signing key    {fp}");
                safe_eprintln!(
                    "Anyone with this signing key can run code as root through updates."
                );
                confirm(
                    "Does the fingerprint match the key you trust on the other computer?",
                    deadline,
                )
                .await?;
                let file = tempfile::NamedTempFile::new()?;
                std::fs::write(file.path(), format!("bootstrap namespaces=\"git\" {key}\n"))?;
                Some(file)
            }
            (true, None) => {
                safe_eprintln!(
                    "Anyone who can update this ref, including automation, can run code as root."
                );
                confirm("Skip commit signature verification?", deadline).await?;
                None
            }
            _ => bail!("the offer does not match the selected signature policy"),
        };
        safe_eprintln!(
            "The private deploy key will stay in the root-owned pull directory. GitHub will receive only the public key."
        );
        confirm("Create or reuse this computer's deploy key?", deadline).await?;
        let output = Self::privileged()?
            .args(["key", "--repo", repo])
            .stderr(std::process::Stdio::inherit())
            .output()?;
        if !output.status.success() {
            bail!("could not prepare the deploy key");
        }
        let (key, fp) = public_key(std::str::from_utf8(&output.stdout)?)?;
        safe_eprintln!("Deploy key    {fp}");
        safe_eprintln!(
            "If you stop here, remove the unused local key with sudo mise bootstrap pull uninstall --deploy-key {repo}"
        );
        send(stream, &key).await?;
        Ok(Some(Installation { allowed }))
    }

    pub(super) async fn install(
        &self,
        mut stream: transport::Stream,
        repo: &str,
        Installation { allowed }: Installation,
    ) -> Result<()> {
        let id: Option<u64> = tokio::time::timeout(super::WINDOW, read(&mut stream))
            .await
            .wrap_err("timed out waiting for deploy key registration")??;
        crate::ui::ctrlc::exit_on_ctrl_c(false);
        let installed = self.run_install(repo, id, allowed).await;
        stream.write_u8(u8::from(installed.is_ok())).await
            .wrap_err("could not report installation result. Check sudo mise bootstrap pull status and GitHub Settings > Deploy keys")?;
        stream.shutdown().await?;
        let (_, send) = stream.into_inner();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), send.stopped()).await;
        installed
    }

    async fn run_install(
        &self,
        repo: &str,
        id: Option<u64>,
        allowed: Option<tempfile::NamedTempFile>,
    ) -> Result<()> {
        let mut cmd = Self::privileged()?;
        cmd.args([
            "install",
            "--deploy-key",
            "--review",
            "--repo",
            &pull::deploy::github_url(repo)?,
            "--ref",
            self.branch.as_deref().unwrap_or("main"),
            "--interval",
            self.interval.as_deref().unwrap_or("30m"),
        ]);
        if let Some(id) = id {
            cmd.arg("--deploy-key-id").arg(id.to_string());
        }
        if let Some(file) = &allowed {
            cmd.arg("--allowed-signers").arg(file.path());
        } else {
            cmd.arg("--skip-signature-verification");
        }
        if let Some(user) = &self.user {
            cmd.args(["--user", user]);
        }
        for env in crate::env::MISE_ENV.iter() {
            cmd.args(["--env", env]);
        }
        let status = tokio::process::Command::from(cmd).status().await?;
        if !status.success() {
            bail!("automatic update installation cancelled or failed");
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933";

    #[test]
    fn only_one_public_signing_key_crosses_the_pair() {
        let (key, fingerprint) = public_key(&format!("{KEY} comment")).unwrap();
        assert_eq!(key, KEY);
        assert_eq!(fingerprint, public_key(KEY).unwrap().1);
        for text in [
            format!("{KEY}\nother {KEY}"),
            format!("operator {KEY}"),
            format!("command=x {KEY}"),
            KEY.replace("ssh-ed25519", "ssh-rsa"),
            "ssh-ed25519 AAAA".to_owned(),
        ] {
            assert!(public_key(&text).is_err());
        }
    }

    #[tokio::test]
    async fn enrollment_frames_are_bounded() {
        let (mut sender, mut receiver) = tokio::io::duplex(128);
        send(&mut sender, &Access::Once).await.unwrap();
        assert!(matches!(read(&mut receiver).await.unwrap(), Access::Once));
        assert!(send(&mut sender, &"x".repeat(8192)).await.is_err());
        sender.write_u16(8193).await.unwrap();
        assert!(read::<Request>(&mut receiver).await.is_err());
    }
}
