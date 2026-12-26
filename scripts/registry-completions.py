"""Keep file completions readable by new clients without breaking older registries."""

import re
import sys
import tomllib
from pathlib import Path

# mise 2026.12.10 through 2026.12.19 rejects the entire archive on an
# unfamiliar [completions] option. Those clients ignore new top-level keys.
for path in Path(sys.argv[1]).glob("*.toml"):
    source = path.read_text()
    if "completions" not in source:
        continue
    tool = tomllib.loads(source)
    entries = tool.get("completions", {})
    if not any(isinstance(v, dict) and ("file" in v or "files" in v) for v in entries.values()):
        continue
    # Only rewrite table headers. Refuse to publish if the source uses a
    # different TOML spelling or the substitution changes anything else.
    updated = re.sub(r"^\[completions(?=[.\]])", "[completions_v2", source, flags=re.M)
    tool["completions_v2"] = tool.pop("completions")
    if tomllib.loads(updated) != tool:
        raise ValueError(f"cannot package file completions in {path}")
    path.write_text(updated)
