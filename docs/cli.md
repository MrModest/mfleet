# mfleet CLI

This is the reference for mfleet's command shape. Update it in the same PR as any change to commands, flags, or exit codes.

## Conventions

- Each top-level command is a singular noun for one area (`connector`, `skill`, `agent`, `config`, `service`). The one exception is `mcp`, which is a mode, not an area.
- Under a noun come fixed verbs, then arguments: `mfleet <noun> <verb> <args>`. User-defined names, such as connector or tool names, only ever appear as arguments, never as subcommands, so nothing needs to be reserved.
- `service` holds mfleet's two separate services, the gateway and the client daemon. Each is a noun of its own: `mfleet service gateway <verb>` and `mfleet service client-daemon <verb>`. A noun may nest once more when it manages things of its own, as in `mfleet service gateway token generate`. The other areas stay flat.
- Shortcuts such as a top-level `mfleet call` may be added later as aliases. The long form stays canonical.

## Command tree

Entries marked "later" aren't implemented yet.

```
mfleet
├── connector
│   ├── list                              configured connectors
│   ├── show <name>                       config, where it came from, login state, reachability, tools
│   │   ├── --metadata=<source|prerequisites|full>  read metadata from the file
│   │   └── --refresh                     refetch a gateway connector's tools
│   ├── search <query>                    find tools across connectors
│   │   ├── --limit <N>                   maximum results (default 10)
│   │   ├── --refresh                     refetch every tool list
│   │   └── --json                        results and connector problems
│   ├── call <name> <tool>
│   │   ├── --help                        description + input schema
│   │   │   └── --refresh                 refetch a gateway connector's tools
│   │   ├── '<json>'                      inline payload
│   │   ├── -                             payload from stdin
│   │   ├── --access-token <token>        grant for a connector that requires one
│   │   └── --json                        raw MCP result
│   ├── access <name>                     create an access token, or ask a gateway's owner for one
│   │   ├── --expires-in <duration>       grant lifetime (default 24h)
│   │   ├── --tool-matches <regexp>       filter by tool name
│   │   ├── --tool-not-matches <regexp>   exclude by tool name
│   │   └── --read-only                   require readOnlyHint: true
│   ├── login <name>                      OAuth login in the browser
│   ├── logout <name>                     delete the stored OAuth tokens
│   ├── add <name> …                      (later)
│   └── remove <name>                     (later)
├── service
│   ├── gateway
│   │   ├── start                         serve this host's connectors to other hosts
│   │   │   ├── --listen <addr:port>      default 127.0.0.1:8437
│   │   │   └── --trusted-proxy <ip-or-cidr>  proxy whose X-Forwarded-For counts (repeatable)
│   │   └── token
│   │       └── generate <name>           print a client token and its clients.yml entry
│   └── client-daemon
│       └── start                         run this host's local daemon (later)
├── skill …                               (later)
├── agent …                               (later)
├── config …                              (later)
└── mcp                                   run mfleet as a stdio MCP server (later)
```

## List connectors

`connector list` prints valid connector names in order, followed by any configuration problems and a command to inspect each broken connector. It exits 0 if at least one connector is valid or the directory is empty, and 3 if every connector is broken or the directory cannot be read. It does not decrypt secrets or contact servers.

## Connector files

A connector is a YAML file at `<config dir>/connectors/<name>.yml`. The config dir is `$MFLEET_CONFIG_DIR`, else `$XDG_CONFIG_HOME/mfleet`, else `~/.config/mfleet`.

```yaml
# connectors/github.yml
type: mcp
url: https://api.githubcopilot.com/mcp/
headers:
  Authorization: "Bearer ${secret:github.token}"
```

