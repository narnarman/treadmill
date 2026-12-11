//! The experiment runner against real commands.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use treadmill_core::ExperimentConfig;
use treadmill_engine::experiments::{
    ExperimentReport, ExperimentRun, TrialResult, run_experiments,
};
use treadmill_engine::gates::GateError;
use treadmill_proc::Cancel;

/// What a trial runs to report the numbers in `json`.
fn reports(json: &str) -> String {
    format!("printf '%s' '{json}' > \"$TREADMILL_OUT/metrics.json\"")
}

fn experiment(name: &str, run: &str, trials: u32) -> ExperimentConfig {
    ExperimentConfig {
        name: name.to_owned(),
        run: run.to_owned(),
        timeout: Duration::from_secs(60),
        trials,
        metrics_file: "metrics.json".to_owned(),
        max_output: 64 * 1024 * 1024,
    }
}

/// A working tree and an output directory that live as long as the value.
struct Dirs {
    work: TempDir,
    out: TempDir,
}

impl Dirs {
    fn new() -> Self {
        Self {
            work: tempfile::tempdir().unwrap(),
            out: tempfile::tempdir().unwrap(),
        }
    }

    fn run<'a>(&'a self, experiments: &'a [ExperimentConfig]) -> ExperimentRun<'a> {
        let mut run = ExperimentRun::new(experiments, self.work.path(), self.out.path());
        run.term_grace = Duration::from_secs(2);
        run
    }

    fn go(&self, experiments: &[ExperimentConfig]) -> ExperimentReport {
        run_experiments(&self.run(experiments), &Cancel::new()).unwrap()
    }
}

fn text(path: &Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned()
}

fn numbers(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect()
}

/// The end of each trial and why it gave nothing, if it did.
fn ends(report: &ExperimentReport) -> Vec<(&str, u32, &str, Option<&str>)> {
    report
        .trials
        .iter()
        .map(|trial| {
            (
                trial.experiment.as_str(),
                trial.trial,
                trial.end,
                trial.note.as_deref(),
            )
        })
        .collect()
}

/// The one trial of a run of one experiment with one trial.
fn only(report: &ExperimentReport) -> &TrialResult {
    assert_eq!(report.trials.len(), 1, "{report:?}");
    &report.trials[0]
}

#[test]
fn every_trial_reports_its_numbers_in_a_file_in_a_directory_of_its_own() {
    let dirs = Dirs::new();
    let run = "echo \"$TREADMILL_EXPERIMENT trial $TREADMILL_TRIAL seed $TREADMILL_SEED\"; \
               pwd -P; \
               printf '{\"rate\": 0.5, \"turn\": %s}' \"$TREADMILL_TRIAL\" \
               > \"$TREADMILL_OUT/metrics.json\"";
    let experiments = [
        experiment("play", run, 3),
        experiment("bench", &reports("{\"ms\": 120}"), 1),
    ];

    let report = dirs.go(&experiments);

    assert!(!report.cancelled && !report.out_of_time);
    assert_eq!(
        ends(&report),
        [
            ("play", 1, "exited", None),
            ("play", 2, "exited", None),
            ("play", 3, "exited", None),
            ("bench", 1, "exited", None),
        ]
    );
    for (trial, number) in report.trials.iter().zip([1.0, 2.0, 3.0]) {
        assert_eq!(trial.exit_code, Some(0));
        assert_eq!(
            trial.values,
            Some(numbers(&[("rate", 0.5), ("turn", number)]))
        );
    }
    assert_eq!(report.trials[3].values, Some(numbers(&[("ms", 120.0)])));

    // The command is told what it runs as, starts in the working tree, and
    // leaves what it printed in files next to the trials' directories.
    let work = fs::canonicalize(dirs.work.path()).unwrap();
    assert_eq!(
        text(&dirs.out.path().join("play.2.stdout")),
        format!("play trial 2 seed 2\n{}\n", work.display())
    );
    assert!(dirs.out.path().join("play/3/metrics.json").is_file());
    assert!(dirs.out.path().join("bench/1/metrics.json").is_file());
    // Nothing was written into the tree.
    assert_eq!(fs::read_dir(dirs.work.path()).unwrap().count(), 0);

    // The trials are handed on by experiment, in order.
    let grouped = report.by_experiment();
    assert_eq!(grouped.len(), 2);
    assert_eq!(
        (grouped[0].experiment, grouped[0].values.len()),
        ("play", 3)
    );
    assert_eq!(grouped[0].gave_nothing, None);
    assert_eq!(
        (grouped[1].experiment, grouped[1].values.len()),
        ("bench", 1)
    );
}

