# TOOL-56 · Computers at DigitalOcean and exe.dev

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-49 (DigitalOcean), TOOL-45 (exe), TOOL-46 |
| Before the run (coordinator) | Download the published package `@exedev/sdk` 0.7.0 in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. DigitalOcean needs none. |
| Grade | B |
| Size | no procedure · about 1,250 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{digitalocean,exe,exe_api}.rs`, `crates/adapters/tests/{digitalocean,exe}.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`digitalocean`, `exe`) |

## Scope

Two providers.

## Today in Rust

Descriptors only.

## Tables

None. The caller writes the rows.

## Behaviour

`A` = `packages/adapters/src/providers/computer/digitalocean/digitalocean-api.ts`, `S` = `digitalocean-sandbox.ts` beside it, `C` = `packages/adapters/src/providers/computer/exe/exe-client.ts`, `X` = `exe-sandbox.ts` beside it, `B` = `exe-boot.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T56-1 | DO · Address `https://api.digitalocean.com/v2/harness-runtime`; 30 s; answers 4 MiB; errors keep status and short id only. 404 about the session → `Gone`; 429 → `RateLimited` until `ratelimit-reset`. | A:8-65, 195-296 |
| T56-2 | DO · The configuration has a name from the digest of its text; looked up, made if missing, 409 = another server made it. Sizes as in the table; one that is not offered → size error. | A:82-99; S:33-38, 130-141 |
| T56-3 | DO · Create, record, wait until running (looks after 1, 2, … 5 s, 5 min in all; a rate limit is not an answer); failed → delete. Running means ready or detached. | S:39-41, 80-105, 143-160 |
| T56-4 | DO · Connect resumes a paused one; reading never does; pause of a paused or missing one is success. | S:106-128 |
| T56-5 | DO · Command over the event stream, at most 900 s, closing the stream ends it, 15 s more than the command. The environment goes on standard input. A stream that ends without a status is an error. | A:138-184, 298-337; S:209-252 |
| T56-6 | DO · Standard input in pieces of 512 KiB; files as one tar for each batch, 15 min; a refused transfer waits for the limit and is sent again. | S:42-50, 254-330 |
| T56-7 | exe · A key is a token of one line or a private key, also with written `\n` or without line ends. A private key signs its own tokens (1 h, new one 5 min before the end); a token asks for tokens of a machine, 24 h. A key that cannot sign fails at start. | C:7-27, 70-92, 158-240 |
| T56-8 | exe · New name for each start (`rakazo-` + 16 hex), recorded before the create; a machine is only ours if name **and** comment name this bot. Other machines of this bot are removed at a start. | X:34-37, 93-136, 305-383 |
| T56-9 | exe · Own running machine that does not come up is replaced (log line), never an error. Stop = delete. The boot script is copied as text. | X:103-120, 143-153, 251-289; B whole |
| T56-10 | exe · No standard input at the service: input goes into numbered files of 40 KiB, 8 at a time, joined by the command, which removes them; an upload that failed is removed within 30 s. No terminal through commands. | C:18-27, 127-157, 241-303; X:195-250 |
| T56-11 | exe · Screens over https with a token of the machine in the header; the token stays the same within an hour, so that the address does not change. | X:33-34, 155-193, 352-371 |
| T56-12 | exe · `User-Agent`: `rakazo/<revision>` as cited. | C:304-311 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. DigitalOcean. 2. exe: key parsing and signing first, with the vectors of the test file.

## Acceptance tests

Port `digitalocean-sandbox.test.ts`, `exe-client.test.ts`, `exe-sandbox.test.ts`. Named: 1. all key forms; 2. machine with our name and another bot's comment; 3. upload fails at part 3: nothing left; 4. stream without a status.

## Traps

- Signing: Ed25519 is in `aws-lc-rs`; parsing the OpenSSH key form has no crate here. Write the small reader for unencrypted keys only, and refuse others with a clear sentence.

## Open points

Which key types besides Ed25519 the package accepts; read it.
