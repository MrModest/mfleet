# ADR 0002: Built-in connectors

## Status

Accepted, 2026-12-27.

## Context

Some tool providers should be written in Rust inside this repository instead of run as third-party MCP servers. The first will be Gmail, because a Gmail MCP server holds the keys to someone's mail and the owner does not trust the available ones. A built-in connector must behave like any other connector: `list`, `show` (with `--metadata`), `call` (with `--help`), search and its problem footnotes, `require_access_token`, redaction, and the exit codes in [docs/cli.md](../cli.md).

Removing a built-in connector must cost only its own code: its module, its `mod` line and registry entry, its tests, and any dependency only it used. No other code may name a particular connector.

## Decision

### Interface

A built-in connector implements the `Builtin` trait in `mfleet_connectors::builtin`:

```rust
#[async_trait]
pub trait Builtin: Sync {
    fn name(&self) -> &'static str;                       // the `builtin:` value
    fn secret_keys(&self) -> &'static [&'static str] { &[] }
    async fn list_tools(&self, context: &Context) -> Result<Vec<Tool>>;
    async fn call_tool(&self, context: &Context, tool: &str, arguments: JsonObject)
        -> Result<CallToolResult>;
}
```

`Tool`, `ToolAnnotations`, `CallToolResult`, `ContentBlock` and `JsonObject` are rmcp's model types, re-exported from `mfleet_connectors::mcp`. They are the types MCP servers already return. Search ranks the same `Tool` names and descriptions, `connector access --read-only` reads the same `readOnlyHint`, and `call` prints the same `CallToolResult`, so that code does not need to know which kind of connector it has.

The trait is async because real connectors make HTTP requests. It uses `async_trait`, re-exported from `mfleet_connectors::builtin`, because the registry holds `&dyn Builtin` and native `async fn` in traits cannot be used through `dyn`.

A connector returns `Err` when it fails itself, such as an unreachable API, and mfleet exits 4, like an MCP protocol failure. A tool that ran and failed returns `CallToolResult::error`, and mfleet exits 1, like an MCP result with `isError: true`. mfleet checks the tool name against `list_tools` before it calls `call_tool`. An unknown name exits 4 with `built-in tool call failed: unknown tool "<name>"`, as an MCP server's error for an unknown tool does today (`protocol_error_exits_four`). Every connector behaves the same way without handling it itself.

### Layout and registry

Each built-in connector is a module of `mfleet-connectors`: `src/builtin/<name>.rs`, or a `src/builtin/<name>/` folder once it needs several files. The registry sits next to the trait in `src/builtin.rs`:

```rust
mod example;

pub static BUILTINS: &[&dyn Builtin] = &[&example::Example];
```

`mfleet_connectors::load` and `list` parse connector files against `BUILTINS`. The binary and the rest of the core never name a connector. A connector's extra dependencies, such as Gmail's HTTP and OAuth libraries later, go in `crates/mfleet-connectors/Cargo.toml`.

Each connector is a unit struct or another value that can live in a static. A connector that needs shared state, such as an HTTP client, can create it per call or keep it in a `OnceLock`.

An earlier draft gave each connector its own crate under `crates/connectors/`. The owner chose modules instead. Modules mean fewer crates and no change to the `crates/*` workspace layout from [ADR 0001](0001-cargo-workspace-layout.md), and the removal rule is the same.

### Connector file

```yaml
# connectors/gmail.yml
type: builtin
builtin: gmail
require_access_token: true
metadata:
  source: https://github.com/MrModest/mfleet
```

`metadata` and `require_access_token` work as for MCP connectors. The MCP keys (`url`, `command`, `args`, `cwd`, `env`, `headers`, `auth`) are config errors, as is `builtin` with `type: mcp`. A name missing from the registry is a config error that lists the available names. Other unknown keys fail as before.

### Secrets

Client credentials go in the user's existing `<config dir>/secrets.sops.yml`, under a reserved namespace:

```yaml
connectors:
  builtin:
    gmail:
      client_id: ...
      client_secret: ...
```

A connector declares the keys it needs in `secret_keys`. When a command uses the connector, mfleet reads `connectors.builtin.<name>.<key>` for each declared key, through the same `Secrets` value as `${secret:...}` references. The connector gets only those values, through `Context::secret`, and never sees the rest of the file. A connector that declares no keys never decrypts the file. sops still runs at most once per command, and the values join the redaction list, so they are replaced with `[redacted]` in tool lists, results and errors.

