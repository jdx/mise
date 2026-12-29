//! What mise remembers about each packslip project's signer, the way SSH
//! remembers hosts: the identity that signed the first release it
//! accepted, and the things the specification says a consumer never lets
//! get weaker without a person's say-so. The file lives in the state dir;
//! it is this machine's memory, not something to sync.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jdx_err::{Report, Result, WrapErr, bail, err};
use packslip::forge::{self, Check, Expected, ForgePin, IdentityError};
use serde::{Deserialize, Serialize};

use crate::{dirs, file};

/// Where the pins live.
pub fn pins_file() -> PathBuf {
    dirs::STATE.join("packslip").join("pins.toml")
}

/// The signer a project's releases are accepted from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    /// `sigstore-oidc` or `sigstore-key`.
    pub scheme: String,
    /// A workflow path without its ref, or a key id: see [`signer_of`].
    pub signer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// For a key-signed project, the fingerprint of the whole public key that
    /// signed the last accepted release: the ID in `signer` is only text in
    /// the key line, which a line for any other key can carry. Pins written
    /// before mise recorded it have none: they hold by ID, and gain it from
    /// the next release accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_fingerprint: Option<String>,
    /// `vendor` or `repackager`.
    pub attested_by: String,
    /// Whether every artifact of an accepted release linked provenance.
    #[serde(default)]
    pub provenance: bool,
    /// Whether a bundle with no transparency log entry was ever accepted.
    #[serde(default)]
    pub unlogged: bool,
    /// RFC 3339, when the pin was set.
    pub pinned_at: String,
    /// For a GitHub or GitLab project, the forge's repository ID from the
    /// last accepted release, and the name it was signed under. A rename or a
    /// transfer to another owner keeps the ID, so the pin follows the
    /// repository rather than the name. Pins written before mise recorded it,
    /// or under signer options that skip the forge check, have none: they
    /// hold by name, and gain it from the next release accepted under that
    /// name with a forge check. An owner ID that older pins recorded is still
    /// read, and ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<ForgePin>,
    /// The names the pin was recorded under before it followed a rename to
    /// the one it is under now. A name its repository left is free for
    /// anyone to take, so each stays held to the pin.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub former_names: BTreeSet<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Pins {
    #[serde(default)]
    pins: BTreeMap<String, Pin>,
    /// The highest release-list sequence accepted per project, so a
    /// mirror cannot show an older list than this machine has seen.
    #[serde(default)]
    sequences: BTreeMap<String, u64>,
    /// For a GitHub or GitLab project, the forge identity of the release
    /// list whose sequence is recorded under the same name, so that the
    /// sequence follows the repository through a rename the way a pin does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    list_forges: BTreeMap<String, ForgePin>,
}

/// Whether two forge identities are the same repository, and in a GitHub
/// monorepo the same tool in it: the same forge, repository ID and subpath.
/// A rename changes none of them.
fn same_repository(a: &ForgePin, b: &ForgePin) -> bool {
    fn host(project: &str) -> &str {
        project.split('/').next().unwrap_or_default()
    }
    a.repository_id == b.repository_id
        && host(&a.project) == host(&b.project)
        && packslip::model::repository_subpath(&a.project)
            == packslip::model::repository_subpath(&b.project)
}

impl Pins {
    /// Every forge identity recorded, a pin's or a release list's, with the
    /// name it is recorded under.
    fn forges(&self) -> impl Iterator<Item = (&str, &ForgePin)> {
        let pins = self
            .pins
            .iter()
            .filter_map(|(key, pin)| Some((key.as_str(), pin.forge.as_ref()?)));
        let lists = self
            .list_forges
            .iter()
            .map(|(key, forge)| (key.as_str(), forge));
        pins.chain(lists)
    }

    /// The names whose pins and release-list sequences speak for `project`:
    /// its own, and any other a rename left them under. Another name is the
    /// same repository by its forge ID: the one a verified certificate shows
    /// (`verified`), or, with none, the IDs recorded under `project`'s own
    /// name or for a release last signed as `project`. A name can only be
    /// added, never taken away, so what is found here is held to in full.
    ///
    /// A forge name is the same project in whatever letter case it is
    /// spelled, as the forge resolves it ([`forge::same_project`]), so every
    /// spelling of `project` recorded here is one of its own names.
    fn repository_keys(&self, project: &str, verified: Option<&ForgePin>) -> BTreeSet<String> {
        let mut keys = BTreeSet::from([project.to_string()]);
        keys.extend(
            self.pins
                .keys()
                .chain(self.sequences.keys())
                .chain(self.list_forges.keys())
                .filter(|key| forge::same_project(key, project))
                .cloned(),
        );
        let ids: Vec<&ForgePin> = match verified {
            Some(verified) => vec![verified],
            None => self
                .forges()
                .filter(|(key, forge)| {
                    forge::same_project(key, project)
                        || forge::same_project(&forge.project, project)
                })
                .map(|(_, forge)| forge)
                .collect(),
        };
        for (key, forge) in self.forges() {
            if ids.iter().any(|id| same_repository(id, forge)) {
                keys.insert(key.to_string());
            }
        }
        keys
    }

    /// The names of the pins that speak for `project`, its own first: every
    /// one of [`Self::repository_keys`] that has a pin, one recorded for a
    /// release last signed as `project`, which is how a config that followed
    /// a rename finds the pin the old name set, and one that was recorded
    /// under `project` before it followed a rename, which holds the name to
    /// the repository that left it whatever a certificate shows under it now.
    fn pin_keys(&self, project: &str, verified: Option<&ForgePin>) -> Vec<String> {
        let mut keys = self.repository_keys(project, verified);
        keys.extend(
            self.pins
                .iter()
                .filter(|(_, pin)| {
                    pin.forge
                        .as_ref()
                        .is_some_and(|f| forge::same_project(&f.project, project))
                        || pin
                            .former_names
                            .iter()
                            .any(|name| forge::same_project(name, project))
                })
                .map(|(key, _)| key.clone()),
        );
        let mut keys: Vec<String> = keys
            .into_iter()
            .filter(|key| self.pins.contains_key(key))
            .collect();
        keys.sort_by_key(|key| (key.as_str() != project, !forge::same_project(key, project)));
        keys
    }

