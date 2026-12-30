//! Who may use the gateway: `clients.yml`, tokens and client addresses.

use std::{
    collections::HashSet,
    fmt::Write,
    fs,
    net::{IpAddr, Ipv6Addr},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use ipnet::{IpNet, Ipv4Net};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

const FILE_NAME: &str = "clients.yml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    clients: Vec<Client>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    name: String,
    token_hash: String,
    // An empty value is an error, so a gap in a generated file cannot
    // produce a token that never expires.
    #[serde(default, deserialize_with = "present")]
    expires_at: Option<DateTime<Utc>>,
    #[serde(deserialize_with = "networks")]
    allowed_ips: Vec<IpNet>,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error> {
    DateTime::deserialize(deserializer).map(Some)
}

fn networks<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<IpNet>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|text| parse_network(text).map_err(serde::de::Error::custom))
        .collect()
}

/// Parses an IP address or a CIDR range. IPv4-mapped IPv6 becomes IPv4.
pub(crate) fn parse_network(text: &str) -> Result<IpNet, String> {
    if let Ok(address) = text.parse::<IpAddr>() {
        return Ok(address.to_canonical().into());
    }
    let network: IpNet = text
        .parse()
        .map_err(|_| format!("{text:?} is not an IP address or CIDR range"))?;
    if let IpNet::V6(v6) = network
        && let Some(prefix) = v6.prefix_len().checked_sub(96)
        && let Some(address) = Ipv6Addr::to_ipv4_mapped(&v6.addr())
        && let Ok(v4) = Ipv4Net::new(address, prefix)
    {
        return Ok(v4.into());
    }
    Ok(network)
}

fn contains(networks: &[IpNet], address: IpAddr) -> bool {
    networks.iter().any(|network| network.contains(&address))
}

/// A client name goes into log lines and YAML.
pub(crate) fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && !name.contains(char::is_control),
        "a client name must not be empty or contain control characters"
    );
    Ok(())
}

/// Reads and checks the whole file, so one bad entry rejects every client.
fn load(config_dir: &Path) -> Result<Vec<Client>> {
    let path = config_dir.join(FILE_NAME);
    let data =
        fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
    parse(&data).with_context(|| format!("invalid {}", path.display()))
}

fn parse(data: &str) -> Result<Vec<Client>> {
    let options = serde_saphyr::options! { with_snippet: false, emit_comments: false };
    let File { clients } = serde_saphyr::from_str_with_options(data, options)?;
    let mut names = HashSet::new();
    let mut hashes = HashSet::new();
    for client in &clients {
        let name = &client.name;
        check_name(name)?;
        ensure!(names.insert(name), "client {name:?} is listed twice");
        ensure!(
            client.token_hash.len() == 64
                && client
                    .token_hash
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "token_hash of client {name:?} must be 64 lowercase hex digits"
        );
        ensure!(
            hashes.insert(&client.token_hash),
            "client {name:?} has the same token_hash as another client"
        );
        ensure!(
            !client.allowed_ips.is_empty(),
            "allowed_ips of client {name:?} must not be empty"
        );
    }
    Ok(clients)
}

/// Fails when `clients.yml` would reject every request.
pub(crate) fn check_file(config_dir: &Path) -> Result<()> {
    load(config_dir).map(drop)
}

/// Why a request was refused. This is for the server's log: the client gets
/// the same answer in every case.
pub(crate) struct Rejection {
    pub(crate) client: Option<String>,
    pub(crate) reason: String,
}

