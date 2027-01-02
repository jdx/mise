use super::super::{review, source};
use super::{Offer, Setup};
use crate::ui::prompt;
use jdx_err::{Result, WrapErr, bail, err};
use mise_util::github_relay::{
    repository,
    unix::{clone_git, serve_git},
};
use std::{path::Path, process::Command, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
mod enroll;
mod wizard;
use wizard::{ask, confirm};
mod relay;
mod snapshot;
mod transport;

const WINDOW: Duration = Duration::from_secs(600);

fn terminal() -> Result<()> {
    if !prompt::can_confirm_on_terminal() {
        bail!(
            "pairing needs an interactive terminal on both computers. To prepare commands without pairing, use mise bootstrap setup --plan with --repo OWNER/REPO or --local"
        );
    }
    Ok(())
}

// Keep global controls, including --no-hooks and explicit environments, in
// both children. Only the parent handles transport and the preview policy.
fn child_args(args: &[String]) -> Vec<&str> {
    let mut forwarded = vec![];
    let mut args = args.iter().skip(1).map(String::as_str);
    while let Some(arg) = args.next() {
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg, false), |(name, _)| (name, true));
        match name {
            "setup"
            | "--local"
            | "--plan"
            | "--direct"
            | "--internet"
            | "--anonymous"
            | "--pull"
            | "--skip-signature-verification"
            | "--dry-run" => {}
            "--interval" | "--user" | "--repo" | "--branch" | "--relay" | "--rendezvous"
            | "--cd" | "-C" => {
                if !inline {
                    args.next();
                }
            }
            _ if arg.starts_with("-C") && arg.len() > 2 => {}
            _ => {
                forwarded.push(arg);
                if source::global_option_takes_value(arg)
                    && let Some(value) = args.next()
                {
                    forwarded.push(value);
                }
            }
        }
    }
    forwarded
}

#[test]
fn preserve_setup_globals_only() {
    let args = [
        "mise",
        "-C",
        "old",
        "-E",
        "work",
        "--no-hooks",
        "bootstrap",
        "setup",
        "--pull",
        "--interval",
        "1m",
        "--skip-signature-verification",
        "--user=operator",
        "--internet=true",
        "--repo",
        "one/two",
        "--branch=main",
        "--rendezvous",
        "wss://example.org",
        "--relay=https://example.org",
        "--dry-run",
    ]
    .map(String::from);
    assert_eq!(child_args(&args), ["-E", "work", "--no-hooks", "bootstrap"]);
    let args = ["mise", "bootstrap", "setup", "--env", "setup"].map(String::from);
    assert_eq!(child_args(&args), ["bootstrap", "--env", "setup"]);
}

enum Receipt {
    Snapshot(String),
    Clone,
    Enrolled,
}

impl Setup {
    pub(in crate::cli::bootstrap) async fn run(mut self) -> Result<()> {
        if !self.plan {
            terminal()?;
        }
        self.choose_source()?;
        self.validate_pull()?;
        let network = transport::Network::new(
            self.internet,
            self.direct,
            self.relay.as_deref(),
            self.rendezvous.as_deref(),
        )?;
        if self.plan {
            return self.print_plan();
        }
        if self.pull {
            Self::privileged()?;
            if let Some(user) = &self.user {
                crate::system::bootstrap_user::BootstrapUser::lookup(user)?;
            }
        }
        let request = self.repo.as_deref().unwrap_or_default();
        let git_ref = self.branch.as_deref();
        let root = crate::dirs::DATA.join("bootstrap-projects");
        std::fs::create_dir_all(&root)?;
        let staging = tempfile::Builder::new()
            .prefix("setup-")
            .tempdir_in(root.canonicalize()?)?;
        let checkout = staging.path().join("project");

        let received = timeout(WINDOW, self.receive(&network, request, &checkout, git_ref)).await;

        network.close().await;
        let receipt = received.wrap_err("setup session expired")??;
        let digest = match receipt {
            Receipt::Enrolled => return Ok(()),
            Receipt::Snapshot(digest) => Some(digest),
            Receipt::Clone => None,
        };
        safe_eprintln!(
            "Received project in {}",
            review::printable(&checkout.display().to_string())
        );
        let mut role = None;
        let mut commit = None;
        if let Some(digest) = digest {
            safe_eprintln!("Snapshot SHA-256    {digest}");
            if !prompt::confirm_on_terminal(
                "Load this snapshot and preview changes? This can already run code.",
                false,
            )?
            .is_yes()
            {
                bail!("cancelled");
            }
        } else {
            let url = format!("https://github.com/{request}.git");
            source::checkout_unapproved(&url, git_ref, &checkout)?;
            let head = source::git_stdout(&checkout, ["rev-parse", "HEAD"])
                .ok_or_else(|| err!("missing HEAD"))?;
            role = Some(
                review::approve_source(&url, git_ref, &checkout, None, &checkout)
                    .await?
                    .ok_or_else(|| err!("project declined"))?,
            );
            source::require_reviewed(&checkout, "HEAD", None, &head)?;
            source::allow_git_code(&checkout)?;
            commit = Some(head);
        }
        let args = crate::env::ARGS.read().unwrap().clone();
        let run = |preview| -> Result<()> {
            if let Some(commit) = &commit {
                source::require_reviewed(&checkout, "HEAD", None, commit)?;
            }
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.arg("--cd").arg(&checkout).args(child_args(&args));
            if let Some(review::Role::Picked(name)) = &role {
                cmd.arg("--env").arg(name);
            }
            if preview {
                cmd.arg("--dry-run");
            }
            cmd.env(
                "MISE_TRUSTED_CONFIG_PATHS",
                std::env::join_paths([&checkout])?,
            );
            if !cmd.status()?.success() {
                bail!("bootstrap failed");
            }
            Ok(())
        };
        run(true)?;
        if !self.dry_run && review::approve_changes()? {
            let _ = staging.keep();
            run(false)?;
        }
        Ok(())
    }

