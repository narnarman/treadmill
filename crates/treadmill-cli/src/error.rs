//! Errors of the command-line interface and their exit codes.

use std::io;
use std::path::PathBuf;

use treadmill_core::ConfigError;
use treadmill_engine::gates::GateError;
use treadmill_ledger::Error as LedgerError;

/// Exit codes. Part of the command-line contract: schedulers and scripts
/// branch on them.
pub(crate) mod exit {
    /// Something failed that is not covered below, such as an I/O error. Also
    /// the answer of `gate run` when the gates did not pass.
    pub(crate) const FAILURE: u8 = 1;
    /// The command line or the environment is wrong.
    pub(crate) const USAGE: u8 = 2;
    /// The ledger is damaged, lost records, or cannot be read by this version.
    pub(crate) const LEDGER: u8 = 3;
    /// A tick found the campaign halted: it will do nothing until somebody
    /// resumes it.
    pub(crate) const HALTED: u8 = 4;
    /// Another process holds the campaign's run lock.
    pub(crate) const BUSY: u8 = 5;
    /// The campaign is not in a state that allows the command.
    pub(crate) const NOT_ALLOWED: u8 = 6;
    /// The watchdog found something a person should hear about.
    pub(crate) const ALARM: u8 = 7;
}

/// Shown at the end of `--help`.
pub(crate) const EXIT_CODE_HELP: &str = "\
Exit codes:
  0  success
  1  failure, such as an I/O error; for `gate run`, the gates did not pass;
     for `tick`, a step failed and will be tried again; for `doctor`, a
     check failed
  2  wrong usage, environment or configuration
  3  the ledger is damaged, lost records, or needs a newer version
  4  for `tick`: the campaign is halted and waits for `resume`
  5  another treadmill process is using the campaign
  6  the campaign's state does not allow the command
  7  for `watchdog`: the campaign needs a person";

