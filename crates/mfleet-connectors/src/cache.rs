use std::{
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{Endpoint, mcp::Tool};

const TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Deserialize, Serialize)]
pub struct ToolSummary {
    pub name: String,
    pub description: Option<String>,
}

impl From<&Tool> for ToolSummary {
    fn from(tool: &Tool) -> Self {
        Self {
            name: tool.name.to_string(),
            description: tool.description.as_deref().map(str::to_owned),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Entry<T> {
    endpoint_fingerprint: [u8; 32],
    fetched_at: u64,
    tools: T,
}

pub struct CachedTools<T = ToolSummary> {
    pub age: Duration,
    pub tools: Vec<T>,
}

impl<T> CachedTools<T> {
    pub fn is_fresh(&self) -> bool {
        self.age < TTL
    }
}

pub struct ToolCache {
    file: PathBuf,
    fingerprint: [u8; 32],
}

impl ToolCache {
    /// The caller supplies the name of a loaded connector. Returns None for a
    /// built-in connector: its tools come from this binary and cost nothing
    /// to list, so a cached list could only be out of date.
    pub fn new(cache_dir: &Path, name: &str, endpoint: &Endpoint) -> Option<Self> {
        Some(Self {
            file: cache_dir
                .join("connector-tools-v1")
                .join(format!("{name}.json")),
            fingerprint: fingerprint(endpoint)?,
        })
    }

    /// The cache for a connector that runs on a gateway. `host` is the
    /// gateway's URL and `connector` the connector's name there.
    pub fn for_gateway(cache_dir: &Path, name: &str, host: &str, connector: &str) -> Self {
        let mut hash = Sha256::new();
        for text in ["gateway", host, connector] {
            hash.update((text.len() as u64).to_be_bytes());
            hash.update(text);
        }
        Self {
            file: cache_dir
                .join("connector-tools-v1")
                .join(format!("{name}.json")),
            fingerprint: hash.finalize().into(),
        }
    }

    /// Missing, unreadable, invalid, and mismatched entries can all be refetched.
    pub fn read(&self, now: SystemTime) -> Option<CachedTools> {
        self.read_entry(now)
    }

    /// Reads whole tools, which only `write_full` stores.
    pub fn read_full(&self, now: SystemTime) -> Option<CachedTools<Tool>> {
        self.read_entry(now)
    }

    fn read_entry<T: DeserializeOwned>(&self, now: SystemTime) -> Option<CachedTools<T>> {
        let file = File::open(&self.file).ok()?;
        let entry: Entry<Vec<T>> = serde_json::from_reader(BufReader::new(file)).ok()?;
        if entry.endpoint_fingerprint != self.fingerprint {
            return None;
        }
        let age = now
            .duration_since(UNIX_EPOCH)
            .ok()?
            .checked_sub(Duration::from_secs(entry.fetched_at))?;
        Some(CachedTools {
            age,
            tools: entry.tools,
        })
    }

    /// Store only metadata already redacted by McpClient::list_tools.
    pub fn write(&self, tools: &[ToolSummary], now: SystemTime) -> Result<()> {
        self.write_entry(tools, now)
            .context("could not write the connector tool cache")
    }

    /// Stores whole tools, schemas included. `read` can read them too.
    pub fn write_full(&self, tools: &[Tool], now: SystemTime) -> Result<()> {
        self.write_entry(tools, now)
            .context("could not write the connector tool cache")
    }

    fn write_entry<T: Serialize>(&self, tools: &[T], now: SystemTime) -> Result<()> {
        let entry = Entry {
            endpoint_fingerprint: self.fingerprint,
            fetched_at: now.duration_since(UNIX_EPOCH)?.as_secs(),
            tools,
        };
        let dir = self
            .file
            .parent()
            .expect("cache file has a parent directory");
        fs::create_dir_all(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), &entry)?;
        file.persist(&self.file).map_err(|error| error.error)?;
        Ok(())
    }
}

fn fingerprint(endpoint: &Endpoint) -> Option<[u8; 32]> {
    // Store a digest only. Both the resolved URL and static headers may contain secrets.
    let mut hash = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    match endpoint {
        Endpoint::Http(endpoint) => {
            field(endpoint.url.as_str().as_bytes());
            let mut headers: Vec<_> = endpoint.headers.iter().collect();
            headers.sort_unstable_by_key(|(name, _)| name.as_str());
            for (name, value) in headers {
                field(name.as_str().as_bytes());
                field(value.as_bytes());
            }
        }
        Endpoint::Builtin(_) => return None,
        Endpoint::Stdio(endpoint) => {
            field(b"stdio");
            field(endpoint.config.command.as_bytes());
            field(endpoint.cwd.as_os_str().as_encoded_bytes());
            field(&(endpoint.config.args.len() as u64).to_be_bytes());
            for arg in &endpoint.config.args {
                field(arg.as_bytes());
            }
            for name in endpoint.env.keys() {
                field(name.as_bytes());
            }
        }
    }
    Some(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    fn endpoint(url: &str, token: &str) -> Endpoint {
        parse(
            "test.yml".into(),
            &format!("type: mcp\nurl: {url}\nheaders:\n  Authorization: Bearer {token}\n"),
            &[],
        )
        .unwrap()
        .resolve(|_| unreachable!())
        .unwrap()
    }

    #[test]
    fn cache_expires_at_one_day_and_rejects_future_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ToolCache::new(
            dir.path(),
            "a",
            &endpoint("https://example.test/mcp", "token"),
        )
        .unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(100);
        assert!(cache.read(now).is_none());
        cache.write(&[], now).unwrap();
        assert!(
            cache
                .read(now + Duration::from_secs(86_399))
                .unwrap()
                .is_fresh()
        );
        let stale = cache.read(now + Duration::from_secs(86_400)).unwrap();
        assert_eq!(stale.age, Duration::from_secs(86_400));
        assert!(!stale.is_fresh());
        assert!(
            !cache
                .read(now + Duration::from_secs(86_401))
                .unwrap()
                .is_fresh()
        );
        assert!(cache.read(now - Duration::from_secs(1)).is_none());
    }

    #[test]
    fn stdio_cache_keys_use_process_settings_and_environment_names_only() {
        let fingerprint_of = |command, args, cwd, name, value| {
            let endpoint = parse(
                "test.yml".into(),
                &format!("type: mcp\ncommand: {command}\nargs: [{args}]\ncwd: {cwd}\nenv: {{{name}: {value}}}"),
                &[],
            ).unwrap().resolve(|_| unreachable!()).unwrap();
            fingerprint(&endpoint).unwrap()
        };
        let original = fingerprint_of("fixture", "mcp", "/work", "TOKEN", "first");
        assert_eq!(
            original,
            fingerprint_of("fixture", "mcp", "/work", "TOKEN", "second")
        );
        for changed in [
            fingerprint_of("different", "mcp", "/work", "TOKEN", "first"),
            fingerprint_of("fixture", "mcp, --arg", "/work", "TOKEN", "first"),
            fingerprint_of("fixture", "mcp", "/other", "TOKEN", "first"),
            fingerprint_of("fixture", "mcp", "/work", "OTHER", "first"),
        ] {
            assert_ne!(original, changed);
        }
    }

    #[test]
    fn builtin_connectors_are_never_cached() {
        let endpoint = crate::builtin::BuiltinConnector {
            connector: &crate::builtin::tests::Plain,
        }
        .resolve(|_| unreachable!())
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(ToolCache::new(dir.path(), "a", &Endpoint::Builtin(endpoint)).is_none());
    }

    #[test]
    fn gateway_entries_hold_whole_tools_for_one_gateway_connector() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let cache = |host, connector| ToolCache::for_gateway(dir.path(), "a", host, connector);
        let schema = crate::mcp::JsonObject::from_iter([("type".to_owned(), "object".into())]);
        let tool = Tool::new("echo", "Echo.", schema);
        cache("https://a.example/", "mail")
            .write_full(std::slice::from_ref(&tool), now)
            .unwrap();
        let full = cache("https://a.example/", "mail").read_full(now).unwrap();
        assert_eq!(full.tools, [tool]);
        let summaries = cache("https://a.example/", "mail").read(now).unwrap();
        assert_eq!(summaries.tools[0].name, "echo");
        assert!(cache("https://b.example/", "mail").read(now).is_none());
        assert!(cache("https://a.example/", "chat").read(now).is_none());
    }

    #[test]
    fn cache_matches_only_the_resolved_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let url = "https://example.test/mcp?token=test-url-secret";
        let cache = ToolCache::new(dir.path(), "a", &endpoint(url, "test-header-secret")).unwrap();
        cache.write(&[], now).unwrap();
        assert!(cache.read(now).is_some());
        assert!(
            ToolCache::new(
                dir.path(),
                "a",
                &endpoint("https://example.test/new", "test-header-secret")
            )
            .unwrap()
            .read(now)
            .is_none()
        );
        assert!(
            ToolCache::new(dir.path(), "a", &endpoint(url, "another-secret"))
                .unwrap()
                .read(now)
                .is_none()
        );
        let data = fs::read_to_string(cache.file).unwrap();
        assert!(!data.contains("test-url-secret"));
        assert!(!data.contains("test-header-secret"));
    }
}
