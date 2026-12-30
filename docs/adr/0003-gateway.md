# ADR 0003: Gateway

## Status

Accepted, 2026-12-29.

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
| `POST /v1/connectors/{name}/login` | Login ID, authorization URL and the issuer to expect. The body has only `port` |
| `POST /v1/connectors/{name}/login/finish` | `null`. The body has `id` and `redirect`, the return URL |
| `POST /v1/connectors/{name}/logout` | Whether there were tokens to delete |

Success is a 200 with the data. A failed operation is a 422 with `kind`, `message`, and sometimes `command` and `prerequisites`. The client maps `kind` to an exit code and writes the advice itself, because only the client knows the connector's local name. Every failure has the same status because the kind is in the body, and because some proxies replace the body of a 5xx response. A rejected client gets a 401 with no body.

A call that fails after its request was sent may still have run its tool. The client never retries it, and the error says that the tool may have run. The same holds for the request that finishes a login.

The server, `clients.yml`, authentication, error format and log belong to mfleet as a whole. Only the routes under `/v1/connectors/` are about connectors.

### Code layout

The server and the client live in the binary, in `crates/mfleet/src/gateway/`. [ADR 0001](0001-cargo-workspace-layout.md) puts adapters there and keeps their libraries, such as axum, out of the domain crates.

`crates/mfleet/src/operations.rs` holds the operations on local connectors: details, tools, call and the access token check. They are plain functions that return data or a typed failure and print nothing. The CLI formats what they return, and the gateway serializes it. There is no trait over "local" and "remote". The CLI matches on an enum with two variants.

`mfleet-config` reads `config.yml`. `mfleet-connectors` parses `type: gateway` files and caches their tools.

### Concurrency

Each request runs on its own `spawn_blocking` thread with its own current-thread runtime, so it runs as a CLI process would. Waiting for sops or a file lock holds up only that request, and there is no lock across the whole gateway. The file locks that already make parallel CLI processes safe also serve parallel requests.

Requests for a login are an exception: they still run on a blocking-pool thread, but use the server's own runtime for connections and timers. A login keeps its HTTP client between the two requests, and pooled connections do not survive the runtime that opened them.

### Logins

Any client can log a connector in or out, for all clients. The login runs on the gateway with the same code as a local one, and the client only stands in for the browser's side. It listens on a loopback port or reads the pasted return URL, and sends that URL to the gateway.

- The client sends a port and no address. The gateway builds `http://127.0.0.1:<port>/callback` itself, so no client can have a code sent elsewhere.
- The client ignores redirects that do not match this login's callback address, `state` and issuer. The gateway makes the same checks again. A redirect that fails them does not use up the login.
- The gateway keeps started logins in memory for 5 minutes, at most 8 for each client. A client that starts more loses its oldest one, so logins that were abandoned cannot lock the user out. A restart loses them all.
- A login has a random 256-bit ID and belongs to the client and connector it was started for. Anyone else gets the same answer as for an unknown ID. IDs are never logged.
- Two logins to one connector can run at once, and the last to finish is kept. The token file's lock makes logins, logouts and refreshes take turns. A refresh reads the tokens again once it has the lock, so it uses those of a login that finished in the meantime.
- The authorization server's error messages can quote a request, so the gateway redacts the code, `state` and PKCE verifier from them.

### Clients

`clients.yml` lists each client's name, the SHA-256 of its token, an optional expiry and its allowed addresses. The gateway reads the file on every request, so removing an entry revokes the client without a restart. If any entry is invalid, every request is rejected and the log gives the reason. The file is meant to be generated, for example by Ansible, so `token generate` prints an entry instead of writing one.

SHA-256 without salt or stretching is enough because a token is 32 random bytes and cannot be guessed from its hash.

Any client may use any connector on the gateway. `require_access_token` limits calls to individual connectors. The gateway checks it before it contacts the connector's server, and a client cannot switch it off.

### Credentials

Values in a connector file can be literal credentials that mfleet has no way to recognise. The gateway therefore sends clients the names of headers and environment variables but never their values, and it never sends arguments. Of a URL it sends only the scheme, host and port, because some servers take their token in the path or the query. It also removes the path from errors about the server. For the same reason, an invalid connector file is reported without the parser's message, which can quote the file.

Tool lists, results and errors are redacted on the gateway before they are sent. The client's own token must be a `${secret:...}` reference. The client uses HTTPS except to loopback and does not follow redirects.

## Consequences

- A client host needs one secret, the gateway token, instead of one for each connector. Anyone with that token and an allowed address can use every connector on the gateway that does not require an access token.
- Stdio connectors run on the gateway host, with its files and its working directory.
- `access` still has to be run on the gateway host.
- Any client can end a login that the others use, or replace it with one for another account. The owner wants a login from any host to work, so there is no separate permission for it.
- An authorization URL shows the client the connector's full URL as its `resource`. A connector with `auth: oauth` must not have a credential in its URL.
- The gateway's routes do not depend on whether the CLI or the client daemon calls them.
- The gateway cannot use connectors from another gateway. This rules out loops and keeps it clear where a credential is.
- The gateway decrypts secrets for every request that needs them. That costs one sops run per request and means that an edited secret applies at once.
- The binary now links axum and an HTTP client for the gateway in every build.
- Client and gateway are the same binary. An older client treats an unknown error kind as a connection failure. Any other change to the format needs new routes under `/v2`.

## Alternatives considered

- **gRPC.** It would add code generation and HTTP/2 requirements for proxies, and MCP results are JSON already.
- **MCP endpoints.** The gateway could offer each connector as an MCP server. MCP has no place for login state, metadata, access tokens or typed errors, so `show`, `search` and exit codes would behave differently for these connectors, and later areas such as skills would need a second protocol.
- **Admin tokens.** Only some client tokens would have been able to run `access`, `login` and `logout`. The owner wants to log in from any host, and approval of `access` will come from the owner directly in a later change, so there is no need for two kinds of token.
- **The client daemon now.** It could run as a separate user so that agents cannot read the credentials on their host. It is a separate service, so it is left to a later step.
- **Per-client connector lists.** Access tokens already limit what a caller may do with a connector. Lists can be added to `clients.yml` if clients need to be separated.
