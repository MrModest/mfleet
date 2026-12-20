use std::time::Duration;

use anyhow::{Context, Result};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::{ClientInitializeError, RunningService},
    transport::{
        StreamableHttpClientTransport,
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
    },
};
use tokio::time::timeout;

use crate::Endpoint;

pub use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

pub struct McpClient {
    service: RunningService<RoleClient, ()>,
}

impl McpClient {
    /// Connects to the endpoint. Errors do not name the URL, since it may hold
    /// a secret; the caller adds the URL as written in the connector file.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        let config = StreamableHttpClientTransportConfig::with_uri(endpoint.url.as_str())
            .custom_headers(endpoint.headers.clone());
        let transport = StreamableHttpClientTransport::from_config(config);
        let service = match timeout(DISCOVERY_TIMEOUT, ().serve(transport))
            .await
            .context("timed out")?
        {
            Ok(service) => service,
            Err(error) => {
                return Err(match rejected_status(&error) {
                    // The transport error only repeats the status with rmcp type names.
                    Some(status) => anyhow::anyhow!(
                        "the server rejected the credentials (HTTP {status}); \
                         the token may be wrong or expired"
                    ),
                    None => error.into(),
                });
            }
        };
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

/// Returns 401 or 403 when the server refused the request's credentials.
fn rejected_status(error: &ClientInitializeError) -> Option<u16> {
    let ClientInitializeError::TransportError { error, .. } = error else {
        return None;
    };
    match error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()?
    {
        StreamableHttpError::AuthRequired(_) => Some(401),
        StreamableHttpError::InsufficientScope(_) => Some(403),
        // Without a WWW-Authenticate challenge, rmcp keeps only the status line.
        StreamableHttpError::UnexpectedServerResponse(message)
            if message.starts_with("HTTP 401 ") =>
        {
            Some(401)
        }
        StreamableHttpError::UnexpectedServerResponse(message)
            if message.starts_with("HTTP 403 ") =>
        {
            Some(403)
        }
        _ => None,
    }
}
