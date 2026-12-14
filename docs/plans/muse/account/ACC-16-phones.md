# ACC-16 · What a paired phone may be asked, and how it answers

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1, ACC-13. Build step 5 (the tool) also TOOL-1 and TOOL-5 |
| Grade | **C** (device credential; the answer settles a tool call): acceptance tests 1 to 9 exist before the run |
| Size | 4 procedures, 1 job, 1 tool; about 900 new lines without tests |
| Files you may create or edit | create `crates/contracts/src/device_actions.rs`, `crates/db/src/device_invocations.rs`, `bins/api/src/rpc_devices_pg.rs`, `bins/worker/src/jobs/device_expire.rs` (or beside the other job files of the worker), `bins/worker/src/run_tools/phone.rs`, `bins/api/tests/pg_phone_acceptance.rs`, `bins/worker/tests/pg_phone_tool.rs` |
| Shared lines | `crates/contracts/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `rpc_account_pg.rs` `dispatch`: the four procedures · `pg_procedures.rs`: the same · worker: registration of `device.invocation-expire` · `bins/worker/src/run_tools/mod.rs`: `phone` |

## Scope

`/rpc/devices/phone`, `/rpc/devices/grant`, `/rpc/devices/claim`, `/rpc/devices/result`; the job `device.invocation-expire`; the run side (`invoke`, `resume`); the bot tool `phone_app_usage`.

Not in it: pairing and listing phones (ACC-13), push notices.

## Today in Rust

- In memory: `bins/api/src/rpc_misc2.rs` (device part, 375-600). Types in `crates/contracts/src/devices.rs`: `DeviceActionId` (22), `AppUsageTodayResult` (42), `DeviceWork` (56), `DevicePhone` (65), `DeviceTokenInput`, `DeviceGrantInput`, `DeviceResultInput`, constants 7-9.
- `rakazo_db::external_effects` (TOOL-1). `crates/db/src/queue.rs` `PgJobQueue` (`enqueue_after_claim_in`, `cancel`; MOD-3 makes `enqueue_in` and `cancel_in` public: use these two).
- The change kind `deviceWork` is in `crates/contracts/src/spaces.rs:333`.

## Tables

- `device_invocations`: `id`, `effectId` unique, `deviceId`, `userId`, `spaceId`, `runId`, `action`, `actionVersion`, `input` jsonb, `deadline`, `phase` (`queued`, `claimed`, `succeeded`, `failed`, `expired`, `uncertain`), `result` jsonb null, `createdAt`, `updatedAt`.
- `device_grants`: key (`deviceId`, `action`), `createdAt`. `user_devices` (ACC-13). `external_effects`: `id`, `status`, `result`. `runs` (lease check of TOOL-1).

## Behaviour

TS: **I** = `packages/adapters/src/devices/execution/device-invocations.ts`, **P** = `packages/adapters/src/devices/registry/paired-phones.ts`, **C** = `packages/contracts/src/devices/device-actions.ts`, **M** = `packages/adapters/src/devices/execution/device-results.prompt.ts`.

**The phone**

| Id | Rule | TS |
|---|---|---|
| D1 | The phone is named by its credential (`deviceToken`, 1 to 256 characters; SHA-256 hex is looked up). It counts only when it is a `mobile`, not revoked, belongs to the signed-in person and is tied to **exactly this session**. Otherwise it is "not paired": no error. | P:19-52 |
| D2 | `phone {deviceToken}` → `{paired, grants}`. Not paired: `{paired:false, grants:[]}`. Unknown stored actions are left out. | P:54-66 |
| D3 | `grant {deviceToken, action, granted}`. Granting an action that this platform does not have changes nothing. One transaction: the phone's row again with the conditions of D1 `FOR SHARE`, else the not-paired answer; then insert (existing one is fine) or delete. Only a real change writes the event `device.granted` or `device.grant_revoked {deviceId, action}`. Answer D2. | P:68-103 |
| D4 | One action: `app_usage.today`, version 1, platform `android`. Input: only `app`, optional, trimmed, 1 to 100. Result: only the fields shown, `status` `ok` with `from`, `to` (times with offset), `timeZone` 1 to 64, `apps` at most 20 of `{name ≤200, packageName 1..255, foregroundMs 0..90,000,000}`; or `permission_required`; or `unavailable`. Any other key makes it invalid. | C:12-50 |

**Work**

| Id | Rule | TS |
|---|---|---|
| W1 | `claim {deviceToken}` → `{work}`. Not paired: empty. At most 8 rows of this phone with phase `queued`, a deadline in the future and a grant for the action, earliest deadline first, locked `FOR UPDATE OF i SKIP LOCKED FOR SHARE OF d, g`. | I:223-243 |
| W2 | After the locks the time is read with `clock_timestamp()`; rows that ran out meanwhile, with an unknown action or another version, or with an input that does not fit D4 (one log line with the row id) are left alone. The others become `claimed` and are answered: `invocationId`, `action`, `actionVersion`, `input`, `deadline`. | I:244-278, 209-213 |
| W3 | `result {deviceToken, invocationId, result}` → `{accepted}`. False, and nothing changes, when: not paired, not this phone's row, no grant any more, phase not `claimed`, deadline reached (clock of W2), other version, result not D4, or the effect is no longer `executing`. | I:281-316 |
| W4 | Accepted: the effect becomes `completed` with the text for the bot (M1), the row `succeeded` for `ok`, else `failed`, with the result; the backup job is removed; all in one transaction. Then the signal `deviceWork` on `device-invocation:<id>`. | I:308-329 |

**The run**

| Id | Rule | TS |
|---|---|---|
| R1 | `invoke(run, lease, effect_id, device, action, input)`: one transaction: the run may still write (lease check of TOOL-1); an invocation of this effect exists → use it; the phone is this person's, paired and has the grant, else none; insert `queued` with deadline now + 90 s; job for deadline + 30 s. Then the signal `deviceWork` on `device-work:<userId>`. | I:56-122; C:6 |
| R2 | No invocation: the effect completes with the first text of M1. | I:116-119 |
| R3 | Waiting: until the deadline, on the signal of W4, reading the effect after each signal and once after the subscription is attached. At the deadline the effect is read once more, then R4 is done by the run itself and the job is removed. | I:137-162 |
| R4 | `expire(id)`: row `FOR UPDATE`; phase `queued` → `expired`, text "did not pick up"; `claimed` → `uncertain`, text "did not answer". The effect completes with it only if it is `executing`. Other phases: nothing. Then the signal. | I:164-194 |
| R5 | A restarted run waits for the invocation of its effect; it never makes a second one. | I:124-135 |
| J1 | Job `device.invocation-expire {invocationId}`, replace key `device.invocation-expire:<id>`: space and person come from the row (no row: done). Phase not `queued`/`claimed`: done. Deadline not reached: run again at the deadline. Else R4 without removing the job. A paused space does not hold it back. | `packages/adapter-kit/src/background-jobs.ts:605-616`; `packages/adapters/src/runs/wakeups/background-job-handlers.ts:81-95, 422-432` |
| M1 | Texts for the bot, exactly as cited: phone unavailable, not started, no answer, usage access off, could not read. `ok` gives the result itself. | M:4-29 |

**Tool `phone_app_usage`**

| Id | Rule | TS |
|---|---|---|
| T1 | Name, description, schema (`phone` 1..128, `app` 1..100, both optional, trimmed) and `readOnly: true` exactly as defined; still `Access::Effect`, because an answer settles an effect. | `packages/adapters/src/devices/tools/phone-app-usage.tool-definition.ts:4-23` |
| T2 | Offered as in the cited lines: the run belongs to its owner's own computer rule, the bot may use the tool, and the person has a phone with the grant. | `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts:657-665` |
| T3 | `prepare`: no owner or a helper's call → refuse `phone_unavailable`, `The user's phone is not available in this run.`; the owner-device rule of ACC-24 (`phone`); bad arguments → `phone_args_invalid`. Then the phone: no granted one, one match by id or by name in any case, or the only one; else the text with the list. The id goes into the stored request, so that card and effect name one phone. | `packages/adapters/src/runs/tools/run-tool-request.ts:499-512`; `packages/adapters/src/devices/tools/phone-app-usage.ts:10-28`; `phone-app-usage.prompt.ts:1-12` |
| T4 | Run: R1 with the claimed effect; a started effect from before: R5. The result is outside content for the run (TOOL-1). | `phone-app-usage.ts:30-49`; `packages/adapters/src/runs/tools/run-tool-gate.ts:886-890` |

