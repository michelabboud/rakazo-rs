# ACC-24 · Bot tools on the person's own computer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-14 (`PairedComputers`), TOOL-1, TOOL-5, TOOL-17 (output of a command), TOOL-39 (`RunFacts`), TOOL-10 (step 6 only) |
| Grade | **C** (commands on a person's computer, approvals): acceptance tests 1 to 10 exist before the run; deep review |
| Size | 4 tools, 1 decision; about 1,000 new lines without tests |
| Files you may create or edit | create `crates/core/src/computers/host_screen.rs`, `bins/worker/src/run_tools/owner_device.rs` (exists if ACC-16 ran first), `bins/worker/src/run_tools/user_computer/{mod,decide,shell,screen}.rs`, `bins/worker/tests/pg_user_computer_tools.rs`; edit the file of TOOL-5 that makes the plan (one branch, step 3), the file of TOOL-39 that fills `RunFacts` (the fields `user_computer` and `phone_app_usage`) |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `register` line · `crates/core/src/lib.rs`: module line |

## Scope

Bot tools `user_computer_list`, `user_computer_shell`, `user_computer_observe`, `user_computer_act`. The rule whose device a run may use. The decision whether the person is asked.

Not in it: reading the output of a command (TOOL-17 writes that helper, this package calls it), the connection (ACC-14), pairing (ACC-13), the words about the computer in the instructions (TOOL-12 T12-13), `phone_app_usage` (ACC-16), bringing the output of a finished command into a later turn (TOOL-17 and TOOL-3), the switch "Use my computer" of a routine (routines area).

## Today in Rust

Names only: `crates/contracts/src/bots_builtin.rs:53-56`, `crates/core/src/approvals.rs` (46, 84, 128-130). `bins/supervisor/src/spec.rs` has the time limit of a command (`sandbox_command_timeout_ms`, 715): the same rule, in another program.

## Tables

`external_effects` (`kind`, `status`, `request`, `createdAt`, `spaceId`, `runId`), `runs` (`userId`, `routineId`, `taskId`, `trigger`), `routines` (`userId`, `botId`, `inChat`, `watch`, `computerPromptHash`), `tasks.prompt`, `threads.groupId`, `steering_messages` (`runId`, `claimedAt`, `originTrigger`). Read only; the effect rows are written by TOOL-1.

## Behaviour

TS: **U** = `packages/adapters/src/runs/tools/run-tools-user-computer.ts`, **Q** = `run-tool-request.ts`, **G** = `run-tool-gate.ts` (beside U), **A** = `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts`, **O** = `packages/adapters/src/routines/routine-owner-computer.ts`, **H** = `packages/adapters/src/computers/screens/host-screen.ts`, **S** = `packages/adapters/src/computers/sandbox/shell-command-stream.ts`.

**Whose device** (`owner_device.rs`, also for the phone)

| Id | Rule | TS |
|---|---|---|
| D1 | Owner of the device: nobody in a run from a messaging channel of other people, or when the run's person is not the bot's owner. Trigger `routine`: only with D2. Trigger `user` or `follow_up`: only when the message that started it is from a person. Every other trigger: nobody. | U:53-72; A:623-630 |
| D2 | A routine run may, when the routine is of this bot, has `computerPromptHash`, and: not in a chat, no watch, routine and bot belong to the run's person, the thread is no group, the bot has no routine that outside events start, and the fingerprint of the task's text equals the stored one. The reasons and the log line `routine.owner_computer_refused` as cited. | O:25-74, 91-173 |
| D3 | Checked again before **every** call: a routine that lost D2 → `This routine no longer has permission to use the user's computer.` (`phone` for the phone). A claimed steering message of this run with origin `webhook` or `routine` → `A webhook joined this run, so the user's computer is off until the run ends.` or `A routine joined …`. | Q:119-141 |

**Offering**

| Id | Rule | TS |
|---|---|---|
| F1 | Decided by what is **paired**, not by what is connected, so that the tool list does not change within a conversation. No owner, or `user_computer_shell` is switched off for the bot: none of the four. The list fails: none, one warning. | A:631-655 |
| F2 | `user_computer_shell`: a paired computer that is not screen-only. `observe` and `act`: a paired computer with platform `darwin` or `win32`. `list`: any of them. | A:647-653; `run-tool-selection.ts:349-351`; `packages/adapters/src/computers/host/user-computer-tools.ts:16-19` |
| F3 | `UserComputerFacts { state: Paired, Unpaired or none, connected }`: no computer paired → `Unpaired`; connected = one of them now. Read when the run starts. | A:643-655 |
| F4 | `observe` and `act` are `Deferred`, `list` and `shell` `Listed`. Names, descriptions, schemas word for word. | `packages/adapters/src/tools/builtin-computer.tool-definition.ts:266-358` |

**Before the decision** (`prepare`, in this order)

| Id | Rule | TS |
|---|---|---|
| B1 | No owner → code `user_computer_unavailable`, `The user's computer is not available in this run.` A helper → `helper_user_computer`, `Helpers cannot use the user's computer.` D3 → `user_computer_unavailable`. All four tools. | Q:487-498 |

**The decision** (shell, observe, act; `list` needs none)

| Id | Rule | TS |
|---|---|---|
| G1 | It replaces `plan_action_gate` for these three tools. In this order: a rule blocks → deny (texts of T5-14). Trigger `routine` and the run is tainted beyond the own computer → ask. Mode never → allow. No computer paired → ask. Then G2. An "always allow" rule does not matter, and the automatic review is not asked. | U:74-96; G:446-447 |
| G2 | Allowed when an earlier effect exists: same space, run of the same person, status `approved`, `executing`, `completed` or `uncertain`, created at or after the person's oldest pairing that still holds (`paired_since`). For `shell`: kind `user_computer_shell`. For `observe` and `act`: kind one of the two **and** the same app (G3). Else ask. | U:94-133 |
| G3 | App name: every character outside letters, digits, space and `.&'+-` is removed, white space joined, trimmed, 60 characters; compared in lower case. An empty name → ask. Read the rows newest first in pages of 200, until found or at the end. | U:110-135; `user-computer-tools.ts:21-28` |
| G4 | The plan is "ask", the call is not a replay: check M1 first with the computer it would reach. Not fitting → no card, no effect, audit `denied` with reason `user_computer_unsupported`, code `user_computer_unsupported`, text of M1. Offline or an error: leave it to the call. | G:479-492; U:185-200 |
| G5 | Cards: shell `Run on your computer?` with `cd <cwd>` and the command as code; screen `Use <app> on your computer?` with one line per action. Answers `Allow in this space` and `Deny`. TOOL-5's `card_text.rs` ports them; check that they are there. | `packages/adapters/src/approvals/approval-ask.ts:206-247, 597-621` |

**Reaching the computer**

| Id | Rule | TS |
|---|---|---|
| M1 | A screen tool on a platform without screen control: `That computer has no screen control. Use user_computer_list and pass the computerId of a Mac or Windows computer.` Shell on a screen-only computer: `That computer allows screen control only. Use the screen tools, or pass another computerId from user_computer_list.` | U:175-183, 206-209 |
| M2 | `computerId`, when given: text, not blank, at most 64, else `computerId must be a non-empty computer id from user_computer_list.` | U:211-216 |
| M3 | Not connected: with an id `The selected computer is disconnected or not allowed for this user. Use user_computer_list to see available computers.`; without the text of U:51. The lookup fails: warning `user_computer.lookup_failed`, `Could not reach the user's computer just now. Try again shortly.` | U:50-51, 159-173, 202-205, 279-284 |
| M4 | The order in a call: M2 → M3 → M1 → the work, always with the id of the computer found, so that all requests of a call reach the same one. | U:275-319 |

**The four tools**

| Id | Rule | TS |
|---|---|---|
| L1 | `list`: the connected computers `{computers: [{computerId, name, platform, bound}]}`. | U:260-273 |
| X1 | `shell`: requests `provision {botId, runId}`, then `environment` (gives `platform`, `home`, `shell`), then `execute {command: {argv, cwd, timeoutMs}}`. | U:291-319 |
| X2 | argv: Windows `[shell, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", command]`, else `[shell, "-lc", command]`. By the platform of the **device**. | `packages/adapters/src/computers/host/native-shell.ts:2-9` |
| X3 | `cwd`: missing, blank or `~` → home; `~/x` → below home; relative → from home. Outside home: `cwd must be inside the user's home folder; cd elsewhere within the command`. Path rules of the device's platform, on text only. | U:137-150 |
| X4 | Time limit: `SANDBOX_COMMAND_TIMEOUT_MS`, a whole number from 1 ms to 60 min; larger → 60 min; else 5 min. | `packages/core/src/node/sandbox-command.ts:1-36` |
| X5 | Result `{stdout, stderr, code}`; a command that goes on `{stdout, stderr, code: null, running: true, notice}`. Any failure but a stopped run: `The user's computer did not finish the command: <reason>`, redacted. | U:322-334 |
| Y1 | `act`: 1 to 24 actions of the seven kinds with the limits of H:11-48. First problem only: `actions.<path>: <message>` or `actions: <message>`. | U:337-360 |
| Y2 | The computer gets the cleaned app name (G3), never the raw one. Empty: `app must name an app on the user's computer.` `query`: trimmed, left out when empty. | U:339-346, 366-368 |
| Y3 | Request `screenObserve {app, query?}` or `screenAct {app, actions}`, with `botId`, `runId`. | U:382-390 |
| Y4 | Text for the model: note, line break, JSON `{app, title?, width?, height?}`, line break, the rows; plus the picture when the model sees pictures. Note: `observed`, or `completed <n> of <m> action(s)` with `; stopped: <error>`. All redacted. **Stored** in the effect is only the JSON. | U:391-402, 413-436 |
| Y5 | `act` without a new look: `{completed}`, with `error: <note>` when one stopped it. Failure: `The user's computer did not finish: <reason>`. | U:398-410 |
| Y6 | Every result counts as outside content, but not "beyond the own computer" (`tainted`, not `tainted_beyond_own_computer`). | `packages/adapters/src/runs/assembly/run-context.ts:505-525` |

**Output of a command**: what the helper of TOOL-17 (`bins/worker/src/run_tools/shell/output.rs`) must give. Build nothing here. Feed it the two streams of the computer; if one of these rules does not hold there, stop and report it.

| Id | Rule | TS |
|---|---|---|
| C1 | Each stream keeps its first and its last 65,536 characters (UTF-16 units, no half pair); between them `\n[... output omitted ...]\n`. | S:35, 170-234; `sandbox-command.ts:38-94` |
| C2 | Secrets are removed before a cut, also one that lies across the cut, across both streams, or is only partly there while the command goes on (its beginning is held back). A secret longer than a half: the whole stream becomes the marker. | S:170-234; `packages/adapters/src/computers/sandbox/agent-environment.ts:3-25` |
| C3 | Returns at the end of the command, or earlier while it goes on: 1 s without output when the last 4,000 characters show a link **and** a one-time code (patterns S:29-31), else 10 s without output. Without any output it waits for the end. | S:11-43, 273-303, 321-337 |
| C4 | Going on: the stream is read to its end in the background; `notice` `Still running. Tell the user any one-time code or sign-in URL in the output.` | S:45-46, 282-319; U:322-326 |
| C5 | `deliver_finished(pending, turn)`: after a turn that did not itself return a running command. With tool calls in it: only commands that are over. Without: wait for all. Stopped or failed turn: nothing. Text `exit code: …`, `stdout:`, `stderr:` with the cited marker in front. | S:73-168 |

**Saved turns**

| Id | Rule | TS |
|---|---|---|
| V1 | `offline_calls(owner, calls)` for TOOL-10: the calls whose computer is paired but away, so that the turn waits as for a missing tool. Wrapped calls of `use_tool` are opened first. A named computer that is not paired, a bad id, a failed list: not offline. Without an id: offline when some paired computer could run it and none of those is connected. | U:218-258 |

## Access

Only the bot's owner, in a run they started or a routine they allowed. Checked when the run starts, before every call and once more when the computer is looked up (`PairedComputers` has the person in its statement). A block rule always wins. Removing every computer ends all earlier consents (G2).

## Transactions and order

No transaction is open while the computer works. A call found `executing` after a restart is not sent again: `recover` gives none, so it ends as uncertain (T1-12). G1 and D3 run before the effect row is written.

## Build steps

1. `host_screen.rs`: Y1, G3. No network. Compare TOOL-17's helper with C1 to C5 by reading it and its tests.
2. `owner_device.rs`: D1 to D3. If ACC-16 wrote it, complete it.
3. `decide.rs`: G1 to G4. In TOOL-5 one branch before `plan_action_gate`: `if let Some(plan) = own_computer::plan(...)`.
4. `shell.rs`, `screen.rs`, `mod.rs` against the trait in front of `PairedComputers`, with a fake computer for the tests.
5. Fill the two facts of TOOL-39. 6. V1, when TOOL-10 is in main.

## Acceptance tests

1. First call in modes ask and auto: card; "Allow in this space"; the next call in another chat of the same space: no card; in another space: card. (G1, G2)
2. An "always allow" rule for the tool: the first call still asks. A block rule in mode never: refused. Mode never: no card. (G1)
3. All computers removed, one paired again: asks again. (G2)
4. Apps: `Notes`, `notes `, `No*tes` are one; `Mail` is another; consent in row 450. (G3)
5. A denied or only `intended` effect is no consent. (G2)
6. Routine: allowed; then in turn each condition of D2 broken, at the start and between two calls; after a fetched page it asks in mode never too; after own output it does not. (D2, D3, G1, Y6)
7. Webhook, messaging, another bot's message, another member's message: the tools are not there, and a forged call is refused. (D1, B1)
8. A webhook message joined the run: refused until the end. (D3)
9. Two computers: without an id the bound one; a screen-only and a Linux one with the wrong tool: text, no card. An id of another person's computer: M3. (M1-M3, G4)
10. Worker stops while a command runs: not sent a second time. (Transactions)
11. `cwd`: `..`, `~/a/../..`, `C:\Windows` on Windows, `/home/u2` for home `/home/u`. (X3)
12. Through the tool with a fake computer, to show that the helper is used: output over the limit keeps both ends; a secret across the two streams is hidden; a device code returns early with `running: true` and the notice; the finished output reaches a later turn. The cases of the helper itself are TOOL-17's. (C1-C5)
13. `act`: 25 actions, unknown kind, third of four stops; the effect row holds neither rows nor picture. (Y1-Y5)
14. The cases of `run-tools-user-computer.test.ts`.

## Traps

- "Ask" for an own computer is not the usual ask: rules that allow, and the review, do not shorten it.
- G4's refusal must not write an effect row, or the next call would count it as consent.
- X3 works with the device's separator, not with Rust's `std::path` of the server.

## Open points

- TOOL-39's two facts about paired computers are filled here and in ACC-16.
- Only TOOL-17 writes the helper for the output. If its function takes the bot's own computer instead of two streams, ask for the more general signature; do not copy it.
