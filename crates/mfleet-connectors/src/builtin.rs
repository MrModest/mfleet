//! Built-in connectors: tool providers written in Rust and compiled into the
//! binary. See `docs/adr/0002-built-in-connectors.md`.
//!
//! Each connector is a module here. To add one, create `builtin/<name>.rs`
//! (or `builtin/<name>/mod.rs`), and add its `mod` line and its entry in
//! `BUILTINS`. To remove one, delete those, its file or folder, its tests,
//! and any dependency in Cargo.toml that only it used.

mod example;
#[cfg(feature = "test-fixtures")]
mod test_secrets;

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};

pub use async_trait::async_trait;

use crate::mcp::{CallToolResult, JsonObject, Tool};

/// Every built-in connector, by the name a connector file gives in `builtin:`.
pub static BUILTINS: &[&dyn Builtin] = &[
    &example::Example,
    // Only when mfleet's tests build the binary.
    #[cfg(feature = "test-fixtures")]
    &test_secrets::TestSecrets,
];

/// A built-in connector, in its own module next to this one and listed in
/// `BUILTINS`.
///
/// Tools and results use the same rmcp types as MCP servers, so search,
/// access grants (`readOnlyHint`) and output treat both kinds alike.
#[async_trait]
pub trait Builtin: Sync {
    /// The value of `builtin:` in a connector file, such as `gmail`.
    fn name(&self) -> &'static str;

    /// Keys this connector reads from `connectors.builtin.<name>` in the
    /// secrets file. mfleet decrypts the file only when this is not empty.
    fn secret_keys(&self) -> &'static [&'static str] {
        &[]
    }

    async fn list_tools(&self, context: &Context) -> Result<Vec<Tool>>;

    /// An `Err` is a failure of the connector itself (exit 4). A tool that ran
    /// and failed returns `CallToolResult::error` instead (exit 1).
    async fn call_tool(
        &self,
        context: &Context,
        tool: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResult>;
}

// `Connector` derives Debug, so its built-in connector prints as its name.
impl fmt::Debug for dyn Builtin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a built-in connector gets from mfleet for one command.
pub struct Context {
    secrets: BTreeMap<String, String>,
    state_dir: Option<PathBuf>,
}

impl Context {
    pub(crate) fn new(
        name: &str,
        secrets: BTreeMap<String, String>,
        state_dir: Option<&Path>,
    ) -> Self {
        Self {
            secrets,
            state_dir: state_dir.map(|dir| dir.join("builtin").join(name)),
        }
    }

    /// A secret declared in `secret_keys`. Declared keys are always present:
    /// a missing one stops the command before the connector runs.
    pub fn secret(&self, key: &str) -> Option<&str> {
        self.secrets.get(key).map(String::as_str)
    }

    /// `<state dir>/builtin/<name>/`, for durable state on this host such as
    /// OAuth tokens. mfleet does not create it. Encrypt credentials stored
    /// there with `mfleet_secrets::EncryptedFile`.
    pub fn state_dir(&self) -> Result<&Path> {
        self.state_dir
            .as_deref()
            .context("could not resolve the state directory; set MFLEET_STATE_DIR")
    }
}

/// A built-in connector named in a connector file.
#[derive(Debug)]
pub struct BuiltinConnector {
    pub connector: &'static dyn Builtin,
}

/// A built-in connector with its secrets read. It holds secret values, so it
/// deliberately has no `Debug` and must not be printed.
pub struct BuiltinEndpoint {
    pub config: BuiltinConnector,
    pub(crate) values: BTreeMap<String, String>,
    pub(crate) secrets: Vec<String>,
}

impl BuiltinConnector {
    /// Reads each declared key at `connectors.builtin.<name>.<key>`, and no
    /// other secret.
    pub(crate) fn resolve(
        self,
        mut secret: impl FnMut(&str) -> Result<String>,
    ) -> Result<BuiltinEndpoint> {
        let name = self.connector.name();
        let keys = self.connector.secret_keys();
        let mut values = BTreeMap::new();
        for key in keys {
            let value = secret(&format!("connectors.builtin.{name}.{key}")).with_context(|| {
                format!(
                    "built-in connector {name:?} needs {} under connectors.builtin.{name} \
                     in the secrets file",
                    keys.join(", ")
                )
            })?;
            values.insert((*key).to_owned(), value);
        }
        let secrets = values.values().cloned().collect();
        Ok(BuiltinEndpoint {
            config: self,
            values,
            secrets,
        })
    }
}

