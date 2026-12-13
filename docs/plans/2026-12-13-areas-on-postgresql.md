# Every area on PostgreSQL

Status: draft, the tickets trial is agreed by the owner (2026-12-13), the rest waits for the trial's result and the owner's go. Dev mode: sensitive. Tasks run back to back.

## Problem

About 275 of the 388 procedures that the web and mobile clients call answer from sample data in process memory, also when the API runs on PostgreSQL. The worker registers no bot tools and handles 6 of the 39 TypeScript job types. The owner wants all of them before the switch from TypeScript.

## Threat sketch

- Data: chats, files, keys, payment and mail data of several organizations in one database.
- Who: a signed-in member of another space, a former member, a member without the needed role.
- Rule for every area: the query itself limits rows to the caller's space and membership; a row the caller may not see gets the answer for an unknown id; a write checks the role in the same transaction.
- Secrets are written and read only through the existing key ring; never in a log, an error or a response that TypeScript would not give.

## Who does what

| Role | Who | Work |
|---|---|---|
| Example and acceptance tests | Ari (hexe) | One complete area, the shared helpers, and for each delegated area the PostgreSQL acceptance tests, before its implementation |
| Delegated areas | Muse Ember 1.1, as a workflow in the Muse command line | Areas that mostly store and read rows |
| Kept areas | Ari | Bot tools, computers, saved keys, organization roles, billing, sign-in to connected services, approval rules, background jobs |
| Review and release | Claude Opus 5.5 | Every area, pinned to a commit; the coordinator runs PostgreSQL tests and the full check |

## Rules for a delegated area

1. Acceptance tests are fixed before work starts. The implementer may add tests, never change or remove one. The coordinator compares the files with the base commit.
2. Every acceptance suite restarts the API state on the same database and reads again, and repeats each call as a member of another space, a former member and a signed-out caller.
3. A procedure counts as done when it is on the PostgreSQL allow list and its path reaches no sample store.
4. One area, one worktree, one commit. No other router is edited.
5. Two failed correction rounds move the area to Ari.

## Order

| Step | Content | Owner |
|---|---|---|
| 0 | Allow list: PostgreSQL mode refuses what is not connected | Ari |
| 1 | Example area: trusted link sites and scratchpad, shared helpers, acceptance tests for tickets | Ari |
| 2 | **Trial: boards and tickets** | Muse |
| 3 | Decision on the trial (below) | owner |
| 4 | Bot tools with computers; models and saved keys; memory | Ari |
| 5 | Organizations, spaces, account; tool connections; skills | split by the trial's result |
| 6 | Notifications and messaging with their jobs | split |
| 7 | Billing, meetings, voice, pages | split, billing with Ari |
| 8 | Switch rehearsal: real database role, a copy of real data, live providers | coordinator and owner |

## Trial measure

Recorded for tickets (Muse) and for the example area (Ari): acceptance tests passing at first delivery, review findings by severity, correction rounds, lines changed after delivery, and cost where the tool reports it. Muse takes further areas if no finding is critical or about access, and at most one correction round was needed.
