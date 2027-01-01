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
mod relay;
mod snapshot;
mod transport;

const WINDOW: Duration = Duration::from_secs(600);

fn terminal() -> Result<()> {
    if !prompt::can_confirm_on_terminal() {
        bail!("pairing needs an interactive terminal on both computers");
    }
    Ok(())
}

fn ask(question: &str) -> Result<String> {
    safe_eprintln!("{question} >");
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input)? == 0 {
        bail!("cancelled");
    }
    Ok(input.trim().to_string())
}

fn choice(question: &str, options: &[String]) -> Result<usize> {
    for (index, value) in options.iter().enumerate() {
        safe_eprintln!("  {}. {value}", index + 1);
    }
    let n = ask(question)?.parse::<usize>()?;
    if n == 0 || n > options.len() {
        bail!("invalid selection");
    }
    Ok(n - 1)
}

fn confirm(question: &str) -> Result<()> {
    if !prompt::confirm_on_terminal(question, false)?.is_yes() {
        bail!("cancelled");
    }
    Ok(())
}

impl Setup {
    pub(in crate::cli::bootstrap) async fn run(self) -> Result<()> {
        terminal()?;
        let network = transport::Network::new(
            self.internet,
            self.direct,
            self.relay.as_deref(),
            self.rendezvous.as_deref(),
        )?;
        let github = network.internet()
            || choice(
                "How should this computer get its configuration?",
                &[
                    "Fetch a GitHub repository".into(),
                    "Receive a local project".into(),
                ],
            )? == 0;
        let mut request = String::new();
        let mut git_ref = String::new();
        if github {
            request = repository(&ask("GitHub repository (OWNER/REPO)")?)?;
            if request.len() > 200 || request.ends_with(".git") {
                bail!("use OWNER/REPO without .git");
            }
            git_ref = ask("Branch or tag [default branch]")?;
            if git_ref.starts_with('-')
                || git_ref.len() > 240
                || !git_ref
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
            {
                bail!("invalid branch or tag");
            }
        }
        let root = crate::dirs::DATA.join("bootstrap-projects");
        std::fs::create_dir_all(&root)?;
        let staging = tempfile::Builder::new()
            .prefix("setup-")
            .tempdir_in(root.canonicalize()?)?;
        let checkout = staging.path().join("project");
        let git_ref = (!git_ref.is_empty()).then_some(git_ref.as_str());

        let received = timeout(WINDOW, self.receive(&network, &request, &checkout, git_ref)).await;

        let digest = received.wrap_err("setup session expired")??;
        safe_eprintln!(
            "Received project in {}",
            review::printable(&checkout.display().to_string())
        );
        let mut role = None;
        let mut commit = None;
        if let Some(digest) = digest {
            safe_eprintln!("Snapshot SHA-256    {digest}");
            confirm("Load this snapshot and preview changes? This can already run code.")?;
        } else {
            let url = format!("https://github.com/{request}.git");
            source::checkout_unapproved(&url, git_ref, &checkout)?;
            commit = Some(
                source::git_stdout(&checkout, ["rev-parse", "HEAD"])
                    .ok_or_else(|| err!("missing HEAD"))?,
            );
            role = Some(
                review::approve_source(&url, git_ref, &checkout, None, &checkout)
                    .await?
                    .ok_or_else(|| err!("project declined"))?,
            );
        }
        let run = |preview| -> Result<()> {
            if let Some(commit) = &commit {
                source::require_reviewed(&checkout, "HEAD", None, commit)?;
            }
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.arg("--cd").arg(&checkout).arg("bootstrap");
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
    ) -> Result<Option<String>> {
        let (endpoint, connection, mut tls) =
            transport::pair(network, true, self.anonymous).await?;
        tls.write_u16(request.len().try_into()?).await?;
        tls.write_all(request.as_bytes()).await?;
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
            endpoint.close().await;
            Ok(Some(snapshot::digest(&data)))
        } else {
            if tls.read_u8().await? != 1 {
                bail!("GitHub access declined");
            }
            clone_git(tls, request, checkout, git_ref).await?;
            // Give the offering peer time to observe the end of the HTTP/2 stream.
            let _ = timeout(Duration::from_secs(3), connection.closed()).await;
            endpoint.close().await;
            Ok(None)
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
        let offered = timeout(WINDOW, self.offer(&network)).await;

        offered.wrap_err("offer expired")?
    }

    async fn offer(&self, network: &transport::Network<'_>) -> Result<()> {
        let (endpoint, _connection, mut tls) = transport::pair(network, false, false).await?;
        let size = tls.read_u16().await?;
        if size == 0 {
            if network.internet() {
                bail!("local snapshots require LAN discovery or --direct");
            }
            let data = snapshot::build(&self.exclude)?;
            tls.write_u32(data.len().try_into()?).await?;
            tls.write_all(&data).await?;
            tls.flush().await?;
            if tls.read_u8().await? != 1 {
                bail!("snapshot was not received");
            }
            safe_eprintln!("Snapshot received.");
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
            safe_eprintln!(
                "Allow read-only Git access to {repo} until the clone ends or this 10-minute session expires."
            );
            confirm("Allow once? The other computer can keep a copy.")?;
            tls.write_u8(1).await?;
            tls.flush().await?;
            serve_git(tls, &repo).await?;
        }
        endpoint.close().await;
        Ok(())
    }
}
