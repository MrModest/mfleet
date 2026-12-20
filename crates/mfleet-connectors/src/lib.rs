pub mod mcp;
pub mod template;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use http::{HeaderName, HeaderValue};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use url::Url;

use template::Template;

/// A connector as written in its file. Values may hold unresolved references.
#[derive(Debug)]
pub struct Connector {
    pub path: PathBuf,
    pub url: Template,
    pub headers: BTreeMap<String, Template>,
}

/// A connector with its references resolved. It holds secret values, so it
/// deliberately has no `Debug` and must not be printed.
pub struct Endpoint {
    pub url: Url,
    pub headers: HashMap<HeaderName, HeaderValue>,
    /// Every secret value as inserted, raw and URL-encoded, so McpClient can
    /// redact them.
    pub(crate) secrets: Vec<String>,
}

/// Everything except RFC 3986 unreserved characters gets percent-encoded.
const URL_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

impl Connector {
    /// Resolves references, calling `secret` for each `${secret:...}` key.
    /// A secret in the URL is percent-encoded, so it is always data and never
    /// adds a `/`, `?`, `&` or `#` to the URL.
    /// Errors name the field, never the resolved value.
    pub fn resolve(&self, mut secret: impl FnMut(&str) -> Result<String>) -> Result<Endpoint> {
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
            .with_context(|| format!("invalid URL {} in {}", self.url, self.path.display()))?;
        let mut headers = HashMap::new();
        for (name, value) in &self.headers {
            let value = value.render(&mut |key| {
                let value = secret(key)?;
                secrets.push(value.clone());
                Ok(value)
            })?;
            let mut value = HeaderValue::try_from(value).with_context(|| {
                format!(
                    "invalid value for header {name:?} in {}",
                    self.path.display()
                )
            })?;
            value.set_sensitive(true);
            headers.insert(HeaderName::try_from(name.as_str())?, value);
        }
        Ok(Endpoint {
            url,
            headers,
            secrets,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectorFile {
    #[serde(rename = "type")]
    kind: ConnectorType,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ConnectorType {
    Mcp,
}

/// Loads the named connector, returning None when it is absent.
pub fn load(config_dir: &Path, name: &str) -> Result<Option<Connector>> {
    let filename = format!("{name}.yml");
    let mut components = Path::new(&filename).components();
    if name.is_empty()
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Ok(None);
    }
    let path = config_dir.join("connectors").join(filename);
    let data = match fs::read_to_string(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading connector {name:?} ({})", path.display()));
        }
    };
    parse(path, &data).map(Some)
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
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()));
        }
    };

    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
        let path = entry.path();
        if path.extension() == Some(OsStr::new("yml")) && !entry.file_type()?.is_dir() {
            let name = path.file_stem().and_then(OsStr::to_str).with_context(|| {
                format!("connector filename is not valid UTF-8: {}", path.display())
            })?;
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn parse(path: PathBuf, data: &str) -> Result<Connector> {
    let (url, headers) =
        parse_file(data).with_context(|| format!("invalid connector file {}", path.display()))?;
    Ok(Connector { path, url, headers })
}

fn parse_file(data: &str) -> Result<(Template, BTreeMap<String, Template>)> {
    let ConnectorFile {
        kind: ConnectorType::Mcp,
        url,
        headers,
    } = serde_saphyr::from_str(data)?;
    let url = Template::parse(&url).context("invalid URL")?;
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
    Ok((url, templates))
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

    const FILE: &str = "deepwiki.yml";
    const VALID: &str = "type: mcp\nurl: https://mcp.deepwiki.com/mcp\n";

    #[test]
    fn parses_mcp_connector() {
        let connector = parse(FILE.into(), VALID).unwrap();
        assert_eq!(connector.path, Path::new(FILE));
        assert_eq!(connector.url.to_string(), "https://mcp.deepwiki.com/mcp");
        assert!(connector.headers.is_empty());
    }

    #[test]
    fn resolves_url_and_header_references() {
        let data = "type: mcp\nurl: https://example.com/${secret:path}\nheaders:\n  Authorization: Bearer ${secret:token}\n  X-Literal: $${x}\n";
        let connector = parse(FILE.into(), data).unwrap();
        assert_eq!(
            connector.headers["Authorization"].to_string(),
            "Bearer ${secret:token}"
        );
        let mut keys = Vec::new();
        let endpoint = connector
            .resolve(|key| {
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
    fn percent_encodes_secrets_in_the_url_but_not_in_headers() {
        let data = "type: mcp\nurl: https://example.com/${secret:a}/mcp?token=${secret:a}&x=1\nheaders:\n  X-Key: ${secret:a}\n";
        let connector = parse(FILE.into(), data).unwrap();
        let endpoint = connector
            .resolve(|_| Ok("a/b?c&d#e f+~-._".into()))
            .unwrap();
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
            ("https://${secret:key}/mcp", "https://${secret:key}/mcp"),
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
            ("headers: [x]\n", "headers"),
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
        let connector = parse(FILE.into(), "type: mcp\nurl: https://${secret:url}\n").unwrap();
        assert!(connector.resolve(|_| Ok(String::new())).is_err());
        assert!(connector.resolve(|_| Ok("example.com".into())).is_ok());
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
            assert!(message.contains(url), "{message}");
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
