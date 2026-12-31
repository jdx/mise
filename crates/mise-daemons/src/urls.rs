//! Stable hostnames for project daemons, so an HTTP service keeps one URL
//! across worktrees instead of moving with its port.
//!
//! Pitchfork's reverse proxy routes `<daemon>.<worktree>.<project>.<tld>` to
//! whichever port the daemon actually bound. mise derives the same hostname at
//! configuration time and exports it, so a sibling service can be pointed at
//! `{{ env.API_URL }}` and never has to learn the port. Databases keep
//! `port = "auto"`: the proxy speaks HTTP, and a Postgres client does not.
use super::DaemonSettings;
use jdx_err::{Result, bail};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Pitchfork release that understands `worktree_label` and per-daemon `proxy`.
/// Named in errors and docs so an older supervisor's rejection is explicable.
pub const REQUIRED_PITCHFORK: &str = "2.26.0";

/// The `proxy` value that serves a daemon at its checkout's own address, with
/// no daemon component.
pub const APEX_LABEL: &str = "@";

/// Pitchfork release that understands `proxy = "@"` and `primary_label`.
pub const APEX_PITCHFORK: &str = "2.39.0";

/// Maximum length of one DNS label (RFC 1035).
const MAX_LABEL_LEN: usize = 63;

/// Maximum length of a whole hostname (RFC 1035), which the labels share with
/// the configured TLD.
const MAX_HOSTNAME_LEN: usize = 253;

/// The hostname components a project root contributes, shared by every daemon
/// declared there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootLabels {
    /// Identifies the project itself across all of its checkouts.
    pub project: Option<String>,
    /// Separates this checkout from the project's others: a linked worktree's
    /// label, or the primary checkout's `primary_label`. Without that key the
    /// primary checkout has none, and its daemons sit directly under the
    /// project label.
    pub worktree: Option<String>,
    /// The project label comes from `[daemons_settings] label`, which other
    /// projects may serve under too.
    pub shared: bool,
}

impl RootLabels {
    /// The hostname suffix these labels contribute, under `tld`. `None` when
    /// the project could not be named, which leaves nothing to build on.
    fn suffix(&self, tld: &str) -> Option<String> {
        let project = self.project.as_deref()?;
        Some(match self.worktree.as_deref() {
            Some(worktree) => format!("{worktree}.{project}.{tld}"),
            None => format!("{project}.{tld}"),
        })
    }
}

/// What `proxy` asks for on one daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proxy {
    /// `proxy = false`: no hostname, and so no URL export.
    Disabled,
    /// `proxy = "label"`: the declaration names the hostname component, or is
    /// [`APEX_LABEL`] to have none.
    Label(String),
    /// Absent, or `proxy = true`: the label comes from the daemon's name.
    Derived,
}

/// The pitchfork proxy settings that decide what a hostname's URL looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySettings {
    pub https: bool,
    pub port: u16,
    /// Pitchfork's `proxy.advertised_port`: the port URLs carry when something
    /// forwards it to the listener. `None` when it is unset, or in LAN mode.
    pub advertised_port: Option<u16>,
    pub tld: String,
    /// Pitchfork's `general.worktree`. When off, its proxy routes no linked
    /// worktree, so none can take a name from the primary checkout.
    pub worktree_discovery: bool,
}

impl Default for ProxySettings {
    /// Pitchfork's own defaults. A machine with no proxy configuration still
    /// gets the URL it would have once the proxy is switched on, rather than no
    /// export at all, because `mise env` runs long before any supervisor does.
    fn default() -> Self {
        Self {
            https: true,
            port: 443,
            advertised_port: None,
            tld: "localhost".into(),
            worktree_discovery: true,
        }
    }
}

impl ProxySettings {
    /// The URL for a hostname. Mirrors pitchfork's own derivation: the scheme
    /// follows `proxy.https`, and the port is written out only when it is not
    /// the standard one for that scheme, so the common setup yields a bare
    /// `https://api.main.shop.localhost`. `proxy.advertised_port` stands in for
    /// the listener's port when it is set.
    pub fn url(&self, host: &str) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let standard = if self.https { 443 } else { 80 };
        let port = self.advertised_port.unwrap_or(self.port);
        if port == standard {
            format!("{scheme}://{host}")
        } else {
            format!("{scheme}://{host}:{port}")
        }
    }

    /// Where this checkout's own page lives, for `mise daemons urls`. A primary
    /// checkout without a `primary_label` has no page of its own; its stack is
    /// the project.
    pub fn stack_url(&self, labels: &RootLabels) -> Option<String> {
        let project = labels.project.as_deref()?;
        let worktree = labels.worktree.as_deref()?;
        self.page_url(&format!("{worktree}.{project}.{}", self.tld))
    }

    pub fn project_url(&self, labels: &RootLabels) -> Option<String> {
        let project = labels.project.as_deref()?;
        self.page_url(&format!("{project}.{}", self.tld))
    }

    /// Apply LAN mode, once every layer has been read. Pitchfork then serves the
    /// mDNS TLD and ignores the advertised port, which other devices cannot
    /// reach.
    fn settle_lan(&mut self, lan: &Lan) {
        if lan.on() {
            self.tld = "local".into();
            self.advertised_port = None;
        }
    }

    /// A page's URL, held to the same length a daemon's hostname is. Printing
    /// one DNS will not carry would offer a link that cannot be followed.
    fn page_url(&self, host: &str) -> Option<String> {
        hostname_fits(host).then(|| self.url(host))
    }
}

/// The user's effective proxy settings.
///
/// Read once per process: `mise env` resolves a URL for every daemon in the
/// project, and none of them can disagree about the scheme. Pitchfork layers
/// `/etc/pitchfork/config.toml`, the user config, project configs and finally
/// the environment; mise reads the two machine-wide files and the environment,
/// which are the layers that apply wherever the daemon is started from. A
/// project-level `[settings.proxy]` in a `pitchfork.toml` is deliberately not
/// consulted: it would make one project's URL depend on which directory the
/// supervisor happened to start in.
pub fn proxy_settings() -> &'static ProxySettings {
    static SETTINGS: LazyLock<ProxySettings> = LazyLock::new(read_proxy_settings);
    &SETTINGS
}

/// Where pitchfork keeps the user's own configuration. Deliberately not
/// XDG-aware: pitchfork resolves this as `PITCHFORK_CONFIG_DIR` or
/// `~/.config/pitchfork` and ignores `XDG_CONFIG_HOME`, so honouring it here
/// would read a different file from the one serving the URL.
fn user_config_dir() -> PathBuf {
    mise_util::env::var_path("PITCHFORK_CONFIG_DIR")
        .unwrap_or_else(|| mise_util::dirs::HOME.join(".config").join("pitchfork"))
}

/// Read a boolean the way pitchfork does. Its settings resolver accepts several
/// spellings and compares them without regard to case, so `HTTPS=FALSE` has to
/// mean here what it means there; treating it as true would export a URL whose
/// scheme the proxy never serves.
fn env_flag(value: &str) -> Option<bool> {
    let value = value.trim();
    match value {
        "1" => Some(true),
        "0" | "" => Some(false),
        _ if ["true", "yes", "y", "on"]
            .iter()
            .any(|known| value.eq_ignore_ascii_case(known)) =>
        {
            Some(true)
        }
        _ if ["false", "no", "n", "off"]
            .iter()
            .any(|known| value.eq_ignore_ascii_case(known)) =>
        {
            Some(false)
        }
        _ => None,
    }
}

fn read_proxy_settings() -> ProxySettings {
    let mut settings = ProxySettings::default();
    // Accumulated across the layers and settled once at the end; see below.
    let mut lan = Lan::default();
    for path in settings_dirs().map(|dir| dir.join(SETTINGS_FILE)) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
            debug!(
                "ignoring unparseable {}",
                mise_util::file::display_path(&path)
            );
            continue;
        };
        if let Some(value) = worktree_discovery(&doc) {
            settings.worktree_discovery = value;
        }
        let Some(proxy) = doc.get("settings").and_then(|s| s.get("proxy")) else {
            continue;
        };
        if let Some(https) = proxy.get("https").and_then(toml::Value::as_bool) {
            settings.https = https;
        }
        if let Some(port) = proxy
            .get("port")
            .and_then(toml::Value::as_integer)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
        {
            settings.port = port;
        }
        if let Some(port) = proxy
            .get("advertised_port")
            .and_then(toml::Value::as_integer)
        {
            settings.advertised_port = advertised_port(port);
        }
        if let Some(tld) = proxy.get("tld").and_then(toml::Value::as_str) {
            settings.tld = tld.to_string();
        }
        if let Some(value) = proxy.get("lan").and_then(toml::Value::as_bool) {
            lan.enabled = value;
        }
        // Pinning an address is how pitchfork documents turning LAN mode on, so
        // it is carried as itself and only implies LAN once the layers settle.
        if let Some(ip) = proxy.get("lan_ip").and_then(toml::Value::as_str) {
            lan.ip = ip.to_string();
        }
    }
    let lan = apply_proxy_env(&mut settings, lan, |key| mise_util::env::var(key).ok());
    // Applied once, after every layer. Doing it inside the loop would let a
    // later file's `tld` undo an earlier layer's LAN mode, which pitchfork
    // resolves the other way round: it settles the settings first, then the
    // proxy forces the mDNS TLD.
    settings.settle_lan(&lan);
    settings
}