#[test]
fn a_file_that_was_there_before_the_trial_is_no_measurement() {
    let dirs = Dirs::new();
    // One in the tree, as a change could bring along, and one where an
    // earlier run of the same trial left it.
    fs::write(dirs.work.path().join("metrics.json"), "{\"rate\": 1}").unwrap();
    let earlier = dirs.out.path().join("play/1");
    fs::create_dir_all(&earlier).unwrap();
    fs::write(earlier.join("metrics.json"), "{\"rate\": 1}").unwrap();
    fs::write(earlier.join("notes"), "from last time").unwrap();

    let report = dirs.go(&[experiment("play", "true", 1)]);

    let trial = only(&report);
    assert_eq!((trial.end, trial.exit_code), ("exited", Some(0)));
    assert_eq!(trial.values, None);
    assert_eq!(
        trial.note.as_deref(),
        Some("the file metrics.json was not written")
    );
    // The trial got its directory empty.
    assert_eq!(fs::read_dir(&earlier).unwrap().count(), 0);
}

#[test]
fn a_trial_that_gives_nothing_ends_its_experiment_and_no_other() {
    let dirs = Dirs::new();
    let flaky = format!(
        "[ \"$TREADMILL_TRIAL\" != 2 ] || exit 3; {}",
        reports("{\"x\": 1}")
    );
    let experiments = [
        experiment("first", &flaky, 4),
        experiment("second", &reports("{\"y\": 2}"), 2),
    ];

    let report = dirs.go(&experiments);

    let skipped = "trial 2 gave nothing, and the metrics need every trial";
    assert_eq!(
        ends(&report),
        [
            ("first", 1, "exited", None),
            ("first", 2, "exited", Some("the command exited with code 3")),
            ("first", 3, "not_run", Some(skipped)),
            ("first", 4, "not_run", Some(skipped)),
            ("second", 1, "exited", None),
            ("second", 2, "exited", None),
        ]
    );
    assert_eq!(report.trials[1].exit_code, Some(3));
    assert!(!report.out_of_time && !report.cancelled);
    // A trial that failed after it wrote its file reports nothing either.
    let late = format!("{}; exit 1", reports("{\"x\": 1}"));
    let report = dirs.go(&[experiment("late", &late, 1)]);
    assert_eq!(only(&report).values, None);

    // Why the first of them gave nothing goes on to whoever puts the
    // trials together.
    let report = dirs.go(&experiments);
    assert_eq!(
        report.by_experiment()[0].gave_nothing,
        Some((2, "the command exited with code 3"))
    );
}

#[test]
fn only_an_ordinary_file_of_numbers_is_read() {
    let dirs = Dirs::new();
    let outside = dirs.work.path().join("planted.json");
    fs::write(&outside, "{\"rate\": 1}").unwrap();
    let note = |run: &str| {
        let report = dirs.go(&[experiment("play", run, 1)]);
        let trial = only(&report);
        assert_eq!(trial.values, None, "{run}");
        trial.note.clone().unwrap()
    };

    // A link to a file elsewhere: what counts is what the trial wrote.
    assert_eq!(
        note("ln -s \"$PWD/planted.json\" \"$TREADMILL_OUT/metrics.json\""),
        "the file metrics.json is not an ordinary file in the trial's directory"
    );
    assert_eq!(
        note("mkdir \"$TREADMILL_OUT/metrics.json\""),
        "the file metrics.json is not an ordinary file in the trial's directory"
    );
    assert_eq!(
        note(&reports("nine out of ten")),
        "the file metrics.json is not a JSON object of names and numbers"
    );
    assert_eq!(
        note(&reports("{\"rate\": \"high\"}")),
        "the file metrics.json has a value for \"rate\" that is not a number"
    );
    assert_eq!(
        note(&reports("{\"a rate\": 1}")),
        "the file metrics.json has the key \"a rate\", which is not a name a metric can have"
    );
    assert_eq!(
        note("head -c 70000 /dev/zero > \"$TREADMILL_OUT/metrics.json\""),
        "the file metrics.json is 70000 bytes long; the limit is 65536"
    );
}

