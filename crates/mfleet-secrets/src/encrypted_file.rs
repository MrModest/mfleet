//! A sops-encrypted file that mfleet itself writes, such as the OAuth token
//! store. Plaintext only ever passes through pipes to and from sops.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::{FILE_NAME, decrypt};

pub struct EncryptedFile {
    path: PathBuf,
    /// Always `sops` outside tests.
    program: OsString,
}

impl EncryptedFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            program: "sops".into(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Takes an exclusive lock that other processes wait for, released when
    /// the returned file is dropped. The lock lives in a separate `.lock`
    /// file, because writing replaces the data file.
    pub fn lock(&self) -> Result<File> {
        let mut name = self.path.clone().into_os_string();
        name.push(".lock");
        let path = PathBuf::from(name);
        create_parent(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        // ponytail: blocks the thread while another process holds the lock,
        // which is fine for a CLI with nothing else to run meanwhile.
        file.lock()
            .with_context(|| format!("could not lock {}", path.display()))?;
        Ok(file)
    }

    /// Decrypts the file, returning None when it does not exist.
    pub fn read(&self) -> Result<Option<Value>> {
        if !self.path.exists() {
            return Ok(None);
        }
        decrypt(&self.program, &self.path).map(Some)
    }

    /// Encrypts `value` for the age recipients and replaces the file.
    /// The plaintext goes to sops through a pipe; only the encrypted output
    /// touches the disk, first in a temporary file next to the target (mode
    /// 0600), which is then renamed over it so readers never see a partial file.
    pub fn write(&self, value: &Value, recipients: &[String]) -> Result<()> {
        let dir = create_parent(&self.path)?;
        let encrypted = encrypt(&self.program, value, recipients, &self.path)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)
            .with_context(|| format!("could not create a file in {}", dir.display()))?;
        temp.write_all(&encrypted)
            .and_then(|()| temp.as_file().sync_all())
            .with_context(|| format!("could not write {}", temp.path().display()))?;
        temp.persist(&self.path)
            .with_context(|| format!("could not replace {}", self.path.display()))?;
        Ok(())
    }
}

/// Creates the parent directory, private to the user, and returns it.
fn create_parent(path: &Path) -> Result<&Path> {
    let dir = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("could not create {}", dir.display()))?;
    Ok(dir)
}

