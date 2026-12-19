//! A signed shell and setup script for isolated Linux builder tests.
use eyre::Result;
use mise_pkg::nix::Client;
use mise_pkg_nix_build::FlakeClosure;
use std::collections::BTreeMap;
use std::fs;

pub(super) fn inputs(pkg: &FlakeClosure) -> Result<(Client, BTreeMap<String, Vec<u8>>)> {
    inputs_with(pkg, None)
}

pub(super) fn inputs_with(
    pkg: &FlakeClosure,
    extra: Option<(&str, Vec<u8>, &str)>,
) -> Result<(Client, BTreeMap<String, Vec<u8>>)> {
    inputs_for_shell(pkg, extra, &fs::read("/usr/bin/busybox")?)
}

pub(super) fn inputs_for_shell(
    pkg: &FlakeClosure,
    extra: Option<(&str, Vec<u8>, &str)>,
    executable: &[u8],
) -> Result<(Client, BTreeMap<String, Vec<u8>>)> {
    use base64::prelude::*;
    use ed25519_dalek::{Signer, SigningKey};
    use mise_pkg_store::source::nar_from_files;
    use sha2::{Digest, Sha256};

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
    let env = &pkg.derivations[&pkg.drv_path].json["env"];
    let shell = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let stdenv = env["stdenv"].as_str().unwrap();
    let key = SigningKey::from_bytes(&[7; 32]);
    let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
    let client = Client::new(&format!("test:{public}"))?;
    let mut files = BTreeMap::new();
    for (path, nar, refs) in [
        (shell, nar_from_files([("bin/sh", executable, true)])?, ""),
        (
            stdenv,
            nar_from_files([("setup", b"".as_slice(), false)])?,
            shell,
        ),
    ]
    .into_iter()
    .chain(extra)
    {
        let hash = nar_hash(&nar);
        let size = nar.len();
        let sig = key.sign(format!("1;{path};{hash};{size};{refs}").as_bytes());
        let url = format!("nar/{}.nar", &hash[7..]);
        let info = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {}\nSig: test:{}\n",
            refs.trim_start_matches("/nix/store/"),
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        files.insert(url, nar);
        files.insert(mise_pkg::narinfo_path(path).unwrap(), info.into_bytes());
    }
    Ok((client, files))
}
