//! Running experiments: the commands that report numbers about a tree.
//!
//! An experiment is run like a gate: by `/bin/sh -c` in the working tree,
//! under the process supervisor, with a cleared environment. The difference
//! is in what comes back. A gate answers with its exit code. A trial of an
//! experiment answers with a file of numbers, which it writes into a
//! directory the engine made for that trial alone and tells it about in
//! [`OUT_VARIABLE`]. The engine reads the file from there and from nowhere
//! else: a file that was lying in the tree beforehand is no measurement.
//!
//! The trials of an experiment run one after the other, and so do the
//! experiments. A trial that gives nothing ends its experiment: the metrics
//! need every trial, so the rest would be time spent on a number that is
//! lost already.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use treadmill_core::{ExperimentConfig, MAX_METRICS_FILE_BYTES, Trials, parse_metrics_file};
use treadmill_proc::{Cancel, Capture, End, Env, Limits, Sandbox, Spec, Stdin};

use crate::gates::{BASE_ENVIRONMENT, CAPTURE_BYTES, GateError};

/// The variable that tells a command which experiment it is running as.
pub const EXPERIMENT_VARIABLE: &str = "TREADMILL_EXPERIMENT";

/// The variable with the number of the trial, from 1.
pub const TRIAL_VARIABLE: &str = "TREADMILL_TRIAL";

/// The variable with a seed for whatever the command draws at random. It is
/// the number of the trial: the same trial of the same experiment gets the
/// same seed on every commit.
pub const SEED_VARIABLE: &str = "TREADMILL_SEED";

/// The variable with the directory the trial writes its metrics file to.
pub const OUT_VARIABLE: &str = "TREADMILL_OUT";

const DEFAULT_TERM_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_DRAIN: Duration = Duration::from_secs(5);

/// What to run, where, and within which limits.
#[derive(Clone, Debug)]
pub struct ExperimentRun<'a> {
    /// The experiments, in the order to run them.
    pub experiments: &'a [ExperimentConfig],
    /// The working tree the experiments measure. Each command starts here.
    pub workdir: &'a Path,
    /// Where the output files and the trials' own directories go. Created
    /// if missing.
    pub out_dir: &'a Path,
    /// Environment variables to pass on, in addition to
    /// [`BASE_ENVIRONMENT`].
    pub env_allow: &'a [String],
    /// Time allowed for the whole run. Each trial's timeout is cut to what
    /// is left, and a trial that would start with nothing left is not run.
    pub time_limit: Option<Duration>,
    /// Time between `SIGTERM` and `SIGKILL` when a trial has to be stopped.
    pub term_grace: Duration,
    /// How the commands are confined. Each gets the working tree and its
    /// trial's own directory to write in and nothing else.
    pub sandbox: &'a Sandbox,
}

impl<'a> ExperimentRun<'a> {
    /// A run with the default limits: no overall time limit, ten seconds of
    /// grace.
    #[must_use]
    pub const fn new(
        experiments: &'a [ExperimentConfig],
        workdir: &'a Path,
        out_dir: &'a Path,
    ) -> Self {
        Self {
            experiments,
            workdir,
            out_dir,
            env_allow: &[],
            time_limit: None,
            term_grace: DEFAULT_TERM_GRACE,
            sandbox: &Sandbox::None,
        }
    }
}

/// One trial of one experiment.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TrialResult {
    /// The experiment's name.
    pub experiment: String,
    /// The number of the trial, from 1.
    pub trial: u32,
    /// How the command ended: `exited`, `signaled`, `timed_out`, `stalled`,
    /// `output_limit` or `cancelled`; `not_run` when it was not started.
    pub end: &'static str,
    /// The exit code, when it exited by itself.
    pub exit_code: Option<i32>,
    /// How long it ran, in milliseconds.
    pub duration_ms: u64,
    /// The numbers it reported. `None` when it gave nothing that can be
    /// used.
    pub values: Option<BTreeMap<String, f64>>,
    /// Why it gave nothing, when it did.
    pub note: Option<String>,
}

/// The result of running a list of experiments.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExperimentReport {
    /// Every trial that was asked for, by experiment and then by number.
    pub trials: Vec<TrialResult>,
    /// True when the run was cut short by a cancel request.
    pub cancelled: bool,
    /// True when a trial was not run, or was ended, because the time allowed
    /// for the whole run was used up. What such a run reports says nothing
    /// about the tree.
    pub out_of_time: bool,
    /// Wall-clock time of the whole run, in milliseconds.
    pub duration_ms: u64,
}

