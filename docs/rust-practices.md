# Rust practices

## Layout

The root `Cargo.toml` is a virtual workspace: it describes the workspace rather than a package. Crates live one level deep in `crates/*`, with each folder named after its package. Create a domain crate when it has real code, not in advance. The `mfleet` binary owns clap parsing and maps each area to `src/cmd/<area>.rs`. See [ADR 0001](adr/0001-cargo-workspace-layout.md) for the boundaries and rationale.

## Dependencies

Declare shared versions in root `[workspace.dependencies]` and opt in from each crate with `name.workspace = true`, adding features there when needed. A crate can use only dependencies declared in its own manifest, even if another dependency uses them. Domain crates do not depend on adapters or libraries used for an adapter's job, such as clap or an MCP server library. They do declare what their own job needs: `mfleet-connectors` uses rmcp as a client. Commit `Cargo.lock` for reproducible builds; workspace packages inherit `publish = false`.

## Feature unification

Cargo combines enabled features for a dependency across a workspace build. One crate can therefore compile in the workspace while missing a feature it needs when built alone. Check an individual package with `cargo build -p <crate>` when changing its dependencies or features.

## Errors

Use `anyhow` in the binary. Libraries can start with `anyhow`; use `thiserror` when callers need to branch on error kinds. For a lookup where absence is expected, return `Result<Option<T>>`: `Ok(None)` means not found, while `Err` means the lookup failed. The CLI's [exit codes](cli.md#exit-codes) are documented separately.

## Async

Libraries may expose `async fn` without starting a runtime. In production, the binary starts a current-thread Tokio runtime only for commands that talk to a server over HTTP or stdio, or that list or call a built-in connector's tools. This keeps other commands from paying for runtime startup.

Never block the thread inside async code. Every task shares that one thread, so a blocking wait also stops timeouts, Ctrl-C handling, and possibly the task being waited for. Use an awaitable wait, such as `try_lock` in a loop with `tokio::time::sleep`, or move the work to `spawn_blocking`. Work in `spawn_blocking` cannot be cancelled: it keeps running after its future is dropped, and dropping the runtime waits for it.

## Tests

Put unit tests in a `#[cfg(test)] mod tests` in the same file as the code. Rust allows these tests to access private items. Put integration tests in `crates/<crate>/tests/`, where they exercise the public API or binary as a caller would. The binary's connector integration tests start a local axum server on an ephemeral loopback port with an rmcp streamable HTTP service. Its fixture advertises an echo tool and returns several result types, so tests can exercise the CLI without an external MCP server. One variant requires a bearer token and answers 401 or 403 otherwise. The stdio tests run the MCP fixture in `tests/fixtures/stdio_server.py` and skip with a message when `python3` is missing from `PATH`. The OAuth tests in `tests/oauth.rs` use a fixture that is both the authorization server and the protected MCP server. They log in by pasting the redirect URL on stdin, so no browser is needed. The gateway tests in `tests/gateway.rs` run the binary as both the server and the client, each with its own temporary directories. The access tests in `tests/access.rs` do the same and add a fake Telegram Bot API on loopback, from `tests/support/telegram.rs`, which the unit tests in `src/approval.rs` share. No test contacts Telegram. Secrets tests encrypt a throwaway file with a fresh age key at test time; they skip with a message when `sops` or `age-keygen` is not on `PATH`. CI installs both.

## Mutation testing

Use cargo-mutants to check whether tests catch changes in behavior. Include `--test-workspace true`: binary integration tests cover library code, so testing only the mutated package can miss that coverage.

```sh
cargo mutants --workspace --test-workspace true --timeout 180
```

The mutation workflow gates on a PR adding a test attribute or a new file under a tests directory. It uses `--in-diff` to select changed code. Missed mutants and timeouts are informational; other execution failures can fail the job. For same-repository PRs it creates or updates a sticky comment with the results. Fork PRs do not get the comment because their token is read-only.

## Release profile

The release profile aims for low CPU and memory use at runtime; binary size is secondary. It uses Cargo's default optimization level 3:

```toml
[profile.release]
strip = "symbols"
lto = true
codegen-units = 1
panic = "abort"
```

On this machine, the size-optimized and speed-optimized builds measured as follows. Wall time and maximum RSS are medians of five runs with a DeepWiki MCP connector; `show` includes a live network request.

| Measurement | `opt-level = "s"` | Default (3) |
| --- | ---: | ---: |
| Binary size | 4,994,608 bytes | 8,437,664 bytes |
| `connector list` wall time / max RSS | 0.00 s / 4,352 KiB | 0.00 s / 4,608 KiB |
| `connector show deepwiki` wall time / max RSS | 1.74 s / 6,784 KiB | 1.74 s / 8,832 KiB |

Ripgrep, uv and ruff use the same release settings. Use `opt-level = "s"` or `"z"` when size matters more than speed; ruff keeps `"z"` in a separate `minimal-size` profile.

## Build directory

This machine shares `/home/me/.cache/cargo-build/shared` across projects. Never run a bare `cargo clean`: it removes other projects' build artifacts too. Use `cargo clean -p <crate>` when a package needs cleaning.

## Lints and CI

Workspace lints forbid `unsafe_code`, and each crate inherits them. Before pushing, run the same checks as CI:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

## Style

Prefer plain functions and structs to patterns carried over from Java or C#. Do not introduce a trait for a single implementation or add a prelude or glob re-exports. Accept borrowed `&Path` when a function only needs a path; store `PathBuf` when ownership is needed. These choices keep interfaces small and make ownership explicit.
