# ORG-28 · The browser in a container that signs in to a site

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-18 (trait and types) |
| Grade | **C** (it holds a password and opens outside addresses). Before the run Ari or Opus writes `crates/adapters/tests/protected_browser.rs`. Deep review after the run |
| Size | 1 adapter, 1 proxy; about 500 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/protected_browser/{docker,proxy}.rs`; edit `crates/adapters/src/protected_browser.rs` (two `mod` lines, `from_env`), `crates/adapters/src/safe_http.rs` (one `pub(crate)` function: "are all these addresses public") |
| Shared lines | `bins/api/src/app.rs`: the field `login_browser` of `OrgsPg` gets `protected_browser::from_env(…)` |

**D** = `packages/adapters/src/providers/browser/docker/docker-protected-browser.ts`, **P** = `packages/adapters/src/providers/browser/docker/protected-browser-proxy.ts`.

## Scope

Starting one short-lived container that runs the sign-in steps, with a small proxy as its only way out, and reading its answer.

Not in it: the image. It stays the one of TS (`infra/sandboxes/protected-browser/`: `Dockerfile`, `browser.mjs`, `egress.mjs`, `seccomp-profile.sh`); operators build it as `docs/self-host-configuration.md` 296 to 312 says. The coordinator copies the folder to the same path in this repository as a preparation step (README, decision 4). The TS mode `browse` has no caller: do not port it.

## Today in Rust

Nothing. `bins/supervisor` talks to Docker over its socket, but it is a separate program; the API server of TS calls the `docker` command, and so does this package (`tokio::process::Command`, no shell).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| E1 | Available only when `PROTECTED_BROWSER_IMAGE` and `PROTECTED_BROWSER_SECCOMP_PROFILE` are both set (trimmed). The profile must be an absolute path, else the server does not start and says which variable is wrong. | `packages/adapters/src/browser/protected-browser-factory.ts:3-14`; D:118 |
| E2 | One operation has 60 seconds, inside the caller's limit. Request and answer are at most 2,000,000 bytes each; more: `InvalidOutput`. | D:20, 22, 121-123 |
| E3 | Every `docker` call but the run itself: at most 5 seconds, then killed. Arguments start with `--host=unix:///var/run/docker.sock --config <own empty temporary folder>`. The child's environment is only `PATH=/usr/local/bin:/usr/bin:/bin`. | D:23-31, 131 |
| E4 | Two places on one Docker host, for all servers that share it: the container names `rakazo-protected-browser-1` and `-2`. Docker gives a name once; that is the lock. Both taken: `Capacity`. | D:18-19, 143-187 |
| E5 | A name is taken (the error text contains `The container name "/<name>" is already in use`): look at that container once. It is removed and the name tried once more only if its id is 64 hex characters, its state is `created`, its label `com.rakazo.protected-browser` is `true`, and it was created at least 120 seconds ago. Removal by id, without force. "No such container" while looking or removing counts as removed. Any other Docker error is a `Configuration` error. | D:34-63 |
| E6 | `docker create` with exactly these options, in this order: `--name`, `--label=com.rakazo.protected-browser=true`, `--interactive`, `--init`, `--pull=never`, `--rm`, `--user=1001:1001`, `--network=none`, `--read-only`, `--cap-drop=ALL`, `--security-opt=no-new-privileges`, `--security-opt=seccomp=<profile>`, `--log-driver=none`, `--memory=1g`, `--pids-limit=256`, `--cpus=2`, `--shm-size=128m`, `--tmpfs=/tmp:rw,nosuid,nodev,size=256m`, `--mount=type=bind,source=<folder>/proxy,target=/run/protected-browser,readonly`, `--env=HOME=/tmp`, `--env=PROTECTED_BROWSER_EGRESS=1`, `--`, image. The id is its output. | D:148-176 |
| E7 | `docker start --attach --interactive <id>`: the request as JSON on standard input, then closed; standard output is the answer; standard error is discarded. Request: `{"url", "mode": "sign-in", "steps": [{"kind","role","name","text"?}]}`. | D:65-87; `packages/adapters/src/browser/protected-browser.ts:17-30` |
| E8 | Exit code 10: `SignInRejected`. Another code than 0: `ContainerExit`. Not JSON, or without the lists `storageState.cookies` and `storageState.origins`: `InvalidOutput`. | D:88-104 |
| E9 | Time over or cancelled: `Timeout`. Any error that is not one of the six codes becomes `ContainerExit` while the container runs, else `Configuration`. Docker's own text is never logged or passed on. Warning with code and phase (`proxy-setup`, `container-create`, `container-run`), except for `SignInRejected` and `Capacity`. | D:192-206 |
| E10 | In every case at the end: the proxy closes; a container that did not finish is removed with `rm --force <id>` ("No such container" is fine); the temporary folder is removed. A failure there is logged only. | D:207-232 |
| E11 | Folder: new in the system's temporary folder with prefix `rakazo-browser-`; `proxy` in it with mode 755; the socket `proxy/egress.sock` with mode 666. | D:129-138 |
| X1 | The proxy listens on that Unix socket and knows one request: `CONNECT <host>:443`, where the host is letters, digits, dots and dashes or an IPv6 address in brackets. Everything else: 403 and close. Header at most 4,096 bytes; at most 64 connections. | P:24-28, 40-44 |
| X2 | Refused with 403: names that mean a cloud metadata service or the inside (`localhost`, `*.localhost`, `*.local`, `*.internal`); names where any resolved address is not public or belongs to this machine. | P:45-53; `packages/adapters/src/network/public-addresses.ts:6-24`; `packages/contracts/src/clients/network-host.ts:213-227` |
| X3 | It connects to the address it checked (the first IPv4, else the first), port 443, then answers `HTTP/1.1 200 Connection Established` and copies both ways. It never resolves twice. | P:56-68 |
| X4 | 10 seconds until the tunnel stands, then 15 seconds without a byte ends it. One side closed closes the other. | P:10-11, 29-39, 58-61 |

