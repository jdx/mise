//! Stamps: which packslip releases a trusted host says may be installed.
//!
//! A stamping host, a registry, a mirror, or a scanning service, publishes
//! a signed `releases/v1` list per vendor project at
//! `https://<host>/.well-known/packslip/<project>.json`. Each entry pins
//! the digest of the packslip the host checked and carries what it checked.
//! When the `packslip.stampers` setting names such hosts, a version none of
//! them lists is not released as far as mise is concerned: it is not
//! offered and not installed, however valid the vendor's own document is.
//! Any one trusted host's stamp suffices. A tool whose options say
//! `trust = "vendor"` takes the vendor's document alone, with no stamp.
//!
//! The stamp never replaces the vendor's signature: the bundle a stamp
//! points at is still verified against the pin the project name implies.
//! The stamp says who selected the release and what they checked.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use packslip::forge;
use packslip::model::{ReleaseListStatement, ReleaseRef};
use packslip::sigstore::Policy;
use serde::{Deserialize, Serialize};

use crate::backend::backend_type::BackendType;
use crate::backend::packslip::{
    BundleChecks, Pin, fetch_policy_text, pinned_key, project_name, verify_release_list,
};
use crate::config::{Config, Settings, SettingsExt, is_global_config};
use crate::dirs;
use crate::file;
use crate::toolset::{ToolOptionSource, ToolVersionOptions};

/// GitHub's OIDC issuer, for a stamper pinned by a workflow identity.
const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// A host whose stamps mise trusts, and how its lists are pinned.
pub(crate) struct Stamper {
    pub(crate) host: String,
    pin: Pin,
}

impl Stamper {
    /// `host=PIN`, where PIN is a minisign public key line, the path of a
    /// `.pub` file, or an `https://` identity prefix for a keyless signer
    /// on GitHub such as `https://github.com/org/registry/`.
    pub(crate) fn parse(spec: &str) -> Result<Stamper> {
        let spec = spec.trim();
        let Some((host, pin)) = spec.split_once('=') else {
            bail!(
                "packslip.stampers entry {spec:?} has no pin; write host=PUBKEY, host=path/to/key.pub, or host=https://github.com/org/repo/"
            );
        };
        let host = host.trim();
        let pin = pin.trim();
        if host.is_empty() || !host.contains('.') || host.contains('/') {
            bail!("packslip.stampers entry {spec:?}: {host:?} is not a host name");
        }
        let pin = if pin.starts_with("https://") {
            Pin::Identity(Policy {
                issuer: Some(GITHUB_ISSUER.into()),
                identity: None,
                identity_prefix: Some(pin.to_string()),
            })
        } else {
            let key = pinned_key(pin)
                .map_err(|e| err!("packslip.stampers entry for {host}: pubkey: {e}"))?;
            Pin::Key(key)
        };
        Ok(Stamper {
            host: host.to_string(),
            pin,
        })
    }

    /// Where this host publishes its list for a vendor project.
    pub(crate) fn url(&self, project: &str) -> String {
        format!("https://{}/.well-known/packslip/{project}.json", self.host)
    }
}

/// The stampers the settings name, or none when stamping is off.
pub(crate) fn stampers() -> Result<Vec<Stamper>> {
    Settings::get()
        .packslip
        .stampers
        .iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .map(|s| Stamper::parse(s))
        .collect()
}

/// Whether a tool's options take the vendor's document alone.
pub(crate) fn trusts_vendor(opts: &ToolVersionOptions) -> bool {
    matches!(opts.get("trust"), Some("vendor"))
}

/// Whether a `[tools]` entry of global or system config exempts a project.
/// `packslip.stampers` is the operator's policy, so safe mode takes the
/// exemption from there only: the options of a request can be what an
/// untrusted project wrote, in its `[tools]`, a `[tool_alias]`, a task or a
/// monorepo subproject, and they lift that policy no more than the project's
/// `[settings]` do. The entry has to set the option itself. It names the
/// project as the forge resolves it ([`forge::same_project`]), so a github.com
/// or gitlab.com repository matches in any letter case.
async fn global_config_trusts_vendor(project: &str) -> Result<bool> {
    global_config_sets(project, "trust", trusts_vendor).await
}

