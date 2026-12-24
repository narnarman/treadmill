//! From the `[sandbox]` table to the confinement of a command.
//!
//! The table says how; this module adds what only the engine knows: which
//! directories no command it runs is to see. Those are the home directory
//! of the engine's user, where keys and tokens lie, and the engine's own
//! state, where the journal and the engine's repository are.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use treadmill_core::{SandboxConfig, SandboxKind, SandboxNetwork};
use treadmill_proc::{
    BASE_ENVIRONMENT, Bwrap, Cancel, Capture, End, Env, Limits, Network, Sandbox, Spec, Stdin,
};

/// How long the trial run of a confinement may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// Most of what a failed trial run wrote that is passed on.
const CHECK_NOTE_BYTES: u64 = 2048;

/// The home directory of the engine's user, as its environment names it.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// `path` with a leading `~/` replaced by `home`. `None` when it needs a
/// home directory and there is none.
fn expand(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    match path.strip_prefix("~/") {
        Some(rest) => home.map(|home| home.join(rest)),
        None => Some(PathBuf::from(path)),
    }
}

/// The confinement the table asks for. `home` is hidden from every
/// command, and so is each of `private`; what the table lists is given
/// back.
#[must_use]
pub fn sandbox_of(config: &SandboxConfig, home: Option<&Path>, private: &[&Path]) -> Sandbox {
    match config.kind {
        SandboxKind::None => Sandbox::None,
        SandboxKind::Bwrap => {
            let paths = |list: &[String]| -> Vec<PathBuf> {
                list.iter().filter_map(|path| expand(path, home)).collect()
            };
            Sandbox::Bwrap(Bwrap {
                network: match config.network {
                    SandboxNetwork::Deny => Network::Deny,
                    SandboxNetwork::Host => Network::Host,
                },
                hidden: home
                    .into_iter()
                    .chain(private.iter().copied())
                    .map(Path::to_owned)
                    .collect(),
                read_only: paths(&config.read_only),
                writable: paths(&config.writable),
                ..Bwrap::default()
            })
        }
    }
}

/// Runs nothing at all in the confinement, to find out whether it can be
/// set up here. A gate that cannot start because the machine does not
/// allow the confinement has not judged the change, and must not be taken
/// for a gate that failed.
///
/// `workdir` is given to the trial run as a gate would get it. Its output
/// goes to files in `out_dir`, which are removed when all is well.
///
/// # Errors
///
/// Returns what went wrong in words, with what the confinement said.
pub fn check(
    sandbox: &Sandbox,
    workdir: &Path,
    out_dir: &Path,
    cancel: &Cancel,
) -> Result<(), String> {
    if sandbox.is_none() {
        return Ok(());
    }
    let file = |stream: &str| out_dir.join(format!("sandbox-check.{stream}"));
    let spec = Spec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "exit 0".into()],
        cwd: Some(workdir.to_owned()),
        stdin: Stdin::Empty,
        env: Env {
            inherit: BASE_ENVIRONMENT.iter().map(OsString::from).collect(),
            set: Vec::new(),
        },
        limits: Limits {
            timeout: CHECK_TIMEOUT,
            idle_timeout: None,
            max_output_bytes: Some(1024 * 1024),
            term_grace: Duration::from_secs(2),
            drain_timeout: Duration::from_secs(2),
        },
        capture: Capture {
            stdout: file("stdout"),
            stderr: file("stderr"),
            max_bytes: CHECK_NOTE_BYTES,
        },
    };
    let outcome = treadmill_proc::run(&sandbox.wrap(spec, &[workdir]), cancel)
        .map_err(|error| format!("the confinement could not be started: {error}"))?;
    match outcome.end {
        End::Exited { code: 0 } => {
            let _ = std::fs::remove_file(file("stdout"));
            let _ = std::fs::remove_file(file("stderr"));
            Ok(())
        }
        End::Cancelled => Err("the run was cancelled".to_owned()),
        end => {
            let said = std::fs::read(file("stderr")).unwrap_or_default();
            let said = String::from_utf8_lossy(&said);
            let said = said.trim();
            Err(if said.is_empty() {
                format!("the confinement cannot be set up here ({end:?})")
            } else {
                format!("the confinement cannot be set up here ({end:?}): {said}")
            })
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use super::*;

    fn config(kind: SandboxKind) -> SandboxConfig {
        SandboxConfig {
            kind,
            network: SandboxNetwork::Host,
            read_only: vec!["~/.cargo".to_owned(), "/opt/tools".to_owned()],
            writable: vec!["~/cache".to_owned()],
            env_allow: Vec::new(),
        }
    }

    #[test]
    fn without_a_kind_nothing_is_confined() {
        let home = Path::new("/home/someone");
        assert_eq!(
            sandbox_of(&config(SandboxKind::None), Some(home), &[]),
            Sandbox::None
        );
    }

    #[test]
    fn the_home_and_the_engines_state_are_hidden_and_the_listed_paths_given_back() {
        let home = Path::new("/home/someone");
        let state = Path::new("/var/lib/treadmill/demo");
        let Sandbox::Bwrap(bwrap) = sandbox_of(&config(SandboxKind::Bwrap), Some(home), &[state])
        else {
            panic!("expected a confinement");
        };
        assert_eq!(bwrap.network, Network::Host);
        assert_eq!(bwrap.hidden, [home, state]);
        assert_eq!(
            bwrap.read_only,
            [Path::new("/home/someone/.cargo"), Path::new("/opt/tools")]
        );
        assert_eq!(bwrap.writable, [Path::new("/home/someone/cache")]);

        let mut closed = config(SandboxKind::Bwrap);
        closed.network = SandboxNetwork::Deny;
        let Sandbox::Bwrap(bwrap) = sandbox_of(&closed, Some(home), &[]) else {
            panic!("expected a confinement");
        };
        assert_eq!(bwrap.network, Network::Deny);
    }

    #[test]
    fn without_a_home_what_is_below_it_cannot_be_given() {
        let Sandbox::Bwrap(bwrap) = sandbox_of(&config(SandboxKind::Bwrap), None, &[]) else {
            panic!("expected a confinement");
        };
        assert!(bwrap.hidden.is_empty());
        assert_eq!(bwrap.read_only, [Path::new("/opt/tools")]);
        assert!(bwrap.writable.is_empty());
    }

    #[test]
    fn a_confinement_that_cannot_be_set_up_says_so_before_anything_is_judged() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Cancel::new();
        assert_eq!(
            check(&Sandbox::None, dir.path(), dir.path(), &cancel),
            Ok(())
        );

        // A program that is not bubblewrap and refuses everything.
        let refusing = Sandbox::Bwrap(Bwrap {
            program: "/bin/false".into(),
            ..Bwrap::default()
        });
        let error = check(&refusing, dir.path(), dir.path(), &cancel).unwrap_err();
        assert!(error.contains("cannot be set up here"), "{error}");
        assert!(dir.path().join("sandbox-check.stderr").exists());

        let missing = Sandbox::Bwrap(Bwrap {
            program: "/nowhere/bwrap".into(),
            ..Bwrap::default()
        });
        let error = check(&missing, dir.path(), dir.path(), &cancel).unwrap_err();
        assert!(
            error.contains("could not be started") || error.contains("cannot be set up here"),
            "{error}"
        );
    }
}
