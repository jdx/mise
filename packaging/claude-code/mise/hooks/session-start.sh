#!/bin/sh
# Claude Code sources $CLAUDE_ENV_FILE before each Bash command. Copy env.sh into
# it rather than sourcing it from here: a plugin update moves this directory.
set -eu

[ -n "${CLAUDE_ENV_FILE:-}" ] || exit 0

# SessionStart also fires on resume, /clear and compaction.
if ! grep -qs '^# mise plugin for Claude Code' "$CLAUDE_ENV_FILE"; then
	cat "$(dirname "$0")/env.sh" >>"$CLAUDE_ENV_FILE"
fi
