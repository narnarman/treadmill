//! The programs that do the work of a phase.
//!
//! The engine writes no code. In the plan, build and feedback phases it hands
//! a prompt to an *executor* and waits for it to end. This crate defines
//! that hand-over ([`Executor`], [`AgentRequest`], [`AgentOutcome`]), one
//! executor that covers every agent with a command line
//! ([`CommandExecutor`]), and the rendering of prompts from templates
//! ([`Template`]).
//!
//! Four rules shape the interface:
//!
//! 1. **What an agent says is not evidence.** An outcome tells how the
//!    program ended and what it consumed. Whether the work is any good is
//!    decided elsewhere, from the working tree and the gates. The final
//!    message is kept for people to read.
//! 2. **Every call starts fresh.** Nothing is carried from one call to the
//!    next by the executor. What a later call must know is in files of the
//!    repository.
//! 3. **A call always ends.** The supervisor in `treadmill-proc` enforces
//!    the time limit, the idle limit and the output limit, and ends the
//!    whole process group. An executor does not rely on the agent's own
//!    limits.
//! 4. **The agent sees only what it is given.** Its environment starts
//!    empty: the basic variables every command gets, plus the names the
//!    configuration allows. A credential of the engine is not among them
//!    unless it is named.
//!
//! The second executor, [`ApiExecutor`], needs no agent program: it talks to
//! a model server itself. [`chat`] is the shape of a request and of its
//! answer, [`tools`] what such a model may do in a working tree, [`session`]
//! the loop that asks it, turn after turn, until one of a fixed number of
//! ways out is taken, and [`api`] what makes an executor of the three. How
//! a request gets to the server is left to whoever builds the executor
//! ([`Wire`]).
//!
//! The interface is synchronous, like the rest of the engine below the
//! tick: a call blocks until the program is gone.
//!
//! # Example
//!
//! ```
//! use std::time::Duration;
//! use treadmill_agent::{
//!     AgentRequest, AgentStatus, Cancel, CommandExecutor, Executor, Sandbox,
//! };
//! use treadmill_core::{Config, Phase};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Any program that reads a prompt can be an agent. This one "works" by
//! // writing the prompt it was given into a file.
//! let config = Config::from_toml_str(
//!     r#"
//!     version = 1
//!     [campaign]
//!     name = "demo"
//!     [executor.copy]
//!     kind = "command"
//!     argv = ["/bin/sh", "-c", "cat > answer.txt"]
//!     "#,
//! )?;
//! let executor = CommandExecutor::new(config.executors[0].clone());
//!
//! let dir = tempfile::tempdir()?;
//! let (tree, out) = (dir.path().join("tree"), dir.path().join("out"));
//! std::fs::create_dir(&tree)?;
//!
//! let outcome = executor.run(
//!     &AgentRequest {
//!         iter: 1,
//!         phase: Phase::Build,
//!         attempt: 1,
//!         prompt: "Add the missing test.\n",
//!         workdir: &tree,
//!         out_dir: &out,
//!         time_left: Some(Duration::from_secs(30)),
//!         sandbox: &Sandbox::None,
//!     },
//!     &Cancel::new(),
//! )?;
//!
//! assert_eq!(outcome.status, AgentStatus::Completed);
//! assert_eq!(std::fs::read_to_string(tree.join("answer.txt"))?, "Add the missing test.\n");
//! // The record of the call is outside the tree the agent works in.
//! assert!(outcome.files.prompt.starts_with(&out));
//! # Ok(())
//! # }
//! ```

#[cfg(not(unix))]
compile_error!(
    "treadmill-agent runs agents under a Unix process supervisor and supports Unix only"
);

pub mod api;
pub mod chat;
mod command;
mod error;
mod limit;
mod prompt;
pub mod session;
pub mod tools;
mod usage;

use std::path::{Path, PathBuf};
use std::time::Duration;

use treadmill_core::{Phase, Timestamp, Usage};

pub use api::{ApiExecutor, Wire, WireAnswer, WireCall, WireError};
pub use command::{
    ATTEMPT_VARIABLE, CommandExecutor, EXECUTOR_VARIABLE, ITERATION_VARIABLE,
    MAX_ARGUMENT_PROMPT_BYTES, MAX_FINAL_MESSAGE_BYTES, PHASE_VARIABLE, TRANSCRIPT_BYTES,
};
pub use error::AgentError;
pub use prompt::{OPEN_BRACES, RenderError, Rendered, Template};
pub use treadmill_proc::{Cancel, End, Sandbox};

