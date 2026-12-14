# PAG-16 · Tools `generate_image` and `generate_video`: one start, one charge

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-15, PAG-19, PAG-5 (`edit_picture`), TOOL-1, TOOL-2, BIL-3 (`charge_media`, usage row), BIL-14 (`price_media` and the offer rule, over `media_balance` of BIL-10), ACC-7 (`declined_keys`), MOD-3 and MOD-4 (a person's connections and keys), MOD-19 (the roles `image` and `video`) |
| Grade | **C** (money). Deep review after the run |
| Size | 2 tools; about 1,200 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/media.rs`, `bins/worker/src/media/{mod,source,generate,deliver,pictures}.rs`, `crates/db/src/media_jobs.rs`, `bins/worker/tests/pg_run_tool_media.rs`; edit `bins/worker/src/run_tools/{registry,execute}.rs` (rule U1) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod media_jobs;` · `bins/worker/src/lib.rs`: `pub mod media;` · `bins/worker/src/run_tools/mod.rs`: `pub mod media;` and the registration line |

**Before the run**, Ari or Opus writes acceptance tests 3 to 14.

## Scope

Both tools, the saved job, the calls of the price check (BIL-14), the charge, the delivery to the chat. The job `media.poll` and what follows a finished video is PAG-17; here a started video is only put into the queue.

## Tables

`external_effects`: `kind = 'media_generation_job'`, `idempotencyKey` unique, `status`, `request` jsonb, `result` jsonb, `createdAt`, `updatedAt`. `updatedAt` has no default: always write it. `runId` is a foreign key: a deleted run takes the job row with it. This is a second row beside the tool call's own effect row (TOOL-1).
- `request`: `{tool, prompt, executionId, charge?: {organizationId, micros}, mediaSource: {kind:"hosted"} or {kind:"connection", connectionId, model}, threadGeneration?}`. `executionId` = id of the call's effect row.
- `result`: `{provider, jobId?, artifactId?}`.
- Moves: submitting → pending, polling, failed; pending → polling, failed; polling → pending, polling, completed, failed; completed and failed are final (each with `media_` before it). `packages/core/src/runs/external-effect-status.ts:33-38`.

`media_charges`, `usage_records` (BIL-3), `artifacts` (PAG-19), `threads."historyCompactionGeneration"`.

## Behaviour

`T` = `packages/adapters/src/media/media-generation-tools.ts`, `C` = `packages/adapters/src/runs/tools/run-tools-files.ts`, `S` = `packages/adapters/src/media/media-sources.ts`, `U` = `packages/adapters/src/media/media-usage.ts`, `V` = `packages/adapters/src/media/media-video-poll.ts`.

### Offer and source

| Id | Rule | TS |
|---|---|---|
| O1 | Names, descriptions, schemas as defined; effect tools. Hidden in background runs (the predicate of TOOL-1), in creation runs, and when no source makes that kind. Without file storage or in a background run a call gets "Media generation is unavailable." | packages/adapters/src/tools/builtin-computer.tool-definition.ts:48-77; packages/adapters/src/runs/tools/run-tool-selection.ts:143-152, 332-333; C 261-268 |
| O2 | Source per kind: the person's chosen model for the role, if its connection is still theirs and makes this kind; else their newest connection that does, with its first model; else the deployment's. Providers the deployment forbids do not count. The key is read only at the first use and a failed read is not remembered. Connection gone or key unreadable → the deployment's. | S 85-128, 172-218 |
| O3 | Only connections with an API key; the flag "keep no data" goes to the service. | S 130-159 |
| O4 | With paid credits switched on, the deployment's kind whose price is above 1,000,000 micros is not offered (BIL-14 M6). | U 86-123 |
| O5 | The secret store cannot be reached: "Media generation is unavailable.", one log line. | C 276-285 |

### A call

| Id | Rule | TS |
|---|---|---|
| J1 | Order for an image with `use_attached_images: true`: service can edit → the person has not declined the service → pictures exist → price check → read the pictures → everything below. Texts: "The image model can't change an attached picture."; "Media generation is unavailable."; "No picture is attached to this message." | C 286-309 |
| J2 | Pictures: of the newest message that this run took in and that has any; blocks marked `skipModel` left out; at most 4, in order; 20 MB in all, checked before and after reading and after converting: "The attached pictures are too large to edit: together they are over 20 MB."; any missing or unreadable one: "An attached picture could not be read.". PNG, JPEG, WebP go upright; a GIF as PNG of its first frame (helper `edit_picture`, not `model_picture`). | C 148-256 |
| J3 | `jobId` is allowed only for a video, 1 to 200 characters, without `prompt`: else "Use a prompt to submit or jobId alone to poll a video." | T 107-117 |
| J4 | `jobId`: the job must be of this space, user, bot and chat: else "Video job is unavailable." Completed → `{status:"completed", artifactId}`; failed → `{status:"failed"}`, both also when the connection is gone. Other provider → "Video job provider changed or submission is uncertain. Do not resubmit automatically."; no service id yet → "Submission is uncertain. Do not resubmit automatically." | T 120-140; C 113-141 |
| J5 | A job of this run with the same `executionId` exists: file saved → finish delivery; video started → `{jobId, status}`; else `{jobId, error:"Submission already attempted. Poll a video job; do not resubmit automatically."}`. | T 142-167 |
| J6 | Prompt: "A prompt of 1–4000 characters is required." | T 170-171 |
| J7 | Price check (M1 to M4) → then the first free place `media:<runId>:<n>` for videos (2) or `media:<runId>:image:<n>` for images (8), taken by a unique insert with status submitting. None: `Media generation limit reached (<n> submissions per run).` | T 172-206 |
| J8 | Then the service is asked **once**. Image failed → failed. Video: service id stored, status pending; or failed. A video start that ended with an error stays submitting: nobody knows whether it was accepted. | T 254-299 |
| J9 | Image finished, or a look found the video finished: check the output (G1), save the file `generated-<job id>.<png, jpg, webp, mp4>` through `attach_run_file`; in the same transaction: job → polling with `artifactId` (only from submitting or polling with the same `result`; else stop), the charge, the usage row. | T 306-348; V 76-120 |
| J10 | Then one transaction: job → completed and the message with the file. A job that is final by then posts nothing. After it the thread is notified. | T 360-361; V 121-155 |
| J11 | Looking at a video: pending → polling, or polling untouched for 5 minutes. Not free: "Video job is already being checked or needs recovery. Do not resubmit automatically." An error gives the claim back, also when the file could not be saved. | T 234-253, 268-275, 349-358 |
| J12 | Other errors: the service's `Media generation: <code>`; else "Media generation failed. Submission may have been accepted; do not retry automatically." | T 362-370 |
| J13 | Answer of a running video: `{jobId, status: "queued" or "running", progress?}`, and `media.poll` is put into the queue (PAG-17 Q1); a queue error is logged only. | T 300-305; C 329-339 |
| U1 | A call that was interrupted: before TOOL-1 settles it as uncertain, the tool is asked to recover **without** a new start (J5; a finished file is delivered). Nothing to recover → uncertain as in TOOL-1. For it `ToolSpec` gets `recover: Option<RecoverFn>`. | packages/adapters/src/runs/tools/run-tool-gate.ts:872-884 |

### Money

M2 to M4 and the comparison in M5 are done by BIL-14's `price_media(space, kind, prices, input_images, held_by)`: call it, do not write it again. They are listed because the tests here check them through the tools.

| Id | Rule | TS |
|---|---|---|
| M1 | Only the deployment's service is priced. Own connection: never priced, refused or charged. | U 71-84 |
| M2 | Price = video price, or image price × (1 + pictures sent). 0 or less, or billing off: no charge. | U 43-63 |
| M3 | In trial: "Image and video generation is unavailable during a trial. It starts with the paid plan."; limit 0: "Image and video generation needs a paid plan. The owner can subscribe in Billing."; balance too small: `Not enough media balance left this month for this <image or video>.` | U 64-69; packages/adapters/src/media/media-usage.prompt.ts |
| M4 | Balance = limit − charges of the period − jobs still open (BIL-10 A9). | U 23-35; packages/adapters/src/media/media-queued.ts:19-73 |
| M5 | Images, after the place is taken: call `price_media` again with `held_by` = the row's id and its `createdAt` as `RETURNING` gives it (the column rounds to milliseconds), counting only open images created before it (equal time: smaller id) and itself; the rest must be ≥ 0. Not enough: delete the row and refuse. So of several at once the first ones that fit go through. | T 207-220; media-queued.ts:34-47 |
| M6 | Charge at J9: `charge_media(tx, org, "media:<job id>", kind, micros)`, micros = the service's reported cost, else the saved price. Once per job. | T 318-329; V 116 |
| M7 | Own connection: a usage row with call id `media:<job id>`, operation kind `image` or `video`, billing `api_key`, cost reported (`provider-reported`), or the listed price (`catalog-estimate`), or none. Once per job. | T 330-346; packages/adapters/src/media/media-spend.ts:21-51 |
| M8 | A saved `charge` that cannot be read stops **before** the service is asked. | T 232-233 |

## Transactions and order

J7: insert alone. J9: artifact lock, artifact, job, charge, usage. J10: thread row first (TOOL-2), then job, then message. No transaction stays open while the service works.

## Build steps

1. `media_jobs.rs`: states as a table, each move a conditional update. 2. `source.rs`. 3. The two calls of `price_media` (J7, M5) and the delete after a refusal. 4. `deliver.rs`. 5. `generate.rs` (used by PAG-17 too: it takes the run as data, not the run context). 6. `pictures.rs`, `run_tools/media.rs`, U1.

## Acceptance tests

1. Offer: no source, background run, price above the limit (O1, O4).
2. Source: choice, choice removed, newest, forbidden provider, key unreadable (O2, O3).
3. Image: one job, one file, one message, one charge of the reported cost; without a report the saved price (J9, J10, M6).
4. Eight images at once and a balance for three: exactly three starts, three charges (M5).
5. Ninth image, third video: limit text, no start (J7).
6. Same call replayed after each crash point (after insert, after the answer, after the file, after the message): at most one start, one file, one message, one charge (J5, U1).
7. Trial, no plan, balance too small: no row, no start (M3).
8. Own connection with an empty balance works; a usage row, no charge (M1, M7).
9. Video: started, `{jobId, status}`, one queue job; start error leaves submitting and is not started again (J8).
10. `jobId` of another chat, another bot, another person (J4).
11. Two looks at one video: one asks the service (J11).
12. File cannot be saved: image failed and free for the balance; video pending again (J9, J11).
13. Edit: declined service reads no picture; balance is checked before reading; four of five pictures; skipped picture (J1, J2).
14. Unreadable saved charge: the service is not asked (M8).
15. Logs and error texts hold no prompt, key or address.

## Traps

- In the second check the row's own price **is counted** and the rest is compared with 0. Left out, the last image would go through without enough balance. If `price_media` does it differently, stop and report; test 4 shows it.
- The tool call's effect row and the job row are two rows. `status` of the job is never set by TOOL-1's code.
- Comparing `result` in a `WHERE` means comparing jsonb, not text.
