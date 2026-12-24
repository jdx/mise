# mise plugin for Claude Code: load the current directory's tools and [env]
# shellcheck shell=bash
if ! command -v mise >/dev/null 2>&1 && [ -x "$HOME/.local/bin/mise" ]; then
	# where the installer puts mise, which a non-interactive shell may not search
	export PATH="$PATH:$HOME/.local/bin"
fi
if command -v mise >/dev/null 2>&1; then
	if [ -n "${ZSH_VERSION:-}" ]; then
		eval "$(mise hook-env -s zsh)"
	else
		eval "$(mise hook-env -s bash)"
	fi
fi
