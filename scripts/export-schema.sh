#!/usr/bin/env bash
# Export the TS-migrated base schema to crates/db/migrations/0001_base.sql
# and refresh the generated BASE_TS_* block in crates/db/src/schema_export.rs
# (OPS-1 B1-B4, B6, B7). Coordinator-only: the source database must be a
# fresh TS `pnpm db:deploy` database; an empty _prisma_migrations aborts.
#
# Usage: DATABASE_URL=... scripts/export-schema.sh [sql-out] [rs-out]
# The URL comes from the environment (DATABASE_MIGRATION_URL wins) and is
# never printed. Exit codes: 0 written, 1 usage/env/tool/fingerprint
# failure, 2 dump or verification failure. On any failure the previous
# outputs stay untouched (both files are written via temp files + mv).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SQL_OUT="${1:-$ROOT/crates/db/migrations/0001_base.sql}"
RS_OUT="${2:-$ROOT/crates/db/src/schema_export.rs}"

URL="${DATABASE_MIGRATION_URL:-${DATABASE_URL:-}}"
if [ -z "$URL" ]; then
  echo "export-schema: DATABASE_URL (or DATABASE_MIGRATION_URL) must be set" >&2
  exit 1
fi

for tool in pg_dump psql python3; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "export-schema: $tool not found on PATH" >&2
    exit 1
  fi
done

DUMP_MAJOR="$(pg_dump --version | grep -oE '[0-9]+' | head -n 1)"
if [ "${DUMP_MAJOR:-0}" -lt 18 ]; then
  echo "export-schema: pg_dump >= 18 required (found ${DUMP_MAJOR:-unknown})" >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Finished, not rolled back, ordered by name (transfer-selection.ts:123-131).
if ! psql "$URL" -At -F' ' -v ON_ERROR_STOP=1 -c \
  "SELECT migration_name, checksum FROM _prisma_migrations WHERE finished_at IS NOT NULL AND rolled_back_at IS NULL ORDER BY migration_name COLLATE \"C\"" \
  > "$TMP/list.txt" 2> "$TMP/psql.err"; then
  echo "export-schema: fingerprint query failed (is this a TS-migrated database?)" >&2
  exit 1
fi
if [ ! -s "$TMP/list.txt" ]; then
  echo "export-schema: _prisma_migrations has no finished rows; refusing to fingerprint" >&2
  exit 1
fi

fingerprint="$(python3 - "$TMP/list.txt" <<'PY'
import hashlib, sys
lines = [line.rstrip("\n") for line in open(sys.argv[1])]
print(hashlib.sha256("\n".join(lines).encode()).hexdigest())
PY
)"
last_migration="$(tail -n 1 "$TMP/list.txt" | cut -d' ' -f1)"

count_query() {
  psql "$URL" -At -v ON_ERROR_STOP=1 -c "$1"
}
EXCLUDED="('_prisma_migrations', '_deferred_migrations', 'rakazo_schema_migrations')"
SCHEMAS="('public', 'rakazo_private')"
tables="$(count_query "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND n.nspname IN $SCHEMAS AND c.relname NOT IN $EXCLUDED")"
policies="$(count_query "SELECT count(*) FROM pg_policies WHERE schemaname IN $SCHEMAS AND tablename NOT IN $EXCLUDED")"
triggers="$(count_query "SELECT count(*) FROM pg_trigger tg JOIN pg_class c ON c.oid = tg.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE NOT tg.tgisinternal AND n.nspname IN $SCHEMAS AND c.relname NOT IN $EXCLUDED")"
functions="$(count_query "SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname IN $SCHEMAS")"
foreign_keys="$(count_query "SELECT count(*) FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE con.contype = 'f' AND n.nspname IN $SCHEMAS AND c.relname NOT IN $EXCLUDED")"
for value in "$tables" "$policies" "$triggers" "$functions" "$foreign_keys"; do
  case "$value" in
    ''|*[!0-9]*) echo "export-schema: count query returned a non-number" >&2; exit 1 ;;
  esac
done

if ! pg_dump --schema-only --no-owner --no-privileges \
  --schema=public --schema=rakazo_private \
  --exclude-table=_prisma_migrations --exclude-table=_deferred_migrations \
  "$URL" > "$TMP/dump.sql" 2> "$TMP/pgdump.err"; then
  echo "export-schema: pg_dump failed" >&2
  exit 2
fi

# Strip psql meta-commands (B6), pg_dump session SETs, comments, grants,
# owner clauses, and CREATE SCHEMA public (a fresh database already has
# it; creating it inside the apply transaction would abort). The head
# below installs the one SET the base needs, scoped to the apply txn.
grep -vE '^\\|^SET |^SELECT pg_catalog\.set_config\(.search_path., .., false\);$|^-- |^GRANT |^REVOKE |^ALTER .* OWNER TO .+;$|^CREATE SCHEMA public;$|^COMMENT ON SCHEMA public IS .standard public schema.;$' "$TMP/dump.sql" > "$TMP/body.sql" || true

