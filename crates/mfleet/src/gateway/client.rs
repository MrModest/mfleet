//! Runs connector operations on the gateway named in `config.yml`.

use std::{
    num::NonZeroU16,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, ensure};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use mfleet_connectors::{
    Connector, ConnectorMetadata, Transport,
    cache::ToolCache,
    mcp::{CallToolResult, JsonObject, Redactor, Tool, request_cause},
    template::Template,
};
use mfleet_secrets::Secrets;

use super::{CallRequest, FinishLogin, LoginStarted, MAX_REQUEST_BYTES, StartLogin};
use crate::{
    cmd::{CliResult, Failure, ResultExt},
    operations::{Details, Fault, FaultKind, secret_failure},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The gateway allows 15 seconds to connect to a server and 15 to list its
/// tools, plus the time to decrypt secrets and refresh a login.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The gateway allows a tool 120 seconds, plus the same overhead. A login
/// takes several requests of up to 30 seconds each.
const CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// Everything except RFC 3986 unreserved characters gets percent-encoded.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A connector that runs on the gateway.
pub(crate) struct Remote {
    /// The connector's name on this host.
    pub(crate) name: String,
    /// The connector file on this host.
    pub(crate) path: PathBuf,
    /// The connector's name on the gateway.
    pub(crate) connector: String,
    /// The gateway's URL without a trailing slash.
    pub(crate) host: String,
    http: reqwest::Client,
    authorization: HeaderValue,
    access_token: Option<String>,
    /// The gateway redacts its own secrets. This covers the ones sent to it.
    redactor: Redactor,
    cache: Option<ToolCache>,
}

impl Remote {
    /// Reads the gateway's address and token without contacting it.
    pub(crate) fn open(
        config_dir: &Path,
        secrets: &Secrets,
        name: &str,
        connector: Connector,
        access_token: Option<String>,
    ) -> CliResult<Self> {
        let file = config_dir.join(mfleet_config::FILE_NAME);
        let Transport::Gateway(gateway) = connector.transport else {
            return Err((
                Failure::Config,
                anyhow!("{} does not have type: gateway", connector.path.display()),
            ));
        };
        let settings = mfleet_config::load(config_dir)
            .code(Failure::Config)?
            .gateway
            .with_context(|| {
                format!(
                    "connector {name:?} runs on a gateway, but {} has no `gateway` section",
                    file.display()
                )
            })
            .code(Failure::Config)?;
        let host = parse_host(&settings.host)
            .with_context(|| format!("invalid gateway.host in {}", file.display()))
            .code(Failure::Config)?;
        // The value may be the token itself, so no error quotes it.
        let key = Template::parse(&settings.token)
            .ok()
            .and_then(|token| token.as_secret().map(str::to_owned))
            .with_context(|| {
                format!(
                    "gateway.token in {} must be exactly one ${{secret:...}} reference, not a literal value",
                    file.display()
                )
            })
            .code(Failure::Config)?;
        let token = secrets
            .get(&key)
            .map_err(|error| secret_failure(secrets, error))?;
        let mut authorization = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| anyhow!("secret {key:?} is not a valid gateway token"))
            .code(Failure::Config)?;
        authorization.set_sensitive(true);

        let mut http = reqwest::Client::builder()
            // A redirect would take the token to another address.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT);
        if host.scheme() == "http" {
            // A proxy would see the token of a request that is not encrypted.
            http = http.no_proxy();
        }
        let http = http
            .build()
            .context("could not set up the gateway client")
            .code(Failure::Operation)?;
        let host = host.as_str().trim_end_matches('/').to_owned();
        let cache = mfleet_config::cache_dir()
            .map(|dir| ToolCache::for_gateway(&dir, name, &host, &gateway.connector));
        let secrets: Vec<_> = [Some(token), access_token.clone()]
            .into_iter()
            .flatten()
            .collect();
        Ok(Self {
            name: name.to_owned(),
            path: connector.path,
            connector: gateway.connector,
            host,
            http,
            authorization,
            access_token,
            redactor: Redactor::new(&secrets),
            cache,
        })
    }

    pub(crate) async fn details(&self) -> CliResult<Details> {
        self.send(Method::GET, "", None, READ_TIMEOUT).await
    }

    pub(crate) async fn metadata(&self) -> CliResult<ConnectorMetadata> {
        self.send(Method::GET, "/metadata", None, READ_TIMEOUT)
            .await
    }

    /// The tools, from the cache if it is under a day old, and then with its age.
    pub(crate) async fn tools(&self, refresh: bool) -> CliResult<(Vec<Tool>, Option<Duration>)> {
        if !refresh
            && let Some(cached) = self
                .cache
                .as_ref()
                .and_then(|cache| cache.read_full(SystemTime::now()))
            && cached.is_fresh()
        {
            let tools = self.redactor.scrub(cached.tools).code(Failure::Operation)?;
            return Ok((tools, Some(cached.age)));
        }
        let tools = self.fetch_tools().await?;
        if let Err(error) = self.store(&tools) {
            eprintln!("warning: connector {:?}: {error:#}", self.name);
        }
        Ok((tools, None))
    }

    pub(crate) async fn fetch_tools(&self) -> CliResult<Vec<Tool>> {
        self.send(Method::GET, "/tools", None, READ_TIMEOUT).await
    }

    pub(crate) fn store(&self, tools: &[Tool]) -> Result<()> {
        self.cache()?.write_full(tools, SystemTime::now())
    }

    pub(crate) fn cache(&self) -> Result<&ToolCache> {
        self.cache
            .as_ref()
            .context("could not resolve the cache directory")
    }

    pub(crate) async fn call(
        &self,
        tool: String,
        arguments: JsonObject,
    ) -> CliResult<CallToolResult> {
        let body = serde_json::to_vec(&CallRequest {
            tool,
            arguments,
            access_token: self.access_token.clone(),
        })
        .code(Failure::Operation)?;
        if body.len() > MAX_REQUEST_BYTES {
            return Err((
                Failure::Usage,
                anyhow!(
                    "the payload is too large for the gateway, which takes up to {} MiB",
                    MAX_REQUEST_BYTES / 1024 / 1024
                ),
            ));
        }
        self.send(Method::POST, "/call", Some(body), CALL_TIMEOUT)
            .await
    }

    pub(crate) async fn start_login(&self, port: u16) -> CliResult<LoginStarted> {
        let port = NonZeroU16::new(port)
            .context("could not find a port for the login redirect")
            .code(Failure::Operation)?;
        let body = serde_json::to_vec(&StartLogin { port }).code(Failure::Operation)?;
        self.send(Method::POST, "/login", Some(body), CALL_TIMEOUT)
            .await
    }

    pub(crate) async fn finish_login(&self, id: String, redirect: String) -> CliResult<()> {
        let body = serde_json::to_vec(&FinishLogin { id, redirect }).code(Failure::Operation)?;
        self.send(Method::POST, "/login/finish", Some(body), CALL_TIMEOUT)
            .await
    }

    /// Returns whether the gateway had tokens to delete.
    pub(crate) async fn logout(&self) -> CliResult<bool> {
        self.send(Method::POST, "/logout", None, READ_TIMEOUT).await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> CliResult<T> {
        let host = &self.host;
        let connector = utf8_percent_encode(&self.connector, PATH_SEGMENT);
        let mut request = self
            .http
            .request(method, format!("{host}/v1/connectors/{connector}{route}"))
            .header(AUTHORIZATION, self.authorization.clone())
            .timeout(timeout);
        if let Some(body) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        // A failed call may have done its work, such as sending an email.
        let may_have_run = match route {
            "/call" => "\n  The tool may have run. Check before you call it again.",
            "/login/finish" => {
                "\n  The login may have succeeded. Check with `mfleet connector show` before you log in again."
            }
            "/logout" => {
                "\n  The tokens may have been deleted. Run the command again to make sure."
            }
            _ => "",
        };
        let unreachable = |error: reqwest::Error| {
            let error = if may_have_run.is_empty() || error.is_connect() {
                anyhow!(
                    "could not reach the gateway {host}: {}",
                    request_cause(&error)
                )
            } else if error.is_timeout() {
                anyhow!("the gateway {host} did not answer in time{may_have_run}")
            } else {
                anyhow!(
                    "lost the connection to the gateway {host}: {}{may_have_run}",
                    request_cause(&error)
                )
            };
            (Failure::Connection, error)
        };
        let response = request.send().await.map_err(unreachable)?;
        let status = response.status();
        let body = response.bytes().await.map_err(unreachable)?;
        if status == StatusCode::UNAUTHORIZED {
            return Err((
                Failure::Config,
                anyhow!(
                    "the gateway {host} rejected this client (HTTP 401)\n  Check: gateway.token in config.yml on this host, and this client's token_hash, expires_at and allowed_ips in clients.yml on the gateway host"
                ),
            ));
        }
        // A proxy in front of the gateway may answer with anything.
        let mut body: Option<Value> = serde_json::from_slice(&body).ok();
        if let Some(body) = &mut body {
            self.redactor.redact_json(body);
        }
        if status == StatusCode::OK {
            return body
                .and_then(|body| serde_json::from_value(body).ok())
                .with_context(|| {
                    format!("{host} did not answer like an mfleet gateway{may_have_run}")
                })
                .code(Failure::Connection);
        }
        // The gateway sends every fault as a 422. JSON with another status is a
        // proxy's, and any `kind` in it means something else.
        let fault: Option<Fault> = body
            .filter(|_| status == StatusCode::UNPROCESSABLE_ENTITY)
            .and_then(|body| serde_json::from_value(body).ok());
        Err(match fault {
            Some(mut fault) => {
                if fault.kind == FaultKind::ConnectorNotFound {
                    fault.message = format!(
                        "the gateway {host} has no connector {:?}\n  Check: `connector` in {}",
                        self.connector,
                        self.path.display()
                    );
                }
                (fault.failure(), fault.into())
            }
            None => {
                // A proxy answers 5xx when it gives up on the gateway.
                let advice = if status.is_server_error() {
                    may_have_run
                } else {
                    ""
                };
                (
                    Failure::Connection,
                    anyhow!(
                        "the gateway {host} answered HTTP {}{advice}",
                        status.as_u16()
                    ),
                )
            }
        })
    }
}

/// Errors never quote the value, which may hold a password.
fn parse_host(host: &str) -> Result<Url> {
    let url = Url::parse(host).context("not a URL")?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "it must not contain a username, password, query or fragment"
    );
    ensure!(
        mfleet_connectors::is_secure_url(&url),
        "it must use HTTPS (plain HTTP only to localhost)"
    );
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_must_be_a_bare_secure_url() {
        for host in [
            "https://mfleet.example.com",
            "https://example.com/mfleet/",
            "http://127.0.0.1:8437",
            "http://localhost:8437",
        ] {
            assert!(parse_host(host).is_ok(), "{host}");
        }
        for (host, expected) in [
            ("mfleet.example.com", "not a URL"),
            ("http://mfleet.example.com", "HTTPS"),
            ("http://192.0.2.1", "HTTPS"),
            ("ftp://127.0.0.1", "HTTPS"),
            ("https://hunter2@example.com", "must not contain"),
            ("https://u:hunter2@example.com", "must not contain"),
            ("https://example.com?t=hunter2", "must not contain"),
            ("https://example.com#hunter2", "must not contain"),
        ] {
            let error = format!("{:#}", parse_host(host).unwrap_err());
            assert!(error.contains(expected), "{host}: {error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }
}