/// Returns the name of the client that sent the request. The file is read
/// every time, so an edit applies to the next request.
pub(crate) fn authenticate(
    config_dir: &Path,
    peer: IpAddr,
    trusted_proxies: &[IpNet],
    headers: &HeaderMap,
) -> Result<String, Rejection> {
    let reject = |client: Option<&Client>, reason: String| Rejection {
        client: client.map(|client| client.name.clone()),
        reason,
    };
    let clients = load(config_dir).map_err(|error| reject(None, format!("{error:#}")))?;
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| reject(None, "no bearer token".into()))?;
    let hash = token_hash(token);
    // The digests are compared, so timing says nothing useful about a token.
    let client = clients
        .iter()
        .find(|client| client.token_hash == hash)
        .ok_or_else(|| reject(None, "unknown token".into()))?;
    if let Some(expires_at) = client.expires_at
        && expires_at <= Utc::now()
    {
        return Err(reject(
            Some(client),
            format!("token expired at {}", expires_at.to_rfc3339()),
        ));
    }
    let address = client_address(peer, trusted_proxies, headers)
        .map_err(|reason| reject(Some(client), reason.into()))?;
    if !contains(&client.allowed_ips, address) {
        return Err(reject(
            Some(client),
            format!("address {address} is not in allowed_ips"),
        ));
    }
    Ok(client.name.clone())
}

/// The address the request came from. Each proxy appends the address it saw
/// to `X-Forwarded-For`, so only the part added by trusted proxies counts: the
/// first untrusted address from the right.
fn client_address(
    peer: IpAddr,
    trusted_proxies: &[IpNet],
    headers: &HeaderMap,
) -> Result<IpAddr, &'static str> {
    const MALFORMED: &str = "malformed X-Forwarded-For header";
    let peer = peer.to_canonical();
    if !contains(trusted_proxies, peer) || !headers.contains_key("x-forwarded-for") {
        return Ok(peer);
    }
    let mut addresses = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        for address in value.to_str().map_err(|_| MALFORMED)?.split(',') {
            let address: IpAddr = address.trim().parse().map_err(|_| MALFORMED)?;
            addresses.push(address.to_canonical());
        }
    }
    addresses
        .into_iter()
        .rev()
        .find(|address| !contains(trusted_proxies, *address))
        .ok_or("X-Forwarded-For names only trusted proxies")
}

/// A new token, which starts with `mfg_` so that secret scanners and people
/// recognise it.
pub(crate) fn generate_token() -> Result<String> {
    random_text().map(|text| format!("mfg_{text}"))
}

/// 32 random bytes, which nobody can guess.
pub(super) fn random_text() -> Result<String> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).context("could not generate a token")?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

