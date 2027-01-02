"""Rebuild the apps embedded in a mise executable from the executable's own bytes.

extract-macos-helpers.py <executable> <signed apps> <out>

mise embeds each file of its two helper apps unchanged. Every file of the signed
apps has to be in the executable, otherwise this fails.
"""

import sys
from pathlib import Path

FILES = [
    "mise-notify.app/Contents/Info.plist",
    "mise-notify.app/Contents/MacOS/mise-notify",
    "mise-notify.app/Contents/Resources/mise.icns",
    "mise-notify.app/Contents/_CodeSignature/CodeResources",
    "mise-enclave.app/Contents/Info.plist",
    "mise-enclave.app/Contents/MacOS/mise-enclave",
    "mise-enclave.app/Contents/_CodeSignature/CodeResources",
]


def main():
    executable, apps, out = (Path(arg) for arg in sys.argv[1:])
    data = executable.read_bytes()
    found = {str(p.relative_to(apps)) for p in apps.rglob("*") if not p.is_dir()}
    if found != set(FILES):
        sys.exit(f"unexpected files in the signed apps: {sorted(found ^ set(FILES))}")
    for name in FILES:
        expected = (apps / name).read_bytes()
        start = data.find(expected) if expected else -1
        if start < 0:
            sys.exit(f"{name} is not in {executable}")
        target = out / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data[start : start + len(expected)])
        if "/MacOS/" in name:
            target.chmod(0o755)


main()
