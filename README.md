# mfleet

mfleet gives people and AI agents one shell interface for finding and calling tools across Model Context Protocol (MCP) servers. Configure each server as a connector once, then use the same commands from any agent harness that can run shell commands. mfleet also supports connectors compiled into the binary, and a gateway that runs connectors for other hosts.

## Install

From the repository root, use stable Rust and Cargo, as CI does. The workspace uses Rust edition 2024 and does not declare a minimum toolchain version.

```sh
cargo install --locked --path crates/mfleet
```

Install [sops](https://github.com/getsops/sops) and make it available on `PATH` if you use encrypted secrets or OAuth login. OAuth token storage also needs an age-encrypted secrets file and access to a corresponding decryption key.

## Where files live

mfleet uses the first nonempty environment variable in each row, then falls back to the home directory path.

| Directory | Override | XDG fallback | Home fallback | Contents |
| --- | --- | --- | --- | --- |
| Config | `MFLEET_CONFIG_DIR` | `$XDG_CONFIG_HOME/mfleet` | `~/.config/mfleet` | Connector YAML, encrypted secrets, `config.yml`, and a gateway's `clients.yml` |
| State | `MFLEET_STATE_DIR` | `$XDG_STATE_HOME/mfleet` | `~/.local/state/mfleet` | OAuth tokens, connector access grants, and stdio server logs |
| Cache | `MFLEET_CACHE_DIR` | `$XDG_CACHE_HOME/mfleet` | `~/.cache/mfleet` | Cached MCP tool lists |

[Files and folders](docs/files_structure.md) shows every file as a tree.

## Configure connectors

Create one file per connector in `<config dir>/connectors/`. The filename without `.yml` is the name you use on the command line.

**HTTP with a bearer token**

```yaml
# connectors/remote.yml
type: mcp
url: https://tools.example.com/mcp
headers:
  Authorization: "Bearer ${secret:remote.token}"
```

Create or edit `<config dir>/secrets.sops.yml` with sops. In the decrypted YAML, put the bearer token under `remote:` → `token:`. The reference `${secret:remote.token}` reads the string at that dotted path.

**HTTP with OAuth**

```yaml
# connectors/account.yml
type: mcp
url: https://account.example.com/mcp
auth:
  oauth:
    client_id: example-client
    client_secret: "${secret:account.client_secret}"
    scopes: [read]
```

This form uses a pre-registered client ID. Include `client_secret` if the provider requires it and set `scopes` to override the server's advertised scopes. For dynamic client registration with server-selected scopes, use `auth: oauth`. Run `mfleet connector login account` to sign in through your browser with PKCE. mfleet encrypts the saved login in `<state dir>/tokens.sops.yml` using the age recipients from `secrets.sops.yml`.

**Stdio**

```yaml
# connectors/local.yml
type: mcp
command: example-mcp-server
args: [serve]
metadata:
  source: https://tools.example.com/
  prerequisites: Install example-mcp-server and put it on PATH.
```

Replace the placeholder command and arguments with those for your MCP server. mfleet starts the process as needed and writes its stderr to `<state dir>/logs/local.log`. Any connector can record a source and setup instructions in `metadata`.

**Built-in**

```yaml
# connectors/demo.yml
type: builtin
builtin: example
```

The `example` connector is a Rust module in `mfleet-connectors`. Save this file to try the commands below without a separate server or credentials.

**On another host**

```yaml
# config.yml
gateway:
  host: https://mfleet.example.com
  token: ${secret:gateway.token}
```

```yaml
# connectors/gmail.yml
type: gateway
connector: gmail
```

This connector runs on the host that `config.yml` names, which keeps its credentials. That host runs `mfleet service gateway start` behind a reverse proxy with TLS. Run `mfleet service gateway token generate <name>` to get a token for a client and its entry for the gateway's `clients.yml`. See [Gateway](docs/cli.md#gateway) for the setup.

## Use it

Run `mfleet connector list` to see configured connectors and `mfleet connector show demo` to inspect the demo connector and its tools. List reports config problems. Search also reports discovery problems, with a reason and a fix command when one is available.

With `demo.yml` configured, search for a tool and call it with a JSON payload.

```console
$ mfleet connector search echo
demo  echo  Return the given text.
$ mfleet connector call demo echo '{"text":"hello"}'
hello
```

Use `mfleet connector call demo echo --help` to see the tool description and input schema.

Set `require_access_token: true` in any connector file to require a time-limited grant for tool calls. For a connector on this host, the user creates a grant with `mfleet connector access <name>` in a terminal, with both stdin and stdout attached. For a gateway connector, anyone on the client host can run the same command, and the gateway's owner accepts or denies the request in Telegram. See [Approve access requests](docs/cli.md#approve-access-requests) for the setup. Use `--expires-in 2h` to set the lifetime, `--tool-matches` and `--tool-not-matches` to filter tool names, or `--read-only` to select tools that declare themselves read-only. Pass the grant to `connector call` with `--access-token`.

Agents should search first, inspect the tool's input schema, then call it. If mfleet denies a call because it needs a grant, follow the error: for a local connector, ask the user to create the grant and wait for the token. For a gateway connector, run `mfleet connector access <name>` and wait for the owner's answer. If search reports a required OAuth login, ask the user to sign in.

See the [CLI reference](docs/cli.md) for all commands, flags, and output formats.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. List and search can succeed while reporting some connector problems. |
| 1 | The tool or operation reported an error. |
| 2 | Invalid usage, such as a bad JSON payload or a grant request for a local connector outside a terminal. |
| 3 | Configuration error, such as an unknown connector, an unreadable secret, or a gateway that rejects this client. |
| 4 | Connection, protocol, or connector failure. |
| 5 | Authorization required, such as an OAuth login or a connector access grant, or an access request that was denied. |

## Development

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

Install `sops`, `age-keygen`, and `python3` to run the secrets and stdio integration tests. The [mutation workflow](.github/workflows/mutants.yml) runs cargo-mutants against changed code when a PR adds tests.

See the [Rust practices](docs/rust-practices.md), [architecture decisions](docs/adr/), and [repository instructions](AGENTS.md) for contributor guidance.
