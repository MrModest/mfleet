use std::{
    cell::OnceCell,
    io,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// The sops-encrypted secrets file in the config directory.
pub const FILE_NAME: &str = "secrets.sops.yml";

/// Secrets from `secrets.sops.yml`, decrypted with `sops` on first use.
///
/// Decrypted values stay in memory and are never written to disk.
pub struct Secrets {
    path: PathBuf,
    tree: OnceCell<Value>,
}

impl Secrets {
    pub fn from_config_dir(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join(FILE_NAME),
            tree: OnceCell::new(),
        }
    }

    /// Returns the string at a dotted key path such as `github.token`.
    /// The file is decrypted on the first call only.
    pub fn get(&self, key: &str) -> Result<String> {
        let tree = match self.tree.get() {
            Some(tree) => tree,
            None => {
                let tree = decrypt("sops", &self.path, key)?;
                self.tree.get_or_init(|| tree)
            }
        };
        lookup(tree, key, &self.path)
    }
}

/// Runs `program`, which is always `sops` outside tests.
fn decrypt(program: &str, path: &Path, key: &str) -> Result<Value> {
    if !path.is_file() {
        bail!(
            "secret {key:?} is referenced, but the secrets file {} does not exist",
            path.display()
        );
    }
    let output = match Command::new(program)
        .args(["--decrypt", "--output-type", "json"])
        .arg(path)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "sops is not on PATH; it is needed to decrypt {}",
                path.display()
            )
        }
        Err(error) => return Err(error).context("could not run sops"),
    };
    if !output.status.success() {
        bail!(
            "sops could not decrypt {}:\n{}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    // The error from serde_json names a position, never the decrypted text.
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("sops returned invalid JSON for {}", path.display()))
}

fn lookup(tree: &Value, key: &str, path: &Path) -> Result<String> {
    let value = key
        .split('.')
        .try_fold(tree, |value, segment| value.get(segment));
    match value {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => bail!("secret {key:?} in {} is not a string", path.display()),
        None => bail!("secret {key:?} not found in {}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const PATH: &str = "secrets.sops.yml";

    fn tree() -> Value {
        json!({
            "github": {"token": "ghp_x", "nested": {"deep": "d"}},
            "port": 8080,
            "list": ["a"],
        })
    }

    #[test]
    fn finds_nested_strings() {
        assert_eq!(
            lookup(&tree(), "github.token", PATH.as_ref()).unwrap(),
            "ghp_x"
        );
        assert_eq!(
            lookup(&tree(), "github.nested.deep", PATH.as_ref()).unwrap(),
            "d"
        );
    }

    #[test]
    fn missing_key_names_the_key_and_file() {
        for key in ["github.missing", "missing", "github.token.more", "github."] {
            let error = lookup(&tree(), key, PATH.as_ref()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("secret {key:?} not found in {PATH}")
            );
        }
    }

    #[test]
    fn non_string_values_are_rejected_without_their_value() {
        for key in ["port", "github", "list"] {
            let error = lookup(&tree(), key, PATH.as_ref()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("secret {key:?} in {PATH} is not a string")
            );
        }
    }

    #[test]
    fn missing_file_is_reported_before_running_sops() {
        let dir = std::env::temp_dir().join("mfleet-secrets-test-missing");
        let secrets = Secrets::from_config_dir(&dir);
        let error = secrets.get("a.b").unwrap_err().to_string();
        assert!(error.contains("\"a.b\""), "{error}");
        assert!(
            error.contains(&dir.join(FILE_NAME).display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn decrypts_only_once() {
        let secrets = Secrets {
            path: PATH.into(),
            tree: OnceCell::from(tree()),
        };
        // The path does not exist, so this would fail if it decrypted again.
        assert_eq!(secrets.get("github.token").unwrap(), "ghp_x");
    }

    /// Runs `decrypt` with a stand-in for sops on an existing file.
    fn decrypt_error(program: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        format!("{:#}", decrypt(program, &path, "a").unwrap_err())
    }

    #[test]
    fn missing_program_is_reported_as_not_on_path() {
        let error = decrypt_error("mfleet-test-no-such-sops");
        assert!(error.starts_with("sops is not on PATH"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn other_spawn_failures_are_not_reported_as_missing() {
        // Running a directory fails with "permission denied", not "not found".
        let error = decrypt_error("/");
        assert!(error.starts_with("could not run sops: "), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn failed_or_garbled_sops_output_is_an_error() {
        let error = decrypt_error("false");
        assert!(error.starts_with("sops could not decrypt "), "{error}");
        // echo prints its arguments, which are not JSON.
        let error = decrypt_error("echo");
        assert!(
            error.starts_with("sops returned invalid JSON for "),
            "{error}"
        );
    }
}