    /// The forge identity the pins under `keys` hold: that of the first with
    /// one. A pin set without a forge check has none, and says nothing
    /// against the ID another name recorded for the same repository.
    fn forge_of(&self, keys: &[String]) -> Option<ForgePin> {
        keys.iter().find_map(|key| self.pins[key].forge.clone())
    }

    /// Move what a release list left under `from` to `to`, keeping the
    /// higher sequence, so a pin that follows a rename takes it along.
    fn move_list(&mut self, from: &str, to: &str) {
        if let Some(sequence) = self.sequences.remove(from) {
            let to = self.sequences.entry(to.to_string()).or_default();
            *to = (*to).max(sequence);
        }
        if let Some(forge) = self.list_forges.remove(from) {
            // What the list under the new name recorded is the newer.
            let kept = self.list_forges.remove(to).unwrap_or(forge);
            self.list_forges.insert(to.to_string(), kept);
        }
    }
}

/// Hold the file lock for a read-modify-write of the pins file, so two
/// installs running at once cannot drop each other's pin or sequence.
/// A lock beside the pins file itself, not under the cache directory:
/// every process that shares the state directory must share the lock,
/// whatever its cache directory is.
fn locked(path: &Path) -> Result<fslock::LockFile> {
    if let Some(parent) = path.parent() {
        file::create_dir_all(parent)?;
    }
    let lock_path = path.with_extension("lock");
    let mut lock = fslock::LockFile::open(&lock_path)?;
    if !lock.try_lock()? {
        debug!("waiting for lock on {}", lock_path.display());
        lock.lock()?;
    }
    Ok(lock)
}

fn load(path: &Path) -> Result<Pins> {
    if !path.is_file() {
        return Ok(Pins::default());
    }
    let text = file::read_to_string(path)?;
    toml::from_str(&text).wrap_err_with(|| {
        format!(
            "{} is not valid; it records which signers mise accepts packslips from. Fix or remove it",
            path.display()
        )
    })
}

fn save(path: &Path, pins: &Pins) -> Result<()> {
    if let Some(parent) = path.parent() {
        file::create_dir_all(parent)?;
    }
    file::write_atomic(path, toml::to_string_pretty(pins)?)
}

/// What a verified packslip showed about who signed it.
#[derive(Debug, Clone, Copy)]
pub struct Observed<'a> {
    pub scheme: &'a str,
    pub key_id: &'a str,
    /// The fingerprint of the public key that verified the release, for a
    /// key-signed project: `key_id` is then only the ID its key line carries.
    pub key_fingerprint: Option<&'a str>,
    pub issuer: Option<&'a str>,
    pub attested_by: &'a str,
    pub provenance: bool,
    pub logged: bool,
    /// The forge check the release passed, for a GitHub or GitLab project
    /// verified by repository ID. With it, and a pin that recorded the same
    /// ID, a signer is the pinned one when it is the same workflow of the
    /// same repository under a new name.
    pub forge: Option<&'a Check>,
    /// Signers the tool options name together, as a `workflow` list does for
    /// a project that moved its signing workflow: a person's say-so that a
    /// release may move from one of them to another.
    pub listed: &'a [String],
}

/// The signer a pin records for a key id. For a workflow identity that is
/// the path without its ref, as the specification says: a new tag of the
/// same workflow is the same signer. A key is its id.
///
/// Only a workflow identity has a ref to drop, and it is a URL whose ref
/// comes after the last `@`. Every other keyless identity — an email, a
/// SPIFFE URI — can carry `@` as part of itself, and cutting there would
/// file `alice@example.com` and `alice@example.invalid` under one signer,
/// so the second would pass as a signer already accepted.
pub fn signer_of(scheme: &str, key_id: &str) -> String {
    if scheme == "sigstore-oidc"
        && key_id.starts_with("https://")
        && let Some((path, _ref)) = key_id.rsplit_once('@')
    {
        return path.to_string();
    }
    key_id.to_string()
}

/// Whether the signer of a release that passed `check` is `previous`, a
/// signer mise recorded for the project: the same workflow of the same
/// repository, perhaps under a new name. A release can declare
/// `pin_workflow: false` to be held to its repository alone, but mise records
/// no person's acceptance of that, so it holds every release to the workflow
/// it pinned.
pub fn continues_signer(check: &Check, previous: &str) -> bool {
    check.pins_workflow() && check.continues_signer(previous)
}

/// The forge identity pinned for `project`, if any.
pub fn forge_pin(project: &str) -> Result<Option<ForgePin>> {
    forge_pin_at(&pins_file(), project)
}

pub fn forge_pin_at(path: &Path, project: &str) -> Result<Option<ForgePin>> {
    let pins = load(path)?;
    Ok(pins.forge_of(&pins.pin_keys(project, None)))
}

/// Compare what a release showed with the project's pin, refusing what
/// the specification calls a downgrade. Writes nothing: a release is
/// recorded with [`record`] only once everything else about it has been
/// accepted, so a refused install never leaves a pin behind.
///
/// The pin is the project's own, or one a rename left under another name:
/// the certificate's repository ID finds it, whether the config or the
/// release was the first to use the new name, and it is held to in full.
pub fn check(project: &str, observed: Observed<'_>) -> Result<()> {
    check_at(&pins_file(), project, observed)
}

pub fn check_at(path: &Path, project: &str, observed: Observed<'_>) -> Result<()> {
    let pins = load(path)?;
    let verified = observed.forge.and_then(|check| check.pin.as_ref());
    for key in pins.pin_keys(project, verified) {
        check_against(&pins.pins[&key], &key, project, observed)?;
    }
    Ok(())
}

