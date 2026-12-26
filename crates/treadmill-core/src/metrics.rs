//! Experiments and metrics: commands that report numbers, and what the
//! numbers mean for a change.
//!
//! A gate says yes or no. An experiment says how much: it runs a command a
//! number of times, and each run, a trial, writes a small file of named
//! numbers. A metric is one of those numbers, put together over the trials
//! of its experiment. The campaign says which way is better, and whether a
//! change may make it worse.
//!
//! Everything here is a pure function of what the trials reported. The
//! commit a change is compared with, its baseline, is measured the same way
//! and passed in.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::fingerprint::Fingerprint;

/// Most experiments a campaign may define.
pub const MAX_EXPERIMENTS: usize = 20;

/// Most metrics a campaign may define.
pub const MAX_METRICS: usize = 100;

/// Most trials one experiment may ask for.
pub const MAX_TRIALS: u32 = 100;

/// Longest metrics file that is read, in bytes.
pub const MAX_METRICS_FILE_BYTES: usize = 64 * 1024;

/// Most numbers one metrics file may hold.
pub const MAX_METRICS_FILE_ENTRIES: usize = 1000;

/// Longest key of a number in a metrics file, in bytes.
pub const MAX_METRIC_KEY_LEN: usize = 100;

/// Names an experiment may not have. They are kept for numbers the engine
/// collects by itself.
pub const RESERVED_EXPERIMENT_NAMES: [&str; 6] =
    ["gate", "gates", "flaky", "tests", "diff", "surface"];

/// One `[[experiment]]` entry: a command that reports numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExperimentConfig {
    /// Unique name, under the rules of a gate's name.
    pub name: String,
    /// The command line, run by `/bin/sh -c` in the working tree.
    pub run: String,
    /// Longest allowed run time of one trial. Default: ten minutes.
    pub timeout: Duration,
    /// How often the command is run. Default: 1.
    pub trials: u32,
    /// The file each trial writes its numbers to, below the directory the
    /// engine made for that trial. Default: `metrics.json`.
    pub metrics_file: String,
    /// Bytes of output after which a trial is stopped. Default: 256 MiB.
    pub max_output: u64,
}

/// Which way a metric is better.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// More is better.
    Up,
    /// Less is better.
    Down,
}

impl Direction {
    /// `up` or `down`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
        }
    }

    /// `higher is better` or `lower is better`.
    #[must_use]
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::Up => "higher is better",
            Self::Down => "lower is better",
        }
    }
}

/// How the values of the trials become one number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Aggregate {
    /// The arithmetic mean.
    Mean,
    /// The middle value; with an even number of trials, the mean of the two
    /// in the middle.
    Median,
    /// The smallest.
    Min,
    /// The largest.
    Max,
    /// The value that 95 in 100 trials stay at or below: the smallest value
    /// with at least that share of the trials at or below it.
    P95,
}

impl Aggregate {
    /// `mean`, `median`, `min`, `max` or `p95`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mean => "mean",
            Self::Median => "median",
            Self::Min => "min",
            Self::Max => "max",
            Self::P95 => "p95",
        }
    }

    /// Puts the values of the trials together. `None` for no values.
    #[must_use]
    pub fn of(self, values: &[f64]) -> Option<f64> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let count = sorted.len();
        Some(match self {
            Self::Mean => sorted.iter().sum::<f64>() / count as f64,
            Self::Median if count % 2 == 1 => sorted[count / 2],
            Self::Median => f64::midpoint(sorted[count / 2 - 1], sorted[count / 2]),
            Self::Min => sorted[0],
            Self::Max => sorted[count - 1],
            // The nearest rank: the smallest value with at least 95 in 100
            // of the trials at or below it.
            Self::P95 => sorted[(count * 95).div_ceil(100).max(1) - 1],
        })
    }
}

/// One `[[metric]]` entry: a number an experiment reports, and what the
/// campaign makes of it.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricConfig {
    /// `<experiment>.<key>`: the experiment that reports the number, and
    /// the key of the number in that experiment's metrics file.
    pub name: String,
    /// Which way is better.
    pub direction: Direction,
    /// How the trials become one number. Default: the mean.
    pub aggregate: Aggregate,
    /// Whether a change is turned down for making the metric worse than it
    /// is on the commit the change started from. Default: no.
    pub ratchet: bool,
    /// How much worse than that a change may be all the same. Never
    /// negative. Default: 0.
    pub tolerance: f64,
    /// The least the metric may be, whatever it was before.
    pub at_least: Option<f64>,
    /// The most the metric may be, whatever it was before.
    pub at_most: Option<f64>,
}

