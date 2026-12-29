"""Puts a lock with a separate pin into the flake in the current directory.

usage: nix_separate_pin.py [LOCK...]

`dep` uses `overlay` and has its `lib` follow its own, `new`. `overlay` by
itself declares another one, `old`. Each LOCK is a file to write:

  pinned    `lib` of `overlay` is pinned to `old`, as after an override
  followed  what `dep` declares
  root      the root's own input is not what its flake.nix declares
  other     `lib` of `overlay` is pinned to a source that it does not declare

Inputs of an existing flake.lock stay. The sources go into mise's cache of flake
inputs, so nothing needs a network.
"""
import base64
import copy
import hashlib
import json
import os
import sys
from pathlib import Path


def field(value):
    data = value.encode()
    return len(data).to_bytes(8, "little") + data + bytes(-len(data) % 8)


cache = Path(os.environ["MISE_CACHE_DIR"]) / "nix-inputs"
cache.mkdir(mode=0o700, parents=True, exist_ok=True)


def node(repo, flake, **inputs):
    nar = b"".join(map(field, [
        "nix-archive-1", "(", "type", "directory",
        "entry", "(", "name", "flake.nix", "node", "(", "type", "regular",
        "contents", flake, ")", ")", ")",
    ]))
    digest = "sha256-" + base64.b64encode(hashlib.sha256(nar).digest()).decode()
    (cache / hashlib.sha256(digest.encode()).hexdigest()).write_bytes(nar)
    original = dict(type="github", owner="example", repo=repo)
    locked = dict(original, narHash=digest, rev="a" * 40, lastModified=1000000000)
    return dict(original=original, locked=locked, inputs=inputs)


overlay = """{
  inputs.lib.url = "github:example/old";
  outputs = { self, lib }: { label = "overlay-${lib.label}"; };
}"""
dep = """{
  inputs.lib.url = "github:example/new";
  inputs.overlay = { url = "github:example/overlay"; inputs.lib.follows = "lib"; };
  outputs = { self, lib, overlay }: { inherit (overlay) label; };
}"""
lock = Path("flake.lock")
lock = json.loads(lock.read_text()) if lock.exists() else dict(
    nodes=dict(root=dict(inputs={})), root="root", version=7)
lock["nodes"][lock["root"]]["inputs"]["dep"] = "dep"
lock["nodes"].update(
    new=node("new", '{ outputs = _: { label = "new"; }; }'),
    old=node("old", '{ outputs = _: { label = "old"; }; }'),
    overlay=node("overlay", overlay, lib="old"),
    dep=node("dep", dep, lib="new", overlay="overlay"),
)

locks = {name: copy.deepcopy(lock) for name in ["pinned", "followed", "root", "other"]}
nodes = locks["followed"]["nodes"]
nodes["overlay"]["inputs"]["lib"] = ["dep", "lib"]
del nodes["old"]
locks["root"]["nodes"]["dep"]["original"]["repo"] = "another"
locks["other"]["nodes"]["old"]["original"]["repo"] = "another"
for path in map(Path, sys.argv[1:]):
    path.write_text(json.dumps(locks[path.name], indent=2) + "\n")
