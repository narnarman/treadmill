//! Running gates: the commands whose exit code says whether a tree is good.
//!
//! A gate is run by `/bin/sh -c` in the working tree, under the process
//! supervisor, with a cleared environment. Its output goes to files. What
//! comes back is a [`GateReport`]: one [`GateResult`] per gate, the
//! [`Verdict`] over all of them, and, when they failed, a fingerprint of the
//! failure for the no-progress rules.
//!
//! Order and concurrency follow the configuration. Gates run in the order
//! they are declared. Neighbours that are all marked `parallel` run at the
//! same time, each on its own thread. When a required gate has failed, the
//! gates after it are not run, unless [`GateRun::keep_going`] is set: the
//! verdict is settled, and in the build loop the time is better spent on the
//! next attempt.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use treadmill_core::{
    FailedGate, Fingerprint, GateConfig, GateOutcome, GateStatus, Verdict, failure_fingerprint,
    gate_verdict,
};
use treadmill_proc::{Cancel, Capture, End, Env, Limits, Sandbox, Spec, Stdin, StreamReport};

/// Environment variables every gate may see, if the engine has them: the
/// ones every command gets. Anything else has to be named in the
/// configuration.
pub use treadmill_proc::BASE_ENVIRONMENT;

/// The variable that tells a command which gate it is running as.
pub const GATE_VARIABLE: &str = "TREADMILL_GATE";

/// Bytes kept of each output stream of each attempt. Longer output keeps its
/// beginning and its end.
pub const CAPTURE_BYTES: u64 = 1024 * 1024;

const DEFAULT_TERM_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_DRAIN: Duration = Duration::from_secs(5);

/// What to run, where, and within which limits.
#[derive(Clone, Debug)]
pub struct GateRun<'a> {
    /// The gates, in the order to run them.
    pub gates: &'a [GateConfig],
    /// The working tree the gates judge. Each command starts here.
    pub workdir: &'a Path,
    /// Where the output files go. Created if missing.
    pub out_dir: &'a Path,
    /// Environment variables to pass on, in addition to
    /// [`BASE_ENVIRONMENT`].
    pub env_allow: &'a [String],
    /// Time allowed for the whole run. Each gate's own timeout is cut to
    /// what is left, and a gate that would start with nothing left is not
    /// run. `None` leaves only the gates' own timeouts.
    pub time_limit: Option<Duration>,
    /// Run the remaining gates even after a required one has failed.
    pub keep_going: bool,
    /// Time between `SIGTERM` and `SIGKILL` when a gate has to be stopped.
    pub term_grace: Duration,
    /// How the commands are confined. Each gets the working tree to write
    /// in and nothing else.
    pub sandbox: &'a Sandbox,
}

impl<'a> GateRun<'a> {
    /// A run with the default limits: no overall time limit, stop at the
    /// first required failure, ten seconds of grace.
    #[must_use]
    pub const fn new(gates: &'a [GateConfig], workdir: &'a Path, out_dir: &'a Path) -> Self {
        Self {
            gates,
            workdir,
            out_dir,
            env_allow: &[],
            time_limit: None,
            keep_going: false,
            term_grace: DEFAULT_TERM_GRACE,
            sandbox: &Sandbox::None,
        }
    }
}

/// One execution of a gate's command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateAttempt {
    /// How it ended: `exited`, `signaled`, `timed_out`, `stalled`,
    /// `output_limit` or `cancelled`.
    pub end: &'static str,
    /// The exit code, when it exited by itself.
    pub exit_code: Option<i32>,
    /// The signal, when something other than the supervisor killed it.
    pub signal: Option<i32>,
    /// How long it ran, in milliseconds.
    pub duration_ms: u64,
    /// The timeout it ran under: its own, or less if the run's time limit
    /// was closer.
    pub timeout_ms: u64,
    /// The file with its standard output.
    pub stdout: PathBuf,
    /// The file with its standard error.
    pub stderr: PathBuf,
    /// How much it wrote to both streams, in bytes.
    pub output_bytes: u64,
    /// True when a file holds only the beginning and the end of a stream.
    pub truncated: bool,
    /// True when `SIGTERM` was not enough to stop it.
    pub needed_kill: bool,
    /// True when part of its process group survived `SIGKILL`.
    pub leftover: bool,
}

