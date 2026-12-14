# ORG-13 · A message to a group starts its members

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-11, ORG-12, ORG-34, ORG-9, TOOL-11 |
| Grade | **B** (several runs from one message). Deep review after the run |
| Size | `threads/send` with `groupId`; about 900 new lines without tests |
| Files you may create or edit | create `crates/core/src/composer/group_mentions.rs` (with `mod.rs` if the folder is new), `crates/db/src/group_send.rs`, `crates/core/tests/group_mentions.rs`, `bins/api/tests/pg_group_send.rs`; edit `bins/api/src/store_pg.rs` (only inside `send_message` and `resolve_send_artifacts_pg`) |
| Shared lines | `crates/core/src/lib.rs`: module line · `crates/db/src/lib.rs`: `pub mod group_send;` |

**TT** = `apps/api/src/threads/thread-target.ts`, **GM** = `packages/core/src/composer/group-mentions.ts`.

## Scope

Who in a group a person's message reaches; answering, joining, stopping and starting runs for each of them, in one transaction.

Not in it: how a member writes its reply or stays silent (TOOL-9; it asks G17), a bot's own message into a group and the text about groups in the instructions (MSG-27, TOOL-12), group rows (ORG-9, ORG-10), the alert to other people (MSG-22, MSG-24).

## Today in Rust

- `send_message` accepts `groupId`, stores message and event, and answers a `runId` that exists nowhere. No member is started.
- ORG-11: `run_create`, `send_routing::{active_runs, choose, add_steering}`. ORG-12: `send_after_commit`. ORG-34: `cancel_thread_runs`, `finish_stop`. TOOL-11: `answer_with_text_in` and its retire function.
- The worker reads `runs.groupReplyOptional` nowhere yet.

## Tables

As ORG-11 and ORG-12, plus `chat_groups` (`updatedAt`), `chat_group_members`, `bots` (`name`, `archivedAt`), `connections` (names of mentioned connections).

## Behaviour

Who is named (pure, `group_mentions.rs`):

