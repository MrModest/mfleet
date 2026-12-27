use std::{
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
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

pub struct CachedTools {
    pub age: Duration,
    pub tools: Vec<ToolSummary>,
}

impl CachedTools {
    pub fn is_fresh(&self) -> bool {
        self.age < TTL
    }
}

pub struct ToolCache {
    file: PathBuf,
    fingerprint: [u8; 32],
}

impl ToolCache {
    /// The caller supplies the name of a loaded connector.
    pub fn new(cache_dir: &Path, name: &str, endpoint: &Endpoint) -> Self {
        Self {
            file: cache_dir
                .join("connector-tools-v1")
                .join(format!("{name}.json")),
            fingerprint: fingerprint(endpoint),
        }
    }

    /// Missing, unreadable, invalid, and mismatched entries can all be refetched.
    pub fn read(&self, now: SystemTime) -> Option<CachedTools> {
        let file = File::open(&self.file).ok()?;
        let entry: Entry<Vec<ToolSummary>> = serde_json::from_reader(BufReader::new(file)).ok()?;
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

    fn write_entry(&self, tools: &[ToolSummary], now: SystemTime) -> Result<()> {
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

fn fingerprint(endpoint: &Endpoint) -> [u8; 32] {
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
        // The tools are compiled in, so the name is the whole key. A new
        // binary's tools show after a day, or at once with `search --refresh`.
        Endpoint::Builtin(endpoint) => {
            field(b"builtin");
            field(endpoint.config.connector.name().as_bytes());
        }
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
    hash.finalize().into()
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
        );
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
            fingerprint(&endpoint)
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
    fn builtin_cache_keys_use_the_builtin_name() {
        use crate::builtin::{
            BuiltinConnector,
            tests::{Plain, Probe},
        };

        let fingerprint_of = |connector| {
            let endpoint = BuiltinConnector { connector }
                .resolve(|_| Ok("secret".into()))
                .unwrap();
            fingerprint(&Endpoint::Builtin(endpoint))
        };
        assert_eq!(fingerprint_of(&Plain), fingerprint_of(&Plain));
        assert_ne!(fingerprint_of(&Plain), fingerprint_of(&Probe));
        let stdio = parse("test.yml".into(), "type: mcp\ncommand: plain\n", &[])
            .unwrap()
            .resolve(|_| unreachable!())
            .unwrap();
        assert_ne!(fingerprint_of(&Plain), fingerprint(&stdio));
    }

    #[test]
    fn cache_matches_only_the_resolved_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let url = "https://example.test/mcp?token=test-url-secret";
        let cache = ToolCache::new(dir.path(), "a", &endpoint(url, "test-header-secret"));
        cache.write(&[], now).unwrap();
        assert!(cache.read(now).is_some());
        assert!(
            ToolCache::new(
                dir.path(),
                "a",
                &endpoint("https://example.test/new", "test-header-secret")
            )
            .read(now)
            .is_none()
        );
        assert!(
            ToolCache::new(dir.path(), "a", &endpoint(url, "another-secret"))
                .read(now)
                .is_none()
        );
        let data = fs::read_to_string(cache.file).unwrap();
        assert!(!data.contains("test-url-secret"));
        assert!(!data.contains("test-header-secret"));
    }
}
