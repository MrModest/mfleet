# ADR 0003: Gateway

## Status

Accepted, 2026-12-29.

## Context

A connector needs its credentials on the host that runs it. That is a problem for a sandbox or a small VM where an agent works: every secret and OAuth login copied there can be read by the agent, and refresh tokens that the server rotates cannot be shared between hosts. The owner wants one host to hold the connectors and their credentials, and other hosts to use them with the same commands.

The same server may later offer more of mfleet than connectors, and a local daemon with the same API may follow. Neither is part of this decision, but the design should not have to be undone for them.

## Decision

### Shape

`mfleet service gateway start` serves the connectors configured on its host. A client host names the gateway in `config.yml` and has a file with `type: gateway` for each connector it uses. `list`, `show`, `call` and `search` then work as they do for a local connector, with the same output and exit codes. [docs/cli.md](../cli.md#gateway) is the reference.

`service` is a new top-level noun, because a gateway is a way to run mfleet, not a kind of connector. A daemon would become `mfleet service daemon`.

### Protocol

The gateway speaks JSON over HTTP and is served by axum. It has no TLS of its own: it listens on loopback by default, and a reverse proxy terminates TLS.

| Route | Answer |
|---|---|
| `GET /v1/connectors/{name}` | Type, URL without its query, header and environment names, authentication, login state, metadata |
| `GET /v1/connectors/{name}/metadata` | `source` and `prerequisites` |
| `GET /v1/connectors/{name}/tools` | MCP tools |
| `POST /v1/connectors/{name}/call` | MCP tool result. The body has `tool`, `arguments` and an optional `access_token` |

Success is a 200 with the data. A failed operation is a 422 with `kind`, `message`, and sometimes `command` and `prerequisites`. The client maps `kind` to an exit code and writes the advice itself, because only the client knows the connector's local name. Every failure has the same status because the kind is in the body, and because some proxies replace the body of a 5xx response. A rejected client gets a 401 with no body.

The server, `clients.yml`, authentication, error format and log belong to mfleet as a whole. Only the routes under `/v1/connectors/` are about connectors.

### Code layout

The server and the client live in the binary, in `crates/mfleet/src/gateway/`. [ADR 0001](0001-cargo-workspace-layout.md) puts adapters there and keeps their libraries, such as axum, out of the domain crates.

`crates/mfleet/src/operations.rs` holds the operations on local connectors: details, tools, call and the access token check. They are plain functions that return data or a typed failure and print nothing. The CLI formats what they return, and the gateway serializes it. There is no trait over "local" and "remote". The CLI matches on an enum with two variants.

`mfleet-config` reads `config.yml`. `mfleet-connectors` parses `type: gateway` files and caches their tools.

### Concurrency

Each request runs on its own `spawn_blocking` thread with its own current-thread runtime, so it runs as a CLI process would. Waiting for sops or a file lock holds up only that request, and there is no lock across the whole gateway. The file locks that already make parallel CLI processes safe also serve parallel requests.

### Clients

`clients.yml` lists each client's name, the SHA-256 of its token, an optional expiry and its allowed addresses. The gateway reads the file on every request, so removing an entry revokes the client without a restart. If any entry is invalid, every request is rejected and the log gives the reason. The file is meant to be generated, for example by Ansible, so `token generate` prints an entry instead of writing one.

SHA-256 without salt or stretching is enough because a token is 32 random bytes and cannot be guessed from its hash.

Any client may use any connector on the gateway. `require_access_token` limits calls to individual connectors. The gateway checks it before it contacts the connector's server, and a client cannot switch it off.

### Credentials

Values in a connector file can be literal credentials that mfleet has no way to recognise. The gateway therefore sends clients the names of headers and environment variables but never their values, drops the URL query, and never sends arguments. For the same reason, an invalid connector file is reported without the parser's message, which can quote the file.

Tool lists, results and errors are redacted on the gateway before they are sent. The client's own token must be a `${secret:...}` reference. The client uses HTTPS except to loopback and does not follow redirects.

## Consequences

- A client host needs one secret, the gateway token, instead of one for each connector. Anyone with that token and an allowed address can use every connector on the gateway that does not require an access token.
- Stdio connectors run on the gateway host, with its files and its working directory.
- `login`, `logout` and `access` still have to be run on the gateway host. Forwarding a login will need state that outlives one request, which the server's shared state can hold.
- The gateway cannot use connectors from another gateway. This rules out loops and keeps it clear where a credential is.
- The gateway decrypts secrets for every request that needs them. That costs one sops run per request and means that an edited secret applies at once.
- The binary now links axum and an HTTP client for the gateway in every build.
- Client and gateway are the same binary. An older client treats an unknown error kind as a connection failure. Any other change to the format needs new routes under `/v2`.

## Alternatives considered

- **gRPC.** It would add code generation and HTTP/2 requirements for proxies, and MCP results are JSON already.
- **MCP endpoints.** The gateway could offer each connector as an MCP server. MCP has no place for login state, metadata, access tokens or typed errors, so `show`, `search` and exit codes would behave differently for these connectors, and later areas such as skills would need a second protocol.
- **Admin tokens.** A token that manages clients would need an API that writes `clients.yml`, which the owner generates. Editing the file on the gateway host is enough.
- **A daemon now.** A local daemon with the same API on a Unix socket would save sops runs, but nothing needs it yet. The operations layer and the routes can be used for one later.
- **Per-client connector lists.** Access tokens already limit what a caller may do with a connector. Lists can be added to `clients.yml` if clients need to be separated.