/// Whether a `[tools]` entry of global or system config for a project sets
/// the option `key` itself, so that `sets` holds of its options. It
/// names the project as the forge resolves it ([`forge::same_project`]).
/// Safe mode takes options that lift or replace verification policy from
/// such an entry only.
pub(crate) async fn global_config_sets(
    project: &str,
    key: &str,
    sets: impl Fn(&ToolVersionOptions) -> bool,
) -> Result<bool> {
    let config = Config::get().await?;
    for cf in config.config_files.values() {
        if !is_global_config(cf.get_path()) {
            continue;
        }
        for tr in cf.to_tool_request_set()?.tools.values().flatten() {
            let options = tr.options();
            let set_by_entry = matches!(
                tr.option_source(key),
                Some(ToolOptionSource::Request | ToolOptionSource::InlineBackendArg)
            );
            if set_by_entry
                && sets(&options)
                && tr.ba().backend_type() == BackendType::Packslip
                && project_name(&tr.ba().tool_name())
                    .is_ok_and(|p| forge::same_project(&p, project))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// One stamp: a trusted host's entry for a version.
#[derive(Debug, Clone)]
pub(crate) struct Stamp {
    pub(crate) host: String,
    pub(crate) entry: ReleaseRef,
    /// The sha256 the host recorded for the packslip it points at.
    pub(crate) digest: Option<String>,
}

/// Every stamp the trusted hosts gave a project, by version.
#[derive(Debug, Default)]
pub(crate) struct Stamps {
    hosts: Vec<String>,
    stamps: BTreeMap<String, Stamp>,
    /// Versions a trusted host withdrew, with the host and reason.
    yanked: BTreeMap<String, String>,
}

impl Stamps {
    /// Fold in one host's verified list. The first host to stamp a version
    /// is the one followed; a yank withdraws only that host's approval.
    fn add(&mut self, host: &str, list: &ReleaseListStatement) {
        self.hosts.push(host.to_string());
        for entry in &list.predicate.releases {
            if entry.is_yanked() {
                let reason = entry
                    .status_reason
                    .as_deref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default();
                self.yanked
                    .insert(entry.version.clone(), format!("{host}{reason}"));
                continue;
            }
            self.stamps
                .entry(entry.version.clone())
                .or_insert_with(|| Stamp {
                    host: host.to_string(),
                    entry: entry.clone(),
                    digest: list.digest_of(&entry.packslip).map(str::to_string),
                });
        }
    }

    /// The first non-yanked stamp that admits a version.
    pub(crate) fn stamp(&self, version: &str) -> Option<&Stamp> {
        self.stamps.get(version)
    }

    pub(crate) fn allows(&self, version: &str) -> bool {
        self.stamp(version).is_some()
    }

    /// Why a version is not installable.
    pub(crate) fn refusal(&self, project: &str, version: &str) -> jdx_err::Report {
        if let Some(by) = self.yanked.get(version) {
            return err!("packslip:{project}@{version} was withdrawn by {by}");
        }
        // Safe mode takes the exemption from global config only, see `fetch`.
        let options = if Settings::safe_mode() {
            "the tool's `[tools]` entry in global config"
        } else {
            "the tool's options"
        };
        err!(
            "packslip:{project}@{version} carries no stamp from {}; mise installs only versions a trusted stamper lists. Set `trust = \"vendor\"` in {options} to take the vendor's own manifest instead",
            self.hosts.iter().join(", ")
        )
    }
}

/// What mise remembers about a stamper between runs: the highest list
/// sequence it accepted per project, so a replayed older list is refused.
#[derive(Debug, Default, Serialize, Deserialize)]
struct HostState {
    #[serde(default)]
    sequences: BTreeMap<String, u64>,
}

impl HostState {
    /// The names whose sequences speak for `project`: every spelling of it the
    /// forge resolves to the same repository ([`forge::same_project`]), so a
    /// github.com or gitlab.com repository is one project in any letter case,
    /// and a subpath or a name on another host compares exactly.
    fn keys_of(&self, project: &str) -> Vec<String> {
        self.sequences
            .keys()
            .filter(|key| forge::same_project(key, project))
            .cloned()
            .collect()
    }

    /// The highest sequence accepted for `project` under any of its spellings,
    /// with the spelling it was accepted under.
    fn highest_sequence(&self, project: &str) -> Option<(&str, u64)> {
        self.sequences
            .iter()
            .filter(|(key, _)| forge::same_project(key, project))
            .map(|(key, last)| (key.as_str(), *last))
            .max_by_key(|(_, last)| *last)
    }
}

/// How a refusal names the spelling a list was accepted under, when it is not
/// the one asked for: a stamper serves its list at the spelling it published,
/// so the user learns which name finds it.
fn accepted_as(key: &str, project: &str) -> String {
    if key == project {
        String::new()
    } else {
        format!(" under {key}, the same repository in other letter case")
    }
}

fn state_dir() -> PathBuf {
    dirs::STATE.join("packslip").join("stampers")
}

fn state_path(dir: &Path, host: &str) -> PathBuf {
    dir.join(format!("{host}.json"))
}

/// The state file is what stands between a replayed list and an install,
/// so a file that cannot be read is an error rather than an empty slate.
fn read_state(dir: &Path, host: &str) -> Result<HostState> {
    let path = state_path(dir, host);
    if !path.is_file() {
        return Ok(HostState::default());
    }
    let text = file::read_to_string(&path)?;
    serde_json::from_str(&text).wrap_err_with(|| {
        format!(
            "{} is not the stamper state mise wrote; remove it to start over, which forgets which lists were already accepted",
            path.display()
        )
    })
}

fn write_state(dir: &Path, host: &str, state: &HostState) -> Result<()> {
    file::create_dir_all(dir)?;
    file::write_atomic(state_path(dir, host), serde_json::to_vec_pretty(state)?)
}

/// One mise at a time reads and rewrites a host's state. The lock sits
/// beside that state, not under the cache: two mise processes can share a
/// state directory and disagree about their cache, and a lock they do not
/// share is no lock at all — the loser's write would drop an accepted
/// sequence and reopen the rollback this state exists to refuse.
fn locked(dir: &Path, host: &str) -> Result<fslock::LockFile> {
    file::create_dir_all(dir)?;
    let path = state_path(dir, host).with_extension("lock");
    let mut lock = fslock::LockFile::open(&path)?;
    if !lock.try_lock()? {
        debug!("waiting for lock on {}", path.display());
        lock.lock()?;
    }
    Ok(lock)
}

/// Refuse a list whose sequence is below the last one accepted from this
/// host for this project, and remember the new one.
fn check_sequence(host: &str, project: &str, list: &ReleaseListStatement) -> Result<()> {
    let dir = state_dir();
    let _lock = locked(&dir, host)?;
    check_sequence_in(&dir, host, project, list)
}

/// A host that answered 404 for a project it had a list for before is not
/// "no list": it would drop that list's yanks and let another host's stamp
/// stand alone. Refuse until the host publishes again.
fn missing_list(host: &str, project: &str, url: &str) -> Result<()> {
    let dir = state_dir();
    let _lock = locked(&dir, host)?;
    missing_list_in(&dir, host, project, url)
}

fn missing_list_in(dir: &Path, host: &str, project: &str, url: &str) -> Result<()> {
    let state = read_state(dir, host)?;
    if let Some((key, last)) = state.highest_sequence(project) {
        bail!(
            "{host} published a stamp list for {project} before (sequence {last}{}) but now answers 404 at {url}; refusing to treat that as no list, since it would drop the yanks that list carried",
            accepted_as(key, project)
        );
    }
    Ok(())
}

fn check_sequence_in(
    dir: &Path,
    host: &str,
    project: &str,
    list: &ReleaseListStatement,
) -> Result<()> {
    let mut state = read_state(dir, host)?;
    let sequence = list.predicate.sequence;
    if let Some((key, last)) = state.highest_sequence(project)
        && sequence < last
    {
        bail!(
            "the stamp list from {host} for {project} has sequence {sequence}, below the {last} already accepted{}; refusing what may be a rollback",
            accepted_as(key, project)
        );
    }
    // `sequence` is at least every entry of the project, so it replaces them
    // all under this spelling.
    let others = state
        .keys_of(project)
        .into_iter()
        .filter(|key| key != project)
        .collect_vec();
    let mut changed = state.sequences.get(project) != Some(&sequence);
    for key in others {
        changed |= state.sequences.remove(&key).is_some();
    }
    if changed {
        state.sequences.insert(project.to_string(), sequence);
        write_state(dir, host, &state)?;
    }
    Ok(())
}

/// Fetch and verify every trusted host's list for a project. `None` when
/// no stampers are configured or the tool trusts its vendor alone, which
/// safe mode accepts from global or system config only. A host that has
/// no list for the project stamps nothing; one whose list fails to verify
/// is an error, since silently ignoring it would let a broken host widen
/// what another admits.
pub(crate) async fn fetch(project: &str, opts: &ToolVersionOptions) -> Result<Option<Stamps>> {
    if trusts_vendor(opts) {
        if !Settings::safe_mode() || global_config_trusts_vendor(project).await? {
            return Ok(None);
        }
        debug!(
            "packslip:{project}: ignoring trust = \"vendor\": global config does not set it for this tool and safe mode (MISE_SAFE=1) is on"
        );
    }
    let stampers = stampers()?;
    if stampers.is_empty() {
        return Ok(None);
    }
    let mut stamps = Stamps::default();
    for stamper in &stampers {
        let url = stamper.url(project);
        let text = match fetch_policy_text(&url)
            .await
            .wrap_err_with(|| format!("fetching the stamp list for {project} from {url}"))?
        {
            Some(text) => text,
            None => {
                missing_list(&stamper.host, project, &url)?;
                debug!("{}: no stamp list for {project} at {url}", stamper.host);
                stamps.hosts.push(stamper.host.clone());
                continue;
            }
        };
        let list = verify_release_list(&text, &stamper.pin, &BundleChecks::public())
            .wrap_err_with(|| format!("verifying the stamp list from {}", stamper.host))?;
        if list.predicate.project != project {
            bail!(
                "the stamp list at {url} is for {}, not {project}",
                list.predicate.project
            );
        }
        check_sequence(&stamper.host, project, &list)?;
        stamps.add(&stamper.host, &list);
    }
    Ok(Some(stamps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use packslip::model::{
        Digest, Identity, RELEASES_PREDICATE_TYPE, ReleaseList, ReleaseStatus, STATEMENT_TYPE,
        Scheme, Subject,
    };

    fn list(project: &str, sequence: u64, entries: &[(&str, &str, bool)]) -> ReleaseListStatement {
        ReleaseListStatement {
            kind: STATEMENT_TYPE.into(),
            subject: entries
                .iter()
                .map(|(_, url, _)| Subject {
                    name: url.to_string(),
                    digest: Digest {
                        sha256: "a".repeat(64),
                        sha512: None,
                    },
                })
                .collect(),
            predicate_type: RELEASES_PREDICATE_TYPE.into(),
            predicate: ReleaseList {
                project: project.into(),
                generated_at: "2026-09-01T00:00:00Z".into(),
                expires_at: "2026-10-01T00:00:00Z".into(),
                sequence,
                latest: None,
                identity: Identity {
                    scheme: Scheme::SigstoreKey,
                    key_id: "5A0A0B8B9C6D7E1F".into(),
                    issuer: None,
                    pin_workflow: None,
                },
                releases: entries
                    .iter()
                    .map(|(version, url, yanked)| ReleaseRef {
                        version: version.to_string(),
                        published_at: "2026-09-01T00:00:00Z".into(),
                        packslip: url.to_string(),
                        status: yanked.then_some(ReleaseStatus::Yanked),
                        status_reason: yanked.then(|| "bad build".to_string()),
                        ..ReleaseRef::default()
                    })
                    .collect(),
                extensions: Default::default(),
            },
        }
    }

    #[test]
    fn stampers_parse_with_a_pin() {
        let key = Stamper::parse(
            "stamps.example.com=RWTAVOFZR6bcSVX+dSDiaFuHVVytD5UMn/HtxqPp/UbQDE5MW1nPZth7",
        )
        .unwrap();
        assert_eq!(key.host, "stamps.example.com");
        assert!(matches!(key.pin, Pin::Key(_)));
        assert_eq!(
            key.url("github.com/jdx/mise"),
            "https://stamps.example.com/.well-known/packslip/github.com/jdx/mise.json"
        );
        let identity =
            Stamper::parse(" registry.mise.jdx.dev = https://github.com/jdx/mise-registry/ ")
                .unwrap();
        assert!(matches!(identity.pin, Pin::Identity(_)));
        for bad in [
            "stamps.example.com",
            "=RWTAVOFZR6bcSVX+dSDiaFuHVVytD5UMn/HtxqPp/UbQDE5MW1nPZth7",
            "nodots=https://github.com/o/r/",
            "a.example.com/path=https://github.com/o/r/",
            "stamps.example.com=not a key",
        ] {
            assert!(Stamper::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn any_non_yanked_stamp_admits() {
        let mut stamps = Stamps::default();
        stamps.add(
            "a.example.com",
            &list(
                "github.com/o/r",
                1,
                &[
                    ("1.0.0", "https://x/1.0.0/packslip.sigstore.json", false),
                    ("1.1.0", "https://x/1.1.0/packslip.sigstore.json", false),
                ],
            ),
        );
        stamps.add(
            "b.example.com",
            &list(
                "github.com/o/r",
                7,
                &[
                    ("1.1.0", "https://y/1.1.0/packslip.sigstore.json", true),
                    ("1.2.0", "https://y/1.2.0/packslip.sigstore.json", false),
                ],
            ),
        );
        assert!(stamps.allows("1.0.0"));
        assert!(stamps.allows("1.2.0"));
        assert!(stamps.allows("1.1.0"), "a still approves it");
        assert!(!stamps.allows("2.0.0"), "nobody stamped it");
        let first = stamps.stamp("1.0.0").unwrap();
        assert_eq!(first.host, "a.example.com");
        assert_eq!(first.digest.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(
            first.entry.packslip,
            "https://x/1.0.0/packslip.sigstore.json"
        );
        let mut reversed = Stamps::default();
        reversed.add(
            "b.example.com",
            &list(
                "github.com/o/r",
                1,
                &[("1.1.0", "https://y/1.1.0/p.json", true)],
            ),
        );
        assert!(!reversed.allows("1.1.0"));
        reversed.add(
            "a.example.com",
            &list(
                "github.com/o/r",
                1,
                &[("1.1.0", "https://x/1.1.0/p.json", false)],
            ),
        );
        assert!(reversed.allows("1.1.0"));
        let why = stamps.refusal("github.com/o/r", "2.0.0").to_string();
        assert!(
            why.contains("no stamp from a.example.com, b.example.com")
                && why.contains("trust = \"vendor\""),
            "{why}"
        );
    }

    #[test]
    fn sequences_only_go_up_per_host_and_project() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let host = "seq.example.com";
        let project = "github.com/o/r";
        let entries = [("1.0.0", "https://x/p.json", false)];
        check_sequence_in(d, host, project, &list(project, 5, &entries)).unwrap();
        check_sequence_in(d, host, project, &list(project, 5, &entries)).unwrap();
        check_sequence_in(d, host, project, &list(project, 6, &entries)).unwrap();
        let err = check_sequence_in(d, host, project, &list(project, 4, &entries)).unwrap_err();
        assert!(err.to_string().contains("rollback"), "{err}");
        assert!(d.join("seq.example.com.json").is_file());
        // A host that had a list for the project may not turn into "no list".
        let err = missing_list_in(d, host, project, "https://seq.example.com/x.json").unwrap_err();
        assert!(err.to_string().contains("sequence 6"), "{err}");
        missing_list_in(
            d,
            host,
            "github.com/o/unseen",
            "https://seq.example.com/y.json",
        )
        .unwrap();
        missing_list_in(
            d,
            "new.example.com",
            project,
            "https://new.example.com/y.json",
        )
        .unwrap();
        // Another project or host starts fresh.
        check_sequence_in(
            d,
            host,
            "github.com/o/other",
            &list("github.com/o/other", 1, &entries),
        )
        .unwrap();
        check_sequence_in(d, "other.example.com", project, &list(project, 1, &entries)).unwrap();
        // A state file mise cannot read is an error, not an empty slate.
        std::fs::write(d.join("seq.example.com.json"), b"{not json").unwrap();
        let err = check_sequence_in(d, host, project, &list(project, 9, &entries)).unwrap_err();
        assert!(err.to_string().contains("remove it"), "{err}");
    }

    #[test]
    fn a_repository_in_other_letter_case_keeps_its_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let host = "case.example.com";
        let entries = [("1.0.0", "https://x/p.json", false)];
        check_sequence_in(
            d,
            host,
            "github.com/o/r",
            &list("github.com/o/r", 6, &entries),
        )
        .unwrap();
        let err = check_sequence_in(
            d,
            host,
            "github.com/O/R",
            &list("github.com/O/R", 4, &entries),
        )
        .unwrap_err();
        let accepted = "under github.com/o/r, the same repository in other letter case";
        assert!(err.to_string().contains("rollback"), "{err}");
        assert!(err.to_string().contains(accepted), "{err}");
        let err = missing_list_in(d, host, "github.com/O/R", "https://case.example.com/x.json")
            .unwrap_err();
        assert!(err.to_string().contains("sequence 6"), "{err}");
        assert!(err.to_string().contains(accepted), "{err}");
        // Under the spelling it was accepted as, the refusal names no other.
        let err = missing_list_in(d, host, "github.com/o/r", "https://case.example.com/y.json")
            .unwrap_err();
        assert!(!err.to_string().contains("other letter case"), "{err}");
    }

    #[test]
    fn a_subpath_or_another_host_compares_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let host = "exact.example.com";
        let entries = [("1.0.0", "https://x/p.json", false)];
        for (project, other) in [
            ("example.com/o/r", "example.com/O/R"),
            ("github.com/o/r/tools/a", "github.com/O/R/Tools/A"),
        ] {
            check_sequence_in(d, host, project, &list(project, 6, &entries)).unwrap();
            missing_list_in(d, host, other, "https://exact.example.com/y.json").unwrap();
            check_sequence_in(d, host, other, &list(other, 1, &entries)).unwrap();
        }
        let state = read_state(d, host).unwrap();
        assert_eq!(state.sequences.len(), 4, "{:?}", state.sequences);
    }

    #[test]
    fn spellings_of_one_repository_collapse_to_the_highest_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let host = "collapse.example.com";
        let mut state = HostState::default();
        state.sequences.insert("github.com/o/r".into(), 5);
        state.sequences.insert("github.com/O/R".into(), 8);
        state.sequences.insert("github.com/o/other".into(), 2);
        write_state(d, host, &state).unwrap();
        let entries = [("1.0.0", "https://x/p.json", false)];
        let err = check_sequence_in(
            d,
            host,
            "github.com/o/r",
            &list("github.com/o/r", 7, &entries),
        )
        .unwrap_err();
        assert!(err.to_string().contains("below the 8"), "{err}");
        check_sequence_in(
            d,
            host,
            "github.com/o/R",
            &list("github.com/o/R", 8, &entries),
        )
        .unwrap();
        let state = read_state(d, host).unwrap();
        assert_eq!(
            state.sequences,
            BTreeMap::from([
                ("github.com/o/R".to_string(), 8),
                ("github.com/o/other".to_string(), 2),
            ])
        );
    }

    #[test]
    fn the_sequence_lock_sits_beside_the_state_it_guards() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("stampers");
        let host = "lock.example.com";
        drop(locked(&d, host).unwrap());
        assert!(
            d.join("lock.example.com.lock").is_file(),
            "processes sharing a state directory must share the lock, so it \
             cannot live under a cache directory they may not share"
        );
    }

    #[test]
    fn vendor_trust_is_a_tool_option() {
        let mut opts = ToolVersionOptions::default();
        assert!(!trusts_vendor(&opts));
        opts.insert_option("trust".into(), toml::Value::String("vendor".into()))
            .unwrap();
        assert!(trusts_vendor(&opts));
    }
}
