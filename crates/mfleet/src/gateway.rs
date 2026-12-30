//! The mfleet gateway: one host runs connectors, with their secrets and
//! logins, for other hosts. See `docs/adr/0003-gateway.md`.

pub(crate) mod client;
pub(crate) mod clients;
mod logins;
pub(crate) mod server;

use std::num::NonZeroU16;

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

/// The body of `POST /v1/connectors/<name>/login`. The gateway builds the
/// redirect address from the port, so a client cannot pick another host.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StartLogin {
    port: NonZeroU16,
}

/// The answer to `StartLogin`.
#[derive(Deserialize, Serialize)]
pub(crate) struct LoginStarted {
    /// Names the login in `FinishLogin`.
    pub(crate) id: String,
    /// The authorization URL for the browser.
    pub(crate) url: String,
    /// The only authorization server the redirect may name.
    pub(crate) issuer: Option<String>,
}

/// The body of `POST /v1/connectors/<name>/login/finish`. The redirect holds
/// the authorization code, so there is no `Debug`.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FinishLogin {
    id: String,
    /// The address the browser ended up on.
    redirect: String,
}