A missing key fails that connector alone with a config error (exit 3). The message names the connector's keys and gives `run: sops <path>` with the real, shell-quoted path to the secrets file, and search puts that command in the problem's `fix`. A missing `${secret:...}` key in an MCP connector file gets the same command. A secrets file that cannot be decrypted is a file-wide problem: every connector that needs a secret from it fails with sops's error, and its fix is `mfleet connector show <name>`, because editing a key cannot help. `Secrets` keeps a failed decryption as well as a successful one, so sops runs at most once per command either way. The other connectors are still searched.

We considered handing each connector its decrypted `connectors.builtin.<name>` subtree. Declared keys are simpler: the framework can name the missing keys in the error, a connector cannot read a key by accident, and `mfleet-secrets` needs nothing new.

The owner briefly considered app-level credentials embedded in the binary from an encrypted file at the repository root, and decided against it. Letting the user's file override such credentials is a possible follow-up.

### State

`Context::state_dir()` returns `<state dir>/builtin/<name>/`, for durable state that stays on this host, such as OAuth tokens. mfleet does not create the directory. A connector that stores credentials there encrypts them with `mfleet_secrets::EncryptedFile`, the code behind the OAuth token file.

The MCP `TokenStore` is not reused. It is built around a protected MCP resource URL and rmcp's OAuth client, and Google's OAuth is neither. `EncryptedFile` is the part that fits. The Gmail slice will decide how its tokens use it.

### Flow through the CLI

`connect` turns a built-in endpoint into an `McpClient` that calls the trait in process instead of over a transport. Everything after that is shared:

| Feature | Built-in behavior |
|---|---|
| `list_tools`, `call_tool` | Same 15-second discovery and 120-second tool timeouts. Errors are prefixed with `could not list built-in tools` or `built-in tool call failed`. |
| Redaction | Declared secret values and a supplied `--access-token` are redacted from tool lists, results and errors. |
| Search | Lists the tools on every search and never caches them. They come from the binary and cost nothing to list, so a cached copy could only be out of date. `show` and `call --help` write no cache entry either. |
| Access tokens | `require_access_token` gates `call` before anything runs. `connector access` mints grants from `list_tools` and `readOnlyHint`. |
| `show` | Prints `Type: builtin` and `Built-in: <name>`. Reachability is always `yes`. |
| `login`, `logout` | Config error: the connector does not use OAuth. |

### Adding and removing a connector

To add one, create `src/builtin/<name>.rs` in `mfleet-connectors` with a type that implements `Builtin`, then add its `mod` line and its `BUILTINS` entry in `src/builtin.rs`. To remove one, delete the module, the `mod` line, the `BUILTINS` entry, its tests and any dependency only it used.

### The example and test connectors

`builtin/example.rs` (`builtin: example`) has an `echo` tool and a read-only `now` tool. It is registered in release builds too: the binary's integration tests run the compiled binary, which does not link dev-dependencies, and a Cargo feature would be off in `cargo test --workspace`. It reads no secrets, writes no state and contacts nothing. It can be removed as above once a real connector covers the framework in tests.

`builtin/test_secrets.rs` (`builtin: test-secrets`) needs the secret `token` and quotes it back, so the integration tests can check the secrets path through the binary with a real sops file. It is registered only with the `test-fixtures` feature of `mfleet-connectors`. Only the binary's `[dev-dependencies]` enable that feature, and Cargo unifies dev-dependency features into the build only when it builds test targets, so `cargo test` and cargo-mutants put the fixture in the binary they run while `cargo build` and `cargo install` leave it out. `debug_assertions` was rejected because it would put the fixture in every ordinary debug build. After `cargo test`, `target/debug/mfleet` includes the fixture until the next `cargo build`.

## Consequences

The core change is small: one `Transport` and `Endpoint` variant, one parsing branch, a second backend inside `McpClient`, and a cache skip in search. Every built-in connector ships in every binary, and its dependencies are compiled into `mfleet-connectors`, so the binary grows with each one. Built-in connectors cannot be added without rebuilding mfleet, which is the point: their code is reviewed in this repository.

## Alternatives considered

- **rmcp server types over an in-memory transport.** Each connector would implement rmcp's `ServerHandler`, and mfleet would talk to it through a duplex pipe with the existing client. This reuses the client path exactly, but every connector would need rmcp's server side and its macros, every call would be serialized to JSON-RPC within one process, and ADR 0001 keeps MCP server libraries out of domain crates. The trait reuses rmcp's model types, which is where the uniformity comes from.
- **One crate per connector.** This gives each connector its own dependency list, but it adds a crate and a folder outside the `crates/*` layout for each one. The owner chose modules.
- **A registry in the binary.** This would keep connector code out of the core crate's registry, but the core already owns the trait and connector parsing, and a list in the binary would add a parameter to every load call.
- **Cargo features per connector.** These would allow builds without a connector, but tests and the default build would need feature flags. Add them if binary size becomes a problem.
