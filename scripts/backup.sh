#!/usr/bin/env bash
# Rakazo (Rust bins) backup: Postgres custom-format dump + appdata tar,
# checksummed and optionally age-encrypted, keeping the newest N snapshots.
#
# Adapted from the TS tree for the Rust deployment:
# - ~/projects/rakazo/scripts/backup.sh (staging/symlink guards, skip-homes)
# - ~/projects/rakazo/infra/compose/backup-prod.sh (custom-format dump,
#   SHA256SUMS completion marker, age recipients, keep-N pruning, flock)
#
# Env names are unchanged from TS. New/overridable knobs:
#   RAKAZO_BACKUP_ROOT            snapshot root (default: <repo>/backups)
#   RAKAZO_BACKUP_KEEP            verified snapshots to keep (default: 3)
#   RAKAZO_BACKUP_SKIP_HOMES=1    dump only; appdata.tgz is an empty archive
#   RAKAZO_BACKUP_AGE_RECIPIENTS  space-separated age public recipients
#   RAKAZO_BACKUP_AGE_RECIPIENTS_FILE  age recipients file (-R)
#   RAKAZO_BACKUP_ALLOW_PLAINTEXT=1    allow plaintext after encrypted runs
#   RAKAZO_BACKUP_COMPOSE_FILE    compose file; unset auto-detects
#                                 infra/compose/docker-compose.yml, else host mode
# Host mode (no compose file) reads DATABASE_URL and DATA_DIR from the
# environment, else from <repo>/.env (read, never sourced; simple quoting
# only — export the real values to override escape-heavy entries).
set -euo pipefail
umask 077

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STAMP="${1-$(date -u +%Y%m%dT%H%M%SZ)}"
[[ "${STAMP}" =~ ^[0-9]{8}T[0-9]{6}Z$ ]] || {
  echo "backup stamp must look like YYYYMMDDTHHMMSSZ (got: ${STAMP})" >&2
  exit 1
}
BACKUP_ROOT="${RAKAZO_BACKUP_ROOT:-${ROOT}/backups}"
KEEP="${RAKAZO_BACKUP_KEEP:-3}"
[[ "${KEEP}" =~ ^[1-9][0-9]*$ ]] || { echo "RAKAZO_BACKUP_KEEP must be a positive whole number" >&2; exit 1; }
SKIP_HOMES="${RAKAZO_BACKUP_SKIP_HOMES:-0}"
[[ "${SKIP_HOMES}" == "0" || "${SKIP_HOMES}" == "1" ]] || { echo "RAKAZO_BACKUP_SKIP_HOMES must be 0 or 1" >&2; exit 1; }

