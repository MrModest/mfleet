use std::{env, ffi::OsString, path::PathBuf};

/// Returns the user configuration directory, if a base directory is available.
pub fn config_dir() -> Option<PathBuf> {
    resolve(
        env::var_os("MFLEET_CONFIG_DIR"),
        env::var_os("XDG_CONFIG_HOME"),
        env::home_dir,
    )
}

fn resolve(
    override_dir: Option<OsString>,
    xdg_config_home: Option<OsString>,
    home_dir: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }

    if let Some(dir) = xdg_config_home.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("mfleet"));
    }

    home_dir().map(|dir| dir.join(".config").join("mfleet"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_override_wins() {
        assert_eq!(
            resolve(Some("custom".into()), Some("xdg".into()), || unreachable!()),
            Some("custom".into())
        );
    }

    #[test]
    fn xdg_config_home_wins_over_home() {
        assert_eq!(
            resolve(None, Some("xdg".into()), || unreachable!()),
            Some(PathBuf::from("xdg").join("mfleet"))
        );
    }

    #[test]
    fn empty_environment_values_fall_back_to_home() {
        assert_eq!(
            resolve(Some("".into()), Some("".into()), || Some("home".into())),
            Some(PathBuf::from("home").join(".config").join("mfleet"))
        );
    }

    #[test]
    fn missing_home_with_no_overrides_has_no_config_dir() {
        assert_eq!(resolve(None, None, || None), None);
    }
}
