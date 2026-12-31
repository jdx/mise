use super::publication::{
    journal_path, materialize, pending_journal, pending_name, recover_group, reserve_group,
    same_name,
};
use super::*;
use crate::{backend::nix_backend::gc, lock_file::LockFile};
use base64::{Engine, prelude::BASE64_STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use jdix_lib::nix::{
    Client, Object,
    gc::{Entry, Inventory, Reason, Registry, RootKind},
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

mod recovery;

// Entries are in NAR order, one file per top-level name.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tokens = vec!["nix-archive-1", "(", "type", "directory"];
    for &(path, contents) in files {
        for (i, name) in path.split('/').enumerate() {
            if i > 0 {
                tokens.extend(["type", "directory"]);
            }
            tokens.extend(["entry", "(", "name", name, "node", "("]);
        }
        tokens.extend(["type", "regular", "contents", contents]);
        for _ in path.split('/') {
            tokens.extend([")", ")"]);
        }
    }
    tokens.push(")");
    let mut bytes = Vec::new();
    for token in tokens {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    bytes
}

fn nar_hash(nar: &[u8]) -> String {
    let hash = Sha256::digest(nar);
    let alphabet = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut encoded = String::from("sha256:");
    for digit in (0..52).rev() {
        let mut value = 0;
        for bit in (digit * 5..digit * 5 + 5).rev() {
            let byte = hash.get(bit / 8).copied().unwrap_or(0);
            value = (value << 1) | ((byte >> (bit % 8)) & 1);
        }
        encoded.push(alphabet[value as usize] as char);
    }
    encoded
}

// Recreate the journal that existed immediately before receipt publication.
// The permanent GC record alone deliberately cannot authorize cleanup.
fn interrupted(root: &Path, journal: &Path) -> Result<()> {
    let mut record: serde_json::Value =
        serde_json::from_reader(File::open(root.join(gc::RECORD))?)?;
    assert!(record.get("group").is_none());
    let meta = root.symlink_metadata()?;
    record["group"] = serde_json::json!({
        "journal": journal,
        // Btrfs and ZFS have another one after a restart, so it must not matter.
        "device": meta.dev() + 1,
        "inode": meta.ino(),
        "state": "Registered",
    });
    let mut pending = tempfile::NamedTempFile::new_in(journal.parent().unwrap())?;
    serde_json::to_writer(&mut pending, &record)?;
    gc::publish_new(pending, journal)?;
    Ok(())
}

struct SignedGroup {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    nar: Vec<u8>,
    group: NixGroup,
    single: NixGroup,
    requests: [PackageRequest; 1],
    outputs: Vec<Output>,
    sri: String,
    client: Client,
    cache: BTreeMap<String, Vec<u8>>,
}

impl SignedGroup {
    fn new() -> Result<Self> {
        let nar = archive(&[(
            "default.nix",
            r#"{ system, ... }: {
      demo = derivation {
        inherit system; name = "demo"; builder = "/never";
        outputs = [ "out" "dev" ];
      } // { version = "edge"; };
    }"#,
        )]);
        let sri = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&nar)));
        let source = LargeSource::verify(&nar, &sri)?;
        let requests = [PackageRequest {
            name: "demo".into(),
            version: "edge".into(),
            outputs: vec![],
        }];
        let (group, _) = select(&source, &requests, None)?;
        let (_, outputs) = select(&source, &requests, Some(&group))?;
        let mut changed = group.clone();
        changed.outputs.push(group.outputs[0].clone());
        changed.outputs.last_mut().unwrap().attr = "extra".into();
        assert!(select(&source, &requests, Some(&changed)).is_err());
        changed.outputs.pop();
        changed.outputs.reverse();
        assert!(select(&source, &requests, Some(&changed)).is_err());
        changed.outputs.pop();
        assert!(select(&source, &requests, Some(&changed)).is_err());
        let (client, cache) = signed_cache(&group)?;
        Ok(Self {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            nar,
            group,
            single: changed,
            requests,
            outputs,
            sri,
            client,
            cache,
        })
    }

    fn install(&self, parent: &Path) -> Result<()> {
        materialize(
            parent,
            &parent.join("store"),
            &self.group,
            &self.outputs,
            &self.client,
            |name| Ok(self.cache[name].as_slice()),
        )
    }

    fn check_bad_signature(&self, parent: &Path) -> Result<()> {
        let tool = parent.join("pa");
        fs::create_dir(&tool)?;
        fs::write(tool.join(".owner"), "tool slot")?;
        assert!(!group_id(&tool, parent));
        let second = jdix_lib::narinfo_path(&self.group.outputs[1].store_path).unwrap();
        let failed = materialize(
            parent,
            &parent.join("store"),
            &self.group,
            &self.outputs,
            &self.client,
            |name| {
                if name == second {
                    Ok(&b"bad signature"[..])
                } else {
                    Ok(self.cache[name].as_slice())
                }
            },
        );
        assert!(failed.is_err());
        assert!(
            parent
                .read_dir()?
                .all(|e| !group_id(&e.unwrap().path(), parent))
        );
        assert_eq!(fs::read_to_string(tool.join(".owner"))?, "tool slot");
        assert!(read(parent, &self.group)?.is_none());
        Ok(())
    }

    fn objects(&self) -> Result<Vec<Object>> {
        self.outputs
            .iter()
            .map(|output| {
                Ok(output
                    .resolve(&self.client, |key| Ok(self.cache[key].as_slice()))?
                    .remove(0))
            })
            .collect()
    }

    fn check_warm_replay(
        &self,
        parent: &Path,
        registry: &Registry,
        inventory: &Inventory<'_>,
    ) -> Result<()> {
        // Both the dev and out roots must survive once the install guards drop.
        let plan = registry.plan(inventory, 1, 0)?;
        assert_eq!(plan.objects.len(), 2);
        for decision in plan.objects {
            assert!(decision.reasons.iter().any(|r| {
                matches!(r, Reason::Root(root)
                    if root.kind == RootKind::Receipt
                    && root.store_path == decision.object.store_path)
            }));
        }
        materialize(
            parent,
            &parent.join("store"),
            &self.group,
            &self.outputs,
            &self.client,
            |_| -> io::Result<&[u8]> { panic!("warm group must not fetch") },
        )
    }
}