# Post-filter gate (OPS-1 W5): no forbidden line may survive into the body.
if grep -qE '^\\\\|^SET |^SELECT pg_catalog\.set_config\(.search_path., .., false\);$|^GRANT |^REVOKE |^ALTER .* OWNER TO |^CREATE SCHEMA public;$' "$TMP/body.sql"; then
  echo "export-schema: filtered dump still contains a forbidden line; refusing to publish" >&2
  exit 2
fi

check_count() {
  local expected="$1" pattern="$2" label="$3"
  local actual
  actual="$(grep -cE "$pattern" "$TMP/body.sql" || true)"
  if [ "$actual" != "$expected" ]; then
    echo "export-schema: verification mismatch for $label: database says $expected, dump text says $actual" >&2
    exit 2
  fi
}
check_count "$tables" '^CREATE TABLE ' tables
check_count "$policies" '^CREATE POLICY ' policies
check_count "$triggers" '^CREATE TRIGGER ' triggers
check_count "$functions" '^CREATE FUNCTION ' functions
check_count "$foreign_keys" 'FOREIGN KEY' foreign_keys

{
  echo "-- TS-base: $last_migration"
  echo "-- TS-fingerprint: $fingerprint"
  echo "-- TS-counts: tables=$tables policies=$policies triggers=$triggers functions=$functions foreign_keys=$foreign_keys"
  cat <<'HEAD'
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rakazo_app') THEN
        BEGIN
            CREATE ROLE rakazo_app NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        EXCEPTION WHEN insufficient_privilege THEN
            RAISE EXCEPTION 'Could not create role rakazo_app; the migration role needs CREATEROLE, or create it NOLOGIN NOBYPASSRLS yourself';
        END;
    END IF;
END $$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;

SET check_function_bodies = false;

HEAD
  cat "$TMP/body.sql"
} > "$TMP/new.sql"

python3 - "$RS_OUT" "$TMP/list.txt" "$fingerprint" "$tables" "$policies" "$triggers" "$functions" "$foreign_keys" "$TMP/new.rs" <<'PY'
import sys

rs_path, list_path, fingerprint, tables, policies, triggers, functions, fks, out_path = sys.argv[1:10]
text = open(rs_path).read()
pairs = []
for line in open(list_path):
    name, checksum = line.rstrip("\n").split(" ", 1)
    pairs.append((name, checksum))
last = pairs[-1][0]

entries = ",\n".join(f'    ("{n}", "{c}")' for n, c in pairs)
block = f'''// === BEGIN GENERATED BASE_TS (scripts/export-schema.sh; do not hand-edit) ===
/// Last finished TS migration in the base dump (OPS-1 B4).
pub const BASE_TS_MIGRATION: &str = "{last}";
/// SHA-256 hex over "<name> <checksum>" lines joined by \\n, no trailing newline. (OPS-1 B4)
pub const BASE_TS_FINGERPRINT: &str = "{fingerprint}";
/// Tables in public+rakazo_private excluding migration-history tables.
pub const BASE_TS_TABLE_COUNT: usize = {tables};
pub const BASE_TS_POLICY_COUNT: usize = {policies};
pub const BASE_TS_TRIGGER_COUNT: usize = {triggers};
pub const BASE_TS_FUNCTION_COUNT: usize = {functions};
pub const BASE_TS_FOREIGN_KEY_COUNT: usize = {fks};
/// All finished, non-rolled-back TS migrations ordered by name: (migration_name, checksum).
pub const BASE_TS_MIGRATIONS: &[(&str, &str)] = &[
{entries}
];
pub const BASE_TS_MIGRATION_COUNT: usize = BASE_TS_MIGRATIONS.len();
// === END GENERATED BASE_TS ==='''

begin = "// === BEGIN GENERATED BASE_TS"
end = "// === END GENERATED BASE_TS ==="
if begin in text and end in text:
    head, rest = text.split(begin, 1)
    _, tail = rest.split(end, 1)
    text = head + block + tail
else:
    anchor = 'pub const BASE_SCHEMA_SQL'
    idx = text.index(anchor)
    line_end = text.index("\n", idx)
    text = text[: line_end + 1] + "\n" + block + "\n" + text[line_end + 1 :]
    text = text.replace(
        "pub const BASE_TABLE_COUNT: usize = 182;",
        "pub const BASE_TABLE_COUNT: usize = BASE_TS_TABLE_COUNT;",
    )

open(out_path, "w").write(text)
PY

mv "$TMP/new.sql" "$SQL_OUT"
mv "$TMP/new.rs" "$RS_OUT"
echo "wrote $SQL_OUT: tables=$tables policies=$policies triggers=$triggers functions=$functions foreign_keys=$foreign_keys fingerprint=${fingerprint:0:12}"
