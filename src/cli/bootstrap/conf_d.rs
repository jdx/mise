//! Resolve imports before bootstrap reads packages or schedules hooks. Only
//! bootstrap mutates the index. A preview uses temporary copies, and review
//! carries those exact bytes across the second confirmation.
mod git;
mod remote;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{
    Config, Settings, SettingsExt,
    conf_d::{self, Folder, Folders, Index},
    config_file,
};
use crate::{dirs, file, hash, ui::prompt};
pub(super) use conf_d::REVIEW;
use jdx_err::{Result, WrapErr, bail, err};
pub(super) use remote::archives;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Entry {
    Short(String),
    Long(Declaration),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    source: String,
    #[serde(default)]
    env: Vec<String>,
    #[serde(skip)]
    manifest: PathBuf,
}

impl Declaration {
    fn selected(&self) -> bool {
        self.env.is_empty()
            || self
                .env
                .iter()
                .any(|e| crate::env::MISE_ENV_WITH_AUTO.contains(e))
    }
}

type Declarations = BTreeMap<String, Declaration>;

#[derive(Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    conf: Conf,
    env: Option<Vec<String>>,
    #[serde(default)]
    env_sets: BTreeMap<String, Vec<String>>,
}

impl Manifest {
    // A later layer overrides earlier choices even when its values are
    // dynamic. Keep the key with an empty list so an older, wider set
    // cannot authorize a transfer. Never render on the controller.
    fn remote_choices(text: &str) -> Option<Self> {
        let dynamic = crate::tera::contains_template_syntax;
        // Control flow and multiline tags can hide whole assignments.
        if text.contains("{%") {
            return None;
        }
        let mut plain = String::new();
        for line in text.lines() {
            if let Some(comment) = line.trim().strip_prefix("{#")
                && comment
                    .split_once("#}")
                    .is_some_and(|(_, tail)| tail.is_empty())
            {
                continue;
            }
            if line.split("{#").skip(1).any(|tag| !tag.contains("#}"))
                || line.split("{{").skip(1).any(|tag| !tag.contains("}}"))
            {
                return None;
            }
            plain.push_str(line);
            plain.push('\n');
        }
        let mut file: Self = toml::from_str(&plain).ok()?;
        if file.env_sets.keys().any(|name| dynamic(name)) {
            return None;
        }
        for choices in file.env.iter_mut().chain(file.env_sets.values_mut()) {
            choices.retain(|name| !dynamic(name));
        }
        Some(file)
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Conf {
    #[serde(default)]
    d: BTreeMap<String, Entry>,
}

impl Conf {
    pub(super) fn roles(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.d.iter().flat_map(|(name, entry)| {
            let envs: &[String] = match entry {
                Entry::Short(_) => &[],
                Entry::Long(d) => &d.env,
            };
            envs.iter()
                .map(move |env| (env.clone(), format!("conf.d/{name}")))
        })
    }
}

pub(super) fn manifests(global: bool) -> &'static [&'static str] {
    if global {
        &["miserc.toml", "miserc.local.toml"]
    } else {
        &[".config/miserc.toml", ".miserc.toml", ".miserc.local.toml"]
    }
}

enum Discovery<'a> {
    Local,
    Remote { names: Option<&'a [String]> },
}

fn declarations(
    dir: &Path,
    files: &[&str],
    discovery: Discovery<'_>,
) -> Result<(Declarations, Vec<String>)> {
    let mut result = Declarations::new();
    let mut defaults = vec![];
    let mut sets = BTreeMap::new();
    for filename in files {
        let path = dir.join(filename);
        let Some(text) = file::read_config_to_string_if_exists(&path)? else {
            continue;
        };
        let templated = crate::tera::contains_template_syntax(&text);
        let manifest: Manifest = match discovery {
            Discovery::Local => crate::config::miserc::parse_file(&path, &text),
            // Read static env and env_sets even if a TOML comment contains
            // Tera. Only the host may render a file that needs templating.
            Discovery::Remote { .. } if templated => {
                let Some(file) = Manifest::remote_choices(&text) else {
                    // An opaque override can replace any previous default
                    // or alias. Only explicit inventory roles remain valid.
                    defaults.clear();
                    sets.clear();
                    continue;
                };
                Ok(file)
            }
            Discovery::Remote { .. } => toml::from_str(&text),
        }
        .map_err(|_| {
            err!(
                "{}: expected static [conf.d] entries with a Git source and optional env list",
                path.display()
            )
        })?;
        if !manifest.conf.d.is_empty() && (path.is_symlink() || templated) {
            bail!(
                "{}: conf.d declarations require a plain, untemplated file",
                path.display()
            );
        }
        if let Some(env) = manifest.env {
            defaults = env;
        }
        sets.extend(manifest.env_sets);
        for (name, entry) in manifest.conf.d {
            let mut declaration = match entry {
                Entry::Short(source) => Declaration {
                    source,
                    env: vec![],
                    manifest: PathBuf::new(),
                },
                Entry::Long(d) => d,
            };
            declaration.manifest = path.clone();
            if !conf_d::valid_name(&name)
                || result.keys().any(|other| other.eq_ignore_ascii_case(&name))
            {
                bail!("invalid or duplicate conf.d folder name {name:?}");
            }
            if declaration
                .env
                .iter()
                .any(|s| s.is_empty() || s.contains(['/', '\\']) || s.chars().any(char::is_control))
            {
                bail!("invalid environment name for conf.d.{name}");
            }
            git::parse(&declaration.source)
                .wrap_err_with(|| format!("{}: conf.d.{name}", path.display()))?;
            result.insert(name, declaration);
        }
    }
    let names = match discovery {
        Discovery::Local => None,
        Discovery::Remote { names } => names,
    };
    let envs = names
        .unwrap_or(&defaults)
        .iter()
        .flat_map(|n| sets.get(n).cloned().unwrap_or_else(|| vec![n.clone()]))
        .collect();
    Ok((result, envs))
}

/// A package carries Git's executable bits, even from a Windows controller.
/// Restore those bits only in scratch space. Installed snapshots are always
/// checked using the permissions on disk, without modifying them.
fn digest(dir: &Path, git_modes: Option<&BTreeSet<String>>) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    let mut config = false;
    for item in walkdir::WalkDir::new(dir)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        let item = item?;
        if item.file_type().is_dir() {
            continue;
        }
        if !item.file_type().is_file() {
            bail!("unexpected link or special file in {}", dir.display())
        }
        let relative = item.path().strip_prefix(dir)?;
        let name = relative
            .to_str()
            .ok_or_else(|| err!("non-UTF-8 path in conf.d folder"))?
            .replace('\\', "/");
        if matches!(
            name.as_str(),
            ".miserc.toml" | ".miserc.local.toml" | "miserc.toml" | "miserc.local.toml"
        ) {
            bail!("nested miserc files are unsupported in a Git conf.d folder");
        }
        if !name.contains('/') && name.starts_with("mise.") && name.ends_with(".toml") {
            let text = file::read_config_to_string(item.path())?;
            toml::from_str::<toml::Table>(&text)
                .wrap_err_with(|| format!("invalid conf.d config {name}"))?;
            config = true;
        }
        hash.update(name.as_bytes()).update(&[0]);
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            let actual = fs::metadata(item.path())?.permissions().mode() & 0o111 != 0;
            let expected = git_modes.map_or(actual, |m| m.contains(&name));
            if expected != actual {
                let mode = if expected { 0o755 } else { 0o644 };
                fs::set_permissions(item.path(), fs::Permissions::from_mode(mode))?;
            }
            expected
        };
        #[cfg(not(unix))]
        let executable = git_modes.is_some_and(|m| m.contains(&name));
        hash.update(&[u8::from(executable)]);
        hash.update(hash::file_hash_blake3(item.path(), None)?.as_bytes());
    }
    if !config {
        bail!(
            "no mise.toml or mise.<environment>.toml in conf.d folder {}",
            dir.display()
        );
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn verify(dir: &Path, expected: &str) -> Result<()> {
    if digest(dir, None).ok().as_deref() != Some(expected) {
        bail!(
            "conf.d snapshot {} is missing or locally modified; save the edits and restore it before continuing",
            dir.display()
        );
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
struct Pin {
    // Several names can share one export, but only those the controller
    // prepared should switch to it. Other names keep their installed pin.
    names: BTreeSet<String>,
    executables: BTreeSet<String>,
    commit: String,
    digest: String,
}

/// Also the wire format for bootstrap remote. Only the selected subtrees
/// travel, without Git metadata, the source checkout or credential config.
struct Package {
    dir: PathBuf,
    pins: BTreeMap<String, Pin>,
    sealed: bool,
}

impl Package {
    fn new(dir: PathBuf, sealed: bool) -> Result<Self> {
        let pins = if sealed {
            serde_json::from_str(&file::read_config_to_string(dir.join("pins.json"))?)?
        } else {
            BTreeMap::new()
        };
        Ok(Self { dir, pins, sealed })
    }

    fn save(&self) -> Result<()> {
        file::write_atomic(self.dir.join("pins.json"), serde_json::to_vec(&self.pins)?)?;
        Ok(())
    }

    fn tree(&self, source: &str) -> PathBuf {
        self.dir.join(hash::hash_sha256_to_str(source))
    }

    fn supplied(&self, name: &str, source: &str) -> bool {
        self.sealed
            && self
                .pins
                .get(source)
                .is_some_and(|pin| pin.names.contains(name))
    }

    async fn resolve(
        &mut self,
        fetches: &mut git::Fetches,
        name: &str,
        source: &str,
        yes: bool,
        review: bool,
    ) -> Result<Pin> {
        if self.sealed && !self.supplied(name, source) {
            bail!("conf.d source was not prepared or reviewed: {source}")
        }
        let dest = self.tree(source);
        if let Some(pin) = self.pins.get_mut(source) {
            git::validate_commit(&git::parse(source)?, &pin.commit)?;
            if digest(&dest, Some(&pin.executables))? != pin.digest {
                bail!("conf.d source changed in transit or after review: {source}");
            }
            if !self.sealed {
                pin.names.insert(name.to_owned());
            }
            return Ok(pin.clone());
        }
        let git = git::parse(source)?;
        if !yes
            && !prompt::confirm_on_terminal(format!("Fetch conf.d source {source:?}?"), false)?
                .is_yes()
        {
            bail!("conf.d source was not approved; use --yes for trusted sources");
        }
        let (repo, commit) = fetches
            .resolve(&git)
            .wrap_err_with(|| format!("fetching {source}"))?;
        let executables = git::export(repo, commit, &git.path, &dest)
            .wrap_err_with(|| format!("exporting {source}"))?;
        let pin = Pin {
            names: BTreeSet::from([name.to_owned()]),
            commit: commit.to_owned(),
            digest: digest(&dest, Some(&executables))?,
            executables,
        };
        if review {
            let signature = super::review::signature(&git.url, commit).await;
            if !prompt::confirm_on_terminal(
                format!("Load conf.d source {source:?} at {commit} ({signature})?"),
                false,
            )?
            .is_yes()
            {
                bail!("conf.d source not approved")
            }
        }
        self.pins.insert(source.to_string(), pin.clone());
        Ok(pin)
    }

    fn materialize(&self, owner: &Path, name: &str, f: &Folder) -> Result<()> {
        let dest = f.path(owner, name);
        if !dest.try_exists()? {
            let parent = dest.parent().unwrap();
            fs::create_dir_all(parent)?;
            let temp = tempfile::tempdir_in(parent)?;
            file::copy_dir_all_preserve_symlinks(&self.tree(&f.source), temp.path())?;
            verify(temp.path(), &f.digest)?;
            fs::rename(temp.path(), &dest)?;
        }
        verify(&dest, &f.digest)
    }
}

/// Probe the configuration the host will actually run. In particular,
/// --adopt without --update can retain an older checkout than the bundle.
pub(in crate::cli) fn folder_state() -> Result<crate::system::remote::FolderState> {
    let cwd = std::env::current_dir()?;
    let request = if conf_d::is_global_dir(&cwd) {
        Request::read(&dirs::CONFIG, true)?
    } else {
        Request::read(&cwd, false)?
    };
    Ok(crate::system::remote::FolderState {
        // AUTO_ENV_NAMES omits explicit selections such as "unix".
        platforms: crate::env::platform_env_names()
            .into_iter()
            .filter(|name| crate::env::MISE_ENV_WITH_AUTO.contains(name))
            .collect(),
        envs: crate::env::MISE_ENV.clone(),
        selected: request
            .declarations
            .iter()
            .filter(|(_, d)| d.selected())
            .map(|(name, d)| conf_d::source_id(name, &d.source))
            .collect(),
        installed: conf_d::read()?
            .get(&request.owner)
            .into_iter()
            .flatten()
            .map(|(name, f)| conf_d::source_id(name, &f.source))
            .collect(),
    })
}

// The project folder roots in config::filenames. A bare conf.d at
// the project root is unrelated unless this is the global config dir.
const PROJECT_FOLDERS: [&str; 3] = [".mise/conf.d", "mise/conf.d", ".config/mise/conf.d"];

struct Request {
    owner: PathBuf,
    declarations: Declarations,
    global: bool,
}

impl Request {
    fn read(dir: &Path, global: bool) -> Result<Self> {
        let (declarations, _) = declarations(dir, manifests(global), Discovery::Local)?;
        let owner = if global {
            dir.to_owned()
        } else {
            dir.join(".mise")
        };
        Ok(Self {
            owner,
            declarations,
            global,
        })
    }
    fn validate(&self, old: &Folders) -> Result<()> {
        if !self.global {
            if Settings::get().paranoid.config() {
                // A directory cannot have a content-bound approval. Check
                // the actual files that requested these pinned sources.
                for d in self.declarations.values() {
                    if !config_file::is_trusted(&d.manifest) {
                        bail!(
                            "approve the source list with `mise trust {}` before preparing its conf.d sources",
                            d.manifest.display()
                        )
                    }
                }
            } else if !config_file::is_trusted(self.owner.parent().unwrap()) {
                bail!("trust the project before preparing its conf.d sources")
            }
        }
        for (name, f) in old {
            if !conf_d::valid_name(name) {
                bail!("invalid conf.d folder in installed index")
            }
            verify(&f.path(&self.owner, name), &f.digest)?;
        }
        let (root, folders): (&Path, &[&str]) = if self.global {
            (&self.owner, &["conf.d"])
        } else {
            (self.owner.parent().unwrap(), &PROJECT_FOLDERS)
        };
        for folder in folders {
            let dir = root.join(folder);
            for name in self.declarations.keys() {
                let path = dir.join(name);
                if path.try_exists()? || path.is_symlink() {
                    bail!(
                        "conf.d folder conflicts with existing path {}",
                        path.display()
                    )
                }
            }
        }
        Ok(())
    }
}

const PRESERVE_LOCAL: &str = "preserve-miserc-local";

struct Preparation {
    // A transferred project leaves all global sources to the account.
    // An adopted bundle can leave its personal miserc.local.toml in place.
    target_global: Option<Package>,
    in_global_dir: bool,
    package: Package,
    fetches: git::Fetches,
    yes: bool,
    review: bool,
    update: bool,
    dry_run: bool,
    scratch: TempDir,
}

impl Preparation {
    async fn reconcile(&mut self, request: &Request, old: &Folders) -> Result<Folders> {
        let mut next = Folders::new();
        for (name, d) in &request.declarations {
            let matches = old.get(name).filter(|f| f.source == d.source);
            let selected = d.selected();
            let local_global = request.global
                && (!self.in_global_dir || d.manifest.ends_with("miserc.local.toml"));
            let package = if local_global {
                self.target_global.as_mut().unwrap_or(&mut self.package)
            } else {
                &mut self.package
            };
            // A first-run handover previews the received update without
            // publishing it in the initial account's own configuration.
            let supplied = package.supplied(name, &d.source);
            // A remote adoption dry run inspects the existing checkout.
            // The proposed fast-forward can replace or remove this source,
            // so the controller may have no matching update to send.
            let preview_existing = self.dry_run && self.in_global_dir && package.sealed;
            if !selected
                || ((!self.update || preview_existing)
                    && !self.review
                    && !supplied
                    && matches.is_some())
            {
                if let Some(prev) = matches {
                    if selected {
                        if self.update {
                            warn!(
                                "previewing installed conf.d/{name} from the current checkout before fast-forward"
                            );
                        }
                        git::validate_commit(&git::parse(&d.source)?, &prev.commit)?;
                    }
                    next.insert(
                        name.clone(),
                        Folder {
                            env: d.env.clone(),
                            ..prev.clone()
                        },
                    );
                }
                continue;
            }
            let pin = package
                .resolve(&mut self.fetches, name, &d.source, self.yes, self.review)
                .await?;
            let f = Folder {
                source: d.source.clone(),
                env: d.env.clone(),
                commit: pin.commit,
                digest: digest(&package.tree(&d.source), None)?,
                preview: self.dry_run.then(|| self.scratch.path().join("preview")),
            };
            info!("conf.d/{name}: {} at {}", f.source, f.commit);
            package.materialize(&request.owner, name, &f)?;
            next.insert(name.clone(), f);
        }
        for name in old.keys().filter(|name| !next.contains_key(*name)) {
            info!("retiring conf.d/{name}");
        }
        Ok(next)
    }
}

pub(super) struct Prepared {
    _scratch: TempDir,
    _lock: fslock::LockFile,
    pub(super) selected: Index,
}

/// Keep the lock through apply. A second bootstrap must not swap generations
/// between the package and hook phases.
pub(super) async fn prepare(dry_run: bool, update: bool, yes: bool) -> Result<Option<Prepared>> {
    if Settings::no_config() {
        return Ok(None);
    }
    let cwd = std::env::current_dir()?;
    let received = std::env::var_os(crate::system::remote::CONF_D_PACKAGE).map(PathBuf::from);
    let review = conf_d::REVIEW_DIR.clone();
    let mut requests = vec![];
    if crate::env::MISE_GLOBAL_CONFIG_FILE.is_none() {
        requests.push(Request::read(&dirs::CONFIG, true)?);
    }
    let in_global_dir = conf_d::is_global_dir(&cwd);
    if !in_global_dir {
        requests.push(Request::read(&cwd, false)?);
    }
    let mut index = conf_d::read()?;
    requests.retain(|r| !r.declarations.is_empty() || index.contains_key(&r.owner));
    // Even removing every source, changing a folder's position or moving
    // it between scopes must invalidate the preview.
    if let Some(dir) = &review {
        let selection = serde_json::to_vec(&(
            &*crate::env::MISE_ENV_WITH_AUTO,
            requests
                .iter()
                .map(|r| (r.global, &r.declarations))
                .collect::<Vec<_>>(),
        ))?;
        let path = dir.join("selection.json");
        if dry_run {
            file::write_atomic(path, selection)?;
        } else if fs::read(path)? != selection {
            bail!("the conf.d selection changed after review; run bootstrap again")
        }
    }
    if requests.is_empty() {
        return Ok(None);
    }
    if std::env::var_os(conf_d::PULL).is_some() {
        bail!("Git conf.d folders are not supported by signed bootstrap pull")
    }
    if Settings::safe_mode() {
        bail!("cannot prepare Git conf.d folders in safe mode")
    }
    Settings::get().ensure_experimental(mise_config::experimental::GIT_CONF_D.what)?;
    let root = conf_d::directory();
    fs::create_dir_all(&root)?;
    let mut lock = fslock::LockFile::open(&root.join("prepare.lock"))?;
    if !lock.try_lock()? {
        bail!("another bootstrap is preparing conf.d folders")
    }
    index = conf_d::read()?;
    for r in &requests {
        r.validate(index.get(&r.owner).unwrap_or(&Folders::new()))?;
    }
    let scratch = tempfile::tempdir()?;
    let target_global = if received
        .as_ref()
        .is_some_and(|dir| !in_global_dir || dir.join(PRESERVE_LOCAL).is_file())
    {
        Some(Package::new(scratch.path().join("global"), false)?)
    } else {
        None
    };
    let sealed = received.is_some() || (review.is_some() && !dry_run);
    let dir = received
        .or_else(|| review.clone())
        .unwrap_or_else(|| scratch.path().to_owned());
    let mut prep = Preparation {
        target_global,
        in_global_dir,
        package: Package::new(dir, sealed)?,
        fetches: git::Fetches::default(),
        yes: yes && review.is_none(),
        review: review.is_some(),
        update,
        dry_run,
        scratch,
    };
    let mut selected = Index::new();
    for r in &requests {
        let old = index.remove(&r.owner).unwrap_or_default();
        let next = prep.reconcile(r, &old).await?;
        if !next.is_empty() {
            index.insert(r.owner.clone(), next.clone());
            let active: Folders = next
                .into_iter()
                .filter(|(_, f)| f.selected(&crate::env::MISE_ENV_WITH_AUTO))
                .collect();
            if !active.is_empty() {
                selected.insert(r.owner.clone(), active);
            }
        }
    }
    if review.is_some() && dry_run {
        prep.package.save()?;
    }
    conf_d::preview(index.clone());
    let config = Config::reset().await?;
    super::checked(config)?;
    if !dry_run {
        conf_d::publish(index)?;
    }
    Ok(Some(Prepared {
        _scratch: prep.scratch,
        _lock: lock,
        selected,
    }))
}