/// A `proxy.advertised_port` value as pitchfork reads it: `0` unsets one from
/// an earlier layer, and a number that is no port falls back to the listener's.
fn advertised_port(value: i64) -> Option<u16> {
    u16::try_from(value).ok().filter(|p| *p > 0)
}

/// The machine-wide file in each of [`settings_dirs`].
const SETTINGS_FILE: &str = "config.toml";

/// Where pitchfork reads its settings from, the machine's before the user's.
fn settings_dirs() -> [PathBuf; 2] {
    [PathBuf::from("/etc/pitchfork"), user_config_dir()]
}

/// The environment variables [`proxy_settings`] reads. An exported URL depends
/// on them, so whatever keeps one has to notice when they change.
pub const PROXY_ENV: [&str; 9] = [
    "PITCHFORK_CONFIG_DIR",
    "PITCHFORK_PROXY_HTTPS",
    "PITCHFORK_PROXY_PORT",
    "PITCHFORK_PROXY_ADVERTISED_PORT",
    "PITCHFORK_PROXY_TLD",
    "PITCHFORK_PROXY_LAN",
    "PITCHFORK_PROXY_LAN_IP",
    "PITCHFORK_WORKTREE",
    "PITCHFORK_PROXY_WORKTREE",
];

/// `general.worktree` in one of pitchfork's configuration files, or the
/// `proxy.worktree` it was called before.
fn worktree_discovery(doc: &toml::Value) -> Option<bool> {
    let settings = doc.get("settings")?;
    ["general", "proxy"]
        .iter()
        .find_map(|table| settings.get(table)?.get("worktree")?.as_bool())
}

/// `lan` and `lan_ip` as the layers have left them. They settle independently
/// and only then decide the TLD, because `lan_ip` implies LAN mode: folding the
/// address into a running flag would let a later `lan = false` discard an
/// earlier address, and would leave a later empty address unable to clear one.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Lan {
    enabled: bool,
    ip: String,
}

impl Lan {
    /// Pitchfork forces the mDNS TLD when either says so.
    fn on(&self) -> bool {
        self.enabled || !self.ip.is_empty()
    }
}

/// Environment variables win over both files, exactly as pitchfork resolves
/// them. LAN is carried through rather than applied, because the caller settles
/// it once every layer has been read. `var` is taken as a closure so the
/// precedence can be tested without touching the process environment.
fn apply_proxy_env(
    settings: &mut ProxySettings,
    mut lan: Lan,
    var: impl Fn(&str) -> Option<String>,
) -> Lan {
    if let Some(https) = var("PITCHFORK_PROXY_HTTPS").as_deref().and_then(env_flag) {
        settings.https = https;
    }
    if let Some(port) = var("PITCHFORK_PROXY_PORT")
        .and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
    {
        settings.port = port;
    }
    if let Some(port) = var("PITCHFORK_PROXY_ADVERTISED_PORT").and_then(|p| p.trim().parse().ok()) {
        settings.advertised_port = advertised_port(port);
    }
    if let Some(tld) = var("PITCHFORK_PROXY_TLD").filter(|t| !t.trim().is_empty()) {
        settings.tld = tld.trim().to_string();
    }
    if let Some(value) = var("PITCHFORK_PROXY_LAN").as_deref().and_then(env_flag) {
        lan.enabled = value;
    }
    if let Some(ip) = var("PITCHFORK_PROXY_LAN_IP") {
        lan.ip = ip.trim().to_string();
    }
    if let Some(value) = ["PITCHFORK_WORKTREE", "PITCHFORK_PROXY_WORKTREE"]
        .iter()
        .find_map(|key| var(key).as_deref().and_then(env_flag))
    {
        settings.worktree_discovery = value;
    }
    lan
}

/// Reject a label that cannot survive as a DNS name. Pitchfork puts the label
/// straight into a hostname and, with `sync_hosts`, into `/etc/hosts`, so an
/// underscore or a trailing dash produces a name no browser will resolve.
pub fn validate_label(kind: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 63
        || value.starts_with('-')
        || value.ends_with('-')
        || !value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        bail!(
            "invalid {kind} {value:?}; use lowercase letters, numbers and '-', \
             up to 63 characters, not starting or ending with '-'"
        );
    }
    Ok(())
}

/// Fold a daemon name, namespace or directory name into something a hostname
/// can carry, exactly as pitchfork's `sanitize_label` does: letters lowercased,
/// digits kept, everything else a `-`, runs collapsed, ends trimmed, truncated
/// to 63 characters and trimmed again.
///
/// `None` when nothing usable is left, in which case there is no hostname to
/// offer. Repairing rather than rejecting is deliberate: these names were not
/// written as DNS labels by whoever chose them.
pub fn sanitize_label(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    let trimmed = if trimmed.len() > MAX_LABEL_LEN {
        trimmed[..MAX_LABEL_LEN].trim_end_matches('-')
    } else {
        trimmed
    };
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Whether a hostname still leaves room for the configured TLD. A name nothing
/// can resolve is worse than no name, and pitchfork refuses the same ones.
fn hostname_fits(host: &str) -> bool {
    host.len() <= MAX_HOSTNAME_LEN
}

/// The configuration files pitchfork reads in a directory, highest precedence
/// first.
pub(crate) const PITCHFORK_CONFIGS: [&str; 4] = [
    "pitchfork.local.toml",
    "pitchfork.toml",
    ".config/pitchfork.local.toml",
    ".config/pitchfork.toml",
];

/// `root` and the directories above it that are below `checkout`, nearest
/// first: where a nested project's pitchfork configuration can be.
fn nested_dirs<'a>(checkout: &'a Path, root: &'a Path) -> impl Iterator<Item = &'a Path> {
    root.ancestors()
        .take_while(move |dir| *dir != checkout && dir.starts_with(checkout))
}

/// Where the project at `root` sits inside `checkout`, when that is below the
/// checkout root and has pitchfork configuration of its own.
fn nested_project(checkout: &Path, root: &Path) -> Option<PathBuf> {
    nested_dirs(checkout, root)
        .find(|dir| PITCHFORK_CONFIGS.iter().any(|name| dir.join(name).exists()))
        .and_then(|dir| dir.strip_prefix(checkout).ok())
        .map(Path::to_path_buf)
}

/// The directories of one checkout pitchfork reads a label key from: its root,
/// then the nested project's directory.
fn label_dirs<'a>(
    checkout: &'a Path,
    nested: Option<&'a Path>,
) -> impl Iterator<Item = PathBuf> + 'a {
    std::iter::once(checkout.to_path_buf()).chain(nested.map(|rel| checkout.join(rel)))
}

/// A hostname label key, such as `worktree_label`, as a checkout's own
/// pitchfork configuration declares it.
///
/// Pitchfork reads these keys from the four configuration files in the checkout
/// itself, not from the file mise generates and registers, so mise has to read
/// them from the same place or the two would disagree about the hostname. The
/// highest-precedence file wins, as it does for `namespace`.
fn declared_label(checkout: &Path, nested: Option<&Path>, key: &str) -> Option<String> {
    label_dirs(checkout, nested).find_map(|dir| {
        PITCHFORK_CONFIGS.iter().find_map(|name| {
            // Refuses a FIFO or device, which in a sibling worktree would
            // otherwise hang a checkout that never loads it as a project.
            let doc = mise_util::file::read_config_to_string_if_exists(dir.join(name)).ok()??;
            let doc = toml::from_str::<toml::Value>(&doc).ok()?;
            Some(doc.get(key)?.as_str()?.to_string())
        })
    })
}

/// Render a declared label the way pitchfork does: it is a template that sees
/// only where the checkout is, as `worktree.name`, `worktree.parent` and
/// `worktree.path`. `None` when it does not render or leaves nothing usable.
fn render_label(key: &str, template: &str, dir: &Path) -> Option<String> {
    let name = |path: &Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let mut ctx = tera::Context::new();
    ctx.insert(
        "worktree",
        &std::collections::BTreeMap::from([
            ("name", name(dir)),
            ("parent", dir.parent().map(name).unwrap_or_default()),
            ("path", dir.to_string_lossy().into_owned()),
        ]),
    );
    let mut renderer = label_renderer();
    let rendered = renderer
        .add_raw_template(key, template)
        .and_then(|()| renderer.render(key, &ctx));
    match rendered {
        Ok(label) => sanitize_label(&label),
        Err(err) => {
            warn_once!(
                "[daemons] cannot render {key} in {}: {err}",
                mise_util::file::display_path(dir)
            );
            None
        }
    }
}