#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    /// The command line or the environment is wrong.
    #[error("{0}")]
    Usage(String),
    /// The ledger reported a problem.
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    /// `state.json` exists but cannot be used.
    #[error("the state snapshot {} cannot be used: {reason}", path.display())]
    Snapshot { path: PathBuf, reason: String },
    /// The run lock is held.
    #[error("{}", busy_message(dir, *holder))]
    Busy { dir: PathBuf, holder: Option<u32> },
    /// The campaign's state does not allow the command.
    #[error("{0}")]
    NotAllowed(String),
    /// The configuration file cannot be read.
    #[error("cannot read the configuration {}: {source}", path.display())]
    ConfigFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The configuration file was read and is not acceptable.
    #[error("the configuration {} cannot be used:\n{error}", path.display())]
    Config { path: PathBuf, error: ConfigError },
    /// The gates could not be run at all.
    #[error(transparent)]
    Gate(#[from] GateError),
    /// The gates ran and the verdict is a fail.
    #[error("the gates did not pass: {0}")]
    GatesFailed(String),
    /// The experiments ran and did not give every metric a value the
    /// campaign could use.
    #[error("the experiments did not give what a campaign needs: {0}")]
    ExperimentsFailed(String),
    /// The run was interrupted by a signal. The field says what was
    /// running.
    #[error("interrupted before the {0} finished")]
    Interrupted(&'static str),
    /// The configuration on the base branch of the campaign's repository
    /// cannot be used.
    #[error("{0}")]
    CampaignConfig(String),
    /// Something outside the engine did not work: the repository, the
    /// remote, the forge.
    #[error("{0}")]
    World(String),
    /// A tick found the campaign halted.
    #[error("the campaign is halted ({0}); `treadmill resume` restarts it")]
    Halted(String),
    /// A tick ended with a step that failed for a reason outside the work.
    #[error("a step failed and will be tried again by a later tick: {0}")]
    Trouble(String),
    /// `doctor` found something that keeps the campaign from running.
    #[error("{0}")]
    ChecksFailed(String),
    /// `watchdog` found something a person should hear about.
    #[error("{}", .0.join("\n"))]
    Alarm(Vec<String>),
    /// None of the campaigns `run` was to keep going is left, and these
    /// could not be. Why was said when each of them ended.
    #[error("could not keep {} going", .names.join(", "))]
    GaveUp { names: Vec<String>, code: u8 },
    /// A file system operation outside the ledger failed.
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    /// The output could not be written.
    #[error("cannot write the output: {0}")]
    Output(#[source] io::Error),
    /// The system clock is before year 0 or after year 9999.
    #[error("the system clock is outside the supported range")]
    Clock,
    /// A bug.
    #[error("internal error: {0}")]
    Internal(String),
}

fn busy_message(dir: &std::path::Path, holder: Option<u32>) -> String {
    let who = holder.map_or_else(String::new, |pid| format!(" (process {pid})"));
    format!(
        "another treadmill process{who} is using {}; try again when it has finished",
        dir.display()
    )
}

impl CliError {
    pub(crate) fn io(context: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let context = context.into();
        move |source| Self::Io { context, source }
    }

    pub(crate) fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_)
            | Self::ConfigFile { .. }
            | Self::Config { .. }
            | Self::CampaignConfig(_)
            | Self::Gate(GateError::OutDir { .. } | GateError::Workdir { .. }) => exit::USAGE,
            Self::Gate(GateError::Supervisor { .. } | GateError::Sandbox { .. })
            | Self::GatesFailed(_)
            | Self::ExperimentsFailed(_)
            | Self::Interrupted(_)
            | Self::World(_)
            | Self::Trouble(_)
            | Self::ChecksFailed(_) => exit::FAILURE,
            Self::Halted(_) => exit::HALTED,
            Self::Alarm(_) => exit::ALARM,
            Self::GaveUp { code, .. } => *code,
            Self::Ledger(error) => match error {
                LedgerError::Corrupt { .. }
                | LedgerError::UnsupportedVersion { .. }
                | LedgerError::Regressed { .. }
                | LedgerError::Diverged { .. }
                | LedgerError::Replay { .. } => exit::LEDGER,
                _ => exit::FAILURE,
            },
            Self::Snapshot { .. } => exit::LEDGER,
            Self::Busy { .. } => exit::BUSY,
            Self::NotAllowed(_) => exit::NOT_ALLOWED,
            Self::Io { .. } | Self::Output(_) | Self::Clock | Self::Internal(_) => exit::FAILURE,
        }
    }

    /// What the operator can do about it, when there is something specific.
    pub(crate) fn hint(&self) -> Option<&'static str> {
        match self {
            Self::Ledger(LedgerError::Corrupt { .. }) => Some(
                "Nothing was changed. Restore the ledger directory from a copy, or inspect the \
                 named file at the given offset. The engine never repairs this by guessing.",
            ),
            Self::Ledger(LedgerError::Regressed { .. } | LedgerError::Diverged { .. }) => Some(
                "Records that were acknowledged earlier are missing. Nothing was changed. \
                 Restore the ledger directory from a copy if you can. If the records are gone \
                 for good, run `treadmill ledger accept-loss` to continue from what is left.",
            ),
            Self::Ledger(LedgerError::UnsupportedVersion { .. } | LedgerError::Replay { .. }) => {
                Some(
                    "The ledger may have been written by a newer version of treadmill. \
                     Nothing was changed.",
                )
            }
            Self::Snapshot { .. } => Some(
                "The snapshot is derived from the journal. Deleting it is safe and makes the \
                 next command rebuild it, at the price of skipping the lost-record check once.",
            ),
            _ => None,
        }
    }

    /// True when the reader of our output went away, which is not an error.
    pub(crate) fn is_broken_pipe(&self) -> bool {
        matches!(self, Self::Output(error) if error.kind() == io::ErrorKind::BrokenPipe)
    }
}