| Field | Required | Meaning |
|---|---|---|
| `type` | yes | `mcp` for an MCP server, `builtin` for a [built-in connector](#built-in-connectors), or `gateway` for a connector on [another host](#gateway). |
| `url` | HTTP only | Streamable HTTP server URL. Use HTTP or HTTPS without a username or password. |
| `command` | stdio only | Executable name on `PATH` or path to the executable. |
| `builtin` | built-in only | The name of a built-in connector, such as `example`. |
| `connector` | gateway only | The connector's name on the gateway. |
| `args` | no | Stdio only. A list of arguments passed directly to the executable. |
| `cwd` | no | Stdio only. Working directory, which defaults to the directory you run mfleet from. |
| `env` | no | Stdio only. A map of names and values that adds to or overrides the inherited environment. |
| `headers` | no | HTTP only. Headers sent with every request, as a map of name to value. Names ignore case, so each name may appear only once. mfleet sets `Accept`, `Content-Type`, `Last-Event-ID`, `Mcp-Protocol-Version`, and `Mcp-Session-Id` itself, so configuring one of them is a config error. |
| `auth` | no | HTTP only. Set to `oauth` for a server that needs an OAuth login. See [OAuth](#oauth). It cannot be combined with an `Authorization` header, and the `url` must then use HTTPS (plain HTTP only to `localhost` or a loopback address) and contain no references. |
| `metadata` | no | Any connector except `gateway`. A map with up to two keys, `source` for a single-line string and `prerequisites` for setup instructions that may span several lines. Unknown keys and references are config errors. Use `$$` for a literal `$`. |
| `require_access_token` | no | Any connector except `gateway`. Set to `true` to require an [access token](#connector-access-tokens) for tool calls. Defaults to `false`. |

`connector show` prints `url` and `headers` as written, with references unresolved. For an OAuth client secret it prints only `configured`.

### Show connector metadata

When metadata is present, `mfleet connector show <name>` lists the available fields near the top. To read a field directly, pass `--metadata=source` or `--metadata=prerequisites`. Each prints the field value on its own. Use `--metadata=full` to print all available fields with labels. The flag requires a value. If there is no requested metadata, the command prints a note on stderr and exits 0.

With `--metadata`, `show` reads only the connector file. It works offline and needs no server executable, secrets file, or stored login. For a [gateway connector](#gateway) it reads the file on the gateway host.

For connection failures, such as a missing executable, an unusable working directory, or an unreachable or exited server, `call` and `show` append the connector's prerequisites to the error when the field is set.

### Stdio connectors

Set exactly one of `url` and `command` in each connector file. A stdio connector starts a local process for `call`, `show`, and each search that fetches its tool list. mfleet closes the process's stdin when the request ends and stops the process if it does not exit on its own.

```yaml
# connectors/gitnexus.yml
type: mcp
command: gitnexus
args: [mcp]
cwd: /some/fixed/dir
env:
  SOME_API_KEY: "${secret:gitnexus.key}"
metadata:
  source: https://github.com/abhigyanpatwari/GitNexus
  prerequisites: |
    To install on macOS, run `brew install gitnexus`.
    To make a repository visible to GitNexus, run `gitnexus analyze --embeddings` in it.
```

`connector show` prints the command, arguments, working directory, and environment entries, with references left unresolved. For stdio, references are allowed only in `env` values.

Server stderr goes to `<state dir>/logs/<connector>.log` with resolved secrets redacted. See [Token file](#token-file) for how mfleet finds the state directory. Each run adds a header with the Unix timestamp, process ID if available, and command. Each stderr line starts with its server process ID so concurrent runs can share the same log. At about 1 MiB, mfleet rotates the log to `<connector>.log.1` and keeps one previous file. A placeholder marks stderr lines longer than 16 KiB. A failed request includes the log path and recent stderr lines when available. If cleanup fails after a tool replies, mfleet keeps the result and prints a warning.

### Built-in connectors

A built-in connector is a tool provider written in Rust and compiled into mfleet. It runs inside the mfleet process, with no server or executable to install.

```yaml
# connectors/ex.yml
type: builtin
builtin: example
require_access_token: true
```

A built-in connector file takes only `type`, `builtin`, `metadata` and `require_access_token`. Any other key is a config error, and so is `builtin` in an `mcp` file. An unknown name is a config error that lists the available ones, for example `unknown built-in connector "gmail"; available: example`. The only built-in connector so far is `example`, which has an `echo` tool and a read-only `now` tool that returns the current Unix time. The tests also build in `test-secrets`, which `cargo build` leaves out.

Built-in connectors work with `list`, `show`, `call`, `search` and `access` like MCP connectors. `show` prints `Type: builtin` and `Built-in: <name>`. Their exit codes match the MCP ones:

| Operation | Outcome | Exit |
|---|---|---|
| Any command that loads the connector | A missing or undecryptable secret, or an invalid connector file | 3 |
| `call` | The tool runs and reports an error | 1 |
| `call` | A tool name the connector does not list: `built-in tool call failed: unknown tool "<name>"`, as an MCP server's protocol error | 4 |
| `call` | Another failure of the connector: `built-in tool call failed: <reason>` | 4 |
| `call <name> <tool> --help` | A tool name the connector does not list: `unknown tool "<name>"` | 2 |
| `show`, `call --help`, `access`, `search` | The connector cannot list its tools: `could not list built-in tools: <reason>` | 4 |

Search never caches built-in tool lists: they come from the mfleet binary and cost nothing to list, so new tools show up as soon as mfleet is upgraded. `login` and `logout` are config errors, because built-in connectors do not use `auth: oauth`.

A built-in connector that needs credentials, such as an OAuth client ID, reads them from the [secrets file](#secrets-file) under `connectors.builtin.<name>`. It can only read the keys it declares and never sees any other secret. A connector that keeps state on this host, such as login tokens, keeps it in `<state dir>/builtin/<name>/`.

#### Adding or removing a built-in connector

Each built-in connector is a module of `mfleet-connectors` that implements the `Builtin` trait: `crates/mfleet-connectors/src/builtin/<name>.rs`, or a `builtin/<name>/` folder once it needs several files. To add one, create the module, add its `mod` line and its entry in `BUILTINS` in `crates/mfleet-connectors/src/builtin.rs`, and put any dependency it needs in `crates/mfleet-connectors/Cargo.toml`. To remove one, delete its module, its `mod` line, its `BUILTINS` entry, its tests and any dependency only it used. Nothing else names a particular connector. See [ADR 0002](adr/0002-built-in-connectors.md) for the design.

### References

`url` and values under `headers` or `env` may contain references of the form `${<namespace>:<key>}`. The namespace says where the value comes from. Only `secret` exists so far:

| Reference | Value |
|---|---|
| `${secret:github.token}` | The string at the dotted key path `github.token` in `<config dir>/secrets.sops.yml` |

An unknown namespace in a template, such as `${var:domain}`, makes the connector file invalid. Header names and `type` never contain references.

To write a literal `$`, double it: `$${` produces `${`. A `$` that is not followed by `$` or `{` stays as it is.

A secret inserted into `url` is percent-encoded: every character except letters, digits, and `-._~` becomes `%XX`. A token can therefore go into a path segment or a query value, as in `https://ha.example.com/mcp?token=${secret:ha.token}`, without its `/`, `?`, `&`, `#`, or `+` changing the URL's structure. It also means a secret cannot hold a whole URL. Header and environment values are inserted as they are.

Two more rules keep a secret from changing which server or path the URL names, and breaking either is a config error:

- The scheme and `://` must be written in the file before the first reference, as in `https://${secret:ha.host}/mcp`.
- A secret must not make a path segment `.` or `..`, which URL parsing would remove along with, for `..`, the segment before it. Dot segments written in the file are allowed.

### Secrets file

`<config dir>/secrets.sops.yml` is an ordinary YAML file encrypted with [sops](https://github.com/getsops/sops). Create and edit it with `sops`, using whatever keys sops is set up for, such as age:

```yaml
# sops secrets.sops.yml
github:
  token: ghp_...
```

Built-in connectors read their credentials from a reserved namespace, `connectors.builtin.<name>`. For example, a `gmail` connector that declares `client_id` and `client_secret` reads:

```yaml
connectors:
  builtin:
    gmail:
      client_id: ...
      client_secret: ...
```

If a declared key is missing, that connector fails with a config error that names its keys and the command that opens the file for editing:

```
error: built-in connector "gmail" needs client_id, client_secret under connectors.builtin.gmail in the secrets file: secret "connectors.builtin.gmail.client_id" not found in /home/me/.config/mfleet/secrets.sops.yml
  run: sops /home/me/.config/mfleet/secrets.sops.yml
```

Other connectors keep working, and search reports the failure as a `config` problem with the `sops` command as its fix. A missing `${secret:...}` key, or a missing secrets file, gets the same `run: sops <path>` line. A secrets file that cannot be decrypted is different: it fails every connector that needs a secret from it, with sops's error, and editing a key does not fix it.

mfleet runs `sops --decrypt` only when a command loads a connector that references a secret, or a built-in connector that declares one. A command keeps one decrypted copy, or the decryption error, so it runs sops at most once, even when sops fails. `connector list` never decrypts. Decrypted values stay in memory: mfleet does not write them to disk or print them. Anything it prints from the server or a library, such as tool results, tool descriptions, and error messages, has resolved secret values replaced with `[redacted]`. This includes the percent-encoded form of a secret inserted into a URL. A referenced key must hold a string. Keys that contain a dot cannot be referenced.

## OAuth

A connector with `auth: oauth` gets its access token from an OAuth login instead of a header:

```yaml
# connectors/notion.yml
type: mcp
url: https://mcp.notion.com/mcp
auth: oauth
```

mfleet finds the authorization server through the MCP server's protected resource metadata and registers itself as a client there. Before it registers or opens a browser, it checks that the metadata names exactly the connector's `url` as its resource, that the authorization server advertises PKCE with S256, and that the authorization server's endpoints use HTTPS (plain HTTP only to this host). The requested scopes come from the server's challenge, else from its protected resource metadata. A server that only accepts a client registered in advance takes its ID, and optionally a secret, which may be a reference:

```yaml
auth:
  oauth:
    client_id: my-client
    client_secret: ${secret:notion.client_secret}
    scopes:
      - read
      - write
```

The optional `scopes` list replaces the scopes selected from the challenge or protected resource metadata. Each scope must be a nonempty literal string, and the list cannot be empty. Changing scopes does not invalidate a stored login: run `mfleet connector logout <name>` and then `mfleet connector login <name>` to apply the new scopes.

`mfleet connector login <name>` prints the authorization URL and opens it with `$BROWSER`, or with `xdg-open` (`open` on macOS) when `BROWSER` is unset. The authorization server redirects the browser to `http://127.0.0.1:<random port>/callback`, where mfleet receives the code and exchanges it for tokens, using PKCE. On a host without a browser, open the URL on another machine and paste the address the browser ends up on into the terminal. A redirect counts only when it is that callback address with this login's `state`, and with the expected issuer if it names one; anything else, including a refusal that fails these checks, is ignored. mfleet uses the first redirect that counts and gives up after 5 minutes. A refusal or a timeout exits 5 with the `run: mfleet connector login <name>` hint. `mfleet connector logout <name>` deletes the connector's tokens.

Every command that contacts the server first refreshes an access token that has expired or expires within 30 seconds (or within half its lifetime, if that is shorter), without asking. Without a refresh token, the access token is used until it expires. When no tokens are stored, or the authorization server rejects the refresh token, the command exits with code 5 and says to run `mfleet connector login <name>`. So does a 401 from the server. A stored login belongs to the `url` it was granted for: after the `url` changes, the connector needs a new login, so a token never goes to a URL it was not issued for. `connector show` prints the login state (`logged in`, `access token due for a refresh, which happens on the next use`, or `login required`) before it contacts the server, using the same rules. It never prints a token.

### Token file

Tokens are kept on the host that logged in, in `<state dir>/tokens.sops.yml`. The state dir is `$MFLEET_STATE_DIR`, else `$XDG_STATE_HOME/mfleet`, else `~/.local/state/mfleet`. It is separate from the config dir because the config dir may be synced across hosts, and refresh tokens that the server rotates must not be shared.

The file holds, for every OAuth connector, the URL the login was granted for, the tokens, the registered client ID, and the authorization server's metadata. mfleet encrypts it with sops for the age recipients listed in the metadata of `<config dir>/secrets.sops.yml`. It is ordinary sops YAML (`connectors` → `<name>` → `resource`, `metadata`, `credentials`), so `sops -d` and `sops edit` work on it and the key names stay readable. mfleet runs sops with `--config /dev/null` and `--encrypted-regex '^'`, so neither a `.sops.yaml` nor a key name such as `x_unencrypted` can leave a value in plaintext, and it refuses to write sops output that has any unencrypted value other than `null` or an empty list or map. That file must exist and be encrypted with at least one age key, or an OAuth command fails with a config error. Plaintext tokens only pass through pipes to and from sops. mfleet writes the encrypted output to a temporary file with mode 0600 in the state dir and renames it over the old file. A lock on `tokens.sops.yml.lock` makes parallel mfleet processes refresh one at a time, so none of them loses a rotated refresh token.

Access tokens, refresh tokens, and a client secret are redacted from output like any other secret.

## Connector access tokens

Set `require_access_token: true` in any connector file (HTTP, stdio or built-in) to make an agent ask you for a grant before it calls a tool. This is a guardrail for well-meaning agents. It provides no security boundary against a process that can create a terminal or edit your files.

This section is about connectors on this host. For a gateway connector, the gateway's owner [approves the request](#approve-access-requests) and no terminal is needed.

Run `mfleet connector access <name>` in your own terminal. Both stdin and stdout must be terminals. If either stream is redirected, the command exits 2 and directs the agent to ask the user and wait for the token. The command exits 3 if the connector has access tokens disabled. A grant defaults to 24 hours. Use `--expires-in` with a positive whole number of minutes, hours, or days, for example `30m`, `2h`, or `1d`.

```sh
mfleet connector access gmail --expires-in 2h --tool-matches '^(get|list|search)_' --read-only
```

mfleet fetches a fresh tool list using the connector's usual credentials, including any stored OAuth login or resolved secrets. By default the grant covers every tool in that list. Use `--tool-matches` to include matching names and `--tool-not-matches` to exclude matching names. Exclusion takes precedence when a tool matches both. Both regular expressions match anywhere in a tool name unless you anchor them with `^` or `$`. For example, `get_` matches `forget_all_mail`. Use `^get_` to match names starting with `get_`. An invalid regular expression exits 2.

`--read-only` selects tools whose server sets the MCP annotation `readOnlyHint` to `true`. A tool must pass every filter you supply. mfleet lists the otherwise matching tools it skips on stderr when their hint is missing or false. It also reports when the server provides no `readOnlyHint` annotations at all. If the filters leave no tools, the command exits 1 and creates no token. If a tool name contains a resolved credential, mfleet reports the problem and exits 4.

The command prints the token, its UTC expiry time, and the exact names it allows. Give the token to the agent that needs it. The allowed names are fixed at creation, so a tool added or given a new name later requires a grant that includes that name. A token can be used repeatedly until it expires.

```sh
mfleet connector call gmail search_messages --access-token "$token" '{"query":"is:unread"}'
```

If a protected call has no usable token for that connector and tool, mfleet exits 5 before contacting the server. The error names the connector, tells the agent to ask the user and wait for the token, and gives the user the command to run. If the connector has access tokens disabled, mfleet ignores the flag for authorization. Supplied token values are redacted from output and server logs. `connector show` reports when tool calls require a token. Listing connectors, searching tools, reading metadata, and requesting tool help work without one.

The grant file is `<state dir>/access-tokens.yml`, alongside [the OAuth token file](#token-file). It holds a SHA-256 digest of each token, the connector name, the allowed tool names, and the creation and expiry times. It holds no plaintext tokens and needs no sops setup. A tool call reads the file without a lock and ignores expired entries. `connector access` removes them when it adds a grant: it takes an exclusive lock on `access-tokens.yml.lock` and writes the update to a temporary file with mode 0600 before renaming it into place.

## Gateway

A gateway is an mfleet host that runs connectors for other hosts. The connectors' secrets and OAuth logins stay on the gateway host. See [ADR 0003](adr/0003-gateway.md) for the design.

### Set up a client

A client host names the gateway in `<config dir>/config.yml`:

```yaml
gateway:
  host: https://mfleet.example.com
  token: ${secret:gateway.token}
```

`host` must use HTTPS, or plain HTTP to `localhost` or a loopback address. It may have a path, but no username, password, query or fragment. `token` must be exactly one `${secret:...}` reference. A literal token is a config error, and the message does not repeat it. Unknown keys in `config.yml` are config errors too.

Each connector on the gateway that this host uses gets a connector file:

```yaml
# connectors/gmail.yml
type: gateway
connector: gmail
```

`connector` is the name on the gateway, and the file name is the name on this host, so the two may differ. These are the only keys. Anything else, such as `metadata` or `require_access_token`, belongs in the file on the gateway host.

### Commands on a client

| Command | Behaviour for a gateway connector |
|---|---|
| `list` | Reads the local file only and does not contact the gateway. |
| `call` | Runs on the gateway, with the same output, `--json` and exit codes as a local connector. `--access-token` is passed on. The payload may be up to 16 MiB. Results are never cached, and a failed call is never retried. |
| `call <tool> --help` | Prints the tool from the cached list. If the list does not have the tool, mfleet fetches it again. |
| `show` | Asks the gateway for the connector's details and login state each time. The tool list may come from the cache, and then the heading gives its age. |
| `show --metadata` | Reads the metadata from the gateway. |
| `search` | Searches the connector next to the local ones. A gateway that fails is a problem in the output like any other. |
| `access` | Asks the gateway's owner to [approve the request](#approve-access-requests), with the same flags and output as for a local connector. It needs no terminal, so an agent may run it. |
| `login`, `logout` | Config error. The message gives the command to run on the gateway host. |

The client caches a gateway connector's tools for a day, input schemas included. `--refresh` on `show`, `call --help` and `search` fetches them again. For local connectors, `show` and `call --help` always fetch the tools, so there `--refresh` changes nothing. While search uses a cached list that is less than a day old, it does not notice that a login on the gateway has expired.

`show` prints header and environment variable names without their values, because a value in a connector file may be a literal credential. Of the URL it prints only the scheme, host and port, because some servers take their token in the path or the query. Errors from the gateway leave out the path too. `show` never prints a stdio connector's command or arguments.

If a `call` loses its connection to the gateway or gets no answer in time, the tool may already have run. The error then says so, and to check before calling the tool again. It exits 4, like a gateway that could not be reached at all:

```
error: the gateway https://mfleet.example.com did not answer in time
  The tool may have run. Check before you call it again.
```

Errors name the connector as this host knows it. A command that must be run on the gateway host says so and uses the connector's name there:

```
error: connector "inbox" needs authorization
  run on the gateway host: mfleet connector login mail
```

In `search`, the reason for such a problem starts with `on the gateway:`. With `--json`, `fix` holds only the command, so check the reason for the host.

### Run a gateway

`mfleet service gateway start` serves the connectors in this host's config directory. Edits to connector files, secrets and `clients.yml` apply to the next request. A connector that has `type: gateway` itself is refused with a config error.

The gateway speaks plain HTTP and listens on `127.0.0.1:8437` unless you pass `--listen`. Put a reverse proxy that terminates TLS in front of it. The proxy should limit how long a client may take to send its headers, because the gateway does not, and it must allow responses that take up to 180 seconds, because a tool may run for 120.

SIGINT, SIGTERM and SIGHUP stop the gateway. It stops running connectors, including their stdio processes, and exits 0. A second signal kills stdio processes without a grace period.

The gateway writes one line per request to stderr. It logs no arguments, results or tokens.

```
2026-12-29T10:00:00.000Z client="laptop" operation=call connector="gmail" outcome=ok duration_ms=412
2026-12-29T10:00:05.000Z client="laptop" peer=127.0.0.1 outcome=rejected reason="address 192.0.2.99 is not in allowed_ips" duration_ms=0
```

mfleet redacts [secrets](#secrets-file) from tool lists, results and errors on the gateway before it sends them. It cannot recognise a credential written directly into a connector file. `show` never sends one, but a server that quotes such a value in its output exposes it to the client. Use `${secret:...}` references on a gateway.

### Clients

`<config dir>/clients.yml` on the gateway host lists who may use it:

```yaml
clients:
  - name: laptop
    token_hash: 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08
    expires_at: 2027-06-30T00:00:00Z
    allowed_ips: [192.0.2.10, 198.51.100.0/24]
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | The client's name in the log. It must be unique. |
| `token_hash` | yes | The SHA-256 of the client's token, as 64 lowercase hex digits. It must be unique. |
| `expires_at` | no | When the token stops working, as an RFC 3339 time. Without it, the token does not expire. |
| `allowed_ips` | yes | At least one IP address or CIDR range that the client connects from. |

`mfleet service gateway token generate <name>` prints a new token and an entry with its hash. It saves neither. Put the token in the client's secrets file, replace the example address, and add the entry to `clients.yml`.

The gateway reads `clients.yml` on every request, so removing an entry revokes its token at once. If the file is missing or any entry is invalid, the gateway rejects every request and logs the reason. A client that is rejected gets the same HTTP 401 whether its token is unknown, its entry has expired or its address is not allowed. The log says which.

Any client in the file can use any connector on the gateway, and any client can ask for an access token. To limit calls to a connector, set [`require_access_token`](#connector-access-tokens) in its file on the gateway host. The gateway checks the token before it contacts the connector's server.

### Approve access requests

When a client runs `mfleet connector access <name>`, the gateway sends its owner a Telegram message with Accept and Deny buttons. The message shows the client's name, the connector, how long the grant is valid, and the tools it covers. Accept creates the access token, and the client prints it.

Set this up on the gateway host:

1. Create a bot with [@BotFather](https://t.me/BotFather) and use it only for this gateway. mfleet receives the taps by polling, and Telegram lets only one program poll a bot. A bot that has a webhook cannot be polled either.
2. Open a chat with the bot and press Start once. A bot cannot write to you before that.
3. Find your numeric user ID. An unofficial bot such as [@userinfobot](https://t.me/userinfobot) shows it. It is a number, not your `@` name.
4. Put the bot's token in the [secrets file](#secrets-file), and add this section to `<config dir>/config.yml`:

```yaml
approval:
  telegram:
    bot_token: ${secret:telegram.bot_token}
    user_id: 123456789
```

| Field | Required | Meaning |
|---|---|---|
| `bot_token` | yes | Exactly one `${secret:...}` reference to the bot's token. A literal token is a config error, and the message does not repeat it. |
| `user_id` | yes | The Telegram user who receives the messages. Only this user's taps count. The gateway ignores anyone else's and logs their user ID. |
| `api_url` | no | A self-hosted Bot API server. It must use HTTPS, or HTTP to `localhost` or a loopback address. Defaults to `https://api.telegram.org`. |

The gateway reads this section for each access request, so an edit needs no restart. The first request after an edit ends the requests that were sent with the old settings.

**Warning:** a Telegram connector that acts as your own account can read these messages and may be able to press Accept. Do not give agents such a connector if you rely on approval.

The rules for a request:

- The gateway always fetches a fresh tool list and applies the filters itself. The grant covers exactly the tools that were in the request when you were asked. Telegram limits the length of a message, so a long list is cut. The message always gives the full number of tools and says how many are not shown.
- No answer within 5 minutes counts as denied. Without an `approval` section, or if Telegram cannot be reached, the request is refused. The gateway never approves one on its own.
- If the client stops waiting, the gateway withdraws the message after about 30 seconds. Stopping the gateway ends all open requests.
- The message changes to show the outcome. A tap on the buttons of an old message only says that the request is over.
- A client can have one open request for each connector, and the gateway asks about at most 8 at a time. Further requests are refused.
- The token is created when the client collects it and is handed out once. If the answer that carries it is lost, run the command again.

The client prints that it is waiting, and for how long, on stderr. A denied or unanswered request exits 5.

The gateway also logs how each request ended: `approved`, `denied`, `timed_out`, `failed`, `withdrawn` or `shutdown`.

```
2026-12-29T10:02:00.000Z client="laptop" operation=approval connector="gmail" outcome=approved duration_ms=9120
```

### Behind a reverse proxy

Behind a proxy, every connection comes from the proxy's address. Pass `--trusted-proxy` with that address, or a CIDR range, to use the `X-Forwarded-For` header that the proxy sets:

```sh
mfleet service gateway start --trusted-proxy 127.0.0.1
```

The client's address is then the first one from the right that is not a trusted proxy. The gateway rejects a request from a trusted proxy if the header is malformed or names only trusted proxies. If a trusted proxy sends no header, its own address counts. The gateway ignores the header from any other peer.

## Search connector tools

Run `mfleet connector search "create issue"` to search configured connectors. Search matches words in tool names and full descriptions without regard to case. Underscores, hyphens, and camelCase separate name words. An exact tool name ranks first. Other matches give more weight to rarer words, words in names, and complete words. Prefixes of at least three characters can match, so `issue` also finds `list_issues`. Search ignores common words such as `a` and `the` when scoring. Each result shows the connector, tool name, and the first sentence of the description, cut to 120 characters with `…` if longer; `--json` has the first line of the description uncut. `connector show` and `connector call <name> <tool> --help` print the whole description. `--limit N` defaults to 10 and limits matches only.

MCP tool lists are cached per connector for one day in `$MFLEET_CACHE_DIR`, else `$XDG_CACHE_HOME/mfleet`, else `~/.cache/mfleet`. Search fetches missing or expired lists in parallel, with a 30-second timeout per connector. `--refresh` requests every list again. Built-in connectors list their tools on every search and are never cached. For [gateway connectors](#gateway) the cache also holds the input schemas, and a change to the gateway or to `connector` invalidates the entry. A change to the resolved URL or configured headers invalidates the entry. For stdio, the command, arguments, working directory, and environment variable names make up the cache key. Environment values and OAuth access tokens are excluded. The cache stores redacted tool names and descriptions and an endpoint fingerprint, never a token. `connector show` and `connector call <name> <tool> --help` also update the cache when they fetch tools, for OAuth connectors too.

An HTTP connection failure reads `could not connect to <URL>: <cause>`, for example `could not connect to https://example.com/mcp: error sending request (connection refused)`. The URL has no credentials, query or fragment, and the cause has no library type names. `show` and `call` print the same message. For a gateway connector the URL has no path either.

If a refresh fails, search lists the problem after the matches on stdout. It reports the age of any cached list it used and explicitly says when a connector had no tools it could search. With `--json`, stdout is an object containing `results` and `problems` arrays. Each result has `connector`, `tool`, and `description`. Each problem has `kind`, `connector` (null for a directory-wide problem), `reason`, `fix`, `tools_searched`, and `cached_age_seconds` (null when no cached list was used). `kind` is `login_required`, `unreachable`, `config`, or `cache`.

For the same connection failures, search points to `mfleet connector show <name> --metadata=prerequisites` when the connector has prerequisites. Text output gives the command on a `Check:` line, and JSON puts the command alone in `fix`.

Search never starts a login and never prints a token. A connector with `auth: oauth` that needs a login is a `login_required` problem: the connector has no stored tokens, the authorization server rejected its refresh token, the server answered 401, or the `url` changed since the login. Its `fix` is `mfleet connector login <name>`, which the text format prints as `Run: mfleet connector login <name>`. Only the user can complete a login, so an agent that needs this connector asks the user to run it. Search reads the login state from the token file before it trusts a cached list, so a connector that needs a login is reported even when its list is fresh. If a cached list exists, search still searches it, and the problem says `Used cached tools (N seconds old). Login is required.`, or `Used stale cached tools` when the list is over a day old. A token refresh that fails for another reason, such as an overloaded authorization server, is an `unreachable` problem, not a login problem, because a later search may succeed.

When a [gateway connector](#gateway)'s server refuses to list its tools because a scope is missing, the reason names the scopes the server accepts. With `auth: oauth` on the gateway this is a `login_required` problem: check `auth.oauth.scopes` in the connector file on the gateway host, then log in again there. Without it, the credential in that file lacks the scope and no login can fix it, so it is a `config` problem.

Search exits 0 if at least one tool list was searched, even if it was empty, no tools matched, or some connectors failed. If no list could be searched, it exits 5 if any connector needs a login or a login with more scopes, else 4 if any connector was unreachable or failed during discovery, and 3 for configuration problems or an empty connector directory. When some lists were searched, a login problem does not change the exit code, so read the problems on stdout. A query with no words or numbers exits 2.

## Output

**Never silently hide a broken connector.** Connector output makes every failure visible in the result itself, with the connector, the reason, and the fix command when one exists. If a connector was skipped or its cached data was used, say so explicitly. This lets the agent judge whether the task needs that connector and, if it does, ask the user to fix it instead of working around it. The output informs; it does not tell the agent to stop. Text output puts one neutral line under the problems heading, and each fix is a plain `Run:` or `Check:` line. In `--json`, `fix` holds the command text alone.

Access-token denials are an exception to the neutral wording rule. When a call lacks a usable access token or `connector access` refuses to run outside a terminal, the error tells the agent never to run `mfleet connector access` itself. The agent should raise the issue with the user and wait for the token. For a gateway connector the error tells the agent to run `mfleet connector access <name>` instead, because the gateway's owner is asked to approve it.

Commands print human-readable output by default. `--json` prints machine-readable output where a command supports it.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | The tool or operation reported an error, such as an MCP result with `isError: true`, `connector access` finding no tools that match the filters, or a gateway that already has an open access request from this client for the connector |
| 2 | Usage error: bad arguments, an invalid payload, a payload over 16 MiB for a gateway connector, or `connector access` for a local connector without terminal stdin and stdout |
| 3 | Config error: a gateway that rejects this client, an invalid `config.yml`, a connector the gateway does not have, `login` or `logout` for a gateway connector, `access` on a gateway without a valid `approval` section, unknown connector, an invalid connector file (including an unknown built-in connector, a reserved header or a URL that a secret would change), an unreadable access token file, `connector access` for a connector with access tokens disabled, a stdio executable that cannot be found, an unusable stdio working directory, or a secret that cannot be read. Secret errors cover a missing secrets file, `sops` missing from `PATH`, a failed decryption (sops's error follows), and a missing or non-string key, for example `error: secret "github.token" not found in <path>`. For a missing key or file, a `run: sops <path>` line follows |
| 4 | Connector or gateway unreachable, a `call` whose connection to the gateway was lost or timed out (the tool may have run), an answer that does not come from an mfleet gateway, an MCP protocol failure, a failed built-in connector (including an unknown built-in tool), an access request that the gateway could not send to its owner, or an OAuth token refresh that failed for a reason other than a rejected refresh token. `connector access` also exits 4 if a tool name contains a resolved credential. When a server without `auth: oauth` answers HTTP 401, or HTTP 403 without an `insufficient_scope` challenge, the message says the token may be wrong or expired |
| 5 | Authorization required. A protected tool call needs a usable grant from `mfleet connector access <name>`. The gateway's owner denied an access request or did not answer it. An HTTP 403 with an `insufficient_scope` challenge means the login lacks a scope the tool needs; the message lists the scopes the server accepts and, for an OAuth connector, says to check `auth.oauth.scopes` and log in again. An OAuth connector needs `mfleet connector login <name>` if it has no tokens, its refresh token was rejected, the server answered 401, or a login was refused or timed out. `connector search` exits 5 only when no tool list could be searched and a connector needs a login. The problem on stdout gives the login command. |

Ctrl-C exits 130 after shutting down active stdio connectors. On Unix, SIGHUP and SIGTERM use the same cleanup and exit 129 and 143, respectively. A second signal skips the grace period and kills active stdio servers before mfleet exits. `mfleet service gateway start` exits 0 after any of these signals, because that is how a service is stopped.

A gateway connector's failures use the code that the same failure has for a local connector.