fn signed_cache(group: &NixGroup) -> Result<(Client, BTreeMap<String, Vec<u8>>)> {
    let key = SigningKey::from_bytes(&[23; 32]);
    let client = Client::new(&format!(
        "fixture:{}",
        BASE64_STANDARD.encode(key.verifying_key().to_bytes())
    ))?;
    let mut cache = BTreeMap::new();
    let dev = archive(&[
        ("include/zlib.h", "#define ZLIB_VERSION \"1.4\"\n"),
        ("share/pkgconfig/demo.pc", "fixture"),
    ]);
    let out = archive(&[("lib/libz.a", "fixture")]);
    for (record, nar) in group.outputs.iter().zip([dev, out]) {
        let hash = nar_hash(&nar);
        let size = nar.len();
        let store = &record.store_path;
        let signature = key.sign(format!("1;{store};{hash};{size};").as_bytes());
        let sig = BASE64_STANDARD.encode(signature.to_bytes());
        let url = format!("nar/{}.nar", &hash[7..]);
        let info = format!(
            "StorePath: {store}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: \nSig: fixture:{sig}\n"
        );
        cache.insert(jdix_lib::narinfo_path(store).unwrap(), info.into_bytes());
        cache.insert(url, nar);
    }
    Ok((client, cache))
}

// Store paths are relocated in place, so the prefix must be no longer than the
// path it replaces. The default macOS TMPDIR under /var/folders is too long.
fn private_directory() -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?)
}

