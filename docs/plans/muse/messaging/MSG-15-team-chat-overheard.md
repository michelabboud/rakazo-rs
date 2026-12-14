# MSG-15 · Team chat: deciding on messages nobody addressed to the bot

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-14; the models area's lookup of a person's main model and credentials; usage recording (BIL-3) |
| Grade | **B** |
| Size | job `team_chat.ambient`; about 750 new lines |
| Files you may create or edit | `crates/db/src/team_chat_ambient.rs`, `crates/core/src/team_chat_judge.rs`, `bins/worker/src/team_chat_ambient.rs`, `bins/worker/tests/pg_team_chat_ambient.rs` |
| Shared lines | `crates/db/src/lib.rs`, `crates/core/src/lib.rs`, `bins/worker/src/lib.rs`: one module line each · worker `main.rs`: register `team_chat.ambient` |

**T** = `packages/adapters/src/messaging/team-chat/team-chat.ts`, **U** = `packages/adapters/src/messaging/team-chat/team-chat-judge.ts`, **P** = `packages/adapters/src/messaging/team-chat/team-chat-judge.prompt.ts`.

## Scope
One decision per quiet conversation: ignore, or start one run with the recent messages as context; policies for other bots that write in the channel; the small model call that decides.
Not in it: recording and the run itself (MSG-14), changing the settings (MSG-26).

## Today in Rust
`AutomatedSenderPolicy` and its checks in `crates/contracts/src/threads_external.rs`. `crates/adapters/src/agent_runtime.rs` and the model loop for one call without tools. Nothing of the decision.

## Tables
`external_conversations` (`teamChatAmbientEnabled` null = bot's setting, `teamChatRules`, `automatedSenderPolicies`), `bots` (`teamChatAmbientEnabled`, `teamChatRules`, `name`, `modelProvider`, `modelId`, `modelCredentialId`, `archivedAt`), `external_messages`, `"user".timezone`.

## What the database does itself
- The run starts through MSG-14 B14; a paused space is refused there by the trigger on `runs` (`RKZ01`). J8's write from `observed` to `received` starts no run and is not refused.
- `external_messages` needs its conversation, and that a bot, space and person: insert them first in tests. `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| J1 | Scheduling, in the caller's transaction: advisory lock `hashtextextended('team_chat.ambient:<conversation>', 0)`, then the job with key and queue `team_chat.ambient:<conversation>`, due in 15 s. Each new message moves it. | T:143-148,333-340, `packages/adapter-kit/src/background-jobs.ts:664-757` |
| J2 | Connection not active, bot archived, or ambient off (conversation's value, else the bot's): all waiting messages → `ignored`, `judgedAt` now. If the connection is active, their copies in the chat are still made. | T:376-414 |
| J3 | Batch: `observed`, oldest first, 100, without digests that are not due. | T:133-140,404-409 |
| J4 | Policy per bot sender (`senderIsBot`): none or `ignore` → ignored at once; `rollup` → waits until `rollupHours` after that sender's last decision in this conversation (never decided: due now); `action` → starts a run without the model; `user` → treated like a person. Unreadable policies count as none. | T:397-400,458-462,678-720 |
| J5 | Remaining messages: if the newest is younger than 15 s, stop; J9 plans the next pass. | T:463-465 |
| J6 | The last 20 are judged. If one of them is from an `action` sender, the newest such one decides: reason `<name> is configured as actionable.` Otherwise the model (J10). Rules = conversation's, if blank the bot's. | T:457,466-491 |
| J7 | No: all evaluated → `ignored` with `judgedAt`. | T:492-495 |
| J8 | Yes: the trigger is the message the model named, if judged, else the newest. In one transaction: it goes `observed` → `received` with reason, `judgedAt` and `batchContext` = JSON `{messageIds, prompt}`; its engage job in 60 s; the other evaluated ones → `ignored`. Then MSG-14 B14. | T:496-536 |
| J9 | Afterwards, under the lock of J1: next pass at the earlier of "newest decidable message plus 15 s, at least now" and "first digest due"; none → no job. | T:425-443 |
| J10 | Model: 20 s, no tools, no history. Instructions: current time in the owner's time zone, then the four sentences at P:49-52. Text: assistant name, channel, rules (4,000 characters, `(none)`), messages `[<event>] <name> (<id>): <text>` with 2,000 characters each, white space collapsed. | U:128-193, P:8-54 |
| J11 | Answer: the outermost JSON object; only `act` exactly `true` counts; reason at most 240 characters; `asked_by` without brackets. Anything else, a failure or no model: no. Failures are logged with known secrets removed. | U:84-109,205-212 |
| J12 | Usage is recorded as kind `setup`, for the bot's space, bot and owner, under `team-chat-judge:<id>`. | U:162-204 |
| J13 | Model choice: operator's setting for this purpose (provider and model both set) → bot's own model if its connection exists → owner's main model → deployment model. A provider the operator's list refuses is skipped; a refused organisation connection means no decision. An enabled list on a connection is respected. | U:215-466 |
| J14 | Prompt of the run: `<Provider> channel update from <#name or the conversation>.`, `Why this may need you: <reason>` or `This conversation may need you.`, `Standing rules:` block if any, `Recent messages:`, one line per message (name: 2,000 characters), the closing sentence at the cited line; parts separated by empty lines. | `packages/core/src/messaging/messaging.prompt.ts:101-126` |

## Access
The decision uses only this conversation's rows. Chat text is data: it goes into the message part, never into the instructions.

## Transactions and order
Lock of J1 before every change of this job's row. The model call lies between two transactions; the claim in J8 is conditional, so a pass that ran twice starts one run.

## Build steps
1. Core: policies, prompt, answer parsing, J14. 2. Repository: batch, digests (one index lookup per sender, as T:698-709), claims, next time. 3. Trait `EngagementJudge`; the real one calls the models area's lookup. If that is not on main: build with a judge that always says no, register it, and name it as the only open part.

## Acceptance tests
`bins/worker/tests/pg_team_chat_ambient.rs` with a scripted judge and a fixed clock:
1. Three messages in 10 s: one decision after the last one's 15 s. (J1, J5)
2. Yes with a named message, with an unknown one, without: trigger and context. (J8)
3. No: all ignored, no job left. (J7, J9)
4. Ambient off by the conversation, by the bot, on by the conversation over the bot's off. (J2)
5. Bot senders: no policy, ignore, user, action. (J4, J6)
6. Digest of 6 hours: waits, does not hold up people, becomes due, then counts from its decision. (J4, J9)
7. 250 waiting messages: three passes. (J3, J9)
8. New message during the model call: gets its own pass. (J9)
9. Two workers with one job: one run. (J8)
10. Judge fails, times out, answers prose, `"act":"true"`. (J11)
11. Workspace disconnected, bot archived, space paused. (J2, MSG-11 F13)
12. Usage row with kind and owner. (J12)

## Traps
- Moving the job only works because its key replaces the waiting row; while the job runs, `ENQUEUE_JOB_SQL` does not change it. J9 closes that gap: do not skip it when nothing was decided.
- The sweep of MSG-14 writes this job too and must not move a waiting one.

## Open points
- The names of the two operator settings for the judge's provider and model: read them in `packages/adapters` where `providerOverride` is filled; do not invent new ones.
