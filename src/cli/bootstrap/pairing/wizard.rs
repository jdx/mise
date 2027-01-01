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
                    match picker.run()? {
                        Route::Lan => {}
                        Route::Direct => s.direct = true,
                        Route::Internet => s.internet = true,
                    }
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
