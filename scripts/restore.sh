#!/usr/bin/env bash
# Rakazo (Rust bins) restore: verify checksums, decrypt when needed,
# pg_restore the custom-format dump, then swap the appdata tree back,
# keeping the previous tree beside the target for manual rollback.
#
# Adapted from the TS tree for the Rust deployment:
# - ~/projects/rakazo/scripts/restore.sh (member validation, stop/start,
#   previous-data preservation)
# - ~/projects/rakazo/infra/compose/backup-prod.sh (dump/appdata names,
#   age encryption; see also backup-drill.sh for the verify-only flow)
#
# Usage: scripts/restore.sh <snapshot-dir>
# Env names are unchanged from TS. Overrides:
#   RAKAZO_RESTORE_AGE_IDENTITY_FILE (or RAKAZO_BACKUP_AGE_IDENTITY_FILE)
#     age private identity file, required for .age snapshots
#   RAKAZO_BACKUP_COMPOSE_FILE  compose file; unset auto-detects
#     infra/compose/docker-compose.yml, else host mode via DATABASE_URL
#   DATA_DIR  host appdata directory (default: <repo>/data; env or .env)
set -euo pipefail
umask 077

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="${1:?usage: restore.sh <snapshot-dir>}"
[[ -d "${SRC}" && ! -L "${SRC}" ]] || { echo "snapshot must be a directory, not a symlink: ${SRC}" >&2; exit 1; }
[[ -f "${SRC}/SHA256SUMS" ]] || { echo "missing SHA256SUMS; refusing unverified snapshot: ${SRC}" >&2; exit 1; }

trim() {
  local value="$1"
  value="${value#"${value%%[![:space:]]*}"}"
  printf '%s' "${value%"${value##*[![:space:]]}"}"
}

# Last assignment for $1 in <repo>/.env wins, as in Compose. Read, never
# sourced. Double-quoted escapes are not decoded (see backup.sh).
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

# Resolve dump/appdata artifacts (plain or age-sealed) and verify first.
dump_suffix=""
if [[ -f "${SRC}/rakazo.dump.age" ]]; then
  dump_suffix=".age"
elif [[ -f "${SRC}/rakazo.dump" ]]; then
  dump_suffix=""
else
  echo "missing rakazo.dump[.age] in ${SRC}" >&2
  exit 1
fi
appdata_suffix=""
if [[ -f "${SRC}/appdata.tgz.age" ]]; then
  appdata_suffix=".age"
elif [[ -f "${SRC}/appdata.tgz" ]]; then
  appdata_suffix=""
else
  echo "missing appdata.tgz[.age] in ${SRC}" >&2
  exit 1
fi
[[ ! -L "${SRC}/rakazo.dump${dump_suffix}" ]] || { echo "dump must not be a symlink" >&2; exit 1; }
[[ ! -L "${SRC}/appdata.tgz${appdata_suffix}" ]] || { echo "appdata archive must not be a symlink" >&2; exit 1; }

for tool in tar sha256sum; do
  command -v "${tool}" >/dev/null || { echo "${tool} is required" >&2; exit 1; }
done
(cd "${SRC}" && sha256sum --check --quiet SHA256SUMS) || {
  echo "SHA256SUMS check failed for ${SRC}" >&2
  exit 1
}

IDENTITY="${RAKAZO_RESTORE_AGE_IDENTITY_FILE:-${RAKAZO_BACKUP_AGE_IDENTITY_FILE:-}}"
if [[ -n "${dump_suffix}" || -n "${appdata_suffix}" ]]; then
  command -v age >/dev/null || { echo "age is required to decrypt this snapshot" >&2; exit 1; }
  [[ -n "${IDENTITY}" && -r "${IDENTITY}" ]] || {
    echo "set RAKAZO_RESTORE_AGE_IDENTITY_FILE to the age identity file for this encrypted snapshot" >&2
    exit 1
  }
fi

decrypt_file() {
  # decrypt_file PATH SUFFIX: stream the plaintext of PATH to stdout.
  if [[ -n "$2" ]]; then
    age --decrypt -i "${IDENTITY}" "$1"
  else
    cat "$1"
  fi
}

# Compose mode when a compose file is configured/found (service names
# unchanged: postgres/api/worker/supervisor); otherwise host mode.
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
  command -v pg_restore >/dev/null || { echo "pg_restore is required in host mode" >&2; exit 1; }
fi

# Appdata target mirrors backup.sh: DATA_DIR (env or .env), else <repo>/data.
# The archive's single top-level entry must be its basename.
DATA_DIR_TARGET="${DATA_DIR:-}"
[[ -n "${DATA_DIR_TARGET}" ]] || DATA_DIR_TARGET="$(read_env_setting DATA_DIR)"
[[ -n "${DATA_DIR_TARGET}" ]] || DATA_DIR_TARGET="${ROOT}/data"
DATA_DIR_TARGET="${DATA_DIR_TARGET%/}"
[[ ! -L "${DATA_DIR_TARGET}" && ( ! -e "${DATA_DIR_TARGET}" || -d "${DATA_DIR_TARGET}" ) ]] || {
  echo "data target must be a directory, not a symlink: ${DATA_DIR_TARGET}" >&2
  exit 1
}
DATA_TOP="$(basename "${DATA_DIR_TARGET}")"
case "${DATA_TOP}" in
  ""|"."|"..") echo "data target needs a plain basename: ${DATA_DIR_TARGET}" >&2; exit 1 ;;
