"""Keep file and env completions readable by new clients without breaking older registries."""

import re
import sys
import tomllib
from pathlib import Path

# mise 2026.12.10 through 2026.12.19 rejects the entire archive on an
# unfamiliar [completions] option. Those clients ignore new top-level keys.
# The clients that read completions_v2 know files but reject env the same way, so
# a table with env goes under completions_v3.
for path in Path(sys.argv[1]).glob("*.toml"):
    source = path.read_text()
    if "completions" not in source:
        continue
    tool = tomllib.loads(source)
    entries = tool.get("completions", {})
    options = {option for v in entries.values() if isinstance(v, dict) for option in v}
    if "env" in options:
        key = "completions_v3"
    elif options & {"file", "files"}:
        key = "completions_v2"
    else:
        continue
    # Only rewrite table headers. Refuse to publish if the source uses a
    # different TOML spelling or the substitution changes anything else.
    updated = re.sub(r"^\[completions(?=[.\]])", f"[{key}", source, flags=re.M)
    tool[key] = tool.pop("completions")
    if tomllib.loads(updated) != tool:
        raise ValueError(f"cannot package completions in {path}")
    path.write_text(updated)
