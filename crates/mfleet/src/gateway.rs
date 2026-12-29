//! The mfleet gateway: one host runs connectors, with their secrets and
//! logins, for other hosts. See `docs/adr/0003-gateway.md`.

pub(crate) mod client;
pub(crate) mod clients;
pub(crate) mod server;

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