esac

STAGE=""
STOP_ON_FAILURE=0
cleanup() {
  local status=$?
  trap - EXIT
  trap '' HUP INT TERM
  if ((STOP_ON_FAILURE)) && ((${#compose[@]})); then
    "${compose[@]}" stop api worker supervisor || true
  fi
  if [[ -n "${STAGE}" ]]; then rm -rf -- "${STAGE}" || true; fi
  exit "${status}"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Validate and stage the appdata archive before touching anything live.
# An empty archive (RAKAZO_BACKUP_SKIP_HOMES=1 backup) leaves data as-is.
STAGE="$(mktemp -d "${ROOT}/.restore.XXXXXX")"
decrypt_file "${SRC}/appdata.tgz${appdata_suffix}" "${appdata_suffix}" | tar -tzf - >"${STAGE}/members"
if [[ -s "${STAGE}/members" ]]; then
  while IFS= read -r member; do
    case "${member}" in
      "${DATA_TOP}"|"${DATA_TOP}"/*) ;;
      *) echo "appdata archive contains a path outside ${DATA_TOP}" >&2; exit 1 ;;
    esac
    case "/${member}/" in
      */../*) echo "appdata archive contains a parent path" >&2; exit 1 ;;
    esac
  done <"${STAGE}/members"
  decrypt_file "${SRC}/appdata.tgz${appdata_suffix}" "${appdata_suffix}" | tar -xzf - -C "${STAGE}"
  [[ ! -L "${STAGE}/${DATA_TOP}" && -d "${STAGE}/${DATA_TOP}" ]] || {
    echo "appdata archive must contain a ${DATA_TOP} directory, not a symlink" >&2
    exit 1
  }
else
  echo "WARNING: appdata archive is empty (dump-only backup); current data will be left in place" >&2
fi

STOP_ON_FAILURE=1
if ((${#compose[@]})); then
  "${compose[@]}" stop api worker supervisor
  wait_for_postgres() {
    "${compose[@]}" up -d postgres || return $?
    local deadline=$((SECONDS + 60))
    # shellcheck disable=SC2016 # $POSTGRES_* expand inside the postgres container
    until "${compose[@]}" exec -T postgres sh -c \
      'exec pg_isready -q -h 127.0.0.1 -t 1 -U "$POSTGRES_USER" -d "$POSTGRES_DB"' 2>/dev/null; do
      if ((SECONDS >= deadline)); then
        echo "Timed out waiting for Postgres after 60 seconds." >&2
        return 1
      fi
      sleep 1
    done
  }
  wait_for_postgres || {
    status=$?
    printf 'Postgres failed to become healthy. Check logs with:' >&2
    printf ' %q' "${compose[@]}" logs postgres >&2
    printf '\n' >&2
    exit "${status}"
  }
fi

# Restore the database before swapping files or starting the application.
# --no-owner/--no-privileges: dumps carry no role grants to recreate.
restore_database() {
  if ((${#compose[@]})); then
    # shellcheck disable=SC2016 # $POSTGRES_* expand inside the postgres container
    "${compose[@]}" exec -T postgres sh -c \
      'exec pg_restore --clean --if-exists --no-owner --no-privileges -U "$POSTGRES_USER" -d "$POSTGRES_DB"'
  else
    pg_restore --clean --if-exists --no-owner --no-privileges --dbname="${DATABASE_URL}"
  fi
}
decrypt_file "${SRC}/rakazo.dump${dump_suffix}" "${dump_suffix}" | restore_database

if [[ -d "${STAGE}/${DATA_TOP}" ]]; then
  if [[ -e "${DATA_DIR_TARGET}" ]]; then
    ROLLBACK="$(mktemp -d "$(dirname "${DATA_DIR_TARGET}")/.data.rollback.XXXXXX")"
    mv "${DATA_DIR_TARGET}" "${ROLLBACK}/${DATA_TOP}"
    echo "Previous data preserved at ${ROLLBACK}/${DATA_TOP}"
  fi
  mv "${STAGE}/${DATA_TOP}" "${DATA_DIR_TARGET}"
fi

if ((${#compose[@]})); then
  "${compose[@]}" up -d
fi
STOP_ON_FAILURE=0
echo "Restore complete from ${SRC}"
