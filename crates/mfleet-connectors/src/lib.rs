pub mod access;
pub mod builtin;
pub mod cache;
pub mod mcp;
pub mod oauth;
mod stdio;
pub mod template;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use http::{HeaderName, HeaderValue, header};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use url::Url;

use builtin::{Builtin, BuiltinConnector, BuiltinEndpoint};
use template::Template;

/// A connector as written in its file. Values may hold unresolved references.
#[derive(Debug)]
pub struct Connector {
    pub path: PathBuf,
    pub transport: Transport,
    pub metadata: ConnectorMetadata,
    pub require_access_token: bool,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorMetadata {
    #[serde(
        default,
        deserialize_with = "metadata_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub source: Option<String>,
    #[serde(
        default,
        deserialize_with = "metadata_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub prerequisites: Option<String>,
}

#[derive(Debug)]
pub enum Transport {
    Http(HttpConnector),
    Stdio(StdioConnector),
    Builtin(BuiltinConnector),
    Gateway(GatewayConnector),
}

/// A connector that runs on the mfleet gateway named in `config.yml`.
#[derive(Debug)]
pub struct GatewayConnector {
    /// The connector's name on the gateway, which may differ from the local one.
    pub connector: String,
}

#[derive(Debug)]
pub struct HttpConnector {
    pub url: Template,
    pub headers: BTreeMap<String, Template>,
    /// Set when the server needs an OAuth login (`auth: oauth`).
    pub auth: Option<OAuth>,
}

#[derive(Debug)]
pub struct StdioConnector {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, Template>,
}

/// OAuth settings from the connector file. Without a client ID, mfleet
/// registers itself with the authorization server.
#[derive(Debug)]
pub struct OAuth {
    pub client_id: Option<String>,
    pub client_secret: Option<Template>,
    pub scopes: Option<Box<Vec<String>>>,
}

/// A pre-registered OAuth client with its secret resolved.
pub(crate) struct OAuthClient {
    pub(crate) client_id: Option<String>,
    pub(crate) client_secret: Option<String>,
}

/// A connector with its references resolved. It holds secret values, so it
/// deliberately has no `Debug` and must not be printed.
pub enum Endpoint {
    Http(HttpEndpoint),
    Stdio(StdioEndpoint),
    Builtin(BuiltinEndpoint),
}

impl Endpoint {
    /// Registers a secret for redaction only, without sending it to the server.
    pub fn redact_secret(&mut self, secret: String) {
        match self {
            Self::Http(endpoint) => endpoint.secrets.push(secret),
            Self::Stdio(endpoint) => endpoint.secrets.push(secret),
            Self::Builtin(endpoint) => endpoint.secrets.push(secret),
        }
    }
}

impl HttpEndpoint {
    /// The host and path of the URL as errors show them, with secrets redacted.
    pub fn redacted_host_and_path(&self) -> (String, String) {
        let redactor = mcp::Redactor::new(&self.secrets);
        let host = self.url.host_str().unwrap_or_default();
        (
            redactor.redact(host.to_owned()),
            redactor.redact(self.url.path().to_owned()),
        )
    }
}

pub struct StdioEndpoint {
    pub config: StdioConnector,
    pub cwd: PathBuf,
    env: BTreeMap<String, String>,
    secrets: Vec<String>,
}

pub struct HttpEndpoint {
    pub config: HttpConnector,
    pub url: Url,
    pub headers: HashMap<HeaderName, HeaderValue>,
    /// Every secret value as inserted, raw and URL-encoded, so McpClient can
    /// redact them. OAuth tokens join them once they are loaded.
    pub(crate) secrets: Vec<String>,
    pub(crate) oauth: Option<OAuthClient>,
}

/// Everything except RFC 3986 unreserved characters gets percent-encoded.
const URL_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

impl Connector {
    pub fn resolve(self, mut secret: impl FnMut(&str) -> Result<String>) -> Result<Endpoint> {
        match self.transport {
            Transport::Http(http) => http.resolve(&self.path, secret).map(Endpoint::Http),
            Transport::Stdio(stdio) => {
                let mut secrets = Vec::new();
                let mut env = BTreeMap::new();
                for (name, value) in &stdio.env {
                    let value = value.render(&mut |key| {
                        let value = secret(key)?;
                        secrets.push(value.clone());
                        Ok(value)
                    })?;
                    ensure!(
                        !value.contains('\0'),
                        "invalid value for environment variable {name:?} in {}",
                        self.path.display()
                    );
                    env.insert(name.clone(), value);
                }
                let cwd = stdio_working_directory(stdio.cwd.as_deref(), std::env::current_dir)?;
                Ok(Endpoint::Stdio(StdioEndpoint {
                    config: stdio,
                    cwd,
                    env,
                    secrets,
                }))
            }
            Transport::Builtin(builtin) => builtin.resolve(secret).map(Endpoint::Builtin),
            Transport::Gateway(_) => bail!(
                "{} has type: gateway, so it has no endpoint on this host",
                self.path.display()
            ),
        }
    }
}

fn stdio_working_directory(
    cwd: Option<&Path>,
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<PathBuf> {
    match cwd {
        Some(cwd) if cwd.is_absolute() => Ok(cwd.to_owned()),
        cwd => {
            let current =
                current_dir().context("could not resolve the current working directory")?;
            Ok(cwd.map_or_else(|| current.clone(), |cwd| current.join(cwd)))
        }
    }
}

impl HttpConnector {
    /// Resolves references, calling `secret` for each `${secret:...}` key.
    /// A secret in the URL is percent-encoded, so it is always data and never
    /// adds a `/`, `?`, `&` or `#` to the URL.
    /// Errors name the field, never the resolved value.
    fn resolve(
        self,
        path: &Path,
        mut secret: impl FnMut(&str) -> Result<String>,
    ) -> Result<HttpEndpoint> {
        let mut secrets = Vec::new();
        let url = self.url.render(&mut |key| {
            let value = secret(key)?;
            let encoded = utf8_percent_encode(&value, URL_VALUE).to_string();
            secrets.extend([value, encoded.clone()]);
            Ok(encoded)
        })?;
        // Dot segments written in the file itself are the user's choice.
        let checked = match self.url.as_literal() {
            Some(_) => Ok(()),
            None => check_no_dot_segment(&url),
        };
        let url = checked
            .and_then(|()| parse_url(&url))
            .with_context(|| format!("invalid resolved URL in {}", path.display()))?;
        collect_query_credentials(&url, &mut secrets);
        let mut headers = HashMap::new();
        for (name, value) in &self.headers {
            let value = value.render(&mut |key| {
                let value = secret(key)?;
                secrets.push(value.clone());
                Ok(value)
            })?;
            let mut value = HeaderValue::try_from(value).with_context(|| {
                format!("invalid value for header {name:?} in {}", path.display())
            })?;
            let name = HeaderName::try_from(name.as_str())?;
            if let Ok(text) = value.to_str() {
                let credential =
                    if name == header::AUTHORIZATION || name == header::PROXY_AUTHORIZATION {
                        Some(text.split_once(' ').map_or(text, |(_, value)| value.trim()))
                    } else if matches!(name.as_str(), "x-api-key" | "api-key" | "x-auth-token") {
                        Some(text)
                    } else {
                        None
                    };
                if let Some(credential) = credential
                    && !secrets.iter().any(|secret| secret == credential)
                {
                    secrets.push(credential.to_owned());
                }
            }
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let oauth = match &self.auth {
            Some(auth) => {
                let client_secret = match &auth.client_secret {
                    Some(template) => {
                        let value = template.render(&mut |key| secret(key))?;
                        secrets.push(value.clone());
                        Some(value)
                    }
                    None => None,
                };
                Some(OAuthClient {
                    client_id: auth.client_id.clone(),
                    client_secret,
                })
            }
            None => None,
        };
        Ok(HttpEndpoint {
            config: self,
            url,
            headers,
            secrets,
            oauth,
        })
    }
}

// Literal credentials also need redaction when a server echoes them or an
// HTTP error includes the request URL.
fn collect_query_credentials(url: &Url, secrets: &mut Vec<String>) {
    if let Some(query) = url.query() {
        for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            let name = percent_decode_str(name)
                .decode_utf8_lossy()
                .to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "token" | "access_token" | "api_key" | "apikey"
            ) {
                secrets.push(value.to_owned());
                let decoded = value.replace('+', " ");
                secrets.push(
                    percent_decode_str(&decoded)
                        .decode_utf8_lossy()
                        .into_owned(),
                );
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectorFile {
    #[serde(rename = "type")]
    kind: ConnectorType,
    #[serde(default, deserialize_with = "present")]
    url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    command: Option<String>,
    #[serde(default, deserialize_with = "present")]
    builtin: Option<String>,
    #[serde(default, deserialize_with = "present")]
    connector: Option<String>,
    // `Some(None)` is an explicit null, which a stdio or HTTP connector
    // treats as absent and a built-in connector rejects.
    #[serde(default, deserialize_with = "present")]
    args: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "present")]
    cwd: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    env: Option<Option<BTreeMap<String, String>>>,
    #[serde(default, deserialize_with = "present")]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "present")]
    auth: Option<Option<AuthFile>>,
    #[serde(default, deserialize_with = "present")]
    metadata: Option<ConnectorMetadata>,
    #[serde(default, deserialize_with = "present")]
    require_access_token: Option<bool>,
}

/// `auth: oauth`, or `auth: {oauth: {client_id: ..., client_secret: ...}}`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AuthFile {
    Kind(AuthKind),
    Client(OAuthTable),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AuthKind {
    Oauth,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthTable {
    oauth: OAuthFile,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthFile {
    client_id: String,
    client_secret: Option<String>,
    scopes: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ConnectorType {
    Mcp,
    Builtin,
    Gateway,
}

/// Whether `<name>.yml` is a file directly in the connectors directory, so a
/// name from a request cannot reach another directory.
fn is_connector_name(name: &str) -> bool {
    let filename = format!("{name}.yml");
    let mut components = Path::new(&filename).components();
    !name.is_empty()
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

/// Whether credentials may go to this URL: HTTPS, or plain HTTP to this host only.
pub fn is_secure_url(url: &Url) -> bool {
    oauth::is_secure(url)
}

/// Loads the named connector, returning None when it is absent.
pub fn load(config_dir: &Path, name: &str) -> Result<Option<Connector>> {
    if !is_connector_name(name) {
        return Ok(None);
    }
    let path = config_dir.join("connectors").join(format!("{name}.yml"));
    let data = match fs::read_to_string(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading connector {name:?} ({})", path.display()));
        }
    };
    parse(path, &data, builtin::BUILTINS).map(Some)
}

/// Lists and validates all configured connectors without contacting their servers.
/// Returns an error before yielding any names if a connector file cannot be loaded.
pub fn list(config_dir: &Path) -> Result<Vec<String>> {
    let directory = config_dir.join("connectors");
    let names = list_names(&directory)?;
    for name in &names {
        load(config_dir, name)?
            .with_context(|| format!("connector {name:?} not found in {}", directory.display()))?;
    }
    Ok(names)
}

/// Lists connector names from the connectors directory without opening any files.
pub fn list_names(directory: &Path) -> Result<Vec<String>> {
    let mut names = scan_names(directory)?
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    names.sort_unstable();
    Ok(names)
}

/// Reads connector names and retains problems with individual directory entries.
pub fn scan_names(directory: &Path) -> Result<Vec<Result<String>>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()));
        }
    };

    let mut names = Vec::new();
    for entry in entries {
        match entry_name(entry, directory) {
            Ok(Some(name)) => names.push(Ok(name)),
            Ok(None) => {}
            Err(error) => names.push(Err(error)),
        }
    }
    Ok(names)
}

fn entry_name(entry: io::Result<fs::DirEntry>, directory: &Path) -> Result<Option<String>> {
    let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
    let path = entry.path();
    if path.extension() != Some(OsStr::new("yml")) {
        return Ok(None);
    }
    if entry
        .file_type()
        .with_context(|| format!("reading {}", path.display()))?
        .is_dir()
    {
        return Ok(None);
    }
    let name = path
        .file_stem()
        .and_then(OsStr::to_str)
        .with_context(|| format!("connector filename is not valid UTF-8: {}", path.display()))?;
    Ok(Some(name.to_owned()))
}

// Keep presence distinct from omission even when the YAML value is null.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn metadata_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    struct Text;