impl ExperimentReport {
    /// The trials in the form the metrics are computed from.
    #[must_use]
    pub fn by_experiment(&self) -> Vec<Trials<'_>> {
        let mut grouped: Vec<Trials<'_>> = Vec::new();
        for trial in &self.trials {
            let index = grouped
                .iter()
                .position(|trials| trials.experiment == trial.experiment)
                .unwrap_or_else(|| {
                    grouped.push(Trials {
                        experiment: &trial.experiment,
                        values: Vec::new(),
                        gave_nothing: None,
                    });
                    grouped.len() - 1
                });
            let trials = &mut grouped[index];
            trials.values.push(trial.values.as_ref());
            if trial.values.is_none() && trials.gave_nothing.is_none() {
                let why = trial.note.as_deref().unwrap_or("nobody knows why");
                trials.gave_nothing = Some((trial.trial, why));
            }
        }
        grouped
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Runs the experiments and reads what their trials report.
///
/// The call blocks until every started trial has ended and its process
/// group is gone. Setting `cancel` ends the running trial and skips the
/// rest.
///
/// # Errors
///
/// Returns [`GateError`] when an experiment could not be run at all: the
/// output directory cannot be made, the working tree is missing, or the
/// shell cannot be started. A trial that runs and reports nothing is not an
/// error; it is a [`TrialResult`] without values.
pub fn run_experiments(
    run: &ExperimentRun<'_>,
    cancel: &Cancel,
) -> Result<ExperimentReport, GateError> {
    if !run.workdir.is_dir() {
        return Err(GateError::Workdir {
            path: run.workdir.to_owned(),
        });
    }
    let out_dir = |path: &Path| {
        crate::gates::private_dir(path).map_err(|source| GateError::OutDir {
            path: path.to_owned(),
            source,
        })
    };
    // The trials are told where to write, and they stand in the tree, not
    // where this process stands: the path has to mean the same from both.
    let out_root = std::path::absolute(run.out_dir).map_err(|source| GateError::OutDir {
        path: run.out_dir.to_owned(),
        source,
    })?;
    out_dir(&out_root)?;
    if !run.experiments.is_empty() {
        crate::sandbox::check(run.sandbox, run.workdir, &out_root, cancel)
            .map_err(|reason| GateError::Sandbox { reason })?;
    }

    let started = Instant::now();
    let mut trials = Vec::new();
    let mut out_of_time = false;
    for experiment in run.experiments {
        let mut blocker: Option<String> = None;
        for number in 1..=experiment.trials {
            let not_run = |why: String| TrialResult {
                experiment: experiment.name.clone(),
                trial: number,
                end: "not_run",
                exit_code: None,
                duration_ms: 0,
                values: None,
                note: Some(why),
            };
            if cancel.is_cancelled() {
                trials.push(not_run("the run was cancelled".to_owned()));
                continue;
            }
            if let Some(why) = &blocker {
                trials.push(not_run(why.clone()));
                continue;
            }
            let timeout = match run.time_limit {
                None => experiment.timeout,
                Some(limit) => {
                    let left = limit.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        out_of_time = true;
                        trials.push(not_run("the time limit of the run was reached".to_owned()));
                        continue;
                    }
                    experiment.timeout.min(left)
                }
            };

            // The trial's own directory, empty: whatever an earlier run of
            // the same trial left there is not this trial's answer. That
            // may be a link where a directory was, on either level; a link
            // is taken away and never gone through.
            let experiment_dir = out_root.join(&experiment.name);
            let trial_dir = experiment_dir.join(number.to_string());
            make_room(&experiment_dir, true)?;
            make_room(&trial_dir, false)?;
            out_dir(&trial_dir)?;
            let file =
                |stream: &str| out_root.join(format!("{}.{number}.{stream}", experiment.name));
            let spec = Spec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), OsString::from(&experiment.run)],
                cwd: Some(run.workdir.to_owned()),
                stdin: Stdin::Empty,
                env: Env {
                    inherit: BASE_ENVIRONMENT
                        .iter()
                        .map(OsString::from)
                        .chain(run.env_allow.iter().map(OsString::from))
                        .collect(),
                    set: vec![
                        (EXPERIMENT_VARIABLE.into(), OsString::from(&experiment.name)),
                        (TRIAL_VARIABLE.into(), number.to_string().into()),
                        (SEED_VARIABLE.into(), number.to_string().into()),
                        (OUT_VARIABLE.into(), trial_dir.clone().into_os_string()),
                    ],
                },
                limits: Limits {
                    timeout,
                    idle_timeout: None,
                    max_output_bytes: Some(experiment.max_output),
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
            let spec = run.sandbox.wrap(spec, &[run.workdir, &trial_dir]);
            let outcome =
                treadmill_proc::run(&spec, cancel).map_err(|source| GateError::Supervisor {
                    gate: format!("{} (an experiment)", experiment.name),
                    source,
                })?;

            let exit_code = match outcome.end {
                End::Exited { code } => Some(code),
                _ => None,
            };
            let answer = match outcome.end {
                End::Exited { code: 0 } => {
                    let below = [experiment.name.as_str(), &number.to_string()];
                    read_metrics(&out_root, &below, &experiment.metrics_file).map_err(|problem| {
                        format!("the file {} {problem}", experiment.metrics_file)
                    })
                }
                End::Exited { code } => Err(format!("the command exited with code {code}")),
                End::Signaled { signal } => {
                    Err(format!("the command was killed by signal {signal}"))
                }
                End::TimedOut => {
                    // Its own time, or the time that was left of the run's.
                    out_of_time |= timeout < experiment.timeout;
                    Err("the command did not finish in time".to_owned())
                }
                End::Cancelled => Err("the run was cancelled".to_owned()),
                other => Err(format!("the command was stopped: {}", other.name())),
            };
            let (values, note) = match answer {
                Ok(values) => (Some(values), None),
                Err(why) => {
                    blocker = Some(format!(
                        "trial {number} gave nothing, and the metrics need every trial"
                    ));
                    (None, Some(why))
                }
            };
            trials.push(TrialResult {
                experiment: experiment.name.clone(),
                trial: number,
                end: outcome.end.name(),
                exit_code,
                duration_ms: millis(outcome.duration),
                values,
                note,
            });
        }
    }

    Ok(ExperimentReport {
        trials,
        cancelled: cancel.is_cancelled(),
        out_of_time,
        duration_ms: millis(started.elapsed()),
    })
}