| Id | Rule | TS file:line |
|---|---|---|
| M1 | `mentions` of the input: a plain string means a bot; `{kind,id}` with kinds `bot`, `group`, `routine`, `connector`. Only `bot` counts here; a bot that is no member is ignored. | TT:118-141; GM:172-178 |
| M2 | In the text, `@Name` names a member. Case does not matter. Each `@` takes the longest name that fits. Before `@` and after the name there must be no letter, digit, `_` or `-`; Chinese, Japanese and Korean letters do not join, except after a name that itself ends in one. | GM:26-82 |
| M3 | Words for everyone: `everyone`, and `all` and `所有人` unless a member has that name. `all` and `所有人` do not count in code, in a link, in a Markdown link, after one of `/ \ . @ +`, or before `.`, `/` or `\` with a following word character. `everyone` always counts. | GM:84-152 |
| M4 | A word for everyone names all members. Otherwise the members of M1 and M2; a name already given by a chip does not name a second member of the same name. | GM:165-202 |
| M5 | Nobody named, and the message replies to a message of a current member (the reply target, else the first picked quote): only that member, reply required. | TT:326-339, 375-388 |
| M6 | Nobody named and no such reply: all members, reply **optional**. | TT:340; GM:204-208 |

Port the tests of `packages/core/src/composer/group-mentions.test.ts`. JavaScript's look-behind is not in the `regex` crate: write M2 and M3 as a scan over characters.

The send:

| Id | Rule | TS file:line |
|---|---|---|
| G1 | Space lock (ORG-11 C10) → group row (ORG-9 `lock_group`) → its active members in order. Archived, other space, or fewer than 2: 404 "Resource not found". | TT:291-319, 907 |
| G2 | Attachments: files of the group, or of a member bot, as the cited function decides; limits of `artifactIds` as for a bot. | TT:911-917; `apps/api/src/content/artifacts.ts` (`resolveGroupSendAttachments`) |
| G3 | Mentioned connections must be the sender's own connected ones, else 404; their names go into the prompt as for a bot. | TT:143-160, 918-922 |
| G4 | Thread `FOR UPDATE`; then the active runs of the chosen members in this thread. | TT:924-946 |
| G5 | Reply optional, and one of the **sender's** runs waits for an answer that can be typed: the message goes to that member alone, reply required. With several, the one with the latest `updatedAt` (ties: larger id). A card that needs a click does not count. | TT:947-963, 343-373 |
| G6 | The message is stored with author and nonce. | TT:974-987 |
| G7 | Typed "stop" (ORG-12 B8 conditions), and any member, or a helper started from this chat, has an active run: group `updatedAt` = now; the event carries `runIds: [that run]` and its bot; `cancel_thread_runs` for all members with the note by that bot. Answer: that run. | TT:988-1035 |
| G8 | For each chosen member's run in `waiting_input`: another person's is left alone; with a reply to a question card only that card's run is tried; otherwise TOOL-11 answers it, or closes the question when the text does not answer it. | TT:1043-1064 |
| G9 | For each chosen member, in the order of M4 or of the members: | TT:1082 |
| G9a | an answered run → that run; `groupReplyOptional` = false; a steering row under ORG-12 B9. | TT:1083-1100 |
| G9b | else a run that holds the chat (ORG-12 B1). With several: one the sender can join before a conversational one before others. Steering row (`runId` only if it can be joined). If somebody was named and the run is conversational: its `groupReplyOptional` = false. | TT:1039-1041, 1065-1072, 1101-1117 |
| G9c | else a new run through `run_create::create`: trigger `user`, `group_reply_optional` = M6, nonce `send:<message id>:<bot id>`. | TT:1118-1146 |
| G10 | `messages.runId` = the first of these runs whose person is the sender; none → null. | TT:1148-1157 |
| G11 | For the members with a **new** run: older queued runs end (ORG-11 C5, but of any person). | TT:1158-1167 |
| G12 | Group `updatedAt` = now. | TT:1169 |
| G13 | Event: bot = that of G10's run, else of the first run; `runId` = G10's run; `runIds` = all runs in order; other fields as ORG-11 C6. | TT:1150-1189 |
| G14 | Answer: first run's `taskId`, `runId`; `seq`; `runIds` all. | TT:248-257 |
| G15 | Repeated send: ORG-11 C9; `runIds` from the event, so the order is the first one's. | TT:196-221 |
| G16 | After the commit: as ORG-12 B10 and B11 for every run of G14, notify, signal `runs`. | TT:1213-1237 |
| G17 | May a member stay silent? Asked when the reply is ready, not at the start: the run's `groupReplyOptional` is still true **and** no message with this `runId` and role `bot` exists. `group_send::silence_still_allowed(conn, run_id)`; TOOL-9 T9-17 calls it. Not allowed: the run ends with a reply as any other. | `packages/adapters/src/runs/lifecycle/run-complete.ts:74-90` |

## Access

Every member of the space may write in every group of it. Files and connections are checked for the sender, never for another member.

## Transactions and order

Space → group → thread → runs (by id) → message → answers → steering and new runs → event. One transaction for all members: either all are started or none. Three attempts (ORG-11 C12).

## Build steps

1. `group_mentions.rs` with its tests.
2. `group_send.rs`: pure `plan(members, named, replied_bot, runs, sender) -> Vec<MemberRoute>`, then `execute`; `silence_still_allowed`.
3. `send_message`: branch on `groupId` after the shared first part (quotes, reply, sealing). If the function grows, move both branches to files of their own and keep `send_message` as the frame; do not change the bot branch's behaviour.

## Acceptance tests (`bins/api/tests/pg_group_send.rs`)

1. Three free members, nobody named: three runs in member order, all optional, one message, one event with three ids. (M6, G9c, G13, G14)
2. `@B`, a chip for B, a reply to B: one run, required. (M4, M5)
3. `@everyone`: three runs, required. (M3)
4. B works for the sender, C works for another person, A is free: rows for B (bound) and C (unbound), a run for A; `messages.runId` is B's. (G9b, G10)
5. B's optional run works, the sender writes `@B …`: the run's reply becomes required. (G9b)
6. Two members wait with questions, plain text: the latest question is answered, nobody else started. A card that needs a click waits: all members are started. (G5)
7. Reply to another person's question: that card stays open. (G8)
8. "stop" with two running members and a helper: all three cancelled, one note. (G7)
9. Same nonce twice and 10 times at once: one message, the same ids in the same order. (G15)
10. A member is archived between the lookup and the send; only one active is left: 404 and no row. (G1)
11. A foreign connection as mention, a file of a bot outside the group: refused, no row. (G2, G3)
12. Two people send at the same moment, 30 rounds: each free member gets one run and one row, no deadlock. (order)
13. Former member, other space, signed out. (Access)
14. An optional run works, the sender names the member meanwhile: silence is no longer allowed. The same after an open card of this run. (G17)

## Traps

- An existing test may expect a group send that starts no run. Change only that assertion and name it in the report.
- Names may contain characters with a meaning in patterns, and may be equal in two members: the text then names both.

## Open points

None.
