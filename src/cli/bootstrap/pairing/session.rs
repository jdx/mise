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

// Read canonical terminal lines without blocking the session timeout or
// leaving a background reader behind after cancellation.
async fn ask(question: &str) -> Result<String> {
    read_answer(std::io::stdin(), question).await
}

async fn read_answer(input: impl std::os::fd::AsFd, question: &str) -> Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    // macOS kqueue rejects /dev/tty. Reopen the actual device so that
    // O_NONBLOCK only affects this reader, not the caller's stdin.
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY | nix::libc::O_NOFOLLOW)
        .open(nix::unistd::ttyname(input)?)?;
    // SAFETY: AsyncFd owns the File and its descriptor stays open and
    // unchanged until the registration is dropped.
    let tty = unsafe { tokio::io::unix::AsyncFd::register(tty) }?;
    safe_eprintln!("{question} >");
    let mut input = [0; 4096];
    let size = tty
        .async_io(tokio::io::Interest::READABLE, |mut file| {
            std::io::Read::read(&mut file, &mut input)
        })
        .await?;
    if size == 0 || input[size - 1] != b'\n' {
        bail!("cancelled or incomplete terminal input");
    }
    Ok(std::str::from_utf8(&input[..size])?.trim().to_string())
}

#[tokio::test]
async fn read_answer_from_pty() -> Result<()> {
    let pty = nix::pty::openpty(None, None)?;
    nix::unistd::write(&pty.master, b"yes\n")?;
    let answer = timeout(Duration::from_secs(5), read_answer(&pty.slave, "test")).await??;
    assert_eq!(answer, "yes");
    Ok(())
}

async fn choice(question: &str, options: &[String]) -> Result<usize> {
    for (index, value) in options.iter().enumerate() {
        safe_eprintln!("  {}. {value}", index + 1);
    }
    let n = ask(question).await?.parse::<usize>()?;
    if n == 0 || n > options.len() {
        bail!("invalid selection");
    }
    Ok(n - 1)
}

async fn confirm(question: &str) -> Result<()> {
    terminal()?;
    let answer = ask(&format!("{question} [y/N]")).await?;
    if !answer.eq_ignore_ascii_case("y") && !answer.eq_ignore_ascii_case("yes") {
        bail!("cancelled");
    }
    Ok(())
}

// Keep global controls, including --no-hooks and explicit environments, in
// both children. Only the parent handles transport and the preview policy.
fn child_args(args: &[String]) -> Vec<&str> {
    let mut forwarded = vec![];
    let mut args = args.iter().skip(1).map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "setup" | "--direct" | "--internet" | "--anonymous" | "--dry-run" => {}
            "--relay" | "--rendezvous" | "--cd" | "-C" => {
                args.next();
            }
            _ if arg.starts_with("--relay=")
                || arg.starts_with("--rendezvous=")
                || arg.starts_with("--cd=")
                || arg.starts_with("-C") && arg.len() > 2 => {}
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
            )
            .await?
                == 0;
        let mut request = String::new();
        let mut git_ref = String::new();
        if github {
            request = repository(&ask("GitHub repository (OWNER/REPO)").await?)?;
            if request.len() > 200 || request.ends_with(".git") {
                bail!("use OWNER/REPO without .git");
            }
            git_ref = ask("Branch or tag [default branch]").await?;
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

        network.close().await;
        let digest = received.wrap_err("setup session expired")??;
        safe_eprintln!(
            "Received project in {}",
            review::printable(&checkout.display().to_string())
        );
        let mut role = None;
        let mut commit = None;
        if let Some(digest) = digest {
            safe_eprintln!("Snapshot SHA-256    {digest}");
            confirm("Load this snapshot and preview changes? This can already run code.").await?;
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
    ) -> Result<Option<String>> {
        let (connection, mut tls) = transport::pair(network, true, self.anonymous).await?;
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

            Ok(Some(snapshot::digest(&data)))
        } else {
            if tls.read_u8().await? != 1 {
                bail!("GitHub access declined");
            }
            clone_git(tls, request, checkout, git_ref).await?;
            // Give the offering peer time to observe the end of the HTTP/2 stream.
            let _ = timeout(Duration::from_secs(3), connection.closed()).await;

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

        network.close().await;
        offered.wrap_err("offer expired")?
    }

    async fn offer(&self, network: &transport::Network<'_>) -> Result<()> {
        let (_connection, mut tls) = transport::pair(network, false, false).await?;
        let size = tls.read_u16().await?;
        if size == 0 {
            if network.internet() {
                bail!("local snapshots require LAN discovery or --direct");
            }
            let data = snapshot::build(&self.exclude).await?;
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
            confirm("Allow once? The other computer can keep a copy.").await?;
            tls.write_u8(1).await?;
            tls.flush().await?;
            serve_git(tls, &repo).await?;
        }

        Ok(())
    }
}
