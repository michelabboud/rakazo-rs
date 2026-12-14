# MSG-27 · Bots writing to other bots and into groups

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2 (message and event in a transaction), MSG-11 (attachment save). File arguments need the tools area's workspace reading; without it, B9 and B10 wait (see Open points) |
| Grade | **B** |
| Size | three tools; about 1,400 new lines (two runs: B1 to B20, then B21 to B30) |
| Files you may create or edit | `crates/core/src/bot_messages.rs`, `crates/db/src/bot_messages.rs`, `crates/db/src/bot_messages/{open_request,group_handoff,group_post}.rs`, `bins/worker/src/run_tools/bot_messages.rs`, `crates/db/tests/pg_bot_messages.rs`, `bins/worker/tests/pg_bot_message_tools.rs` |
| Shared lines | `crates/core/src/lib.rs`, `crates/db/src/lib.rs`, `bins/worker/src/run_tools/mod.rs`: one module line each |

**M** = `packages/adapters/src/messaging/bot-messages.ts`, **R** = `packages/adapters/src/runs/tools/run-tools-messaging.ts`, **P** = `packages/adapters/src/messaging/peer-request-history.ts`, **H** = `packages/adapters/src/bots/group-handoff.ts`, **G** = `packages/adapters/src/bots/group-post.ts`, **C** = `packages/core/src/bots/bot-messages.ts`, **S** = `packages/adapters/src/runs/tools/run-tool-selection.ts`.

## Scope
`message_bot`, `handoff_to_bot`, `post_to_group`. Not in it: returning a run's answer to the bot that asked (TOOL-22; it calls B11's function), `message_user` (TOOL-9), helpers (TOOL-23), other people's bots (MSG-28), managing groups (organizations).

## Today in Rust
No tool. `crates/db/src/messaging_turns.rs::append_turn` (MSG-10) writes message, task, both run rows, event and job in one transaction: use it, or `run_create::create` of ORG-11 where the message is written by other code. `ensure_member_thread` if the organizations area has it, else the function MSG-10 uses for a private chat.

## Tables
`messages` (blocks `bot_message_sent`, `bot_message_received`, `handoff`), `events`, `tasks`, `runs`, `public.rakazo_runs`, `threads`, `bots`, `chat_groups`, `chat_group_members`, `steering_messages`.