#[test]
fn the_file_can_be_asked_for_below_the_trials_directory_and_nowhere_else() {
    let dirs = Dirs::new();
    let elsewhere = dirs.work.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("numbers.json"), "{\"rate\": 1}").unwrap();
    let nested = |run: &str| {
        let mut experiment = experiment("play", run, 1);
        experiment.metrics_file = "results/numbers.json".to_owned();
        dirs.go(&[experiment])
    };

    let report = nested(
        "mkdir \"$TREADMILL_OUT/results\"; \
         printf '{\"rate\": 0.25}' > \"$TREADMILL_OUT/results/numbers.json\"",
    );
    assert_eq!(only(&report).values, Some(numbers(&[("rate", 0.25)])));

    // A directory on the way that is a link leads out of the trial's own.
    let report = nested("ln -s \"$PWD/elsewhere\" \"$TREADMILL_OUT/results\"");
    assert_eq!(only(&report).values, None);
    assert_eq!(
        only(&report).note.as_deref(),
        Some("the file results/numbers.json is not an ordinary file in the trial's directory")
    );
}

/// `path` as someone standing in the directory the tests run in would write
/// it: up to what the two have in common, and down from there.
fn seen_from_here(path: &Path) -> PathBuf {
    let here = std::env::current_dir().unwrap();
    let shared = here
        .components()
        .zip(path.components())
        .take_while(|(ours, theirs)| ours == theirs)
        .count();
    let mut relative = PathBuf::new();
    for _ in here.components().skip(shared) {
        relative.push("..");
    }
    for part in path.components().skip(shared) {
        relative.push(part);
    }
    relative
}