// The numbers of a checked configuration are finite, so that equality is
// what it is for every other part of the configuration.
impl Eq for MetricConfig {}

impl MetricConfig {
    /// The name of the experiment that reports the metric.
    #[must_use]
    pub fn experiment(&self) -> &str {
        self.name
            .split_once('.')
            .map_or("", |(experiment, _)| experiment)
    }

    /// The key of the number in the experiment's metrics file.
    #[must_use]
    pub fn key(&self) -> &str {
        self.name.split_once('.').map_or("", |(_, key)| key)
    }

    /// Whether a value of this metric can turn a change down.
    #[must_use]
    pub const fn decides(&self) -> bool {
        self.ratchet || self.at_least.is_some() || self.at_most.is_some()
    }

    /// What the campaign asks of the metric, as a phrase such as
    /// `higher is better, may not fall by more than 0.02, at least 0.5`.
    #[must_use]
    pub fn rule(&self) -> String {
        let mut text = self.direction.meaning().to_owned();
        if self.ratchet {
            let way = match self.direction {
                Direction::Up => "fall",
                Direction::Down => "rise",
            };
            if self.tolerance > 0.0 {
                text.push_str(&format!(
                    ", may not {way} by more than {}",
                    show(self.tolerance)
                ));
            } else {
                text.push_str(&format!(", may not {way}"));
            }
        }
        if let Some(bound) = self.at_least {
            text.push_str(&format!(", at least {}", show(bound)));
        }
        if let Some(bound) = self.at_most {
            text.push_str(&format!(", at most {}", show(bound)));
        }
        text
    }
}

/// Whether `key` can name a number in a metrics file: 1 to
/// [`MAX_METRIC_KEY_LEN`] ASCII letters, digits, dots, hyphens and
/// underscores, starting with a letter or a digit.
#[must_use]
pub fn is_valid_metric_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    key.len() <= MAX_METRIC_KEY_LEN
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Reads a metrics file: one JSON object whose values are numbers.
///
/// # Errors
///
/// Returns what is wrong with the file, as the rest of a sentence that
/// begins with the name of the file: it is too long, is not such an object,
/// or holds a value that is not a finite number.
pub fn parse_metrics_file(bytes: &[u8]) -> Result<BTreeMap<String, f64>, String> {
    if bytes.len() > MAX_METRICS_FILE_BYTES {
        return Err(format!(
            "is {} bytes long; the limit is {MAX_METRICS_FILE_BYTES}",
            bytes.len()
        ));
    }
    let object: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(bytes)
        .map_err(|_| "is not a JSON object of names and numbers".to_owned())?;
    if object.len() > MAX_METRICS_FILE_ENTRIES {
        return Err(format!(
            "holds {} numbers; the limit is {MAX_METRICS_FILE_ENTRIES}",
            object.len()
        ));
    }
    let mut values = BTreeMap::new();
    for (key, value) in object {
        if !is_valid_metric_key(&key) {
            return Err(format!(
                "has the key {:?}, which is not a name a metric can have",
                clip_key(&key)
            ));
        }
        let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
            return Err(format!("has a value for {key:?} that is not a number"));
        };
        values.insert(key, number);
    }
    Ok(values)
}

fn clip_key(key: &str) -> String {
    key.chars().take(40).collect()
}

/// What the trials of one experiment reported. `None` stands for a trial
/// that gave nothing: its command failed, or its file could not be used.
#[derive(Clone, Debug, PartialEq)]
pub struct Trials<'a> {
    /// The experiment's name.
    pub experiment: &'a str,
    /// One entry per trial that was asked for, in order.
    pub values: Vec<Option<&'a BTreeMap<String, f64>>>,
    /// The first trial that gave nothing, by its number from 1, and why it
    /// did, as far as that is known.
    pub gave_nothing: Option<(u32, &'a str)>,
}

