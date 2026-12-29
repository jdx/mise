use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::args::EnvVarArg;
use crate::agecrypt;
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{self, ConfigFile};
use crate::config::env_directive::EnvDirective;
use crate::config::{Config, ConfigPathOptions, Settings, resolve_target_config_path};
use crate::env::{self};
use crate::file::display_path;
use crate::ui::table;
use demand::Input;
use jdx_err::{Result, bail, err};
use tabled::Tabled;

/// Set, show, or list environment variables in mise.toml
///
/// `mise set KEY=VALUE` writes to the lowest-precedence TOML file in the nearest
/// config directory (`mise.toml` rather than `mise.local.toml`), creating
/// `mise.toml` in the current directory if there is none. Run in your home
/// directory, it writes to the global config. `mise set KEY` prints one value,
/// and `mise set` lists every variable with its source file. Use `--global`,
/// `--file`, or `-E <env>` to write elsewhere.
/// See https://mise.jdx.dev/configuration.html#target-file-for-write-operations
#[derive(Debug, usage_rs::Args)]
#[usage(aliases = ["ev", "env-vars"], verbatim_doc_comment,
    example(r###"mise set NODE_ENV=production"###, help = "Set NODE_ENV in mise.toml"),
    example(r###"mise set NODE_ENV
production"###, help = "Show one variable's value"),
    example("mise set", help = "List variables, their values, and their source files"),
    example("mise set -E staging NODE_ENV=staging", help = "Write the variable to mise.staging.toml"),
    example("mise set --prompt PASSWORD", help = "Prompt for the value; input is visible unless you add --age-encrypt"),
    example("cat private.key | mise set --stdin MY_KEY", help = "Read a multiline value from stdin"),
    example("mise set --age-encrypt --prompt API_KEY", help = "Prompt with hidden input and store the value encrypted with age (experimental)"))]
pub(crate) struct Set {
    /// Environment variables to set, such as NODE_ENV=production
    #[usage(value_name = "ENV_VAR", verbatim_doc_comment)]
    env_vars: Option<Vec<EnvVarArg>>,

    /// Write to mise.<ENV>.toml in the current directory, or to .mise.<ENV>.toml if that exists
    #[usage(short = 'E', long, overrides = &["global", "file"])]
    env: Option<String>,

    /// Set the environment variable in the global config file
    #[usage(short, long, verbatim_doc_comment, overrides = &["file", "env"])]
    global: bool,

    /// Set the environment variable in the global override file, `config.override.toml`
    ///
    /// The override file outranks all project config. With `--env`, writes
    /// `config.<ENV>.override.toml` instead. See
    /// https://mise.jdx.dev/configuration.html#override-file
    #[usage(long = "override", conflicts = ["global", "file"])]
    override_file: bool,

    /// [experimental] Encrypt the value with age before storing
    #[usage(long, requires = "env_vars")]
    age_encrypt: bool,

    /// [experimental] Age identity file whose public keys to encrypt to
    ///
    /// Without --age-recipient, --age-ssh-recipient, or --age-key-file, mise
    /// encrypts to the identities in the `age.key_file` setting (or
    /// ~/.config/mise/age.txt if it exists) and to ~/.ssh/id_ed25519 and
    /// ~/.ssh/id_rsa when they exist.
    #[usage(long, value_name = "PATH", requires = "age_encrypt", value_hint = usage_rs::ValueHint::FilePath)]
    age_key_file: Option<PathBuf>,

    /// [experimental] Age recipient (x25519 public key) for encryption
    ///
    /// Can be used multiple times. Requires --age-encrypt.
    #[usage(long, value_name = "RECIPIENT", requires = "age_encrypt")]
    age_recipient: Vec<String>,

    /// [experimental] SSH recipient (public key or path) for age encryption
    ///
    /// Can be used multiple times. Requires --age-encrypt.
    #[usage(long, value_name = "PATH_OR_PUBKEY", requires = "age_encrypt")]
    age_ssh_recipient: Vec<String>,

    /// Render completions
    #[usage(long, hide = true)]
    complete: bool,

    /// The TOML file to update
    ///
    /// Can be a file or a directory. For a directory, mise uses the config file
    /// already in it, or creates one named by MISE_DEFAULT_CONFIG_FILENAME
    /// (default `mise.toml`):
    /// https://mise.jdx.dev/configuration/settings.html#default_config_filename
    /// To move the global config file, set MISE_GLOBAL_CONFIG_FILE:
    /// https://mise.jdx.dev/configuration/settings.html#global_config_file
    #[usage(long, visible_alias = "path", required = false, value_hint = usage_rs::ValueHint::AnyPath)]
    file: Option<PathBuf>,

