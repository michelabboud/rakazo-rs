# MEM-33 · Tool: change a routine, and the card that shows the change

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-23 (readers, `bot_webhook_keys`), MEM-25 (`target.rs`, `tool_view.rs`), MEM-31 (`update_rules` U5, conditional write), MEM-19, MEM-20, MEM-28, TOOL-5 (card, replay), ACC-3 (`timezone_move.rs`) |
| Grade | **C**: what is saved must be what the card showed. The tests marked † must exist and fail before the implementation. |
| Size | 1 tool and its preview; about 900 new lines without tests |
| Files you may create or edit | create `crates/core/src/routines/{tool_update,tool_changes}.rs`, `bins/worker/src/run_tools/routines/{update,update_preview}.rs`, `bins/worker/tests/pg_routine_update_tool.rs`; edit `bins/worker/src/run_tools/routines/mod.rs`, `crates/db/src/routines/write.rs` (one new conditional write) |
| Shared lines | one module line in `crates/core/src/routines/mod.rs` |

## Scope

`schedule_update`: the plan of a change (pure), the preview for the approval card, the save.

## Today in Rust

Nothing. `crates/core/src/memory/edit.rs` (MEM-14) or `text-edits` from PAG-14 applies `find`/`replace` edits; use the one that is merged and give it the two words of B4. `crates/core/src/routines/update_rules.rs` (MEM-31) has the stored-condition rules; the timing rules of this tool differ from the app's and are written here.

## Tables

`routines`, `bots`, `threads`, `secrets` (through MEM-23 K1), `events`, `external_effects` (through TOOL-1).

## Behaviour

ST = `/home/michel/projects/rakazo/packages/adapters/src/tools/schedule-tools.ts`; beside it SV = `schedule-update-view.ts`, SW = `schedule-watch.ts`, TE = `text-edits.ts`, D = `builtin-work.tool-definition.ts`; RT = `runs/tools/run-tools-tasks.ts`, RQ = `runs/tools/run-tool-request.ts`, RG = `runs/tools/run-tool-gate.ts` two folders up.

### Offer and arguments

| Id | Rule | TS |
|---|---|---|
| O1 | Description and schema word for word. Not offered in a run with trigger `routine`; the reason text is TOOL-1's `unavailable_tool_reasons` entry. | D 397-446; ST 77-88; `run-tool-selection.ts:452-454` |
| O2 | MEM-25 P and G, then `on` in MEM-23 E5's form. On an update `on: {}` means "remove all events"; null and blank mean "not sent". | RQ 512-517 |
| O3 | `expected` sent by the model is dropped. Only the stored request of an approval carries it. | RQ 590-594 |
| O4 | Another bot, unattended run, `promptEdits` given: `bot_management_request_invalid`, `promptEdits needs a run the owner started. Send the whole prompt instead.` | RQ 579-585 |
| O5 | Fields: text fields count when they are given (MEM-23 T1); `inChat` and `active` only as real yes/no; timing fields as MEM-23 T1 without `watch`. | RT 388-417 |

### Checks, first failure answers