/// The value of one metric on one commit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Measured {
    /// The metric's name.
    pub name: String,
    /// The value over all trials. `None` when not every trial reported one:
    /// half a measurement is no measurement.
    pub value: Option<f64>,
    /// Why there is no value, when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Puts the trials together into one value per metric, in the order of the
/// metrics.
///
/// A metric has a value only when every trial of its experiment reported
/// the number. A campaign that wants a failed run to count, as a zero for
/// one, has its command say so in the file.
#[must_use]
pub fn summarize(
    metrics: &[MetricConfig],
    experiments: &[ExperimentConfig],
    trials: &[Trials<'_>],
) -> Vec<Measured> {
    metrics
        .iter()
        .map(|metric| {
            let none = |note: String| Measured {
                name: metric.name.clone(),
                value: None,
                note: Some(note),
            };
            let Some(experiment) = experiments
                .iter()
                .find(|experiment| experiment.name == metric.experiment())
            else {
                return none(format!(
                    "there is no experiment named {:?}",
                    metric.experiment()
                ));
            };
            let Some(run) = trials
                .iter()
                .find(|trials| trials.experiment == experiment.name)
            else {
                return none(format!("the experiment {} was not run", experiment.name));
            };
            let wanted = experiment.trials as usize;
            let values: Vec<f64> = run
                .values
                .iter()
                .take(wanted)
                .filter_map(|trial| trial.and_then(|values| values.get(metric.key()).copied()))
                .collect();
            if values.len() < wanted
                && let Some((trial, why)) = run.gave_nothing
            {
                return none(if wanted == 1 {
                    format!("the experiment {} gave nothing: {why}", experiment.name)
                } else {
                    format!(
                        "trial {trial} of the experiment {} gave nothing: {why}",
                        experiment.name
                    )
                });
            }
            if values.len() < wanted {
                return none(if wanted == 1 {
                    format!(
                        "the experiment {} did not report {:?}",
                        experiment.name,
                        metric.key()
                    )
                } else {
                    format!(
                        "{} of the {wanted} trials of the experiment {} did not report {:?}",
                        wanted - values.len(),
                        experiment.name,
                        metric.key()
                    )
                });
            }
            Measured {
                name: metric.name.clone(),
                value: metric.aggregate.of(&values),
                note: None,
            }
        })
        .collect()
}

/// Why the value of a metric turns a change down.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "problem", rename_all = "snake_case")]
pub enum MetricProblem {
    /// There is no value, and the campaign decides by this metric. Not
    /// having measured is not having passed.
    Missing,
    /// The value is below the least the campaign allows.
    TooLow {
        /// The value.
        value: f64,
        /// The least allowed.
        at_least: f64,
    },
    /// The value is above the most the campaign allows.
    TooHigh {
        /// The value.
        value: f64,
        /// The most allowed.
        at_most: f64,
    },
    /// The value is worse than on the commit the change started from, by
    /// more than the campaign tolerates.
    Regressed {
        /// The value.
        value: f64,
        /// The value on the commit the change started from.
        baseline: f64,
        /// How much worse the campaign tolerates.
        tolerance: f64,
    },
}

impl fmt::Display for MetricProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("has no value"),
            Self::TooLow { value, at_least } => write!(
                f,
                "is {}, below the least allowed, {}",
                show(*value),
                show(*at_least)
            ),
            Self::TooHigh { value, at_most } => write!(
                f,
                "is {}, above the most allowed, {}",
                show(*value),
                show(*at_most)
            ),
            Self::Regressed {
                value,
                baseline,
                tolerance,
            } => {
                write!(
                    f,
                    "is {}, worse than the {} it was before",
                    show(*value),
                    show(*baseline)
                )?;
                if *tolerance > 0.0 {
                    write!(f, " by more than {}", show(*tolerance))?;
                }
                Ok(())
            }
        }
    }
}

