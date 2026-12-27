//! A harmless built-in connector that shows the shape of one: `echo` returns
//! its text, and the read-only `now` returns the current Unix time.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    builtin::{Builtin, Context, async_trait},
    mcp::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations},
};
use anyhow::{Result, bail};
use serde_json::{Value, json};

/// Registered as `builtin: example`.
pub struct Example;

#[async_trait]
impl Builtin for Example {
    fn name(&self) -> &'static str {
        "example"
    }

    async fn list_tools(&self, _: &Context) -> Result<Vec<Tool>> {
        let echo = json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        });
        let now = json!({"type": "object", "properties": {}});
        Ok(vec![
            Tool::new("echo", "Return the given text.", object(echo)),
            Tool::new(
                "now",
                "Return the current Unix time in seconds.",
                object(now),
            )
            .with_annotations(ToolAnnotations::new().read_only(true)),
        ])
    }

    async fn call_tool(
        &self,
        _: &Context,
        tool: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResult> {
        let text = match tool {
            "echo" => match arguments.get("text") {
                Some(Value::String(text)) => text.clone(),
                _ => {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "echo needs a string argument \"text\"",
                    )]));
                }
            },
            "now" => SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_secs()
                .to_string(),
            // mfleet checks the name against list_tools before calling.
            _ => bail!("unknown tool {tool:?}"),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

fn object(value: Value) -> JsonObject {
    let Value::Object(object) = value else {
        unreachable!("schemas are JSON objects");
    };
    object
}
