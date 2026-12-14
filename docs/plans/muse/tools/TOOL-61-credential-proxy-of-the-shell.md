# TOOL-61 · The credential proxy of a bot's shell

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-17 (shell), TOOL-5 (gate), TOOL-9 (text shown during a turn), TOOL-12 (instructions), TOOL-13 (stop order), ORG-16 (saving a vault item), ORG-24 (variables of a command), ORG-27 (`redaction.rs`) |
| Grade | **C**: a person's credential goes into the vault and into a computer. Cases marked † exist before the run; deep review |
| Size | 1 bot tool, 1 provider · about 800 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/credential_proxy.rs`, `crates/adapters/src/credential_proxy/onecli.rs`, `crates/core/src/credential_proxy_texts.rs`, `bins/worker/src/run_tools/credential_proxy.rs`, `bins/worker/src/run_tools/shell/proxy.rs`, `bins/worker/tests/pg_credential_proxy.rs`; edit `bins/worker/src/run_tools/shell/run.rs` (one call), the block list of TOOL-12 (one block) |
| Shared lines | `crates/adapters/src/lib.rs`, `crates/core/src/lib.rs`: one `pub mod` each · `run_tools/mod.rs`, `run_tools/shell/mod.rs`, `registry.rs`: one line each |

TS below `packages/adapters/src/`: **F** = `credential-proxy/credential-proxy-factory.ts`, **S** = `credential-proxy/credential-proxy-shell.ts`, **T** = `credential-proxy/credential-proxy-tools.ts`, **P** = `credential-proxy/credential-proxy.prompt.ts`, **O** = `providers/credential-proxy/onecli/onecli-credential-proxy.ts`.

## Scope

A deployment may name a service that keeps a person's API keys and adds them to the HTTPS calls of a bot's shell. The bot holds one credential for it in the vault. This package: the settings, the provider OneCLI, the tool `connect_credential_proxy`, and the environment of shell commands.

Not here: the vault item itself (ORG-16), other variables of a command (ORG-24).

## Today in Rust

Only the tool's name in `rakazo_contracts::bots_builtin`. No settings, no provider.

## Tables

`vault_credentials` through ORG-16 only: name `onecli-agent-credential`, origin empty, `auth {"type":"command"}`. No table of its own: a sign-up lives in the memory of one attempt.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| T61-1 | `CREDENTIAL_PROXY_PROVIDER`, trimmed, lower case: empty or `disabled` → no proxy; `onecli` → on; other → start-up error `Unknown credential proxy provider`. | F:8-12 |
| T61-2 | `CREDENTIAL_PROXY_BASE_URL` empty → the provider's own address `https://api.onecli.sh`. Not a URL, or neither `http` nor `https` → `Invalid CREDENTIAL_PROXY_BASE_URL`. `http` only for `localhost`, `[::1]`, `127.x.x.x`, or when `CREDENTIAL_PROXY_ALLOW_INSECURE_HTTP` is exactly `true`; else `CREDENTIAL_PROXY_BASE_URL requires HTTPS or CREDENTIAL_PROXY_ALLOW_INSECURE_HTTP=true`. | F:21-50 |
| T61-3 | Tool text: the description names the provider (`OneCLI`); schema `{"type":"object","properties":{}}`. | `credential-proxy/credential-proxy.tool-definition.ts:6-12` |
| T61-4 | Offered only with a proxy configured, in a run the owner started in the bot's own chat: no group, no messaging channel, not trigger `routine`. | `runs/tools/run-tool-selection.ts:280, 335-338` |
| T61-5 | A start of a sign-up (no sign-up in this attempt) in a run that read outside text always asks the person: `held_for_approval`, and saved allow rules do not count. A second call, which only waits, asks nothing. | T:39-45; `runs/tools/run-tools.ts:368-371` |
| T61-6 | No proxy or not offered → `{"error": CREDENTIAL_PROXY_UNAVAILABLE}`. | T:54-60; P:44-45 |
| T61-7 | First call: an item of this name the bot may use → `credentialProxyAlreadySaved`; one it may not use → `That name can't be used. Use another name.`; else start: `{verificationUrl, userCode, expiresAt (ISO), next}`. | T:61-78; P:22-32; `secrets/vault/vault-access.ts:142` |
| T61-8 | Second call: first publish the text written so far (TOOL-9). When this run's text is shown during the turn and it does not contain both the code and the link → `CREDENTIAL_PROXY_CODE_NOT_SHOWN`; the sign-up stays. | T:79-87; P:42 |
| T61-9 | Then wait until the person approves, the run ends, or the worker begins to stop. Refused or over → the two texts, sign-up dropped. Worker stops → `CREDENTIAL_PROXY_WAIT_STOPPED`, dropped. Run cancelled → the run's own end. Any other failure → the tool fails and the sign-up **stays**: the next call goes on waiting. | T:88-104; P:34-40 |
| T61-10 | Approved: add the credential and its written forms to the run's hidden values **before** anything else, then save with `create_only`. Saved meanwhile → `credentialProxyAlreadySaved`; a refusal of the vault → its text; else the tool fails without detail. Success `{connected: true, saved, next}`. | T:105-129 |
| T61-11 | A shell command on a Linux computer, never on a person's own desktop: when the proxy is on and the command's variables contain the variable of this item (`ONECLI_AGENT_CREDENTIAL`), open a session, set the computer up, add the session's variables over the command's own. | S:57-99; `runs/tools/run-tools-computer.ts:641-644` |
| T61-12 | One session per credential and attempt; a failed one is tried again at the next command. One setup per computer and credential; a failed setup is **not** tried again in this attempt. Two commands at once share both. | S:18-25, 79-97 |
| T61-13 | Setup: `sh -c <setup command>` with the session's variables, at most 60 s, exit code 0. | S:10, 38-48 |
| T61-14 | No session or no setup: the command runs with its own variables and the result carries the notice for `refused`, `unavailable` or `setup`. Log the reason and the class of the error only. A cancelled run is a cancelled run, not a notice. | S:66-76; P:9-20 |
| T61-15 | For each session variable that is a URL with a password: hide the Base64 of `user:password` (percent-decoded) in this run too. | S:28-36, 85 |
| T61-16 | Instructions: the block `credentialProxyInstruction` when the proxy is on and the run starts with the variable present. | P:4-6; `runs/assembly/run-assembly-records.ts:381-386` |

