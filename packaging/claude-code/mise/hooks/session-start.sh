#!/bin/sh
# Claude Code sources $CLAUDE_ENV_FILE before each Bash command, so the lines
# added here load the tools and [env] of the directory the command starts in.
[ -n "$CLAUDE_ENV_FILE" ] || exit 0
grep -qs 'mise hook-env' "$CLAUDE_ENV_FILE" && exit 0
cat >>"$CLAUDE_ENV_FILE" <<'EOF'

if command -v mise >/dev/null 2>&1; then
  if [ -n "${ZSH_VERSION-}" ]; then eval "$(mise hook-env -s zsh)"; else eval "$(mise hook-env -s bash)"; fi
fi
EOF