impl GateAttempt {
    fn new(end: End, timeout: Duration, outcome: &treadmill_proc::Outcome) -> Self {
        let (exit_code, signal) = match end {
            End::Exited { code } => (Some(code), None),
            End::Signaled { signal } => (None, Some(signal)),
            _ => (None, None),
        };
        let StreamReport {
            path: stdout,
            bytes: stdout_bytes,
            truncated: stdout_truncated,
            ..
        } = outcome.stdout.clone();
        let StreamReport {
            path: stderr,
            bytes: stderr_bytes,
            truncated: stderr_truncated,
            ..
        } = outcome.stderr.clone();
        Self {
            end: end.name(),
            exit_code,
            signal,
            duration_ms: millis(outcome.duration),
            timeout_ms: millis(timeout),
            stdout,
            stderr,
            output_bytes: stdout_bytes.saturating_add(stderr_bytes),
            truncated: stdout_truncated || stderr_truncated,
            needed_kill: outcome.needed_kill,
            leftover: outcome.leftover,
        }
    }

    /// Whether the command exited with code zero.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.exit_code == Some(0)
    }

    /// A phrase such as `exited with code 1` or `timed out after 5.0s`.
    #[must_use]
    pub fn describe(&self) -> String {
        let seconds = |ms: u64| format!("{}.{}s", ms / 1000, ms % 1000 / 100);
        match (self.end, self.exit_code, self.signal) {
            ("exited", Some(code), _) => format!("exited with code {code}"),
            ("signaled", _, Some(signal)) => format!("killed by signal {signal}"),
            ("timed_out", ..) => format!("timed out after {}", seconds(self.timeout_ms)),
            ("stalled", ..) => "stopped: no output for too long".to_owned(),
            ("output_limit", ..) => "stopped: too much output".to_owned(),
            ("cancelled", ..) => "cancelled".to_owned(),
            (other, ..) => other.to_owned(),
        }
    }
}

/// Everything about one gate in one run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateResult {
    /// The gate's name.
    pub name: String,
    /// Whether the verdict depends on it.
    pub required: bool,
    /// How it came out.
    pub status: GateStatus,
    /// Each execution, the first one and any retries. Empty when the gate
    /// was not run.
    pub attempts: Vec<GateAttempt>,
    /// Why the gate was not run, when it was not.
    pub note: Option<String>,
}

impl GateResult {
    fn not_run(gate: &GateConfig, why: impl Into<String>) -> Self {
        Self {
            name: gate.name.clone(),
            required: gate.required,
            status: GateStatus::NotRun,
            attempts: Vec::new(),
            note: Some(why.into()),
        }
    }

    /// Time spent on the gate, all attempts together, in milliseconds.
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.attempts
            .iter()
            .map(|attempt| attempt.duration_ms)
            .sum()
    }
}

/// The result of running a list of gates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateReport {
    /// One entry per gate, in the order given.
    pub results: Vec<GateResult>,
    /// Whether the tree passes.
    pub verdict: Verdict,
    /// The shape of the failure, when required gates failed: equal for two
    /// runs that failed in the same way. See [`failure_fingerprint`].
    pub failure: Option<Fingerprint>,
    /// True when the run was cut short by a cancel request.
    pub cancelled: bool,
    /// Wall-clock time of the whole run, in milliseconds.
    pub duration_ms: u64,
}