/// Hold a release to one pin, recorded under `key`, which is `project` or
/// the name a rename left the pin under.
fn check_against(pin: &Pin, key: &str, project: &str, observed: Observed<'_>) -> Result<()> {
    // A pin found under another name holds the release to the repository
    // it recorded, as one found by name does. The pin's repository ID is
    // what shows the release is that repository. Check the certificate's
    // source separately from its signer, which can be a shared workflow;
    // signer continuity is still required below.
    let by_pin = match (&pin.forge, observed.forge) {
        (Some(pinned), Some(check)) => match &check.pin {
            Some(signed) => Some(
                forge::check_source(
                    &Expected::new(project).pinned(Some(pinned)),
                    &signed.project,
                    observed.key_id,
                    observed.issuer,
                    check.source.as_ref(),
                )
                .map_err(|err| forge_refusal(project, key, err))?,
            ),
            None => None,
        },
        _ => None,
    };
    let signer = signer_of(observed.scheme, observed.key_id);
    let mut problems = Vec::new();
    // Only the repository ID the pin itself recorded shows that a signer
    // under another name is the pinned one. A pin that recorded none holds
    // by name: the ID `observed.forge` was checked against is what the forge
    // says the name belongs to today, or what a lockfile recorded, and says
    // nothing about the repository this pin was set for.
    let listed = |signer: &str| observed.listed.iter().any(|listed| listed == signer);
    let same_signer = pin.signer == signer
        || (listed(&pin.signer) && listed(&signer))
        || by_pin
            .as_ref()
            .is_some_and(|check| continues_signer(check, &pin.signer));
    if pin.scheme != observed.scheme || !same_signer {
        problems.push(format!(
            "is signed by {signer} ({}), but {} ({}) signed what mise accepted before",
            observed.scheme, pin.signer, pin.scheme
        ));
    } else if let Some(pinned) = &pin.key_fingerprint
        && observed.key_fingerprint != Some(pinned.as_str())
    {
        // The ID is only text in a key line, so another key can carry it.
        problems.push(format!(
            "is signed by another key that carries the ID {signer} (fingerprint {}), but the key with fingerprint {pinned} signed what mise accepted before",
            observed.key_fingerprint.unwrap_or("unknown")
        ));
    }
    if pin.attested_by == "vendor" && observed.attested_by == "repackager" {
        problems.push(
            "is attested by a repackager, but the vendor's own packslip was accepted before".into(),
        );
    }
    if pin.provenance && !observed.provenance {
        problems.push("drops the build provenance every artifact linked before".into());
    }
    if !problems.is_empty() {
        bail!(
            "packslip:{project}: this release {}{}.\n\nIf the vendor announced the change, run `mise packslip forget {key}` and install again; the next release accepted sets the pin.",
            problems.join(", and "),
            pinned_as(key, project)
        );
    }
    Ok(())
}

/// Where a pin found under another name was recorded, for a refusal.
fn pinned_as(key: &str, project: &str) -> String {
    if forge::same_project(key, project) {
        String::new()
    } else {
        format!(" (mise pinned the repository as packslip:{key}, before it was renamed)")
    }
}

/// A release that is not the repository a pin recorded.
fn forge_refusal(project: &str, key: &str, err: IdentityError) -> Report {
    err!(
        "packslip:{project}: this release is not from the repository mise pinned as packslip:{key}: {err}.\n\n\
         If the vendor announced the change, run `mise packslip forget {key}` and install again."
    )
}

/// Set the project's pin from an accepted release, or strengthen it: what
/// got stronger is remembered, what stayed the same is left alone. Checks
/// again under the lock, since the file may have changed since [`check`].
/// A pin a rename left under another name moves to `project`, with its
/// release list's sequence, so one repository keeps one pin; the name it
/// leaves stays held to it.
pub fn record(project: &str, observed: Observed<'_>) -> Result<Pin> {
    record_at(&pins_file(), project, observed)
}

pub fn record_at(path: &Path, project: &str, observed: Observed<'_>) -> Result<Pin> {
    let _lock = locked(path)?;
    let mut pins = load(path)?;
    let signer = signer_of(observed.scheme, observed.key_id);
    let forge = observed.forge.and_then(|check| check.pin.clone());
    let keys = pins.pin_keys(project, forge.as_ref());
    let Some(first) = keys.first() else {
        let pin = Pin {
            scheme: observed.scheme.to_string(),
            signer,
            issuer: observed.issuer.map(str::to_string),
            key_fingerprint: observed.key_fingerprint.map(str::to_string),
            attested_by: observed.attested_by.to_string(),
            provenance: observed.provenance,
            unlogged: !observed.logged,
            pinned_at: jiff::Timestamp::now().to_string(),
            forge,
            former_names: BTreeSet::new(),
        };
        pins.pins.insert(project.to_string(), pin.clone());
        save(path, &pins)?;
        return Ok(pin);
    };
    for key in &keys {
        check_against(&pins.pins[key], key, project, observed)?;
    }
    let pin = &pins.pins[first];
    let any = |floor: fn(&Pin) -> bool| keys.iter().any(|key| floor(&pins.pins[key]));
    let updated = Pin {
        // The release passed every pin, so its signer is the pinned one, the
        // pinned workflow under the repository's new name, or one the tool
        // options list beside the pinned one: remember it as it is now.
        signer,
        issuer: observed.issuer.map(str::to_string).or(pin.issuer.clone()),
        // Likewise its key: the pinned one, or the one a pin from before
        // mise recorded fingerprints holds to from here on.
        key_fingerprint: observed.key_fingerprint.map(str::to_string),
        attested_by: observed.attested_by.to_string(),
        provenance: observed.provenance || any(|pin| pin.provenance),
        unlogged: !observed.logged || any(|pin| pin.unlogged),
        // Like the floors, from every pin merged: the project's own may
        // have been set without a forge check while another name's has one.
        forge: forge.or_else(|| pins.forge_of(&keys)),
        // The names the pin leaves by moving to `project` stay held to it,
        // with those it left before.
        former_names: keys
            .iter()
            .flat_map(|key| pins.pins[key].former_names.iter().chain([key]))
            .filter(|name| !forge::same_project(name, project))
            .cloned()
            .collect(),
        ..pin.clone()
    };
    let moved: Vec<&String> = keys.iter().filter(|key| key.as_str() != project).collect();
    if !moved.is_empty() || pins.pins.get(project) != Some(&updated) {
        for key in moved {
            pins.pins.remove(key);
            pins.move_list(key, project);
        }
        pins.pins.insert(project.to_string(), updated.clone());
        save(path, &pins)?;
    }
    Ok(updated)
}

/// Refuse a release list whose sequence is below one already accepted for
/// the project, and remember the highest seen. `forge` is the repository a
/// GitHub or GitLab project's list was verified as signed by: a sequence
/// accepted under another name for it counts, and moves to `project`.
pub fn check_sequence(project: &str, sequence: u64, forge: Option<&ForgePin>) -> Result<()> {
    check_sequence_at(&pins_file(), project, sequence, forge)
}