    /// Show raw values instead of redacting secrets
    #[usage(long)]
    no_redact: bool,

    /// Prompt for environment variable values (input is masked only with --age-encrypt)
    #[usage(long)]
    prompt: bool,

    /// Remove the environment variable from config file
    ///
    /// Can be used multiple times.
    #[usage(long, value_name = "ENV_KEY", verbatim_doc_comment, visible_aliases = ["rm", "unset"], hide = true)]
    remove: Option<Vec<String>>,

    /// Read the value from stdin, for multiline input
    ///
    /// Pass a single key without a value; the value is read from stdin until EOF.
    #[usage(long, conflicts = "prompt", requires = "env_vars")]
    stdin: bool,
}

impl Set {
    /// The keys and values given on the command line.
    pub(crate) fn stored_values(&self) -> Vec<(&str, &str)> {
        self.env_vars
            .iter()
            .flatten()
            .filter_map(|var| Some((var.key.as_str(), var.value.as_deref()?)))
            .collect()
    }

    /// Decrypt a value if it's encrypted, otherwise return it as-is
    async fn decrypt_value_if_needed(
        key: &str,
        value: &str,
        directive: Option<&EnvDirective>,
    ) -> Result<String> {
        // If we have an Age directive, use the specialized decryption
        if let Some(EnvDirective::Age { .. }) = directive {
            agecrypt::decrypt_age_directive(directive.unwrap())
                .await
                .map_err(|e| err!("[experimental] Failed to decrypt {}: {}", key, e))
        }
        // Not encrypted, return as-is
        else {
            Ok(value.to_string())
        }
    }
    pub(crate) async fn run(mut self) -> Result<()> {
        if self.complete {
            return self.complete().await;
        }
        match (&self.remove, &self.env_vars) {
            (None, None) => {
                return self.list_all().await;
            }
            (None, Some(env_vars))
                if env_vars.iter().all(|ev| ev.value.is_none()) && !self.prompt && !self.stdin =>
            {
                return self.get().await;
            }
            _ => {}
        }

        let filename = self.filename()?;
        if self.prompt || self.stdin {
            // A file that can't be edited fails before a value is asked for.
            get_mise_toml(&filename).await?;
        }

        if let Some(env_vars) = &self.env_vars
            && env_vars.len() == 1
            && env_vars[0].value.is_none()
            && !self.prompt
            && !self.stdin
        {
            let key = &env_vars[0].key;
            // Use Config's centralized env loading which handles decryption
            let full_config = Config::get().await?;
            let env = full_config.env().await?;
            match env.get(key) {
                Some(value) => {
                    miseprintln!("{value}");
                }
                None => bail!("Environment variable {key} not found"),
            }
            return Ok(());
        }

        let mut env_vars = self.env_vars.take();
        if let Some(env_vars) = &mut env_vars {
            // Prompt for values if requested
            if self.prompt {
                if mise_util::env::prompts_disabled() {
                    bail!("--prompt needs a prompt, but `prompt` is disabled");
                }
                let theme = crate::ui::theme::get_theme();
                for ev in env_vars.iter_mut() {
                    if ev.value.is_none() {
                        let prompt_msg = format!("Enter value for {}", ev.key);
                        let value = Input::new(&prompt_msg)
                            .password(self.age_encrypt) // Mask input if encrypting
                            .theme(&theme)
                            .run()?;
                        ev.value = Some(value);
                    }
                }
            }

            // Read value from stdin if requested
            if self.stdin {
                if env_vars.len() != 1 {
                    bail!("--stdin requires exactly one environment variable key");
                }
                let ev = &mut env_vars[0];
                if ev.value.is_some() {
                    bail!(
                        "--stdin reads the value from stdin; do not provide a value with KEY=VALUE syntax"
                    );
                }
                let mut value = String::new();
                std::io::stdin().read_to_string(&mut value)?;
                // Strip a single trailing newline (matches `gh secret set` behavior)
                if value.ends_with("\r\n") {
                    value.truncate(value.len() - 2);
                } else if value.ends_with('\n') {
                    value.truncate(value.len() - 1);
                }
                ev.value = Some(value);
            }
        }

        // Typing or piping a value in can take long, so the file is locked and read after that.
        let _lock = config_file::lock_for_edit(&filename)?;
        let mut mise_toml = get_mise_toml(&filename).await?;
        if let Some(env_names) = &self.remove {
            for name in env_names {
                mise_toml.remove_env(name)?;
            }
        }

        if let Some(env_vars) = env_vars {
            // Handle age encryption if requested
            if self.age_encrypt {
                Settings::get().ensure_experimental(mise_config::experimental::AGE.what)?;
                // Collect recipients once before the loop to avoid repeated I/O
                let recipients = self.collect_age_recipients().await?;
                for ev in env_vars {
                    match ev.value {
                        Some(value) => {
                            let age_directive =
                                agecrypt::create_age_directive(ev.key.clone(), &value, &recipients)
                                    .await?;
                            if let crate::config::env_directive::EnvDirective::Age {
                                value: encrypted_value,
                                format,
                                ..
                            } = age_directive
                            {
                                mise_toml.update_env_age(&ev.key, &encrypted_value, format)?;
                            }
                        }
                        None => bail!("{} has no value", ev.key),
                    }
                }
            } else {
                for ev in env_vars {
                    match ev.value {
                        Some(value) => mise_toml.update_env(&ev.key, value)?,
                        None => bail!("{} has no value", ev.key),
                    }
                }
            }
        }
        mise_toml.save()
    }