/// The names in a registry, for error messages.
pub(crate) fn names(builtins: &[&dyn Builtin]) -> String {
    if builtins.is_empty() {
        return "none".into();
    }
    let mut names: Vec<_> = builtins.iter().map(|builtin| builtin.name()).collect();
    names.sort_unstable();
    names.join(", ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mcp::ContentBlock;

    /// Needs one secret and quotes it back in its tool list and its result.
    pub(crate) struct Probe;

    #[async_trait]
    impl Builtin for Probe {
        fn name(&self) -> &'static str {
            "probe"
        }

        fn secret_keys(&self) -> &'static [&'static str] {
            &["token"]
        }

        async fn list_tools(&self, context: &Context) -> Result<Vec<Tool>> {
            let token = context.secret("token").unwrap_or("unset");
            Ok(vec![Tool::new(
                "reveal",
                format!("Knows {token}."),
                schema(),
            )])
        }

        async fn call_tool(
            &self,
            context: &Context,
            _: &str,
            _: JsonObject,
        ) -> Result<CallToolResult> {
            let text = format!("token is {}", context.secret("token").unwrap_or("unset"));
            Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
        }
    }

    /// Needs no secrets, has one tool, and fails every call.
    pub(crate) struct Plain;

    #[async_trait]
    impl Builtin for Plain {
        fn name(&self) -> &'static str {
            "plain"
        }

        async fn list_tools(&self, _: &Context) -> Result<Vec<Tool>> {
            Ok(vec![Tool::new("noop", "Does nothing.", schema())])
        }

        async fn call_tool(&self, _: &Context, _: &str, _: JsonObject) -> Result<CallToolResult> {
            anyhow::bail!("plain has no tools")
        }
    }

    /// Takes 60 seconds to list its tools, longer than discovery allows, and
    /// its one tool never answers.
    pub(crate) struct Hangs;

    #[async_trait]
    impl Builtin for Hangs {
        fn name(&self) -> &'static str {
            "hangs"
        }

        async fn list_tools(&self, _: &Context) -> Result<Vec<Tool>> {
            // Slower than discovery, faster than a tool call, so a call gets
            // past the name check and then waits on the tool.
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(vec![Tool::new("slow", "Never answers.", schema())])
        }

        async fn call_tool(&self, _: &Context, _: &str, _: JsonObject) -> Result<CallToolResult> {
            std::future::pending().await
        }
    }

    /// Cannot list its tools.
    pub(crate) struct Broken;

    #[async_trait]
    impl Builtin for Broken {
        fn name(&self) -> &'static str {
            "broken"
        }

        async fn list_tools(&self, _: &Context) -> Result<Vec<Tool>> {
            anyhow::bail!("the tool list is broken")
        }

        async fn call_tool(&self, _: &Context, _: &str, _: JsonObject) -> Result<CallToolResult> {
            unreachable!("mfleet checks the tool name first")
        }
    }

    fn schema() -> JsonObject {
        JsonObject::from_iter([("type".to_owned(), "object".into())])
    }

    #[test]
    fn resolve_reads_only_the_connectors_own_namespace() {
        let mut keys = Vec::new();
        let endpoint = BuiltinConnector { connector: &Probe }
            .resolve(|key| {
                keys.push(key.to_owned());
                Ok("t0ken".into())
            })
            .unwrap();
        assert_eq!(keys, ["connectors.builtin.probe.token"]);
        assert_eq!(endpoint.values["token"], "t0ken");
        assert_eq!(endpoint.secrets, ["t0ken"]);

        let endpoint = BuiltinConnector { connector: &Plain }
            .resolve(|_| unreachable!("plain declares no secrets"))
            .unwrap();
        assert!(endpoint.values.is_empty() && endpoint.secrets.is_empty());
    }

    #[test]
    fn resolve_passes_secret_errors_through() {
        let error = BuiltinConnector { connector: &Probe }
            .resolve(|key| anyhow::bail!("secret {key:?} not found"))
            .err()
            .unwrap();
        assert_eq!(
            format!("{error:#}"),
            "built-in connector \"probe\" needs token under connectors.builtin.probe in the \
             secrets file: secret \"connectors.builtin.probe.token\" not found"
        );
    }

    #[test]
    fn context_gives_declared_secrets_and_a_state_directory_per_connector() {
        let secrets = BTreeMap::from([("token".to_owned(), "t".to_owned())]);
        let context = Context::new("probe", secrets, Some(Path::new("/state")));
        assert_eq!(context.secret("token"), Some("t"));
        assert_eq!(context.secret("other"), None);
        assert_eq!(
            context.state_dir().unwrap(),
            Path::new("/state/builtin/probe")
        );
        let context = Context::new("probe", BTreeMap::new(), None);
        assert!(
            context
                .state_dir()
                .unwrap_err()
                .to_string()
                .contains("MFLEET_STATE_DIR")
        );
    }

    #[test]
    fn names_are_sorted_or_none() {
        assert_eq!(names(&[&Probe, &Plain]), "plain, probe");
        assert_eq!(names(&[]), "none");
        assert_eq!(format!("{:?}", &Probe as &dyn Builtin), "probe");
    }
}
