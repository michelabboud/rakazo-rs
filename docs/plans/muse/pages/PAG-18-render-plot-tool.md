# PAG-18 · Tool `render_plot`

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-5 (`plot`, `plot_catalog`, `plot-guide.txt`), PAG-19, TOOL-1, TOOL-2 (`post_or_replace`), the file read and write of the computer tools |
| Grade | **B** |
| Size | 1 tool; about 450 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/plot.rs`, `crates/core/src/run_charts.rs`, `bins/worker/tests/pg_run_tool_plot.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `pub mod plot;` and the registration line · `crates/core/src/lib.rs`: `pub mod run_charts;` |

## Scope

Charts from rows: guide, catalog, picture on the bot's computer, live chart or picture in the chat. Charts inside pages belong to PAG-5 and PAG-7.

## Behaviour

`T` = `packages/adapters/src/tools/workspace-file-tools.ts`.

| Id | Rule | TS |
|---|---|---|
| P1 | Name, description and schema exactly as defined; effect tool. | packages/adapters/src/tools/builtin-conversation.tool-definition.ts:224-263 |
| P2 | `charts` given: `{charts: plot_catalog(text or none), note: "Each spec is a complete runnable example: substitute your rows and column names, then call render_plot with it."}`. | T 393-399 |
| P3 | `help: true`, or `spec` missing or not an object: `{guide}`. | T 400-402 |
| P4 | Rows: `data` when it is a list; else the file `data_path` from the computer, at most the upload limit, read as CSV, TSV or JSON; else none (marks may have their own). Limits and all texts about rows and spec come from the helper. | T 407-424; packages/core/src/plot/plot-spec.ts:323-350, 451-478 |
| P5 | The PNG is written to `path` (trimmed) or `charts/plot-<ms>.png` on the computer, and the workspace is marked as changed. | T 425-440 |
| P6 | `attach` not false: a chart block `{kind:"chart", name, spec, data}` when the JSON of `{spec, data}` has at most 200,000 UTF-16 units; `name` = last part of the path, else `chart`; `spec` without its own `data`; `data` = rows, else `spec.data`, else `[]`. Larger: the PNG through `attach_run_file`, its block instead. | T 441-491 |
| P7 | It replaces an earlier **chart** block of the same run (newest first) when one of these is equal: the title (trimmed, one space, lower case); the name, if `path` was given; rows and plotted fields, both present. Else a new message. | T 286-374, 455-466, 488-490 |
| P8 | Plotted fields: of each mark's `options` the texts in `x x1 x2 y y1 y2 fx fy`; those in `fill stroke z r symbol` only when they name a column of the rows; sorted, joined with a bar. | T 283-340 |
| P9 | Answer `{ok:true, path, attached}`. Any error: `{error: <text without secrets>, hint: 'Call render_plot with {"charts": true} for runnable example specs, or {"help": true} for the full guide.'}`. | T 492-504 |
| P10 | Mistakes in rows or spec are not logged as errors; the computer being away is a warning; everything else is an error. No row content in a log. | T 403-405, 498-499 |

## Access

The run's own computer and chat. A background run posts nothing and answers `attached: true` as TypeScript does (`packages/adapters/src/runs/assembly/run-messages.ts:189`).

## Build steps

1. `run_charts.rs` (P7, P8) on `serde_json::Value`, with the cases of `matchesRunChart` in the TypeScript tests. 2. `plot.rs`. 3. Registration.

## Acceptance tests

1. P2, P3 with text, `true`, an empty spec.
2. Inline rows, CSV, TSV, JSON, a missing file, too many rows (P4).
3. Chart block; 200,001 units → picture block and one artifact (P6).
4. Same title twice: one message, updated; other title: two; a person's picture with the same name stays (P7).
5. Equal rows with other colours: replaced; other `y`: new (P8).
6. Error with a run secret in it: hidden, with the hint (P9).
7. Helper away, computer away: error answer, run goes on (P10).

## Traps

- Compare the rows as parsed JSON values, numbers by value. TypeScript compares the text, so there a different key order counts as other rows; here it does not. That is intended: `serde_json` sorts the keys in this workspace.
- `attach: false` still writes the file.