/// Something that can do the work of a phase when given a prompt.
pub trait Executor: Send + Sync {
    /// The name the configuration gives this executor.
    fn name(&self) -> &str;

    /// Makes one call and waits until it has ended and nothing it started
    /// is left running.
    ///
    /// A call that was made and went badly is an [`AgentOutcome`] with a
    /// status that says how. Setting `cancel` ends the call early; the
    /// outcome is then [`AgentStatus::Cancelled`].
    ///
    /// # Errors
    ///
    /// Returns an error only when the call could not be made at all: the
    /// request is unusable, a file of the call cannot be written, or the
    /// program cannot be started. No attempt has been spent then, and
    /// trying again without changing something is pointless.
    fn run(&self, request: &AgentRequest<'_>, cancel: &Cancel) -> Result<AgentOutcome, AgentError>;
}

/// One call of an agent: one phase, one piece of work.
#[derive(Clone, Copy, Debug)]
pub struct AgentRequest<'a> {
    /// The iteration the call belongs to.
    pub iter: u64,
    /// The phase whose work this is.
    pub phase: Phase,
    /// Which attempt of the phase this is, from 1. Together with the phase
    /// it names the files of the call, so a repeated attempt number
    /// overwrites the record of the earlier call.
    pub attempt: u32,
    /// The finished prompt.
    pub prompt: &'a str,
    /// Where the agent works: the working tree of the iteration. The
    /// program starts here.
    pub workdir: &'a Path,
    /// Where the files of the call go: the prompt as given, everything the
    /// program printed, its final message. Created if missing, readable by
    /// the owner only. It must not be inside `workdir`: the record of a call
    /// is not part of the change the call makes, and not for the agent to
    /// edit.
    pub out_dir: &'a Path,
    /// Time left in the budgets the call is charged to. The call is stopped
    /// at the shorter of this and the executor's own time limit. `None`
    /// leaves only the executor's limit.
    pub time_left: Option<Duration>,
    /// How the programs of the call are confined: the agent program
    /// itself, or what the engine's own agent runs for a model. Each gets
    /// the working tree to write in.
    pub sandbox: &'a Sandbox,
}

/// How a call ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    /// The program ran and exited with code zero. This says nothing about
    /// the quality of its work.
    Completed,
    /// It ran longer than allowed and was stopped.
    TimedOut,
    /// It printed nothing for longer than allowed and was stopped.
    Stalled,
    /// It failed because an allowance of its provider is used up or its
    /// requests are being throttled. Calling again right away is pointless,
    /// and the failure says nothing about the work.
    RateLimited {
        /// When the allowance is back, if the program said so in a form
        /// that can be read. No shipped reader finds one yet: the programs
        /// print the time for people, in local time and without a date.
        until: Option<Timestamp>,
    },
    /// The server that has the model did not do its part: it could not be
    /// reached, kept failing, or does not know the key or the model. That
    /// says nothing about the work either.
    Unavailable {
        /// What happened, in one line.
        reason: String,
        /// Whether the server had given at least one answer in this call
        /// before that. Then something was done, and the same conversation
        /// may be what brings the server down.
        answered: bool,
    },
    /// It ended in any other way that is not success.
    Failed {
        /// What happened, in one line: the exit code or signal, and the
        /// program's own word on it where it gave one.
        reason: String,
    },
    /// The call was ended from outside, through [`Cancel`].
    Cancelled,
}

impl AgentStatus {
    /// A stable lowercase name: `completed`, `timed_out`, `stalled`,
    /// `rate_limited`, `unavailable`, `failed` or `cancelled`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::TimedOut => "timed_out",
            Self::Stalled => "stalled",
            Self::RateLimited { .. } => "rate_limited",
            Self::Unavailable { .. } => "unavailable",
            Self::Failed { .. } => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What a call consumed, as far as the program reported it.
///
/// `None` means "not reported", which is different from zero. Time is not
/// here: the engine measures that itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentUsage {
    /// Tokens sent to models, with the ones served from a cache.
    pub tokens_in: Option<u64>,
    /// Tokens received from models.
    pub tokens_out: Option<u64>,
    /// How many of `tokens_in` were read from a cache. They are billed at a
    /// lower rate; the number is kept for reports.
    pub cached_tokens_in: Option<u64>,
    /// What the call cost, in millionths of a US dollar.
    pub cost_micros: Option<u64>,
    /// True when `cost_micros` is the program's own estimate and not a
    /// bill.
    pub cost_is_estimate: bool,
    /// How many turns the agent took.
    pub turns: Option<u64>,
}

