use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

use anyhow::{Context, Result, anyhow};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

const FILE_NAME: &str = "access-tokens.yml";

type Grants = BTreeMap<String, Grant>;

#[derive(Deserialize, Serialize)]
struct Grant {
    connector: String,
    tools: Vec<String>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Authorization {
    Granted,
    InvalidToken,
    ToolNotAllowed,
}

/// Returns the new credential once. Only its digest goes into the store.
pub fn mint(
    dir: &Path,
    connector: String,
    tools: Vec<String>,
    lifetime: TimeDelta,
) -> Result<(String, DateTime<Utc>)> {
    let path = dir.join(FILE_NAME);
    let _lock = lock(dir)?;
    let mut grants = read(&path)?;
    let created_at = Utc::now();
    prune(&mut grants, created_at);
    let expires_at = created_at
        .checked_add_signed(lifetime)
        .context("access token expiry is out of range")?;
    let mut random = [0; 32];
    getrandom::fill(&mut random).context("could not generate an access token")?;
    let token = format!("mfa_{}", URL_SAFE_NO_PAD.encode(random));
    grants.insert(
        digest(&token),
        Grant {
            connector,
            tools,
            created_at,
            expires_at,
        },
    );
    write(dir, &path, &grants)?;
    Ok((token, expires_at))
}

/// Checks a grant and removes expired grants under the same lock.
pub fn authorize(dir: &Path, connector: &str, tool: &str, token: &str) -> Result<Authorization> {
    let path = dir.join(FILE_NAME);
    let _lock = lock(dir)?;
    let mut grants = read(&path)?;
    let count = grants.len();
    prune(&mut grants, Utc::now());
    if grants.len() != count {
        write(dir, &path, &grants)?;
    }

    let Some(grant) = grants
        .get(&digest(token))
        .filter(|grant| grant.connector == connector)
    else {
        return Ok(Authorization::InvalidToken);
    };
    Ok(if grant.tools.iter().any(|allowed| allowed == tool) {
        Authorization::Granted
    } else {
        Authorization::ToolNotAllowed
    })
}

fn digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn prune(grants: &mut Grants, now: DateTime<Utc>) {
    grants.retain(|_, grant| grant.expires_at > now);
}

fn lock(dir: &Path) -> Result<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("could not create {}", dir.display()))?;
    let path = dir.join("access-tokens.yml.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("could not lock {}", path.display()))?;
    Ok(file)
}

fn read(path: &Path) -> Result<Grants> {
    match fs::read_to_string(path) {
        Ok(data) => serde_saphyr::from_str(&data)
            .map_err(|_| anyhow!("invalid access token file {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn write(dir: &Path, path: &Path, grants: &Grants) -> Result<()> {
    let mut temp = NamedTempFile::new_in(dir)
        .with_context(|| format!("could not create a file in {}", dir.display()))?;
    let yaml = serde_saphyr::to_string(grants).context("could not encode access token grants")?;
    temp.write_all(yaml.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .with_context(|| format!("could not write {}", temp.path().display()))?;
    temp.persist(path)
        .with_context(|| format!("could not replace {}", path.display()))?;
    File::open(dir)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("could not sync {}", dir.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::PermissionsExt, thread};

    use super::*;

    #[test]
    fn mint_writes_only_the_digest_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let tools = vec!["read".to_owned(), "list".to_owned()];
        let (token, expiry) = mint(
            dir.path(),
            "mail".into(),
            tools.clone(),
            TimeDelta::hours(2),
        )
        .unwrap();
        let encoded = token.strip_prefix("mfa_").expect("missing token prefix");
        assert_eq!(URL_SAFE_NO_PAD.decode(encoded).unwrap().len(), 32);

        let path = dir.path().join(FILE_NAME);
        let yaml = fs::read_to_string(&path).unwrap();
        assert!(!yaml.contains(&token));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let grants = read(&path).unwrap();
        assert_eq!(grants.len(), 1);
        let grant = &grants[&URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))];
        assert_eq!(grant.connector, "mail");
        assert_eq!(grant.tools, tools);
        assert_eq!(grant.expires_at, expiry);
        assert_eq!(grant.expires_at - grant.created_at, TimeDelta::hours(2));
    }

    #[test]
    fn read_treats_only_a_missing_file_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert!(read(&path).unwrap().is_empty());

        // An unreadable store must not look empty, or the next mint would replace it.
        fs::create_dir(&path).unwrap();
        let Err(error) = read(&path) else {
            panic!("reading a directory succeeded");
        };
        assert!(format!("{error:#}").contains("could not read"), "{error:#}");
    }

    fn past_grant(now: DateTime<Utc>) -> Grant {
        Grant {
            connector: "mail".into(),
            tools: vec!["read".into()],
            created_at: now - TimeDelta::hours(24),
            expires_at: now,
        }
    }

    #[test]
    fn grant_expires_at_its_deadline() {
        let now = Utc::now();
        let mut grants = BTreeMap::from([("expired".to_owned(), past_grant(now))]);
        prune(&mut grants, now);
        assert!(grants.is_empty());
    }

    #[test]
    fn mint_and_authorize_both_prune_expired_grants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let expired = Utc::now() - TimeDelta::seconds(1);
        write(
            dir.path(),
            &path,
            &BTreeMap::from([("expired".to_owned(), past_grant(expired))]),
        )
        .unwrap();
        let (token, _) = mint(
            dir.path(),
            "mail".into(),
            vec!["read".into()],
            TimeDelta::hours(1),
        )
        .unwrap();
        let mut grants = read(&path).unwrap();
        assert_eq!(grants.len(), 1);
        grants.insert("another-expired".to_owned(), past_grant(expired));
        write(dir.path(), &path, &grants).unwrap();

        assert_eq!(
            authorize(dir.path(), "mail", "read", &token).unwrap(),
            Authorization::Granted
        );
        let pruned = read(&path).unwrap();
        assert_eq!(pruned.len(), 1);
        assert!(pruned.contains_key(&digest(&token)));

        // Reading a current grant shouldn't rewrite the file.
        let original = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        File::open(&path).unwrap().set_modified(original).unwrap();
        assert_eq!(
            authorize(dir.path(), "mail", "read", &token).unwrap(),
            Authorization::Granted
        );
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), original);
    }

    #[test]
    fn parallel_mints_preserve_each_others_grants() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let start = std::sync::Barrier::new(4);
        thread::scope(|scope| {
            let jobs: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        mint(dir, "mail".into(), vec!["read".into()], TimeDelta::hours(1)).unwrap()
                    })
                })
                .collect();
            for job in jobs {
                let (token, _) = job.join().unwrap();
                assert_eq!(
                    authorize(dir, "mail", "read", &token).unwrap(),
                    Authorization::Granted
                );
            }
        });
        assert_eq!(read(&dir.join(FILE_NAME)).unwrap().len(), 4);
    }
}
