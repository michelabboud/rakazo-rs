# TOOL-32 · A person takes the screen and gives it back; screens for the browser

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T2, TOOL-11 (a run that waits for a person), TOOL-13, TOOL-20, MEM-12 (`recordInput`, end of a recording; until then a trait that says "not recording") |
| Grade | C: who may drive a computer. Cases marked † exist before the run; deep review. |
| Size | 7 procedures, 1 route, 1 job · about 1,400 new lines without tests |
| Files you may create or edit | new: `crates/core/src/node/screen_capability.rs`, `crates/db/src/computer_control.rs`, `crates/computers/src/control.rs`, `bins/api/src/rpc_computer_screen_pg.rs`, `bins/api/src/screen_target.rs`, `bins/worker/src/computer_control_expire.rs`, `bins/api/tests/pg_computer_control.rs`, `bins/api/tests/screen_capability.rs` |
| Shared lines | areas block of `jobs.rs`; allow list: `computer/{takeover,release,input,screenUrl,terminalUrl,preview,uploadFile}`; one route line in `bins/api/src/app.rs`; module lines |

## Scope

The procedures of the shared lines; `POST /api/internal/screen-target`; job `computer.control-expire`; the library other packages call to end control.

## Today in Rust

T2 made the lookup, `takeover`, `release`, `input`, `screenUrl`, `preview` with the supervisor only (`bins/api/src/rpc_computer2/pg_access.rs`, `rpc_computer2.rs:1444-1700`). Missing: the continuation of the waiting run, the expiry job, the event rows, sealed screen addresses, the route. Keep the texts and T2's tests; move the arms into the new file. `apps/web/server/screen-proxy.ts` stays TypeScript and calls the route.

## Contract

```rust
pub async fn release_lease(deps, computer: &ComputerRow, bot_id: Option<&str>, lease_id: &str, reason: ReleaseReason, cx) -> Result<bool, ControlError>;
pub async fn expire(deps, computer_id: &str, lease_id: &str, now: Ts) -> Result<bool, ControlError>;
pub async fn answer_takeover(deps, actor, bot_id: &str, reason: DoneOrSkipped, run_id: Option<&str>) -> Result<Option<String>, ControlError>;
pub fn holds_control(computer: &ControlColumns, bot_id: &str, user_id: &str, now: Ts) -> bool;
```

## Tables

`computers` (`controlHolder`, `controlLeaseId`, `controlLeaseExpiresAt`, `controlBotId`, `controlUserId`, `controlFence`, `screenGeneration`), `computer_execution_leases`, `runs`, `events`, `bots` (`screenGeneration`), `taught_skills`.

## Behaviour

`K` = `apps/api/src/computers/computer-control.ts`, `C` = `apps/api/src/routes/computer.ts`, `S` = `packages/adapters/src/computers/screens/computer-control.ts`, `X` = `packages/core/src/node/screen-capability.ts`, `T` = `apps/api/src/computers/screen-proxy.ts`.

### Control

