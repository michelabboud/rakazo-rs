# MSG-12 · Group chats, and routines that a chat message starts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-10 |
| Grade | **B** |
| Size | no procedure; about 950 new lines |
| Files you may create or edit | `crates/db/src/messaging_groups.rs`, `crates/db/src/inbound_routines.rs`, `crates/core/src/routine_events.rs`, `bins/api/src/messaging_groups.rs`, `bins/api/src/messaging_direct.rs` (one call), `bins/api/tests/pg_messaging_groups.rs` |
| Shared lines | `crates/db/src/lib.rs`: two module lines · `crates/core/src/lib.rs`: one · `bins/api/src/lib.rs`: one · `app.rs`: the sink's `group` part |

**G** = `apps/api/src/messaging/messaging-channel-events.ts`, **W** = `apps/api/src/messaging/messaging-routine-wakes.ts`, **H** = `apps/api/src/webhooks/webhook-inbound.ts`, **R** = `packages/core/src/routines/inbound-routine.ts`.

## Scope
Who belongs to a group, invitations, the one introduction, a group message for every approved member's bot; message routines for direct and group messages.
Not in it: answers into groups (MSG-7), answering an invitation (MSG-3, MSG-10), workspace channels (MSG-14). Web and GitHub webhooks use `inbound_routines.rs` from their own area.

## Today in Rust
`messaging_rest.rs` gives departures, roster, roster time. Routine rows: `crates/db/src/routines.rs`; `RoutineEventFilters` in contracts. Nothing matches an event against the conditions yet (`crates/core/src/routine_events.rs` is new). `crates/adapters/src/context.rs` `escape_prompt_data`: move it to core and re-export it there.

## Tables
`messaging_channels` (`threadId` unique, `provider`, `name`, `rosterSeenAt`, `introPostedAt`), `messaging_channel_members` (unique `channelId`+`address`; `identityId`, `status` invited, approved, declined, left), `messaging_identities`, `messaging_outbound`, `messages`, `routines`.

## What the database does itself
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). Keep the lock and the check of MSG-10 T2; map `RKZ01` to the same outcome as a paused space in G14, never to an internal error or a retry.
- Insert order: thread → message → task → `runs` → `public.rakazo_runs` → rows that point at the run. `steering_messages.runId`, `external_messages.runId` and similar keys point at `runs`, not at `rakazo_runs`.
- `messaging_channel_members.channelId` cascades with its channel; `identityId` has no foreign key, so a deleted identity leaves the member row behind: treat such an id as "no identity". `updatedAt` has no default here: every insert and update sets it from the database clock.
- Triggers on `routines` clear its stored approval and failure pause when the row changes. Do not repeat that here.

## Behaviour
Groups:

| Id | Rule | TS file:line |
|---|---|---|
| G1 | Create or update the channel by thread id; name cleaned, changed only if one was given. | G:28-33 |
| G2 | Departures: apply to every channel of the same chat (thread id = `<a>:<b>` of the first two parts, or beginning with that and `:`). Bot left: all `invited` and `approved` → `left`. Else the named addresses. Nothing else happens. | G:40-64 |
| G3 | Sender's person deactivated: stop. | G:66-71 |
| G4 | Participants = roster plus sender. Roster time counts only with a roster; more than 5 min ahead of now: no membership change at all, the message itself goes on. | G:73-100 |
| G5 | In one transaction with the channel row locked: a roster time not newer than `rosterSeenAt` changes nothing; else it is stored. | G:101-112 |
| G6 | An identity counts only if it is its bot's shared one (bot shared, owned by that person). A member whose space is paused is left as it is. | G:113-124 |
| G7 | New address: member `invited`, with the identity if any. Known address with another identity id: correct it, and invite again if `invited`. Status `left`: back to `invited`, and invite. `declined` stays. | G:125-165 |
| G8 | With a roster: members not in it, `invited` or `approved` → `left`. Without one: no removal. | G:168-180 |
| G9 | Invitation (not to a deactivated person), key `invite:<channel>:<identity>`, replaces the earlier one: `"<name or a group chat>" was linked to your Rakazo agent. Reply YES to let your agent join the conversation there, or NO to stay out.` Rows in order of identity id, in the same transaction. | G:181-187,291-309 |
| G10 | After the commit: in the person's chat a system message `You were added to the group chat "<name>". Reply YES in this conversation to join it with your agent.`, then send. | G:188-190,311-331 |
| G11 | Someone without identity and no introduction yet: row `intro:<channel>`, kind `intro`, text at the cited line; set `introPostedAt` in the same transaction. | G:192-209 |
| G12 | Message without text, media address or file: stop. Sender not `approved`: stop. | G:211-218 |
| G13 | Label = first word of the sender's person's name, cleaned, else the address. | G:220-225,333-341 |
| G14 | For each approved member with identity: skip deactivated, paused, bots that are not shared. Routines first (W rules); if one starts, no turn. No text → no turn. Turn: one `channel_message` block (provider, transport, channel id, address, label, text, hop 0), prompt `[Group "<name or group>", <label>]: <text>`, trigger `messaging`, nonce `messaging:<platform>:<message id>`, with the linked-chat check of MSG-10 D10. | G:227-277 |
| G15 | Check lost or a space being deleted: next member. Any other failure: the delivery fails and comes again; those already served are not served twice. | G:278-281 |

