# shellcheck shell=bash
# Locates Nix and re-runs a repository script inside this checkout's dev shell.
# Sourced by the scripts that need the pinned tools.

clapfig_nix_bin() {
	local candidate
	for candidate in "$(command -v nix || true)" /nix/var/nix/profiles/default/bin/nix "$HOME/.nix-profile/bin/nix"; do
		if [[ -n $candidate && -x $candidate ]]; then
			printf '%s\n' "$candidate"
			return 0
		fi
	done
	echo "nix is not installed (looked on PATH, /nix/var/nix/profiles/default/bin, ~/.nix-profile/bin); see README.md, Development" >&2
	return 1
}

# A Git flake reference also works in shallow clones and paths with spaces.
clapfig_flake_ref() {
	printf 'git+file://%s?shallow=1\n' "${1// /%20}"
}

# The profile keeps each checkout's shell from garbage collection.
clapfig_shell_profile() {
	printf '%s/clapfig-default-shell\n' "$(git -C "$1" rev-parse --absolute-git-dir)"
}

# Matches the shellId that flake.nix hashes into CLAPFIG_NIX_SHELL.
clapfig_shell_id() {
	local hash=sha256sum
	command -v sha256sum >/dev/null || hash="shasum -a 256"
	cat "$1/flake.nix" "$1/flake.lock" "$1/rust-toolchain.toml" "$1/scripts/cache-env.sh" | $hash | awk '{print $1}'
}

# Returns when already inside the dev shell of the current inputs; otherwise
# re-runs SCRIPT in it, without shell startup files so they cannot reorder PATH.
clapfig_enter_nix_shell() {
	local repo=$1 script=$2 id nix
	shift 2
	id=$(clapfig_shell_id "$repo")
	[[ ${CLAPFIG_NIX_SHELL:-} == "$id" ]] && return 0
	if [[ ${CLAPFIG_NIX_ENTERING:-} == "$id" ]]; then
		echo "the dev shell of $repo did not set CLAPFIG_NIX_SHELL to $id; see flake.nix" >&2
		exit 1
	fi
	nix=$(clapfig_nix_bin) || exit 1
	CLAPFIG_NIX_ENTERING=$id exec "$nix" develop "$(clapfig_flake_ref "$repo")" \
		--profile "$(clapfig_shell_profile "$repo")" -c bash --norc --noprofile "$script" "$@"
}