/// The gates could not be run at all. This says nothing about the tree.
#[derive(Debug, thiserror::Error)]
pub enum GateError {
    /// The output directory could not be created.
    #[error("cannot create the output directory {}: {source}", path.display())]
    OutDir {
        /// The directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The working tree is not a directory.
    #[error("the working directory {} is not a directory", path.display())]
    Workdir {
        /// The path that was given.
        path: PathBuf,
    },
    /// The confinement the commands are to run in cannot be set up, so
    /// nothing was run.
    #[error("cannot confine the commands: {reason}")]
    Sandbox {
        /// What went wrong, with what the confinement said.
        reason: String,
    },
    /// The supervisor could not run a gate's command.
    #[error("cannot run the gate {gate:?}: {source}")]
    Supervisor {
        /// The gate.
        gate: String,
        /// Why.
        #[source]
        source: treadmill_proc::Error,
    },
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Makes a directory for output, with those above it that are missing. Only
/// its owner may look into what is made here: output holds what programs
/// read.
pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Runs the gates and judges the result.
///
/// The call blocks until every started gate has ended and its process group
/// is gone. Setting `cancel` ends running gates and skips the rest.
///
/// # Errors
///
/// Returns [`GateError`] when a gate could not be run at all: the output
/// directory cannot be created, the working tree is missing, or the shell
/// cannot be started. A gate that runs and fails is not an error; it is a
/// [`GateReport`] with a failing verdict.
pub fn run_gates(run: &GateRun<'_>, cancel: &Cancel) -> Result<GateReport, GateError> {
    if !run.workdir.is_dir() {
        return Err(GateError::Workdir {
            path: run.workdir.to_owned(),
        });
    }
    private_dir(run.out_dir).map_err(|source| GateError::OutDir {
        path: run.out_dir.to_owned(),
        source,
    })?;
    if !run.gates.is_empty() {
        crate::sandbox::check(run.sandbox, run.workdir, run.out_dir, cancel)
            .map_err(|reason| GateError::Sandbox { reason })?;
    }

    let started = Instant::now();
    let mut results: Vec<GateResult> = Vec::with_capacity(run.gates.len());
    let mut blocker: Option<String> = None;

    for batch in batches(run.gates) {
        if let Some(blocker) = &blocker {
            results.extend(
                batch
                    .iter()
                    .map(|gate| GateResult::not_run(gate, blocker.clone())),
            );
            continue;
        }
        let batch_results = if let [gate] = batch {
            vec![run_gate(run, gate, started, cancel)?]
        } else {
            thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|gate| scope.spawn(move || run_gate(run, gate, started, cancel)))
                    .collect();
                handles
                    .into_iter()
                    .zip(batch)
                    .map(|(handle, gate)| {
                        handle.join().unwrap_or_else(|_| {
                            Err(GateError::Supervisor {
                                gate: gate.name.clone(),
                                source: treadmill_proc::Error::Thread(io::Error::other(
                                    "the gate's thread panicked",
                                )),
                            })
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })?
        };

        if cancel.is_cancelled() {
            blocker = Some("the run was cancelled".to_owned());
        } else if !run.keep_going
            && let Some(failed) = batch_results
                .iter()
                .find(|result| result.required && result.status == GateStatus::Failed)
        {
            blocker = Some(format!("the required gate {:?} failed", failed.name));
        }
        results.extend(batch_results);
    }

    let outcomes: Vec<GateOutcome> = results
        .iter()
        .map(|result| GateOutcome {
            name: result.name.clone(),
            required: result.required,
            status: result.status,
        })
        .collect();
    let verdict = gate_verdict(&outcomes);
    let failure = fingerprint_of_failure(&results, run.workdir);
    Ok(GateReport {
        results,
        verdict,
        failure,
        cancelled: cancel.is_cancelled(),
        duration_ms: millis(started.elapsed()),
    })
}

/// Splits the gates into groups that run together: each run of neighbouring
/// `parallel` gates is one group, every other gate is a group of its own.
fn batches(gates: &[GateConfig]) -> impl Iterator<Item = &[GateConfig]> {
    gates.chunk_by(|left, right| left.parallel && right.parallel)
}

fn run_gate(
    run: &GateRun<'_>,
    gate: &GateConfig,
    run_started: Instant,
    cancel: &Cancel,
) -> Result<GateResult, GateError> {
    let mut attempts = Vec::new();
    let mut status = GateStatus::NotRun;
    let mut note = None;

    for attempt in 1..=gate.retries.saturating_add(1) {
        if cancel.is_cancelled() {
            note = Some("the run was cancelled".to_owned());
            break;
        }
        let timeout = match run.time_limit {
            None => gate.timeout,
            Some(limit) => {
                let left = limit.saturating_sub(run_started.elapsed());
                if left.is_zero() {
                    note = Some("the time limit of the run was reached".to_owned());
                    break;
                }
                gate.timeout.min(left)
            }
        };

        let file = |stream: &str| {
            run.out_dir
                .join(format!("{}.{attempt}.{stream}", gate.name))
        };
        let spec = Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), OsString::from(&gate.run)],
            cwd: Some(run.workdir.to_owned()),
            stdin: Stdin::Empty,
            env: Env {
                inherit: BASE_ENVIRONMENT
                    .iter()
                    .map(OsString::from)
                    .chain(run.env_allow.iter().map(OsString::from))
                    .collect(),
                set: vec![(GATE_VARIABLE.into(), OsString::from(&gate.name))],
            },
            limits: Limits {
                timeout,
                idle_timeout: gate.idle_timeout,
                max_output_bytes: Some(gate.max_output),
                term_grace: run.term_grace,
                drain_timeout: DEFAULT_DRAIN,
            },
            capture: Capture {
                stdout: file("stdout"),
                stderr: file("stderr"),
                max_bytes: CAPTURE_BYTES,
            },
            confinement: None,
        };
        let spec = run.sandbox.wrap(spec, &[run.workdir]);
        let outcome =
            treadmill_proc::run(&spec, cancel).map_err(|source| GateError::Supervisor {
                gate: gate.name.clone(),
                source,
            })?;
        let record = GateAttempt::new(outcome.end, timeout, &outcome);
        let passed = record.passed();
        attempts.push(record);

        if outcome.end == End::Cancelled {
            // Stopped on request: there is no result either way.
            status = GateStatus::NotRun;
            note = Some("the run was cancelled".to_owned());
            break;
        }
        if passed {
            status = if attempt == 1 {
                GateStatus::Passed
            } else {
                GateStatus::Flaky
            };
            break;
        }
        status = GateStatus::Failed;
    }

