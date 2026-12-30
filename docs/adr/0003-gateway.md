# ADR 0003: Gateway

## Status

Accepted, 2026-12-29. Extended with approval of access requests, 2026-12-30.

## Context

A connector needs its credentials on the host that runs it. That is a problem for a sandbox or a small VM where an agent works: every secret and OAuth login copied there can be read by the agent, and refresh tokens that the server rotates cannot be shared between hosts. The owner wants one host to hold the connectors and their credentials, and other hosts to use them with the same commands.

mfleet will have two separate services:

| | Gateway | Client daemon |
|---|---|---|
| Command | `mfleet service gateway start` | `mfleet service client-daemon start` |
| Runs on | One remote server | Each host where agents work |
| Purpose | Shares connectors with other hosts | Holds its host's state |
| Talks to | The client daemon on each host, over HTTP | The CLI over a Unix socket, and the gateway over HTTP |

This decision covers only the gateway. The client daemon is planned and needs its own design, including its own API. Until it exists, the CLI on each host contacts the gateway itself.

The gateway may later share more than connectors. One idea is a skills registry: skills would be declared once on the gateway, and each host would list the ones it uses and fetch them.

## Decision

### Shape

`mfleet service gateway start` serves the connectors configured on its host. A client host names the gateway in `config.yml` and has a file with `type: gateway` for each connector it uses. `list`, `show`, `call` and `search` then work as they do for a local connector, with the same output and exit codes. [docs/cli.md](../cli.md#gateway) is the reference.

`service` is a new top-level noun for the gateway and the client daemon, because each is a long-running mfleet process and not a kind of connector.

### Protocol

The gateway speaks JSON over HTTP and is served by axum. It has no TLS of its own: it listens on loopback by default, and a reverse proxy terminates TLS.

| Route | Answer |
|---|---|
| `GET /v1/connectors/{name}` | Type, scheme, host and port of the URL, header and environment names, authentication, login state, metadata |
| `GET /v1/connectors/{name}/metadata` | `source` and `prerequisites` |
| `GET /v1/connectors/{name}/tools` | MCP tools |
| `POST /v1/connectors/{name}/call` | MCP tool result. The body has `tool`, `arguments` and an optional `access_token` |
| `POST /v1/connectors/{name}/access` | `id`, `timeout_seconds` and `warnings` of a new access request. The body has `expires_in`, `read_only` and the optional `tool_matches` and `tool_not_matches` |
| `POST /v1/connectors/{name}/access/{id}` | `state` is `pending`, or `granted` with `access_token`, `expires_at` and `tools` |

Success is a 200 with the data. A failed operation is a 422 with `kind`, `message`, and sometimes `command` and `prerequisites`. The client maps `kind` to an exit code and writes the advice itself, because only the client knows the connector's local name. Every failure has the same status because the kind is in the body, and because some proxies replace the body of a 5xx response. A rejected client gets a 401 with no body.

A call that fails after its request was sent may still have run its tool. The client never retries it, and the error says that the tool may have run.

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

### Approval of access requests

`access` on a client asks the gateway for a grant, and the owner accepts or denies it in Telegram. This replaces the terminal check that local connectors have, so an agent can ask for itself. On the gateway host, `access` still needs a terminal.

The first request fetches the connector's tools, applies the filters and returns an ID. The client then sends requests that the gateway answers after at most 15 seconds, because reverse proxies cut off a request that stays open for the 5 minutes the owner has. They are POST requests, because the last one creates the token and a proxy may repeat a GET.

Requests are kept in the gateway's memory. An ID is 32 random bytes and works only for the client and connector it was created for. In every other case the answer is the same as for an ID that never existed. The gateway withdraws a request when its client has not asked for 30 seconds. It mints the token when the client collects an approved request, so an approval that nobody collects leaves no grant behind. After a restart, the client learns that its request is unknown.

`crates/mfleet/src/approval.rs` sends the question and returns the answer. It knows nothing about connectors, because other parts of mfleet will need approval too, and its settings have their own section in `config.yml`. There is no trait for approvers while Telegram is the only one.

The gateway calls `getUpdates` only while a request is open, with one poller for the bot. Each prompt's buttons carry a random value, so a tap can only answer its own prompt, and only taps from the configured user ID count. The bot's token is part of every Bot API URL, so errors are stripped of URLs and redacted.

Anyone who controls the owner's Telegram account can approve requests. That includes a connector that acts as that account.

### Credentials

Values in a connector file can be literal credentials that mfleet has no way to recognise. The gateway therefore sends clients the names of headers and environment variables but never their values, and it never sends arguments. Of a URL it sends only the scheme, host and port, because some servers take their token in the path or the query. It also removes the path from errors about the server. For the same reason, an invalid connector file is reported without the parser's message, which can quote the file.

Tool lists, results and errors are redacted on the gateway before they are sent. The client's own token must be a `${secret:...}` reference. The client uses HTTPS except to loopback and does not follow redirects.

## Consequences

- A client host needs one secret, the gateway token, instead of one for each connector. Anyone with that token and an allowed address can use every connector on the gateway that does not require an access token.
- Stdio connectors run on the gateway host, with its files and its working directory.
- `login` and `logout` still have to be run on the gateway host. Forwarding a login will need state that outlives one request, which the server's shared state can hold.
- The gateway's routes do not depend on whether the CLI or the client daemon calls them.
- The gateway cannot use connectors from another gateway. This rules out loops and keeps it clear where a credential is.
- The gateway decrypts secrets for every request that needs them. That costs one sops run per request and means that an edited secret applies at once.
- The binary now links axum and an HTTP client for the gateway in every build.
- Client and gateway are the same binary. An older client treats an unknown error kind as a connection failure. Any other change to the format needs new routes under `/v2`.

## Alternatives considered

- **gRPC.** It would add code generation and HTTP/2 requirements for proxies, and MCP results are JSON already.
- **MCP endpoints.** The gateway could offer each connector as an MCP server. MCP has no place for login state, metadata, access tokens or typed errors, so `show`, `search` and exit codes would behave differently for these connectors, and later areas such as skills would need a second protocol.
- **Admin tokens.** Only some client tokens would have been able to run `access`, `login` and `logout`. The owner wants to log in from any host, and approves `access` directly, so there is no need for two kinds of token.
- **A webhook for Telegram.** It would need a public address for the gateway, and polling needs only outgoing connections.
- **The client daemon now.** It could run as a separate user so that agents cannot read the credentials on their host. It is a separate service, so it is left to a later step.
- **Per-client connector lists.** Access tokens already limit what a caller may do with a connector. Lists can be added to `clients.yml` if clients need to be separated.