| Id | Rule | TS |
|---|---|---|
| B1 | `routineId is required.`; prompt and edits together `Send either prompt or promptEdits, not both.`; `name cannot be empty.`; `name must be at most 80 characters.`; `prompt cannot be empty.` | ST 1148-1158 |
| B2 | Found in the scope (space, bot, group's chat, visibility), bot not archived. Else MEM-25 X3. | ST 1160-1178 |
| B3 | `expected.name` or `expected.prompt` differs from the row: CONFLICT = `The schedule changed while saving. Call schedule_list and try again.` | ST 1179-1187 |
| B4 | The run's person is not the owner and anything but `active` is sent: `Only the person who owns this routine can change it. You can still pause or resume it with active, or make the user their own copy with schedule_create.` | ST 1188-1208 |
| B5 | `promptEdits`: a list of 1 to 50 `{find, replace}`; each `find` occurs exactly once in the result of the edits before it; all or none. Texts of TE with `promptEdits` and `the prompt`. Result blank: `prompt cannot be empty.`; same text: `promptEdits change nothing.` | ST 1209-1215; TE 1-50 |
| B6 | Zone valid (MEM-23 T10). `endAt` read in the new zone: not sent → the end keeps its wall clock in the new zone; `none` → no end. | ST 1217-1232 |
| B7 | **Retime** = a timing field, `startAt`, or another zone. `inChat` with its old value is not a change. | ST 1233-1237 |
| B8 | `everyMinutes`: without a watch `everyMinutes is only for a routine that watches for changes.`; else `everyMinutes must be a whole number from 5 to 1440.` | ST 1240-1244; `routines/routine-watch.ts:174-187` |
| B9 | `watch`: read as MEM-23 W. Old and new must both be MCP events: `Editing the event source requires an existing MCP event watch.` Interval and `loud` not sent: kept. `contains` or `where` sent: replaces the condition, empty ones clear it; not sent: kept. | SW 45-84 |
| B10 | Nothing sent that changes something: `Nothing to update.` (`name`, `prompt`, `active`, `on`, `endAt` sent count as a change even with the old value.) | ST 1248-1262 |
| B11 | Retime of a watch: `This routine is a watch: it has no schedule or timezone. Change how often it checks with everyMinutes instead; do not cancel and recreate it.` `inChat` true on a watch: `A schedule that watches for changes runs alongside its chat.` | ST 1263-1268, 1102-1104 |

### Next date

| Id | Rule | TS |
|---|---|---|
| N1 | Retime with a timing field: MEM-23 T replaces crons and date. | ST 1275-1297 |
| N2 | Retime by `startAt` or zone alone keeps the repeat; it needs exactly one cron that is no one-time marker: `Give runAt to move a one-time schedule.` / `Give cron or every/unit along with startAt or timezone.` | ST 1277-1286 |
| N3 | Zone alone, next date in the future: rule Z6 of ACC-3 (`timezone_move.rs`); call it. | ST 1287-1294, 1082-1101 |
| N4 | The routine was on its last run (MEM-18 E2): the new date is limited by the end (E1). | ST 1299 |
| N5 | No retime, active: watch or its condition changed → now + 2 s. Was off or has no date, and did not end or its end changed: watch → now + 2 s; one-time → its date when still ahead, else `This one-time schedule has no time left; give a new runAt.`; crons → next from now, limited by the end when it had ended. | ST 1300-1317 |
| N6 | Inactive: null. | ST 1318 |

### Events, end, answer

| Id | Rule | TS |
|---|---|---|
| V1 | `on` sent: MEM-23 E6 and E7 against the target bot and the run's person; the watch's condition stays. Not sent and the result is one-time while events remain: `A one-time schedule takes no events; remove them with on {} first.` Stored events or conditions that cannot be read: `ToolError::Storage`, nothing is written back as empty. | ST 1320-1342 |
| V2 | No crons, no watch, no events left: `A routine needs a schedule or an event. Cancel it instead.` | ST 1343-1345 |
| V3 | MEM-18 E3, end changed = sent and different; its text with `<now>`. | ST 1346-1353 |
| V4 | `changes`: for `name, prompt, inChat, active, timezone, schedule, nextRun, endAt, everyMinutes, on` in this order, `{before, after}` where the JSON differs; a missing side is null. Compared as MEM-25 V1 and V2 show them. | SV 24-57; ST 1371-1391 |
| V5 | Answer: `{ok, routineId, name, active, crons, nextRunAt, oneShot, <timing>, everyMinutes?, watch?, on?, setup?, chatNote?, changes}`. After `promptEdits`, `changes.prompt` is only `{promptLength}`; the text is not sent back. | ST 1355-1391; RT 267-280 |

### Preview and card

| Id | Rule | TS |
|---|---|---|
| P1 | Runs only when the call may end in a card (TOOL-5: the plan says ask or judge) and it is not an approved replay. It is the same plan function up to the first write. Its error ends the call, code `schedule_update_refused`, without a card. With `on` it also checks MEM-23 K3. | RG 510-521; RQ 797-803; ST 1392-1399 |
| P2 | Pinned: the stored name when `name` is sent, the stored prompt when `prompt` or `promptEdits` is sent. They go into the stored request as `expected` and nowhere else. | RT 469-502 |
| P3 | The plain card (arguments only) when one of `delayMinutes, delaySeconds, on, everyMinutes, endAt, watch` is sent, when no change can be shown, or when P5's lines are longer than the card's detail limit minus 502. | RT 444-446, 503-507 |
| P4 | Shown changes: `active, name, schedule, timezone, nextRun, inChat, prompt` in this order. `nextRun` is left out for a pause, and unless it becomes null or `runAt` or `startAt` was sent: the save computes it again from its own clock. | RT 448-467; `packages/contracts/src/threads/message-blocks.ts:120-141` |
| P5 | Title `Update “<name>”?` with the stored name masked. Per change two lines `<Label>: <after>` and `Previously: <before>`; labels `Status, Name, Schedule, Time zone, Next run, Where it runs, Instructions`; values `Active/Paused`, `In this chat/Separately from this chat`, `None`. Line breaks inside a value continue with four blanks. Mask secrets in the whole value first, then cut the old prompt to 800 characters and `…`. The new prompt is never cut. The same data goes as `routineUpdate.changes`. | SV 59-113; RT 508-515 |
| P6 | Automatic review and the save use the pinned prompt: the text after `promptEdits` is computed from `expected.prompt`, not from the row. | RG 646-661; `runs/tools/run-review-context.ts:42-81` |

### Save

| Id | Rule | TS |
|---|---|---|
| S1 | Another MCP event: MEM-28 `validate` before the transaction. `on` sent: MEM-23 K1, also when the events did not change. | ST 1400-1417 |
| S2 | One conditional write: scope, id, **owner as read**, bot not archived; `active` and `"nextRunAt"` as read when the timing changed; no watch when `inChat` becomes true; watch as read when it or its condition changed; conditions as read when they changed; `expected.name`; the prompt as read for edits, else `expected.prompt`. JSON compared by value. | ST 1427-1451 |
| S3 | Written: only sent or changed fields; crons, zone, active and next date only together and only when the timing changed. Another MCP event sets `"watchState"` null. Triggers clear the computer approval and `"failurePaused"` (MEM-18 K1). | ST 1451-1458 |
| S4 | No row: CONFLICT when the timing changed, `expected` was there or edits were sent; else `Schedule not found.` | ST 1460-1467 |
| S5 | After the commit: signal, `schedule_wakeup` or `cancel_wakeup` when the timing changed, event `routine.updated` `{routineId, active}` in the routine's chat or else the run's, notice as MEM-31 U18. | ST 1468-1502 |

## Access

B2 to B4. The preview shows no more than the run may list.

## Transactions and order

Preview: `begin_read`, no write. Save: outside calls (S1) → `begin_thread_write` → read the row → the plan again → key → S2 → `complete_in` → commit → S5. A replay after approval runs the whole plan again with the stored request.

## Build steps

1. `tool_update.rs`: `plan(existing, input, now) -> Result<Planned, UpdateError>` for B5 to V3, pure. 2. `tool_changes.rs`: V4, P3 to P5, pure. 3. The write. 4. `update_preview.rs` in `prepare`. 5. `update.rs`, registration.

## Acceptance tests

1. † Card shown, then the prompt is changed in the app, then approved: CONFLICT, the app's text stays. Same for the name. Another field changed in between: saved. 2. † The model sends `expected`: ignored. 3. † Not the owner: each field alone gives B4; `active` alone works and the owner stays. 4. † The routine changes its owner between read and write: nothing is written. 5. † A secret across the 800-character border of the old prompt is masked in card and stored block. A value with line breaks cannot look like a second field. 6. † An unattended run with `promptEdits` on another bot: O4, whether the text exists or not. 7. A call that cannot be saved shows no card; an allowed call without a card has no `expected`. 8. Pause: card shows only the status. Resume of a cron: no next run on the card. `runAt`: shown. 9. Each text of B1, B5, B8 to B11, N2, N5, V1, V2. 10. Zone alone, forward and backward, and an uneven interval (ACC-3's cases). 11. A tick fires between read and write: timing change → CONFLICT; a rename → saved and the tick's date stays. 12. `on: {}` removes events and keeps the watch's condition; with crons empty: V2. 13. MCP watch: new event clears the state, new interval does not; `contains: []` clears the condition. 14. `promptEdits`: second edit finds text of the first; twice the same text: error and nothing saved. 15. Paused for failures, then `active: true`: flag cleared, date from now.

## Traps

- "Sent" and "changed" are different: `on` sent with the same events still makes a key; `endAt` sent with the same end does not count as timing.
- The preview's answer has a next date from its own clock. Never store it.
- B4 comes after B3: an approval that became stale answers CONFLICT, also for a member.

## Open points

None.