    async fn receive(
        &self,
        network: &transport::Network<'_>,
        request: &str,
        checkout: &Path,
        git_ref: Option<&str>,
    ) -> Result<Receipt> {
        let (connection, mut tls) = transport::pair(network, true, self.anonymous).await?;
        if self.pull {
            if self.enroll(&mut tls, request, network.deadline).await? {
                tls.shutdown().await?;
                let (_, send) = tls.into_inner();
                let _ = send.stopped().await;
                return Ok(Receipt::Enrolled);
            }
        } else {
            tls.write_u16(request.len().try_into()?).await?;
            tls.write_all(request.as_bytes()).await?;
        }
        tls.flush().await?;
        if request.is_empty() {
            let n = tls.read_u32().await? as usize;
            if n > snapshot::LIMIT {
                bail!("snapshot exceeds 64 MiB");
            }
            let mut data = vec![0; n];
            tls.read_exact(&mut data).await?;
            std::fs::create_dir(checkout)?;
            snapshot::extract(&data, checkout)?;
            tls.write_u8(1).await?;
            tls.shutdown().await?;
            let (_, send) = tls.into_inner();
            let _ = send.stopped().await;

            Ok(Receipt::Snapshot(snapshot::digest(&data)))
        } else {
            if tls
                .read_u8()
                .await
                .wrap_err("GitHub access declined or offer disconnected")?
                != 1
            {
                bail!("GitHub access declined");
            }
            clone_git(tls, request, checkout, git_ref).await?;
            // Give the offering peer time to observe the end of the HTTP/2 stream.
            let _ = timeout(Duration::from_secs(3), connection.closed()).await;

            Ok(Receipt::Clone)
        }
    }
}

impl Offer {
    pub(in crate::cli::bootstrap) async fn run(self) -> Result<()> {
        terminal()?;
        let network = transport::Network::new(
            self.internet,
            self.direct,
            self.relay.as_deref(),
            self.rendezvous.as_deref(),
        )?;
        let mut pending = None;
        let offered = timeout(WINDOW, self.offer(&network, &mut pending)).await;
        if let Some(grant) = pending {
            if let Err(error) = grant.revoke().await {
                safe_eprintln!(
                    "Could not revoke key #{} ({error}). Remove it in GitHub Settings > Deploy keys.",
                    grant.id
                );
            } else {
                safe_eprintln!("Revoked deploy key #{} after incomplete setup.", grant.id);
            }
        }

        network.close().await;
        offered.wrap_err("offer expired")?
    }

    async fn offer(
        &self,
        network: &transport::Network<'_>,
        pending: &mut Option<enroll::Registration>,
    ) -> Result<()> {
        let (connection, mut tls) = transport::pair(network, false, false).await?;
        let size = tls.read_u16().await?;
        if size == 0 {
            if network.internet() {
                bail!("local snapshots require LAN discovery or --direct");
            }
            let data = tokio::select! {
                _ = connection.closed() => bail!("setup disconnected"),
                data = snapshot::build(&self.exclude, network.deadline) => data?,
            };
            tls.write_u32(data.len().try_into()?).await?;
            tls.write_all(&data).await?;
            tls.flush().await?;
            if tls.read_u8().await? != 1 {
                bail!("snapshot was not received");
            }
            safe_eprintln!("Snapshot received.");
        } else {
            let repo = if size == enroll::PULL {
                let Some(repo) = self.enroll(&mut tls, network.deadline, pending).await? else {
                    return Ok(());
                };
                repo
            } else {
                if size > 200 {
                    bail!("invalid repository");
                }
                let mut name = vec![0; size.into()];
                tls.read_exact(&mut name).await?;
                let repo = repository(std::str::from_utf8(&name)?)?;
                if repo.ends_with(".git") {
                    bail!("use OWNER/REPO without .git");
                }
                repo
            };
            safe_eprintln!(
                "Allow read-only Git access to {repo} until the clone ends or this 10-minute session expires."
            );
            tokio::select! {
                _ = connection.closed() => bail!("setup disconnected"),
                answer = confirm("Allow once? The other computer can keep a copy.", network.deadline) => answer?,
            }
            tls.write_u8(1).await?;
            tls.flush().await?;
            serve_git(tls, &repo).await?;
        }

        Ok(())
    }
}
