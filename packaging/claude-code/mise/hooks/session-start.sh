#!/bin/sh
# Claude Code sources $CLAUDE_ENV_FILE before each Bash command, so the lines
# added here load the tools and [env] of the directory the command starts in.
# The output of `mise hook-env` goes through a variable because the plugin
# directory seems to take evaluating a command directly for download-and-run.
[ -n "$CLAUDE_ENV_FILE" ] || exit 0
grep -qs 'mise hook-env' "$CLAUDE_ENV_FILE" && exit 0
cat >>"$CLAUDE_ENV_FILE" <<'EOF'

if command -v mise >/dev/null 2>&1; then
  if [ -n "${ZSH_VERSION-}" ]; then
    __mise_env="$(mise hook-env -s zsh)" || true
  else
    __mise_env="$(mise hook-env -s bash)" || true
  fi
  eval "$__mise_env"
  unset __mise_env
fi
EOF
