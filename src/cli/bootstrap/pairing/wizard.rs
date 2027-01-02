//! Gather the source locally before advertising. Only prompts made during
//! a transfer run on a blocking worker, with the session's shared deadline.
use super::{Setup, relay, repository, terminal};
use crate::ui::theme::get_theme;
use demand::{Confirm, DemandOption, Input, Navigation, PromptHandle, Select, Wizard};
use jdx_err::{Result, bail};
use std::{io, time::Instant};

fn repo_name(value: &str) -> Result<String> {
    let repo = repository(value.trim())?;
    if repo.len() > 200 || repo.ends_with(".git") {
        bail!("use OWNER/REPO without .git");
    }
    Ok(repo)
}

fn branch(value: &str) -> Result<Option<String>> {
    let value = value.trim();
    if value.starts_with('-')
        || value.len() > 240
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
    {
        bail!("invalid branch or tag");
    }
    Ok((!value.is_empty()).then(|| value.to_string()))
}

impl Setup {
    pub(super) fn choose_source(&mut self) -> Result<()> {
        if let Some(server) = &self.rendezvous {
            relay::server_url(server)?;
        }
        let internet = self.internet || self.relay.is_some() || self.rendezvous.is_some();
        if self.local && internet {
            bail!("local snapshots require LAN discovery or --direct");
        }
        if let Some(repo) = &self.repo {
            self.repo = Some(repo_name(repo)?);
            self.branch = branch(self.branch.as_deref().unwrap_or_default())?;
            return Ok(());
        }
        if self.local {
            return Ok(());
        }
        if self.plan {
            bail!("use --plan with --repo OWNER/REPO or --local");
        }

        #[derive(Clone, Copy)]
        enum Route {
            Lan,
            Direct,
            Internet,
        }
        let manual = internet || self.direct;
        let theme = get_theme();
        Wizard::new("Set up this computer")
            .theme(&theme)
            .section_if(
                "Source",
                |_| !internet,
                |s: &mut Self, theme| {
                    s.local = Select::new("How should this computer get its configuration?")
                        .theme(theme)
                        .option(
                            DemandOption::with_label("Fetch a GitHub repository", false)
                                .description("Use the other computer's GitHub access once"),
                        )
                        .option(
                            DemandOption::with_label("Receive a local project", true)
                                .description("Copy reviewed files from the other computer"),
                        )
                        .run()?;
                    if s.local {
                        s.repo = None;
                        s.branch = None;
                    }
                    Ok(if manual && s.local {
                        Navigation::Done
                    } else {
                        Navigation::Next
                    })
                },
            )
            .section_if(
                "Repository",
                |s| !s.local,
                |s, theme| {
                    s.repo = Some(
                        Input::new("GitHub repository (OWNER/REPO)")
                            .theme(theme)
                            .default_value(s.repo.as_deref().unwrap_or_default())
                            .placeholder("owner/workstation")
                            .run_parsed(repo_name)?,
                    );
                    Ok(Navigation::Next)
                },
            )
            .section_if(
                "Revision",
                |s| !s.local,
                |s, theme| {
                    s.branch = Input::new("Branch or tag")
                        .theme(theme)
                        .default_value(s.branch.as_deref().unwrap_or_default())
                        .placeholder("default branch")
                        .run_parsed(branch)?;
                    Ok(if manual {
                        Navigation::Done
                    } else {
                        Navigation::Next
                    })
                },
            )
            .section_if(
                "Connection",
                |_| !manual,
                |s, theme| {
                    let mut picker = Select::new("How should the computers connect?")
                        .theme(theme)
                        .option(
                            DemandOption::with_label("Local network", Route::Lan)
                                .description("Discover this computer automatically"),
                        )
                        .option(
                            DemandOption::with_label("Direct", Route::Direct)
                                .description("Paste an invitation with a reachable address"),
                        );
                    if !s.local {
                        picker = picker.option(
                            DemandOption::with_label("Internet", Route::Internet)
                                .description("Use iroh's public relays and a pasted invitation"),
                        );
                    }
                    let route = picker.run()?;
                    s.direct = matches!(route, Route::Direct);
                    s.internet = matches!(route, Route::Internet);
                    Ok(Navigation::Done)
                },
            )
            .run(self)?;
        Ok(())
    }

    // Give an agent argument vectors, never a shell string or an approval.
    pub(super) fn print_plan(&self) -> Result<()> {
        let args = crate::env::ARGS.read().unwrap();
        let mut setup = vec!["mise"];
        setup.extend(
            args.iter()
                .skip(1)
                .map(String::as_str)
                .filter(|a| *a != "--plan" && !a.starts_with("--plan=")),
        );
        let mut offer = vec!["mise", "bootstrap", "offer"];
        if self.internet {
            offer.push("--internet");
        }
        if self.direct {
            offer.push("--direct");
        }
        if let Some(url) = &self.relay {
            offer.extend(["--relay", url]);
        }
        if let Some(url) = &self.rendezvous {
            offer.extend(["--rendezvous", url]);
        }
        let plan = serde_json::json!({
            "setup": setup,
            "offer": offer,
            "requires_terminal": true,
            "approvals": [
                "Compare the full name on both computers",
                "Approve one repository or the exact file list on the offering computer",
                "Review the source before previewing it, as loading can run code"
            ],
            "ask_to_apply": !self.dry_run,
        });
        miseprintln!("{}", serde_json::to_string_pretty(&plan)?);
        Ok(())
    }
}