impl AgentUsage {
    /// The charge to record for a call that ran for `duration`: the usage,
    /// and whether part of it is an estimate.
    ///
    /// Every call is charged its time and counts as one agent run. Tokens
    /// and cost are charged as reported; what was not reported is charged
    /// as zero, because a made-up number would be worse than none. A limit
    /// on tokens or cost therefore does not see an executor that does not
    /// report them.
    #[must_use]
    pub fn charge(&self, duration: Duration) -> (Usage, bool) {
        let usage = Usage {
            tokens_in: self.tokens_in.unwrap_or(0),
            tokens_out: self.tokens_out.unwrap_or(0),
            cost_micros: self.cost_micros.unwrap_or(0),
            agent_runs: 1,
            ..Usage::from_wall_clock(duration)
        };
        (usage, self.cost_is_estimate && self.cost_micros.is_some())
    }
}

/// The files of one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentFiles {
    /// The prompt exactly as it was given.
    pub prompt: PathBuf,
    /// What the program wrote to standard output. A long stream keeps its
    /// beginning and its end.
    pub stdout: PathBuf,
    /// What it wrote to standard error, kept the same way.
    pub stderr: PathBuf,
    /// The file the program was asked to write its final message to, when
    /// the command line asks for one. It exists only if the program wrote
    /// it.
    pub last_message: Option<PathBuf>,
}

/// The record of one finished call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentOutcome {
    /// How it ended.
    pub status: AgentStatus,
    /// What it consumed.
    pub usage: AgentUsage,
    /// From the start of the program until it and everything it started
    /// were gone.
    pub duration: Duration,
    /// How the program ended, as the supervisor saw it.
    pub end: End,
    /// The agent's last words, with terminal control sequences removed and
    /// cut to [`MAX_FINAL_MESSAGE_BYTES`]. For people to read; never used
    /// to judge the work.
    pub final_message: Option<String>,
    /// Where the record of the call is.
    pub files: AgentFiles,
    /// How many bytes the program printed, kept or not.
    pub output_bytes: u64,
    /// True when a process of the call was still there after `SIGKILL`.
    /// This should not happen; it means a process is stuck in the kernel.
    pub leftover: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_charge_counts_time_and_one_run_and_what_was_reported() {
        let reported = AgentUsage {
            tokens_in: Some(1200),
            tokens_out: Some(300),
            cached_tokens_in: Some(1000),
            cost_micros: Some(4500),
            cost_is_estimate: true,
            turns: Some(3),
        };
        let (usage, estimated) = reported.charge(Duration::from_micros(1_500_001));
        assert_eq!(
            usage,
            Usage {
                // Rounded up: a call never looks cheaper than it was.
                wall_clock_ms: 1501,
                tokens_in: 1200,
                tokens_out: 300,
                cost_micros: 4500,
                agent_runs: 1,
                iterations: 0,
            }
        );
        assert!(estimated);

        // Nothing reported: time and the run are still charged, and there
        // is no estimate to flag.
        let silent = AgentUsage {
            cost_is_estimate: true,
            ..AgentUsage::default()
        };
        let (usage, estimated) = silent.charge(Duration::from_secs(2));
        assert_eq!(
            usage,
            Usage {
                wall_clock_ms: 2000,
                agent_runs: 1,
                ..Usage::ZERO
            }
        );
        assert!(!estimated);
    }

    #[test]
    fn status_names_are_stable() {
        let names: Vec<&str> = [
            AgentStatus::Completed,
            AgentStatus::TimedOut,
            AgentStatus::Stalled,
            AgentStatus::RateLimited { until: None },
            AgentStatus::Unavailable {
                reason: String::new(),
                answered: false,
            },
            AgentStatus::Failed {
                reason: String::new(),
            },
            AgentStatus::Cancelled,
        ]
        .iter()
        .map(AgentStatus::name)
        .collect();
        assert_eq!(
            names,
            [
                "completed",
                "timed_out",
                "stalled",
                "rate_limited",
                "unavailable",
                "failed",
                "cancelled"
            ]
        );
    }
}