    async fn complete(&self) -> Result<()> {
        let config = Config::get().await?;
        for ev in self.cur_env(&config).await? {
            miseprintln!("{}", ev.key);
        }
        Ok(())
    }

    async fn list_all(self) -> Result<()> {
        let config = Config::get().await?;
        // Ensure env_results (and thus env-based redactions) are loaded
        // even when --file or -E bypasses env_with_sources() in cur_env().
        if !self.no_redact {
            let _ = config.env_results().await?;
        }
        let mut env = self.cur_env(&config).await?;
        if !self.no_redact {
            for row in &mut env {
                row.value = config.redact(&row.value);
            }
        }
        let mut table = tabled::Table::new(env);
        table::print(&mut table, false)?;
        Ok(())
    }

    async fn get(self) -> Result<()> {
        // Determine config file path before moving env_vars
        let config_path = if let Some(file) = &self.file {
            Some(file.clone())
        } else if self.env.is_some() {
            Some(self.filename()?)
        } else if !self.global {
            // Check for local config file when no specific file or environment is specified
            // Check for mise.toml in current directory first
            let cwd = env::current_dir()?;
            let mise_toml = cwd.join("mise.toml");
            if mise_toml.exists() {
                Some(mise_toml)
            } else {
                // Fall back to .mise.toml if mise.toml doesn't exist
                let dot_mise_toml = cwd.join(".mise.toml");
                if dot_mise_toml.exists() {
                    Some(dot_mise_toml)
                } else {
                    None // Fall back to global config if no local config exists
                }
            }
        } else {
            None
        };

        let filter = self.env_vars.unwrap();

        // Handle global config case first
        if config_path.is_none() {
            let config = Config::get().await?;
            let env_with_sources = config.env_with_sources().await?;
            // env_with_sources already contains decrypted values
            for eva in filter {
                if let Some((value, _source)) = env_with_sources.get(&eva.key) {
                    miseprintln!("{value}");
                } else {
                    bail!("Environment variable {} not found", eva.key);
                }
            }
            return Ok(());
        }

        // Get the config to access directives directly
        let config = MiseToml::from_file(&config_path.unwrap()).unwrap_or_default();

        // For local configs, check directives directly
        let env_entries = config.env_entries()?;
        for eva in filter {
            // `[[env]]` groups can set a key more than once. mise applies the entries with
            // `tools = true` after the others, so its value is the last of those, or the last
            // entry when no group uses the option
            let last = |tools: bool| {
                env_entries.iter().rev().find_map(|ev| match ev {
                    EnvDirective::Val(k, v, _)
                    | EnvDirective::Age {
                        key: k, value: v, ..
                    } if k == &eva.key && ev.options().tools == tools => {
                        Some((v.clone(), Some(ev)))
                    }
                    _ => None,
                })
            };
            match last(true).or_else(|| last(false)) {
                Some((value, directive)) => {
                    // this does not obey strict=false, since we want to fail if the decryption fails
                    let decrypted =
                        Self::decrypt_value_if_needed(&eva.key, &value, directive).await?;
                    miseprintln!("{decrypted}");
                }
                None => bail!("Environment variable {} not found", eva.key),
            }
        }
        Ok(())
    }

