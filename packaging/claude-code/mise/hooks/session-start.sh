#!/bin/sh
# Claude Code sources $CLAUDE_ENV_FILE before each Bash command. Copy env.sh into
# it rather than sourcing it from here: a plugin update moves this directory.
set -eu

[ -n "${CLAUDE_ENV_FILE:-}" ] || exit 0

# SessionStart also fires on resume, /clear and compaction.
if ! grep -qs '^# mise plugin for Claude Code' "$CLAUDE_ENV_FILE"; then
	# start on a new line, in case another hook did not end its last one
	{ echo && cat "$(dirname "$0")/env.sh"; } >>"$CLAUDE_ENV_FILE"
fi
