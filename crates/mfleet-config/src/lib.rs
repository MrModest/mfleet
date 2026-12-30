use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

/// The settings file in the config directory.
pub const FILE_NAME: &str = "config.yml";

/// `config.yml`. Every section is optional, and so is the file.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub gateway: Option<Gateway>,
    pub approval: Option<Approval>,
}

/// The mfleet gateway this host uses, as written. The caller checks both
/// values. `token` may hold a credential by mistake, so there is no `Debug`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gateway {
    pub host: String,
    pub token: String,
}

/// Who approves requests that need the owner's consent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub telegram: Telegram,
}

/// A Telegram bot and the one user who may answer it, as written. The caller
/// checks the strings. `bot_token` may hold a credential by mistake, so there
/// is no `Debug`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    pub bot_token: String,
    pub user_id: u64,
    /// A Bot API server other than Telegram's own.
    pub api_url: Option<String>,
}

/// Reads `config.yml`; a missing file is an empty one.
pub fn load(config_dir: &Path) -> Result<Config> {
    let path = config_dir.join(FILE_NAME);
    let data = match fs::read_to_string(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let config: Option<Config> = serde_saphyr::from_str(&data).map_err(|error| {
        // The parser's message can quote a value, which may be a credential
        // in the wrong place, so only its position is reported.
        let line = error.location().map_or(0, |location| location.line());
        anyhow!(
            "invalid {} (line {line}): it takes only a `gateway` section with `host` and `token`, and an `approval` section with `telegram`, which has `bot_token`, `user_id` and an optional `api_url`",
            path.display()
        )
    })?;
    Ok(config.unwrap_or_default())
}

/// Returns the user configuration directory, if a base directory is available.
pub fn config_dir() -> Option<PathBuf> {
    resolve(
        env::var_os("MFLEET_CONFIG_DIR"),
        env::var_os("XDG_CONFIG_HOME"),
        env::home_dir,
        ".config",
    )
}

/// Returns the local, disposable cache directory.
pub fn cache_dir() -> Option<PathBuf> {
    resolve(
        env::var_os("MFLEET_CACHE_DIR"),
        env::var_os("XDG_CACHE_HOME"),
        env::home_dir,
        ".cache",
    )
}

/// Returns the directory for state that stays on this host, such as OAuth
/// tokens, if a base directory is available. Unlike the config directory it
/// is never meant to be synced across hosts.
pub fn state_dir() -> Option<PathBuf> {
    resolve(
        env::var_os("MFLEET_STATE_DIR"),
        env::var_os("XDG_STATE_HOME"),
        env::home_dir,
        ".local/state",
    )
}

/// `home_fallback` is the XDG default under the home directory.
fn resolve(
    override_dir: Option<OsString>,
    xdg_home: Option<OsString>,
    home_dir: impl FnOnce() -> Option<PathBuf>,
    home_fallback: &str,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }

    if let Some(dir) = xdg_home.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("mfleet"));
    }

    home_dir().map(|dir| dir.join(home_fallback).join("mfleet"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(yaml: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE_NAME), yaml).unwrap();
        load(dir.path())
    }

    #[test]
    fn config_file_and_its_sections_are_optional() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().gateway.is_none());
        assert!(load_text("").unwrap().gateway.is_none());
        assert!(load_text("# nothing\n").unwrap().gateway.is_none());
        let gateway = load_text("gateway:\n  host: https://a.example\n  token: ${secret:a.b}\n")
            .unwrap()
            .gateway
            .unwrap();
        assert_eq!(gateway.host, "https://a.example");
        assert_eq!(gateway.token, "${secret:a.b}");

        let telegram =
            "approval:\n  telegram:\n    bot_token: ${secret:a.b}\n    user_id: 5000000001\n";
        let config = load_text(telegram).unwrap();
        assert!(config.gateway.is_none());
        let telegram = config.approval.unwrap().telegram;
        assert_eq!(telegram.bot_token, "${secret:a.b}");
        assert_eq!(telegram.user_id, 5_000_000_001);
        assert!(telegram.api_url.is_none());
    }

    #[test]
    fn invalid_config_names_the_line_and_never_a_value() {
        for yaml in [
            "gateway: hunter2\n",
            "gateway:\n  token: hunter2\n",
            "gateway:\n  host: a\n  token: [hunter2]\n",
            "gateway:\n  host: a\n  token: b\n  hunter2: c\n",
            "gateway:\n  host: a\n  token: b\n  token: hunter2\n",
            "hunter2: 1\n",
            "approval: hunter2\n",
            "approval:\n  telegram:\n    bot_token: hunter2\n",
            "approval:\n  telegram:\n    bot_token: hunter2\n    user_id: -1\n",
            "approval:\n  telegram:\n    bot_token: hunter2\n    user_id: 1\n    chat: 2\n",
            "gateway: {host: hunter2\n",
        ] {
            let error = format!("{:#}", load_text(yaml).err().expect(yaml));
            assert!(error.contains("config.yml (line "), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn explicit_override_wins() {
        assert_eq!(
            resolve(
                Some("custom".into()),
                Some("xdg".into()),
                || unreachable!(),
                ".config"
            ),
            Some("custom".into())
        );
    }

    #[test]
    fn xdg_config_home_wins_over_home() {
        assert_eq!(
            resolve(None, Some("xdg".into()), || unreachable!(), ".config"),
            Some(PathBuf::from("xdg").join("mfleet"))
        );
    }

    #[test]
    fn empty_environment_values_fall_back_to_home() {
        assert_eq!(
            resolve(
                Some("".into()),
                Some("".into()),
                || Some("home".into()),
                ".config"
            ),
            Some(PathBuf::from("home").join(".config").join("mfleet"))
        );
    }

    #[test]
    fn state_dir_falls_back_to_local_state() {
        assert_eq!(
            resolve(None, None, || Some("home".into()), ".local/state"),
            Some(PathBuf::from("home/.local/state/mfleet"))
        );
    }

    #[test]
    fn cache_falls_back_to_home() {
        assert_eq!(
            resolve(None, None, || Some("home".into()), ".cache"),
            Some(PathBuf::from("home/.cache/mfleet"))
        );
    }

    #[test]
    fn missing_home_with_no_overrides_has_no_config_dir() {
        assert_eq!(resolve(None, None, || None, ".config"), None);
    }
}