/// Makes room for a directory of the engine's own at `path`.
///
/// What is there may be anything: a trial can put a link where its
/// directory was. A link or a file is removed itself, and what a link
/// points at is left alone. A directory stays when `keep` is set, and goes
/// with everything in it otherwise.
fn make_room(path: &Path, keep: bool) -> Result<(), GateError> {
    let made = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(found) if found.is_dir() && keep => Ok(()),
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    };
    made.map_err(|source| GateError::OutDir {
        path: path.to_owned(),
        source,
    })
}

/// Reads a trial's metrics file from the trial's own directory, which is
/// `below` the output directory `out_root`.
///
/// The file has to be an ordinary file there. A symbolic link, anywhere on
/// the way from the output directory down, is not followed: what counts is
/// what the trial wrote, not what it pointed at. That includes the trial's
/// directory itself and the experiment's above it, which the trial can
/// replace as well as fill. The output directory and what is above it are
/// the caller's choice and are taken as they are.
fn read_metrics(
    out_root: &Path,
    below: &[&str],
    file: &str,
) -> Result<BTreeMap<String, f64>, String> {
    let mut path: PathBuf = out_root.to_owned();
    let parts: Vec<&str> = below.iter().copied().chain(file.split('/')).collect();
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        let last = index + 1 == parts.len();
        match fs::symlink_metadata(&path) {
            Ok(found) if last && found.is_file() => {
                // Said here, with the size the file has: below, no more of
                // it is read than the limit and a byte.
                if found.len() > MAX_METRICS_FILE_BYTES as u64 {
                    return Err(format!(
                        "is {} bytes long; the limit is {MAX_METRICS_FILE_BYTES}",
                        found.len()
                    ));
                }
            }
            Ok(found) if !last && found.is_dir() => {}
            Ok(_) => return Err("is not an ordinary file in the trial's directory".to_owned()),
            Err(_) => return Err("was not written".to_owned()),
        }
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .and_then(|opened| {
            opened
                .take(MAX_METRICS_FILE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| format!("could not be read: {error}"))?;
    parse_metrics_file(&bytes)
}
