use std::time::Duration;

use anyhow::{Context, Result};
use rmcp::{
    RoleClient, ServiceExt, model::CallToolRequestParams, service::RunningService,
    transport::StreamableHttpClientTransport,
};
use tokio::time::timeout;
use url::Url;

pub use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

pub struct McpClient {
    service: RunningService<RoleClient, ()>,
}

impl McpClient {
    pub async fn connect(url: &Url) -> Result<Self> {
        let transport = StreamableHttpClientTransport::from_uri(url.as_str());
        let service = timeout(DISCOVERY_TIMEOUT, ().serve(transport))
            .await
            .with_context(|| format!("timed out connecting to {url}"))?
            .with_context(|| format!("could not connect to {url}"))?;
        Ok(Self { service })
    }

    pub async fn list_tools(&self) -> Result<Vec<Tool>> {
        // A server can be reachable without advertising tools.
        if self
            .service
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_none())
        {
            return Ok(Vec::new());
        }
        timeout(DISCOVERY_TIMEOUT, self.service.list_all_tools())
            .await
            .context("timed out listing MCP tools")?
            .context("could not list MCP tools")
    }

    pub async fn call_tool(&self, name: String, args: JsonObject) -> Result<CallToolResult> {
        let request = CallToolRequestParams::new(name).with_arguments(args);
        timeout(TOOL_TIMEOUT, self.service.peer().call_tool(request))
            .await
            .context("timed out waiting for the MCP tool")?
            .context("MCP tool request failed")
    }

    pub async fn close(mut self) {
        // Give the SDK time to close the HTTP session before the runtime exits.
        let _ = self
            .service
            .close_with_timeout(Duration::from_secs(2))
            .await;
    }
}
