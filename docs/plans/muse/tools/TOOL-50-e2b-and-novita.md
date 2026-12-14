# TOOL-50 · Computers at E2B and Novita

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-49, TOOL-46 |
| Before the run (coordinator) | Download the published package `@e2b/desktop` 2.5.0, the `e2b` package it depends on, and `novita-sandbox` 2.1.3 in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. If commands need Connect over HTTP/2 only, stop and report; the JSON form over HTTP/1.1 needs no new crate. |
| Grade | B |
| Size | no procedure · about 1,100 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{e2b,novita,envd}.rs`, `crates/adapters/tests/e2b_novita.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`e2b`, `novita`) |

## Scope

The client of both services (Novita speaks the same protocol with small differences) for the base of TOOL-49. Making the E2B template is an operator's script and stays in TypeScript.

## Today in Rust

Descriptors only.

## Tables

None. The caller writes the rows.

## Behaviour

`E` = `packages/adapters/src/providers/computer/e2b/e2b-sandbox.ts`, `N` = `packages/adapters/src/providers/computer/novita/novita-sandbox.ts`.

| Id | Rule | TS |
|---|---|---|
| T50-1 | No call is repeated by the client: a create that is sent again may start a second machine. The life in TOOL-49 and the job runner repeat. | E:21-24 |
| T50-2 | Rate limit of either service → `RateLimited` with the waiting time if one is named. "Not found" of the machine → `Gone`. "Not running" wordings as listed in the test → resume by TOOL-49, not `Gone`. | E:36-75; `packages/adapters/src/providers/computer/e2b/e2b-sandbox.test.ts:940-973` |
| T50-3 | E2B: templates `rakazo-computer`, stock `desktop`; screen traffic needs the header `e2b-traffic-access-token`. | `packages/adapters/src/providers/computer/e2b/e2b-template.ts:3-13`; E:76-90 |
| T50-4 | A command without a time limit would end after 60 s; always send one. | `packages/adapters/src/providers/computer/e2b/e2b-sandbox.test.ts:427-429` |
| T50-5 | Novita, read state: `get info` and a handle made locally; never "connect", which resumes. Paused: `Novita computer is paused; start it before using it`. Then the end time is moved; if that fails, read the state again and answer with the cited sentence. | N:178-203 |
| T50-6 | Novita, command: started in the background, then waited for. Start fails without a status: the process may run → fence (`on_unsafe_stop`), then pause. Cancelled or broken stream: up to 3 kills; not confirmed → fence and pause. A status other than 0 is a normal end. | N:130-141, 298-350 |
| T50-7 | Novita, pause: up to 3 times pause and read; `paused` or not found is success; waits 1 s, 2 s; else `Novita computer could not be paused after three attempts; it may still be running`. | N:233-260 |
| T50-8 | Novita, delete: up to 3 times; success only when reading says not found. Else fence and pause, and `UnsafeStop` with the cited sentence. | N:262-296 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. `envd` client: process start with stream, signal, files. 2. Control calls E2B. 3. Novita. A local HTTP server plays both.

## Acceptance tests

Port `e2b-sandbox.test.ts`, `novita-sandbox.test.ts`, `novita-sdk.test.ts`. Named: 1. create answered 503: exactly one request; 2. pause whose answer is lost; 3. delete not confirmed: `UnsafeStop`, machine paused; 4. cancelled before the process number is known.

## Traps

- Novita has no cancel for a call; check the signal before and after.

## Open points

Whether the protocol works over HTTP/1.1 with JSON is decided by reading the package (first hour of the run).