/// The lowercase hex SHA-256 of a token, as `clients.yml` stores it.
pub(crate) fn token_hash(token: &str) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(token.as_bytes()) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    #[test]
    fn hashes_match_sha256sum() {
        assert_eq!(token_hash("test"), HASH);
    }

    #[test]
    fn valid_files_parse() {
        let clients = parse(&format!(
            "clients:\n  - name: a\n    token_hash: {HASH}\n    expires_at: 2027-06-30T00:00:00Z\n    allowed_ips: [192.0.2.10, 198.51.100.0/24, '2001:db8::/32']\n"
        ))
        .unwrap();
        assert_eq!(clients[0].allowed_ips.len(), 3);
        assert!(clients[0].expires_at.is_some());
        assert!(parse("clients: []\n").unwrap().is_empty());
    }

    #[test]
    fn one_bad_entry_rejects_the_file() {
        let other = HASH.replace('9', "8");
        let good = format!("  - {{name: a, token_hash: {HASH}, allowed_ips: [192.0.2.1]}}\n");
        for (entry, expected) in [
            (
                format!("{{name: a, token_hash: {other}, allowed_ips: [192.0.2.1]}}"),
                "listed twice",
            ),
            (
                format!("{{name: b, token_hash: {HASH}, allowed_ips: [192.0.2.1]}}"),
                "same token_hash",
            ),
            (
                "{name: b, token_hash: mfg_oops, allowed_ips: [192.0.2.1]}".into(),
                "64 lowercase hex",
            ),
            (
                format!(
                    "{{name: b, token_hash: {}, allowed_ips: [192.0.2.1]}}",
                    other.to_uppercase()
                ),
                "64 lowercase hex",
            ),
            (
                format!("{{name: b, token_hash: {other}, allowed_ips: []}}"),
                "must not be empty",
            ),
            (
                format!("{{name: b, token_hash: {other}}}"),
                "missing field `allowed_ips`",
            ),
            (
                format!("{{name: b, token_hash: {other}, allowed_ips: [example.com]}}"),
                "not an IP address or CIDR range",
            ),
            (
                format!("{{name: b, token_hash: {other}, allowed_ips: [192.0.2.1], admin: true}}"),
                "unknown field `admin`",
            ),
            (
                format!("{{name: b, token_hash: {other}, allowed_ips: [192.0.2.1], expires_at: }}"),
                "",
            ),
            (
                format!("{{name: '', token_hash: {other}, allowed_ips: [192.0.2.1]}}"),
                "must not be empty",
            ),
        ] {
            let error = match parse(&format!("clients:\n{good}  - {entry}\n")) {
                Err(error) => format!("{error:#}"),
                Ok(_) => panic!("accepted {entry}"),
            };
            assert!(error.contains(expected), "{entry}: {error}");
            assert!(!error.contains("mfg_oops"), "{error}");
        }
        assert!(parse("").is_err());
        assert!(parse("other: []\n").is_err());
    }

    fn address(peer: &str, forwarded: &[&str]) -> Result<String, &'static str> {
        let trusted = ["192.0.2.128/25", "::1"].map(|text| parse_network(text).unwrap());
        let mut headers = HeaderMap::new();
        for value in forwarded {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        client_address(peer.parse().unwrap(), &trusted, &headers).map(|ip| ip.to_string())
    }

    #[test]
    fn forwarded_addresses_count_only_from_trusted_proxies() {
        for (peer, forwarded, expected) in [
            // An untrusted peer's header is ignored, even a malformed one.
            ("192.0.2.1", &["198.51.100.5"][..], "192.0.2.1"),
            ("192.0.2.1", &["junk"], "192.0.2.1"),
            ("192.0.2.129", &[], "192.0.2.129"),
            ("192.0.2.129", &["198.51.100.5"], "198.51.100.5"),
            // The client can put anything on the left.
            (
                "192.0.2.129",
                &["203.0.113.9, 198.51.100.5"],
                "198.51.100.5",
            ),
            (
                "192.0.2.129",
                &["198.51.100.5, 192.0.2.130"],
                "198.51.100.5",
            ),
            // Several header lines are one list.
            (
                "192.0.2.129",
                &["203.0.113.9", "198.51.100.5"],
                "198.51.100.5",
            ),
            // IPv4-mapped addresses are the same as IPv4 ones.
            (
                "::ffff:192.0.2.129",
                &["::ffff:198.51.100.5"],
                "198.51.100.5",
            ),
            ("::1", &["2001:db8::5"], "2001:db8::5"),
        ] {
            assert_eq!(address(peer, forwarded).as_deref(), Ok(expected), "{peer}");
        }
        for forwarded in [
            &["junk"][..],
            &[""],
            &["junk, 198.51.100.5"],
            &["198.51.100.5,"],
            &["198.51.100.5:1234"],
            &["192.0.2.130"],
        ] {
            assert!(address("192.0.2.129", forwarded).is_err(), "{forwarded:?}");
        }
    }

    #[test]
    fn mapped_networks_become_ipv4() {
        for (text, inside, outside) in [
            ("::ffff:192.0.2.1", "192.0.2.1", "192.0.2.2"),
            ("::ffff:192.0.2.0/120", "192.0.2.9", "198.51.100.1"),
            ("192.0.2.0/24", "192.0.2.9", "198.51.100.1"),
            ("2001:db8::/32", "2001:db8::1", "2001:db9::1"),
            // A wide IPv6 range says nothing about IPv4.
            ("::/0", "2001:db8::1", "192.0.2.1"),
        ] {
            let networks = [parse_network(text).unwrap()];
            assert!(contains(&networks, inside.parse().unwrap()), "{text}");
            assert!(!contains(&networks, outside.parse().unwrap()), "{text}");
        }
    }

    #[test]
    fn tokens_are_random_and_recognisable() {
        let token = generate_token().unwrap();
        let random = token.strip_prefix("mfg_").unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(random).unwrap().len(), 32);
        assert_ne!(token, generate_token().unwrap());
    }
}
