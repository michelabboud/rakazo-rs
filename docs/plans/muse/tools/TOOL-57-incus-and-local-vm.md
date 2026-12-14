# TOOL-57 · Computers on an own Incus server and in a local VM

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-45, TOOL-46 |
| Before the run (coordinator) | Same WebSocket decision as TOOL-55; Incus also needs a client certificate and one pinned server certificate, which `rustls` allows with an own verifier. |
| Grade | B; the certificate check gets a deep review |
| Size | no procedure · about 1,250 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{incus,incus_tls,local_vm}.rs`, `crates/adapters/tests/{incus,local_vm}.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`incus`, `local-vm`) |

## Scope

Two providers. The local VM uses Apple's `container` program and works only on a Mac; on other systems the kind says that it is not available.

## Today in Rust

Descriptors only.

## Tables

None. The caller writes the rows.

## Behaviour

`I` = `packages/adapters/src/providers/computer/incus/incus-sandbox.ts`, `V` = `packages/adapters/src/providers/computer/local-vm/apple-container-sandbox.ts`.

| Id | Rule | TS |
|---|---|---|
| T57-1 | Incus · Client certificate always. With a server certificate in the settings exactly that certificate is trusted, whatever name it carries; without it the system's roots and the name count. | I:60-75, 659-764 |
| T57-2 | Incus · Owner key `user.rakazo-bot-id`; another bot's instance is never used or removed. New name for each start, recorded before the request. Other instances of this bot are removed at a start; a failure there never blocks; only for ids of letters, digits, `_`, `-`. | I:56-58, 171-212, 256-298, 332-336 |
| T57-3 | Incus · Instance: ephemeral, not privileged, own id range, no nesting, start command and user 1000 set by us, limits as cited. Image: registry name split in server and alias. | I:49-55, 300-330, 765-774 |
| T57-4 | Incus · Create is not cancelled with the caller; a refusal made nothing; anything else is cleaned after the operation has ended, also when the answer was lost (look for the operation that makes this name). 15 min. | I:338-388 |
| T57-5 | Incus · Command: four sockets (input, two outputs, control); `setpriv --no-new-privs`; cancel sends TERM first and keeps the sockets open for 7 s. Terminal: one socket, an empty text frame is the end. | I:45-48, 506-658 |
| T57-6 | Incus · Stop removes the instance (an already stopped one is fine). Missing or stopped while taking control → `Gone`. Address: first global IPv4, else IPv6. | I:214-242, 417-466, 809-820 |
| T57-7 | Incus · Operations are waited for in steps of 20 s. | I:44, 483-505 |
| T57-8 | VM · Own network and own VM for each computer; start arguments as cited; then the firewall is loaded as root and checked, **before** anything else runs; failed → VM removed. Also at each start of a running one. | V:108-186, 251-275 |
| T57-9 | VM · Firewall text byte for byte; the gateway must be four numbers. | V:56-85 |
| T57-10 | VM · Stop = remove VM and network, either may be gone. Owner label as for Incus. | V:195-250, 276-306 |
| T57-11 | VM · Program calls 60 s, create 15 min; a reader that pauses pauses the child process. | V:26-36, 320-410 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. TLS with a test server that has a self-signed certificate. 2. Incus over HTTP. 3. Its sockets. 4. Local VM with a small script that plays `container`.

## Acceptance tests

Port `incus-sandbox.test.ts` and `apple-container-sandbox.test.ts`. Named: 1. † server with another certificate than the pinned one: refused; 2. † pinned certificate with a wrong name: accepted; 3. create answer lost; 4. firewall cannot be loaded: no VM is left; 5. instance of another bot.

## Traps

- A verifier that accepts everything would pass most tests. Test 1 is the important one.

## Open points

None.