trim() {
  local value="$1"
  value="${value#"${value%%[![:space:]]*}"}"
  printf '%s' "${value%"${value##*[![:space:]]}"}"
}

# Last assignment for $1 in <repo>/.env wins, as in Compose. Read, never
# sourced. Double-quoted escapes are not decoded (see header).
read_env_setting() {
  local key="$1" file="${ROOT}/.env" line value=""
  [[ -r "${file}" ]] || return 0
  while IFS= read -r line || [[ -n "${line}" ]]; do
    line="$(trim "${line%$'\r'}")"
    [[ "${line}" != "export"[[:space:]]* ]] || line="$(trim "${line#export}")"
    [[ "${line}" == *=* && "$(trim "${line%%=*}")" == "${key}" ]] || continue
    value="$(trim "${line#*=}")"
    if [[ "${value:0:1}" == '"' && "${value:1}" == *'"'* ]]; then
      value="${value:1}"
      value="${value%%'"'*}"
    elif [[ "${value:0:1}" == "'" && "${value:1}" == *"'"* ]]; then
      value="${value:1}"
      value="${value%%"'"*}"
    else
      value="$(trim "${value%%[[:space:]]#*}")"
    fi
  done <"${file}"
  printf '%s' "${value}"
}

# Compose mode when a compose file is configured/found (container service
# names are unchanged: postgres/api/worker/supervisor); otherwise host
# mode against DATABASE_URL, for `cargo run` style deployments.
compose=()
COMPOSE_FILE_RAW="${RAKAZO_BACKUP_COMPOSE_FILE:-}"
if [[ -z "${COMPOSE_FILE_RAW}" && -f "${ROOT}/infra/compose/docker-compose.yml" ]]; then
  COMPOSE_FILE_RAW="infra/compose/docker-compose.yml"
fi
if [[ -n "${COMPOSE_FILE_RAW}" ]]; then
  case "${COMPOSE_FILE_RAW}" in
    /*) COMPOSE_FILE_PATH="${COMPOSE_FILE_RAW}" ;;
    *) COMPOSE_FILE_PATH="${ROOT}/${COMPOSE_FILE_RAW}" ;;
  esac
  [[ -f "${COMPOSE_FILE_PATH}" ]] || { echo "compose file not found: ${COMPOSE_FILE_PATH}" >&2; exit 1; }
  compose=(docker compose -f "${COMPOSE_FILE_PATH}")
  if [[ -f "${ROOT}/.env" ]]; then
    compose=(docker compose --env-file "${ROOT}/.env" -f "${COMPOSE_FILE_PATH}")
  fi
fi

DATABASE_URL="${DATABASE_URL:-}"
if ((${#compose[@]} == 0)); then
  [[ -n "${DATABASE_URL}" ]] || DATABASE_URL="$(read_env_setting DATABASE_URL)"
  [[ -n "${DATABASE_URL}" ]] || {
    echo "DATABASE_URL is not set and no compose file was found; export DATABASE_URL or set RAKAZO_BACKUP_COMPOSE_FILE" >&2
    exit 1
  }
fi

# Appdata source: DATA_DIR (env or .env), else <repo>/data, else the host
# path behind the api container's /data mount (named-volume deploys).
DATA_SRC="${DATA_DIR:-}"
[[ -n "${DATA_SRC}" ]] || DATA_SRC="$(read_env_setting DATA_DIR)"
if [[ -z "${DATA_SRC}" && -d "${ROOT}/data" ]]; then
  DATA_SRC="${ROOT}/data"
fi
if [[ -z "${DATA_SRC}" && ${#compose[@]} -gt 0 ]]; then
  api_id="$("${compose[@]}" ps -q api 2>/dev/null || true)"
  api_id="${api_id%%$'\n'*}"
  if [[ -n "${api_id}" ]]; then
    DATA_SRC="$(docker inspect "${api_id}" \
      --format '{{range .Mounts}}{{if eq .Destination "/data"}}{{.Source}}{{end}}{{end}}' 2>/dev/null || true)"
  fi
fi
if [[ "${SKIP_HOMES}" != "1" ]]; then
  [[ -n "${DATA_SRC}" ]] || {
    echo "appdata directory not found; set DATA_DIR or RAKAZO_BACKUP_SKIP_HOMES=1 to back up only the database" >&2
    exit 1
  }
  [[ ! -L "${DATA_SRC}" && -d "${DATA_SRC}" ]] || { echo "appdata must be a directory, not a symlink: ${DATA_SRC}" >&2; exit 1; }
fi
DATA_PARENT=""
DATA_BASE=""
if [[ -n "${DATA_SRC}" ]]; then
  DATA_SRC="${DATA_SRC%/}"
  [[ -n "${DATA_SRC}" && "${DATA_SRC}" != "/" ]] || { echo "appdata directory must not be the filesystem root" >&2; exit 1; }
  DATA_PARENT="$(dirname "${DATA_SRC}")"
  DATA_BASE="$(basename "${DATA_SRC}")"
  case "${DATA_BASE}" in
    ""|"."|"..") echo "appdata directory needs a plain basename: ${DATA_SRC}" >&2; exit 1 ;;
  esac
  case "${DATA_SRC}/" in
    "${BACKUP_ROOT}/"*) echo "appdata directory must not contain the backup root" >&2; exit 1 ;;
  esac
fi

[[ ! -L "${BACKUP_ROOT}" ]] || { echo "backup root must not be a symlink: ${BACKUP_ROOT}" >&2; exit 1; }
for tool in tar sha256sum du sync flock; do
  command -v "${tool}" >/dev/null || { echo "${tool} is required" >&2; exit 1; }
done
if ((${#compose[@]} == 0)); then
  for tool in pg_dump pg_restore; do
    command -v "${tool}" >/dev/null || { echo "${tool} is required in host mode" >&2; exit 1; }
  done
fi

install -d -m 700 "${BACKUP_ROOT}"
# One backup at a time, so pruning never removes a snapshot being written.
exec 8>"${BACKUP_ROOT}/.lock"
flock -n 8 || { echo "Another Rakazo backup is running" >&2; exit 1; }

# Encrypt every artifact to the configured age recipients when set. The
# private key never lives on this host; plaintext is streamed into age
# (and simultaneously into the verifier), so it never touches disk.
age_args=()
read -r -a recipients <<<"${RAKAZO_BACKUP_AGE_RECIPIENTS:-}"
for recipient in "${recipients[@]}"; do age_args+=(-r "${recipient}"); done
RECIPIENTS_FILE="${RAKAZO_BACKUP_AGE_RECIPIENTS_FILE:-}"
if [[ -n "${RECIPIENTS_FILE}" ]]; then
  [[ -r "${RECIPIENTS_FILE}" && -s "${RECIPIENTS_FILE}" ]] || {
    echo "RAKAZO_BACKUP_AGE_RECIPIENTS_FILE is not a readable, non-empty file" >&2; exit 1;
  }
  age_args+=(-R "${RECIPIENTS_FILE}")
fi
suffix=""
if ((${#age_args[@]})); then
  command -v age >/dev/null || { echo "age is required to encrypt backups" >&2; exit 1; }
  age --encrypt "${age_args[@]}" </dev/null >/dev/null || { echo "age rejected the backup recipients" >&2; exit 1; }
  suffix=".age"
fi
# Written after the first encrypted snapshot, so losing the recipient
# config later fails loudly instead of quietly falling back to plaintext.
ENCRYPTED_MARKER="${BACKUP_ROOT}/.encrypted"
if [[ -z "${suffix}" ]]; then
  if [[ -e "${ENCRYPTED_MARKER}" && "${RAKAZO_BACKUP_ALLOW_PLAINTEXT:-0}" != 1 ]]; then
    echo "Backups in ${BACKUP_ROOT} are encrypted; refusing to write plaintext. Set RAKAZO_BACKUP_AGE_RECIPIENTS, or RAKAZO_BACKUP_ALLOW_PLAINTEXT=1 to accept plaintext." >&2
    exit 1
  fi
  echo "WARNING: this backup is not encrypted. Set RAKAZO_BACKUP_AGE_RECIPIENTS to encrypt it." >&2
fi

SNAPSHOT_DIR="${BACKUP_ROOT}/${STAMP}"
[[ ! -e "${SNAPSHOT_DIR}" ]] || { echo "backup already exists: ${SNAPSHOT_DIR}" >&2; exit 1; }
mkdir -m 700 -- "${SNAPSHOT_DIR}"
# Never leave a partial snapshot behind: it uses space and looks like a backup.
verified=0
trap '[[ "${verified}" == 1 ]] || rm -rf -- "${SNAPSHOT_DIR}"' EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP

source_kb=0
if [[ "${SKIP_HOMES}" != "1" ]]; then
  source_kb="$(du -sk "${DATA_SRC}" | awk '{ print $1 }')"
fi
printf '%s\n' "${source_kb}" >"${SNAPSHOT_DIR}/SOURCE_SIZE_KB"

# Write stdin to $1, sealed to the age recipients when configured.
seal() {
  if [[ -n "${suffix}" ]]; then age --encrypt "${age_args[@]}" -o "$1"; else cat >"$1"; fi
}
dump_database() {
  if ((${#compose[@]})); then
    # shellcheck disable=SC2016 # $POSTGRES_* expand inside the postgres container
    "${compose[@]}" exec -T postgres sh -c \
      'exec pg_dump --format=custom --no-owner --no-privileges -U "$POSTGRES_USER" "$POSTGRES_DB"'
  else
    pg_dump --format=custom --no-owner --no-privileges "${DATABASE_URL}"
  fi
}
# Verifiers read the plaintext stream to its end, so verification needs
# no private key.
verify_database() {
  if ((${#compose[@]})); then
    "${compose[@]}" exec -T postgres sh -c 'pg_restore --list >/dev/null && cat >/dev/null'
  else
    pg_restore --list >/dev/null && cat >/dev/null
  fi
}
archive_appdata() {
  if [[ "${SKIP_HOMES}" == "1" ]]; then
    tar -czf - --files-from /dev/null
  else
    tar -czf - --numeric-owner -C "${DATA_PARENT}" "${DATA_BASE}"
  fi
}
verify_appdata() { tar -tzf - >/dev/null && cat >/dev/null; }

# capture NAME PRODUCER VERIFIER: stream PRODUCER into SNAPSHOT_DIR/NAME,
# sealed when encrypting, while VERIFIER reads the same plaintext through
# a pipe. Returns the producer's status; a failed write or verification
# returns at least 2. Callers use `||`, so errors are checked explicitly.
capture() {
  local file="${SNAPSHOT_DIR}/$1${suffix}" pipe="${SNAPSHOT_DIR}/.verify-$1" verifier status header=""
  mkfifo -m 600 -- "${pipe}" || return 2
  "$3" <"${pipe}" >/dev/null &
  verifier=$!
  (
    set +e
    "$2" | tee -- "${pipe}" | seal "${file}"
    pipe_status=("${PIPESTATUS[@]}")
    ((pipe_status[1] == 0 && pipe_status[2] == 0)) || exit 2
    exit "${pipe_status[0]}"
  )
  status=$?
  wait "${verifier}" || { echo "$1 failed verification" >&2; ((status > 1)) || status=2; }
  rm -f -- "${pipe}"
  if [[ -n "${suffix}" ]] && ((status <= 1)); then
    IFS= read -r header <"${file}" || true
    [[ "${header}" == "age-encryption.org/v1" ]] || { echo "$1 is not an age file" >&2; status=2; }
  fi
  return "${status}"
}

rc=0
capture rakazo.dump dump_database verify_database || rc=$?
((rc == 0)) || { echo "database dump failed with exit ${rc}" >&2; exit "${rc}"; }

# Bots write while this runs. GNU tar exits 1 for "file changed as we
# read it", which is expected on a live system and still yields a usable
# archive; only a fatal error (2) fails the backup.
rc=0
capture appdata.tgz archive_appdata verify_appdata || rc=$?
if [[ "${rc}" -eq 1 ]]; then
  echo "WARNING: appdata changed while archiving; archive kept" >&2
elif [[ "${rc}" -gt 1 ]]; then
  echo "appdata archive failed with exit ${rc}" >&2
  exit "${rc}"
fi

(cd "${SNAPSHOT_DIR}" && sha256sum "rakazo.dump${suffix}" "appdata.tgz${suffix}" SOURCE_SIZE_KB >SHA256SUMS.pending)
chmod 600 "${SNAPSHOT_DIR}"/*
sync -- "${SNAPSHOT_DIR}"/*
# Publish the completion marker only after every checksum is written.
mv "${SNAPSHOT_DIR}/SHA256SUMS.pending" "${SNAPSHOT_DIR}/SHA256SUMS"
sync -- "${SNAPSHOT_DIR}"

verified=1
if [[ -n "${suffix}" ]]; then : >"${ENCRYPTED_MARKER}"; fi

# Keep the newest KEEP verified snapshots and drop the rest, including
# partials from failed runs. Only stamp-named directories are ever
# listed or removed, and never the snapshot just written.
snapshots() {
  find "${BACKUP_ROOT}" -mindepth 1 -maxdepth 1 -type d -regextype posix-extended \
    -regex '.*/[0-9]{8}T[0-9]{6}Z' -print | sort -r
}
kept=0
while read -r dir; do
  [[ -n "${dir}" ]] || continue
  if [[ "${dir}" == "${SNAPSHOT_DIR}" ]]; then
    kept=$((kept + 1))
  elif [[ -f "${dir}/SHA256SUMS" ]] && ((kept < KEEP)); then
    kept=$((kept + 1))
  else
    rm -rf -- "${dir}"
  fi
done < <(snapshots)

echo "Verified Rakazo backup written to ${SNAPSHOT_DIR}"