/// Pitchfork's engine for label templates: Tera's built-ins and its own
/// `default` filter. Not mise's, whose `exec`, `read_file` and `get_env` would
/// let an unreviewed pitchfork config run commands or name a host pitchfork
/// does not serve.
fn label_renderer() -> tera::Tera {
    let mut tera = tera::Tera::default();
    tera.register_filter(
        "default",
        |value: &tera::Value,
         kwargs: tera::Kwargs,
         _: &tera::State|
         -> tera::TeraResult<tera::Value> {
            let fallback = kwargs.must_get::<tera::Value>("value")?;
            let boolean = kwargs.get::<bool>("boolean")?.unwrap_or_default();
            if value.is_undefined() || value.is_none() || (boolean && !value.is_truthy()) {
                Ok(fallback)
            } else {
                Ok(value.clone())
            }
        },
    );
    tera
}

/// The label naming one linked worktree: what its own configuration declares,
/// otherwise its directory name.
fn worktree_label(dir: &Path, nested: Option<&Path>) -> Option<String> {
    match declared_label(dir, nested, "worktree_label") {
        Some(label) => render_label("worktree_label", &label, dir),
        None => sanitize_label(&dir.file_name()?.to_string_lossy()),
    }
}

/// The linked worktrees of `repository` that go by `label`, including any that
/// pitchfork might leave out of a nested project.
fn claimants(repository: &Path, nested: Option<&Path>, label: &str) -> Vec<PathBuf> {
    mise_util::git::linked_worktrees(repository)
        .into_iter()
        .filter(|wt| worktree_label(wt, nested).as_deref() == Some(label))
        .collect()
}

/// The label pitchfork gives the primary checkout, only when `primary_label`
/// asks for one. A linked worktree with the same label keeps it, and the
/// primary checkout then has none, as long as that worktree is the only one:
/// pitchfork drops a label two worktrees claim. Without worktree discovery it
/// counts no linked worktree, so none takes the label.
///
/// The inner `None` is a checkout with no label. The outer one is a checkout
/// whose label cannot be told, so it has no URL: pitchfork may leave out a
/// worktree with no pitchfork file for a nested project, and whether it counts
/// decides the label.
fn primary_label(dir: &Path, nested: Option<&Path>, discovery: bool) -> Option<Option<String>> {
    let Some(label) = declared_label(dir, nested, "primary_label")
        .and_then(|template| render_label("primary_label", &template, dir))
    else {
        return Some(None);
    };
    let claimants = if discovery {
        claimants(dir, nested, &label)
    } else {
        Vec::new()
    };
    // Without a nested project pitchfork counts them all, as far as mise knows.
    let unsure: Vec<&PathBuf> = claimants
        .iter()
        .filter(|wt| {
            nested.is_some()
                && !label_dirs(wt, nested).any(|dir| {
                    PITCHFORK_CONFIGS
                        .iter()
                        .any(|name| dir.join(name).is_file())
                })
        })
        .collect();
    // Only a single claimant takes the label, so two sure ones settle it.
    if let Some(worktree) = unsure.first()
        && claimants.len() - unsure.len() <= 1
    {
        warn_once!(
            "[daemons] cannot tell whether pitchfork counts the worktree at {} as claiming `primary_label` '{label}', so the primary checkout has no URL. Set a different `primary_label`.",
            mise_util::file::display_path(worktree)
        );
        return None;
    }
    if let [claimant] = claimants.as_slice() {
        warn_once!(
            "[daemons] `primary_label` '{label}' is also the label of the worktree at {}, so the primary checkout has none. Set a different `primary_label`, or a different `worktree_label` for the worktree.",
            mise_util::file::display_path(claimant)
        );
        return Some(None);
    }
    Some(Some(label))
}

/// What [`labels`] reads for `root` besides mise's own configuration, so that a
/// change to it is noticed: pitchfork's settings and project files, and the
/// linked worktrees that could claim this checkout's label, for a linked
/// worktree or a primary checkout with a `primary_label`.
/// Each is a directory and a name in it, listed whether or not it exists, since
/// creating one changes the labels too.
pub fn label_inputs(root: &Path) -> Vec<(PathBuf, &'static str)> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let checkout = mise_util::git::checkout_of(&root);
    let linked = checkout.worktree.as_deref();
    let dir = linked.or(checkout.repository.as_deref()).unwrap_or(&root);
    let nested = nested_project(dir, &root);
    let nested = nested.as_deref();
    // The nearest directory with a pitchfork file is the nested project, so a
    // first file in any of them can change which one is read.
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(nested_dirs(dir, &root).map(Path::to_path_buf));
    // The settings decide the URL's scheme, port and TLD, and whether linked
    // worktrees are discovered at all.
    let mut inputs: Vec<(PathBuf, &'static str)> = settings_dirs()
        .into_iter()
        .map(|dir| (dir, SETTINGS_FILE))
        .collect();
    // A bare repository's worktrees have no primary checkout to list them.
    let repository = match linked {
        Some(_) => checkout.repository.as_deref(),
        None => declared_label(dir, nested, "primary_label")
            .is_some()
            .then_some(dir),
    };
    if let Some(repository) = repository
        && proxy_settings().worktree_discovery
    {
        // Adding or removing a worktree changes this directory, and moving one
        // rewrites only the pointer to it inside its entry.
        inputs.push((repository.join(".git"), "worktrees"));
        let mut entries: Vec<PathBuf> =
            std::fs::read_dir(repository.join(".git").join("worktrees"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .collect();
        // Listed in a stable order: the env cache hashes these as a sequence.
        entries.sort();
        inputs.extend(entries.into_iter().map(|entry| (entry, "gitdir")));
        // A directory deleted by hand stays registered until git prunes it, but
        // stops being a worktree as soon as its `.git` file is gone, and is one
        // again if it comes back. So each is watched, there or not.
        for dot_git in mise_util::git::registered_worktree_dot_gits(repository) {
            if let Some(wt) = dot_git.parent() {
                inputs.push((wt.to_path_buf(), ".git"));
            }
        }
        for wt in mise_util::git::linked_worktrees(repository) {
            dirs.extend(label_dirs(&wt, nested));
        }
    }
    inputs.extend(dirs.into_iter().flat_map(|dir| {
        PITCHFORK_CONFIGS
            .iter()
            .map(move |name| (dir.clone(), *name))
    }));
    inputs
}

/// The hostname components for a project root, derived the way pitchfork
/// derives them so the two always name the same host.
///
/// The project label is `[daemons_settings] label`, otherwise the explicit
/// `namespace` before any per-worktree suffix, otherwise the repository's
/// directory name. The
/// worktree label is present only in a linked worktree; in the primary checkout
/// a daemon sits directly under the project, as `api.shop.localhost`.
///
/// A project root nested in a monorepo, such as `/repo/packages/api`, takes its
/// enclosing checkout's names, so every project in one worktree shares them.
/// The checkout whose namespace could reach a sibling worktree, when this one
/// is in that shape.
///
/// A checkout that names itself has no worktree component to be told apart by,
/// so a namespace its siblings inherit is the whole hostname for all of them.
/// Each runs in its own process, so no load ever sees the pair and the usual
/// collision warning cannot fire.
///
/// The question goes to the checkout, never to the project root: a monorepo
/// declares several roots inside one checkout, and only the checkout holds the
/// `.git` that names the repository.
fn namespace_reaches_siblings<'a>(
    root: &'a Path,
    checkout: &'a mise_util::git::Checkout,
    worktree: Option<&str>,
    namespace: Option<&str>,
) -> Option<&'a Path> {
    let checkout_dir = checkout.repository.as_deref().unwrap_or(root);
    (worktree.is_none()
        && namespace.is_some()
        && mise_util::git::has_sibling_worktrees(checkout_dir))
    .then_some(checkout_dir)
}

pub fn labels(root: &Path, settings: &DaemonSettings) -> Result<RootLabels> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let checkout = mise_util::git::checkout_of(&root);
    let shared = settings.label.as_deref();
    if let Some(label) = shared {
        validate_label("[daemons_settings] label", label)?;
    }
    // What a checkout's siblings inherit, and so name their hostnames after.
    let explicit = shared.or(settings.namespace.as_deref());
    let project = match explicit {
        Some(explicit) => sanitize_label(explicit),
        // Not the hashed default namespace: that is derived from the root path,
        // so every checkout would produce a different project label and the
        // worktree component would be saying it twice. Pitchfork names the
        // project after the checkout that stands for it, so mise does too: the
        // main checkout, or the worktree itself where there is no main one.
        None => {
            let dir = checkout.repository.as_deref().unwrap_or(root.as_path());
            dir.file_name()
                .and_then(|name| sanitize_label(&name.to_string_lossy()))
        }
    };
    let linked = checkout.worktree.as_deref();
    let dir = linked.or(checkout.repository.as_deref()).unwrap_or(&root);
    let nested = nested_project(dir, &root);
    let worktree = linked.and_then(|wt| worktree_label(wt, nested.as_deref()));
    // A worktree whose name yields no label cannot be told from the primary
    // checkout by the suffix, which would hand both one hostname for two
    // different ports. Without a name for this copy there is no hostname for
    // it at all.
    if checkout.worktree.is_some() && worktree.is_none() {
        return Ok(RootLabels::default());
    }
    // Pitchfork routes neither of two worktrees that claim one label.
    if let (Some(linked), Some(repository), Some(label)) =
        (linked, checkout.repository.as_deref(), worktree.as_deref())
        && proxy_settings().worktree_discovery
        && let Some(other) = claimants(repository, nested.as_deref(), label)
            .into_iter()
            .find(|other| other != linked)
    {
        warn_once!(
            "[daemons] the worktree label '{label}' of {} is also the label of the worktree at {}, so neither has a URL. Set a different `worktree_label` in one of them.",
            mise_util::file::display_path(linked),
            mise_util::file::display_path(&other)
        );
        return Ok(RootLabels::default());
    }
    // A checkout that names itself has no worktree component to be told apart
    // by, so a namespace its siblings inherit is the whole hostname for all of
    // them. Each runs in its own process, so no load ever sees the pair and
    // the usual collision warning cannot fire; say it here, where the shape is
    // visible, rather than leave two daemons racing for one route in silence.
    if let Some(checkout_dir) =
        namespace_reaches_siblings(&root, &checkout, worktree.as_deref(), explicit)
    {
        warn_once!(
            "[daemons] {} is a worktree of a repository with no main checkout, so its hostnames carry no worktree component and every sibling worktree inheriting {} resolves to the same one, which pitchfork cannot route. Give each checkout its own [daemons_settings] {} in a gitignored mise.local.toml.",
            checkout_dir.display(),
            explicit.unwrap_or_default(),
            if shared.is_some() {
                "label"
            } else {
                "namespace"
            }
        );
    }
    // Added after the warning above, which is about linked worktrees only.
    let worktree = if linked.is_some() {
        worktree
    } else {
        let discovery = proxy_settings().worktree_discovery;
        let Some(label) = primary_label(dir, nested.as_deref(), discovery) else {
            return Ok(RootLabels::default());
        };
        label
    };
    Ok(RootLabels {
        project,
        worktree,
        shared: shared.is_some(),
    })
}