#[test]
fn a_directory_that_was_replaced_by_a_link_is_not_the_trials_own() {
    let dirs = Dirs::new();
    // Numbers that were lying about before any trial ran, laid out the way
    // the engine lays out its own directories.
    let planted = dirs.work.path().join("planted");
    fs::create_dir_all(planted.join("1")).unwrap();
    fs::write(planted.join("1/metrics.json"), "{\"rate\": 1}").unwrap();
    let nothing = |run: &str| {
        let report = dirs.go(&[experiment("play", run, 1)]);
        let trial = only(&report);
        assert_eq!(trial.values, None, "{run}");
        assert_eq!(
            trial.note.as_deref(),
            Some("the file metrics.json is not an ordinary file in the trial's directory"),
            "{run}"
        );
    };

    // The trial's directory itself, swapped for a link to one that holds a
    // file already.
    nothing("rmdir \"$TREADMILL_OUT\" && ln -s \"$PWD/planted/1\" \"$TREADMILL_OUT\"");
    // The run after it gets a directory of its own again, and the link is
    // gone without anything it pointed at having been touched.
    let report = dirs.go(&[experiment("play", &reports("{\"rate\": 0.5}"), 1)]);
    assert_eq!(only(&report).values, Some(numbers(&[("rate", 0.5)])));
    assert!(
        fs::symlink_metadata(dirs.out.path().join("play/1"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(text(&planted.join("1/metrics.json")), "{\"rate\": 1}");

    // The directory above it, the experiment's, swapped the same way.
    nothing(
        "above=$(dirname \"$TREADMILL_OUT\"); \
         rmdir \"$TREADMILL_OUT\" \"$above\" && ln -s \"$PWD/planted\" \"$above\"",
    );
    let report = dirs.go(&[experiment("play", &reports("{\"rate\": 0.5}"), 1)]);
    assert_eq!(only(&report).values, Some(numbers(&[("rate", 0.5)])));
    assert!(
        fs::symlink_metadata(dirs.out.path().join("play"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(text(&planted.join("1/metrics.json")), "{\"rate\": 1}");
}

#[test]
fn an_output_directory_named_from_where_the_caller_stands_is_found_by_the_trial() {
    // The tree and the output are in different places, and the output is
    // named relative to this process's directory, not to the tree.
    let work = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let named = seen_from_here(out.path());
    assert!(named.is_relative(), "{named:?}");
    assert!(named.is_dir(), "{named:?}");

    let experiments = [experiment(
        "play",
        "printf '%s' \"$TREADMILL_OUT\" > \"$TREADMILL_OUT/where\"; \
         printf '{\"rate\": 0.5}' > \"$TREADMILL_OUT/metrics.json\"",
        1,
    )];
    let mut run = ExperimentRun::new(&experiments, work.path(), &named);
    run.term_grace = Duration::from_secs(2);
    let report = run_experiments(&run, &Cancel::new()).unwrap();

    assert_eq!(
        only(&report).values,
        Some(numbers(&[("rate", 0.5)])),
        "{report:?}"
    );
    // The trial was given a path that means the same wherever it stands.
    let told = text(&out.path().join("play/1/where"));
    assert!(Path::new(&told).is_absolute(), "{told}");
    // Nothing was made in the tree to hold what the trial wrote.
    assert_eq!(fs::read_dir(work.path()).unwrap().count(), 0);
}

#[test]
fn a_trial_that_takes_too_long_is_stopped_and_gives_nothing() {
    let dirs = Dirs::new();
    let mut slow = experiment("slow", "sleep 60", 2);
    slow.timeout = Duration::from_millis(300);
    let experiments = [slow, experiment("quick", &reports("{\"x\": 1}"), 1)];

    let started = Instant::now();
    let report = dirs.go(&experiments);

    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(
        ends(&report),
        [
            (
                "slow",
                1,
                "timed_out",
                Some("the command did not finish in time")
            ),
            (
                "slow",
                2,
                "not_run",
                Some("trial 1 gave nothing, and the metrics need every trial")
            ),
            ("quick", 1, "exited", None),
        ]
    );
    // It had all the time the campaign gives it: the run was not short of
    // time, the experiment is slow.
    assert!(!report.out_of_time);
}

#[test]
fn a_run_that_is_out_of_time_says_so() {
    let dirs = Dirs::new();
    let experiments = [
        experiment("slow", "sleep 60", 1),
        experiment("next", &reports("{\"x\": 1}"), 2),
    ];
    let mut run = dirs.run(&experiments);
    run.time_limit = Some(Duration::from_millis(400));

    let started = Instant::now();
    let report = run_experiments(&run, &Cancel::new()).unwrap();

    assert!(started.elapsed() < Duration::from_secs(30));
    // What such a run reports says nothing about the tree, and the report
    // says so.
    assert!(report.out_of_time);
    assert!(!report.cancelled);
    let out_of_time = "the time limit of the run was reached";
    assert_eq!(
        ends(&report),
        [
            (
                "slow",
                1,
                "timed_out",
                Some("the command did not finish in time")
            ),
            ("next", 1, "not_run", Some(out_of_time)),
            ("next", 2, "not_run", Some(out_of_time)),
        ]
    );

    // With time to spare, the limit of the run changes nothing.
    let quick = [experiment("next", &reports("{\"x\": 1}"), 2)];
    let mut run = dirs.run(&quick);
    run.time_limit = Some(Duration::from_secs(120));
    let report = run_experiments(&run, &Cancel::new()).unwrap();
    assert!(!report.out_of_time);
    assert!(report.trials.iter().all(|trial| trial.values.is_some()));
}

#[test]
fn a_cancel_ends_the_running_trial_and_skips_the_rest() {
    let dirs = Dirs::new();
    let experiments = [
        experiment("slow", "sleep 60", 2),
        experiment("next", &reports("{\"x\": 1}"), 1),
    ];
    let run = dirs.run(&experiments);
    let cancel = Cancel::new();

    let started = Instant::now();
    let report = thread::scope(|scope| {
        let handle = scope.spawn(|| run_experiments(&run, &cancel));
        thread::sleep(Duration::from_millis(300));
        cancel.cancel();
        handle.join().unwrap().unwrap()
    });

    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(report.cancelled);
    let cancelled = Some("the run was cancelled");
    assert_eq!(
        ends(&report),
        [
            ("slow", 1, "cancelled", cancelled),
            ("slow", 2, "not_run", cancelled),
            ("next", 1, "not_run", cancelled),
        ]
    );
}

#[test]
fn no_experiments_and_a_missing_tree() {
    let dirs = Dirs::new();
    let report = dirs.go(&[]);
    assert!(report.trials.is_empty() && !report.out_of_time && !report.cancelled);

    let experiments = [experiment("play", "true", 1)];
    let gone = dirs.work.path().join("gone");
    let run = ExperimentRun::new(&experiments, &gone, dirs.out.path());
    assert!(matches!(
        run_experiments(&run, &Cancel::new()),
        Err(GateError::Workdir { .. })
    ));
}

#[test]
fn the_report_is_kept_as_json() {
    let dirs = Dirs::new();
    let report = dirs.go(&[experiment("play", &reports("{\"rate\": 0.5}"), 1)]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["cancelled"], false);
    assert_eq!(json["out_of_time"], false);
    assert_eq!(json["trials"][0]["experiment"], "play");
    assert_eq!(json["trials"][0]["trial"], 1);
    assert_eq!(json["trials"][0]["end"], "exited");
    assert_eq!(json["trials"][0]["values"]["rate"], 0.5);
}
