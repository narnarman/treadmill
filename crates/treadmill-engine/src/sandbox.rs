//! From the `[sandbox]` table to the confinement of a command.
//!
//! The table says how; this module adds what only the engine knows: which
//! directories no command it runs is to see. Those are the home directory
//! of the engine's user, where keys and tokens lie, and the engine's own
//! state, where the journal and the engine's repository are.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use treadmill_core::{ExecutorConfig, SandboxConfig, SandboxKind, SandboxNetwork};
use treadmill_proc::{
    BASE_ENVIRONMENT, Bounds, Bwrap, Cancel, Capture, End, Env, Limits, Network, Sandbox, Spec,
    Stdin,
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
                bounds: Bounds {
                    memory_max: config.memory_max,
                    cpu_percent: config.cpu_percent,
                    tasks_max: config.tasks_max,
                    ..Bounds::default()
                },
                ..Bwrap::default()
            })
        }
    }
}

/// The confinement of what one executor runs: that of every command, with
/// what the executor's own table opens. An agent program reaches the
/// network unless its table says otherwise, because it has to call its
/// service; what the engine's own agent runs for a model does not.
#[must_use]
pub fn sandbox_of_executor(
    config: &SandboxConfig,
    executor: &ExecutorConfig,
    home: Option<&Path>,
    private: &[&Path],
) -> Sandbox {
    let network = match executor.sandbox.network {
        Some(SandboxNetwork::Deny) => Some(Network::Deny),
        Some(SandboxNetwork::Host) => Some(Network::Host),
        None if executor.api.is_none() => Some(Network::Host),
        None => None,
    };
    let paths = |list: &[String]| -> Vec<PathBuf> {
        list.iter().filter_map(|path| expand(path, home)).collect()
    };
    sandbox_of(config, home, private).opened(
        network,
        &paths(&executor.sandbox.read_only),
        &paths(&executor.sandbox.writable),
    )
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
    // First whether the group holds what was asked of it, then whether a
    // command runs confined in such a group.
    if let Some(bounds) = sandbox.bounds() {
        trial(&bounds.probe(spec.clone()), &file, cancel)
            .and_then(|said| bounds.kept(&said))
            .map_err(|why| format!("no group with the bounds can be had here: {why}"))?;
    }
    trial(&sandbox.wrap(spec, &[workdir]), &file, cancel)
        .map(|_| ())
        .map_err(|why| format!("the confinement cannot be set up here: {why}"))
}

/// One trial run. Its standard output when it ended well, with its files
/// removed; what it said on standard error otherwise.
fn trial(spec: &Spec, file: &dyn Fn(&str) -> PathBuf, cancel: &Cancel) -> Result<String, String> {
    let outcome = treadmill_proc::run(spec, cancel)
        .map_err(|error| format!("it could not be started: {error}"))?;
    match outcome.end {
        End::Exited { code: 0 } => {
            let said = std::fs::read(file("stdout")).unwrap_or_default();
            let _ = std::fs::remove_file(file("stdout"));
            let _ = std::fs::remove_file(file("stderr"));
            Ok(String::from_utf8_lossy(&said).into_owned())
        }
        End::Cancelled => Err("the run was cancelled".to_owned()),
        end => {
            let said = std::fs::read(file("stderr")).unwrap_or_default();
            let said = String::from_utf8_lossy(&said);
            let said = said.trim();
            Err(if said.is_empty() {
                format!("{end:?}")
            } else {
                format!("{end:?}: {said}")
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
            ..SandboxConfig::default()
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
    fn the_bounds_of_the_table_are_the_bounds_of_every_command() {
        let home = Path::new("/home/someone");
        let Sandbox::Bwrap(bwrap) = sandbox_of(&config(SandboxKind::Bwrap), Some(home), &[]) else {
            panic!("expected a confinement");
        };
        assert!(bwrap.bounds.is_empty());

        let mut bounded = config(SandboxKind::Bwrap);
        bounded.memory_max = Some(4 << 30);
        bounded.cpu_percent = Some(150);
        bounded.tasks_max = Some(256);
        let expected = Bounds {
            memory_max: Some(4 << 30),
            cpu_percent: Some(150),
            tasks_max: Some(256),
            ..Bounds::default()
        };
        let Sandbox::Bwrap(bwrap) = sandbox_of(&bounded, Some(home), &[]) else {
            panic!("expected a confinement");
        };
        assert_eq!(bwrap.bounds, expected);
        // An executor's own table opens paths and the network, not the
        // bounds.
        let executor = executor(
            "[executor.cli]\nkind = \"command\"\nargv = [\"agent\"]\nwritable = [\"~/.agent\"]\n",
        );
        let Sandbox::Bwrap(bwrap) = sandbox_of_executor(&bounded, &executor, Some(home), &[])
        else {
            panic!("expected a confinement");
        };
        assert_eq!(bwrap.bounds, expected);
    }

    fn executor(text: &str) -> ExecutorConfig {
        let config = treadmill_core::Config::from_toml_str(&format!(
            "version = 1\n[campaign]\nname = \"t\"\n[sandbox]\nkind = \"bwrap\"\n{text}"
        ))
        .unwrap_or_else(|error| panic!("{error}"));
        config.executors[0].clone()
    }

    #[test]
    fn an_agent_program_reaches_the_network_and_what_a_model_runs_does_not() {
        let home = Path::new("/home/someone");
        let mut closed = config(SandboxKind::Bwrap);
        closed.network = SandboxNetwork::Deny;
        let of = |executor: &ExecutorConfig| match sandbox_of_executor(
            &closed,
            executor,
            Some(home),
            &[],
        ) {
            Sandbox::Bwrap(bwrap) => bwrap,
            Sandbox::None => panic!("expected a confinement"),
        };
        let program = "[executor.a]\nkind = \"command\"\nargv = [\"agent\"]\n";
        let model = "[executor.a]\nkind = \"openai-compat\"\n\
                     base_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n";

        // The program has to call its service. What a model has run has
        // nothing to call: the engine asks the model.
        assert_eq!(of(&executor(program)).network, Network::Host);
        assert_eq!(of(&executor(model)).network, Network::Deny);
        // Either can be told otherwise.
        assert_eq!(
            of(&executor(&format!("{program}network = \"deny\"\n"))).network,
            Network::Deny
        );
        assert_eq!(
            of(&executor(&format!("{model}network = \"host\"\n"))).network,
            Network::Host
        );

        // The executor's own paths come after those of every command, and
        // the home and the rest stay hidden.
        let own = of(&executor(&format!(
            "{program}read_only = [\"~/.tool\"]\nwritable = [\"~/.agent\"]\n"
        )));
        assert_eq!(own.hidden, [home]);
        assert_eq!(
            own.read_only,
            [
                Path::new("/home/someone/.cargo"),
                Path::new("/opt/tools"),
                Path::new("/home/someone/.tool"),
            ]
        );
        assert_eq!(
            own.writable,
            [
                Path::new("/home/someone/cache"),
                Path::new("/home/someone/.agent"),
            ]
        );

        // Where nothing is confined, nothing is.
        assert_eq!(
            sandbox_of_executor(
                &config(SandboxKind::None),
                &executor(program),
                Some(home),
                &[]
            ),
            Sandbox::None
        );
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
