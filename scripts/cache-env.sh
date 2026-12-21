# shellcheck shell=bash
# Sourced by the dev shell (nix develop and direnv). Cargo runs rustc through
# sccache (.cargo/config.toml); this chooses where sccache keeps its outputs.
# A machine with a local cache disk uses it: SCCACHE_DIR from the environment,
# or from the dev-device settings when the session did not inherit them.
# Every other machine, CI included, uses the shared Cloudflare R2 bucket.

clapfig_device_env=/Volumes/code/projects/dotfiles/devdevice/env.sh

# Exports the R2 credential that sccache's S3 backend reads. CI passes it as
# SCCACHE_R2_KEY, base64 of a JSON object with access_key_id and
# secret_access_key; a workstation reads the same secret from Doppler.
clapfig_export_r2_key() {
	local key id secret
	if [[ -n ${SCCACHE_R2_KEY:-} ]]; then
		key=$SCCACHE_R2_KEY
	elif ! key=$(doppler secrets get SCCACHE_R2_KEY --project github --config prd --plain) || [[ -z $key ]]; then
		echo "cache-env: no R2 credential for sccache; set SCCACHE_R2_KEY or sign in to Doppler" >&2
		return 1
	fi
	if ! key=$(printf '%s' "$key" | base64 --decode) ||
		! id=$(jq -er '.access_key_id | strings | select(length > 0)' <<<"$key" 2>/dev/null) ||
		! secret=$(jq -er '.secret_access_key | strings | select(length > 0)' <<<"$key" 2>/dev/null); then
		echo "cache-env: SCCACHE_R2_KEY is not base64 JSON with access_key_id and secret_access_key" >&2
		return 1
	fi
	export AWS_ACCESS_KEY_ID=$id AWS_SECRET_ACCESS_KEY=$secret
}

clapfig_server_listening() {
	(exec 3<>"/dev/tcp/127.0.0.1/$SCCACHE_SERVER_PORT") 2>/dev/null
}

# Succeeds when the server on this port reports storage containing EXPECTED
# and, when MODE is given, that effective cache mode.
clapfig_server_uses() {
	local stats
	stats=$(sccache --show-stats --stats-format=json 2>/dev/null) || return 1
	[[ $(jq -r '.cache_location // empty' <<<"$stats") == *"$1"* ]] || return 1
	[[ -z ${2:-} || $(jq -r '.effective_cache_mode // empty' <<<"$stats") == "$2" ]]
}

if [[ -z ${SCCACHE_DIR:-} && -z ${CI:-} && -r $clapfig_device_env ]]; then
	# shellcheck source=/dev/null
	SCCACHE_DIR=$(. "$clapfig_device_env" && printf '%s' "${SCCACHE_DIR:-}")
	# shellcheck source=/dev/null
	SCCACHE_CACHE_SIZE=${SCCACHE_CACHE_SIZE:-$(. "$clapfig_device_env" && printf '%s' "${SCCACHE_CACHE_SIZE:-}")}
fi

if [[ -n ${SCCACHE_DIR:-} && -d $SCCACHE_DIR && -w $SCCACHE_DIR ]]; then
	export SCCACHE_DIR
	# sccache reads only a one-letter unit: 100GB would fall back to 10 GiB.
	if [[ ${SCCACHE_CACHE_SIZE:-} =~ ^[0-9]+[kKmMgGtT][bB]$ ]]; then
		SCCACHE_CACHE_SIZE=${SCCACHE_CACHE_SIZE%?}
	fi
	if [[ -n ${SCCACHE_CACHE_SIZE:-} ]]; then
		export SCCACHE_CACHE_SIZE
	else
		unset SCCACHE_CACHE_SIZE
	fi
	# The first compiler request starts the workstation daemon at this endpoint.
	# Drop an inherited cloud daemon port when switching to disk storage, and
	# the AWS variables, which hold the R2 credential only when the cloud
	# configuration was inherited; a developer's own are kept.
	if [[ -n ${SCCACHE_BUCKET:-} ]]; then
		if [[ ${SCCACHE_SERVER_PORT:-} == "${PROJECT_R2_SCCACHE_PORT:-4290}" ]]; then
			unset SCCACHE_SERVER_PORT
		fi
		unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
	fi
	unset PROJECT_R2_SCCACHE_PORT
	unset SCCACHE_BUCKET SCCACHE_ENDPOINT SCCACHE_REGION "${!SCCACHE_S3_@}"
	if [[ -n ${SCCACHE_SERVER_UDS:-} ]]; then
		unset SCCACHE_SERVER_PORT
	else
		export SCCACHE_SERVER_PORT=${SCCACHE_SERVER_PORT:-4226}
	fi
else
	unset SCCACHE_DIR SCCACHE_CACHE_SIZE SCCACHE_SERVER_UDS
	export SCCACHE_BUCKET=sccache
	export SCCACHE_ENDPOINT=https://cd0cd119b809bc72c7b0f428db18c7cf.r2.cloudflarestorage.com
	export SCCACHE_REGION=auto
	export SCCACHE_S3_KEY_PREFIX=arthur-debert/clapfig
	export SCCACHE_SERVER_PORT=4290
	export PROJECT_R2_SCCACHE_PORT=$SCCACHE_SERVER_PORT
	clapfig_export_r2_key || return 1
	unset SCCACHE_R2_KEY
	# Start the server here and accept it only once it reports the R2 store
	# read-write, retrying with backoff.
	clapfig_r2_location="s3, name: $SCCACHE_BUCKET, prefix: /$SCCACHE_S3_KEY_PREFIX/"
	for clapfig_attempt in 1 2 3 4 5 6; do
		if clapfig_server_listening; then
			clapfig_server_uses "$clapfig_r2_location" ReadWrite && break
			sccache --stop-server >/dev/null 2>&1 || true
		fi
		if ((clapfig_attempt == 6)); then
			echo "cache-env: the sccache server could not write to R2 ($clapfig_r2_location)" >&2
			return 1
		fi
		((clapfig_attempt == 1)) || sleep $((1 << (clapfig_attempt - 2)))
		sccache --start-server >/dev/null 2>&1 || true
	done
	unset clapfig_attempt clapfig_r2_location
fi