/// Decides whether the value of a metric turns a change down.
///
/// `value` is the metric on the commit that would be merged, `baseline` the
/// metric on the commit the change started from. A metric that neither
/// ratchets nor has a bound never turns a change down. A ratchet with no
/// baseline has nothing to hold on to and lets the change through: that is
/// how a new metric gets its first value.
#[must_use]
pub fn judge_metric(
    metric: &MetricConfig,
    value: Option<f64>,
    baseline: Option<f64>,
) -> Option<MetricProblem> {
    if !metric.decides() {
        return None;
    }
    let Some(value) = value else {
        return Some(MetricProblem::Missing);
    };
    if let Some(at_least) = metric.at_least
        && value < at_least
    {
        return Some(MetricProblem::TooLow { value, at_least });
    }
    if let Some(at_most) = metric.at_most
        && value > at_most
    {
        return Some(MetricProblem::TooHigh { value, at_most });
    }
    if metric.ratchet
        && let Some(baseline) = baseline
    {
        let worse = match metric.direction {
            Direction::Up => value < baseline - metric.tolerance,
            Direction::Down => value > baseline + metric.tolerance,
        };
        if worse {
            return Some(MetricProblem::Regressed {
                value,
                baseline,
                tolerance: metric.tolerance,
            });
        }
    }
    None
}