## Access

The procedures act for the phone of D1 and no other row. The session alone is not enough, the credential alone is not enough. The space of the session plays no part: a phone serves its person's runs in every space; `spaceId` of the row is the run's.

## Transactions and order

Locks: invocation row, then device and grant rows (`FOR SHARE`), then the effect. Unpairing updates the device row and so waits for a claim or an answer, or comes first. Deadlines are written and compared with the database clock; the run's wait uses the remaining time read from the database.

## Build steps

1. `device_actions.rs`: D4 as strict serde types (`deny_unknown_fields`), `tool_result(...)`.
2. `device_invocations.rs`: `phone`, `set_grant`, `claim`, `submit`, `start`, `expire`, `due`.
3. Handlers. 4. Job.
5. `phone.rs`, when TOOL-1 and TOOL-5 are in main; otherwise stop after step 4 and say so. The owner-device rule lives in ACC-24; if that is not in main, write it here as `run_tools/owner_device.rs` by the lines ACC-24 names, and ACC-24 uses it.

## Acceptance tests

1. Grant, claim, answer: the effect is `completed` with the literal result, the job is gone, one signal; after a restart the phone still has its grant. (D2, D3, W1, W4)
2. Credential with another sign-in of the same person: not paired, empty work, `accepted` false. (D1)
3. Two claims at once: each row in exactly one answer. Nine rows: eight. (W1)
4. Grant removed after the claim: the answer is refused; the row ends as `uncertain` at the deadline. (W3, R4)
5. Answer after the deadline; second answer; answer with one extra key; 21 apps: `accepted` false, unchanged. (W3, D4)
6. Deadline without claim, with claim: the two texts, phases `expired` and `uncertain`. (R4)
7. Job before the deadline: again at the deadline; with a settled row: nothing. In a paused space: it settles. (J1)
8. `grant` twice: one event. On an iOS-like platform value: nothing granted. (D3)
9. Two runs with one effect id: one invocation. (R1, R5)
10. Tool: no phone, two phones of one name, by id, by name in capitals, helper's call; texts literal. (T3)
11. Run killed while waiting, started again: one invocation, one result. (R5, T4)

## Traps

- A refused phone gets an answer, not an error: the app reads an error as a lost sign-in.
- `now()` is the start of the transaction. W2 needs `clock_timestamp()` after the locks.

## Open points

- None.
