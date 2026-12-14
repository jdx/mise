"""
Conda channels for the tests of what mise lets a channel's repodata decompress
to, as a handler for http_test_server.py. Its arguments name the channels to
write under the directory it serves; each has a `noarch` subdir only, and each
honest one a package named after the channel, at version 1.0.

A file under a channel whose name ends in `-gzip` is sent with
`Content-Encoding: gzip`.
"""

import gzip
import json
import sys
from pathlib import Path

MIB = 1024 * 1024
BLOCK = 128 * 1024


def zstd_frame(blocks):
    """A zstd frame of `blocks`, each a block type (0 raw, 1 RLE), the size it
    decodes to, and its content. The frame does not declare a content size."""
    # Magic number, a frame header descriptor with no flags, and a window
    # descriptor for 128 KiB, the largest block there is.
    frame = bytearray(b"\x28\xb5\x2f\xfd\x00\x38")
    for i, (kind, size, content) in enumerate(blocks):
        last = 1 if i + 1 == len(blocks) else 0
        frame += ((size << 3) | (kind << 1) | last).to_bytes(3, "little")
        frame += content
    return bytes(frame)


def zstd_run(byte, size):
    """`size` bytes of `byte`, as 4 bytes for every 128 KiB."""
    return zstd_frame([(1, BLOCK, byte)] * (size // BLOCK))


def zstd_stored(data):
    return zstd_frame(
        [(0, len(data[i : i + BLOCK]), data[i : i + BLOCK]) for i in range(0, len(data), BLOCK)]
    )


def write(path, data):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)


def repodata(name):
    record = {
        "name": name,
        "version": "1.0",
        "build": "0",
        "build_number": 0,
        "depends": [],
        "subdir": "noarch",
        "sha256": "0" * 64,
        "size": 1,
    }
    return json.dumps(
        {
            "info": {"subdir": "noarch"},
            "packages": {},
            "packages.conda": {f"{name}-1.0-0.conda": record},
            "repodata_version": 1,
        }
    ).encode()


CHANNELS = {
    # Honest channels, with no shards: the index as zstd, and as gzip on the wire.
    "honest-zst": lambda: write(
        "honest-zst/noarch/repodata.json.zst", zstd_stored(repodata("honest-zst"))
    ),
    "honest-gzip": lambda: write(
        "honest-gzip/noarch/repodata.json", gzip.compress(repodata("honest-gzip"))
    ),
    # A shard index of 4 KiB that decodes to 129 MiB, which rattler would hold
    # in memory.
    "shard-index": lambda: write(
        "shard-index/noarch/repodata_shards.msgpack.zst", zstd_run(b"\0", 129 * MIB)
    ),
    # An index of 8 KiB that decodes to 257 MiB, which rattler would write to
    # the cache.
    "index-zst": lambda: write(
        "index-zst/noarch/repodata.json.zst", zstd_run(b" ", 257 * MIB)
    ),
    # The same from gzip on the wire: a valid index followed by spaces.
    "index-gzip": lambda: write(
        "index-gzip/noarch/repodata.json",
        gzip.compress(repodata("index-gzip") + b" " * (257 * MIB), 1),
    ),
}

for channel in sys.argv[1:]:
    CHANNELS[channel]()


class Handler(TestHandler):
    def end_headers(self):
        path = self.path.split("?", 1)[0]
        if path.endswith("-gzip/noarch/repodata.json"):
            self.send_header("Content-Encoding", "gzip")
        super().end_headers()
