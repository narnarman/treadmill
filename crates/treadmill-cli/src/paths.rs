//! Finding the state directory.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::CliError;

/// Longest accepted campaign name.
const MAX_NAME_LEN: usize = 63;

/// The environment variables that locate state, captured once so the lookup
/// is a pure function.
#[derive(Debug, Default)]
pub(crate) struct Env {
    /// `STATE_DIRECTORY`, set by systemd for units with `StateDirectory=`.
    pub(crate) state_directory: Option<OsString>,
    /// `XDG_STATE_HOME`.
    pub(crate) xdg_state_home: Option<OsString>,
    /// `HOME`.
    pub(crate) home: Option<OsString>,
}

impl Env {
    pub(crate) fn from_process() -> Self {
        let read = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        Self {
            state_directory: read("STATE_DIRECTORY"),
            xdg_state_home: read("XDG_STATE_HOME"),
            home: read("HOME"),
        }
    }
}

/// Checks a campaign name: `[a-z0-9][a-z0-9-]{0,62}`.
///
/// The name becomes a directory name and, later, part of branch names and
/// unit names, so it is kept to what is safe everywhere.
pub(crate) fn validate_campaign_name(name: &str) -> Result<(), CliError> {
    let mut bytes = name.bytes();
    let first_ok = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let rest_ok =
        bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if first_ok && rest_ok && name.len() <= MAX_NAME_LEN {
        Ok(())
    } else {
        Err(CliError::Usage(format!(
            "invalid campaign name {name:?}: use 1 to {MAX_NAME_LEN} lowercase letters, digits \
             and hyphens, starting with a letter or digit"
        )))
    }
}

/// Picks the state directory.
///
/// In order: the explicit directory; `$STATE_DIRECTORY/<name>` (the first
/// entry if systemd lists several); `$XDG_STATE_HOME/treadmill/<name>`;
/// `$HOME/.local/state/treadmill/<name>`.
pub(crate) fn resolve_state_dir(
    explicit: Option<&Path>,
    campaign: Option<&str>,
    env: &Env,
) -> Result<PathBuf, CliError> {
    if let Some(name) = campaign {
        validate_campaign_name(name)?;
    }
    if let Some(dir) = explicit.filter(|dir| !dir.as_os_str().is_empty()) {
        return Ok(dir.to_owned());
    }
    let Some(name) = campaign else {
        return Err(CliError::Usage(
            "which campaign? Give --campaign <NAME> or --state-dir <DIR>".to_owned(),
        ));
    };

    if let Some(listed) = &env.state_directory {
        let first = std::env::split_paths(listed)
            .next()
            .filter(|path| path.is_absolute());
        if let Some(first) = first {
            return Ok(first.join(name));
        }
    }
    // The XDG specification says a relative path here must be ignored.
    if let Some(base) = env
        .xdg_state_home
        .as_ref()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(base.join("treadmill").join(name));
    }
    if let Some(home) = env
        .home
        .as_ref()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(home
            .join(".local")
            .join("state")
            .join("treadmill")
            .join(name));
    }
    Err(CliError::Usage(
        "cannot work out the state directory: HOME is not set. Give --state-dir <DIR>".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(state_directory: Option<&str>, xdg: Option<&str>, home: Option<&str>) -> Env {
        Env {
            state_directory: state_directory.map(OsString::from),
            xdg_state_home: xdg.map(OsString::from),
            home: home.map(OsString::from),
        }
    }

    #[test]
    fn names_are_checked() {
        for good in ["a", "demo", "trpg-engine", "0day", &"x".repeat(63)] {
            assert!(validate_campaign_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-demo",
            "Demo",
            "a_b",
            "a/b",
            "..",
            "a b",
            "한글",
            &"x".repeat(64),
        ] {
            assert!(validate_campaign_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_explicit_directory_wins() {
        let all = env(Some("/var/lib/treadmill"), Some("/xdg"), Some("/home/u"));
        let dir = resolve_state_dir(Some(Path::new("/tmp/x")), Some("demo"), &all).unwrap();
        assert_eq!(dir, Path::new("/tmp/x"));
        let dir = resolve_state_dir(Some(Path::new("relative/x")), None, &all).unwrap();
        assert_eq!(dir, Path::new("relative/x"));
    }

    #[test]
    fn the_fallbacks_apply_in_order() {
        let all = env(
            Some("/var/lib/treadmill:/var/lib/other"),
            Some("/xdg"),
            Some("/home/u"),
        );
        assert_eq!(
            resolve_state_dir(None, Some("demo"), &all).unwrap(),
            Path::new("/var/lib/treadmill/demo")
        );
        let no_systemd = env(None, Some("/xdg"), Some("/home/u"));
        assert_eq!(
            resolve_state_dir(None, Some("demo"), &no_systemd).unwrap(),
            Path::new("/xdg/treadmill/demo")
        );
        let relative_xdg = env(None, Some("xdg"), Some("/home/u"));
        assert_eq!(
            resolve_state_dir(None, Some("demo"), &relative_xdg).unwrap(),
            Path::new("/home/u/.local/state/treadmill/demo")
        );
    }

    #[test]
    fn missing_information_is_a_usage_error() {
        let all = env(None, None, Some("/home/u"));
        assert!(matches!(
            resolve_state_dir(None, None, &all),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            resolve_state_dir(None, Some("demo"), &Env::default()),
            Err(CliError::Usage(_))
        ));
        // A bad name is refused even when the directory is explicit.
        assert!(matches!(
            resolve_state_dir(Some(Path::new("/tmp/x")), Some("Bad Name"), &all),
            Err(CliError::Usage(_))
        ));
        // An empty explicit directory counts as not given.
        assert!(matches!(
            resolve_state_dir(Some(Path::new("")), None, &all),
            Err(CliError::Usage(_))
        ));
    }
}
