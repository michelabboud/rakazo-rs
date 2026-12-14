# PAG-17 · Finished videos: job `media.poll`, recovery, the bot's follow-up turn

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-16; TOOL-13 (jobs that wait while a space is paused); T5 (locks of the chat row); the wake of a queued run that T5 or its follow-up gives |
| Grade | **C** (charges and messages after the run has ended). Deep review after the run |
| Size | 1 job, 1 recovery pass; about 450 new lines without tests |
| Files you may create or edit | create `bins/worker/src/media/poll.rs`, `bins/worker/tests/pg_media_poll.rs`; edit `bins/worker/src/media/mod.rs`, `bins/worker/src/media/deliver.rs` |
| Shared lines | the worker's handler registration: `media.poll` · the worker's list of periodic passes: one line |

**Before the run**, Ari or Opus writes acceptance tests 2 to 9.

## Tables

`external_effects` as in PAG-16. `tasks` and `runs` for the follow-up turn: the **run** has `trigger = 'media'` and `clientNonce = 'media-wake:<job id>'`, unique on `("spaceId", "clientNonce")`. A deleted run or chat takes the job row with it: a queue job without a row is done (Q2).

## Behaviour

`V` = `packages/adapters/src/media/media-video-poll.ts`.

| Id | Rule | TS |
|---|---|---|
| Q1 | Job `media.poll`, payload `{jobId}`, replace key `media.poll:<jobId>`. Next look after a fifth of the job's age, at least 10 s, at most 5 min. | V 41-56; packages/adapter-kit/src/background-jobs.ts:919-926 |
| Q12 | The space is paused: the job waits without using an attempt (TOOL-13, `held_while_paused`), no look and no charge. Paused between the look and Q7: the database refuses the new run (`RKZ01`), the whole transaction is undone, message and final state too, and the job waits in the same way. Giving up (Q8) follows the same rule. | packages/adapters/src/runs/wakeups/background-job-handlers.ts:495; `00-common.md`, The database schema |
| Q2 | Only video jobs that are pending or polling; all else: done, nothing happens. No file storage: nothing happens. | V 195-216 |
| Q3 | The service comes from the saved source with the person's present key. Deployment's source and the deployment has no video now: leave it, no new look. Connection gone or source unreadable: Q8. | V 217-223, 268-272 |
| Q4 | Receiver still there = chat exists with the saved generation (`historyCompactionGeneration`), the person is a member of the space, the bot is in it and not archived. In a transaction the chat row is locked first. Not there, or a job without a saved generation that is older than 60 min: failed, silently. | V 160-189, 224-239 |
| Q5 | Look through PAG-16's function with `jobId`, without a new start, 5 min limit, operation id `media.poll:<job id>`. | V 273-299 |
| Q6 | Finished: file, charge, message as J9 and J10, also when the run has ended or was stopped. In the message's transaction Q4 again: gone → everything of this transaction is undone and the next look closes the job. | V 69-73, 121-153, 241-248 |
| Q7 | With the final state (completed or failed) the follow-up turn is written in the same transaction: task and run `queued`, once per job. Prompt: `Video job <id> finished and is attached to the chat.` or `Video job <id> failed. Do not resubmit unless the user asks.` After commit the run is woken. | V 240-248, 315-351; packages/adapters/src/runs/wakeups/wakes.prompt.ts:9-13 |
| Q8 | Give up: pending, or polling untouched for 10 min → failed with Q7. A look in progress is left alone. | V 249-267 |
| Q9 | Age 60 min: one last look; still running → Q8. The look ended with an error: go on until 75 min. | V 226, 300-309 |
| Q10 | Not final: put the next look into the queue. | V 310-312 |
| Q11 | Recovery pass: pending or polling jobs untouched for 10 min, pages of 100 by `updatedAt, id`; without a deployment video service only those with a connection. An existing queue job stays; a missing, used-up or abandoned (locked for 10 min) one is replaced. One failure does not end the pass. It runs beside the other passes and never twice at once. | V 353-396; packages/adapters/src/runs/wakeups/job-reconciler.ts:163-196 |

## Transactions and order

Delivery: chat row → job → message and event → task → run. Giving up: job → chat row; so take the chat row first here as well, as Q6 does: TypeScript's order differs, a repeated transaction on a deadlock (40P01) covers both programs running together.

## Build steps

1. Q1 and Q4 as functions with unit tests. 2. `poll.rs`. 3. `on_settled` in `deliver.rs`. 4. The pass.

## Acceptance tests

1. Waiting times at 0 s, 2 min, 30 min (Q1).
2. Finished after the run ended: one file, one charge, one message, one follow-up run (Q6, Q7).
3. The same job twice at once, and again after each crash point: still one of each.
4. Chat cleared, person removed, bot archived: failed, no message, no turn (Q4).
5. Chat cleared between the look and the message: nothing posted, next look closes it; what happened to the charge is as in J9 (Q6).
6. Service says failed: one follow-up turn with the second text (Q7).
7. 60 min and still running; 60 to 75 min with errors; 75 min (Q9).
8. Connection removed: failed with a turn. Deployment without video: untouched (Q3).
9. Space paused before the look, and paused after the file was saved: no message, no run, no attempt used; after the resume one message, one run, one charge (Q12).
10. Recovery: lost queue job comes back; a planned one stays; an abandoned lock is replaced; 250 jobs (Q11).

## Traps

- The file and the charge are committed before the message. A crash between them ends in J5's "file saved" way: deliver, do not charge again.
- The follow-up run must not be counted as a message of the person.
