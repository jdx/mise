#!/bin/sh
# Claude Code sources $CLAUDE_ENV_FILE before each Bash command, so the lines
# added here load the tools and [env] of the directory the command starts in.
# The output of `mise hook-env` goes through a variable because the plugin
# directory seems to take evaluating a command directly for download-and-run.
[ -n "$CLAUDE_ENV_FILE" ] || exit 0
grep -qs 'mise hook-env' "$CLAUDE_ENV_FILE" && exit 0
# Each command gets a new shell, so mise keeps its last result beside the file.
# These are variables and not `--env-only --session-dir` because a mise from
# before those options ignores them, where it would refuse the flags.
quoted_dir="$(printf '%s' "$CLAUDE_ENV_FILE.mise" | sed "s/'/'\\\\''/g")"
cat >>"$CLAUDE_ENV_FILE" <<EOF

__mise_dir='$quoted_dir'
EOF
cat >>"$CLAUDE_ENV_FILE" <<'EOF'
if command -v mise >/dev/null 2>&1; then
  if [ -n "${ZSH_VERSION-}" ]; then
    __mise_env="$(__MISE_HOOK_ENV_ONLY=1 __MISE_HOOK_ENV_SESSION_DIR="$__mise_dir" mise hook-env -s zsh)" || true
  else
    __mise_env="$(__MISE_HOOK_ENV_ONLY=1 __MISE_HOOK_ENV_SESSION_DIR="$__mise_dir" mise hook-env -s bash)" || true
  fi
  eval "$__mise_env"
  unset __mise_env
fi
unset __mise_dir
EOF