## What the database does itself
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). Keep the lock and the check of MSG-10 T2; the sender's own space is checked there. The recipient's bot may be in another space; `RKZ01` for that one becomes the failed tool answer `This space is paused`. Everything rolls back, so neither chat keeps a message.
- Insert order: thread → message → task → `runs` → `public.rakazo_runs` → rows that point at the run. `steering_messages.runId`, `external_messages.runId` and similar keys point at `runs`, not at `rakazo_runs`.
- `messages` is unique on (`threadId`, `clientNonce`): this is the unique violation B13 means. Other violations are errors, not repeats.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| B1 | Definitions word for word. `files` at most the attachment count limit. | `packages/adapters/src/tools/builtin-fleet.tool-definition.ts:407-485` |
| B2 | Offers. Background runs: none of the three. `message_bot`: another active bot of the same person in the space, and not inside a group (reason text from the prompt file). Handoff and post: the bot is in a group; both hidden in a member's private chat; handoff also where the group's bots may reply freely. | S:143-152,188-196,341-349, `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts:785-810,847-850` |
| B3 | Text: secrets removed, trimmed; empty `message is required`; over 8,000 characters the too-long text. Checked before any file is read. | R:223-227, C:6-9 |
| B4 | Address: id; else exactly one bot with that name; else exactly one ignoring case. | C:125-138 |
| B5 | Not found: `no bot found with that id or name. Bots reachable from this space (use bot_id): <name> (<id>); …`, at most 12, then `; and <n> more`; without candidates the other sentence. | M:104-130 |
| B6 | Private chats. A run from a member's private chat reaches only bots that keep a private chat with each member, in the same member's chat (created if missing); others never reach such a bot. Two texts. Shared bot without a chat: `<name> has no chat to deliver to`. | M:136-165 |
| B7 | Chain: hop = hop of the block that started this run + 1, else 1. Over 100: the limit text; not for an automatic return to the bot that asked. | C:17-45, M:204,220-234 |
| B8 | `files`: list of non-empty texts, trimmed, each once, at most the limit. Errors R:102-108. Their target is one of the run's person's bots (or a member of the group). | R:59-110,149-171 |
| B9 | Same computer (same id, neither switching): paths are normalized, must exist in their folder and hold no secret; they are listed under `Files on our shared computer:` at the end of the text, which must still fit 8,000. | R:174-247 |
| B10 | Otherwise copies: all files are read before the first is saved, and belong to the recipient (for a group: to the group). Errors end `. Nothing was sent.` | R:113-142 |
| B11 | `message_bot(run, sender, input, return_from: Option<Running, Ended, Waiting>, force_unread)` in `crates/db` is the one entry for this package and for TOOL-22. Without `return_from` the run must be `running`; with it the status fits (`Ended`: completed, failed, cancelled; `Waiting`: waiting for input). | M:171-195,307-324 |
| B12 | In the transaction: space takes work; both threads locked in id order; delivery key already there → "already sent"; run check B11; recipient not archived and still with the same chat kind. Texts M:292-343. | M:289-343 |
| B13 | Key `bot-message:<effect key>` on the recipient's message. Repeat, also by unique violation: success with `Already sent to <name> in this turn; it was not sent again.` | M:238-249,299-305,512-524 |
| B14 | Sender's chat: message of the bot with `bot_message_sent` (recipient, text, intent, `request` if none), not unread; `force_unread` sets `markUnread`; with `Running` its nonce is `bot-quiet-reply:<run>`. | M:265-272,345-357 |
| B15 | Recipient's chat: role user, `bot_message_received` (sender, text, hop, intent, `returnToMessageId` = the message of B14, `hasSharedFiles`, `markUnread`) and the files. | M:424-442 |
| B16 | Reply link: the request this delivery answers if one is found (B17), else the message this run's starter points back to, when the recipient is that bot and the intent is not `fyi` or the starter was an update, and the message still exists in that chat. | M:254-264,358-410 |
| B17 | Open request: search the recipient's chat newest first, 100 messages with bot blocks, for a request or question to the sender that no result has answered; a result without link settles one older request. Outcomes: found, none, unrelated, unknown (damaged or cut history). Beyond the 100, the linked request and its replies are read directly, again 100. | P:14-199 |
| B18 | No run is started, only the message saved, when this is an update in answer to the recipient's answer to an update, without files, no open request was found and the run did nothing for the person (checked over 100 messages; more counts as "did something"). `openRequest = unknown` then marks unread. | M:411-434,576-628 |
| B19 | Else task and run for the recipient: trigger `bot_message`, the run's person, the wake prompt; source = the new message, which gets the run's id. | M:443-473, `packages/core/src/bots/bot-messages.prompt.ts:133-180` |
| B20 | Two events `thread.message.created`. After commit: notify both chats, wake the run. Answer `{ok, botId, name, note}`. | M:474-541, R:385-391, prompt file 182-186 |
| B21 | Handoff: `group_id`, in a group this group by default; else `group_id is required outside a group chat`. In a private chat: the sentence at R:250-251. | R:438-443 |
| B22 | Group row locked first, then both threads in id order. Checks in order: group there; run still running with its lease; from inside a group only into that group; sender and target members; not itself. Texts H:46-163. | H:50-164 |
| B23 | Key `group-handoff:<run>` inside the group (one handoff per run), from outside `group-handoff:<effect key>`. A repeat returns the first result, else `recorded handoff is incomplete`. | H:100-134 |
| B24 | Hop from the source's `handoff` block, else its bot message; damaged source: `cannot verify the group handoff chain`; over 100: text H:160-163. | H:147-164 |
| B25 | Message in the group by the bot: `handoff` block (from, to, text, hop) and files, with the run only inside the group; task with the text as prompt; run `follow_up` for the target; event `group.handoff`; the group's time moves. | H:166-227 |
| B26 | Answer with the two notes; only inside a group `handed_off` is set, which ends the turn's tools (T1-5). | H:232-241, R:465 |
| B27 | Post, target: id or name, not both, not none; the bot is an active member; not the group it is in. Texts G:28-54, each ending `. Nothing was posted.` | G:23-56, R:474-478 |
| B28 | Post: key `group-post:<effect key>`; a file path with a secret is refused; text block and files as the bot's message, no run and no run id; event; group time. | G:63-130, R:481-489 |
| B29 | Answer `{ok, group, messageId, note: "Posted in <group>. It started no member."}`; a repeat gives the first post. | G:78-83,132-147 |
| B30 | Prompt parts for TOOL-3: teammates (descriptions together at most 8,000), group members, at most 40 groups. Offer them as functions in `crates/core` and `crates/db`. | prompt file 67-118, H:244-302 |

## Access
Recipients come from the run's space. Bots named in B5 are those of the space. A private chat's text never leaves it (B6, B21, B27).

## Transactions and order
Space → group → threads in id order → run. File reading and saving before the transaction; notifications after it.

## Build steps
1. Core: rules of C and the prompts with their tests copied as cases. 2. B17 as its own module. 3. `message_bot`. 4. Tool with offers and files. Second run: 5. handoff, 6. post, 7. B30.

## Acceptance tests
`pg_bot_messages.rs`:
1. Address table: id wins, two same names, case. (B4, B5)
2. Request: blocks, link back, run, prompt, two events, both run tables. (B14, B15, B19, B20)
3. Result links the open request; two requests and one unlinked result; 101 messages between; damaged message. (B16, B17)
4. Update to an update: saved, no run; with a file: run; person wrote meanwhile: run. (B18)
5. Same key twice and at the same time: one message, one run. (B13)
6. Two bots write to each other at the same time: no deadlock. (B12)
7. Private and shared in all four combinations. (B6)
8. Recipient archived; run stopped; space being deleted. (B12)
9. Hop 100 and 101; return at 101. (B7)
10. `return_from` with each status; `force_unread`. (B11, B14)
11. Handoff: inside, outside, foreign group from inside, not a member, itself, repeat, damaged source. (B22 to B25)
12. Post: each text of B27, repeat, no run. (B27 to B29)
`pg_bot_message_tools.rs`:
13. Offers table. (B2)
14. Same computer lists paths and respects 8,000; other computer copies; second file bad: nothing saved. (B9, B10)
15. After a handoff inside the group the next tool is refused. (B26)

## Traps
- The search of B17 filters by block kind; check in `content_rows.rs` that the kind is readable in a sealed row, and open the rest in Rust.
- `message_bot` answers `error` texts without the suffix `Nothing was sent.`; only file errors have it.

## Open points
- If workspace reading (tools area) is not on main: refuse a non-empty `files` with `files can't be sent yet. Nothing was sent.` and report it.