pub fn check_sequence_at(
    path: &Path,
    project: &str,
    sequence: u64,
    forge: Option<&ForgePin>,
) -> Result<()> {
    let _lock = locked(path)?;
    let mut pins = load(path)?;
    let keys = pins.repository_keys(project, forge);
    if let Some((key, last)) = keys
        .iter()
        .filter_map(|key| Some((key, *pins.sequences.get(key)?)))
        .max_by_key(|(_, last)| *last)
        && sequence < last
    {
        bail!(
            "the release list of packslip:{project} has sequence {sequence}, but sequence {last} was already accepted{}; refusing to go back",
            accepted_as(key, project)
        );
    }
    let mut changed = pins.sequences.get(project) != Some(&sequence);
    // Without the repository's ID from the list itself, a sequence found by
    // an ID recorded before still counts, but stays where it is.
    if let Some(forge) = forge {
        for key in keys.iter().filter(|key| key.as_str() != project) {
            changed |= pins.sequences.remove(key).is_some();
            changed |= pins.list_forges.remove(key).is_some();
        }
        changed |= pins.list_forges.get(project) != Some(forge);
        pins.list_forges.insert(project.to_string(), forge.clone());
    }
    if changed {
        pins.sequences.insert(project.to_string(), sequence);
        save(path, &pins)?;
    }
    Ok(())
}

/// Under which name a release list was accepted, for a refusal.
fn accepted_as(key: &str, project: &str) -> String {
    if forge::same_project(key, project) {
        String::new()
    } else {
        format!(" as packslip:{key}, the same repository before it was renamed")
    }
}

/// An absent supplementary list is allowed only before this machine has
/// accepted one for the repository, under this name or another a rename
/// gave it. Its disappearance must not undo signed withdrawals. `forge`
/// is the repository a release was verified as signed by, once one was:
/// without it, only a repository ID recorded under this name links the
/// names.
pub fn check_missing_list(project: &str, forge: Option<&ForgePin>) -> Result<()> {
    check_missing_list_at(&pins_file(), project, forge)
}

pub fn check_missing_list_at(path: &Path, project: &str, forge: Option<&ForgePin>) -> Result<()> {
    let _lock = locked(path)?;
    let pins = load(path)?;
    if let Some(key) = pins
        .repository_keys(project, forge)
        .into_iter()
        .find(|key| pins.sequences.contains_key(key))
    {
        bail!(
            "the signed release list of packslip:{project} disappeared, but one was accepted{}; restore the list or run `mise packslip forget {key}`",
            accepted_as(&key, project)
        );
    }
    Ok(())
}

/// Every pin, by project.
pub fn list() -> Result<BTreeMap<String, Pin>> {
    list_at(&pins_file())
}

pub fn list_at(path: &Path) -> Result<BTreeMap<String, Pin>> {
    Ok(load(path)?.pins)
}

/// Drop a project's pin and sequence, so the next release accepted sets
/// them again. Returns whether there was one.
pub fn forget(project: &str) -> Result<bool> {
    forget_at(&pins_file(), project)
}

