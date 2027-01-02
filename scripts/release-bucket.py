"""Stage release files under a tag and replay only its verified inventory."""

import json
import mimetypes
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from tempfile import NamedTemporaryFile
from urllib.parse import quote

BUCKET = os.environ.get("AWS_S3_BUCKET", "mise")
WEEK = "max-age=604800,s-maxage=604800,public,immutable"
DAY = "max-age=86400,s-maxage=86400,public,immutable"
HOUR = "max-age=3600,s-maxage=3600,public"
SHORT = "max-age=300,s-maxage=300,public"


def inventory(tag, registry):
    releases = Path(os.environ["RELEASE_DIR"])
    for path in (releases / tag).iterdir():
        yield path, path.name, WEEK, None

    # Only these objects have live aliases. Keep package payloads ahead of
    # indexes, and publish the signed roots after everything they reference.
    def live(path, key, cache=DAY, mime=None):
        return path, "live/" + key, cache, mime

    # release.sh hashes all latest aliases before staging. Use that list so
    # a missing binary fails the upload instead of silently retaining an old one.
    checksums = (releases / "SHASUMS256.txt").read_text().splitlines()
    for line in checksums:
        name = line.split(maxsplit=1)[1].removeprefix("./")
        if not name.startswith("mise-latest-") or "/" in name:
            raise ValueError(f"Unexpected latest checksum path: {name}")
        if not name.endswith((".tar.gz", ".tar.xz", ".tar.zst", ".zip")):
            yield live(releases / name, name)
    for bits in (256, 512):
        for suffix in ("txt", "asc", "txt.minisig"):
            key = f"SHASUMS{bits}.{suffix}"
            yield live(releases / key, key, DAY, "text/plain")
    for name in ("mise", "mise.plugin", "mise-task"):
        key = f"schema/{name}.json"
        yield live(Path(key), key, DAY, "application/json")
    yield live(registry, "registry/latest.tar.zst", HOUR, "application/zstd")
    for shell in ("bash", "fish", "zsh"):
        key = f"mise.run/{shell}"
        yield live(Path("artifacts", key), key, WEEK, "text/plain")

    artifacts = Path("artifacts")
    for prefix in ("rpm/packages", "deb/pool", "rpm/repodata"):
        files = [
            p
            for p in (artifacts / prefix).rglob("*")
            if p.is_file() and not p.name.startswith("repomd.xml")
        ]
        if not files:
            raise ValueError(f"Missing {prefix}")
        for path in files:
            yield live(path, str(path.relative_to(artifacts)), WEEK)
    for name in ("repodata/repomd.xml.asc", "repodata/repomd.xml", "mise.repo"):
        yield live(artifacts / "rpm" / name, "rpm/" + name)
    for name in ("main/binary-amd64/Packages", "main/binary-arm64/Packages"):
        for suffix in ("", ".gz"):
            key = "deb/dists/stable/" + name + suffix
            yield live(artifacts / key, key, SHORT)
    for name in ("Release", "Release.gpg", "InRelease"):
        key = "deb/dists/stable/" + name
        yield live(artifacts / key, key, SHORT)


def aws(operation, *args):
    return json.loads(
        subprocess.check_output(
            ["aws", "s3api", operation, "--bucket", BUCKET, *args, "--output", "json"]
        )
    )


def verify(tag, objects):
    listing = aws("list-objects-v2", "--prefix", tag + "/")
    remote = {row["Key"]: row["ETag"] for row in listing["Contents"]}
    for key, etag in objects.items():
        if remote.get(f"{tag}/{key}") != etag:
            raise ValueError(f"Missing or changed staged object: {key}")


def stage(tag, registry):
    def marker(data):
        with NamedTemporaryFile() as file:
            file.write(json.dumps(data).encode())
            file.flush()
            aws("put-object", "--key", f"{tag}/promotion.json", "--body", file.name)

    def upload(item):
        path, key, cache, mime = item
        mime = mime or mimetypes.guess_type(str(path))[0] or "application/octet-stream"
        result = aws(
            "put-object",
            "--key",
            f"{tag}/{key}",
            "--body",
            str(path),
            "--cache-control",
            cache,
            "--content-type",
            mime,
        )
        return key, result["ETag"]

    marker({"pending": True})
    # map preserves inventory order even when uploads finish out of order.
    with ThreadPoolExecutor(max_workers=6) as pool:
        objects = dict(pool.map(upload, inventory(tag, registry)))
    verify(tag, objects)
    marker({"objects": objects})


def promote(tag):
    with NamedTemporaryFile() as file:
        aws("get-object", "--key", f"{tag}/promotion.json", file.name)
        manifest = json.load(file)
    if not manifest.get("objects"):
        raise ValueError(f"Staging incomplete for {tag}")
    objects = manifest["objects"]
    verify(tag, objects)
    for key, etag in objects.items():
        if key.startswith("live/"):
            # CopyObject preserves the staged content type and cache policy.
            aws(
                "copy-object",
                "--copy-source",
                quote(f"{BUCKET}/{tag}/{key}"),
                "--copy-source-if-match",
                etag,
                "--key",
                key.removeprefix("live/"),
            )


if __name__ == "__main__":
    if sys.argv[1] == "stage":
        stage(sys.argv[2], Path(sys.argv[3]))
    elif sys.argv[1] == "promote":
        promote(sys.argv[2])
    else:
        sys.exit("expected stage or promote")