    async fn cur_env(&self, config: &Arc<Config>) -> Result<Vec<Row>> {
        let redact = !self.no_redact;
        let rows = if let Some(file) = &self.file {
            let mise_toml = MiseToml::from_file(file).unwrap_or_default();
            Self::rows_from_directives(mise_toml.env_entries()?, file, redact)
        } else if self.env.is_some() {
            // When -E flag is used, read from the environment-specific file
            let filename = self.filename()?;
            let mise_toml = MiseToml::from_file(&filename).unwrap_or_default();
            Self::rows_from_directives(mise_toml.env_entries()?, &filename, redact)
        } else {
            config
                .env_with_sources()
                .await?
                .iter()
                .map(|(key, (value, source))| Row {
                    key: key.clone(),
                    value: value.clone(),
                    source: display_path(source),
                })
                .collect()
        };
        Ok(rows)
    }

    fn rows_from_directives(
        directives: Vec<EnvDirective>,
        source: &Path,
        redact: bool,
    ) -> Vec<Row> {
        directives
            .into_iter()
            .filter_map(|ed| match ed {
                EnvDirective::Val(key, value, opts) => Some(Row {
                    key,
                    value: if redact && opts.redact.unwrap_or(false) {
                        "[redacted]".to_string()
                    } else {
                        value
                    },
                    source: display_path(source),
                }),
                EnvDirective::Age {
                    key,
                    value,
                    options,
                    ..
                } => Some(Row {
                    key,
                    // Age defaults to redacting unless explicitly redact=false
                    value: if redact && options.redact != Some(false) {
                        "[redacted]".to_string()
                    } else {
                        value
                    },
                    source: display_path(source),
                }),
                _ => None,
            })
            .collect()
    }

    fn filename(&self) -> Result<PathBuf> {
        let opts = ConfigPathOptions {
            global: self.global,
            path: self.file.clone(),
            env: self.env.clone(),
            cwd: None,                // Use current working directory
            prefer_toml: true,        // mise set only works with TOML files
            prevent_home_local: true, // When in HOME, use global config
            override_file: self.override_file,
            ..Default::default()
        };
        resolve_target_config_path(opts)
    }

    async fn collect_age_recipients(&self) -> Result<Vec<Box<dyn age::Recipient + Send>>> {
        use age::Recipient;

        let mut recipients: Vec<Box<dyn Recipient + Send>> = Vec::new();

        // Add x25519 recipients from command line
        for recipient_str in &self.age_recipient {
            if let Some(recipient) = agecrypt::parse_recipient(recipient_str)? {
                recipients.push(recipient);
            }
        }

        // Add SSH recipients from command line
        for ssh_arg in &self.age_ssh_recipient {
            let path = Path::new(ssh_arg);
            if path.exists() {
                // It's a file path
                recipients.push(agecrypt::load_ssh_recipient_from_path(path).await?);
            } else {
                // Try to parse as a direct SSH public key
                if let Some(recipient) = agecrypt::parse_recipient(ssh_arg)? {
                    recipients.push(recipient);
                }
            }
        }

        // If no recipients were provided, use defaults
        if recipients.is_empty()
            && (self.age_recipient.is_empty()
                && self.age_ssh_recipient.is_empty()
                && self.age_key_file.is_none())
        {
            recipients = agecrypt::load_recipients_from_defaults().await?;
        }

        // Load recipients from key file if specified
        if let Some(key_file) = &self.age_key_file {
            let key_file_recipients = agecrypt::load_recipients_from_key_file(key_file).await?;
            recipients.extend(key_file_recipients);
        }

        if recipients.is_empty() {
            bail!(
                "[experimental] No age recipients provided. Use --age-recipient, --age-ssh-recipient, or --age-key-file"
            );
        }

        Ok(recipients)
    }
}

pub(crate) async fn get_mise_toml(filename: &Path) -> Result<MiseToml> {
    let path = env::current_dir()?.join(filename);
    // Before the exists/does-not-exist split, so a `.tool-versions` says why it is refused instead
    // of failing later as invalid TOML, and so a name mise cannot read back is never created.
    crate::config::config_file::ensure_writable_as_toml(&path).await?;
    let mise_toml = if path.exists() {
        MiseToml::from_file(&path)?
    } else {
        MiseToml::init(&path)
    };

    Ok(mise_toml)
}

#[derive(Tabled, Debug, Clone)]
struct Row {
    key: String,
    value: String,
    source: String,
}