fn allow_cleanup(parent: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(parent) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

// Keep the signed inputs, store and environment private to each phase.
// nextest runs separate processes. Serialize environment changes in libtest too.
fn with_group(
    check: impl FnOnce(&SignedGroup, &Path, &Registry, &Inventory<'_>) -> Result<()>,
) -> Result<()> {
    let fixture = SignedGroup::new()?;
    let temp = private_directory()?;
    let parent = temp.path().canonicalize()?;
    fixture.install(&parent)?;
    let objects = fixture.objects()?;
    let entries = objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: None,
        })
        .collect::<Vec<_>>();
    let inventory = Inventory {
        entries: &entries,
        roots: &[],
        complete: true,
    };
    let registry = Registry::open(&parent.join("store"))?;
    check(&fixture, &parent, &registry, &inventory)?;
    allow_cleanup(&parent)
}

fn with_environment(
    check: impl FnOnce(&SignedGroup, &Path, &Registry, &Inventory<'_>) -> Result<()>,
) -> Result<()> {
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
    with_group(|fixture, parent, registry, inventory| {
        let _lock = ENV.lock().unwrap();
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("MISE_NIX_ROOT", parent)
            .set("MISE_NIXPKGS_NAR_HASH", &fixture.sri)
            .set("MISE_NIXPKGS_NAR", parent.join("absent.nar"));
        check(fixture, parent, registry, inventory)
    })
}

#[test]
fn signed_group_refuses_bad_signature_before_publication() -> Result<()> {
    let temp = private_directory()?;
    let parent = temp.path().canonicalize()?;
    SignedGroup::new()?.check_bad_signature(&parent)?;
    allow_cleanup(&parent)
}

#[test]
fn signed_group_warm_replay_preserves_both_receipts() -> Result<()> {
    with_group(SignedGroup::check_warm_replay)
}

#[cfg(target_os = "linux")]
#[test]
fn develop_rechecks_the_original_store_beside_a_valid_relocation() -> Result<()> {
    with_environment(|fixture, parent, _, _| {
        let libraries =
            |client: &Client| develop(parent, &fixture.group, &fixture.requests, client);
        assert!(libraries(&Client::default()).is_err());
        drop(libraries(&fixture.client)?);
        let name = fixture.group.outputs[0]
            .store_path
            .strip_prefix("/nix/store/")
            .unwrap();
        let file = parent.join("store").join(name).join("include/zlib.h");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        fs::write(&file, b"tampered")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444))?;
        assert!(read(parent, &fixture.group)?.is_some());
        assert!(libraries(&fixture.client).is_err());
        Ok(())
    })
}

#[test]
fn private_discovery_checks_every_output_and_task_paths() -> Result<()> {
    with_environment(|fixture, parent, _, _| fixture.check_discovery(parent).map(drop))
}

#[test]
fn damaged_group_preserves_evidence_and_repairs_in_a_fresh_prefix() -> Result<()> {
    with_environment(|fixture, parent, registry, inventory| {
        let active = environment(&fixture.group, &fixture.requests)?;
        fixture.check_damaged_group(parent, &active, registry, inventory)
    })
}

