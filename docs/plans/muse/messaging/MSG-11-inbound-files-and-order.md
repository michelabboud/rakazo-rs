# MSG-11 · Files in direct messages, and messages in the order they were sent

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-10, MSG-9 (file ids), PAG-4 (storing a file's bytes and row) |
| Grade | **B** |
| Size | job `messaging.inbound_settle`; about 1,400 new lines |
| Files you may create or edit | `crates/db/src/queue_order.rs`, `crates/db/src/space_hold.rs`, `crates/adapters/src/messaging_receive/files.rs`, `crates/core/src/inbound_files.rs`, `bins/api/src/messaging_intake.rs`, `bins/api/src/messaging_direct.rs`, `bins/worker/src/messaging_settle.rs`, `bins/worker/src/messaging_delivery.rs` (F13), `bins/api/tests/pg_messaging_files.rs`, `bins/worker/tests/pg_messaging_settle.rs` |
| Shared lines | `crates/db/src/lib.rs`: two module lines · `crates/core/src/lib.rs`: one · worker `main.rs`: register `messaging.inbound_settle` · api `main.rs`: the two shutdown calls of F12 |

**I** = `apps/api/src/messaging/intake/direct-intake.ts`, **J** = `packages/adapters/src/messaging/intake/settle-inbound.ts`, **Q** = `packages/adapters/src/runs/wakeups/named-queue-order.ts`.

## Scope
Downloading the files of a direct message, transcripts of voice notes, keeping one sender's messages in order across processes and restarts, the job that finishes what a stopped process left.
Not in it: files in team chat (MSG-14); the speech providers (calls area): define `trait VoiceTranscriber` (space, person, bytes, type, cancel → text or none) and pass `None`.

## Today in Rust
`crates/db/src/queue.rs`: `ENQUEUE_JOB_SQL`, `CANCEL_JOB_SQL`, named queues run one job at a time. Missing: asking what is queued ahead, the order lock, releasing followers. `messaging_rest.rs` knows Telegram's and WhatsApp's file calls only for sending. `rakazo_adapters::safe_http`. `prompt_text_for_attachments` in contracts (check it has the transcript line of F8).

## Tables
`public.rakazo_jobs` (`key`, `queue_name`, `run_at`, `locked_at`, `attempts`, `max_attempts`, `payload`), `artifacts` (`clientNonce` unique per space and user, `memberUserId`), `messaging_outbound`.

## What the database does itself
- `artifacts` is unique on (`spaceId`, `userId`, `clientNonce`) and points at its space; a bot that disappears leaves the artifact with an empty `botId`.
- `public.rakazo_jobs` is created by the Rust queue code and is not part of the exported schema: a test must prepare the queue as the existing worker tests do.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| F1 | Job: key `messaging.inbound_settle:["<platform>","<message id>"]` (JSON text), queue `messaging.inbound:<identity>`, 5 attempts, due = arrival + 30 min + 60 s. Payload: platform, handle, identity, space, bot, `receivedAt` (ms, database clock), sealed text, files (name, type, size if a whole number ≥ 0), `follower` if set. | I:361-385, `apps/api/src/messaging/intake/settle-job.ts:8-44`, `packages/adapter-kit/src/background-jobs.ts:321-363` |
| F2 | Seal: location table `graphile_worker.jobs`, column `payload.text`, row = the job key, owner = identity. Keep these names: both versions must open it. A key of another space is refused. | J:148-190 |
| F3 | A message without files whose sender has nothing pending, here or in the queue, is delivered before the platform gets its answer. Otherwise: record the job, answer, then download and deliver. | I:322-346,383-416 |
| F4 | One sender's messages are handed to the bot one after the other, in order of arrival, also when a later one is ready first. Downloads start at once. A failed one does not stop the next. | I:162-215,402-415, `apps/api/src/messaging/intake/sender-queue.ts` |
| F5 | Before a known sender's message: is there an unfinished job of their queue recorded before this message's own (smaller id)? Then this one goes there too, due 1 ms after the latest of them, marked `follower`. | I:490-506,529-566, Q:14-27 |
| F6 | Files: at most the attachment count limit; name cut to the name limit; type = reported type without parameters, or the one its name implies. Refused before the download: `unsupported type`, then `too large` (reported size). | J:66-85, `apps/api/src/messaging/inbound-attachments.ts:53-104`, `apps/api/src/content/artifacts.ts:173-189` |
| F7 | Download: 3 tries, pauses 1 s and 5 s, 10 min each, all within 30 min from arrival. Bytes in memory for all downloads of the process: at most 4 times the upload limit, granted in order; a file reserves its reported size or the whole limit. Empty file → failed. More than the limit → `too large`. Time over before the first try → `not received`. | `apps/api/src/content/artifacts.ts:139-257`, `apps/api/src/messaging/intake/limits.ts`, `apps/api/src/messaging/intake/download-budget.ts` |
| F8 | Stored under nonce `messaging-attachment:<platform>:<message id>:<index>`; existing → reuse without download. Audio: after all downloads, transcripts within 20 s together; control characters except tab and line break removed, trimmed, 4,000 characters; prompt line `[voice note transcript: …]`. | J:45-52, I:741-815, `packages/core/src/messages/attachments.ts:143-179` |
| F9 | Each missing file becomes a line `[file: <clean name> (unavailable: <reason>)]`: `too large`, `unsupported type`, `download failed`, `not received`, in the job also `chat changed`. If any is missing: one reply `Some files couldn't be received.`, key `files-not-received:<platform>:<message id>`. | J:58-60,91-102, I:456-460 |
| F10 | Delivered here: in one transaction under the queue's order lock: the reply of F9, delete the job, release followers (the followers at the head of the queue, up to the first job that is none or is running, become due now, 1 ms apart). Any failure: the job becomes due now and takes over. | I:429-483, Q:37-61 |
| F11 | STOP: recorded at its place in the order, without waiting for files. A message that arrived before it (database time) still joins the chat, but starts no run, no routine. | I:275-283,443-450, J:126-145 |
| F12 | Shutdown: from its start, new file messages are refused with a failure (text goes to its job); jobs of unfinished messages become due at the end of a grace of 5 s plus 2 s; downloads get the 5 s; then each job is due now, in order. | I:346-400,587-619, `apps/api/src/messaging/messaging-inbound.ts:101-137` |
| F13 | Held jobs: while the space of a job is paused, the job is put back for 10 min without using an attempt. Applies to `messaging.send`, `messaging.reply`, `messaging.inbound_settle`, `team_chat.engage`, `team_chat.ambient`. Not to `messaging.deliver`, `messaging.progress`. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:99,187-197,250-361` |
| F14 | The job: no identity, deactivated, re-linked to another bot or space, no chat → done. Files = artifacts already stored under F8's nonces whose audience is this chat's. If the message or the routine delivery for it already exists in a chat of this bot and person: no second one. Else a turn as in MSG-10. Moved chat: once more. Space being deleted: done. Then F9's reply and the release of followers. | J:199-361 |
| F15 | Where the files are: Telegram `getFile` and its file address; Slack private address with the bot token, only on Slack's host; WhatsApp: media lookup 30 s, then its address with the token only for the platform's media hosts; Lark image resource by message and key, type from the first bytes. Redirects never carry the token. | `packages/adapters/src/providers/messaging/whatsapp/whatsapp-messaging.ts:102-130`, `packages/adapters/src/providers/messaging/lark/lark-adapter.ts:165-203` |

## Access
Files are stored for the identity's person, space and bot, in a private bot for that member only. A file stored before the chat moved keeps its audience and is not shown in the other chat.

## Transactions and order
Order lock: one transaction-scoped advisory lock per queue name, taken before job rows are changed. It must be the lock the claimer uses (`LOCK_QUEUE_SQL` in `queue.rs`), so a claim and a release never cross. `settle` recording, F10 and follower writes are single transactions. No download inside one.

## Build steps
1. `queue_order.rs`: `pending_until`, `lock_in`, `cancel_in`, `release_followers_in`. 2. `space_hold.rs`: F13; `NACK_JOB_SQL` counts the attempt, so add a put-back that subtracts it under the same owner check. 3. Files per platform. 4. Budget and sender order as own small types with tests without a database. 5. Intake. 6. Worker job.

## Acceptance tests
1. Text alone: in the chat before the answer. File then text: order kept although the text was ready first. (F3, F4)
2. Process stops during a download: the job posts the message with the stored file and one line for the other, once. (F12, F14)
3. Message landed, process dies before the job is deleted: the job posts nothing more. (F14)
4. Two processes: file message in the first, text in the second: order by the queue. (F5, F10)
5. Followers: three waiting, first done → the others due 1 ms apart; a running or non-follower job stops the release. (F10)
6. STOP after a file message still downloading: message present, no run. (F11)
7. Too large by report, by bytes, unknown type, empty, more files than allowed, timeout before and after the first try. (F6, F7)
8. Budget: five large files run four at a time, in order; one larger than the budget runs alone. (F7)
9. Voice note with a transcriber that answers, hangs, fails. (F8)
10. Re-linked, deactivated, unlinked, space paused (attempts unchanged), space deleted. (F13, F14)
11. Private bot switched while downloading: file not in the new chat, `chat changed`. (F9, F14)
12. Sealed text opens; a key of another space fails the job. (F2)
13. File host other than the platform's: no token sent, file reported as failed. (F15)

## Traps
- `"messaging.inbound_settle:[…]"` is JSON without spaces, as `JSON.stringify` writes it.
- The local clock and the database clock differ; F11 compares database times only.
- Rust cancels a job by deleting the row, also while it runs. Its handler then finds the message already delivered; that is fine.

## Open points
- Jobs queued by TypeScript stay in its own queue and are finished there. Do not read `graphile_worker` tables.
- Moving to several API processes: F3's "nothing pending here" is per process; F5 covers the others.
