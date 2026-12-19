# ADR 0001: Cargo workspace layout

## Status

Accepted, 2026-12-19.

## Context

mfleet is a planned Rust CLI with several domains. We want boundaries between those domains while keeping their operations available to other interfaces. The project has no Rust code yet, so the layout must allow it to grow without creating empty packages in advance.

A Rust crate is roughly like a Gradle module with its own build file. The root Cargo manifest plays a role similar to `settings.gradle` together with a version catalog: it lists workspace members and centralizes shared settings and dependency versions. Each crate has its own `Cargo.toml` and explicit dependencies.

## Decision

Use a Cargo workspace with a virtual root `Cargo.toml` and a flat `crates/*` layout. Every crate is one level deep, and its folder name matches its package name. There are no nested module trees. The following tree illustrates the layout; domain crates are created only when their areas have real code.

```text
mfleet/
├── Cargo.toml
├── Cargo.lock
├── crates/
│   ├── mfleet/                 # binary and adapters
│   │   └── src/cmd/            # one file per subcommand
│   ├── mfleet-mcp/             # MCP adapter (stdio server)
│   ├── mfleet-config/          # shared configuration
│   ├── mfleet-skills/          # domain example
│   └── mfleet-agents/          # domain example
└── docs/
```

Declare `[workspace.package]`, `[workspace.dependencies]`, and `[workspace.lints]` once at the root and inherit them in members. Put the release profile in the root manifest. Commit `Cargo.lock` and mark internal crates `publish = false`.

The `mfleet` binary crate is an adapter layer and owns all CLI parsing with clap. It has one `cmd/<domain>.rs` file per subcommand. Each file maps parsed arguments to plain calls into the relevant domain crate. Domain crates do not depend on clap.

An `mfleet mcp` subcommand is planned. It will run a stdio MCP server that exposes mfleet operations as tools for agents without shell access. MCP is a second adapter over the same domain crates, alongside the CLI. Domain crates never depend on adapter crates (`mfleet`, `mfleet-mcp`) or on libraries for an adapter's job, such as clap for argument parsing or an MCP server library. A domain crate declares the libraries its own job needs in its own `Cargo.toml`, even when an adapter uses the same library for something else. For example, `mfleet-connectors` uses rmcp's MCP client, and `mfleet-mcp` will use rmcp's server side. A domain crate may expose `async fn`s; only the binary starts a runtime, and only for commands that need one. The MCP adapter lives in its own crate, `mfleet-mcp`, from the start, and only the binary depends on it. The binary's `mcp` subcommand just hands over to that crate. Any async runtime it needs starts only for the MCP subcommand, so other commands keep fast startup.

`mfleet-config` is the lowest shared crate. It owns paths, `config.yml`, `host.yml`, and profile merging. Add further shared crates only when two domains need the same code, and name each for what it does. Never name one `common` or `utils`. Dependencies point downward only. A domain may depend on a lower domain when the link is inherent. Cross-domain workflow glue, such as `doctor`, belongs in the adapter layer, as does output formatting.

Use `anyhow` in the binary. Domain crates may start with `anyhow` and move to `thiserror` enums when a caller needs to branch on error kinds.

## Consequences

Each crate costs a small `Cargo.toml`, and each subcommand needs a glue file. Cargo and the compiler enforce crate boundaries through declared dependencies and public APIs. A domain can be extracted more easily because its code and dependencies are already separate. The MCP adapter reuses the same domain operations as the CLI, and its MCP server code stays out of the domain crates.

## Alternatives considered

- **One crate with modules:** rejected because modules do not enforce the desired domain boundaries.
- **Domain crates exporting clap types:** rejected because this couples domain libraries to CLI parsing.
- **A root package as in ripgrep:** rejected because it breaks the uniform `crates/*` layout.
- **Gradle-style nested modules:** rejected because Cargo's crate namespace is flat and nesting adds another hierarchy.

## Sources

- Cargo Book, workspaces: https://doc.rust-lang.org/cargo/reference/workspaces.html
- Cargo FAQ, Cargo.lock: https://doc.rust-lang.org/cargo/faq.html
- matklad, "Large Rust Workspaces": https://matklad.github.io/2021/08/22/large-rust-workspaces.html
- clap derive reference: https://docs.rs/clap/latest/clap/_derive/index.html; `clap_builder-4.6.10/src/builder/command.rs`.
- anyhow: `dtolnay/anyhow:README.md`.
- uv: `astral-sh/uv:Cargo.toml`, `crates/uv-cli/src/lib.rs`, `crates/uv-cli/Cargo.toml`, `crates/uv-pip-commands/Cargo.toml`, `crates/uv/Cargo.toml`.
- cargo: `rust-lang/cargo:src/bin/cargo/commands/build.rs`.
- jj: `jj-vcs/jj:cli/src/commands/`, `lib/Cargo.toml`, `cli/Cargo.toml`.
- ripgrep: `BurntSushi/ripgrep:Cargo.toml`, `crates/`.
- ruff, nushell, helix: `astral-sh/ruff:crates/`, `nushell/nushell:crates/`, `helix-editor/helix:/`.