/// What a daemon's `proxy` declaration resolved to.
pub struct Applied {
    /// The hostname the proxy routes to it. None when the daemon opted out,
    /// configured no port, or produced a name DNS could not carry.
    pub host: Option<String>,
}

/// Check the shape of `proxy_idle_timeout`, which reaches pitchfork unchanged.
///
/// Pitchfork parses the duration itself, so this only refuses what it would
/// reject later with an error that names no `[daemons.<name>]`: a boolean
/// other than `false`, a bare number, or a string that does not begin with one.
/// The units are pitchfork's to define, so they are not repeated here.
fn validate_idle_timeout(name: &str, table: &toml::Table) -> Result<()> {
    match table.get("proxy_idle_timeout") {
        None | Some(toml::Value::Boolean(false)) => Ok(()),
        Some(toml::Value::Boolean(true)) => bail!(
            "[daemons.{name}].proxy_idle_timeout = true is not a duration; give one such as \"30m\", or false to exempt the daemon from idle shutdown"
        ),
        Some(toml::Value::String(duration))
            if duration
                .trim_start()
                .starts_with(|c: char| c.is_ascii_digit()) =>
        {
            Ok(())
        }
        Some(other) => bail!(
            "[daemons.{name}].proxy_idle_timeout must be a duration string such as \"30m\", or false; got {other}"
        ),
    }
}

/// The values a daemon's `proxy_tls` key may name.
pub(crate) const PROXY_TLS_MODES: [&str; 2] = ["terminate", "passthrough"];

/// Read `proxy` and `proxy_tls` from a daemon table, validate them, write the
/// normalized values back for pitchfork, and return the daemon's hostname.
pub fn apply(
    name: &str,
    table: &mut toml::Table,
    labels: &RootLabels,
    tld: &str,
) -> Result<Applied> {
    // Pitchfork routes only a daemon that configures a port, so one without a
    // port has no hostname to advertise and gets no URL export either.
    let routable = table.contains_key("port");
    let tls = match table.get("proxy_tls") {
        None => None,
        Some(toml::Value::String(mode)) if PROXY_TLS_MODES.contains(&mode.as_str()) => {
            Some(mode.clone())
        }
        Some(other) => bail!(
            "[daemons.{name}].proxy_tls must be \"terminate\" or \"passthrough\"; got {other}"
        ),
    };
    validate_idle_timeout(name, table)?;
    let proxy = match table.get("proxy") {
        // `proxy = true` turns routing back on for a daemon a preset opted out
        // of, using the name-derived label. Pitchfork accepts it, so mise does.
        None | Some(toml::Value::Boolean(true)) => Proxy::Derived,
        Some(toml::Value::Boolean(false)) => Proxy::Disabled,
        Some(toml::Value::String(label)) => {
            if label != APEX_LABEL {
                validate_label(&format!("[daemons.{name}].proxy label"), label)?;
            }
            Proxy::Label(label.clone())
        }
        Some(other) => {
            bail!(
                "[daemons.{name}].proxy must be a hostname label, \"@\", true, or false; got {other}"
            )
        }
    };
    if tls.is_some() {
        // `proxy_tls` says what the proxy should do with TLS for this daemon,
        // so it is a mistake on one the proxy will never route. Writing it out
        // beside the `proxy = false` this produces would put the very pair
        // rejected above into the generated configuration.
        if matches!(proxy, Proxy::Disabled) {
            bail!("[daemons.{name}] sets proxy_tls but proxy = false, so nothing is proxied");
        }
        if !routable {
            bail!(
                "[daemons.{name}] sets proxy_tls but configures no port, so pitchfork never routes it; give it a port or drop proxy_tls"
            );
        }
    }
    // A daemon with no port is not routed, so writing a label for it would
    // leave the generated configuration claiming something mise does not
    // believe and its hostname outside the collision bookkeeping below.
    let label = match &proxy {
        Proxy::Disabled => None,
        _ if !routable => None,
        Proxy::Label(label) => Some(label.clone()),
        Proxy::Derived => sanitize_label(name),
    };
    let Some(label) = label else {
        withdraw(table);
        return Ok(Applied { host: None });
    };
    // The label is written out even when mise derived it, so pitchfork routes
    // the name mise exported rather than folding the daemon's name again.
    table.insert("proxy".into(), toml::Value::String(label.clone()));
    let host = labels
        .suffix(tld)
        .map(|suffix| {
            if label == APEX_LABEL {
                suffix
            } else {
                format!("{label}.{suffix}")
            }
        })
        .filter(|host| hostname_fits(host));
    // A name too long for DNS is no name at all, and pitchfork refuses it too.
    // Nothing the declaration asked for causes this, so it is withdrawn rather
    // than reported.
    if host.is_none() {
        withdraw(table);
    }
    Ok(Applied { host })
}

/// Take a daemon's hostname away after the fact, when another daemon turned out
/// to derive the same one. The proxy must not be asked to route an ambiguous
/// hostname, and the daemon keeps running on its port.
pub fn withdraw(table: &mut toml::Table) {
    table.insert("proxy".into(), toml::Value::Boolean(false));
    // `proxy_tls` beside `proxy = false` is the pair `apply` refuses when a
    // declaration writes it, so the generated file must not carry it either.
    table.remove("proxy_tls");
}

/// The ports a daemon table is configured for: an integer, a list of them, or
/// the `expect` list of pitchfork's structured `port`. `mise` writes the last
/// form for a daemon whose port it resolved.
fn configured_ports(table: &toml::Table) -> Vec<u16> {
    let as_port =
        |value: &toml::Value| value.as_integer().and_then(|port| u16::try_from(port).ok());
    let as_ports = |ports: &[toml::Value]| ports.iter().filter_map(as_port).collect();
    match table.get("port") {
        Some(toml::Value::Table(port)) => port
            .get("expect")
            .and_then(toml::Value::as_array)
            .map(|ports| as_ports(ports))
            .unwrap_or_default(),
        Some(toml::Value::Array(ports)) => as_ports(ports),
        Some(port) => as_port(port).into_iter().collect(),
        None => Vec::new(),
    }
}

