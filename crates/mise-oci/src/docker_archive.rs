//! Load an OCI image layout into the docker daemon via `docker load`.
//!
//! Docker can't consume an OCI layout directory directly (that's why skopeo
//! was previously required for `mise oci run --engine docker`). It can,
//! however, load a docker-archive tarball from stdin. This module converts
//! the layout on the fly — config + decompressed layers + `manifest.json` —
//! and streams it straight into `docker load` without materializing the
//! archive on disk.
//!
//! Layers are decompressed because the docker-archive format stores plain
//! tars: the daemon matches layer content against the config's
//! `rootfs.diff_ids`, which are digests of the *uncompressed* streams.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use jdx_err::{Context, Result, bail};
use jdx_tar::{Builder, EntryType, Header};
use serde::Serialize;

use crate::layout::ImageLayout;
use crate::manifest::{ImageIndex, ImageManifest};
use mise_util::cmd::{RunningPidGuard, prepare_noninteractive_child};
use mise_util::file::ExtractLimit;

#[derive(Serialize)]
struct ManifestEntry {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "RepoTags")]
    repo_tags: Vec<String>,
    #[serde(rename = "Layers")]
    layers: Vec<String>,
}

/// Stream the OCI layout at `image_dir` into `docker load`, tagging the
/// loaded image as `tag`.
pub fn load_into_docker(image_dir: &Path, tag: &str) -> Result<()> {
    let layout = ImageLayout {
        root: image_dir.to_path_buf(),
    };
    let index_bytes = mise_util::file::read(image_dir.join("index.json"))?;
    let index: ImageIndex = serde_json::from_slice(&index_bytes).wrap_err("parsing index.json")?;
    let manifest_desc = match index.manifests.as_slice() {
        [one] => one,
        _ => bail!(
            "{}: expected exactly one manifest in index.json",
            image_dir.display()
        ),
    };
    let manifest_bytes = layout.read_blob(&manifest_desc.digest)?;
    let manifest: ImageManifest =
        serde_json::from_slice(&manifest_bytes).wrap_err("parsing image manifest blob")?;
    let config_bytes = layout.read_blob(&manifest.config.digest)?;

    // Validate every layer digest before it's used as a path component in
    // `write_docker_archive` (which reads via `blob_path`, bypassing the
    // check `read_blob` performs) — a crafted `--image-dir` layout could
    // otherwise escape the blobs directory with `sha256:../…`.
    for layer in &manifest.layers {
        crate::layout::validate_sha256_digest(&layer.digest)?;
    }

    let mut command = Command::new("docker");
    command
        .args(["load", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    prepare_noninteractive_child(&mut command);
    let mut child = command.spawn().wrap_err("spawning `docker load`")?;
    let _running_pid = RunningPidGuard::new(Some(child.id()));
    let stdin = child.stdin.take().expect("stdin piped");

    // Write the archive on a separate thread so the parent can drain docker's
    // stdout+stderr concurrently via `wait_with_output`. Writing the whole
    // archive before draining would deadlock if docker hit a fatal mid-load
    // error (disk full, overlay failure) on a large image: docker would stop
    // reading stdin and block once its stderr pipe buffer (~64 KB) filled,
    // while we blocked writing stdin.
    let writer = {
        let root = layout.root.clone();
        let manifest = manifest.clone();
        let tag = tag.to_string();
        std::thread::spawn(move || {
            let layout = ImageLayout { root };
            write_docker_archive(stdin, &layout, &manifest, &config_bytes, &tag)
        })
    };

    let out = child
        .wait_with_output()
        .wrap_err("waiting for `docker load`")?;
    let write_result = writer
        .join()
        .map_err(|_| jdx_err::err!("docker archive writer thread panicked"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(load_failure(
            &out.status.to_string(),
            &stderr,
            write_result.as_ref().err()
        ));
    }
    // docker succeeded — don't swallow a writer error if one somehow occurred.
    write_result?;
    Ok(())
}

/// The message for a `docker load` that exited with `status`.
fn load_failure(status: &str, stderr: &str, write_error: Option<&jdx_err::Report>) -> String {
    let mut msg = format!(
        "`docker load` failed ({status}): {}. Ensure the docker daemon is running and \
         your user has access to the socket.",
        stderr.trim()
    );
    // A write error here is usually the broken pipe caused by docker
    // dying (so docker's stderr is the real cause), but if it's something
    // else — e.g. a layer failed to decompress — surface it too so the
    // truncated-archive error from docker doesn't mask the root cause.
    // The whole chain: the cause, such as a layer over the extract_max_ratio
    // limit, is below the context that names the layer.
    if let Some(e) = write_error {
        msg.push_str(&format!("\n(while writing archive: {e:#})"));
    }
    msg
}

fn write_docker_archive<W: Write>(
    out: W,
    layout: &ImageLayout,
    manifest: &ImageManifest,
    config_bytes: &[u8],
    tag: &str,
) -> Result<()> {
    let mut builder = Builder::new(out);

    let config_name = format!("{}.json", hex_of(&manifest.config.digest));
    append_bytes(&mut builder, &config_name, config_bytes)?;

    // The image's manifest chooses how many layers there are, so they share
    // one extract_max_ratio limit.
    let blobs = manifest
        .layers
        .iter()
        .map(|layer| layout.blob_path(&layer.digest));
    let mut limit = ExtractLimit::for_inputs(blobs).wrap_err("reading the layers' sizes")?;

    let mut layer_names = Vec::new();
    for (i, layer) in manifest.layers.iter().enumerate() {
        let name = format!("{i}/layer.tar");
        let blob_path = layout.blob_path(&layer.digest);
        let mut tmp = tempfile::tempfile().wrap_err("creating temp file for layer")?;
        decompress_blob(&blob_path, &mut tmp, &mut limit)
            .wrap_err_with(|| format!("decompressing layer {}", layer.digest))?;
        let size = tmp.seek(SeekFrom::End(0))?;
        tmp.seek(SeekFrom::Start(0))?;
        let mut header = file_header(size);
        builder.append_data(&mut header, &name, &mut tmp)?;
        layer_names.push(name);
    }

    let entries = vec![ManifestEntry {
        config: config_name,
        repo_tags: vec![tag.to_string()],
        layers: layer_names,
    }];
    append_bytes(
        &mut builder,
        "manifest.json",
        &serde_json::to_vec(&entries)?,
    )?;

    builder.into_inner()?.flush()?;
    Ok(())
}

/// Decompress a layer blob into `dst`, sniffing the compression from magic
/// bytes rather than trusting the manifest media type — base images pass
/// their layers through byte-for-byte, so we can see OCI gzip, docker gzip,
/// zstd, or plain tar here. Fails once what the blobs written so far have
/// decompressed to is larger than `limit` allows.
fn decompress_blob(path: &Path, dst: &mut std::fs::File, limit: &mut ExtractLimit) -> Result<()> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    f.seek(SeekFrom::Start(0))?;
    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        // MultiGzDecoder: layer blobs are occasionally multi-member gzip
        // streams (pigz, some registries' recompression).
        std::io::copy(&mut limit.reader(flate2::read::MultiGzDecoder::new(f)), dst)?;
    } else if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        std::io::copy(&mut limit.reader(zstd::stream::read::Decoder::new(f)?), dst)?;
    } else {
        std::io::copy(&mut limit.reader(f), dst)?;
    }
    Ok(())
}