fn encrypt(program: &OsStr, value: &Value, recipients: &[String], path: &Path) -> Result<Vec<u8>> {
    let mut child = match Command::new(program)
        .args(["encrypt", "--input-type", "json", "--output-type", "yaml"])
        .arg("--age")
        .arg(recipients.join(","))
        // sops needs a file name when reading stdin; it only names the output.
        .arg("--filename-override")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "sops is not on PATH; it is needed to encrypt {}",
                path.display()
            )
        }
        Err(error) => return Err(error).context("could not run sops"),
    };
    let mut stdin = child.stdin.take().context("sops has no stdin")?;
    // A few kilobytes fit in the pipe, so this cannot block on sops's output.
    let written = serde_json::to_writer(&mut stdin, value);
    drop(stdin);
    let output = child.wait_with_output().context("could not run sops")?;
    written.context("could not pass the data to sops")?;
    if !output.status.success() {
        bail!(
            "sops could not encrypt {}:\n{}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    Ok(output.stdout)
}

/// Returns the age recipients of `<config dir>/secrets.sops.yml`, read from
/// its unencrypted sops metadata without decrypting anything.
pub fn age_recipients(config_dir: &Path) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct File {
        sops: Option<Sops>,
    }
    #[derive(Deserialize)]
    struct Sops {
        #[serde(default)]
        age: Vec<Age>,
    }
    #[derive(Deserialize)]
    struct Age {
        recipient: String,
    }

    let path = config_dir.join(FILE_NAME);
    let data = match fs::read_to_string(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => bail!(
            "OAuth tokens are encrypted for the age recipients of {}, but that file does not exist; create it with sops and an age key",
            path.display()
        ),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let file: File = serde_saphyr::from_str(&data)
        .with_context(|| format!("could not read the sops metadata of {}", path.display()))?;
    let recipients: Vec<String> = file
        .sops
        .map(|sops| sops.age.into_iter().map(|age| age.recipient).collect())
        .unwrap_or_default();
    if recipients.is_empty() {
        bail!(
            "OAuth tokens are encrypted for the age recipients of {}, but it has none; encrypt it with an age key",
            path.display()
        );
    }
    Ok(recipients)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_age_recipients_from_sops_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(
            &path,
            "a: ENC[x]\nsops:\n  age:\n    - recipient: age1one\n      enc: x\n    - recipient: age1two\n  version: 3.13.3\n",
        )
        .unwrap();
        assert_eq!(age_recipients(dir.path()).unwrap(), ["age1one", "age1two"]);

        for data in ["a: b\n", "sops:\n  pgp: []\n", "sops:\n  age: []\n"] {
            fs::write(&path, data).unwrap();
            let error = age_recipients(dir.path()).unwrap_err().to_string();
            assert!(error.contains("has none"), "{data}: {error}");
        }
        fs::remove_file(&path).unwrap();
        let error = age_recipients(dir.path()).unwrap_err().to_string();
        assert!(error.contains("does not exist"), "{error}");
    }

    #[test]
    fn missing_file_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = EncryptedFile::new(dir.path().join("x.sops.yml"));
        assert!(file.read().unwrap().is_none());
    }

    /// Writes a stand-in for sops that records its stdin and arguments, and
    /// prints `output`.
    fn fake_sops(dir: &Path, output: &str) -> PathBuf {
        let program = dir.join("fake-sops");
        let script = format!(
            "#!/bin/sh\ncat > '{0}/stdin'\necho \"$@\" > '{0}/args'\nprintf '%s' '{output}'\n",
            dir.display()
        );
        // See decrypts_only_once in lib.rs for why a child writes the script.
        let status = Command::new("sh")
            .args(["-c", "printf '%s' \"$1\" > \"$2\" && chmod +x \"$2\"", "sh"])
            .arg(&script)
            .arg(&program)
            .status()
            .unwrap();
        assert!(status.success());
        program
    }

    #[test]
    fn write_pipes_plaintext_and_renames_the_encrypted_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let file = EncryptedFile {
            program: fake_sops(dir.path(), "encrypted").into(),
            ..EncryptedFile::new(state.join("tokens.sops.yml"))
        };
        file.write(
            &json!({"token": "hunter2"}),
            &["age1a".into(), "age1b".into()],
        )
        .unwrap();

        assert_eq!(fs::read_to_string(file.path()).unwrap(), "encrypted");
        let mode = fs::metadata(file.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let mode = fs::metadata(&state).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // Plaintext reached sops on stdin and nowhere else.
        assert_eq!(
            fs::read_to_string(dir.path().join("stdin")).unwrap(),
            r#"{"token":"hunter2"}"#
        );
        let args = fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(args.contains("--age age1a,age1b"), "{args}");
        assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    }

    #[test]
    fn failed_encryption_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens.sops.yml");
        fs::write(&path, "old").unwrap();
        let file = EncryptedFile {
            program: "false".into(),
            ..EncryptedFile::new(path.clone())
        };
        let error = file.write(&json!({}), &["age1a".into()]).unwrap_err();
        assert!(error.to_string().starts_with("sops could not encrypt"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn lock_is_exclusive_across_handles() {
        let dir = tempfile::tempdir().unwrap();
        let file = EncryptedFile::new(dir.path().join("tokens.sops.yml"));
        let held = file.lock().unwrap();
        // flock locks belong to the open file, so a second open conflicts
        // just as another process would.
        let other = File::open(dir.path().join("tokens.sops.yml.lock")).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(held);
        other.try_lock().unwrap();
    }
}