## Access

None of its own; ORG-18 decides. The page inside the container reaches only public HTTPS hosts, through X1 to X4.

## Transactions and order

None. The folder, socket and container belong to one call; a guard removes them when the call's future is dropped. Let a running `create` finish before cleaning up, so that its id is known (D:146-147).

## Build steps

1. `proxy.rs` with a resolver argument (`safe_http::ResolveHostname`) and a hook for tests that says where a checked address is really dialled.
2. `docker.rs`: `trait DockerCli { run(args, timeout), attach(args, input, limit) }`, the real one and a fake for the tests; the launcher over it.
3. `from_env`, one line in `app.rs`.

## Acceptance tests

With the fake `DockerCli`; no test starts Docker.

1. The whole argument list of E3 and E6, compared as a list. (E3, E6)
2. The recovery cases of `docker-protected-browser.test.ts` 45 to 109: created and old, running, created 10 s ago, without the label, removed meanwhile, daemon not reachable. (E4, E5)
3. Exit 0 with good output, exit 10, exit 1, output too long, no JSON, missing lists. (E8)
4. Cancelled while running: `rm --force`, folder gone, socket gone. (E9, E10)
5. No log line or error holds the password, a cookie value or Docker's text. (E9)
6. Proxy: `GET`, `CONNECT example.com:80`, `CONNECT 127.0.0.1:443`, a name that resolves to one public and one private address, `metadata.google.internal:443`, a good name: refused or connected as X1 to X3 say. (X1 to X3)
7. A client that sends nothing is closed after the setup time; give the two times as parameters and use small ones. (X4)
8. Only one variable set: not available. Relative profile path: the configuration error. (E1)

## Traps

- `--rm` removes the container after a good run; do not remove it again.
- Do not pass the server's environment to `docker`.
- The proxy must check **all** addresses of a name before it uses one.

## Open points

- X2, "belongs to this machine": Rust's standard library cannot list the machine's addresses and no crate for it is in the lock file. Until the coordinator decides on one, read `/proc/net/fib_trie` and `/proc/net/if_inet6` (Linux only, and only Linux runs this browser); if they cannot be read, refuse the connection.
- A full run with the real image needs a Docker host and is done by the coordinator with `protected-browser-smoke.mjs` as the model.