#[test]
fn missing_package_file_needs_a_fresh_prefix() -> Result<()> {
    with_environment(|fixture, parent, _, _| {
        let active = environment(&fixture.group, &fixture.requests)?;
        let pc = active.pkg_config_dirs[0].join("demo.pc");
        fs::set_permissions(pc.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
        fs::remove_file(&pc)?;
        assert!(environment(&fixture.group, &fixture.requests).is_err());
        fixture.install(parent)?;
        let repaired = environment(&fixture.group, &fixture.requests)?;
        assert_ne!(active.pkg_config_dirs, repaired.pkg_config_dirs);
        Ok(())
    })
}

#[test]
fn lost_marker_never_authorizes_removal() -> Result<()> {
    with_environment(|fixture, parent, _, _| fixture.check_lost_prefix(parent))
}

#[test]
fn missing_published_directory_can_be_repaired() -> Result<()> {
    with_environment(|fixture, parent, _, _| {
        let path = receipt_path(parent, &fixture.group)?;
        let old: Receipt = serde_json::from_reader(File::open(&path)?)?;
        let journal = journal_path(&path, &old.root)?;
        interrupted(&old.root, &journal)?;
        file::remove_all(&old.root)?;
        assert!(environment(&fixture.group, &fixture.requests).is_err());
        fixture.install(parent)?;
        assert!(!journal.exists());
        assert!(environment(&fixture.group, &fixture.requests).is_ok());
        let new: Receipt = serde_json::from_reader(File::open(path)?)?;
        assert!(!same_name(&old.root, &new.root));
        Ok(())
    })
}

#[test]
fn repair_excludes_the_prior_short_name_even_if_case_differs() -> Result<()> {
    let parent = private_directory()?;
    let old = parent.path().join("pAbC");
    let mut names = ["pAbC", "pabc", "pXYZ"].into_iter();
    let new = reserve_group(Some(&old), || {
        tempfile::Builder::new()
            .prefix(names.next().unwrap())
            .rand_bytes(0)
            .tempdir_in(parent.path())
    })?;
    assert_eq!(new.path(), parent.path().join("pXYZ"));
    assert!(!old.exists());
    Ok(())
}

#[test]
fn foreign_receipts_are_not_overwritten() -> Result<()> {
    with_group(|fixture, parent, _, _| fixture.check_foreign_receipts(parent))
}

impl SignedGroup {
    fn check_discovery(&self, parent: &Path) -> Result<PackageEnvironment> {
        // A signed install remains usable without the source archive. Explicit
        // source replay still has to verify the archive independently.
        drop(NixRoot::prepare()?);
        assert!(select_from_source(&self.requests, Some(&self.group), None).is_err());
        let active = environment(&self.group, &self.requests)?;
        assert_eq!(active, read(parent, &self.group)?.unwrap());
        let mut wrong = self.requests.clone();
        wrong[0].version = "other".into();
        assert!(environment(&self.group, &wrong).is_err());
        assert!(read(parent, &self.single)?.is_none());
        check_requests(&self.single, &self.requests)?;
        assert!(environment(&self.single, &self.requests).is_err());
        for field in [
            "source_nar_hash",
            "system",
            "attr",
            "output",
            "version",
            "drv_path",
            "store_path",
        ] {
            let mut data = serde_json::to_value(&self.group)?;
            data["outputs"][0][field] =
                format!("{}x", data["outputs"][0][field].as_str().unwrap()).into();
            let forged: NixGroup = serde_json::from_value(data)?;
            assert!(environment(&forged, &self.requests).is_err(), "{field}");
        }
        // Even a receipt copied to the expected filename must match the group.
        fs::copy(
            receipt_path(parent, &self.group)?,
            receipt_path(parent, &self.single)?,
        )?;
        assert!(
            environment(&self.single, &self.requests)
                .unwrap_err()
                .to_string()
                .contains("wrong Nix package receipt")
        );

        assert_eq!(active.pkg_config_dirs.len(), 1);
        assert!(active.pkg_config_dirs[0].join("demo.pc").is_file());
        check_task_cmake(&active)?;
        Ok(active)
    }

    fn check_damaged_group(
        &self,
        parent: &Path,
        environment: &PackageEnvironment,
        registry: &Registry,
        inventory: &Inventory<'_>,
    ) -> Result<()> {
        let root = environment.pkg_config_dirs[0]
            .strip_prefix(parent)?
            .components()
            .next()
            .unwrap();
        let root = parent.join(root);
        let marker = root.join(".mise-package");
        let expected = fs::read(&marker)?;
        let metadata = receipt_path(parent, &self.group)?;
        let original = fs::read(&metadata)?;
        let saved: serde_json::Value = serde_json::from_slice(&original)?;
        assert!(saved.get("cmake_prefixes").is_none());
        assert!(saved.get("pkg_config_dirs").is_none());
        let index = root.join(OBJECTS);
        let objects = fs::read(&index)?;
        fs::write(&index, "[[\"/tmp\"]]")?;
        assert!(collection_receipt(parent, &metadata, None).is_err());
        assert!(super::environment(&self.group, &self.requests).is_err());
        fs::write(index, objects)?;
        assert_eq!(
            super::environment(&self.group, &self.requests)?,
            *environment
        );
        fs::write(&marker, "foreign")?;
        assert!(self.install(parent).is_err());
        assert_eq!(original, fs::read(&metadata)?);
        assert!(
            read(parent, &self.group)
                .unwrap_err()
                .to_string()
                .contains("another package group")
        );
        fs::write(&marker, expected)?;
        assert!(read(parent, &self.group)?.is_some());
        fs::write(root.join("changed"), "modified")?;
        assert!(super::environment(&self.group, &self.requests).is_err());
        assert!(!installed(&self.group)?);
        // A failed replacement keeps both the old receipt and the old prefix.
        assert!(
            materialize(
                parent,
                &parent.join("store"),
                &self.group,
                &self.outputs,
                &self.client,
                |_| Ok(&b"bad signature"[..]),
            )
            .is_err()
        );
        assert_eq!(original, fs::read(&metadata)?);
        assert!(root.join("changed").is_file());
        self.install(parent)?;
        assert!(
            registry
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|d| !d.is_candidate())
        );
        assert!(root.join(gc::RECORD).is_file());
        let repaired = super::environment(&self.group, &self.requests)?;
        assert_ne!(repaired.pkg_config_dirs, environment.pkg_config_dirs);
        assert!(root.join("changed").is_file());
        Ok(())
    }

    fn check_lost_prefix(&self, parent: &Path) -> Result<()> {
        let metadata = receipt_path(parent, &self.group)?;
        let receipt: Receipt = serde_json::from_slice(&fs::read(&metadata)?)?;
        // A missing marker allows a fresh installation, but never authorizes
        // reusing or deleting the old directory. A dangling symlink is foreign.
        let lost = receipt.root.join(".mise-package");
        fs::remove_file(&lost)?;
        std::os::unix::fs::symlink("missing", &lost)?;
        assert!(self.install(parent).is_err());
        assert!(lost.is_symlink());
        fs::remove_file(&lost)?;
        assert!(!installed(&self.group)?);
        assert!(super::environment(&self.group, &self.requests).is_err());
        let journal = journal_path(&metadata, &receipt.root)?;
        interrupted(&receipt.root, &journal)?;
        self.install(parent)?;
        assert!(!journal.exists());
        assert!(receipt.root.join(gc::RECORD).is_file());
        let fresh: Receipt = serde_json::from_slice(&fs::read(&metadata)?)?;
        assert_ne!(fresh.root, receipt.root);
        assert!(receipt.root.is_dir());
        assert!(!lost.exists());
        assert!(super::environment(&self.group, &self.requests).is_ok());
        Ok(())
    }

    fn check_foreign_receipts(&self, parent: &Path) -> Result<()> {
        let metadata = receipt_path(parent, &self.group)?;
        // Never follow or replace a receipt symlink, malformed JSON or a
        // receipt for another group, even when a replacement could be fetched.
        let backup = parent.join("backup");
        fs::rename(&metadata, &backup)?;
        std::os::unix::fs::symlink(&backup, &metadata)?;
        assert!(self.install(parent).is_err());
        assert!(metadata.is_symlink());
        fs::remove_file(&metadata)?;
        fs::write(&metadata, "broken")?;
        fs::set_permissions(&metadata, fs::Permissions::from_mode(0o600))?;
        assert!(self.install(parent).is_err());
        assert_eq!(fs::read_to_string(&metadata)?, "broken");
        let mut foreign: Receipt = serde_json::from_slice(&fs::read(&backup)?)?;
        foreign.group = self.single.clone();
        fs::write(&metadata, serde_json::to_vec(&foreign)?)?;
        assert!(self.install(parent).is_err());
        assert_eq!(fs::read(&metadata)?, serde_json::to_vec(&foreign)?);
        Ok(())
    }
}

