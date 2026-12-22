use std::{env, ffi::OsString, path::PathBuf};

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
