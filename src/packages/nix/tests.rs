use super::*;
use base64::{Engine, prelude::BASE64_STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn archive(path: &str, contents: &str) -> Vec<u8> {
    let mut tokens = vec!["nix-archive-1", "("];
    for name in path.split('/') {
        tokens.extend(["type", "directory", "entry", "(", "name", name, "node", "("]);
    }
    tokens.extend(["type", "regular", "contents", contents, ")"]);
    for _ in path.split('/') {
        tokens.extend([")", ")"]);
    }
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

#[test]
fn signed_group_replay_and_private_discovery() -> Result<()> {
    let nar = archive(
        "default.nix",
        r#"{ system, ... }: {
      demo = derivation {
        inherit system; name = "demo"; builder = "/never";
        outputs = [ "out" "dev" ];
      } // { version = "edge"; };
    }"#,
    );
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

    let key = SigningKey::from_bytes(&[23; 32]);
    let client = mise_pkg::nix::Client::new(&format!(
        "fixture:{}",
        BASE64_STANDARD.encode(key.verifying_key().to_bytes())
    ))?;
    let mut cache = BTreeMap::new();
    for (record, path) in group
        .outputs
        .iter()
        .zip(["lib/pkgconfig/demo.pc", "lib/cmake/demo.cmake"])
    {
        let nar = archive(path, "fixture");
        let hash = nar_hash(&nar);
        let size = nar.len();
        let store = &record.store_path;
        let signature = key.sign(format!("1;{store};{hash};{size};").as_bytes());
        let sig = BASE64_STANDARD.encode(signature.to_bytes());
        let url = format!("nar/{}.nar", &hash[7..]);
        let info = format!(
            "StorePath: {store}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: \nSig: fixture:{sig}\n"
        );
        cache.insert(mise_pkg::narinfo_path(store).unwrap(), info.into_bytes());
        cache.insert(url, nar);
    }
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let parent = temp.path().canonicalize()?;
    let tool = parent.join("pa");
    fs::create_dir(&tool)?;
    fs::write(tool.join(".owner"), "tool slot")?;
    assert!(!group_id(&tool, &parent));
    let second = mise_pkg::narinfo_path(&group.outputs[1].store_path).unwrap();
    let failed = materialize(
        &parent,
        &parent.join("store"),
        &group,
        &outputs,
        &client,
        |name| {
            if name == second {
                Ok(&b"bad signature"[..])
            } else {
                Ok(cache[name].as_slice())
            }
        },
    );
    assert!(failed.is_err());
    assert!(
        parent
            .read_dir()?
            .all(|e| !group_id(&e.unwrap().path(), &parent))
    );
    assert_eq!(fs::read_to_string(tool.join(".owner"))?, "tool slot");
    assert!(read(&parent, &group)?.is_none());
    materialize(
        &parent,
        &parent.join("store"),
        &group,
        &outputs,
        &client,
        |name| Ok(cache[name].as_slice()),
    )?;
    let mut env = mise_util::testing::EnvVarGuard::new();
    env.set("MISE_NIX_ROOT", &parent)
        .set("MISE_NIXPKGS_NAR_HASH", &sri)
        .set("MISE_NIXPKGS_NAR", parent.join("absent.nar"));
    // A signed install remains usable without the source archive. Explicit
    // source replay still has to verify the archive independently.
    drop(NixRoot::prepare()?);
    assert!(resolve(&requests, Some(&group), None).is_err());
    let active = environment(&group, &requests)?;
    assert_eq!(active, read(&parent, &group)?.unwrap());
    let mut wrong = requests.clone();
    wrong[0].version = "other".into();
    assert!(environment(&group, &wrong).is_err());
    assert!(read(&parent, &changed)?.is_none());
    let single = changed;
    check_requests(&single, &requests)?;
    assert!(environment(&single, &requests).is_err());
    for field in [
        "source_nar_hash",
        "system",
        "attr",
        "output",
        "version",
        "drv_path",
        "store_path",
    ] {
        let mut data = serde_json::to_value(&group)?;
        data["outputs"][0][field] =
            format!("{}x", data["outputs"][0][field].as_str().unwrap()).into();
        let forged: NixGroup = serde_json::from_value(data)?;
        assert!(environment(&forged, &requests).is_err(), "{field}");
    }
    // Even a receipt copied to the expected filename must match the group.
    fs::copy(
        receipt_path(&parent, &group)?,
        receipt_path(&parent, &single)?,
    )?;
    assert!(
        environment(&single, &requests)
            .unwrap_err()
            .to_string()
            .contains("wrong Nix package receipt")
    );
    let environment = active;
    assert_eq!(environment.pkg_config_dirs.len(), 1);
    assert_eq!(environment.cmake_prefixes.len(), 1);
    assert!(environment.pkg_config_dirs[0].join("demo.pc").is_file());
    assert!(
        environment.cmake_prefixes[0]
            .join("lib/cmake/demo.cmake")
            .is_file()
    );
    let root = environment.pkg_config_dirs[0]
        .strip_prefix(&parent)?
        .components()
        .next()
        .unwrap();
    let root = parent.join(root);
    let marker = root.join(".mise-package");
    let expected = fs::read(&marker)?;
    fs::write(&marker, "foreign")?;
    assert!(
        read(&parent, &group)
            .unwrap_err()
            .to_string()
            .contains("another package group")
    );
    fs::write(&marker, expected)?;
    assert!(read(&parent, &group)?.is_some());
    fs::write(root.join("changed"), "modified")?;
    assert!(super::environment(&group, &requests).is_err());
    for entry in walkdir::WalkDir::new(parent) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}
