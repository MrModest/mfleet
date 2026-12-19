pub mod mcp;

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use url::Url;

#[derive(Debug)]
pub struct Connector {
    pub path: PathBuf,
    pub url: Url,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectorFile {
    #[serde(rename = "type")]
    kind: ConnectorType,
    url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ConnectorType {
    Mcp,
}

/// Loads the named connector from the configuration directory's connectors folder.
pub fn load(config_dir: &Path, name: &str) -> Result<Connector> {
    let filename = format!("{name}.yml");
    if name.is_empty() || Path::new(&filename).file_name() != Some(OsStr::new(&filename)) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("unknown connector {name:?}"),
        )
        .into());
    }
    let path = config_dir.join("connectors").join(filename);
    let data = fs::read_to_string(&path)
        .with_context(|| format!("reading connector {name:?} ({})", path.display()))?;
    parse(path, &data)
}

/// Lists and validates all configured connectors without contacting their servers.
pub fn list(config_dir: &Path) -> Result<Vec<String>> {
    let names = list_names(&config_dir.join("connectors"))?;
    for name in &names {
        load(config_dir, name)?;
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
    let url =
        parse_url(data).with_context(|| format!("invalid connector file {}", path.display()))?;
    Ok(Connector { path, url })
}

fn parse_url(data: &str) -> Result<Url> {
    let ConnectorFile {
        kind: ConnectorType::Mcp,
        url,
    } = serde_saphyr::from_str(data)?;
    let url = Url::parse(&url).context("invalid MCP URL")?;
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
        assert_eq!(connector.url.as_str(), "https://mcp.deepwiki.com/mcp");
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