    // Running out of time or being cancelled between retries leaves the
    // failure of the attempts that did run standing.
    if status == GateStatus::Failed {
        note = None;
    }
    Ok(GateResult {
        name: gate.name.clone(),
        required: gate.required,
        status,
        attempts,
        note,
    })
}

/// The fingerprint of what the failed required gates printed last.
fn fingerprint_of_failure(results: &[GateResult], workdir: &Path) -> Option<Fingerprint> {
    let failed: Vec<(&GateResult, &GateAttempt, String)> = results
        .iter()
        .filter(|result| result.required && result.status == GateStatus::Failed)
        .filter_map(|result| {
            let last = result.attempts.last()?;
            let read = |path: &Path| {
                fs::read(path)
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default()
            };
            let output = format!("{}\n{}", read(&last.stdout), read(&last.stderr));
            Some((result, last, output))
        })
        .collect();
    if failed.is_empty() {
        return None;
    }
    let gates: Vec<FailedGate<'_>> = failed
        .iter()
        .map(|(result, attempt, output)| FailedGate {
            name: &result.name,
            end: attempt.end,
            output,
        })
        .collect();

    // Output names files by the path the tools were given and by the path
    // the kernel resolved; both mean "the working tree".
    let given = workdir.to_string_lossy().into_owned();
    let resolved = fs::canonicalize(workdir)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some(failure_fingerprint(&gates, &[&given, &resolved]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(name: &str, parallel: bool) -> GateConfig {
        GateConfig {
            name: name.to_owned(),
            run: "true".to_owned(),
            stage: treadmill_core::Stage::Build,
            required: true,
            timeout: Duration::from_secs(60),
            idle_timeout: None,
            retries: 0,
            parallel,
            max_output: 1024 * 1024,
        }
    }

    #[test]
    fn neighbouring_parallel_gates_form_one_batch() {
        let gates = [
            gate("a", false),
            gate("b", true),
            gate("c", true),
            gate("d", true),
            gate("e", false),
            gate("f", false),
            gate("g", true),
        ];
        let names: Vec<Vec<&str>> = batches(&gates)
            .map(|batch| batch.iter().map(|gate| gate.name.as_str()).collect())
            .collect();
        assert_eq!(
            names,
            [
                vec!["a"],
                vec!["b", "c", "d"],
                vec!["e"],
                vec!["f"],
                vec!["g"]
            ]
        );
        assert_eq!(batches(&[]).count(), 0);
    }

    #[test]
    fn attempts_describe_how_they_ended() {
        let attempt = |end: &'static str, exit_code, signal| GateAttempt {
            end,
            exit_code,
            signal,
            duration_ms: 1234,
            timeout_ms: 5000,
            stdout: PathBuf::new(),
            stderr: PathBuf::new(),
            output_bytes: 0,
            truncated: false,
            needed_kill: false,
            leftover: false,
        };
        assert_eq!(
            attempt("exited", Some(3), None).describe(),
            "exited with code 3"
        );
        assert_eq!(
            attempt("signaled", None, Some(9)).describe(),
            "killed by signal 9"
        );
        assert_eq!(
            attempt("timed_out", None, None).describe(),
            "timed out after 5.0s"
        );
        assert!(attempt("exited", Some(0), None).passed());
        assert!(!attempt("exited", Some(1), None).passed());
        assert!(!attempt("timed_out", None, None).passed());
    }
}
