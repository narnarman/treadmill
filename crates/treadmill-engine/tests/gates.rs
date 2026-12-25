//! The gate runner against real commands.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use treadmill_core::{GateConfig, GateStatus, Stage, Verdict};
use treadmill_engine::gates::{
    BASE_ENVIRONMENT, GATE_VARIABLE, GateError, GateReport, GateRun, run_gates,
};
use treadmill_proc::Cancel;

fn gate(name: &str, run: &str) -> GateConfig {
    GateConfig {
        name: name.to_owned(),
        run: run.to_owned(),
        stage: Stage::Build,
        required: true,
        timeout: Duration::from_secs(60),
        idle_timeout: None,
        retries: 0,
        parallel: false,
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

    fn run<'a>(&'a self, gates: &'a [GateConfig]) -> GateRun<'a> {
        let mut run = GateRun::new(gates, self.work.path(), self.out.path());
        run.term_grace = Duration::from_secs(2);
        run
    }

    fn go(&self, gates: &[GateConfig]) -> GateReport {
        run_gates(&self.run(gates), &Cancel::new()).unwrap()
    }
}

fn text(path: &Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned()
}

fn statuses(report: &GateReport) -> Vec<(&str, GateStatus)> {
    report
        .results
        .iter()
        .map(|result| (result.name.as_str(), result.status))
        .collect()
}

#[test]
fn passing_gates_give_a_passing_verdict_and_leave_their_output_in_files() {
    let dirs = Dirs::new();
    let gates = [
        gate("build", "echo building; echo warnings >&2"),
        gate("test", "echo \"gate=$TREADMILL_GATE\"; pwd -P"),
    ];

    let report = dirs.go(&gates);

    assert_eq!(report.verdict, Verdict::Pass { flaky: vec![] });
    assert_eq!(report.failure, None);
    assert!(!report.cancelled);
    assert_eq!(
        statuses(&report),
        [("build", GateStatus::Passed), ("test", GateStatus::Passed)]
    );

    let build = &report.results[0].attempts[0];
    assert_eq!((build.end, build.exit_code), ("exited", Some(0)));
    assert_eq!(build.stdout, dirs.out.path().join("build.1.stdout"));
    assert_eq!(text(&build.stdout), "building\n");
    assert_eq!(text(&build.stderr), "warnings\n");
    assert_eq!(build.output_bytes, 18);

    // The command is told which gate it is, and runs in the working tree.
    let test = &report.results[1].attempts[0];
    let work = fs::canonicalize(dirs.work.path()).unwrap();
    assert_eq!(
        text(&test.stdout),
        format!("gate=test\n{}\n", work.display())
    );
}

#[test]
fn no_gates_means_nothing_failed() {
    let report = Dirs::new().go(&[]);
    assert_eq!(report.verdict, Verdict::Pass { flaky: vec![] });
    assert!(report.results.is_empty());
}

#[test]
fn a_required_failure_settles_the_verdict_and_the_rest_is_not_run() {
    let dirs = Dirs::new();
    let gates = [
        gate("build", "true"),
        gate("test", "echo 'assertion failed'; exit 3"),
        gate("lint", "touch lint-ran"),
    ];

    let report = dirs.go(&gates);

    assert_eq!(
        report.verdict,
        Verdict::Fail {
            failed: vec!["test".into()],
            not_run: vec!["lint".into()],
        }
    );
    assert_eq!(
        statuses(&report),
        [
            ("build", GateStatus::Passed),
            ("test", GateStatus::Failed),
            ("lint", GateStatus::NotRun),
        ]
    );
    assert_eq!(report.results[1].attempts[0].exit_code, Some(3));
    assert_eq!(
        report.results[1].attempts[0].describe(),
        "exited with code 3"
    );
    assert_eq!(
        report.results[2].note.as_deref(),
        Some("the required gate \"test\" failed")
    );
    assert!(!dirs.work.path().join("lint-ran").exists());
    assert!(report.failure.is_some());
}

#[test]
fn keep_going_runs_everything_whatever_fails() {
    let dirs = Dirs::new();
    let gates = [gate("test", "exit 1"), gate("lint", "touch lint-ran")];
    let mut run = dirs.run(&gates);
    run.keep_going = true;

    let report = run_gates(&run, &Cancel::new()).unwrap();

    assert_eq!(
        statuses(&report),
        [("test", GateStatus::Failed), ("lint", GateStatus::Passed)]
    );
    assert!(dirs.work.path().join("lint-ran").exists());
    assert!(!report.verdict.passed());
}

#[test]
fn an_optional_gate_is_recorded_and_changes_nothing() {
    let dirs = Dirs::new();
    let mut style = gate("style", "echo 'line too long'; exit 1");
    style.required = false;
    let gates = [style, gate("test", "touch test-ran")];

    let report = dirs.go(&gates);

    assert_eq!(report.verdict, Verdict::Pass { flaky: vec![] });
    assert_eq!(
        statuses(&report),
        [("style", GateStatus::Failed), ("test", GateStatus::Passed)]
    );
    assert!(dirs.work.path().join("test-ran").exists());
    // Nothing required failed, so there is no failure to fingerprint.
    assert_eq!(report.failure, None);
}

#[test]
fn a_gate_that_passes_on_a_retry_is_flaky_not_failed() {
    let dirs = Dirs::new();
    // Fails the first time it runs in this tree, passes from then on.
    let mut flaky = gate(
        "test",
        "test -e ran-before || { touch ran-before; exit 1; }",
    );
    flaky.retries = 2;
    let gates = [flaky];

    let report = dirs.go(&gates);

    assert_eq!(
        report.verdict,
        Verdict::Pass {
            flaky: vec!["test".into()]
        }
    );
    let result = &report.results[0];
    assert_eq!(result.status, GateStatus::Flaky);
    assert_eq!(result.attempts.len(), 2);
    assert_eq!(result.attempts[0].exit_code, Some(1));
    assert_eq!(result.attempts[1].exit_code, Some(0));
    // Each attempt has files of its own.
    assert_eq!(
        result.attempts[1].stdout,
        dirs.out.path().join("test.2.stdout")
    );
    assert!(result.attempts[0].stdout.exists());
}

#[test]
fn a_gate_that_keeps_failing_uses_all_its_retries_and_fails() {
    let dirs = Dirs::new();
    let mut broken = gate("test", "echo attempt >> attempts.log; exit 1");
    broken.retries = 2;
    let gates = [broken];

    let report = dirs.go(&gates);

    assert_eq!(report.results[0].status, GateStatus::Failed);
    assert_eq!(report.results[0].attempts.len(), 3);
    assert_eq!(
        text(&dirs.work.path().join("attempts.log")).lines().count(),
        3
    );
    assert!(!report.verdict.passed());
}

#[test]
fn a_gate_that_runs_too_long_is_stopped_and_counts_as_failed() {
    let dirs = Dirs::new();
    let mut slow = gate("test", "echo started; sleep 600");
    slow.timeout = Duration::from_millis(300);
    let gates = [slow];

    let started = Instant::now();
    let report = dirs.go(&gates);

    assert!(started.elapsed() < Duration::from_secs(30));
    let attempt = &report.results[0].attempts[0];
    assert_eq!(report.results[0].status, GateStatus::Failed);
    assert_eq!(attempt.end, "timed_out");
    assert_eq!(attempt.exit_code, None);
    assert_eq!(attempt.describe(), "timed out after 0.3s");
    assert_eq!(text(&attempt.stdout), "started\n");
}

#[test]
fn a_gate_that_floods_its_output_is_stopped() {
    let dirs = Dirs::new();
    let mut noisy = gate(
        "test",
        "while :; do echo 0123456789012345678901234567890123456789; done",
    );
    noisy.max_output = 64 * 1024;
    let gates = [noisy];

    let report = dirs.go(&gates);

    let attempt = &report.results[0].attempts[0];
    assert_eq!(report.results[0].status, GateStatus::Failed);
    assert_eq!(attempt.end, "output_limit");
    assert!(attempt.output_bytes > 64 * 1024);
}

#[test]
fn a_silent_gate_is_stopped_by_its_idle_timeout() {
    let dirs = Dirs::new();
    let mut hung = gate("test", "echo compiling; sleep 600");
    hung.idle_timeout = Some(Duration::from_millis(300));
    let gates = [hung];

    let report = dirs.go(&gates);

    assert_eq!(report.results[0].attempts[0].end, "stalled");
    assert_eq!(report.results[0].status, GateStatus::Failed);
}

/// Waits for the other gate's flag, for up to twenty seconds.
fn meet(own: &str, other: &str) -> String {
    format!(
        "touch {own}.flag; i=0; \
         while [ ! -e {other}.flag ]; do \
           i=$((i+1)); [ $i -lt 400 ] || exit 1; sleep 0.05; \
         done"
    )
}

#[test]
fn parallel_neighbours_run_at_the_same_time() {
    let dirs = Dirs::new();
    // Each gate passes only if the other one is running while it runs.
    let mut left = gate("left", &meet("left", "right"));
    let mut right = gate("right", &meet("right", "left"));
    left.parallel = true;
    right.parallel = true;
    let gates = [left, right];

    let report = dirs.go(&gates);

    assert_eq!(report.verdict, Verdict::Pass { flaky: vec![] });
    // The results come back in the order of the configuration.
    assert_eq!(
        statuses(&report),
        [("left", GateStatus::Passed), ("right", GateStatus::Passed)]
    );
}

#[test]
fn gates_that_are_not_parallel_never_overlap() {
    let dirs = Dirs::new();
    let busy = "test ! -e busy || exit 1; touch busy; sleep 0.2; rm busy";
    let gates = [gate("one", busy), gate("two", busy), gate("three", busy)];

    let report = dirs.go(&gates);

    assert_eq!(report.verdict, Verdict::Pass { flaky: vec![] });
}

#[test]
fn a_failure_in_a_parallel_group_lets_the_group_finish_and_stops_what_follows() {
    let dirs = Dirs::new();
    let mut failing = gate("failing", "exit 1");
    let mut sibling = gate("sibling", "sleep 0.2; touch sibling-ran");
    failing.parallel = true;
    sibling.parallel = true;
    let gates = [failing, sibling, gate("after", "touch after-ran")];

    let report = dirs.go(&gates);

    assert_eq!(
        statuses(&report),
        [
            ("failing", GateStatus::Failed),
            ("sibling", GateStatus::Passed),
            ("after", GateStatus::NotRun),
        ]
    );
    assert!(dirs.work.path().join("sibling-ran").exists());
    assert!(!dirs.work.path().join("after-ran").exists());
}

#[test]
fn the_time_limit_of_the_run_cuts_timeouts_and_stops_new_gates() {
    let dirs = Dirs::new();
    let gates = [gate("slow", "sleep 600"), gate("next", "touch next-ran")];
    let mut run = dirs.run(&gates);
    run.time_limit = Some(Duration::from_millis(300));
    // Without this the second gate would be skipped for the failure alone.
    run.keep_going = true;

    let started = Instant::now();
    let report = run_gates(&run, &Cancel::new()).unwrap();

    assert!(started.elapsed() < Duration::from_secs(30));
    let slow = &report.results[0];
    assert_eq!(slow.status, GateStatus::Failed);
    assert_eq!(slow.attempts[0].end, "timed_out");
    // Its own timeout is a minute; it ran under what the run had left.
    assert!(slow.attempts[0].timeout_ms <= 300);

    let next = &report.results[1];
    assert_eq!(next.status, GateStatus::NotRun);
    assert_eq!(
        next.note.as_deref(),
        Some("the time limit of the run was reached")
    );
    assert!(!dirs.work.path().join("next-ran").exists());
    assert_eq!(
        report.verdict,
        Verdict::Fail {
            failed: vec!["slow".into()],
            not_run: vec!["next".into()],
        }
    );
}

#[test]
fn a_cancel_ends_the_running_gate_and_skips_the_rest() {
    let dirs = Dirs::new();
    let gates = [
        gate("slow", "touch ready; sleep 600"),
        gate("next", "touch next-ran"),
    ];
    let run = dirs.run(&gates);
    let cancel = Cancel::new();

    let started = Instant::now();
    let report = thread::scope(|scope| {
        let handle = scope.spawn(|| run_gates(&run, &cancel));
        let ready = dirs.work.path().join("ready");
        while !ready.exists() {
            assert!(started.elapsed() < Duration::from_secs(60), "never ready");
            thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel();
        handle.join().unwrap().unwrap()
    });

    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(report.cancelled);
    assert_eq!(
        statuses(&report),
        [("slow", GateStatus::NotRun), ("next", GateStatus::NotRun)]
    );
    // What was cut short is on record, but it is not a failure of the tree.
    assert_eq!(report.results[0].attempts[0].end, "cancelled");
    assert_eq!(
        report.results[0].note.as_deref(),
        Some("the run was cancelled")
    );
    assert_eq!(report.failure, None);
    assert!(!report.verdict.passed());
    assert!(!dirs.work.path().join("next-ran").exists());
}

#[test]
fn a_gate_sees_the_basic_environment_and_what_was_allowed_and_nothing_else() {
    // A variable that this process has and that gates do not get unless it
    // is allowed. Cargo sets the first choice for every test run; the search
    // covers a test binary that is started by hand.
    let outside_the_basics = |name: &str| {
        !BASE_ENVIRONMENT.contains(&name)
            && name != GATE_VARIABLE
            && name.starts_with(|first: char| first.is_ascii_alphabetic())
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
    };
    let (secret, value) = std::env::var("CARGO_MANIFEST_DIR")
        .map(|value| ("CARGO_MANIFEST_DIR".to_owned(), value))
        .ok()
        .or_else(|| {
            std::env::vars_os()
                .filter_map(|(name, value)| {
                    Some((name.into_string().ok()?, value.into_string().ok()?))
                })
                .find(|(name, value)| {
                    outside_the_basics(name) && !value.is_empty() && value.trim() == value
                })
        })
        .expect("an environment variable beyond the basic ones to test with");
    let script = format!("printf '%s|%s' \"${{{secret}-unset}}\" \"${{PATH:+path}}\"");
    let dirs = Dirs::new();
    let gates = [gate("env", &script)];

    let report = dirs.go(&gates);
    assert_eq!(text(&report.results[0].attempts[0].stdout), "unset|path");

    let allowed = [secret.clone()];
    let mut run = dirs.run(&gates);
    run.env_allow = &allowed;
    let report = run_gates(&run, &Cancel::new()).unwrap();
    assert_eq!(
        text(&report.results[0].attempts[0].stdout),
        format!("{value}|path")
    );
}

#[test]
fn the_same_failure_has_the_same_fingerprint_in_another_tree_at_another_time() {
    // The process id and the directory differ between the two runs.
    let failing = "echo \"FAILED api::lists at $PWD/tests/api.rs:88 (pid $$) in 0.$$ s\"; exit 1";
    let first = Dirs::new().go(&[gate("test", failing)]);
    let second = Dirs::new().go(&[gate("test", failing)]);
    assert!(first.failure.is_some());
    assert_eq!(first.failure, second.failure);

    let other = Dirs::new().go(&[gate("test", "echo 'FAILED api::creates'; exit 1")]);
    assert_ne!(first.failure, other.failure);

    // The same words from a different gate are a different failure.
    let renamed = Dirs::new().go(&[gate("lint", failing)]);
    assert_ne!(first.failure, renamed.failure);
}

#[test]
fn a_missing_working_tree_is_an_error_not_a_failed_gate() {
    let out = tempfile::tempdir().unwrap();
    let gates = [gate("test", "true")];
    let missing = out.path().join("no-such-tree");
    let run = GateRun::new(&gates, &missing, out.path());

    let error = run_gates(&run, &Cancel::new()).unwrap_err();

    assert!(matches!(error, GateError::Workdir { .. }), "{error}");
}

#[test]
fn an_output_directory_that_cannot_be_created_is_an_error() {
    let dirs = Dirs::new();
    let in_the_way = dirs.out.path().join("file");
    fs::write(&in_the_way, "not a directory").unwrap();
    let gates = [gate("test", "touch ran")];
    let below = in_the_way.join("logs");
    let run = GateRun::new(&gates, dirs.work.path(), &below);

    let error = run_gates(&run, &Cancel::new()).unwrap_err();

    assert!(matches!(error, GateError::OutDir { .. }), "{error}");
    assert!(!dirs.work.path().join("ran").exists());
}

#[test]
fn the_output_directory_is_created_when_it_is_missing() {
    let dirs = Dirs::new();
    let gates = [gate("test", "echo hi")];
    let nested = dirs.out.path().join("a").join("b");
    let run = GateRun::new(&gates, dirs.work.path(), &nested);

    let report = run_gates(&run, &Cancel::new()).unwrap();

    assert_eq!(text(&nested.join("test.1.stdout")), "hi\n");
    assert!(report.verdict.passed());
    // Output holds what programs read: it is for its owner only.
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dirs.out.path().join("a")), 0o700);
    assert_eq!(mode(&nested), 0o700);
    for stream in ["stdout", "stderr"] {
        assert_eq!(mode(&nested.join(format!("test.1.{stream}"))), 0o600);
    }
}

#[test]
fn the_report_serializes_for_machines() {
    let dirs = Dirs::new();
    let gates = [gate("build", "true"), gate("test", "exit 2")];

    let report = dirs.go(&gates);
    let json = serde_json::to_value(&report).unwrap();

    assert_eq!(json["verdict"]["verdict"], "fail");
    assert_eq!(json["verdict"]["failed"][0], "test");
    assert_eq!(json["results"][0]["status"], "passed");
    assert_eq!(json["results"][1]["status"], "failed");
    assert_eq!(json["results"][1]["attempts"][0]["end"], "exited");
    assert_eq!(json["results"][1]["attempts"][0]["exit_code"], 2);
    assert_eq!(json["failure"].as_str().map(str::len), Some(64));
    assert_eq!(json["cancelled"], false);
}
