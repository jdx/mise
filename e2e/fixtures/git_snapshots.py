"""Write the answers of a Git server for nix_cache_proxy.py, and print the commit IDs.

Usage: git_snapshots.py FILES. FILES is the proxy's folder of files. It gets
the repositories o/good, with a file in a folder, a Git LFS pointer and the
submodule o/sub, and copies of it that answer for the same commit, but with one
object changed or left out: o/file, o/folder, o/commit, o/missing and o/pointer. o/badsub
is a good repository whose submodule o/other has changed contents. Prints the
commits of o/good and o/badsub.
"""

import hashlib
import sys
import zlib
from pathlib import Path

files = Path(sys.argv[1])
KINDS = {"commit": 1, "tree": 2, "blob": 3}


def oid(kind, data):
    return hashlib.sha1(f"{kind} {len(data)}\0".encode() + data).digest()


def tree(*entries):
    return b"".join(f"{mode} {name}\0".encode() + id for mode, name, id in entries)


def commit(tree_id):
    who = "a <a@example.org> 1700000000 +0000"
    return f"tree {tree_id.hex()}\nauthor {who}\ncommitter {who}\n\nx\n".encode()


def packet(data):
    return f"{len(data) + 4:04x}".encode() + data


def serve(repo, objects):
    """Answer every request for the repository with these objects."""
    pack = b"PACK" + (2).to_bytes(4, "big") + len(objects).to_bytes(4, "big")
    for kind, data in objects:
        size = len(data)
        byte, size = KINDS[kind] << 4 | size & 15, size >> 4
        while size:
            pack += bytes([byte | 0x80])
            byte, size = size & 0x7F, size >> 7
        pack += bytes([byte]) + zlib.compress(data)
    pack += hashlib.sha1(pack).digest()
    folder = files / "o" / repo
    (folder / "info").mkdir(parents=True)
    lines = [b"version 2\n", b"fetch=shallow\n", b"object-format=sha1\n"]
    (folder / "info/refs?service=git-upload-pack").write_bytes(
        b"".join(map(packet, lines)) + b"0000"
    )
    (folder / "git-upload-pack").write_bytes(
        packet(b"packfile\n") + packet(b"\1" + pack) + b"0000"
    )


def repository(submodule, name):
    """The objects of a repository with this submodule commit, by what they are."""
    value, attributes = b"git", b"*.bin filter=lfs diff=lfs merge=lfs -text\n"
    pointer = (
        b"version https://git-lfs.github.com/spec/v1\noid sha256:" + b"0" * 64 + b"\nsize 5\n"
    )
    modules = f'[submodule "sub"]\n\tpath = sub\n\turl = https://github.com/o/{name}\n'.encode()
    folder = tree(("100644", "value", oid("blob", value)))
    root = tree(
        ("100644", ".gitattributes", oid("blob", attributes)),
        ("100644", ".gitmodules", oid("blob", modules)),
        ("100644", "big.bin", oid("blob", pointer)),
        ("40000", "folder", oid("tree", folder)),
        ("160000", "sub", submodule),
    )
    return {
        "commit": ("commit", commit(oid("tree", root))),
        "root": ("tree", root),
        "folder": ("tree", folder),
        "file": ("blob", value),
        "attributes": ("blob", attributes),
        "modules": ("blob", modules),
        "lfs": ("blob", pointer),
    }


def single(text):
    content = tree(("100644", "value", oid("blob", text)))
    return [("commit", commit(oid("tree", content))), ("tree", content), ("blob", text)]


sub = single(b"sub")
serve("sub", sub)
serve("other", [*sub[:2], ("blob", b"bad")])
good = repository(oid(*sub[0]), "sub")
serve("good", list(good.values()))
other_folder = tree(("100644", "value", oid("blob", b"bad")))
other_root = tree(("40000", "folder", oid("tree", other_folder)))
serve("file", list({**good, "file": ("blob", b"bad")}.values()))
serve(
    "folder",
    [*{**good, "folder": ("tree", other_folder)}.values(), ("blob", b"bad")],
)
serve(
    "commit",
    [
        ("commit", commit(oid("tree", other_root))),
        ("tree", other_root),
        ("tree", other_folder),
        ("blob", b"bad"),
    ],
)
serve("missing", [data for name, data in good.items() if name != "file"])
serve("pointer", list({**good, "lfs": ("blob", b"other")}.values()))
bad_submodule = repository(oid(*sub[0]), "other")
serve("badsub", list(bad_submodule.values()))
print(oid(*good["commit"]).hex(), oid(*bad_submodule["commit"]).hex())
