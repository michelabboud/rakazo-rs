# MSG-7 · Passing a bot's answers on to linked chats and groups

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-4; MSG-5 for real delivery. MSG-10 writes the runs this package reads |
| Grade | **B** |
| Size | no procedure; jobs `messaging.reply` (completed), `messaging.progress`, `messaging.deliver`; about 1,200 new lines |
| Files you may create or edit | `bins/worker/src/messaging_delivery/{mirror.rs,run_source.rs,group.rs,asks.rs,tests.rs}`, `bins/worker/src/messaging_delivery.rs` (module lines), `bins/worker/tests/pg_messaging_reply.rs` |
| Shared lines | worker `main.rs`: register `messaging.progress` and `messaging.deliver` · `bins/worker/src/dispatch.rs`: call `enqueue_messaging_reply` also when a run starts waiting for its person, and only for the triggers in R1 · `cancel_locked_thread_run` (`crates/db/src/run_cancellation.rs`, after T5 in `run_settlement/cancellation.rs`) and the places that complete or fail a run: write the job of R20 in their transaction |

**D** = `packages/adapters/src/messaging/messaging-delivery.ts`.

## Scope
Deciding which of a run's messages leave Rakazo, for whom, as which rows. Direct chats, groups, and the inner copy of a group post to the other bots of the group.
Not in it: team-chat answers and questions (MSG-16; this package leaves a named function `record_team_chat(run)` call site returning "not a team-chat run"), sending (MSG-4 to MSG-6).

## Today in Rust
`mirror.rs` `deliver_run` handles one case: a finished run and the text of its messages to the linked direct chat. Reuse `extract_outbound_text`, `page_links_as_titles`, `linked_page_ids`, `product_text_lines`, `open_blocks`, `reply_job_key`, the split guard, and `split_outbound_body`.
Wrong today: it never looks at what started the run, so answers to questions asked in the web app are passed on too; it skips waiting runs, questions, files, groups, delegated runs; it sets `messaging_mirrored_at` only on the worker's run row.

## Tables
A run has two rows with one id: `public.rakazo_runs` (what the Rust worker executes; `trigger`, `status`, `messaging_mirrored_at`) and, for runs that came from a routine or a chat message, `runs` (shared with TS; `trigger`, `sourceMessageId`, `delegatedFromRunId`, `messagingMirroredAt`). `runs.status` is kept by run settlement; read the status from `rakazo_runs`.
`messages` (`runId`, `role`, `seq`, `blocks` sealed, `clientNonce`), `threads` (`memberUserId`, `externalConversationId`), `bots`, `messaging_identities`, `messaging_channels`, `messaging_channel_members`, `events`.

