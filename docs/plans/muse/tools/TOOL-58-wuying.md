# TOOL-58 · Computers as Wuying cloud desktops (Windows)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-46, TOOL-33, TOOL-18 (actions) |
| Before the run (coordinator) | Download the published package the Alibaba Cloud packages that `wuying-openapi.ts` loads, and the client part of the MCP package in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. The signature of the Alibaba interface (HMAC, in the tree) is described there. |
| Grade | B |
| Size | no procedure · about 1,450 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/wuying/{mod,control,tools,keys,run}.rs`, `crates/adapters/tests/wuying.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`wuying`) |

## Scope

One provider that shares one Windows desktop of the account between all computers. It does not use TOOL-44 or 45.

## Today in Rust

Descriptor only. CON-* has an MCP client in Rust for connectors; use its message types if they are public, do not depend on its life cycle.

## Tables

None. The caller writes the rows.

## Behaviour

`W` = `packages/adapters/src/providers/computer/wuying/wuying-sandbox.ts`, `O` = `wuying-openapi.ts`, `P` = `wuying-screen-policy.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T58-1 | Control calls: state, start, stop, sign-in code; 15 s each; a refused key is said as such; texts of the service never go on. | O:7-161 |
| T58-2 | Home = a folder under the user's profile named by the home key (`[A-Za-z0-9_-]+`, else `computer home key is not portable`). Fresh = the folder did not exist, or the machine was another desktop. | W:435-454, 1079-1130 |
| T58-3 | Start: not found → `Gone`; stopping → wait for stopped first; start; 180 s, look every 3 s. Stop: only when no other computer uses the desktop; 120 s; if one began to use it meanwhile, it is started again. | W:66-68, 1025-1077 |
| T58-4 | Delete removes only the folder, and only while the desktop runs. No snapshots: the cited sentence. | W:1021-1023, 1041-1050 |
| T58-5 | One session to the desktop's tools, shared; a broken one is opened again; only reads are sent again after a lost answer, never commands or input. Text of errors is dropped except "not found". | W:43-65, 136-213 |
| T58-6 | Command: up to 50 s in the foreground, output 16 KiB; longer ones run in the background with output in files read each second, 8 MiB for each stream, ended and cleaned with 15 s of their own. Output is switched to UTF-8 first. Command lines above 30,000 characters go through a file. | W:69-82, 215-243, 333-370, 541-735 |
| T58-7 | Files: pieces of 32 KiB, 16 MiB; the executable bit is kept in `.rakazo-executables.json` in the home; lists of 1,000; export leaves out what every save leaves out. | W:72-84, 776-790, 870-1020, 1132-1158 |
| T58-8 | Screen: address `wuying:` with a sign-in code that works once. Content policy of the page as in P (the web program uses its own copy). Picture may be smaller than the screen: points are mapped back. | W:791-868; P whole |
| T58-9 | Keys: single key by the service, combinations by SendKeys; names as in the tables; the Windows key only alone. Pressing and releasing are kept in memory for a drag. | W:244-331, 737-774, 1160-1262 |
| T58-10 | Cancelling a run ends its background commands. There is no work that outlives a command. | W:456-476 |
| T58-11 | Address of the tools: checked by the descriptor for the region; calls go through `safe_http`. | `wuying-computer.ts` beside it (open it) |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. Keys and quoting as pure functions. 2. Control. 3. Tools. 4. Provider.

## Acceptance tests

Port `wuying-sandbox.test.ts`, `wuying-mcp.test.ts`, `wuying-openapi.test.ts`, `wuying-screen-policy.test.ts`. Named: 1. last computer stops while another starts; 2. lost answer of a command: not sent again; 3. the tables of keys; 4. a file name with quotation marks in a script.

## Traps

- All computers share one desktop: never stop or delete more than your own folder.

## Open points

None.
