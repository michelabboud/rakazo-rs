# TOOL-55 · Computers at Railway and in a Kubernetes cluster

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-45, TOOL-46; TOOL-40 for the home that is mounted |
| Before the run (coordinator) | Download the published package `railway` 3.16.0 in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. **Dependency:** both need a WebSocket client with own headers and TLS roots (`tokio-tungstenite` with `rustls`); it is not in `Cargo.lock`. Vet and add it, or cut the run to what works without. Kubernetes needs no client library: pods over HTTP with `reqwest`, commands over the `v5.channel.k8s.io` WebSocket. |
| Grade | B |
| Size | no procedure · about 2,000 new lines without tests: **two runs, A Kubernetes, B Railway** |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{kubernetes,kubernetes_exec,railway}.rs`, `crates/adapters/tests/{kubernetes,railway}.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`kubernetes`, `railway`) |

## Scope

Two providers. Kubernetes is the important one for people who run their own server.

## Today in Rust

Descriptors only.

## Tables

None. The caller writes the rows.

## Behaviour

`K` = `packages/adapters/src/providers/computer/kubernetes/kubernetes-sandbox.ts`, `Y` = `packages/adapters/src/providers/computer/railway/railway-sandbox.ts`.

| Id | Rule | TS |
|---|---|---|
| T55-1 | K · Pod name `rakazo-<bot id in small letters, at most 40>-<12 hex of its SHA-256>`, label `rakazo-bot-id`. A pod with another bot's label is never used or replaced: `Kubernetes pod <name> belongs to another bot`. Being deleted → wait; ended → delete and wait. Look every 500 ms. | K:40-43, 274-306, 754-763 |
| T55-2 | K · Create: 409 → take the existing one if it is ours. Any other failure → look whether it was made after all, so that it is cleaned. Wait for ready (120 s or the setting). Failed and new → delete; it is **not** recorded as abandoned, because the name is fixed and the next start uses it. | K:308-356 |
| T55-3 | K · Pod: no service account token, no service links, never restarted, 10 s to end, no capabilities, no higher rights, standard seccomp, limits, runtime class, annotations, labels and ready test as cited; the user is the one of the image (1000). A home claim without namespace and labels of the pods beside it is an error at start. With a home claim only `homes/<bot id>` is mounted, group 1000, placed beside the pods that hold the same claim. A bot id that is not exactly one folder name is refused. | K:54-63, 434-513, 764-770 |
| T55-4 | K · Mounted home: asked from the pod, even when no claim is configured now. Such a home is never exported or imported. | K:364-370, 770-788 |
| T55-5 | K · Command channel: standard input is sent only while less than 4 MiB wait, again below 2 MiB; a paused reader pauses the socket; bytes that arrived before the end are handed on before `Exit`; a failing input ends the command at once. Page tools over standard input. | K:73-232, 408-420, 612-747 |
| T55-6 | K · Stop = delete the pod, with an own time limit. Screen: address of the pod; the relay listens on `::` if it is IPv6. Failed control and the pod is gone → `Gone`. | K:372-411, 590-611 |
| T55-7 | K · In-cluster address, token and certificate from the standard files; else the kubeconfig forms that K loads. Say in the report which forms you support. | K:421-432, 748-753 |
| T55-8 | Y · Own machine: running and private → use; `CREATING` for less than 10 min → `Railway computer is still starting`; everything else is removed and made new. | Y:165-187 |
| T55-9 | Y · Create: private network, port 6080, region. The id is recorded as soon as the answer shows it, even beside an error. The idle time is refused by small plans: once again without it, with the cited warning, only if nothing was made and the refusal was answered. Full account → `RateLimited`. | Y:188-248, 626-646, 694-756 |
| T55-10 | Y · No pause: stop = delete after the save. `keep_alive` is a heartbeat; an ended machine is gone. | Y:470-512, 592-625 |
| T55-11 | Y · Idle time at the service must be longer than our sleep; at most 120 min; none fits → never. | Y:567-577 |
| T55-12 | Y · Export: sizes of all files first; files that grew are read one by one. Files one by one need a connection each: send the mode separately. Error bodies of the service never go on, only a short code. | Y:340-468, 669-720 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

A: pod calls with a local server → exec channel against a local WebSocket server → provider. B: Railway.

## Acceptance tests

Port `kubernetes-sandbox*.test.ts` (three files) and `railway-sandbox.test.ts`. Named: 1. pod of another bot; 2. create fails but the pod exists; 3. 500 MiB import with a slow socket: memory below 32 MiB; 4. exit arrives while output is paused; 5. Railway create with id and error in one answer.

## Traps

- The exit status comes as a JSON status on channel 3; a later close must not overwrite it.

## Open points

Whether the WebSocket crate is approved.
