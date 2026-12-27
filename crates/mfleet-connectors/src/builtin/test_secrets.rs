//! A built-in connector for the integration tests of the secrets path. It
//! exists only with the `test-fixtures` feature, which mfleet's
//! dev-dependencies enable. Its one tool quotes its secret and its state
//! directory back, so the tests can check that mfleet redacts the secret and
//! passes the right directory.

use crate::{
    builtin::{Builtin, Context, async_trait},
    mcp::{CallToolResult, ContentBlock, JsonObject, Tool},
};
use anyhow::Result;

/// Registered as `builtin: test-secrets`.
pub struct TestSecrets;

#[async_trait]
impl Builtin for TestSecrets {
    fn name(&self) -> &'static str {
        "test-secrets"
    }

    fn secret_keys(&self) -> &'static [&'static str] {
        &["token"]
    }

    async fn list_tools(&self, _: &Context) -> Result<Vec<Tool>> {
        let schema = JsonObject::from_iter([("type".to_owned(), "object".into())]);
        Ok(vec![Tool::new(
            "reveal",
            "Quote the secret token back.",
            schema,
        )])
    }

    async fn call_tool(&self, context: &Context, _: &str, _: JsonObject) -> Result<CallToolResult> {
        let token = context.secret("token").unwrap_or_default();
        let state = context.state_dir()?.display();
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "token is {token}\nstate in {state}"
        ))]))
    }
}