Routines:

| Id | Rule | TS file:line |
|---|---|---|
| W1 | Candidates: this bot and space, active, `messageProvider` = platform, `userId` = the identity's person, and `memberUserId` empty, or that person in their own chat of a private bot. Newest change first. | W:48-68, H:308-325 |
| W2 | Condition `eventFilters.chat`: text (content plus transcripts) contains one of `contains`; every field in `where` matches one of its values. Fields: `from`, `channel` (if named). No condition passes all. | W:17-26,69-73, R:99-166 |
| W3 | Matching ignores capitals. Text fields: contains, or equals for the fields the contract lists as whole. Numbers: equal. Yes/no: `true`,`yes` / `false`,`no`. Missing field: no. | R:96-137, `ROUTINE_EVENT_WHOLE_FIELDS` in `packages/contracts` |
| W4 | Conditions that cannot be read: that routine starts nothing; logged once with its id. | `packages/adapters/src/routines/routine-triggers.ts:172-202` |
| W5 | One turn for all that match. Text: `Run routine "<name>":` and the trimmed prompt per routine, an empty line, `Inbound messaging event:`, then the event. | H:359-373, R:11-13 |
| W6 | The event: `[Messaging Event: <platform>]`, the warning line, and the fields as JSON with two spaces, escaped, inside `<untrusted_delivery_payload>`. Field order and optional fields as cited. | W:75-101, `apps/api/src/messaging/inbound-delivery.prompt.ts:4-40` |
| W7 | Blocks: `delivery`, text, files. Trigger `webhook`, parallel run allowed, no author. Nonce `messaging:<bot>:<base64url SHA-256 of "<platform>:<message id>">`. | H:375-402, `packages/adapters/src/webhooks/inbound-delivery.ts` |
| W8 | Model pin only if all routines of the turn agree (both or none pinned, same provider, model, level). | `packages/adapters/src/models/model-selection.ts:1194-1220` |
| W9 | Already delivered to another chat of this bot and person: nothing. A private-only routine needs the linked chat checked as private. Chat moved: once more, but not with files. | H:403-439 |
| W10 | If any routine matched, the message starts no ordinary turn, also if the turn existed already. Order for direct messages: before the ordinary turn, not if quieted by STOP. | W:141, `apps/api/src/messaging/intake/direct-intake.ts:662-671` |

## Access
A group message reaches a bot only through its owner's approval (G14). A routine runs only for the person whose identity brought the message (W1).

## Transactions and order
Membership: channel row → members → outbound lanes by identity id. Each bot's turn is a transaction of its own.

## Build steps
1. `routine_events.rs` (W2, W3, W5, W6) pure. 2. `inbound_routines.rs`: `deliver(bot, thread, source, routines, prompt, files, key, claim)`; sources `webhook`, `github`, `messaging`, `email` with the five heading lines at H:363-371. MSG-14 and MSG-20 reuse it. 3. Groups.

## Acceptance tests
`bins/api/tests/pg_messaging_groups.rs`:
1. First message with roster: channel, members, one invitation, one introduction. Again: nothing new. (G7, G9, G11)
2. Older roster after a newer one; equal time; 6 min ahead; two at once. (G4, G5)
3. Removed member and returned member; declined member returns as declined. (G7, G8)
4. Departure in a topic ends membership in all topics; bot left. (G2)
5. Unlinked and linked again: member reattached and invited. (G7)
6. Private bot, paused space, deactivated person: no invitation, no turn. (G3, G6, G14)
7. Two approved bots: one turn each; second one's space being deleted: first still served. (G14, G15)
8. Not approved sender: nothing. (G12)
9. Routine on direct and group message: one run, no ordinary turn; condition on sender, on word, unreadable condition. (W1 to W4, W10)
10. Text in the event that looks like a routine heading or closes the tag stays data. (W5, W6)
11. Two routines with same and with different models. (W8)
12. Member's private routine: only in their own chat. (W1, W9)
13. Delivery fails after the first bot; repeated: first bot once, second served. (G15)

## Traps
- Routine text lies before the event, and code elsewhere relies on that order to tell them apart.
- `left` then `invited` is the normal way back; never go straight to `approved`.

## Open points
None.