/// The URL a daemon declares with `url`, which pitchfork hands out when its
/// proxy does not serve the daemon. `None` when there is no `url`, or when it
/// does not render.
///
/// Pitchfork renders the template with the daemon's configured ports, and so
/// does this, so `$NAME_URL` and `{{ daemons.<name>.url }}` name the same
/// address. mise knows `port`, `ports` and `name`; a template that reads
/// anything else (such as `namespace`) renders only in pitchfork, and exports
/// nothing here.
pub fn declared_url(name: &str, table: &toml::Table) -> Option<String> {
    let template = table.get("url")?.as_str()?;
    let ports = configured_ports(table);
    let mut ctx = tera::Context::new();
    ctx.insert("port", &ports.first());
    ctx.insert("ports", &ports);
    ctx.insert("name", name);
    let mut renderer = mise_util::tera::get_tera(None);
    match mise_util::tera::render_str(&mut renderer, template, &ctx) {
        Ok(url) if !url.is_empty() => Some(url),
        Ok(_) => None,
        Err(_) => {
            // Neither the template nor the error goes in the message: a URL
            // can carry credentials, and a render error may quote it.
            warn_once!(
                "[daemons.{name}] cannot render its url, so no {name}_URL is exported. mise renders port, ports and name; pitchfork renders more."
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(namespace: Option<&str>) -> DaemonSettings {
        DaemonSettings {
            namespace: namespace.map(str::to_string),
            namespace_per_worktree: None,
            ..Default::default()
        }
    }

    /// A primary checkout and a linked worktree of it, as `git worktree add`
    /// leaves them.
    fn checkout_pair(tmp: &Path) -> (PathBuf, PathBuf) {
        let primary = tmp.join("shop");
        let private = primary.join(".git").join("worktrees").join("pr-42");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(primary.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        let linked = tmp.join("shop-pr-42");
        std::fs::create_dir_all(&linked).unwrap();
        let pointer = linked.join(".git").display().to_string();
        std::fs::write(private.join("gitdir"), pointer + "\n").unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        (primary, linked)
    }

    #[test]
    fn a_label_is_repaired_or_rejected_depending_on_who_wrote_it() {
        assert_eq!(sanitize_label("My_Api.v2").unwrap(), "my-api-v2");
        // Runs collapse and the ends are trimmed, as pitchfork does it.
        assert_eq!(sanitize_label("--a__b--").unwrap(), "a-b");
        assert!(sanitize_label("--").is_none(), "nothing usable is no label");
        assert_eq!(
            sanitize_label(&"a".repeat(80)).unwrap().len(),
            MAX_LABEL_LEN
        );
        // Truncation must not leave a trailing separator behind.
        let cut = sanitize_label(&format!("{}-{}", "a".repeat(62), "b".repeat(5))).unwrap();
        assert_eq!(cut, "a".repeat(62));
        validate_label("label", &cut).unwrap();
        // A declared label is rejected rather than repaired: the user typed it.
        assert!(validate_label("label", "api-2").is_ok());
        for invalid in ["", "-api", "api-", "API", "my_api", &"a".repeat(64)] {
            assert!(validate_label("label", invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn a_url_omits_the_port_only_on_the_standard_one() {
        let host = "api.shop.localhost";
        assert_eq!(
            ProxySettings::default().url(host),
            "https://api.shop.localhost"
        );
        let plain = ProxySettings {
            https: false,
            port: 80,
            tld: "localhost".into(),
            ..ProxySettings::default()
        };
        assert_eq!(plain.url(host), "http://api.shop.localhost");
        let custom = ProxySettings {
            https: true,
            port: 8443,
            tld: "localhost".into(),
            ..ProxySettings::default()
        };
        assert_eq!(custom.url(host), "https://api.shop.localhost:8443");
        let http_custom = ProxySettings {
            https: false,
            port: 8088,
            tld: "test".into(),
            ..ProxySettings::default()
        };
        assert_eq!(http_custom.url(host), "http://api.shop.localhost:8088");
    }

    #[test]
    fn a_url_carries_the_advertised_port() {
        let host = "api.shop.localhost";
        let redirected = ProxySettings {
            port: 8443,
            advertised_port: Some(443),
            ..ProxySettings::default()
        };
        assert_eq!(redirected.url(host), "https://api.shop.localhost");
        let other = ProxySettings {
            advertised_port: Some(9443),
            ..redirected.clone()
        };
        assert_eq!(other.url(host), "https://api.shop.localhost:9443");

        // `0` and unusable numbers in a later layer bring the listener's back.
        for unset in ["0", "-1", "70000"] {
            let mut settings = redirected.clone();
            apply_proxy_env(&mut settings, Lan::default(), |key| {
                (key == "PITCHFORK_PROXY_ADVERTISED_PORT").then(|| unset.to_string())
            });
            assert_eq!(
                settings.url(host),
                "https://api.shop.localhost:8443",
                "{unset}"
            );
        }

        // Other devices cannot use this machine's redirect.
        let mut lan = redirected;
        lan.settle_lan(&Lan {
            enabled: true,
            ip: String::new(),
        });
        assert_eq!(lan.url("api.shop.local"), "https://api.shop.local:8443");
    }

    #[test]
    fn a_page_url_is_withheld_when_it_would_not_resolve() {
        let labels = RootLabels {
            project: Some("shop".into()),
            worktree: Some("feature".into()),
            ..Default::default()
        };
        let settings = ProxySettings::default();
        assert_eq!(
            settings.stack_url(&labels).as_deref(),
            Some("https://feature.shop.localhost")
        );
        assert_eq!(
            settings.project_url(&labels).as_deref(),
            Some("https://shop.localhost")
        );

        // Both labels are capped, so only the configured TLD can push a page
        // past what DNS carries. A daemon's own hostname is already withheld
        // there, and offering a link that cannot be followed is worse than
        // offering none.
        let long = ProxySettings {
            tld: "t".repeat(MAX_HOSTNAME_LEN),
            ..ProxySettings::default()
        };
        assert_eq!(long.stack_url(&labels), None);
        assert_eq!(long.project_url(&labels), None);
    }

    #[test]
    fn the_environment_wins_over_the_files_pitchfork_reads() {
        let mut settings = ProxySettings::default();
        let env = |key: &str| match key {
            "PITCHFORK_PROXY_HTTPS" => Some("false".to_string()),
            "PITCHFORK_PROXY_PORT" => Some("8088".to_string()),
            "PITCHFORK_PROXY_TLD" => Some("test".to_string()),
            _ => None,
        };
        apply_proxy_env(&mut settings, Lan::default(), env);
        assert_eq!(
            settings,
            ProxySettings {
                https: false,
                port: 8088,
                tld: "test".into(),
                ..ProxySettings::default()
            }
        );

        // LAN mode forces the mDNS TLD, and it is settled after every layer
        // rather than inside one, so a later `tld` cannot undo it.
        let mut settings = ProxySettings {
            tld: "test".into(),
            ..ProxySettings::default()
        };
        let one = |key: &str, value: &str| {
            let key = key.to_string();
            let value = value.to_string();
            move |asked: &str| (asked == key).then(|| value.clone())
        };
        let lan = apply_proxy_env(
            &mut settings,
            Lan::default(),
            one("PITCHFORK_PROXY_LAN", "1"),
        );
        assert!(lan.on());
        assert_eq!(
            settings.tld, "test",
            "the caller settles the mDNS TLD, not this"
        );

        // `lan` and `lan_ip` settle as themselves. A later `lan = false` must
        // not discard an address an earlier layer pinned, since the address
        // implies LAN mode on its own, and a later empty address must clear one.
        let pinned = Lan {
            enabled: false,
            ip: "192.168.1.42".into(),
        };
        let after = apply_proxy_env(
            &mut settings,
            pinned.clone(),
            one("PITCHFORK_PROXY_LAN", "off"),
        );
        assert!(after.on(), "a pinned address keeps LAN mode on: {after:?}");
        let cleared = apply_proxy_env(&mut settings, pinned, one("PITCHFORK_PROXY_LAN_IP", ""));
        assert!(
            !cleared.on(),
            "an empty address clears the pin: {cleared:?}"
        );
        // And pinning one turns LAN mode on by itself.
        let ip = apply_proxy_env(
            &mut settings,
            Lan::default(),
            one("PITCHFORK_PROXY_LAN_IP", "192.168.1.42"),
        );
        assert!(ip.on());

        // Pitchfork compares these spellings without regard to case, so mise
        // must read `FALSE` and `Off` as it does rather than as "not empty".
        for spelling in ["FALSE", "False", "no", "N", "Off", "0", ""] {
            let mut cased = ProxySettings::default();
            apply_proxy_env(&mut cased, Lan::default(), |key| {
                matches!(key, "PITCHFORK_PROXY_HTTPS").then(|| spelling.to_string())
            });
            assert!(!cased.https, "{spelling:?} must turn HTTPS off");
        }
        for spelling in ["TRUE", "Yes", "y", "On", "1"] {
            let mut cased = ProxySettings {
                https: false,
                ..ProxySettings::default()
            };
            apply_proxy_env(&mut cased, Lan::default(), |key| {
                matches!(key, "PITCHFORK_PROXY_HTTPS").then(|| spelling.to_string())
            });
            assert!(cased.https, "{spelling:?} must turn HTTPS on");
        }
        // A spelling neither side recognises leaves the setting alone.
        let mut unknown = ProxySettings::default();
        apply_proxy_env(&mut unknown, Lan::default(), |key| {
            matches!(key, "PITCHFORK_PROXY_HTTPS").then(|| "maybe".to_string())
        });
        assert!(unknown.https);
    }

    #[test]
    fn proxy_declarations_are_validated_and_normalized() {
        let labels = RootLabels {
            project: Some("shop".into()),
            worktree: None,
            ..Default::default()
        };
        let parse = |text: &str| -> Result<(Option<String>, toml::Table)> {
            let mut table: toml::Table = toml::from_str(text)?;
            let applied = apply("api", &mut table, &labels, "localhost")?;
            Ok((applied.host, table))
        };
        let (host, table) = parse("port = 3000").unwrap();
        assert_eq!(host.unwrap(), "api.shop.localhost");
        // The derived label is written out, so pitchfork routes the name mise
        // exported rather than folding the daemon's name a second time.
        assert_eq!(table["proxy"].as_str().unwrap(), "api");

        let (host, table) = parse("port = 3000\nproxy = 'web'").unwrap();
        assert_eq!(host.unwrap(), "web.shop.localhost");
        assert_eq!(table["proxy"].as_str().unwrap(), "web");

        let (host, table) = parse("port = 3000\nproxy = false").unwrap();
        assert!(host.is_none(), "an opted-out daemon has no hostname");
        assert_eq!(table["proxy"].as_bool(), Some(false));

        // `proxy = true` turns routing back on for a daemon a preset opted out
        // of, using the name-derived label. Pitchfork accepts it, so mise does.
        let (host, table) = parse("port = 3000\nproxy = true").unwrap();
        assert_eq!(host.unwrap(), "api.shop.localhost");
        assert_eq!(table["proxy"].as_str().unwrap(), "api");

        // Pitchfork routes only a daemon that configures a port, and the
        // generated configuration has to say so rather than carrying a label
        // for a daemon nothing will route.
        let (host, table) = parse("").unwrap();
        assert!(host.is_none(), "a portless daemon is never routed");
        assert_eq!(table["proxy"].as_bool(), Some(false));
        // Even when the declaration named a label.
        let (host, table) = parse("proxy = 'web'").unwrap();
        assert!(host.is_none());
        assert_eq!(table["proxy"].as_bool(), Some(false));
        // Declaring how the proxy should handle TLS for a daemon it will never
        // route is the same mistake as declaring it beside proxy = false.
        assert!(parse("proxy_tls = 'terminate'").is_err());
        assert!(parse("proxy = true\nproxy_tls = 'terminate'").is_err());

        for mode in ["terminate", "passthrough"] {
            let (_, table) = parse(&format!("port = 3000\nproxy_tls = '{mode}'")).unwrap();
            assert_eq!(table["proxy_tls"].as_str().unwrap(), mode);
        }
        for invalid in [
            "port = 3000\nproxy = 3000",
            "port = 3000\nproxy = 'Web'",
            "port = 3000\nproxy = 'my_web'",
            "port = 3000\nproxy_tls = 'reencrypt'",
            "port = 3000\nproxy_tls = true",
            "port = 3000\nproxy = false\nproxy_tls = 'terminate'",
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
    }

    /// The value reaches pitchfork unchanged, so only its shape is checked here.
    #[test]
    fn proxy_idle_timeout_must_be_a_duration_or_false() {
        let parse = |body: &str| {
            let mut table: toml::Table = toml::from_str(body).unwrap();
            let labels = RootLabels {
                project: Some("shop".into()),
                worktree: None,
                ..Default::default()
            };
            apply("api", &mut table, &labels, "localhost").map(|_| table)
        };
        for valid in ["30m", "1h 30m", "500ms", "0", " 15m"] {
            let table = parse(&format!("port = 3000\nproxy_idle_timeout = '{valid}'")).unwrap();
            // Passed through as written, not normalized.
            assert_eq!(table["proxy_idle_timeout"].as_str().unwrap(), valid);
        }
        let table = parse("port = 3000\nproxy_idle_timeout = false").unwrap();
        assert_eq!(table["proxy_idle_timeout"].as_bool(), Some(false));
        // A daemon without a port is never routed, but the key is still valid.
        assert!(parse("proxy_idle_timeout = '30m'").is_ok());
        assert!(
            !parse("port = 3000")
                .unwrap()
                .contains_key("proxy_idle_timeout")
        );
        for invalid in [
            "proxy_idle_timeout = true",
            "proxy_idle_timeout = 30",
            "proxy_idle_timeout = ''",
            "proxy_idle_timeout = 'soon'",
            "proxy_idle_timeout = ['30m']",
        ] {
            let err = parse(&format!("port = 3000\n{invalid}")).unwrap_err();
            assert!(
                err.to_string().contains("[daemons.api].proxy_idle_timeout"),
                "{invalid:?}: {err}"
            );
        }
    }

    /// A hostname nothing can resolve is worse than no hostname, and pitchfork
    /// refuses the same ones.
    #[test]
    fn a_hostname_that_cannot_fit_is_not_offered() {
        let labels = RootLabels {
            project: Some("a".repeat(MAX_LABEL_LEN)),
            worktree: Some("b".repeat(MAX_LABEL_LEN)),
            ..Default::default()
        };
        let mut table: toml::Table = toml::from_str("port = 3000").unwrap();
        let long = "c".repeat(MAX_LABEL_LEN);
        let applied = apply(&long, &mut table, &labels, &"d".repeat(MAX_LABEL_LEN)).unwrap();
        assert!(applied.host.is_none(), "{:?}", applied.host);
        // And the generated configuration agrees, rather than asking the proxy
        // to route a name it will refuse. Nothing the declaration asked for
        // caused this, so a declared TLS mode is withdrawn with it rather than
        // left beside a proxy = false the loader would have rejected.
        let mut table: toml::Table =
            toml::from_str("port = 3000\nproxy_tls = 'passthrough'").unwrap();
        let applied = apply(&long, &mut table, &labels, &"d".repeat(MAX_LABEL_LEN)).unwrap();
        assert!(applied.host.is_none());
        assert_eq!(table["proxy"].as_bool(), Some(false));
        assert!(!table.contains_key("proxy_tls"), "{table:?}");
        // The same labels fit under an ordinary TLD.
        let mut table: toml::Table = toml::from_str("port = 3000").unwrap();
        assert!(
            apply(&long, &mut table, &labels, "localhost")
                .unwrap()
                .host
                .is_some()
        );
    }

    /// A daemon name that is not a shell identifier still runs; only the
    /// convenience variables are skipped, and punctuation is folded.
    #[test]
    fn endpoint_variables_share_one_stem() {
        assert_eq!(super::super::env_var_base("api").unwrap(), "API");
        assert_eq!(
            super::super::env_var_base("my-api.v2").unwrap(),
            "MY_API_V2"
        );
        assert!(super::super::env_var_base("9api").is_none());
    }

    #[test]
    fn a_primary_checkout_has_no_worktree_label() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());

        // The primary checkout's daemons sit directly under the project, which
        // is what pitchfork routes; adding a worktree component would make
        // every URL a 404.
        let resolved = labels(&primary, &settings(Some("shop"))).unwrap();
        assert_eq!(resolved.project.as_deref(), Some("shop"));
        assert_eq!(resolved.worktree, None);
        assert_eq!(resolved.suffix("localhost").unwrap(), "shop.localhost");

        // A linked worktree adds its own component.
        let resolved = labels(&linked, &settings(Some("shop"))).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("shop-pr-42"));
        assert_eq!(
            resolved.suffix("localhost").unwrap(),
            "shop-pr-42.shop.localhost"
        );

        // Without an explicit namespace the project is named after the primary
        // checkout's directory, from either checkout, so the two agree.
        assert_eq!(
            labels(&primary, &settings(None))
                .unwrap()
                .project
                .as_deref(),
            Some("shop")
        );
        assert_eq!(
            labels(&linked, &settings(None)).unwrap().project.as_deref(),
            Some("shop")
        );

        // A project root nested in a monorepo takes its checkout's names.
        let nested = linked.join("packages").join("api");
        std::fs::create_dir_all(&nested).unwrap();
        let resolved = labels(&nested, &settings(None)).unwrap();
        assert_eq!(resolved.project.as_deref(), Some("shop"));
        assert_eq!(resolved.worktree.as_deref(), Some("shop-pr-42"));
    }

    /// Without a name for this copy there is no hostname for it. Leaving the
    /// worktree component off would give it the primary checkout's hostname,
    /// and two checkouts would advertise one host for two different ports.
    #[test]
    fn a_worktree_that_cannot_be_named_gets_no_hostname() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("shop");
        let private = primary.join(".git").join("worktrees").join("odd");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(primary.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        // Nothing in this directory name survives being folded into a label.
        let linked = tmp.path().join("---");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();

        let resolved = labels(&linked, &settings(Some("shop"))).unwrap();
        assert_eq!(resolved, RootLabels::default());
        assert!(resolved.suffix("localhost").is_none());
        // The primary checkout keeps its own, which is the one at stake.
        assert_eq!(
            labels(&primary, &settings(Some("shop")))
                .unwrap()
                .suffix("localhost")
                .unwrap(),
            "shop.localhost"
        );
    }

    /// A bare repository has no working tree to stand for the project, and the
    /// directory holding it holds unrelated repositories just as often as
    /// sibling worktrees. Pitchfork therefore gives each such worktree a
    /// project label of its own, and mise must agree: a hostname only mise
    /// believed in would be exported and routed by nothing.
    #[test]
    fn a_worktree_of_a_bare_repository_names_itself() {
        let tmp = tempfile::tempdir().unwrap();
        // The usual layout: one directory holding the bare repository and the
        // worktrees checked out beside it.
        let project = tmp.path().join("shop");
        let bare = project.join("repo.git");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let worktree = |name: &str| {
            let private = bare.join("worktrees").join(name);
            std::fs::create_dir_all(&private).unwrap();
            std::fs::write(private.join("commondir"), "../..\n").unwrap();
            let root = project.join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join(".git"),
                format!("gitdir: {}\n", private.display()),
            )
            .unwrap();
            root
        };
        let main = worktree("main");
        let feature = worktree("feature");

        // Each worktree is its own project, with no component beneath it: not
        // `shop`, which would group every bare repository in that directory,
        // and no worktree label for siblings it does not have.
        let resolved = labels(&main, &settings(None)).unwrap();
        assert_eq!(resolved.project.as_deref(), Some("main"));
        assert_eq!(resolved.worktree, None);
        assert_eq!(resolved.suffix("localhost").unwrap(), "main.localhost");
        assert_eq!(
            labels(&feature, &settings(None))
                .unwrap()
                .project
                .as_deref(),
            Some("feature"),
            "each worktree of a bare repository names itself"
        );

        // With no worktree component, a namespace these checkouts share is the
        // whole hostname, and `worktree_label` cannot separate them because it
        // names a component they do not have. Pitchfork reads the namespace
        // from the same checkout and lands on the same label, so this is the
        // shape to document against, not one to correct here.
        let shared = labels(&main, &settings(Some("shop"))).unwrap();
        assert_eq!(shared.project.as_deref(), Some("shop"));
        assert_eq!(shared.worktree, None);
        std::fs::write(
            main.join("pitchfork.local.toml"),
            "worktree_label = 'one'\n",
        )
        .unwrap();
        assert_eq!(labels(&main, &settings(Some("shop"))).unwrap(), shared);

        // Sibling projects inside one worktree share both labels.
        let api = main.join("packages").join("api");
        let web = main.join("packages").join("web");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::create_dir_all(&web).unwrap();
        assert_eq!(
            labels(&api, &settings(None)).unwrap(),
            labels(&web, &settings(None)).unwrap()
        );
    }

    /// A submodule is its own working copy, but the copy that distinguishes it
    /// is the worktree containing it: the same submodule checked out under two
    /// worktrees is two copies, and naming both after the submodule's own
    /// directory would give them one hostname.
    #[test]
    fn a_submodule_takes_the_worktree_that_contains_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        // Git keeps a submodule's git dir under the superproject's, which for a
        // linked worktree is the shared one in the primary checkout.
        let module = primary
            .join(".git")
            .join("modules")
            .join("vendor")
            .join("shared-lib");
        std::fs::create_dir_all(&module).unwrap();
        let submodule = linked.join("vendor").join("shared-lib");
        std::fs::create_dir_all(&submodule).unwrap();
        std::fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", module.display()),
        )
        .unwrap();
        let resolved = labels(&submodule, &settings(Some("shop"))).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("shop-pr-42"));
        assert_eq!(resolved.project.as_deref(), Some("shop"));
    }

    /// A checkout that names itself cannot see its siblings from its own
    /// process, so the registry under the repository's `worktrees/` is what
    /// says whether a namespace it shares could reach another one.
    #[test]
    fn siblings_are_counted_from_the_worktree_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("shop.git");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let add = |name: &str| {
            let private = bare.join("worktrees").join(name);
            std::fs::create_dir_all(&private).unwrap();
            std::fs::write(private.join("commondir"), "../..\n").unwrap();
            let root = tmp.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            let dotgit = root.join(".git");
            std::fs::write(&dotgit, format!("gitdir: {}\n", private.display())).unwrap();
            // Git records the way back, and prunes the entry when it no longer
            // names anything. That pointer is what tells a live worktree from
            // one whose directory is gone.
            std::fs::write(private.join("gitdir"), format!("{}\n", dotgit.display())).unwrap();
            root
        };
        // `worktree.useRelativePaths` writes that pointer relative to the
        // entry holding it. Resolving it against the process directory would
        // make every worktree of such a repository look pruned.
        let relative = |name: &str| {
            let private = bare.join("worktrees").join(name);
            std::fs::write(private.join("gitdir"), format!("../../../{name}/.git\n")).unwrap();
        };
        let only = add("main");
        assert!(
            !mise_util::git::has_sibling_worktrees(&only),
            "one worktree has no sibling to collide with"
        );
        let second = add("feature");
        assert!(mise_util::git::has_sibling_worktrees(&only));
        assert!(mise_util::git::has_sibling_worktrees(&second));

        // A monorepo declares several roots inside one checkout, and only the
        // checkout holds the `.git` that names the repository. Asking from the
        // project root would find nothing and report no sibling at all.
        let nested = second.join("packages").join("api");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(!mise_util::git::has_sibling_worktrees(&nested));
        let reaches = |dir: &Path| {
            namespace_reaches_siblings(dir, &mise_util::git::checkout_of(dir), None, Some("shop"))
                .map(Path::to_path_buf)
        };
        assert_eq!(
            reaches(&nested),
            Some(second.clone()),
            "the nested root must be answered for by its checkout"
        );
        assert_eq!(reaches(&second), Some(second.clone()));
        // Without a namespace to share there is nothing to collide over, and a
        // checkout that still has a worktree component is told apart by it.
        assert_eq!(
            namespace_reaches_siblings(&second, &mise_util::git::checkout_of(&second), None, None),
            None
        );
        assert_eq!(
            namespace_reaches_siblings(
                &second,
                &mise_util::git::checkout_of(&second),
                Some("feature"),
                Some("shop")
            ),
            None
        );

        // Removing a worktree leaves its entry behind until someone prunes it.
        // A checkout that is gone cannot inherit a namespace, so it must not
        // send the remaining one off to change a name nothing else shares.
        std::fs::remove_dir_all(&second).unwrap();
        assert!(
            !mise_util::git::has_sibling_worktrees(&only),
            "a stale registry entry is not a sibling"
        );

        // A repository written with relative pointers is read the same way.
        let second = add("feature");
        relative("main");
        relative("feature");
        assert!(mise_util::git::has_sibling_worktrees(&only));
        std::fs::remove_dir_all(&second).unwrap();
        assert!(
            !mise_util::git::has_sibling_worktrees(&only),
            "a relative pointer to a removed worktree is still stale"
        );

        // An ordinary checkout is not a linked worktree and has no siblings by
        // this definition, however many worktrees hang off it.
        let ordinary = tmp.path().join("plain");
        std::fs::create_dir_all(ordinary.join(".git")).unwrap();
        assert!(!mise_util::git::has_sibling_worktrees(&ordinary));
    }

    /// `git clone --separate-git-dir` leaves a common dir with an arbitrary
    /// name, which is not a main checkout's `.git`. Pitchfork's
    /// `primary_from_worktree_gitdir` refuses it for that reason, so a linked
    /// worktree of such a clone names itself in both, and the URL mise exports
    /// is the one the proxy serves.
    #[test]
    fn a_worktree_of_a_separate_git_dir_clone_names_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let common = tmp.path().join("gitdirs").join("shop");
        let private = common.join("worktrees").join("pr-42");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        let linked = tmp.path().join("shop-pr-42");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        let resolved = labels(&linked, &settings(None)).unwrap();
        assert_eq!(resolved.project.as_deref(), Some("shop-pr-42"));
        assert_eq!(resolved.worktree, None);
    }

    /// Pitchfork reads `worktree_label` from the checkout's own configuration
    /// rather than from the file mise registers, so mise reads it there too.
    #[test]
    fn a_checkouts_own_config_names_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, linked) = checkout_pair(tmp.path());
        std::fs::write(linked.join("pitchfork.toml"), "worktree_label = 'pr-42'\n").unwrap();
        let resolved = labels(&linked, &settings(Some("shop"))).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("pr-42"));
        // The highest-precedence file wins, as it does for `namespace`.
        std::fs::write(
            linked.join("pitchfork.local.toml"),
            "worktree_label = 'mine'\n",
        )
        .unwrap();
        assert_eq!(
            labels(&linked, &settings(Some("shop")))
                .unwrap()
                .worktree
                .as_deref(),
            Some("mine")
        );
        // A label that cannot be one is folded, not rejected: pitchfork does
        // the same, and refusing would break a checkout that already works.
        std::fs::write(
            linked.join("pitchfork.local.toml"),
            "worktree_label = 'PR 42'\n",
        )
        .unwrap();
        assert_eq!(
            labels(&linked, &settings(Some("shop")))
                .unwrap()
                .worktree
                .as_deref(),
            Some("pr-42")
        );
    }

    #[test]
    fn primary_label_names_the_primary_checkout_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        for dir in [&primary, &linked] {
            std::fs::write(dir.join("pitchfork.toml"), "primary_label = 'Main'\n").unwrap();
        }
        let resolved = labels(&primary, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("main"));
        let resolved = labels(&linked, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("shop-pr-42"));
    }

    #[test]
    fn declared_labels_are_templates() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        std::fs::write(
            primary.join("pitchfork.toml"),
            "primary_label = '{{ worktree.name }}-main'\n",
        )
        .unwrap();
        std::fs::write(
            linked.join("pitchfork.toml"),
            "worktree_label = 'wt-{{ worktree.name }}'\n",
        )
        .unwrap();
        let resolved = labels(&primary, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("shop-main"));
        let resolved = labels(&linked, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("wt-shop-pr-42"));
    }

    #[test]
    fn a_worktree_keeps_a_label_primary_label_also_asks_for() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        std::fs::write(primary.join("pitchfork.toml"), "primary_label = 'Main'\n").unwrap();
        std::fs::write(linked.join("pitchfork.toml"), "worktree_label = 'main'\n").unwrap();
        assert_eq!(labels(&primary, &settings(None)).unwrap().worktree, None);
        let resolved = labels(&linked, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("main"));

        let inputs: Vec<PathBuf> = label_inputs(&primary)
            .into_iter()
            .map(|(dir, name)| dir.join(name))
            .collect();
        let primary = primary.canonicalize().unwrap();
        assert!(inputs.contains(&primary.join("pitchfork.toml")));
        assert!(inputs.contains(&primary.join(".git/worktrees")));
        assert!(inputs.contains(&primary.join(".git/worktrees/pr-42/gitdir")));
        let claimed = linked.canonicalize().unwrap().join("pitchfork.toml");
        assert!(inputs.contains(&claimed));
        // Not there yet, and creating it would change the label.
        assert!(inputs.contains(&primary.join("pitchfork.local.toml")));
        // Deleting the worktree by hand is noticed before git prunes it, and so
        // is putting it back. The path is the one git recorded, which symlinks
        // in it, as in macOS's temporary directory, leave unresolved.
        let dot_git = linked.join(".git");
        assert!(inputs.contains(&dot_git));
        let pointer = std::fs::read(&dot_git).unwrap();
        std::fs::remove_file(&dot_git).unwrap();
        assert!(
            label_inputs(&primary)
                .into_iter()
                .any(|(dir, name)| dir.join(name) == dot_git)
        );
        std::fs::write(&dot_git, pointer).unwrap();
        // pitchfork's settings decide the port, the TLD and worktree discovery.
        for dir in settings_dirs() {
            assert!(inputs.contains(&dir.join("config.toml")));
        }
    }

    #[test]
    fn worktrees_that_claim_one_label_get_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        let private = primary.join(".git").join("worktrees").join("fix");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        let other = tmp.path().join("shop-fix");
        std::fs::create_dir_all(&other).unwrap();
        let pointer = other.join(".git").display().to_string();
        std::fs::write(private.join("gitdir"), pointer + "\n").unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        std::fs::write(linked.join("pitchfork.toml"), "worktree_label = 'same'\n").unwrap();
        std::fs::write(other.join("pitchfork.toml"), "worktree_label = 'Same'\n").unwrap();
        for dir in [&linked, &other] {
            let resolved = labels(dir, &settings(None)).unwrap();
            assert_eq!((resolved.project, resolved.worktree), (None, None));
        }
        // The other worktree's label is an input of this one.
        let claimed = other.canonicalize().unwrap().join("pitchfork.toml");
        assert!(
            label_inputs(&linked)
                .into_iter()
                .any(|(dir, name)| dir.join(name) == claimed)
        );
        std::fs::write(other.join("pitchfork.toml"), "worktree_label = 'fix'\n").unwrap();
        let resolved = labels(&linked, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("same"));
        // A nested project's label is claimed by a worktree that lacks it too.
        std::fs::remove_file(linked.join("pitchfork.toml")).unwrap();
        std::fs::remove_file(other.join("pitchfork.toml")).unwrap();
        let api = linked.join("apps").join("api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("pitchfork.toml"), "worktree_label = 'shop-fix'\n").unwrap();
        let resolved = labels(&api, &settings(None)).unwrap();
        assert_eq!(resolved.worktree, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_label_file_that_is_not_a_regular_file_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pitchfork.local.toml");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        std::fs::write(
            tmp.path().join("pitchfork.toml"),
            "worktree_label = 'next'\n",
        )
        .unwrap();
        let label = declared_label(tmp.path(), None, "worktree_label");
        assert_eq!(label.as_deref(), Some("next"));
    }

    #[test]
    fn every_variable_the_proxy_settings_read_is_listed() {
        let asked = std::cell::RefCell::new(Vec::new());
        apply_proxy_env(&mut ProxySettings::default(), Lan::default(), |key| {
            asked.borrow_mut().push(key.to_string());
            None
        });
        for key in asked.into_inner() {
            assert!(PROXY_ENV.contains(&key.as_str()), "{key}");
        }
    }

    #[test]
    fn no_worktree_takes_primary_label_when_pitchfork_discovers_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        std::fs::write(primary.join("pitchfork.toml"), "primary_label = 'main'\n").unwrap();
        std::fs::write(linked.join("pitchfork.toml"), "worktree_label = 'main'\n").unwrap();
        assert_eq!(primary_label(&primary, None, true), Some(None));
        assert_eq!(
            primary_label(&primary, None, false).flatten().as_deref(),
            Some("main")
        );

        let from_file = |text: &str| worktree_discovery(&toml::from_str(text).unwrap());
        assert_eq!(
            from_file("[settings.general]\nworktree = false"),
            Some(false)
        );
        assert_eq!(from_file("[settings.proxy]\nworktree = false"), Some(false));
        assert_eq!(from_file("[settings.proxy]\ntld = 'test'"), None);
        for key in ["PITCHFORK_WORKTREE", "PITCHFORK_PROXY_WORKTREE"] {
            let mut settings = ProxySettings::default();
            apply_proxy_env(&mut settings, Lan::default(), |asked| {
                (asked == key).then(|| "false".to_string())
            });
            assert!(!settings.worktree_discovery, "{key}");
        }
    }

    #[test]
    fn a_claim_pitchfork_may_not_count_withholds_a_nested_primary_label() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, linked) = checkout_pair(tmp.path());
        let api = primary.join("apps").join("api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("pitchfork.toml"), "primary_label = 'shop-pr-42'\n").unwrap();
        assert_eq!(
            labels(&api, &settings(None)).unwrap(),
            RootLabels::default()
        );
        // A directory by that name is not a file pitchfork can load.
        std::fs::create_dir(linked.join("pitchfork.toml")).unwrap();
        assert_eq!(
            labels(&api, &settings(None)).unwrap(),
            RootLabels::default()
        );
        // With a pitchfork file of its own the worktree surely claims the label.
        std::fs::remove_dir(linked.join("pitchfork.toml")).unwrap();
        std::fs::write(linked.join("pitchfork.toml"), "").unwrap();
        let resolved = labels(&api, &settings(None)).unwrap();
        assert!(resolved.project.is_some());
        assert_eq!(resolved.worktree, None);
    }

    #[test]
    fn a_nested_project_declares_labels_the_checkout_root_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let api = primary.join("packages").join("api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("pitchfork.toml"), "primary_label = 'nested'\n").unwrap();
        let resolved = labels(&api, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("nested"));
        assert_eq!(labels(&primary, &settings(None)).unwrap().worktree, None);
        std::fs::write(primary.join("pitchfork.toml"), "primary_label = 'root'\n").unwrap();
        let resolved = labels(&api, &settings(None)).unwrap();
        assert_eq!(resolved.worktree.as_deref(), Some("root"));
    }

    #[test]
    fn a_first_pitchfork_file_between_project_and_checkout_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _) = checkout_pair(tmp.path());
        let web = primary.join("apps").join("web").join("service");
        std::fs::create_dir_all(&web).unwrap();
        // The nearest directory with a file is read, so one nearer than the
        // current choice takes over as much as a first one does.
        std::fs::write(primary.join("apps").join("pitchfork.toml"), "").unwrap();
        let inputs: Vec<PathBuf> = label_inputs(&web)
            .into_iter()
            .map(|(dir, name)| dir.join(name))
            .collect();
        let primary = primary.canonicalize().unwrap();
        for dir in ["", "apps", "apps/web", "apps/web/service"] {
            let file = primary.join(dir).join("pitchfork.toml");
            assert!(inputs.contains(&file), "{}", file.display());
        }
    }

    #[test]
    fn label_templates_get_only_pitchforks_functions() {
        let dir = Path::new("/src/shop");
        let render = |template| render_label("primary_label", template, dir);
        assert_eq!(render("{{ exec(command='echo ran') }}"), None);
        assert_eq!(render("{{ get_env(name='HOME') }}"), None);
        assert_eq!(render("{{ read_file(path='/etc/hostname') }}"), None);
        assert_eq!(
            render("{{ worktree.missing | default(value=worktree.name) }}").as_deref(),
            Some("shop")
        );
    }
}