### OneCLI

TypeScript uses the package `@onecli-sh/sdk` 4.2.0. The routes below are those its tests answer (`providers/credential-proxy/onecli/onecli-credential-proxy.test.ts`, `packages/testkit/src/product/credential-proxy.postgres.test.ts`).

| Id | Rule |
|---|---|
| N1 | `POST /v2/agent-signups` `{name, kind: "rakazo"}` → 201 `{id, pollToken, userCode, verificationUrl, expiresAt, interval}`. Name: control characters → one space, trimmed, first 64 characters, trimmed; empty → left out. O:10-16, 50-55 |
| N2 | `POST /v2/agent-signups/{id}/token` every `interval` seconds, the first after one interval. 200 `{credential, gateway, …}`; error body `{"error":{"code","message"}}`: `authorization_pending` → go on; `access_denied` → refused; `expired_token`, status 401, or time past `expiresAt` → over. O:61-81 |
| N3 | `GET /v2/agents/me`, `Authorization: Bearer <credential>` → `gateway {scheme, address}`. 401 → refused. A value that does not begin with `oc_agent_` is refused **without** a request. O:26-47 |
| N4 | Variables the tests prove: `HTTPS_PROXY` = `{scheme}://x:{credential}@{address}`, `ONECLI_AGENT_CREDENTIAL`, `ONECLI_API_HOST` = base address, `NO_PROXY` contains the host of the base address. `docs/self-host-credential-proxy.md` adds `HTTP_PROXY`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `REQUESTS_CA_BUNDLE` "and others". The full list and the setup command are in the package only: see Open points. |
| N5 | Setup command: `test -s "$SSL_CERT_FILE" \|\| { <provider's command>; }`. O:38-41 |

## Contract

```rust
pub enum ProxyRefusal { Refused, Unavailable }
pub struct ProxySession { pub env: Vec<(String, SecretValue)>, pub setup_command: String }
pub enum SignUpEnd { Denied, Expired }
pub enum WaitError { Ended(SignUpEnd), Cancelled, Transient }
#[async_trait] pub trait CredentialProxy: Send + Sync {
    fn display_name(&self) -> &str; fn credential_name(&self) -> &str;
    async fn session(&self, credential: &SecretValue, cancel: &CancellationToken) -> Result<ProxySession, ProxyRefusal>;
    async fn sign_up(&self, bot_name: &str) -> Result<SignUp, ProxyRefusal>; // SignUp { url, code, expires_at, .. } with wait(cancel)
}
pub fn credential_proxy_from_env(get: impl Fn(&str) -> Option<String>) -> Result<Option<Arc<dyn CredentialProxy>>, String>;
pub async fn proxied_environment(cx: &RunToolContext, c: &ComputerRef, env: Vec<(String, SecretValue)>) -> (Vec<(String, SecretValue)>, Option<String>);
```

The worker builds the provider once at start. The state of an attempt (sessions, setups, sign-up) is one value in `RunToolContext.areas` (TOOL-1), which the tool and the shell share.

## Access

Only the owner's own chat starts a sign-up, because whoever approves decides where the bot's calls go. The item is saved as the bot, in the vault its space uses; which bots use it is decided by ORG-16. Link and code are shown to the person and are not secrets; the poll token and the credential are never in an event, effect row, log or result.

## Transactions and order

No database transaction is open while waiting or during a request. The lease of the run is renewed as for any long tool call. Order: credential known → hidden values → saved → result.

## Build steps

1. Settings and their table test. 2. `onecli.rs` against a local server. 3. Texts. 4. Tool. 5. `shell/proxy.rs` and its call. 6. Instruction block. 7. `.env.example` has the three variables already in TS: copy them.

## Acceptance tests — `bins/worker/tests/pg_credential_proxy.rs`

Port the product test `credential-proxy.postgres.test.ts` whole, then:
1. Settings: each line of T61-1 and T61-2. 2. Offered: own chat yes; routine, group, channel, run of a bot no. 3. † After outside text the first call asks although an allow rule exists; the second does not. 4. † Wait before link and code were shown: the text, still the same sign-up, no second `POST /v2/agent-signups`. 5. Refused, over, one lost connection then approved, worker stopping, run cancelled. 6. † The credential and the Base64 form appear in no message, event, effect row or log. 7. Saved meanwhile by another run: the text, the first value stays. 8. Two commands at once: one session request, one setup. 9. Failed setup: both commands run, notice `setup`, one setup only. 10. 401: notice `refused`, command runs with its own variables. 11. A desktop computer of a person: no session request. 12. A value without `oc_agent_`: refused, no request.

## Traps

- The second call has the same arguments as the first. It needs its own effect row (the count in T1-8), not a replay of the first answer.
- After a worker change the sign-up is gone; the replayed first answer shows an old code. The next call starts a new sign-up and gives a new code.

## Open points

- **N4 and N5 need the published package** `@onecli-sh/sdk` 4.2.0 (the TypeScript repository has no `node_modules`). The coordinator downloads it into an empty folder outside both repositories and gives the executor `client.sandbox()` and its setup command. Without it build everything else, and leave `onecli` answering `Unavailable`.