fn check_task_cmake(package: &PackageEnvironment) -> Result<()> {
    use crate::env_diff::EnvMap;
    use crate::packages::activation::paths_for_child;
    let [dev, out] = package.cmake_prefixes.as_slice() else {
        jdx_err::bail!("expected only the selected dev and out prefixes");
    };
    assert!(dev.join("include/zlib.h").is_file());
    assert!(out.join("lib/libz.a").is_file());
    let mut task = EnvMap::from([("CMAKE_PREFIX_PATH".into(), "/caller".into())]);
    let mut remove = BTreeSet::new();
    let paths = paths_for_child(Some(package), &mut task, &mut remove)?;
    assert_eq!(
        paths["CMAKE_PREFIX_PATH"],
        format!("{}:{}:/caller", dev.display(), out.display())
    );
    assert_eq!(paths.len(), 3);
    assert!(paths.contains_key("PKG_CONFIG_PATH"));
    assert_eq!(paths["PKG_CONFIG_LIBDIR"], paths["PKG_CONFIG_PATH"]);
    assert!(paths_for_child(None, &mut task, &mut remove)?.is_empty());
    assert_eq!(task["CMAKE_PREFIX_PATH"], "/caller");

    // Configure only. FindZLIB must discover the split synthetic outputs
    // through the same child environment as a task, without a config file.
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.15)
project(check NONE)
set(CMAKE_FIND_USE_SYSTEM_ENVIRONMENT_PATH FALSE)
set(CMAKE_FIND_USE_CMAKE_SYSTEM_PATH FALSE)
find_package(ZLIB REQUIRED)
if(NOT ZLIB_INCLUDE_DIR STREQUAL "$ENV{EXPECTED_DEV}/include" OR
   NOT ZLIB_LIBRARY_RELEASE STREQUAL "$ENV{EXPECTED_OUT}/lib/libz.a")
  message(FATAL_ERROR "Selected a library outside the task group")