// The guard travels through the channel. Dropping the future before the
// worker even starts still cancels the prompt when the send fails.
pub(super) struct Cancel(pub(super) PromptHandle);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn prompt<T: Send + 'static>(
    deadline: Instant,
    run: impl FnOnce(tokio::sync::oneshot::Sender<Cancel>) -> io::Result<T> + Send + 'static,
) -> Result<T> {
    terminal()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut worker = tokio::task::spawn_blocking(move || run(tx));
    let Ok(cancel) = rx.await else {
        return Ok(worker.await??);
    };
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! {
            value = &mut worker => return Ok(value??),
            _ = tick.tick() => {
                let seconds = deadline.saturating_duration_since(Instant::now()).as_secs();
                cancel.0.set_description(format!("Session expires in {}:{:02}", seconds / 60, seconds % 60));
            }
        }
    }
}

pub(super) async fn ask(question: &'static str, deadline: Instant) -> Result<String> {
    prompt(deadline, move |tx| {
        let theme = get_theme();
        let mut input = Input::new(question).theme(&theme).deadline(deadline);
        let _ = tx.send(Cancel(input.handle()));
        input.run().map(|s| s.trim().to_owned())
    })
    .await
}

pub(super) async fn confirm(question: &str, deadline: Instant) -> Result<()> {
    let question = question.to_owned();
    if !prompt(deadline, move |tx| {
        let theme = get_theme();
        let mut confirm = Confirm::new(question)
            .theme(&theme)
            .selected(false)
            .deadline(deadline);
        let _ = tx.send(Cancel(confirm.handle()));
        confirm.run()
    })
    .await?
    {
        bail!("cancelled");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_prompt_releases_terminal() -> Result<()> {
        use nix::sys::termios::{LocalFlags, tcgetattr};
        use std::{
            process::{Command, Stdio},
            time::Duration,
        };

        // Run the real blocking prompt in a child with its own terminal.
        const CHILD: &str = "MISE_TEST_DISCONNECT_PROMPT";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()?;
            runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(60);
            tokio::select! {
                result = ask("Invitation", deadline) => panic!("prompt ended early: {result:?}"),
                _ = async {
                    while tcgetattr(io::stdin()).unwrap().local_flags.contains(LocalFlags::ICANON) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {} // Drop the future like a peer disconnect.
            }
        });
            // Shutdown joins the blocking worker. The parent bounds the wait.
            drop(runtime);
            return Ok(());
        }

        let name = concat!(module_path!(), "::disconnected_prompt_releases_terminal");
        let (_, name) = name.split_once("::").unwrap();
        let pty = nix::pty::openpty(None, None)?;
        let before = tcgetattr(&pty.slave)?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env_clear()
            .env("TERM", "xterm")
            // Keep the harness slot and its initialized fixtures. Resetting
            // them here would unlink the parent test process's working directory.
            .env("__MISE_TEST_FIXTURES_READY", "1")
            .envs(
                std::env::var_os("NEXTEST_TEST_GLOBAL_SLOT")
                    .map(|slot| ("NEXTEST_TEST_GLOBAL_SLOT", slot)),
            )
            .env(CHILD, "1")
            .stdin(Stdio::from(pty.slave.try_clone()?))
            .stderr(Stdio::from(pty.slave.try_clone()?))
            .spawn()?;
        nix::fcntl::fcntl(
            &pty.master,
            nix::fcntl::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )?;
        let limit = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        loop {
            let exited = child.try_wait()?;
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = nix::unistd::read(&pty.master, &mut buf) {
                output.extend_from_slice(&buf[..n]);
            }
            if let Some(status) = exited {
                assert!(status.success(), "{}", String::from_utf8_lossy(&output));
                break;
            }
            if Instant::now() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                bail!("prompt worker did not stop");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(std::env::current_dir()?.is_dir());
        assert!(String::from_utf8_lossy(&output).contains("Invitation"));
        assert_eq!(tcgetattr(&pty.slave)?, before);
        nix::fcntl::fcntl(
            &pty.slave,
            nix::fcntl::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )?;
        nix::unistd::write(&pty.master, b"next\n")?;
        let mut line = [0; 5];
        loop {
            match nix::unistd::read(&pty.slave, &mut line) {
                Err(nix::errno::Errno::EAGAIN) if Instant::now() < limit => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => {
                    assert_eq!(result?, 5);
                    break;
                }
            }
        }
        assert_eq!(line, *b"next\n");
        Ok(())
    }
}