/// A number as a person reads it: at most six significant digits, and no
/// zeros at the end.
#[must_use]
pub fn show(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let magnitude = value.abs().log10().floor();
    if !(-5.0..15.0).contains(&magnitude) {
        return format!("{value:e}");
    }
    // Six significant digits: the digits after the point depend on how many
    // stand before it.
    let decimals = (5.0 - magnitude).clamp(0.0, 12.0) as usize;
    let text = format!("{value:.decimals$}");
    if text.contains('.') {
        let trimmed = text.trim_end_matches('0').trim_end_matches('.');
        if trimmed == "-0" {
            "0".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        text
    }
}

/// A name for what is measured and how: equal for two configurations whose
/// measurements of the same commit mean the same.
///
/// It covers the experiments' commands, trial counts and files, and the
/// metrics' names and the way their trials are put together. Which way is
/// better, and what a change may do to a metric, is not part of it: that
/// changes the judgement, not the number.
#[must_use]
pub fn measurement_fingerprint(
    experiments: &[ExperimentConfig],
    metrics: &[MetricConfig],
) -> Fingerprint {
    let mut fields: Vec<String> = vec!["treadmill.measurement.v1".to_owned()];
    for experiment in experiments {
        fields.push("experiment".to_owned());
        fields.push(experiment.name.clone());
        fields.push(experiment.run.clone());
        fields.push(experiment.trials.to_string());
        fields.push(experiment.metrics_file.clone());
    }
    for metric in metrics {
        fields.push("metric".to_owned());
        fields.push(metric.name.clone());
        fields.push(metric.aggregate.as_str().to_owned());
    }
    Fingerprint::of(&fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn experiment(name: &str, trials: u32) -> ExperimentConfig {
        ExperimentConfig {
            name: name.to_owned(),
            run: "./measure".to_owned(),
            timeout: Duration::from_secs(600),
            trials,
            metrics_file: "metrics.json".to_owned(),
            max_output: 1024,
        }
    }

    fn metric(name: &str, direction: Direction) -> MetricConfig {
        MetricConfig {
            name: name.to_owned(),
            direction,
            aggregate: Aggregate::Mean,
            ratchet: false,
            tolerance: 0.0,
            at_least: None,
            at_most: None,
        }
    }

    fn values(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), *value))
            .collect()
    }

    #[test]
    fn trials_are_put_together_in_five_ways() {
        let trials = [4.0, 1.0, 3.0, 2.0];
        assert_eq!(Aggregate::Mean.of(&trials), Some(2.5));
        assert_eq!(Aggregate::Median.of(&trials), Some(2.5));
        assert_eq!(Aggregate::Median.of(&[5.0, 1.0, 3.0]), Some(3.0));
        assert_eq!(Aggregate::Min.of(&trials), Some(1.0));
        assert_eq!(Aggregate::Max.of(&trials), Some(4.0));
        // The nearest rank: with four trials the 95th percentile is the
        // largest, with a hundred it is the 95th.
        assert_eq!(Aggregate::P95.of(&trials), Some(4.0));
        let hundred: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(Aggregate::P95.of(&hundred), Some(95.0));
        let twenty: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(Aggregate::P95.of(&twenty), Some(19.0));
        assert_eq!(Aggregate::P95.of(&[7.0]), Some(7.0));
        for aggregate in [
            Aggregate::Mean,
            Aggregate::Median,
            Aggregate::Min,
            Aggregate::Max,
            Aggregate::P95,
        ] {
            assert_eq!(aggregate.of(&[]), None, "{}", aggregate.as_str());
            assert_eq!(aggregate.of(&[2.5]), Some(2.5), "{}", aggregate.as_str());
        }
    }

    #[test]
    fn a_metrics_file_is_one_object_of_finite_numbers() {
        assert_eq!(
            parse_metrics_file(br#"{"completion_rate": 0.75, "turns": 12, "p.95-ms": 3e2}"#),
            Ok(values(&[
                ("completion_rate", 0.75),
                ("turns", 12.0),
                ("p.95-ms", 300.0)
            ]))
        );
        assert_eq!(parse_metrics_file(b"{}"), Ok(BTreeMap::new()));
        for (text, problem) in [
            ("", "is not a JSON object"),
            ("[1, 2]", "is not a JSON object"),
            ("{\"a\": 1} trailing", "is not a JSON object"),
            ("{\"a\": \"1\"}", "a value for \"a\" that is not a number"),
            ("{\"a\": true}", "a value for \"a\" that is not a number"),
            ("{\"a\": null}", "a value for \"a\" that is not a number"),
            (
                "{\"a\": {\"b\": 1}}",
                "a value for \"a\" that is not a number",
            ),
            ("{\"\": 1}", "not a name a metric can have"),
            ("{\"a b\": 1}", "not a name a metric can have"),
            ("{\".a\": 1}", "not a name a metric can have"),
        ] {
            let found = parse_metrics_file(text.as_bytes()).unwrap_err();
            assert!(found.contains(problem), "{text:?}: {found}");
        }
        // A number too large for the machine is no number.
        let huge = format!("{{\"a\": 1{}}}", "0".repeat(400));
        assert!(parse_metrics_file(huge.as_bytes()).is_err());

        let long = format!("{{\"a\": 1{}}}", " ".repeat(MAX_METRICS_FILE_BYTES));
        assert!(
            parse_metrics_file(long.as_bytes())
                .unwrap_err()
                .contains("bytes long")
        );
        let many: Vec<String> = (0..=MAX_METRICS_FILE_ENTRIES)
            .map(|n| format!("\"k{n}\": 1"))
            .collect();
        assert!(
            parse_metrics_file(format!("{{{}}}", many.join(",")).as_bytes())
                .unwrap_err()
                .contains("the limit is 1000")
        );
        let key = "k".repeat(MAX_METRIC_KEY_LEN + 1);
        assert!(parse_metrics_file(format!("{{\"{key}\": 1}}").as_bytes()).is_err());
    }

    #[test]
    fn a_metric_has_a_value_only_when_every_trial_reported_it() {
        let experiments = [experiment("play", 3), experiment("bench", 1)];
        let mut worst = metric("play.turns", Direction::Down);
        worst.aggregate = Aggregate::Max;
        let metrics = [
            metric("play.rate", Direction::Up),
            worst,
            metric("bench.ms", Direction::Down),
            metric("bench.absent", Direction::Down),
            metric("ghost.x", Direction::Up),
        ];
        let (one, two, three) = (
            values(&[("rate", 0.5), ("turns", 10.0)]),
            values(&[("rate", 1.0), ("turns", 14.0)]),
            values(&[("rate", 0.0)]),
        );
        let bench = values(&[("ms", 120.0)]);
        let trials = [
            Trials {
                experiment: "play",
                values: vec![Some(&one), Some(&two), Some(&three)],
                gave_nothing: None,
            },
            Trials {
                experiment: "bench",
                values: vec![Some(&bench)],
                gave_nothing: None,
            },
        ];
        let measured = summarize(&metrics, &experiments, &trials);
        let by_name = |name: &str| measured.iter().find(|one| one.name == name).unwrap();
        assert_eq!(by_name("play.rate").value, Some(0.5));
        assert_eq!(by_name("play.rate").note, None);
        // The third trial did not say how many turns it took.
        assert_eq!(by_name("play.turns").value, None);
        assert_eq!(
            by_name("play.turns").note.as_deref(),
            Some("1 of the 3 trials of the experiment play did not report \"turns\"")
        );
        assert_eq!(by_name("bench.ms").value, Some(120.0));
        assert_eq!(
            by_name("bench.absent").note.as_deref(),
            Some("the experiment bench did not report \"absent\"")
        );
        assert_eq!(
            by_name("ghost.x").note.as_deref(),
            Some("there is no experiment named \"ghost\"")
        );
        assert_eq!(
            measured.iter().map(|one| &one.name).collect::<Vec<_>>(),
            metrics.iter().map(|one| &one.name).collect::<Vec<_>>()
        );

        // A trial that gave nothing, and trials that never ran.
        let failed = [Trials {
            experiment: "play",
            values: vec![Some(&one), None, Some(&two)],
            gave_nothing: Some((2, "the command exited with code 3")),
        }];
        let measured = summarize(&metrics[..1], &experiments, &failed);
        assert_eq!(measured[0].value, None);
        // Why the trial gave nothing says more than that a number is
        // missing.
        assert_eq!(
            measured[0].note.as_deref(),
            Some("trial 2 of the experiment play gave nothing: the command exited with code 3")
        );
        let short = [Trials {
            experiment: "play",
            values: vec![Some(&one)],
            gave_nothing: None,
        }];
        let measured = summarize(&metrics[..1], &experiments, &short);
        assert_eq!(
            measured[0].note.as_deref(),
            Some("2 of the 3 trials of the experiment play did not report \"rate\"")
        );
        let measured = summarize(&metrics[2..3], &experiments, &failed);
        assert_eq!(
            measured[0].note.as_deref(),
            Some("the experiment bench was not run")
        );
    }

    #[test]
    fn a_metric_that_only_records_never_turns_a_change_down() {
        let plain = metric("play.rate", Direction::Up);
        assert!(!plain.decides());
        for (value, baseline) in [
            (None, None),
            (Some(0.0), Some(1.0)),
            (None, Some(1.0)),
            (Some(-5.0), None),
        ] {
            assert_eq!(judge_metric(&plain, value, baseline), None);
        }
    }

    #[test]
    fn a_ratchet_holds_within_its_tolerance_in_the_metrics_own_direction() {
        let mut up = metric("play.rate", Direction::Up);
        up.ratchet = true;
        up.tolerance = 0.02;
        assert_eq!(judge_metric(&up, Some(0.80), Some(0.80)), None);
        assert_eq!(judge_metric(&up, Some(0.95), Some(0.80)), None);
        assert_eq!(judge_metric(&up, Some(0.785), Some(0.80)), None);
        assert_eq!(
            judge_metric(&up, Some(0.75), Some(0.80)),
            Some(MetricProblem::Regressed {
                value: 0.75,
                baseline: 0.80,
                tolerance: 0.02
            })
        );
        // Nothing to hold on to yet: the first value is taken as it is.
        assert_eq!(judge_metric(&up, Some(0.1), None), None);
        // No value where one is needed is not a pass.
        assert_eq!(
            judge_metric(&up, None, Some(0.8)),
            Some(MetricProblem::Missing)
        );
        assert_eq!(judge_metric(&up, None, None), Some(MetricProblem::Missing));

        let mut down = metric("bench.ms", Direction::Down);
        down.ratchet = true;
        assert_eq!(judge_metric(&down, Some(100.0), Some(100.0)), None);
        assert_eq!(judge_metric(&down, Some(60.0), Some(100.0)), None);
        assert_eq!(
            judge_metric(&down, Some(100.5), Some(100.0)),
            Some(MetricProblem::Regressed {
                value: 100.5,
                baseline: 100.0,
                tolerance: 0.0
            })
        );
        down.tolerance = 5.0;
        assert_eq!(judge_metric(&down, Some(105.0), Some(100.0)), None);
        assert!(judge_metric(&down, Some(105.1), Some(100.0)).is_some());
    }

    #[test]
    fn bounds_hold_whatever_the_metric_was_before() {
        let mut bounded = metric("play.rate", Direction::Up);
        bounded.at_least = Some(0.5);
        bounded.at_most = Some(1.0);
        assert!(bounded.decides());
        assert_eq!(judge_metric(&bounded, Some(0.5), None), None);
        assert_eq!(judge_metric(&bounded, Some(1.0), Some(0.2)), None);
        assert_eq!(
            judge_metric(&bounded, Some(0.49), Some(0.1)),
            Some(MetricProblem::TooLow {
                value: 0.49,
                at_least: 0.5
            })
        );
        assert_eq!(
            judge_metric(&bounded, Some(1.5), None),
            Some(MetricProblem::TooHigh {
                value: 1.5,
                at_most: 1.0
            })
        );
        assert_eq!(
            judge_metric(&bounded, None, None),
            Some(MetricProblem::Missing)
        );
        // A bound stops the slow slide a ratchet with a tolerance allows.
        bounded.ratchet = true;
        bounded.tolerance = 0.1;
        assert_eq!(judge_metric(&bounded, Some(0.55), Some(0.6)), None);
        assert!(matches!(
            judge_metric(&bounded, Some(0.45), Some(0.5)),
            Some(MetricProblem::TooLow { .. })
        ));
    }

    #[test]
    fn problems_and_rules_read_as_sentences() {
        let text = |problem: MetricProblem| format!("play.rate {problem}");
        assert_eq!(text(MetricProblem::Missing), "play.rate has no value");
        assert_eq!(
            text(MetricProblem::Regressed {
                value: 0.75,
                baseline: 0.8,
                tolerance: 0.02
            }),
            "play.rate is 0.75, worse than the 0.8 it was before by more than 0.02"
        );
        assert_eq!(
            text(MetricProblem::Regressed {
                value: 3.0,
                baseline: 2.0,
                tolerance: 0.0
            }),
            "play.rate is 3, worse than the 2 it was before"
        );
        assert_eq!(
            text(MetricProblem::TooLow {
                value: 0.25,
                at_least: 0.5
            }),
            "play.rate is 0.25, below the least allowed, 0.5"
        );
        assert_eq!(
            text(MetricProblem::TooHigh {
                value: 1200.0,
                at_most: 1000.0
            }),
            "play.rate is 1200, above the most allowed, 1000"
        );

        let mut rule = metric("play.rate", Direction::Up);
        assert_eq!(rule.rule(), "higher is better");
        rule.ratchet = true;
        assert_eq!(rule.rule(), "higher is better, may not fall");
        rule.tolerance = 0.02;
        rule.at_least = Some(0.5);
        assert_eq!(
            rule.rule(),
            "higher is better, may not fall by more than 0.02, at least 0.5"
        );
        let mut rule = metric("bench.ms", Direction::Down);
        rule.ratchet = true;
        rule.at_most = Some(250.0);
        assert_eq!(rule.rule(), "lower is better, may not rise, at most 250");
        assert_eq!(rule.experiment(), "bench");
        assert_eq!(rule.key(), "ms");
        assert_eq!(metric("a.b.c", Direction::Up).key(), "b.c");
    }

    #[test]
    fn numbers_are_shown_with_six_digits_that_matter() {
        for (value, text) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (0.75, "0.75"),
            (0.1 + 0.2, "0.3"),
            (2.0 / 3.0, "0.666667"),
            (1234.5678, "1234.57"),
            (123_456.789, "123457"),
            (1_234_567.0, "1234567"),
            (-12.5, "-12.5"),
            (0.000_123_456_7, "0.000123457"),
            (-0.000_000_1, "-1e-7"),
            (1e20, "1e20"),
        ] {
            assert_eq!(show(value), text, "{value}");
        }
    }

    #[test]
    fn the_fingerprint_follows_what_is_measured_and_not_how_it_is_judged() {
        let experiments = [experiment("play", 3)];
        let metrics = [metric("play.rate", Direction::Up)];
        let before = measurement_fingerprint(&experiments, &metrics);

        let mut judged = metrics.clone();
        judged[0].ratchet = true;
        judged[0].tolerance = 0.5;
        judged[0].direction = Direction::Down;
        judged[0].at_least = Some(1.0);
        assert_eq!(measurement_fingerprint(&experiments, &judged), before);
        let mut patient = experiments.clone();
        patient[0].timeout = Duration::from_secs(1);
        assert_eq!(measurement_fingerprint(&patient, &metrics), before);

        let mut more = experiments.clone();
        more[0].trials = 4;
        assert_ne!(measurement_fingerprint(&more, &metrics), before);
        let mut other = experiments.clone();
        other[0].run = "./measure --fast".to_owned();
        assert_ne!(measurement_fingerprint(&other, &metrics), before);
        let mut median = metrics.clone();
        median[0].aggregate = Aggregate::Median;
        assert_ne!(measurement_fingerprint(&experiments, &median), before);
        assert_ne!(measurement_fingerprint(&experiments, &[]), before);
    }
}