| Id | Rule | TS |
|---|---|---|
| T32-1 | A lease is for one bot, one person, one computer, 90 s; `heartbeat` (TOOL-29) renews it. Live = holder `user`, id there, not expired. An expired one is never renewed, only ended. | `packages/core/src/computers/screen-reconnect.ts:237`; S:19-23; K:165-180, 279-296 |
| T32-2 | `takeover`: 400 `computer must be running`; another person: 409 `Someone else is using this computer`. `existingLease` `reject` with an own lease: 409 `You already control this computer.` with the code of K:188-192. Not given and own lease for this bot: renew it and answer it. | K:480-514 |
| T32-3 | An own lease for another window or bot is ended first; a left-over lease id is ended first. Then read again. | K:515-524 |
| T32-4 | Granting is one conditional change: `running`, no maintenance, holder not `user`, no lease id; new id, expiry, bot, person, `controlFence` + 1. Not changed: own lease in the meantime → that one; other person → T32-2; else 409 `Computer is busy`. | K:525-557 |
| T32-5 | Then the expiry job; it cannot be written → control is cleared and the error goes out. Event `computer.takeover.granted` in the bot's chat. | K:558-577 |
| T32-6 | **End**: first the machine stops taking input, then the row, then the job is cancelled. Machine gone: the row of a lost machine; the lease id of this end is part of the condition. Reasons `released`, `expired`, `done`, `skipped`; event `computer.takeover.released`. A recording of teaching made under this lease becomes a draft. | S:56-135 |
| T32-7 | The job: another lease → nothing. Still live → scheduled for its new end. Else mark it as expired with a condition, then T32-6. A failure leaves the lease id there; the next read or the pass T14-13 tries again. | S:137-194; K:375-418 |
| T32-8 | `release` without `reason` and `runId`: gives back; a given `leaseId` that is not the live one does nothing. With one of them: answer the waiting run. The run is of this bot, on this computer, `waiting_takeover`, newest; of another person: 409 `The bot is waiting for someone else`. Control ends first; then the run is answered (TOOL-11) and woken. `runId` given and nothing waits: 409 `The bot is no longer waiting`. | C:425-461; K:247-276, 302-321 |
| T32-9 | `input`: not the holder: an expired lease is ended, 403. No machine: ok. Mapping of the five kinds: C:475-503. First the recording takes it (`stale` → ok, `recorded` → done there), else the machine; then awake. | C:462-520 |
| T32-10 | `uploadFile`: running, else 409 `Start the computer first.`; holder, else 403 `Take control first.`; size by base64 length and by bytes against the lower of server limit and kind limit; path in the bot's upload folder. Texts: C. | C:104-120, 631-666 |

### Screens

| Id | Rule | TS |
|---|---|---|
| T32-20 | `screenUrl`: no machine or neither `running` nor `booting`: `{url: null}`. Everyone of the space may look; only the holder drives, and not with `viewOnly`. `controlLeaseId` given but not the live one: 409 `Computer control ended.` `preview` does not keep awake. Screen busy: 409 with the provider's sentence. Machine gone: row of a lost machine, `null`. | C:744-821; K:194-204, 442-455 |
| T32-21 | `externalUrl` and `singleUseSignIn` only in the cited cases. | C:798-820 |
| T32-22 | `terminalUrl`: kind with a terminal, `running`; only the holder, 403 `Take control first.`; folder of the bot. | C:690-743 |
| T32-23 | `preview`: picture as data address. With `runId` only while that run waits for the screen, checked before and after. Failure: `image: null`, a warning. | C:822-846 |
| T32-24 | A screen address is sealed into the web server's path exactly like X: AES-256-GCM with SHA-256 of the secret, additional data = policy and expiry, content = address, scope, headers, tunnel; 60 min; remote screens keep the same seal until 10 min are left. Copy the checks of headers, tunnel and origin. | X:9-288 |
| T32-25 | `POST /api/internal/screen-target`: body at most 16 KiB; bearer secret compared as hashes in constant time; every refusal is an empty 403; `cache-control: no-store`. Opens the seal; the computer must serve this bot, both generations equal, a shared computer not of a private bot, state `running`, `booting` or `suspending`; for a driving screen the live lease is the sealed one. Answer: the target. | T:9-68 |

## Access

T2's lookup. The route has no session: the sealed scope names bot and computer, the row decides.

## Transactions and order

Machine before row when control ends; row before machine when it starts. No call inside a transaction.

## Build steps

1. `screen_capability.rs` with seals made by TypeScript as test data, both directions. 2. `computer_control.rs`. 3. `control.rs`. 4. Procedures. 5. Route. 6. Job.

## Acceptance tests

Port `packages/core/src/node/screen-capability.test.ts`, `apps/api/src/computers/{computer-control,screen-proxy,router-computers}.test.ts`, `packages/adapters/src/computers/screens/computer-control.test.ts`. † Every refusal of T32-25, one by one; two people press at once; lease of bot A used for bot B; member removed while in control; link from before a bot became private; link after `reset`; lease ends between picture and click; `release` with another person's run; expired lease renewed. Also: worker dead during expiry, pass T14-13 repairs.

## Traps

- The answer never carries another person's lease id (`controlLeaseId` in `status` only for its holder).
- Never log a sealed path or a provider address.

## Open points

None.
