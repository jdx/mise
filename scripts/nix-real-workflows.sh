#!/usr/bin/env bash
# Local-only: run the flake-only workflow on real projects from the
# mise-pkg real-flakes harness through a release build of mise.
#
#   bash scripts/nix-real-workflows.sh MISE_BIN [HARNESS_DATA] [WORK]
#
# HARNESS_DATA is the data directory of mise-pkg's
# crates/mise-pkg-nix-build/tests/real-flakes harness (prepare.sh fills
# git/<id> with a shallow clone at the pinned commit). WORK holds the
# copies, homes and logs (default ~/.mnw), outside Git.
#
# Each selection gets its own empty home. It records the cold time (empty
# home, online) and the warm time (same home, MISE_OFFLINE=1, inside a
# Docker container with --network none). It checks that the checkout stays
# clean (including ignored files), that no mise.toml or mise.lock appears,
# that entering the directory with `mise activate` runs nothing from the
# flake, that the caches live in the home, and that no Nix binary or
# daemon is used.
#
# Needs Linux x86-64, Bubblewrap, Docker, strace, Git, bc, column and
# network for the cold runs. Never run it in CI. PROJECTS limits the run,
# e.g. PROJECTS="16 18".
#
# It approves every dependency builder mise names (--build-dependency)
# without review, and `flake run` executes the project's app on the host.
# Only run it on trusted projects on a test machine.
set -euo pipefail
# A group-writable parent makes the private Nix root untrusted.
umask 022

for tool in bwrap docker strace git bc column; do
	command -v "$tool" >/dev/null || {
		echo "$0: $tool is required" >&2
		exit 1
	}
done

mise_bin=$(realpath "${1:?usage: $0 MISE_BIN [HARNESS_DATA] [WORK]}")
harness=$(realpath "${2:-$HOME/.cache/mise-pkg-real-flakes}")
# Keep it short: relocated store paths must fit the private prefix.
work=${3:-$HOME/.mnw}
mkdir -p "$work"
chmod 755 "$work"
work=$(realpath "$work")
image=${MISE_NIX_WORKFLOWS_IMAGE:-debian:stable-slim}
results=$work/results.tsv

# id  selections. Each selection is verb:installable[:command...].
# develop runs the command inside the shell; run passes --version.
declare -A plan=(
	[08]="develop:.:true develop:.#nix:true build:.#uv-bin"
	[11]="develop:.:true develop:.#llvm:true build:.#nixf"
	[15]="run:. run:.#poetry develop:.:true"
	[16]="develop:.:true build:. build:.#jujutsu"
	[18]="develop:.:true build:.#ssh-to-pgp build:."
	[19]="develop:.:true build:."
	[02]="develop:.:true build:."
	[09]="develop:.:true build:."
	[13]="develop:.:true build:.#book"
	[10]="develop:.:true"
)
projects=${PROJECTS:-02 08 09 10 11 13 15 16 18 19}

clean_env() {
	local home=$1
	printf '%s\0' \
		"HOME=$home" "PATH=/usr/bin:/bin" "LANG=C.UTF-8" "TERM=dumb" \
		"MISE_EXPERIMENTAL=1" "MISE_YES=0" "MISE_TRUSTED_CONFIG_PATHS=$2" \
		"MISE_CEILING_PATHS=$(dirname "$2")" \
		"XDG_CONFIG_HOME=$home/.config" "XDG_CACHE_HOME=$home/.cache" \
		"XDG_DATA_HOME=$home/.local/share" "XDG_STATE_HOME=$home/.local/state"
}

# run_mise HOME SRC LOG [mise args...] (online, traced)
run_mise() {
	local home=$1 src=$2 log=$3
	shift 3
	local -a env
	mapfile -d '' env < <(clean_env "$home" "$src")
	# Append, so retries keep the trace of every attempt.
	(cd "$src" && env -i "${env[@]}" strace -f -qq -A -o "$log.strace" \
		-e trace=execve,connect -e signal=none "$mise_bin" "$@") >"$log.out" 2>"$log.err"
}

# run_offline HOME SRC LOG [mise args...] (no network at all)
run_offline() {
	local home=$1 src=$2 log=$3
	shift 3
	local -a env args=()
	mapfile -d '' env < <(clean_env "$home" "$src")
	for e in "${env[@]}" MISE_OFFLINE=1; do args+=(-e "$e"); done
	docker run --rm --network none --user "$(id -u):$(id -g)" \
		--security-opt seccomp=unconfined --security-opt apparmor=unconfined \
		--security-opt systempaths=unconfined \
		-v /usr:/usr:ro -v "$work:$work" -v "$mise_bin:/opt/mise:ro" \
		-w "$src" "${args[@]}" "$image" /opt/mise "$@" >"$log.out" 2>"$log.err"
}

