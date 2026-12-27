# ADR 0002: Built-in connectors

## Status

Accepted, 2026-12-27.

## Context

Some tool providers should be written in Rust inside this repository instead of run as third-party MCP servers. The first will be Gmail, because a Gmail MCP server holds the keys to someone's mail and the owner does not trust the available ones. A built-in connector must behave like any other connector: `list`, `show` (with `--metadata`), `call` (with `--help`), search with its cache and problem footnotes, `require_access_token`, redaction, and the exit codes in [docs/cli.md](../cli.md).

The core crates may know that built-in connectors exist, but must not depend on any one of them. Deleting a connector should cost its folder, one registry line and one dependency line.

## Decision

### Interface

A built-in connector implements the `Builtin` trait from `mfleet_connectors::builtin`:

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

`Tool`, `ToolAnnotations`, `CallToolResult`, `ContentBlock` and `JsonObject` are rmcp's model types, re-exported from `mfleet_connectors::mcp`. They are the types MCP servers already return. Search ranks the same `Tool` names and descriptions, `connector access --read-only` reads the same `readOnlyHint`, and `call` prints the same `CallToolResult`, so none of that code knows which kind of connector it has.

The trait is async because real connectors make HTTP requests. It uses `async_trait`, which `mfleet-connectors` already depends on and re-exports, because the registry holds `&dyn Builtin` and native `async fn` in traits cannot be used through `dyn`.

A connector returns `Err` when it fails itself, such as an unknown tool or an unreachable API. mfleet then exits 4, like an MCP protocol failure. A tool that ran and failed returns `CallToolResult::error`, and mfleet exits 1, like an MCP result with `isError: true`.

### Registry

The registry is a static list in the binary, `crates/mfleet/src/builtins.rs`:

```rust
pub(crate) static BUILTINS: &[&dyn Builtin] = &[&mfleet_connector_example::Example];
```

The binary passes it to `mfleet_connectors::load` and `list`. Only the binary names a concrete connector, so the core crates build without any of them. Each connector is a unit struct or another value that can live in a static. A connector that needs shared state, such as an HTTP client, can create it per call or keep it in a `OnceLock`.

### Folder and crate layout

Built-in connectors live in `crates/connectors/<name>/`, one crate each, named `mfleet-connector-<name>`. This is the one place where the folder name differs from the package name, an exception to [ADR 0001](0001-cargo-workspace-layout.md): the folder groups the connectors, and the `mfleet-connector-` prefix keeps package names unique in the flat Cargo namespace. The workspace members are `crates/mfleet*`, because `crates/*` would also match the `connectors` folder, which is not a crate. Each connector joins the workspace as a path dependency of the binary, as Cargo does for path dependencies inside the workspace. A `crates/connectors/*` member glob would fail the build once the last connector is removed, because a glob that matches nothing is an error.

A connector crate depends on `mfleet-connectors` and the libraries it needs, never on the binary. The binary depends on each connector with a path dependency in its own `Cargo.toml`, not through `[workspace.dependencies]`: only the binary uses a connector, and one line is easier to remove than two.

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

A connector declares the keys it needs in `secret_keys`. When a command uses the connector, mfleet reads `connectors.builtin.<name>.<key>` for each declared key through the same `Secrets` value as `${secret:...}` references, and the connector gets only those values through `Context::secret`. It never sees the rest of the file. A connector that declares no keys never decrypts the file. sops still runs at most once per command, and the values join the redaction list, so they are replaced with `[redacted]` in tool results and errors.

A missing key or a failed decryption fails that connector alone with a config error (exit 3). The message names the declared keys and the command that edits the file. In search, the failure is a `config` problem for that connector, and other connectors are still searched.

We considered handing each connector its decrypted `connectors.builtin.<name>` subtree. Declared keys are simpler: the framework can name the missing keys in the error, a connector cannot read a key by accident, and nothing new is needed in `mfleet-secrets`.

The owner briefly considered app-level credentials embedded in the binary from an encrypted file at the repository root, and decided against it. Letting the user's file override such credentials is a possible follow-up.

### State

`Context::state_dir()` returns `<state dir>/builtin/<name>/`, for durable state that stays on this host, such as OAuth tokens. mfleet does not create the directory. A connector that stores credentials there encrypts them with `mfleet_secrets::EncryptedFile`, the code behind the OAuth token file.

The MCP `TokenStore` is not reused. It is built around a protected MCP resource URL and rmcp's OAuth client, and Google's OAuth is neither. `EncryptedFile` is the part that fits. The Gmail slice will decide how its tokens use it.

### Flow through the CLI

`connect` turns a built-in endpoint into an `McpClient` that calls the trait in process instead of over a transport. Everything after that is shared:

| Feature | Built-in behavior |
|---|---|
| `list_tools`, `call_tool` | Same 15-second discovery and 120-second tool timeouts. Errors are prefixed with `could not list built-in tools` or `built-in tool call failed`. |
| Redaction | Declared secret values and a supplied `--access-token` are redacted from results and errors. |
| Search cache | Keyed on the built-in name. The tools are compiled in, so a new binary's tool list shows after a day, or at once with `search --refresh`, `show` or `call --help`. |
| Access tokens | `require_access_token` gates `call` before anything runs. `connector access` mints grants from `list_tools` and `readOnlyHint`. |
| `show` | Prints `Type: builtin` and `Built-in: <name>`. Reachability is always `yes`. |
| `login`, `logout` | Config error: the connector does not use OAuth. |

### Adding and removing a connector

To add one:

1. Create `crates/connectors/<name>/` with a `Cargo.toml` for `mfleet-connector-<name>` and a `src/lib.rs` that implements `Builtin`.
2. Add `mfleet-connector-<name> = { path = "../connectors/<name>" }` to `crates/mfleet/Cargo.toml`.
3. Add `&mfleet_connector_<name>::<Type>` to `BUILTINS` in `crates/mfleet/src/builtins.rs`.

To remove one, delete its folder, its dependency line and its registry entry, along with any tests that use it. Cargo updates `Cargo.lock` on the next build.

### The example connector

`crates/connectors/example` (`builtin: example`) has an `echo` tool and a read-only `now` tool. It is registered in release builds too. Test-only registration was not clean: the binary's integration tests run the compiled binary, which does not link dev-dependencies, and a Cargo feature would be off in `cargo test --workspace`. The example reads no secrets, writes no state and contacts nothing. It can be removed as above once a real connector covers the framework in tests.

## Consequences

The core change is small: one `Transport` and `Endpoint` variant, one parsing branch, and a second backend inside `McpClient`. Search, access and output need no changes. Every built-in connector ships in every binary, so binary size grows with each one. Built-in connectors cannot be added without rebuilding mfleet, which is the point: their code is reviewed in this repository.

## Alternatives considered

- **rmcp server types over an in-memory transport.** Each connector would implement rmcp's `ServerHandler`, and mfleet would talk to it through a duplex pipe with the existing client. This reuses the client path exactly, but every connector would need rmcp's server side and its macros, every call would go through JSON-RPC serialization in the same process, and ADR 0001 keeps MCP server libraries out of domain code. The trait reuses rmcp's model types, which is where the uniformity comes from.
- **A connector-owned name in the core.** A list of known names in `mfleet-connectors` would make the core depend on each connector. The binary owns the list instead.
- **Workspace dependencies for connectors.** This would match the other crates, but removal would touch the root `Cargo.toml` too.
- **Cargo features per connector.** These would allow builds without a connector, but tests and the default build would need feature flags. Add them if binary size becomes a problem.