fn append_bytes<W: Write>(builder: &mut Builder<W>, name: &str, bytes: &[u8]) -> Result<()> {
    let mut header = file_header(bytes.len() as u64);
    builder.append_data(&mut header, name, bytes)?;
    Ok(())
}

fn file_header(size: u64) -> Header {
    let mut header = Header::new_gnu(EntryType::File);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(size);
    header
}

fn hex_of(digest: &str) -> &str {
    digest.trim_start_matches("sha256:")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Descriptor, MEDIA_TYPE_OCI_CONFIG, MEDIA_TYPE_OCI_MANIFEST};
    use jdx_tar::Archive;

    fn descriptor(media_type: &str, digest: String, size: u64) -> Descriptor {
        Descriptor {
            media_type: media_type.to_string(),
            size,
            digest,
            annotations: Default::default(),
            platform: None,
        }
    }

    /// Build a tiny layout, write the docker archive to memory, and verify
    /// its structure: config json, decompressed layer, manifest.json.
    #[test]
    fn writes_valid_docker_archive() {
        let td = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(td.path()).unwrap();

        // A gzipped "layer" (content doesn't need to be a real tar for the
        // writer — docker validates that, not us).
        let layer_tar = b"fake layer tar bytes".to_vec();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&layer_tar).unwrap();
        let layer_gz = gz.finish().unwrap();
        let (layer_digest, layer_size) = layout.write_blob(&layer_gz).unwrap();

        let config_bytes =
            br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#
                .to_vec();
        let (config_digest, config_size) = layout.write_blob(&config_bytes).unwrap();

        let manifest = ImageManifest {
            schema_version: 2,
            media_type: MEDIA_TYPE_OCI_MANIFEST.to_string(),
            config: descriptor(MEDIA_TYPE_OCI_CONFIG, config_digest.clone(), config_size),
            layers: vec![descriptor(
                crate::manifest::MEDIA_TYPE_OCI_LAYER_GZIP,
                layer_digest,
                layer_size,
            )],
            annotations: Default::default(),
        };

        let mut archive_bytes = Vec::new();
        write_docker_archive(
            &mut archive_bytes,
            &layout,
            &manifest,
            &config_bytes,
            "mise-oci:test",
        )
        .unwrap();

        let mut archive = Archive::new(archive_bytes.as_slice());
        let mut entries = std::collections::HashMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().to_string();
            let mut contents = Vec::new();
            entry.read_to_end(&mut contents).unwrap();
            entries.insert(path, contents);
        }

        let config_name = format!("{}.json", hex_of(&config_digest));
        assert_eq!(entries[&config_name], config_bytes);
        // Layer must be the *decompressed* bytes.
        assert_eq!(entries["0/layer.tar"], layer_tar);
        let manifest_json: serde_json::Value =
            serde_json::from_slice(&entries["manifest.json"]).unwrap();
        assert_eq!(manifest_json[0]["Config"], config_name.as_str());
        assert_eq!(manifest_json[0]["RepoTags"][0], "mise-oci:test");
        assert_eq!(manifest_json[0]["Layers"][0], "0/layer.tar");
    }

    #[test]
    fn decompress_sniffs_zstd_and_plain() {
        let td = tempfile::tempdir().unwrap();
        let data = b"plain tar-ish content".to_vec();

        let zst_path = td.path().join("blob.zst");
        std::fs::write(&zst_path, zstd::encode_all(data.as_slice(), 0).unwrap()).unwrap();
        let mut out = tempfile::tempfile().unwrap();
        decompress_blob(&zst_path, &mut out, &mut ExtractLimit::of(1024)).unwrap();
        out.seek(SeekFrom::Start(0)).unwrap();
        let mut got = Vec::new();
        out.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);

        let plain_path = td.path().join("blob.tar");
        std::fs::write(&plain_path, &data).unwrap();
        let mut out = tempfile::tempfile().unwrap();
        decompress_blob(&plain_path, &mut out, &mut ExtractLimit::of(1024)).unwrap();
        out.seek(SeekFrom::Start(0)).unwrap();
        let mut got = Vec::new();
        out.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);
    }

    /// docker rejects the archive a failed writer cut short, and its error must
    /// not be the only one shown.
    #[test]
    fn load_failure_names_why_the_archive_was_cut_short() {
        let td = tempfile::tempdir().unwrap();
        let blob = td.path().join("blob.tar");
        std::fs::write(&blob, [0u8; 64]).unwrap();
        let err = decompress_blob(
            &blob,
            &mut tempfile::tempfile().unwrap(),
            &mut ExtractLimit::of(16),
        )
        .wrap_err("decompressing layer sha256:abc")
        .unwrap_err();

        let msg = load_failure("exit status: 1", "unexpected EOF\n", Some(&err));
        assert!(msg.contains("`docker load` failed (exit status: 1): unexpected EOF."));
        assert!(
            msg.ends_with(
                "\n(while writing archive: decompressing layer sha256:abc: unpacked size \
                 exceeds 16 bytes, the limit set by the extract_max_ratio setting)"
            ),
            "{msg}"
        );
        assert!(!load_failure("exit status: 1", "", None).contains("while writing"));
    }

    #[test]
    fn decompress_stops_at_the_extract_limit() {
        let td = tempfile::tempdir().unwrap();
        let zeroes = vec![0u8; 64 * 1024];
        let gz_path = td.path().join("blob.gz");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(&zeroes).unwrap();
        std::fs::write(&gz_path, gz.finish().unwrap()).unwrap();
        let zst_path = td.path().join("blob.zst");
        std::fs::write(&zst_path, zstd::encode_all(zeroes.as_slice(), 0).unwrap()).unwrap();
        let plain_path = td.path().join("blob.tar");
        std::fs::write(&plain_path, &zeroes).unwrap();

        for path in [&gz_path, &zst_path, &plain_path] {
            let mut out = tempfile::tempfile().unwrap();
            let mut limit = ExtractLimit::of(zeroes.len() as u64 - 1);
            let err = decompress_blob(path, &mut out, &mut limit).unwrap_err();
            assert!(
                format!("{err:#}").contains("the limit set by the extract_max_ratio setting"),
                "{}: {err:#}",
                path.display()
            );
            let written = out.seek(SeekFrom::End(0)).unwrap();
            assert!(written < zeroes.len() as u64, "{}", path.display());
        }

        // The layers of an image share the limit: each fits, both do not.
        let mut limit = ExtractLimit::of(zeroes.len() as u64 + 1);
        decompress_blob(&gz_path, &mut tempfile::tempfile().unwrap(), &mut limit).unwrap();
        let err =
            decompress_blob(&zst_path, &mut tempfile::tempfile().unwrap(), &mut limit).unwrap_err();
        assert!(
            format!("{err:#}").contains("unpacked size exceeds"),
            "{err:#}"
        );
    }
}
