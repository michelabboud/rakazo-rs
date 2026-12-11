#!/usr/bin/env python3
"""TS source: ~/projects/rakazo/packages/db/prisma/schema.prisma

Export the Prisma schema to a base SQL DDL file for the Rust (SQLx) port.

One CREATE TABLE per Prisma model, using its @@map table name, with mapped
column names (Prisma field names), primary keys (@id / @@id), @@unique
constraints, @@index indexes, and basic Postgres column types. Foreign keys
are intentionally omitted from this base file (basic parity, like the real
Prisma migrations ordering problem); cuid()/uuid() defaults stay app-side,
as in Prisma, and @updatedAt has no database default, as in the TS migrations.

Usage: python3 scripts/export-schema.py [--schema PATH] [--out PATH]
Defaults read the TS schema and write crates/db/migrations/0001_base.sql.
"""

import argparse
import re
import sys
from pathlib import Path

SCALAR_TYPES = {
    "String": "TEXT",
    "Int": "INTEGER",
    "BigInt": "BIGINT",
    "Float": "DOUBLE PRECISION",
    "Boolean": "BOOLEAN",
    "DateTime": "TIMESTAMPTZ",
    "Json": "JSONB",
    "Bytes": "BYTEA",
    "Decimal": "NUMERIC",
}


def strip_comments(text: str) -> str:
    """Remove //, /// and /* */ comments that sit outside string literals."""
    out, i, n = [], 0, len(text)
    while i < n:
        c = text[i]
        if c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            out.append(text[i : j + 1])
            i = j + 1
        elif text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j < 0 else j
        elif text.startswith("/*", i):
            j = text.find("*/", i)
            i = n if j < 0 else j + 2
        else:
            out.append(c)
            i += 1
    return "".join(out)


def find_blocks(text: str):
    """Yield (kind, name, body) for each top-level model/enum block."""
    for m in re.finditer(r"\b(model|enum)\s+(\w+)\s*\{", text):
        depth, i = 1, m.end()
        while i < len(text) and depth:
            if text[i] == '"':
                i += 1
                while i < len(text) and text[i] != '"':
                    i += 2 if text[i] == "\\" else 1
            elif text[i] == "{":
                depth += 1
            elif text[i] == "}":
                depth -= 1
            i += 1
        yield m.group(1), m.group(2), text[m.end() : i - 1]


def balanced(text: str, start: int) -> str:
    """Return the inside of the parenthesised group starting at text[start]=='('."""
    depth = 0
    for i in range(start, len(text)):
        if text[i] == '"':
            j = i + 1
            while j < len(text) and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            continue
        if text[i] == "(":
            depth += 1
        elif text[i] == ")":
            depth -= 1
            if depth == 0:
                return text[start + 1 : i]
    return text[start + 1 :]


def ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def sql_string(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def field_list(spec: str) -> list[str]:
    m = re.search(r"\[([^\]]*)\]", spec)
    if not m:
        return []
    fields = []
    for f in m.group(1).split(","):
        # Prisma allows per-field args like decidedAt(sort: Desc); drop them.
        f = f.split("(", 1)[0].strip().strip('"')
        if f:
            fields.append(f)
    return fields


def mapped_name(spec: str):
    m = re.search(r'map\s*:\s*"([^"]+)"', spec)
    return m.group(1) if m else None


def pg_type(base: str, attrs: str, enums: dict) -> str:
    m = re.search(r"@db\.(\w+)(?:\(([^)]*)\))?", attrs)
    if m:
        kind, arg = m.group(1), m.group(2)
        if kind == "VarChar" and arg:
            return f"VARCHAR({arg})"
        if kind == "Text":
            return "TEXT"
        if kind == "Timestamptz":
            return "TIMESTAMPTZ"
    if base in enums:
        return ident(base)
    return SCALAR_TYPES[base]


def default_sql(raw: str, base: str, is_list: bool, enums: dict, pg: str):
    """Map a Prisma @default(...) body to a Postgres DEFAULT, or None to omit."""
    raw = raw.strip()
    if raw in ("cuid()", "uuid()", "autoincrement()"):
        return None
    if raw == "now()":
        return "now()"
    if raw.startswith("dbgenerated("):
        return balanced(raw, raw.index("(")).strip()
    if raw.startswith('"'):
        value = raw[1:-1].replace('\\"', '"').replace("\\\\", "\\")
        if base == "Json" and not is_list:
            return f"{sql_string(value)}::JSONB"
        if is_list:
            return f"ARRAY[]::{pg}"
        if base in enums:
            return f"{sql_string(value)}::{ident(base)}"
        return sql_string(value)
    if raw == "[]":
        return f"'[]'::JSONB" if base == "Json" else f"ARRAY[]::{pg}"
    if raw == "{}":
        return "'{}'::JSONB"
    if raw in ("true", "false"):
        return raw.upper()
    if base in enums:
        return f"{sql_string(raw)}::{ident(base)}"
    if re.fullmatch(r"-?[\d._eE+-]+", raw):
        return raw.replace("_", "")
    return None


def convert(schema_path: Path, out_path: Path) -> tuple[int, int, int]:
    text = strip_comments(schema_path.read_text())
    blocks = list(find_blocks(text))
    models = {name: body for kind, name, body in blocks if kind == "model"}
    enums = {
        name: re.findall(r"^\s*(\w+)", body, re.M)
        for kind, name, body in blocks
        if kind == "enum"
    }
    tables, indexes, used_index_names = [], [], set()
    for name, body in models.items():
        table = name
        pk_fields, uniques, index_specs = [], [], []
        columns = []
        for line in body.splitlines():
            line = line.strip()
            if not line:
                continue
            if line.startswith("@@map"):
                m = re.search(r'"([^"]+)"', line)
                if m:
                    table = m.group(1)
                continue
            if line.startswith("@@id"):
                pk_fields = field_list(line)
                continue
            if line.startswith("@@unique"):
                uniques.append((field_list(line), mapped_name(line)))
                continue
            if line.startswith("@@index"):
                index_specs.append((field_list(line), mapped_name(line)))
                continue
            if line.startswith("@@"):
                continue
            parts = line.split(None, 2)
            if len(parts) < 2:
                continue
            fname, ftype = parts[0], parts[1]
            attrs = parts[2] if len(parts) > 2 else ""
            optional = ftype.endswith("?")
            core = ftype.rstrip("?")
            is_list = core.endswith("[]")
            base = core.removesuffix("[]")
            if base in models:
                continue  # relation field: FK scalars are separate fields
            if base not in SCALAR_TYPES and base not in enums:
                print(f"warning: skipping unknown field {name}.{fname}: {ftype}", file=sys.stderr)
                continue
            pg = pg_type(base, attrs, enums)
            if is_list:
                pg = f"{pg}[]"
            nullable = optional or "@optional" in attrs
            pieces = [ident(fname), pg]
            if not nullable:
                pieces.append("NOT NULL")
            dm = re.search(r"@default\(", attrs)
            if dm:
                d = default_sql(balanced(attrs, attrs.index("(", dm.start())), base, is_list, enums, pg)
                if d:
                    pieces.append(f"DEFAULT {d}")
            if "@unique" in attrs:
                pieces.append("UNIQUE")
            columns.append("  " + " ".join(pieces))
            if "@id" in attrs:
                pk_fields.append(fname)
        constraints = []
        if pk_fields:
            constraints.append(
                f'  CONSTRAINT {ident(table + "_pkey")} PRIMARY KEY '
                f'({", ".join(ident(f) for f in pk_fields)})'
            )
        for cols, cname in uniques:
            cname = cname or f"{table}_{'_'.join(cols)}_key"
            constraints.append(
                f"  CONSTRAINT {ident(cname)} UNIQUE ({', '.join(ident(c) for c in cols)})"
            )
        all_lines = columns + constraints
        tables.append(f'CREATE TABLE {ident(table)} (\n' + ",\n".join(all_lines) + "\n);")
        for cols, iname in index_specs:
            iname = iname or f"{table}_{'_'.join(cols)}_idx"
            base_name, suffix = iname, 2
            while iname in used_index_names:
                iname = f"{base_name}_{suffix}"
                suffix += 1
            used_index_names.add(iname)
            indexes.append(
                f'CREATE INDEX {ident(iname)} ON {ident(table)} '
                f'({", ".join(ident(c) for c in cols)});'
            )
    header = [
        "-- Generated by scripts/export-schema.py from the TS Prisma schema.",
        f"-- TS source: {schema_path}",
        f"-- Tables: {len(tables)} (one CREATE TABLE per Prisma model, @@map names).",
        "-- Basic parity: PKs, @@unique, @@index, column types/defaults. No FKs.",
        "",
    ]
    enum_ddl = [
        f"CREATE TYPE {ident(ename)} AS ENUM ({', '.join(sql_string(v) for v in values)});"
        for ename, values in enums.items()
        if values
    ]
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(header + enum_ddl + [""] + tables + [""] + indexes) + "\n")
    return len(tables), len(indexes), len(enum_ddl)


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--schema",
        type=Path,
        default=Path.home() / "projects/rakazo/packages/db/prisma/schema.prisma",
    )
    ap.add_argument("--out", type=Path, default=root / "crates/db/migrations/0001_base.sql")
    args = ap.parse_args()
    tables, indexes, enums = convert(args.schema, args.out)
    print(f"wrote {args.out}: {tables} tables, {indexes} indexes, {enums} enum types")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