    impl serde::de::Visitor<'_> for Text {
        type Value = String;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a string")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<String, E> {
            Ok(value.to_owned())
        }
    }

    deserializer.deserialize_any(Text).map(Some)
}

fn parse(path: PathBuf, data: &str, builtins: &[&'static dyn Builtin]) -> Result<Connector> {
    parse_file(&path, data, builtins)
        .with_context(|| format!("invalid connector file {}", path.display()))
}

fn parse_file(path: &Path, data: &str, builtins: &[&'static dyn Builtin]) -> Result<Connector> {
    // YAML snippets may include credentials on lines next to the error.
    let options = serde_saphyr::options! { with_snippet: false, emit_comments: false };
    let ConnectorFile {
        kind,
        url,
        command,
        builtin,
        connector,
        args,
        cwd,
        env,
        headers,
        auth,
        metadata,
        require_access_token,
    } = serde_saphyr::from_str_with_options(data, options)?;
    if let ConnectorType::Gateway = kind {
        let others = [
            ("url", url.is_some()),
            ("command", command.is_some()),
            ("builtin", builtin.is_some()),
            ("args", args.is_some()),
            ("cwd", cwd.is_some()),
            ("env", env.is_some()),
            ("headers", headers.is_some()),
            ("auth", auth.is_some()),
            ("metadata", metadata.is_some()),
            ("require_access_token", require_access_token.is_some()),
        ];
        if let Some((field, _)) = others.iter().find(|(_, set)| *set) {
            bail!("{field} cannot be used with type: gateway; set it on the gateway host");
        }
        let connector = connector.context("type: gateway needs `connector: <name>`")?;
        // `.` and `..` cannot be a URL path segment, not even percent-encoded.
        ensure!(
            is_connector_name(&connector) && !matches!(connector.as_str(), "." | ".."),
            "invalid connector name {connector:?}"
        );
        return Ok(Connector {
            path: path.to_owned(),
            transport: Transport::Gateway(GatewayConnector { connector }),
            metadata: ConnectorMetadata::default(),
            require_access_token: false,
        });
    }
    ensure!(connector.is_none(), "connector requires type: gateway");
    let require_access_token = require_access_token.unwrap_or_default();
    let ConnectorMetadata {
        source,
        prerequisites,
    } = metadata.unwrap_or_default();
    let source = source
        .map(|value| {
            ensure!(
                !value.contains(['\n', '\r']),
                "metadata.source must be a single line"
            );
            process_literal(value, "metadata.source", true)
        })
        .transpose()?;
    let prerequisites = prerequisites
        .map(|value| process_literal(value, "metadata.prerequisites", true))
        .transpose()?;
    if let ConnectorType::Builtin = kind {
        let mcp_only = [
            ("url", url.is_some()),
            ("command", command.is_some()),
            ("args", args.is_some()),
            ("cwd", cwd.is_some()),
            ("env", env.is_some()),
            ("headers", headers.is_some()),
            ("auth", auth.is_some()),
        ];
        if let Some((field, _)) = mcp_only.iter().find(|(_, set)| *set) {
            bail!("{field} cannot be used with type: builtin");
        }
        let name = builtin.context("type: builtin needs `builtin: <name>`")?;
        let connector = builtins
            .iter()
            .find(|connector| connector.name() == name)
            .with_context(|| {
                format!(
                    "unknown built-in connector {name:?}; available: {}",
                    builtin::names(builtins)
                )
            })?;
        return Ok(Connector {
            path: path.to_owned(),
            transport: Transport::Builtin(BuiltinConnector {
                connector: *connector,
            }),
            metadata: ConnectorMetadata {
                source,
                prerequisites,
            },
            require_access_token,
        });
    }
    ensure!(builtin.is_none(), "builtin requires type: builtin");
    let (args, cwd, env) = (args.flatten(), cwd.flatten(), env.flatten());
    let transport = match (url, command) {
        (Some(url), None) => {
            ensure!(
                args.is_none() && cwd.is_none() && env.is_none(),
                "args, cwd, and env require a stdio connector"
            );
            parse_http(&url, headers.unwrap_or_default(), auth.flatten()).map(Transport::Http)
        }
        (None, Some(command)) => {
            ensure!(
                headers.is_none() && auth.is_none(),
                "headers and auth require an HTTP connector"
            );
            let command = process_literal(command, "command", false)?;
            ensure!(!command.is_empty(), "command must not be empty");
            let args = args
                .unwrap_or_default()
                .into_iter()
                .map(|arg| process_literal(arg, "args", false))
                .collect::<Result<_>>()?;
            let cwd = cwd
                .map(|cwd| -> Result<_> {
                    let cwd = process_literal(cwd, "cwd", false)?;
                    ensure!(!cwd.is_empty(), "cwd must not be empty");
                    Ok(PathBuf::from(cwd))
                })
                .transpose()?;
            let mut templates = BTreeMap::new();
            for (name, value) in env.unwrap_or_default() {
                ensure!(
                    !name.is_empty() && !name.contains(['=', '\0']) && !name.contains("${"),
                    "invalid environment variable name {name:?}"
                );
                let value = Template::parse(&value)
                    .with_context(|| format!("invalid value for environment variable {name:?}"))?;
                templates.insert(name, value);
            }
            Ok(Transport::Stdio(StdioConnector {
                command,
                args,
                cwd,
                env: templates,
            }))
        }
        _ => bail!("exactly one of url or command is required"),
    }?;
    Ok(Connector {
        path: path.to_owned(),
        transport,
        metadata: ConnectorMetadata {
            source,
            prerequisites,
        },
        require_access_token,
    })
}

fn process_literal(value: String, field: &str, dollar_escapes: bool) -> Result<String> {
    ensure!(
        !value.match_indices("${").any(|(index, _)| {
            // Metadata unescapes pairs of dollars. Stdio process settings pass them through.
            if dollar_escapes {
                let preceding = value[..index]
                    .bytes()
                    .rev()
                    .take_while(|&b| b == b'$')
                    .count();
                if preceding % 2 == 1 {
                    return false;
                }
            }
            let rest = &value[index + 2..];
            let reference = rest.split(['}', '{']).next().unwrap_or_default();
            reference.split_once(':').is_some_and(|(namespace, _)| {
                !namespace.is_empty() && namespace.chars().all(|c| !c.is_whitespace())
            })
        }),
        "{field} cannot contain references"
    );
    ensure!(!value.contains('\0'), "{field} cannot contain a NUL byte");
    if dollar_escapes {
        Ok(value.replace("$$", "$"))
    } else {
        Ok(value)
    }
}

fn parse_http(
    url: &str,
    headers: BTreeMap<String, String>,
    auth: Option<AuthFile>,
) -> Result<HttpConnector> {
    let url = Template::parse(url).context("invalid URL")?;
    // Without references the URL can be checked now, before any network use.
    if let Some(literal) = url.as_literal() {
        parse_url(&literal)?;
    } else {
        ensure!(
            url.literal_prefix().contains("://"),
            "the URL must start with a literal scheme, such as https://, before any reference"
        );
    }
    let mut names = HashSet::new();
    let mut templates = BTreeMap::new();
    for (name, value) in headers {
        let header = HeaderName::try_from(name.as_str())
            .with_context(|| format!("invalid header name {name:?}"))?;
        ensure!(
            !RESERVED_HEADERS.contains(&header.as_str()),
            "header {name:?} is set by mfleet and cannot be configured"
        );
        // Header names ignore case, so `Authorization` and `authorization` clash.
        ensure!(names.insert(header), "header {name:?} is set twice");
        let value = Template::parse(&value)
            .with_context(|| format!("invalid value for header {name:?}"))?;
        templates.insert(name, value);
    }
    let auth = match auth {
        None => None,
        Some(AuthFile::Kind(AuthKind::Oauth)) => Some(OAuth {
            client_id: None,
            client_secret: None,
            scopes: None,
        }),
        Some(AuthFile::Client(OAuthTable { oauth })) => Some(OAuth {
            client_id: Some(oauth.client_id),
            client_secret: oauth
                .client_secret
                .map(|value| Template::parse(&value).context("invalid client_secret"))
                .transpose()?,
            scopes: oauth
                .scopes
                .map(|scopes| {
                    ensure!(!scopes.is_empty(), "oauth scopes must not be empty");
                    scopes
                        .into_iter()
                        .map(|scope| {
                            ensure!(
                                !scope.is_empty(),
                                "oauth scopes must not contain empty strings"
                            );
                            process_literal(scope, "oauth scopes", false)
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?
                .map(Box::new),
        }),
    };
    if auth.is_some() {
        ensure!(
            !names.contains(&http::header::AUTHORIZATION),
            "auth and an Authorization header cannot be used together"
        );
        // The URL is the OAuth resource: it is printed in the login URL and
        // sent to the authorization server, so it must not hold a secret.
        let literal = url
            .as_literal()
            .context("an OAuth connector's URL cannot contain references")?;
        ensure!(
            oauth::is_secure(&parse_url(&literal)?),
            "an OAuth connector needs an HTTPS URL (plain HTTP only to localhost)"
        );
    }
    Ok(HttpConnector {
        url,
        headers: templates,
        auth,
    })
}

/// Headers that rmcp or reqwest set themselves, in lowercase.
const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "content-type",
    "last-event-id",
    "mcp-protocol-version",
    "mcp-session-id",
];

/// URL parsing drops `.` and `..` path segments, and `..` also drops the
/// segment before it, so a secret forming one would change the path.
fn check_no_dot_segment(url: &str) -> Result<()> {
    let Some((_, rest)) = url.split_once("://") else {
        return Ok(());
    };
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    // The first piece is the host. Parsing treats `\` like `/` in HTTP URLs.
    let dot_segment = path.split(['/', '\\']).skip(1).any(|segment| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            "." | ".." | "%2e" | ".%2e" | "%2e." | "%2e%2e"
        )
    });
    ensure!(!dot_segment, "a path segment must not be . or ..");
    Ok(())
}

fn parse_url(url: &str) -> Result<Url> {
    let url = Url::parse(url).context("invalid MCP URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "MCP URL must use HTTP or HTTPS"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "MCP URL must not contain credentials"
    );
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses without built-in connectors; see `parses_builtin_connectors`.
    fn parse(path: PathBuf, data: &str) -> Result<Connector> {
        super::parse(path, data, &[])
    }

    const FILE: &str = "deepwiki.yml";
    const VALID: &str = "type: mcp\nurl: https://mcp.deepwiki.com/mcp\n";

    fn http(connector: &Connector) -> &HttpConnector {
        let Transport::Http(http) = &connector.transport else {
            panic!("expected an HTTP connector");
        };
        http
    }

    fn resolve_http(
        connector: Connector,
        secret: impl FnMut(&str) -> Result<String>,
    ) -> Result<HttpEndpoint> {
        let Endpoint::Http(endpoint) = connector.resolve(secret)? else {
            panic!("expected an HTTP endpoint");
        };
        Ok(endpoint)
    }

    #[test]
    fn parses_mcp_connector() {
        let connector = parse(FILE.into(), VALID).unwrap();
        assert_eq!(connector.path, Path::new(FILE));
        assert_eq!(
            http(&connector).url.to_string(),
            "https://mcp.deepwiki.com/mcp"
        );
        assert!(http(&connector).headers.is_empty());
        assert!(connector.metadata.source.is_none());
        assert!(connector.metadata.prerequisites.is_none());
    }

    #[test]
    fn metadata_keeps_multiline_text_and_unescapes_dollars() {
        let http = parse(
            FILE.into(),
            &format!("{VALID}metadata:\n  source: https://example.com/$$repo\n"),
        )
        .unwrap();
        assert_eq!(
            http.metadata.source.as_deref(),
            Some("https://example.com/$repo")
        );
        assert!(http.metadata.prerequisites.is_none());

        let stdio = parse(FILE.into(),
            "type: mcp\ncommand: fixture\nmetadata:\n  prerequisites: |\n    Pay $$10\n    Write $${var:path} to ${HOME}\n",
        )
        .unwrap();
        assert!(stdio.metadata.source.is_none());
        assert_eq!(
            stdio.metadata.prerequisites.as_deref(),
            Some("Pay $10\nWrite ${var:path} to ${HOME}\n")
        );
    }

    #[test]
    fn rejects_invalid_metadata() {
        for (fields, expected) in [
            ("unknown: value", "unknown field"),
            (
                "source: ${secret:src}",
                "metadata.source cannot contain references",
            ),
            (
                "prerequisites: $$${anything:setup}",
                "metadata.prerequisites cannot contain references",
            ),
            (
                "source: \"first\\nsecond\"",
                "metadata.source must be a single line",
            ),
            (
                "prerequisites: \"one\\0two\"",
                "metadata.prerequisites cannot contain a NUL byte",
            ),
            ("source: [first, second]", "expected a string"),
            ("source: 123", "expected a string"),
            ("prerequisites: false", "expected a string"),
        ] {
            let data = format!("{VALID}metadata:\n  {fields}\n");
            let error = parse(FILE.into(), &data).unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    #[test]
    fn parses_stdio_and_resolves_only_environment_values() {
        let connector = parse(FILE.into(),
            "type: mcp\ncommand: fixture\nargs: [mcp, '$$', '${HOME}']\ncwd: /work\nenv:\n  TOKEN: prefix-${secret:test.token}\n",
        ).unwrap();
        let Transport::Stdio(stdio) = &connector.transport else {
            panic!("expected a stdio connector");
        };
        assert_eq!(stdio.command, "fixture");
        assert_eq!(stdio.args, ["mcp", "$$", "${HOME}"]);
        assert_eq!(stdio.cwd.as_deref(), Some(Path::new("/work")));
        assert_eq!(
            stdio.env["TOKEN"].to_string(),
            "prefix-${secret:test.token}"
        );
        let Endpoint::Stdio(endpoint) = connector
            .resolve(|key| {
                assert_eq!(key, "test.token");
                Ok("a/b +".into())
            })
            .unwrap()
        else {
            panic!("expected a stdio endpoint");
        };
        assert_eq!(endpoint.env["TOKEN"], "prefix-a/b +");
        assert_eq!(endpoint.secrets, ["a/b +"]);
    }

    #[test]
    fn stdio_working_directory_resolves_relative_paths_from_the_invocation_directory() {
        let invocation = tempfile::tempdir().unwrap();
        let current_dir = || Ok(invocation.path().to_owned());
        assert_eq!(
            stdio_working_directory(None, current_dir).unwrap(),
            invocation.path()
        );
        assert_eq!(
            stdio_working_directory(Some(Path::new("workspace")), current_dir).unwrap(),
            invocation.path().join("workspace"),
        );
    }

    #[test]
    fn stdio_absolute_working_directory_works_after_the_invocation_directory_disappears() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = stdio_working_directory(Some(workspace.path()), || {
            Err(io::ErrorKind::NotFound.into())
        })
        .unwrap();
        assert_eq!(cwd, workspace.path());
    }

    #[test]
    fn validates_stdio_fields_and_transport_selection() {
        for (fields, expected) in [
            ("", "exactly one"),
            ("url: https://example.com\ncommand: fixture", "exactly one"),
            ("command: fixture\nheaders: {}", "headers and auth"),
            ("command: fixture\nauth: oauth", "headers and auth"),
            ("command: fixture\nauth: null", "headers and auth"),
            ("command: ${var:cmd}", "command cannot contain references"),
            (
                "command: fixture\nargs: ['${env:arg}']",
                "args cannot contain references",
            ),
            (
                "command: fixture\ncwd: ${other:dir}",
                "cwd cannot contain references",
            ),
            (
                "command: ${secret:cmd}",
                "command cannot contain references",
            ),
            (
                "command: fixture\nargs: ['${secret:arg}']",
                "args cannot contain references",
            ),
            (
                "command: fixture\ncwd: ${secret:dir}",
                "cwd cannot contain references",
            ),
            (
                "command: fixture\nenv: {'${secret:name}': value}",
                "invalid environment variable name",
            ),
            (
                "command: fixture\nenv: {TOKEN: '${var:token}'}",
                "unknown reference namespace",
            ),
            (
                "url: https://example.com\nenv: {}",
                "require a stdio connector",
            ),
            ("command: ''", "command must not be empty"),
        ] {
            let error = parse(FILE.into(), &format!("type: mcp\n{fields}\n")).unwrap_err();
            assert!(
                format!("{error:#}").contains(expected),
                "{fields}: {error:#}"
            );
        }
    }

    #[test]
    fn resolves_url_and_header_references() {
        let data = "type: mcp\nurl: https://example.com/${secret:path}\nheaders:\n  Authorization: Bearer ${secret:token}\n  X-Literal: $${x}\n";
        let connector = parse(FILE.into(), data).unwrap();
        assert_eq!(
            http(&connector).headers["Authorization"].to_string(),
            "Bearer ${secret:token}"
        );
        let mut keys = Vec::new();
        let endpoint = resolve_http(connector, |key| {
            keys.push(key.to_owned());
            Ok(format!("{key}-value"))
        })
        .unwrap();
        assert_eq!(keys, ["path", "token"]);
        assert_eq!(endpoint.url.as_str(), "https://example.com/path-value");
        assert_eq!(
            endpoint.headers[&HeaderName::from_static("authorization")],
            "Bearer token-value"
        );
        assert!(endpoint.headers[&HeaderName::from_static("authorization")].is_sensitive());
        assert_eq!(
            endpoint.headers[&HeaderName::from_static("x-literal")],
            "${x}"
        );
        assert_eq!(
            endpoint.secrets,
            ["path-value", "path-value", "token-value"]
        );
    }

    #[test]
    fn resolves_literal_header_credentials_alongside_secret_references() {
        let data = "type: mcp\nurl: https://example.com/${secret:tenant}/mcp\nheaders:\n  Authorization: Bearer literal-token\n";
        let connector = parse(FILE.into(), data).unwrap();
        let endpoint = resolve_http(connector, |_| Ok("resolved-secret".into())).unwrap();
        assert!(
            endpoint
                .secrets
                .iter()
                .any(|value| value == "literal-token")
        );
    }

    #[test]
    fn percent_encodes_secrets_in_the_url_but_not_in_headers() {
        let data = "type: mcp\nurl: https://example.com/${secret:a}/mcp?token=${secret:a}&x=1\nheaders:\n  X-Key: ${secret:a}\n";
        let connector = parse(FILE.into(), data).unwrap();
        let endpoint = resolve_http(connector, |_| Ok("a/b?c&d#e f+~-._".into())).unwrap();
        let encoded = "a%2Fb%3Fc%26d%23e%20f%2B~-._";
        assert_eq!(
            endpoint.url.as_str(),
            format!("https://example.com/{encoded}/mcp?token={encoded}&x=1")
        );
        assert_eq!(endpoint.url.query_pairs().count(), 2);
        assert_eq!(
            endpoint.headers[&HeaderName::from_static("x-key")],
            "a/b?c&d#e f+~-._"
        );
        assert!(endpoint.secrets.contains(&encoded.to_owned()));
        assert!(endpoint.secrets.contains(&"a/b?c&d#e f+~-._".to_owned()));
    }

    #[test]
    fn resolve_errors_name_the_field_but_not_the_value() {
        for (url, field) in [
            ("https://${secret:key}/mcp", "invalid resolved URL"),
            ("https://example.com/?k=${secret:key}", "X-Key"),
        ] {
            let data = format!("type: mcp\nurl: {url}\nheaders:\n  X-Key: ${{secret:key}}\n");
            let connector = parse(FILE.into(), &data).unwrap();
            let error = connector
                .resolve(|_| Ok("https://bad\nhunter2".into()))
                .err()
                .unwrap();
            let message = format!("{error:#}");
            assert!(message.contains(field), "{message}");
            assert!(message.contains(FILE), "{message}");
            assert!(!message.contains("hunter2"), "{message}");
        }

        let connector = parse(FILE.into(), "type: mcp\nurl: https://x/${secret:url}\n").unwrap();
        let error = connector
            .resolve(|key| anyhow::bail!("secret {key:?} not found"))
            .err()
            .unwrap();
        assert_eq!(format!("{error:#}"), "secret \"url\" not found");
    }

    #[test]
    fn rejects_bad_headers_and_references_at_load() {
        for (data, expected) in [
            ("headers:\n  Accept: x\n", "set by mfleet"),
            ("headers:\n  content-type: x\n", "set by mfleet"),
            ("headers:\n  MCP-Session-Id: x\n", "set by mfleet"),
            ("headers:\n  Bad Name: x\n", "invalid header name"),
            ("headers:\n  X: ${var:x}\n", "unknown reference namespace"),
            ("headers:\n  X: a\n  x: b\n", "set twice"),
            ("headers: [x]\n", "expected mapping start at line 3"),
        ] {
            let error = parse(FILE.into(), &format!("{VALID}{data}")).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(FILE), "{message}");
            assert!(message.contains(expected), "{message}");
        }
        let error = parse(FILE.into(), "type: mcp\nurl: https://${var:x}/mcp\n").unwrap_err();
        assert!(format!("{error:#}").contains("unknown reference namespace"));
    }

    #[test]
    fn checks_urls_with_references_only_after_resolving() {
        let load = || parse(FILE.into(), "type: mcp\nurl: https://${secret:url}\n").unwrap();
        assert!(load().resolve(|_| Ok(String::new())).is_err());
        assert!(load().resolve(|_| Ok("example.com".into())).is_ok());
    }

    #[test]
    fn requires_a_literal_scheme_before_references() {
        for url in [
            "${secret:url}",
            "${secret:scheme}://example.com",
            "http${secret:s}://x",
            "https:${secret:x}",
        ] {
            let error = parse(FILE.into(), &format!("type: mcp\nurl: {url}\n")).unwrap_err();
            assert!(
                format!("{error:#}").contains("literal scheme"),
                "{url}: {error:#}"
            );
        }
        parse(FILE.into(), "type: mcp\nurl: http://${secret:host}/mcp\n").unwrap();
    }

    #[test]
    fn rejects_secrets_that_form_dot_segments() {
        for (url, value) in [
            ("https://x/a/${secret:s}/mcp", "."),
            ("https://x/a/${secret:s}/mcp", ".."),
            ("https://x/a/${secret:s}", ".."),
            ("https://x/a/.${secret:s}/mcp", "."),
            ("https://x/a/${secret:s}%2E/mcp", "."),
            ("https://x/a\\${secret:s}\\mcp", ".."),
        ] {
            let connector = parse(FILE.into(), &format!("type: mcp\nurl: {url}\n")).unwrap();
            let error = connector.resolve(|_| Ok(value.into())).err().unwrap();
            let message = format!("{error:#}");
            assert!(message.contains("must not be . or .."), "{url}: {message}");
            assert!(message.contains(FILE), "{message}");
        }
        for (url, value) in [
            ("https://x/a/${secret:s}/mcp", "..."),
            ("https://x/a/${secret:s}/mcp?p=..", "a"),
            ("https://x/a/${secret:s}/mcp#..", "a"),
            ("https://x/a/${secret:s}/mcp", "a/../b"),
            ("https://${secret:s}/mcp", "x"),
        ] {
            let connector = parse(FILE.into(), &format!("type: mcp\nurl: {url}\n")).unwrap();
            assert!(
                connector.resolve(|_| Ok(value.into())).is_ok(),
                "{url} {value}"
            );
        }
        // Dot segments written in the file stay allowed.
        let connector = parse(FILE.into(), "type: mcp\nurl: https://x/a/../mcp\n").unwrap();
        assert!(connector.resolve(|_| unreachable!()).is_ok());
    }

    #[test]
    fn parses_oauth_settings() {
        let connector = parse(FILE.into(), &format!("{VALID}auth: oauth\n")).unwrap();
        let auth = http(&connector).auth.as_ref().unwrap();
        assert!(auth.client_id.is_none() && auth.client_secret.is_none());

        let data = format!(
            "{VALID}auth:\n  oauth:\n    client_id: mfleet-app\n    client_secret: ${{secret:app.secret}}\n"
        );
        let connector = parse(FILE.into(), &data).unwrap();
        let auth = http(&connector).auth.as_ref().unwrap();
        assert_eq!(auth.client_id.as_deref(), Some("mfleet-app"));
        assert_eq!(
            auth.client_secret.as_ref().unwrap().to_string(),
            "${secret:app.secret}"
        );
        let endpoint = resolve_http(connector, |_| Ok("s3cret".into())).unwrap();
        let client = endpoint.oauth.unwrap();
        assert_eq!(client.client_id.as_deref(), Some("mfleet-app"));
        assert_eq!(client.client_secret.as_deref(), Some("s3cret"));
        assert_eq!(endpoint.secrets, ["s3cret"]);

        let data = format!("{VALID}auth:\n  oauth:\n    client_id: app\n");
        let connector = parse(FILE.into(), &data).unwrap();
        let auth = http(&connector).auth.as_ref().unwrap();
        assert!(auth.client_secret.is_none());
        assert!(http(&parse(FILE.into(), VALID).unwrap()).auth.is_none());
    }

    #[test]
    fn parses_and_validates_oauth_scopes() {
        let prefix = format!("{VALID}auth:\n  oauth:\n    client_id: app\n");
        let connector =
            parse(FILE.into(), &format!("{prefix}    scopes: [read, write]\n")).unwrap();
        assert_eq!(
            http(&connector)
                .auth
                .as_ref()
                .unwrap()
                .scopes
                .as_deref()
                .map(Vec::as_slice),
            Some(["read".to_owned(), "write".to_owned()].as_slice())
        );
        let connector = parse(FILE.into(), &prefix).unwrap();
        assert!(http(&connector).auth.as_ref().unwrap().scopes.is_none());
        for (scopes, expected) in [
            ("[]", "must not be empty"),
            ("['']", "empty strings"),
            ("['${secret:key}']", "cannot contain references"),
            ("[\"a\\0b\"]", "NUL byte"),
        ] {
            let error = parse(FILE.into(), &format!("{prefix}    scopes: {scopes}\n")).unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    #[test]
    fn rejects_bad_oauth_settings() {
        for (data, expected) in [
            (
                "auth: oauth\nheaders:\n  authorization: Bearer x\n",
                "cannot be used together",
            ),
            ("auth: basic\n", "AuthFile"),
            ("auth:\n  oauth:\n    client_secret: x\n", "AuthFile"),
            (
                "auth:\n  oauth:\n    client_id: a\n    extra: b\n",
                "AuthFile",
            ),
            (
                "auth:\n  oauth:\n    client_id: a\n    client_secret: ${var:x}\n",
                "unknown reference namespace",
            ),
        ] {
            let error = parse(FILE.into(), &format!("{VALID}{data}")).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{data}: {message}");
        }
        // Other headers are fine alongside OAuth.
        parse(
            FILE.into(),
            &format!("{VALID}auth: oauth\nheaders:\n  X-Team: a\n"),
        )
        .unwrap();
    }

    #[test]
    fn oauth_urls_must_be_literal_and_secure() {
        for (url, expected) in [
            ("http://mcp.example.com/mcp", Some("needs an HTTPS URL")),
            (
                "https://x/mcp?k=${secret:k}",
                Some("cannot contain references"),
            ),
            ("https://x/mcp", None),
            ("http://127.0.0.1:9/mcp", None),
        ] {
            let result = parse(
                FILE.into(),
                &format!("type: mcp\nurl: {url}\nauth: oauth\n"),
            );
            match expected {
                Some(expected) => {
                    let message = format!("{:#}", result.unwrap_err());
                    assert!(message.contains(expected), "{url}: {message}");
                }
                None => assert!(result.is_ok(), "{url}"),
            }
        }
    }

    #[test]
    fn mcp_connectors_treat_null_process_settings_as_absent() {
        for field in ["args", "cwd", "env"] {
            let stdio = parse(
                FILE.into(),
                &format!("type: mcp\ncommand: x\n{field}: null\n"),
            );
            assert!(stdio.is_ok(), "{field}: {:#}", stdio.unwrap_err());
            let http = parse(FILE.into(), &format!("{VALID}{field}: null\n"));
            assert!(http.is_ok(), "{field}: {:#}", http.unwrap_err());
        }
    }

    #[test]
    fn parses_builtin_connectors() {
        use builtin::tests::{Plain, Probe};

        let builtins: &[&'static dyn Builtin] = &[&Probe, &Plain];
        let data = "type: builtin\nbuiltin: plain\nrequire_access_token: true\nmetadata:\n  source: https://example.com\n";
        let connector = super::parse(FILE.into(), data, builtins).unwrap();
        let Transport::Builtin(builtin) = &connector.transport else {
            panic!("expected a built-in connector");
        };
        assert_eq!(builtin.connector.name(), "plain");
        assert!(connector.require_access_token);
        assert_eq!(
            connector.metadata.source.as_deref(),
            Some("https://example.com")
        );
        let Endpoint::Builtin(endpoint) = connector.resolve(|_| unreachable!()).unwrap() else {
            panic!("expected a built-in endpoint");
        };
        assert_eq!(endpoint.config.connector.name(), "plain");
        assert!(
            !super::parse(FILE.into(), "type: builtin\nbuiltin: probe\n", builtins)
                .unwrap()
                .require_access_token
        );
    }

    #[test]
    fn rejects_invalid_builtin_connectors() {
        use builtin::tests::{Plain, Probe};

        let builtins: &[&'static dyn Builtin] = &[&Probe, &Plain];
        for (data, registry, expected) in [
            (
                "type: builtin\nbuiltin: gmail\n",
                builtins,
                "unknown built-in connector \"gmail\"; available: plain, probe",
            ),
            (
                "type: builtin\nbuiltin: plain\n",
                &[],
                "unknown built-in connector \"plain\"; available: none",
            ),
            ("type: builtin\n", builtins, "needs `builtin: <name>`"),
            (
                "type: mcp\nbuiltin: plain\ncommand: x\n",
                builtins,
                "builtin requires type: builtin",
            ),
            (
                "type: builtin\nbuiltin: plain\nextra: 1\n",
                builtins,
                "unknown field `extra`",
            ),
        ] {
            let error = super::parse(FILE.into(), data, registry).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(FILE), "{message}");
            assert!(message.contains(expected), "{data}: {message}");
        }
        for field in [
            "url: https://example.com",
            "command: x",
            "args: []",
            "args: null",
            "cwd: /",
            "cwd: null",
            "env: {}",
            "env: null",
            "headers: {}",
            "auth: oauth",
        ] {
            let data = format!("type: builtin\nbuiltin: plain\n{field}\n");
            let error = super::parse(FILE.into(), &data, builtins).unwrap_err();
            let name = field.split(':').next().unwrap();
            assert!(
                format!("{error:#}").contains(&format!("{name} cannot be used with type: builtin")),
                "{field}: {error:#}"
            );
        }
    }

    #[test]
    fn parses_gateway_connectors_with_nothing_but_a_name() {
        let connector = parse(FILE.into(), "type: gateway\nconnector: gmail\n").unwrap();
        let Transport::Gateway(gateway) = &connector.transport else {
            panic!("expected a gateway connector");
        };
        assert_eq!(gateway.connector, "gmail");
        assert!(connector.resolve(|_| unreachable!()).is_err());

        for field in [
            "url: https://example.com",
            "command: x",
            "builtin: example",
            "args: null",
            "cwd: null",
            "env: null",
            "headers: {}",
            "auth: null",
            "metadata: {}",
            "require_access_token: false",
        ] {
            let data = format!("type: gateway\nconnector: gmail\n{field}\n");
            let error = format!("{:#}", parse(FILE.into(), &data).unwrap_err());
            let name = field.split(':').next().unwrap();
            assert!(
                error.contains(&format!("{name} cannot be used with type: gateway")),
                "{error}"
            );
        }
        for (data, expected) in [
            ("type: gateway\n", "needs `connector: <name>`"),
            ("type: gateway\nconnector: ''\n", "invalid connector name"),
            ("type: gateway\nconnector: ../x\n", "invalid connector name"),
            ("type: gateway\nconnector: /x\n", "invalid connector name"),
            ("type: gateway\nconnector: .\n", "invalid connector name"),
            ("type: gateway\nconnector: ..\n", "invalid connector name"),
            (
                "type: gateway\nconnector: a\nextra: 1\n",
                "unknown field `extra`",
            ),
            (
                "type: mcp\ncommand: x\nconnector: a\n",
                "connector requires type: gateway",
            ),
        ] {
            let error = format!("{:#}", parse(FILE.into(), data).unwrap_err());
            assert!(error.contains(expected), "{data}: {error}");
        }
    }

    #[test]
    fn rejects_unknown_field() {
        let error = parse(FILE.into(), &format!("{VALID}extra: false\n")).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(FILE), "{message}");
        assert!(message.contains("extra"), "{message}");
    }

    #[test]
    fn rejects_unknown_type() {
        let error = parse(FILE.into(), &VALID.replace("type: mcp", "type: http")).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(FILE), "{message}");
        assert!(message.contains("http"), "{message}");
    }

    #[test]
    fn rejects_malformed_files_and_unsupported_urls() {
        for data in [
            "type: mcp\n",
            "type: [\n",
            "type: mcp\nurl: relative/path\n",
            "type: mcp\nurl: ftp://example.com/mcp\n",
            "type: mcp\nurl: https://username:secret@example.com/mcp\n",
        ] {
            let error = parse(FILE.into(), data).unwrap_err();
            assert!(error.to_string().contains(FILE), "{error:#}");
        }
    }
}