endif()
"#,
    )?;
    let result = std::process::Command::new("cmake")
        .current_dir(dir.path())
        .args(["-S", ".", "-B", "build"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("CMAKE_PREFIX_PATH", &paths["CMAKE_PREFIX_PATH"])
        .env("EXPECTED_DEV", dev)
        .env("EXPECTED_OUT", out)
        .output();
    let result = match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    ensure!(
        result.status.success(),
        "CMake failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
fn discovery_rechecks_selected_outputs_and_rejects_escaping_links() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let selected = root.join("0/app");
    let dependency = root.join("0/dependency");
    fs::create_dir_all(&selected)?;
    fs::create_dir_all(dependency.join("lib/pkgconfig"))?;
    let objects = vec![vec![&selected, &dependency]];
    fs::write(root.join(OBJECTS), serde_json::to_vec(&objects)?)?;
    let initial = discover(&root, 1)?;
    assert!(initial.cmake_prefixes.is_empty() && initial.pkg_config_dirs.is_empty());
    std::os::unix::fs::symlink(dependency.join("lib"), selected.join("lib"))?;
    let linked = discover(&root, 1)?;
    assert_eq!(linked.cmake_prefixes, std::slice::from_ref(&selected));
    assert_eq!(linked.pkg_config_dirs, [dependency.join("lib/pkgconfig")]);
    std::os::unix::fs::symlink(dir.path().parent().unwrap(), selected.join("include"))?;
    assert!(discover(&root, 1).is_err());
    Ok(())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn install_shell_group(
    parent: &Path,
) -> Result<(crate::packages::NativeLock, String, Client)> {
    let fixture = SignedGroup::new()?;
    fs::write(parent.join("source.nar"), &fixture.nar)?;
    fixture.install(parent)?;
    Ok((
        crate::packages::NativeLock {
            roots: [("nix:demo".into(), "edge".into())].into(),
            group: crate::packages::Group::Nix(fixture.group),
        },
        fixture.sri,
        fixture.client,
    ))
}