## What the database does itself
- The trigger `runs_schedule_reply_delivery` fires when `runs.status` becomes completed, failed or cancelled for trigger `messaging`, `bot_message` or `helper_result`. It only adds a job to the TypeScript server's own queue (schema `graphile_worker`), and only if that schema exists. It never writes `public.rakazo_jobs`. TypeScript depends on it; Rust must write its own job (R20).
- In a database that TypeScript created, the trigger leaves such jobs behind for a TypeScript worker. Do not read or delete them. The unique `idempotencyKey` and `messagingMirroredAt` keep a second delivery harmless.
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). This concerns the run of R14, in the space of the other member's bot: keep the lock and the check of MSG-10 T2 for that space, and treat `RKZ01` like its refusal. That member is skipped; the others still get the post.
- Insert order: thread → message → task → `runs` → `public.rakazo_runs` → rows that point at the run. `steering_messages.runId`, `external_messages.runId` and similar keys point at `runs`, not at `rakazo_runs`.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| R1 | Only runs with trigger `messaging`, `bot_message`, `helper_result`, `helper`, or with an `external_messages` row leave Rakazo. Everything else: nothing recorded, job done. | D:99-216 |
| R2 | Trigger `messaging` whose source message has no `channel_message` block → direct chat (R5). With one → group (R10), not for progress. A source message that cannot be read completely → nothing, as its group marker could be among the lost parts. | D:165-181 |
| R3 | Trigger `helper_result`: follow `delegatedFromRunId`, at most two steps, same bot, space and person, to the run that asked. If that one was a `messaging` run: as R2. If any `run.steering.claimed` event of this run does not carry `externalSafe:true`, or it is progress: nothing. For a group also nothing if a message of either run holds an answered question or cannot be read completely. | D:99-154, `packages/adapters/src/runs/lifecycle/run-origin.ts:50-70` |
| R4 | Trigger `bot_message`: to the bot's direct chat, not for progress. All text if the run failed or answers this bot's own request; otherwise only a question it waits on. Never to a platform that only answers (`replyOnly`). | D:195-211 |
| R5 | The receiver is the identity of the bot and one person: in a member's private thread that member, else the run's person. A private bot without a member thread, no identity, or an identity of another person than the run's → nothing. | D:258-266 |
| R6 | All messages with role `bot` of the run, by `seq`. Each gives text parts, then files. Keys: `msg:<id>`, then `msg:<id>:2`, `msg:<id>:3`…; files `msg:<id>:file:<artifact>` with empty body. Kind `dm`, `sourceMessageId` = the message. | D:269-306 |
| R7 | Files (blocks `image` and `file` with an `artifactId`) only if the platform takes files; not in the questions-only case. | D:295-304,840-848 |
| R8 | While the run still waits, an open question goes out as text: its text; for a plain question also its detail and its choices as `1. …`; then `Answer in the app: <link>`, or `(Answer in the app.)` without a web address. Other requests (approval, secret, instructions) only their title and the note. A pending screen takeover: its text and `(Take over the screen in the app.)`. After the run ended, questions are left out. The link is `<web origin>/app/<bot id>`. | `packages/core/src/asks/chat-app-asks.ts:5-53`, D:274-285,899-911 |
| R9 | Progress: only the messages before the first one that sends something and is not a progress message (recognised by its `clientNonce`). Later ones wait for the end. | D:307-314, `packages/adapters/src/runs/lifecycle/user-progress.ts` |
| R10 | Group: posts as the bot's shared identity (owner's; none for a private bot; nothing if that person is deactivated). If any message of the run holds an answered question or cannot be read completely: nothing. Text only, no files, no questions, no app cards. | D:352-393 |
| R11 | Each group post starts with `<first name>'s agent: ` (first word of the owner's name, else `Owner`). On a platform with formatting, a text that begins with a block (code fence, list, quote, heading, table) starts two lines below. Kind `group`, lane = the group's thread. | D:368-412, `packages/adapters/src/messaging/messaging-platforms.ts:130-157` |
| R12 | A message whose first part is already recorded gets no more parts; its missing files still are recorded. Checked and written under the lane lock in one transaction. | D:321-345 |
| R13 | Then every other approved member of the group with an identity: skip deactivated people, identities that are not their bot's owner, and bots that may not contact each other (MSG-3 rule A21). The copy is one `channel_message` block: provider, transport if known, channel id, sender's address and label, text, hop. Nonce `messaging-peer:<message>:<peer bot>`. | D:413-476 |
| R14 | If the text names the peer's bot (`@<name>` ending at a word boundary, upper and lower case alike), its chat is shared, and the hop is at most 100, the copy starts a run with trigger `messaging` and the prompt `[Group "<name or group>" — <label>]: <text>`. Otherwise it is only added to the thread with its event. | D:477-547 |
| R15 | Hop = previous hop + 1, or 1 for a person's message. | `packages/core/src/bots/bot-messages.ts:39-45` |
| R16 | A peer's chat is its shared thread, or for a private bot the owner's own thread, created if missing. The thread is checked again under lock when writing; if it moved, look it up once more and retry once. | D:464-465,478-553 |
| R17 | Not for progress: after recording, set `messagingMirroredAt` on both run rows for triggers `messaging` and `helper_result`; a finished run with trigger `messaging`, `bot_message` or `helper_result` cancels its job `messaging.reply:<run id>`. Then send the lanes. | D:217-233 |
| R18 | Job `messaging.reply {runId}` = all of the above. Job `messaging.progress {runId}` = R9. Job `messaging.deliver {runId?}`: the reply if a run id is given, then send every lane that has waiting rows. Both last ones only finish jobs queued by earlier releases. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:334-346`, `packages/adapters/src/messaging/messaging-outbound-queue.ts:290-304` |
| R19 | All jobs of a paused or disappearing space are put off as other bot work is (MSG-11 rule F13 uses the same helper). | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:250-361` |
| R20 | The job `messaging.reply` is written to `public.rakazo_jobs` whenever a run with trigger `messaging`, `bot_message` or `helper_result` becomes completed, failed or cancelled, in the transaction that changes the status, under the key `messaging.reply:<run id>`: due in 90 seconds, at once when cancelled. The direct delivery at the run's end comes before it and cancels it (R17). | database function `schedule_run_reply_delivery` |

## Access
System job. The receiver is decided by R5 and R10 only, never by the address in a message. A member's answer in a private chat never reaches the owner's chat app, and an answer influenced by a private question never reaches a group.

## Transactions and order
R12: lane lock, read recorded keys, insert, commit. R14 wake: message, event, run rows and job in one transaction under the peer's thread lock, then the bot check. Contact check of MSG-3 (both bots by id) comes after the thread lock, as in TS.

## Build steps
1. `run_source.rs`: one query for both run rows, source message and thread; a pure function from that to `Direct{only_asks, unsolicited}`, `Group{block}`, `TeamChat`, `None`.
2. Extend `deliver_run`: R5 to R9, files, questions. Put R8 into `asks.rs` as pure functions.
3. `group.rs`: R10 to R16. Use the message-writing function of MSG-10 if it is on main; else write the context-only insert here and leave the waking branch to the follow-up that MSG-10 names.
4. The two other jobs, R17 and R20. The existing `enqueue_messaging_reply` after the commit loses the job if the worker dies in between; replace it.

## Acceptance tests
`bins/worker/tests/pg_messaging_reply.rs`:
1. A run started in the web app with a linked chat: no row. (R1)
2. Direct run with three messages, one long, one with two files on Telegram and on Sendblue. (R6, R7)
3. Waiting run: question with choices; approval request shows no detail; the same after answering and finishing. (R8)
4. Delivered twice, after a worker restart, and with another split length in between: no second part. (R12)
5. Progress message, then a card, then text: only the first before the end. (R9)
6. Private bot: member's run goes to the member, never to the owner; owner's identity alone gets nothing of it. (R5)
7. Delegated run: quiet answer stays, failure goes, answer to own request goes, `linq` gets none. (R4)
8. Helper result: plain; with an unmarked steering event; from a group after a private answer. (R3)
9. Group post with label, code fence first, 2 parts; after an answered question nothing. (R10, R11)
10. Peers: named, not named, private, deactivated, not allowed, invited only, hop 100 and 101. (R13 to R16)
11. Peer switches to private while the post is delivered: ends in the right thread, once. (R16)
12. Message blocks sealed with an unavailable key: the job is retried and nothing is sent.
13. `messaging.deliver` without run id sends two waiting lanes. (R18)
14. A run ends as completed, failed and cancelled (by stop in the app, by STOP from the phone): one job in `public.rakazo_jobs`, also when the worker dies right after the status change; what the bot had already written is delivered once. A web run writes none. (R20)

## Traps
- The trigger on `runs` looks like it already schedules the delivery. It does so for TypeScript only.
- `count_artifact_refs` also counts `attachment` blocks; TS sends only `image` and `file`.
- Today a missing source message counts as "direct". Under R2 a missing source also goes direct; an unreadable one does not.
- Bot names may contain characters that mean something in patterns; compare literally.

## Open points
- Interim messages are published by the run tools (tools area, TOOL-1 and its followers). They call the progress delivery through the job `messaging.progress`; until they exist R9 has no caller besides old jobs.
- Runs with trigger `helper`, `helper_result` and `bot_message` are created by the bots' delegation tools (not this area). Their paths are tested here with prepared rows.