# quiet COMMAND...: succeed when COMMAND succeeds and prints nothing.
quiet() {
	local out
	out=$("$@") || return 1
	[[ -z $out ]]
}

check_trace() {
	# No Nix binary, no Nix daemon socket, no network peer other than loopback
	# beyond what the cold run needs (the warm run has no network at all).
	if grep -E 'execve\("[^"]*/nix(-[a-z-]+)?"' "$1.strace" >/dev/null; then
		echo ambient-nix
	elif grep -F 'daemon-socket' "$1.strace" >/dev/null; then
		echo nix-daemon
	else
		echo ok
	fi
}

printf 'project\tselection\tapprovals\tcold\tcold_s\twarm\twarm_s\tclean\tno_config\tno_hook\tcaches\tno_nix\n' >"$results"
for id in $projects; do
	read -r _ repo rev < <(awk -v id="$id" '$1 == id' "$harness/cohort.tsv")
	base=$work/$id
	# The private store is read-only.
	[[ ! -d $base ]] || chmod -R u+w "$base"
	rm -rf "$base"
	mkdir -p "$base/logs" "$base/empty"
	src=$base/src
	git -c advice.detachedHead=false clone -q --no-local "$harness/git/$id" "$src"
	git -C "$src" -c advice.detachedHead=false checkout -q "$rev"
	test "$(git -C "$src" rev-parse HEAD)" = "$rev"
	n=0
	for selection in ${plan[$id]}; do
		n=$((n + 1))
		home=$base/h$n
		mkdir -m 700 "$home"
		IFS=: read -r verb installable command <<<"$selection"
		case $verb in
		develop) args=(flake develop "$installable" -- "${command:-true}") ;;
		run) args=(flake run --build-local "$installable" -- --version) ;;
		build) args=(flake build --build-local "$installable") ;;
		esac
		log=$base/logs/$n-$verb
		# build and run name each missing build input. Approve them one at a
		# time, as a user who reviewed each builder would, and count them.
		approvals=0
		start=$(date +%s.%N)
		while true; do
			if run_mise "$home" "$src" "$log.cold" "${args[@]}"; then
				cold=pass; break
			fi
			cold=fail
			drv=$(grep -oE 'dependency /nix/store/[^ ]+\.drv is missing' "$log.cold.err" | head -1 | cut -d' ' -f2 || true)
			[[ $verb != develop && -n $drv && $approvals -lt ${MAX_APPROVALS:-40} ]] || break
			args=("${args[@]:0:2}" --build-dependency "$drv" "${args[@]:2}")
			approvals=$((approvals + 1))
		done
		cold_s=$(echo "$(date +%s.%N) - $start" | bc)
		printf '%s\n' "${args[@]}" >"$log.args"
		start=$(date +%s.%N)
		if run_offline "$home" "$src" "$log.warm" "${args[@]}"; then warm=pass; else warm=fail; fi
		warm_s=$(echo "$(date +%s.%N) - $start" | bc)
		# Entering the checkout with activation must not run anything and must
		# change nothing compared with an empty directory next to it.
		# Both must succeed, or empty output from a failure would compare equal.
		if run_mise "$home" "$src" "$log.hook" hook-env -s bash --force &&
			run_mise "$home" "$base/empty" "$log.nohook" hook-env -s bash --force &&
			[[ $(grep -c execve "$log.hook.strace") == 1 ]] &&
			diff <(grep -v __MISE_ "$log.hook.out") <(grep -v __MISE_ "$log.nohook.out") >/dev/null; then
			no_hook=pass
		else
			no_hook=fail
		fi
		quiet git -C "$src" status --porcelain --ignored --untracked-files=all && clean=pass || clean=fail
		# Tracked mise files belong to the project (jj has .config/mise.toml).
		quiet git -C "$src" ls-files --others -- '*mise.toml' '*mise.lock' '*.mise*' && no_config=pass || no_config=fail
		[[ -d $home/.mpkg || -d $home/.cache/mise ]] && caches=pass || caches=fail
		no_nix=$(check_trace "$log.cold")
		printf '%s\t%s\t%s\t%s\t%.1f\t%s\t%.1f\t%s\t%s\t%s\t%s\t%s\n' "$repo" "$verb $installable" \
			"$approvals" "$cold" "$cold_s" "$warm" "$warm_s" "$clean" "$no_config" "$no_hook" "$caches" "$no_nix" | tee -a "$results"
	done
done
column -t -s $'\t' "$results"