pub fn forget_at(path: &Path, project: &str) -> Result<bool> {
    let _lock = locked(path)?;
    let mut pins = load(path)?;
    // What a rename left under another name goes too, or the next install
    // would find it again by the repository's ID.
    let mut keys = pins.repository_keys(project, None);
    keys.extend(pins.pin_keys(project, None));
    let mut had = false;
    for key in &keys {
        had |= pins.pins.remove(key).is_some();
        had |= pins.sequences.remove(key).is_some();
        pins.list_forges.remove(key);
    }
    if had {
        save(path, &pins)?;
    }
    Ok(had)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKFLOW: &str = "https://github.com/o/r/.github/workflows/release.yml";

    fn oidc(tag: &str) -> String {
        format!("{WORKFLOW}@refs/tags/{tag}")
    }

    fn observed<'a>(scheme: &'a str, key_id: &'a str) -> Observed<'a> {
        Observed {
            scheme,
            key_id,
            key_fingerprint: None,
            issuer: Some("https://token.actions.githubusercontent.com"),
            attested_by: "vendor",
            provenance: false,
            logged: true,
            forge: None,
            listed: &[],
        }
    }

    #[test]
    fn an_accepted_list_cannot_disappear_until_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        check_missing_list_at(&path, "github.com/o/r", None).unwrap();
        check_sequence_at(&path, "github.com/o/r", 0, None).unwrap();
        assert!(check_missing_list_at(&path, "github.com/o/r", None).is_err());
        check_missing_list_at(&path, "github.com/o/other", None).unwrap();
        assert!(forget_at(&path, "github.com/o/r").unwrap());
        check_missing_list_at(&path, "github.com/o/r", None).unwrap();
    }

    #[test]
    fn a_new_tag_of_the_same_workflow_is_the_same_signer() {
        assert_eq!(signer_of("sigstore-oidc", &oidc("v1")), WORKFLOW);
        assert_eq!(signer_of("sigstore-key", "5A0A"), "5A0A");
        // Only a workflow identity has a ref to drop. An identity that is
        // itself an email or a URI keeps every character of itself, or two
        // signers sharing a local part would share one pin.
        for identity in [
            "alice@example.com",
            "alice@example.invalid",
            "spiffe://example.com/ns/ci/sa/build@v2",
        ] {
            assert_eq!(signer_of("sigstore-oidc", identity), identity);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let v1 = oidc("v1");
        check_at(&path, "github.com/o/r", observed("sigstore-oidc", &v1)).unwrap();
        assert!(!path.exists(), "a check writes nothing");
        let pin = record_at(&path, "github.com/o/r", observed("sigstore-oidc", &v1)).unwrap();
        assert_eq!(pin.signer, WORKFLOW);
        let v2 = oidc("v2");
        let again = record_at(&path, "github.com/o/r", observed("sigstore-oidc", &v2)).unwrap();
        assert_eq!(again, pin, "nothing changed, nothing rewritten");
        assert!(
            file::read_to_string(&path)
                .unwrap()
                .contains("[pins.\"github.com/o/r\"]")
        );
    }

    #[test]
    fn a_workflow_the_options_list_beside_the_pinned_one_continues_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let project = "github.com/o/r";
        let old = "https://github.com/o/r/.github/workflows/release-plz.yml";
        let old_key = format!("{old}@refs/heads/main");
        let new_key = format!("{WORKFLOW}@refs/heads/main");
        record_at(&path, project, observed("sigstore-oidc", &old_key)).unwrap();

        // Without the list, the move is a signer change.
        let err = check_at(&path, project, observed("sigstore-oidc", &new_key)).unwrap_err();
        assert!(err.to_string().contains("mise packslip forget"), "{err}");

        let listed = [old.to_string(), WORKFLOW.to_string()];
        let moved = Observed {
            listed: &listed,
            ..observed("sigstore-oidc", &new_key)
        };
        check_at(&path, project, moved).unwrap();
        assert_eq!(record_at(&path, project, moved).unwrap().signer, WORKFLOW);

        // A list that names only one of them, the pinned signer or the new
        // one, says nothing about the move.
        let other = "https://github.com/o/r/.github/workflows/other.yml";
        let other_key = format!("{other}@refs/heads/main");
        for listed in [[WORKFLOW.to_string()], [other.to_string()]] {
            let unlisted = Observed {
                listed: &listed,
                ..observed("sigstore-oidc", &other_key)
            };
            assert!(check_at(&path, project, unlisted).is_err(), "{listed:?}");
            assert!(record_at(&path, project, unlisted).is_err(), "{listed:?}");
        }
        assert_eq!(load(&path).unwrap().pins[project].signer, WORKFLOW);
    }

    #[test]
    fn downgrades_are_refused_and_upgrades_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let project = "github.com/o/r";
        let v1 = oidc("v1");
        let strong = Observed {
            provenance: true,
            ..observed("sigstore-oidc", &v1)
        };
        // The first release sets the pin with no provenance; provenance
        // arriving later is remembered as the new floor.
        record_at(&path, project, observed("sigstore-oidc", &v1)).unwrap();
        let pin = record_at(&path, project, strong).unwrap();
        assert!(pin.provenance);

        let other = "https://github.com/o/r/.github/workflows/other.yml@refs/tags/v3";
        let err = record_at(
            &path,
            project,
            Observed {
                provenance: true,
                ..observed("sigstore-oidc", other)
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("signed what mise accepted before"),
            "{err}"
        );
        assert!(err.to_string().contains("mise packslip forget"), "{err}");

        let keyed = Observed {
            provenance: true,
            ..observed("sigstore-key", "5A0A")
        };
        assert!(
            record_at(&path, project, keyed).is_err(),
            "a scheme change is a signer change"
        );

        let dropped = observed("sigstore-oidc", &v1);
        let err = record_at(&path, project, dropped).unwrap_err();
        assert!(
            err.to_string().contains("drops the build provenance"),
            "{err}"
        );

        let repackaged = Observed {
            attested_by: "repackager",
            provenance: true,
            ..observed("sigstore-oidc", &v1)
        };
        let err = record_at(&path, project, repackaged).unwrap_err();
        assert!(err.to_string().contains("repackager"), "{err}");

        assert_eq!(
            load(&path).unwrap().pins[project].signer,
            WORKFLOW,
            "a refused release leaves no mark"
        );

        // Forgetting lets a new signer in, once.
        assert!(forget_at(&path, project).unwrap());
        assert!(!forget_at(&path, project).unwrap());
        record_at(&path, project, keyed).unwrap();
        assert_eq!(load(&path).unwrap().pins[project].scheme, "sigstore-key");
    }

    #[test]
    fn another_key_with_the_pinned_key_id_is_another_signer() {
        use packslip::minisign::{PublicKey, SecretKey, key_id_hex};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let project = "tool.example.com";
        let vendor = SecretKey::from_seed([7; 32]).public_key();
        // Whoever writes a key line chooses the ID in it.
        let copied = PublicKey {
            key_id: vendor.key_id,
            ..SecretKey::from_seed([8; 32]).public_key()
        };
        let id = key_id_hex(&vendor.key_id);
        let (vendor, copied) = (vendor.fingerprint(), copied.fingerprint());
        assert_ne!(vendor, copied);
        let signed_with = |fingerprint| Observed {
            key_fingerprint: fingerprint,
            issuer: None,
            ..observed("sigstore-key", &id)
        };

        let pin = record_at(&path, project, signed_with(Some(&vendor))).unwrap();
        assert_eq!(pin.signer, id);
        assert_eq!(pin.key_fingerprint.as_deref(), Some(vendor.as_str()));
        check_at(&path, project, signed_with(Some(&vendor))).unwrap();
        assert_eq!(
            record_at(&path, project, signed_with(Some(&vendor))).unwrap(),
            pin
        );
        for other in [Some(copied.as_str()), None] {
            let err = check_at(&path, project, signed_with(other)).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("another key that carries the ID"), "{msg}");
            assert!(msg.contains(&vendor), "{msg}");
            assert!(msg.contains("mise packslip forget"), "{msg}");
            assert!(record_at(&path, project, signed_with(other)).is_err());
        }
        assert_eq!(load(&path).unwrap().pins[project], pin);

        // A pin from before mise recorded fingerprints holds by ID, and then
        // to the key of the next release accepted.
        let mut pins = load(&path).unwrap();
        pins.pins.get_mut(project).unwrap().key_fingerprint = None;
        save(&path, &pins).unwrap();
        assert!(
            !file::read_to_string(&path)
                .unwrap()
                .contains("key_fingerprint")
        );
        let other_id = Observed {
            key_id: "0000000000000000",
            ..signed_with(Some(&vendor))
        };
        assert!(check_at(&path, project, other_id).is_err());
        check_at(&path, project, signed_with(Some(&vendor))).unwrap();
        assert_eq!(
            record_at(&path, project, signed_with(Some(&vendor))).unwrap(),
            pin
        );
        assert!(check_at(&path, project, signed_with(Some(&copied))).is_err());
    }

    #[test]
    fn a_repackager_pin_yields_to_the_vendor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let v1 = oidc("v1");
        let repackaged = Observed {
            attested_by: "repackager",
            ..observed("sigstore-oidc", &v1)
        };
        record_at(&path, "p.example.com", repackaged).unwrap();
        let pin = record_at(&path, "p.example.com", observed("sigstore-oidc", &v1)).unwrap();
        assert_eq!(pin.attested_by, "vendor");
    }

    #[test]
    fn sequences_only_go_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        check_sequence_at(&path, "t.example.com", 3, None).unwrap();
        check_sequence_at(&path, "t.example.com", 5, None).unwrap();
        let err = check_sequence_at(&path, "t.example.com", 4, None).unwrap_err();
        assert!(err.to_string().contains("refusing to go back"), "{err}");
        check_sequence_at(&path, "t.example.com", 5, None).unwrap();
        check_sequence_at(&path, "other.example.com", 1, None).unwrap();
        assert!(forget_at(&path, "t.example.com").unwrap());
        check_sequence_at(&path, "t.example.com", 1, None).unwrap();
    }

    #[test]
    fn a_malformed_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        file::write(&path, "not = [toml").unwrap();
        let v1 = oidc("v1");
        let err = record_at(&path, "github.com/o/r", observed("sigstore-oidc", &v1)).unwrap_err();
        assert!(err.to_string().contains("is not valid"), "{err}");
    }

    #[test]
    fn a_pin_written_before_forge_ids_still_reads_and_gains_none_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        file::write(
            &path,
            format!(
                r#"[pins."github.com/o/r"]
scheme = "sigstore-oidc"
signer = "{WORKFLOW}"
issuer = "https://token.actions.githubusercontent.com"
attested_by = "vendor"
provenance = false
unlogged = false
pinned_at = "2026-09-01T00:00:00Z"

[sequences]
"github.com/o/r" = 3
"#
            ),
        )
        .unwrap();
        assert_eq!(forge_pin_at(&path, "github.com/o/r").unwrap(), None);
        let v2 = oidc("v2");
        check_at(&path, "github.com/o/r", observed("sigstore-oidc", &v2)).unwrap();
        let pin = record_at(&path, "github.com/o/r", observed("sigstore-oidc", &v2)).unwrap();
        assert_eq!(pin.forge, None, "nothing to record without a forge check");
        assert_eq!(pin.pinned_at, "2026-09-01T00:00:00Z");
        assert!(
            !file::read_to_string(&path).unwrap().contains("forge"),
            "an unchanged pin is not rewritten"
        );
        assert_eq!(load(&path).unwrap().sequences["github.com/o/r"], 3);
    }

    #[test]
    fn a_forge_pin_round_trips_and_is_found_under_its_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut pins = Pins::default();
        pins.pins.insert(
            "github.com/old/r".into(),
            Pin {
                scheme: "sigstore-oidc".into(),
                signer: "https://github.com/new/r/.github/workflows/release.yml".into(),
                issuer: None,
                key_fingerprint: None,
                attested_by: "vendor".into(),
                provenance: false,
                unlogged: false,
                pinned_at: "2026-09-01T00:00:00Z".into(),
                forge: Some(ForgePin::of("github.com/new/r", "42")),
                former_names: BTreeSet::new(),
            },
        );
        save(&path, &pins).unwrap();
        let text = file::read_to_string(&path).unwrap();
        assert!(text.contains("[pins.\"github.com/old/r\".forge]"), "{text}");
        assert!(text.contains("repository_id = \"42\""), "{text}");
        let pin = ForgePin::of("github.com/new/r", "42");
        assert_eq!(
            forge_pin_at(&path, "github.com/old/r").unwrap().as_ref(),
            Some(&pin)
        );
        // A config that follows the rename keeps what was pinned.
        assert_eq!(
            forge_pin_at(&path, "github.com/new/r").unwrap().as_ref(),
            Some(&pin)
        );
        assert_eq!(forge_pin_at(&path, "github.com/other/r").unwrap(), None);
        // Forgetting the new name forgets the pin found under it.
        assert!(forget_at(&path, "github.com/new/r").unwrap());
        assert_eq!(forge_pin_at(&path, "github.com/old/r").unwrap(), None);
    }

    #[test]
    fn merging_pins_keeps_the_repository_id_another_name_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let (old, new) = ("github.com/o/old", "github.com/o/r");
        // The new name was pinned without a forge check, as under signer
        // options, and then the old name with one.
        let v1 = oidc("v1");
        let unchecked = record_at(&path, new, observed("sigstore-oidc", &v1)).unwrap();
        assert_eq!(unchecked.forge, None);
        let mut pins = load(&path).unwrap();
        pins.pins.insert(
            old.into(),
            Pin {
                forge: Some(repo(new, "42")),
                ..unchecked
            },
        );
        save(&path, &pins).unwrap();
        assert_eq!(forge_pin_at(&path, new).unwrap(), Some(repo(new, "42")));
        // Another release that brings no ID merges the two into one pin,
        // which keeps the ID.
        let pin = record_at(&path, new, observed("sigstore-oidc", &v1)).unwrap();
        assert_eq!(pin.forge, Some(repo(new, "42")));
        assert_eq!(
            list_at(&path).unwrap(),
            BTreeMap::from([(new.to_string(), pin)])
        );
    }

    fn repo(project: &str, id: &str) -> ForgePin {
        ForgePin::of(project, id)
    }

    /// Model a shared workflow's verified certificate source for pin checks.
    fn shared_check(identity: &str, id: &str) -> Check {
        let source =
            packslip::sigstore::SourceRepository::new("https://github.com/o/r").with_id(id);
        forge::check_source(
            &Expected::new("github.com/o/r"),
            "github.com/o/r",
            identity,
            Some("https://token.actions.githubusercontent.com"),
            Some(&source),
        )
        .unwrap()
    }

    #[test]
    fn a_shared_workflow_keeps_its_saved_pin_on_reinstall_and_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let project = "github.com/o/r";
        let workflow = "https://github.com/o/shared/.github/workflows/release.yml";
        let first = format!("{workflow}@refs/tags/v1");
        let check = shared_check(&first, "42");
        let pin = record_at(
            &path,
            project,
            Observed {
                forge: Some(&check),
                ..observed("sigstore-oidc", &first)
            },
        )
        .unwrap();
        let saved = file::read_to_string(&path).unwrap();
        for tag in ["v1", "v2"] {
            let identity = format!("{workflow}@refs/tags/{tag}");
            let check = shared_check(&identity, "42");
            let incoming = Observed {
                forge: Some(&check),
                ..observed("sigstore-oidc", &identity)
            };
            check_at(&path, project, incoming).unwrap();
            assert_eq!(record_at(&path, project, incoming).unwrap(), pin);
            assert_eq!(file::read_to_string(&path).unwrap(), saved);
        }
        assert_eq!(pin.signer, workflow);
        assert_eq!(pin.forge, Some(repo(project, "42")));
    }

    #[test]
    fn a_shared_workflow_pin_still_refuses_changed_signers_and_source_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let project = "github.com/o/r";
        let workflow = "https://github.com/o/shared/.github/workflows/release.yml";
        let first = format!("{workflow}@refs/tags/v1");
        let check = shared_check(&first, "42");
        record_at(
            &path,
            project,
            Observed {
                forge: Some(&check),
                ..observed("sigstore-oidc", &first)
            },
        )
        .unwrap();
        let saved = file::read_to_string(&path).unwrap();
        for (signer, id) in [
            (
                "https://github.com/o/other/.github/workflows/release.yml",
                "42",
            ),
            (
                "https://github.com/o/shared/.github/workflows/other.yml",
                "42",
            ),
            (workflow, "43"),
        ] {
            let identity = format!("{signer}@refs/tags/v2");
            let check = shared_check(&identity, id);
            let incoming = Observed {
                forge: Some(&check),
                ..observed("sigstore-oidc", &identity)
            };
            let err = check_at(&path, project, incoming).unwrap_err().to_string();
            if id == "42" {
                assert!(err.contains(signer) && err.contains(workflow), "{err}");
                assert!(err.contains("signed what mise accepted before"), "{err}");
            } else {
                assert!(err.contains("42") && err.contains("43"), "{err}");
                assert!(err.contains("not from the repository mise pinned"), "{err}");
            }
            assert!(record_at(&path, project, incoming).is_err());
            assert_eq!(file::read_to_string(&path).unwrap(), saved);
        }
    }

    #[test]
    fn a_shared_workflow_pin_requires_source_evidence_and_the_forge_issuer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let project = "github.com/o/r";
        let identity = "https://github.com/o/shared/.github/workflows/release.yml@refs/tags/v1";
        let mut check = shared_check(identity, "42");
        let incoming = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", identity)
        };
        record_at(&path, project, incoming).unwrap();
        let saved = file::read_to_string(&path).unwrap();
        let wrong_issuer = Observed {
            issuer: Some("https://other.example.com"),
            ..incoming
        };
        assert!(check_at(&path, project, wrong_issuer).is_err());
        assert!(record_at(&path, project, wrong_issuer).is_err());
        check.source = None;
        let missing_source = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", identity)
        };
        assert!(check_at(&path, project, missing_source).is_err());
        assert!(record_at(&path, project, missing_source).is_err());
        assert_eq!(file::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn a_release_list_sequence_follows_the_repository_through_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let (old, new) = ("github.com/o/old", "github.com/o/new");
        check_sequence_at(&path, old, 5, Some(&repo(old, "42"))).unwrap();
        // The config follows the rename: an older list signed under the new
        // name is still older.
        let err = check_sequence_at(&path, new, 4, Some(&repo(new, "42"))).unwrap_err();
        assert!(
            err.to_string()
                .contains("sequence 5 was already accepted as packslip:github.com/o/old"),
            "{err}"
        );
        check_sequence_at(&path, new, 6, Some(&repo(new, "42"))).unwrap();
        let pins = load(&path).unwrap();
        assert_eq!(
            pins.sequences,
            BTreeMap::from([(new.to_string(), 6)]),
            "one sequence per repository"
        );
        assert_eq!(pins.list_forges[new], repo(new, "42"));
        // And back again: a config still naming the old one is held to it.
        let err = check_sequence_at(&path, old, 5, Some(&repo(new, "42"))).unwrap_err();
        assert!(err.to_string().contains("refusing to go back"), "{err}");
        // Another repository, or another tool of a monorepo, has its own.
        check_sequence_at(
            &path,
            "github.com/o/other",
            1,
            Some(&repo("github.com/o/other", "43")),
        )
        .unwrap();
        check_sequence_at(
            &path,
            "github.com/o/new/tool",
            1,
            Some(&repo("github.com/o/new/tool", "42")),
        )
        .unwrap();
        check_sequence_at(
            &path,
            "gitlab.com/o/new",
            1,
            Some(&repo("gitlab.com/o/new", "42")),
        )
        .unwrap();
        // Without the list's own forge identity, a sequence found through an
        // ID recorded under the name still counts, and stays where it is.
        let err = check_sequence_at(&path, new, 1, None).unwrap_err();
        assert!(err.to_string().contains("refusing to go back"), "{err}");
        // Forgetting the name it is recorded under, which a refusal gives,
        // lets an older list in.
        assert!(forget_at(&path, new).unwrap());
        check_sequence_at(&path, new, 1, Some(&repo(new, "42"))).unwrap();
    }

    #[test]
    fn a_name_the_pin_moved_away_from_stays_held_to_it() {
        use packslip::sigstore::{GITHUB_ISSUER, SourceRepository};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let (old, new) = ("github.com/o/old", "github.com/o/new");
        // A release of repository `id`, requested and signed as `name`.
        let release = |name: &str, id: &str| {
            let key_id = format!("https://{name}/.github/workflows/release.yml@refs/tags/v1");
            let source = SourceRepository::new(format!("https://{name}")).with_id(id);
            let check = forge::check(
                &Expected::new(name),
                name,
                &key_id,
                Some(GITHUB_ISSUER),
                Some(&source),
            )
            .unwrap();
            (key_id, check)
        };
        let (key_id, check) = release(old, "42");
        let first = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", &key_id)
        };
        record_at(&path, old, first).unwrap();
        // Another config already names the repository as it is called now:
        // the pin moves, and remembers the name it leaves.
        let (key_id, check) = release(new, "42");
        let followed = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", &key_id)
        };
        let pin = record_at(&path, new, followed).unwrap();
        let pins = list_at(&path).unwrap();
        assert_eq!(pins.keys().collect::<Vec<_>>(), [new]);
        assert_eq!(pins[new], pin);
        assert_eq!(pin.former_names, BTreeSet::from([old.to_string()]));
        assert!(
            file::read_to_string(&path)
                .unwrap()
                .contains(r#"former_names = ["github.com/o/old"]"#)
        );
        // The old name is still pinned to the repository it was set for...
        assert_eq!(forge_pin_at(&path, old).unwrap(), Some(repo(new, "42")));
        // ...so another repository that takes it is not a first install.
        let (key_id, check) = release(old, "99");
        let taken = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", &key_id)
        };
        let err = check_at(&path, old, taken).unwrap_err();
        assert!(
            err.to_string()
                .contains("is not from the repository mise pinned as packslip:github.com/o/new"),
            "{err}"
        );
        assert!(record_at(&path, old, taken).is_err());
        assert_eq!(
            list_at(&path).unwrap().keys().collect::<Vec<_>>(),
            [new],
            "a refusal moves nothing"
        );
        // Nor is a release under the old name checked by name alone.
        assert!(check_at(&path, old, observed("sigstore-oidc", &key_id)).is_err());
        // The repository's own release under the old name still passes,
        // and the pin moving back keeps the other name held.
        check_at(&path, old, first).unwrap();
        let back = record_at(&path, old, first).unwrap();
        assert_eq!(back.former_names, BTreeSet::from([new.to_string()]));
        assert_eq!(list_at(&path).unwrap().keys().collect::<Vec<_>>(), [old]);
        // Forgetting either name forgets the pin found by it, and is the
        // explicit way to accept the new holder.
        assert!(forget_at(&path, new).unwrap());
        assert!(list_at(&path).unwrap().is_empty());
        let pin = record_at(&path, old, taken).unwrap();
        assert_eq!(pin.forge, Some(repo(old, "99")));
        assert!(pin.former_names.is_empty());
    }

    #[test]
    fn a_forge_name_in_another_letter_case_is_held_to_the_same_pin() {
        use packslip::sigstore::{GITHUB_ISSUER, SourceRepository};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let (name, other_case) = ("github.com/o/r", "github.com/O/R");
        let release = |id: &str| {
            let key_id = oidc("v1");
            let source = SourceRepository::new(format!("https://{name}")).with_id(id);
            let check = forge::check(
                &Expected::new(name),
                name,
                &key_id,
                Some(GITHUB_ISSUER),
                Some(&source),
            )
            .unwrap();
            (key_id, check)
        };
        let (key_id, check) = release("42");
        let first = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", &key_id)
        };
        record_at(&path, name, first).unwrap();
        check_sequence_at(&path, name, 5, None).unwrap();
        assert_eq!(
            forge_pin_at(&path, other_case).unwrap(),
            Some(repo(name, "42"))
        );
        // A repository re-created under the name is refused in any spelling.
        let (key_id, check) = release("99");
        let taken = Observed {
            forge: Some(&check),
            ..observed("sigstore-oidc", &key_id)
        };
        assert!(check_at(&path, other_case, taken).is_err());
        assert!(record_at(&path, other_case, taken).is_err());
        assert!(check_sequence_at(&path, other_case, 4, None).is_err());
        assert!(check_missing_list_at(&path, other_case, None).is_err());
        // The same repository under the other spelling keeps one pin.
        let pin = record_at(&path, other_case, first).unwrap();
        assert!(pin.former_names.is_empty());
        assert_eq!(
            list_at(&path).unwrap().keys().collect::<Vec<_>>(),
            [other_case]
        );
        assert!(check_at(&path, name, taken).is_err());
        // Forgetting either spelling forgets the pin and the sequence.
        assert!(forget_at(&path, name).unwrap());
        assert!(list_at(&path).unwrap().is_empty());
        check_sequence_at(&path, other_case, 1, None).unwrap();
        // A monorepo subpath, and a name on any other host, compare exactly.
        for (recorded, other) in [
            ("github.com/o/r/tool", "github.com/o/r/Tool"),
            ("t.example.com/tool", "t.example.com/Tool"),
        ] {
            check_sequence_at(&path, recorded, 5, None).unwrap();
            check_sequence_at(&path, other, 1, None).unwrap();
        }
    }

    #[test]
    fn an_owner_id_an_older_pin_recorded_is_read_and_ignored() {
        // mise 2026.9 recorded the repository's owner ID too. Such a pin still
        // reads, and a release of the same repository under another owner,
        // which is what a transfer looks like, is the same repository.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        file::write(
            &path,
            format!(
                r#"[pins."github.com/o/r"]
scheme = "sigstore-oidc"
signer = "{WORKFLOW}"
attested_by = "vendor"
pinned_at = "2026-09-01T00:00:00Z"

[pins."github.com/o/r".forge]
project = "github.com/o/r"
repository_id = "42"
owner_id = "7"

[list_forges."github.com/o/r"]
project = "github.com/o/r"
repository_id = "42"
owner_id = "7"

[sequences]
"github.com/o/r" = 1
"#
            ),
        )
        .unwrap();
        assert_eq!(
            forge_pin_at(&path, "github.com/o/r").unwrap(),
            Some(repo("github.com/o/r", "42"))
        );
        let moved = repo("github.com/acme/r", "42");
        check_sequence_at(&path, "github.com/acme/r", 2, Some(&moved)).unwrap();
        let pins = load(&path).unwrap();
        assert_eq!(
            pins.list_forges.keys().collect::<Vec<_>>(),
            ["github.com/acme/r"]
        );
        assert_eq!(pins.sequences["github.com/acme/r"], 2);
        assert!(
            !file::read_to_string(&path).unwrap().contains("owner_id"),
            "a pin rewritten for another reason drops the owner ID"
        );
    }

    #[test]
    fn a_release_list_accepted_under_another_name_cannot_disappear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let (old, new) = ("github.com/o/old", "github.com/o/new");
        check_sequence_at(&path, old, 0, Some(&repo(old, "42"))).unwrap();
        // Nothing under the new name says it is the old repository until a
        // release shows its ID...
        check_missing_list_at(&path, new, None).unwrap();
        let err = check_missing_list_at(&path, new, Some(&repo(new, "42"))).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("one was accepted as packslip:github.com/o/old"),
            "{msg}"
        );
        assert!(
            msg.contains("mise packslip forget github.com/o/old"),
            "{msg}"
        );
        check_missing_list_at(&path, new, Some(&repo(new, "43"))).unwrap();
        assert!(check_missing_list_at(&path, old, None).is_err());
        // ...or a pin records a release signed under it.
        let mut pins = load(&path).unwrap();
        pins.pins.insert(
            old.into(),
            Pin {
                scheme: "sigstore-oidc".into(),
                signer: WORKFLOW.into(),
                issuer: None,
                key_fingerprint: None,
                attested_by: "vendor".into(),
                provenance: false,
                unlogged: false,
                pinned_at: "2026-09-01T00:00:00Z".into(),
                forge: Some(repo(new, "42")),
                former_names: BTreeSet::new(),
            },
        );
        pins.list_forges.clear();
        save(&path, &pins).unwrap();
        assert!(check_missing_list_at(&path, new, None).is_err());
    }
}
