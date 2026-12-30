//! The mfleet gateway: one host runs connectors, with their secrets and
//! logins, for other hosts. See `docs/adr/0003-gateway.md`.

mod access;
pub(crate) mod client;
pub(crate) mod clients;
pub(crate) mod server;

use chrono::{DateTime, Utc};
use mfleet_connectors::mcp::JsonObject;
use serde::{Deserialize, Serialize};

/// The largest request body the gateway reads. Tool arguments can carry a
/// base64 file, such as a mail attachment.
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// The body of `POST /v1/connectors/<name>/call`. It holds a credential, so
/// there is no `Debug`.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CallRequest {
    tool: String,
    arguments: JsonObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access_token: Option<String>,
}

/// The answer to `POST /v1/connectors/<name>/access`: the owner is being asked.
#[derive(Deserialize, Serialize)]
pub(crate) struct AccessStarted {
    /// Names the request in `POST /v1/connectors/<name>/access/<id>`.
    pub(crate) id: String,
    /// How long the owner has to answer.
    pub(crate) timeout_seconds: u64,
    /// Lines for the user about tools the filters left out.
    pub(crate) warnings: String,
}

/// The answer to `POST /v1/connectors/<name>/access/<id>`. A refusal is a
/// fault. It can hold a credential, so there is no `Debug`.
#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum AccessAnswer {
    Pending,
    Granted {
        access_token: String,
        expires_at: DateTime<Utc>,
        tools: Vec<String>,
    },
}
