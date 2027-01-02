# shellcheck shell=bash
# Source this from the repository root to put the mise built from this checkout
# first on PATH:
#
#   source scripts/use-worktree-mise.sh
#
# The render tasks generate files from the CLI itself, so an installed mise
# writes the files of another version. `_.path` in mise.toml does not rule that
# out: directories an activated shell already had on PATH can come before it.
# Child processes inherit the PATH set here, so a nested `mise` is this build
# too. Without a build the calling script stops before it writes anything.

worktree_mise_dir="${CARGO_TARGET_DIR:-target}/debug"
if [[ ! -f $worktree_mise_dir/mise || ! -x $worktree_mise_dir/mise ]]; then
	echo "No mise build at '$worktree_mise_dir/mise'. Run 'mise run build' first. An installed mise is not used here, because it would generate the files of its own version." >&2
	exit 1
fi
worktree_mise_dir="$(unset CDPATH && cd -- "$worktree_mise_dir" && pwd)"
export PATH="$worktree_mise_dir:$PATH"
unset worktree_mise_dir
