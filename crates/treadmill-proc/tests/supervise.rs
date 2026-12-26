//! The supervisor against real children that misbehave in every way the
//! engine has to survive: they hang, go silent, flood their output, ignore
//! signals, leave helpers behind and try to escape.
//!
//! The children are `/bin/sh` scripts, so the tests need nothing that a
//! minimal Linux system lacks.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use tempfile::TempDir;
use treadmill_proc::{
    Cancel, Capture, End, Env, Error, Input, Limits, MAX_INPUT_BYTES, Outcome, Spec, Stdin, run,
};

/// Generous enough that a loaded test machine cannot trip it by accident.
const LONG: Duration = Duration::from_secs(60);

fn sh(dir: &Path, script: &str) -> Spec {
    Spec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        stdin: Stdin::Empty,
        env: Env {
            inherit: vec!["PATH".into()],
            set: Vec::new(),
        },
        limits: Limits {
            timeout: LONG,
            idle_timeout: None,
            max_output_bytes: None,
            term_grace: Duration::from_secs(5),
            drain_timeout: Duration::from_secs(5),
        },
        capture: Capture {
            stdout: dir.join("stdout"),
            stderr: dir.join("stderr"),
            max_bytes: 1024 * 1024,
        },
        confinement: None,
    }
}

fn run_sh(script: &str) -> (TempDir, Outcome) {
    let dir = tempfile::tempdir().unwrap();
    let outcome = run(&sh(dir.path(), script), &Cancel::new()).unwrap();
    (dir, outcome)
}

fn text(path: &Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned()
}

/// Waits until `path` contains `needle`, so that a test acts only after the
/// child has reached a known point.
fn wait_for(path: &Path, needle: &str) {
    let until = Instant::now() + LONG;
    loop {
        if fs::read(path).is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle)) {
            return;
        }
        assert!(
            Instant::now() < until,
            "{needle:?} never showed up in {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// True while the process runs code. A zombie that nobody has collected yet
/// does not count: it holds nothing and does nothing.
fn is_running(pid: i32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rfind(')')
        .and_then(|end| stat[end + 1..].split_ascii_whitespace().next());
    !matches!(state, Some("Z" | "X") | None)
}

fn first_number(output: &str) -> i32 {
    output
        .lines()
        .find_map(|line| line.trim().parse().ok())
        .unwrap_or_else(|| panic!("no process id in {output:?}"))
}

#[test]
fn a_normal_exit_reports_the_code_and_both_streams() {
    let (_dir, outcome) = run_sh("echo to-out; echo to-err >&2; exit 7");

    assert_eq!(outcome.end, End::Exited { code: 7 });
    assert!(!outcome.end.success());
    assert_eq!(outcome.end.name(), "exited");
    assert!(!outcome.needed_kill);
    assert!(!outcome.leftover);
    assert_eq!(text(&outcome.stdout.path), "to-out\n");
    assert_eq!(text(&outcome.stderr.path), "to-err\n");
    assert_eq!(outcome.stdout.bytes, 7);
    assert_eq!(outcome.stderr.bytes, 7);
    for stream in [&outcome.stdout, &outcome.stderr] {
        assert!(stream.closed);
        assert!(!stream.truncated);
        assert_eq!(stream.error, None);
    }
}

#[test]
fn a_program_that_is_still_being_written_is_waited_for() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("program");
    fs::write(&program, "#!/bin/sh\necho written\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut spec = sh(dir.path(), "");
    spec.program = program.clone().into();
    spec.args.clear();

    let writer = fs::OpenOptions::new().append(true).open(&program).unwrap();
    let writing = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        drop(writer);
    });
    let outcome = run(&spec, &Cancel::new()).unwrap();
    writing.join().unwrap();
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(text(&dir.path().join("stdout")), "written\n");

    // One that never is finished is an error and not a wait without end.
    let _writer = fs::OpenOptions::new().append(true).open(&program).unwrap();
    let error = run(&spec, &Cancel::new()).unwrap_err();
    assert!(error.to_string().contains("cannot start"), "{error}");
}

#[test]
fn exit_code_zero_is_the_only_success() {
    let (_dir, outcome) = run_sh("exit 0");
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert!(outcome.end.success());
}

#[test]
fn a_child_killed_by_someone_else_is_reported_as_signaled() {
    let (_dir, outcome) = run_sh("kill -KILL $$");
    assert_eq!(outcome.end, End::Signaled { signal: 9 });
    assert!(!outcome.end.success());
    assert!(!outcome.needed_kill);
}

#[test]
fn a_child_that_never_ends_is_stopped_at_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(dir.path(), "echo started; sleep 600");
    spec.limits.timeout = Duration::from_millis(300);

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::TimedOut);
    assert!(outcome.duration >= Duration::from_millis(300));
    assert!(outcome.duration < LONG, "took {:?}", outcome.duration);
    // `sleep` dies of SIGTERM; nothing harsher was needed.
    assert!(!outcome.needed_kill);
    assert!(!outcome.leftover);
    assert_eq!(text(&outcome.stdout.path), "started\n");
    assert!(outcome.stdout.closed);
}

#[test]
fn a_busy_child_that_says_nothing_is_stopped_as_stalled() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(dir.path(), "while :; do :; done");
    spec.limits.idle_timeout = Some(Duration::from_millis(300));

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::Stalled);
    assert!(outcome.duration < LONG, "took {:?}", outcome.duration);
    assert_eq!(outcome.stdout.bytes + outcome.stderr.bytes, 0);
}

#[test]
fn output_keeps_resetting_the_idle_clock() {
    let dir = tempfile::tempdir().unwrap();
    // Three seconds of work in total, never more than a quarter of a second
    // of silence: the two-second idle limit must not fire.
    let mut spec = sh(
        dir.path(),
        "i=0; while [ $i -lt 12 ]; do echo tick; sleep 0.25; i=$((i+1)); done",
    );
    spec.limits.idle_timeout = Some(Duration::from_secs(2));

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert!(outcome.duration >= Duration::from_secs(3));
    assert_eq!(text(&outcome.stdout.path), "tick\n".repeat(12));
}

#[test]
fn output_on_stderr_counts_as_a_sign_of_life() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(
        dir.path(),
        "i=0; while [ $i -lt 12 ]; do echo tick >&2; sleep 0.25; i=$((i+1)); done",
    );
    spec.limits.idle_timeout = Some(Duration::from_secs(2));

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(outcome.stdout.bytes, 0);
    assert_eq!(outcome.stderr.bytes, 60);
}

#[test]
fn a_child_that_floods_its_output_is_stopped_and_the_files_stay_small() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(
        dir.path(),
        "while :; do echo 0123456789012345678901234567890123456789; done",
    );
    spec.limits.max_output_bytes = Some(256 * 1024);
    spec.capture.max_bytes = 16 * 1024;

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::OutputLimit);
    assert!(outcome.stdout.bytes > 256 * 1024);
    assert!(outcome.stdout.truncated);
    assert!(outcome.stdout.closed);
    let kept = fs::metadata(&outcome.stdout.path).unwrap().len();
    // The limit, plus the one-line note about what was left out.
    assert!(kept <= 16 * 1024 + 64, "capture file has {kept} bytes");
    assert!(text(&outcome.stdout.path).contains("bytes omitted]"));
}

#[test]
fn a_long_output_keeps_its_beginning_and_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(
        dir.path(),
        "echo THE-BEGINNING; i=0; \
         while [ $i -lt 4000 ]; do echo \"filler line number $i\"; i=$((i+1)); done; \
         echo THE-END",
    );
    spec.capture.max_bytes = 2048;

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert!(outcome.stdout.truncated);
    let kept = text(&outcome.stdout.path);
    assert!(kept.starts_with("THE-BEGINNING\n"), "{kept:?}");
    assert!(kept.ends_with("THE-END\n"), "{kept:?}");
    assert!(kept.contains("bytes omitted]"));
    assert!(outcome.stdout.bytes > 80_000);
}

#[test]
fn a_child_that_ignores_sigterm_is_killed_after_the_grace_period() {
    let dir = tempfile::tempdir().unwrap();
    // An ignored signal stays ignored in the `sleep` it starts, so nothing in
    // the group reacts to SIGTERM.
    let mut spec = sh(
        dir.path(),
        "trap '' TERM; echo ready; while :; do sleep 1; done",
    );
    spec.limits.term_grace = Duration::from_millis(300);
    let cancel = Cancel::new();

    let outcome = thread::scope(|scope| {
        let handle = scope.spawn(|| run(&spec, &cancel));
        wait_for(&spec.capture.stdout, "ready");
        cancel.cancel();
        handle.join().unwrap().unwrap()
    });

    assert_eq!(outcome.end, End::Cancelled);
    assert!(outcome.needed_kill);
    assert!(!outcome.leftover);
    assert!(outcome.duration < LONG, "took {:?}", outcome.duration);
}

#[test]
fn sigterm_gives_a_cooperative_child_the_chance_to_clean_up() {
    let dir = tempfile::tempdir().unwrap();
    let spec = sh(
        dir.path(),
        "trap 'echo cleaned-up; exit 3' TERM; echo ready; while :; do sleep 0.05; done",
    );
    let cancel = Cancel::new();

    let outcome = thread::scope(|scope| {
        let handle = scope.spawn(|| run(&spec, &cancel));
        wait_for(&spec.capture.stdout, "ready");
        cancel.cancel();
        handle.join().unwrap().unwrap()
    });

    // The reason is the supervisor's, whatever exit code the child chose.
    assert_eq!(outcome.end, End::Cancelled);
    assert_eq!(outcome.end.name(), "cancelled");
    assert!(!outcome.needed_kill);
    assert_eq!(text(&outcome.stdout.path), "ready\ncleaned-up\n");
}

#[test]
fn a_cancel_that_is_already_set_ends_the_child_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let spec = sh(dir.path(), "sleep 600");
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(cancel.is_cancelled());

    let outcome = run(&spec, &cancel).unwrap();

    assert_eq!(outcome.end, End::Cancelled);
    assert!(outcome.duration < LONG, "took {:?}", outcome.duration);
}

#[test]
fn helpers_left_in_the_group_die_with_the_leader() {
    // The leader starts two helpers and exits at once. One of them ignores
    // SIGTERM. Both keep the output pipe open, so if they survived, the
    // streams could not have ended either.
    let (_dir, outcome) = run_sh(
        "sleep 600 & echo $!; \
         (trap '' TERM; exec sleep 600) & echo $!; \
         exit 0",
    );

    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert!(!outcome.leftover);
    assert!(outcome.stdout.closed);
    assert!(outcome.stderr.closed);
    let output = text(&outcome.stdout.path);
    let helpers: Vec<i32> = output
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert_eq!(helpers.len(), 2, "{output:?}");
    for helper in helpers {
        assert!(!is_running(helper), "helper {helper} is still running");
    }
}

#[test]
fn helpers_die_when_the_leader_is_stopped_by_a_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(dir.path(), "sleep 600 & echo $!; wait");
    spec.limits.timeout = Duration::from_millis(300);

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::TimedOut);
    assert!(!outcome.leftover);
    let helper = first_number(&text(&outcome.stdout.path));
    assert!(!is_running(helper), "helper {helper} is still running");
}

/// Not a test of its own: [`a_process_that_left_the_group_cannot_hang_the_supervisor`]
/// starts this test binary again with the variable set, and this is what the
/// copy does. It moves to a session of its own, reports its process id and
/// then holds on to the output pipes it inherited.
#[test]
fn escapee_helper() {
    let Some(marker) = std::env::var_os("TREADMILL_PROC_ESCAPE") else {
        return;
    };
    let marker = PathBuf::from(marker);
    rustix::process::setsid().unwrap();
    let unfinished = marker.with_extension("tmp");
    fs::write(&unfinished, std::process::id().to_string()).unwrap();
    fs::rename(&unfinished, &marker).unwrap();
    thread::sleep(Duration::from_secs(600));
}

/// Kills the escaped process when the test ends, however it ends.
struct KillOnDrop(i32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = Pid::from_raw(self.0) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

#[test]
fn a_process_that_left_the_group_cannot_hang_the_supervisor() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("escaped");
    // The leader waits until the helper has really left, then exits.
    let mut spec = sh(
        dir.path(),
        "\"$TEST_BINARY\" --exact escapee_helper --nocapture & \
         while [ ! -e \"$MARKER\" ]; do sleep 0.01; done; \
         exit 0",
    );
    spec.env.set = vec![
        (
            "TEST_BINARY".into(),
            std::env::current_exe().unwrap().into_os_string(),
        ),
        ("MARKER".into(), marker.clone().into_os_string()),
        (
            "TREADMILL_PROC_ESCAPE".into(),
            marker.clone().into_os_string(),
        ),
    ];
    spec.limits.drain_timeout = Duration::from_millis(300);

    let outcome = run(&spec, &Cancel::new()).unwrap();
    let escapee = KillOnDrop(text(&marker).trim().parse().unwrap());

    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert!(outcome.duration < LONG, "took {:?}", outcome.duration);
    // Nothing is left in the group itself.
    assert!(!outcome.leftover);
    // The escapee still holds the pipes, and the reports say so instead of
    // pretending that the streams ended.
    assert!(!outcome.stdout.closed);
    assert!(!outcome.stderr.closed);
    // This is the documented limit of process groups: the escapee lives on
    // until a cgroup-based sandbox (or, here, the test) ends it.
    assert!(is_running(escapee.0));
}

#[test]
fn a_program_that_cannot_be_started_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(dir.path(), "exit 0");
    spec.program = dir.path().join("no-such-program").into_os_string();

    let error = run(&spec, &Cancel::new()).unwrap_err();

    assert!(matches!(error, Error::Spawn { .. }), "{error}");
    assert!(error.to_string().contains("no-such-program"));
}

#[test]
fn a_capture_file_that_cannot_be_created_is_an_error_before_anything_runs() {
    let dir = tempfile::tempdir().unwrap();
    let witness = dir.path().join("witness");
    let mut spec = sh(dir.path(), "touch \"$WITNESS\"");
    spec.env.set = vec![("WITNESS".into(), witness.clone().into_os_string())];
    spec.capture.stderr = dir.path().join("missing-directory").join("stderr");

    let error = run(&spec, &Cancel::new()).unwrap_err();

    assert!(matches!(error, Error::Capture { .. }), "{error}");
    assert!(!witness.exists(), "the child ran although capture failed");
}

/// A variable that the test process has and a shell does not set by itself.
fn inherited_variable() -> (OsString, String) {
    ["CARGO_MANIFEST_DIR", "HOME", "USER", "LANG"]
        .into_iter()
        .find_map(|name| {
            let value = std::env::var(name).ok()?;
            (!value.is_empty()).then(|| (OsString::from(name), value))
        })
        .expect("the test environment has at least one of these variables")
}

#[test]
fn the_child_sees_only_the_environment_it_was_given() {
    let (name, value) = inherited_variable();
    let name_text = name.to_str().unwrap();
    let script = format!("printf '%s|%s' \"${{{name_text}-unset}}\" \"${{GREETING-unset}}\"");

    // Named nowhere: the child does not see it.
    let dir = tempfile::tempdir().unwrap();
    let outcome = run(&sh(dir.path(), &script), &Cancel::new()).unwrap();
    assert_eq!(text(&outcome.stdout.path), "unset|unset");

    // Inherited by name, plus one variable set outright.
    let mut spec = sh(dir.path(), &script);
    spec.env.inherit.push(name.clone());
    spec.env.set = vec![("GREETING".into(), "hello".into())];
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(text(&outcome.stdout.path), format!("{value}|hello"));

    // A set value wins over an inherited one.
    spec.env.set = vec![(name, "overridden".into())];
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(text(&outcome.stdout.path), "overridden|unset");
}

#[test]
fn the_child_runs_in_the_requested_directory() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut spec = sh(dir.path(), "pwd -P");
    spec.cwd = Some(work.path().to_owned());

    let outcome = run(&spec, &Cancel::new()).unwrap();

    assert_eq!(outcome.end, End::Exited { code: 0 });
    let reported = PathBuf::from(text(&outcome.stdout.path).trim_end());
    assert_eq!(reported, fs::canonicalize(work.path()).unwrap());
}

#[test]
fn standard_input_is_empty_so_a_child_cannot_wait_for_a_keyboard() {
    let (_dir, outcome) = run_sh("cat; echo after-cat");
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(text(&outcome.stdout.path), "after-cat\n");
}

#[test]
fn standard_input_can_come_from_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input");
    fs::write(&input, "first line\nsecond line\n").unwrap();

    let mut spec = sh(dir.path(), "cat; echo after-cat");
    spec.stdin = Stdin::File(input);
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(
        text(&outcome.stdout.path),
        "first line\nsecond line\nafter-cat\n"
    );

    // A child that never reads it is not held up by it.
    let mut spec = sh(dir.path(), "echo did-not-read");
    spec.stdin = Stdin::File(dir.path().join("input"));
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(text(&outcome.stdout.path), "did-not-read\n");

    // A file that is not there is an error before anything is started.
    let mut spec = sh(dir.path(), "echo never-runs");
    spec.stdin = Stdin::File(dir.path().join("missing"));
    let error = run(&spec, &Cancel::new()).unwrap_err();
    assert!(matches!(error, Error::Stdin { .. }), "{error}");
}

#[test]
fn standard_input_can_be_a_short_text_that_never_touches_a_file() {
    let dir = tempfile::tempdir().unwrap();

    let mut spec = sh(dir.path(), "cat; echo after-cat");
    spec.stdin = Stdin::Text(Input::new("header = \"X: 1\"\n"));
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(text(&outcome.stdout.path), "header = \"X: 1\"\nafter-cat\n");

    // The longest text there may be arrives whole.
    let longest = "x".repeat(MAX_INPUT_BYTES);
    let mut spec = sh(dir.path(), "wc -c");
    spec.stdin = Stdin::Text(Input::new(longest));
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(
        text(&outcome.stdout.path).trim(),
        MAX_INPUT_BYTES.to_string()
    );

    // A child that never reads it is not held up by it, and neither is the
    // supervisor.
    let mut spec = sh(dir.path(), "echo did-not-read");
    spec.stdin = Stdin::Text(Input::new("x".repeat(MAX_INPUT_BYTES)));
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(text(&outcome.stdout.path), "did-not-read\n");

    // One byte more is refused before anything is started.
    let mut spec = sh(dir.path(), "echo never-runs");
    spec.stdin = Stdin::Text(Input::new("x".repeat(MAX_INPUT_BYTES + 1)));
    let error = run(&spec, &Cancel::new()).unwrap_err();
    assert!(matches!(error, Error::InputTooLong { len } if len == MAX_INPUT_BYTES + 1));
}

#[test]
fn a_text_for_standard_input_does_not_show_when_it_is_printed() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = sh(dir.path(), "true");
    let word = ["not", "to", "be", "seen"].join("-");
    spec.stdin = Stdin::Text(Input::new(word.clone()));
    let printed = format!("{spec:?}");
    assert!(!printed.contains(&word), "{printed}");
    assert!(printed.contains("<14 bytes>"), "{printed}");
}

#[test]
fn capture_files_from_an_earlier_run_are_replaced() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("stdout"), "stale content that is longer").unwrap();

    let outcome = run(&sh(dir.path(), "echo fresh"), &Cancel::new()).unwrap();

    assert_eq!(text(&outcome.stdout.path), "fresh\n");
}

#[test]
fn many_children_can_be_supervised_at_once() {
    let outcomes: Vec<(usize, TempDir, Outcome)> = thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|index| {
                scope.spawn(move || {
                    let dir = tempfile::tempdir().unwrap();
                    let script = format!("echo child-{index}; sleep 0.2; exit {index}");
                    let outcome = run(&sh(dir.path(), &script), &Cancel::new()).unwrap();
                    (index, dir, outcome)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });

    for (index, _dir, outcome) in &outcomes {
        let code = i32::try_from(*index).unwrap();
        assert_eq!(outcome.end, End::Exited { code });
        assert_eq!(text(&outcome.stdout.path), format!("child-{index}\n"));
    }
}

#[test]
fn one_cancel_flag_ends_every_child_that_watches_it() {
    let cancel = Cancel::new();
    let dirs: Vec<TempDir> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let specs: Vec<Spec> = dirs
        .iter()
        .map(|dir| sh(dir.path(), "echo ready; sleep 600"))
        .collect();

    let ends: Vec<End> = thread::scope(|scope| {
        let handles: Vec<_> = specs
            .iter()
            .map(|spec| scope.spawn(|| run(spec, &cancel)))
            .collect();
        for spec in &specs {
            wait_for(&spec.capture.stdout, "ready");
        }
        cancel.cancel();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap().unwrap().end)
            .collect()
    });

    assert_eq!(ends, vec![End::Cancelled; 4]);
}

/// The program that sets up a confinement can end before the confinement
/// has. Here a helper in a session of its own stands in for the first
/// process of one: it is out of reach of the group's signals.
#[test]
fn a_run_is_over_only_when_the_first_process_of_its_confinement_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let word = dir.path().join("word");
    let last = dir.path().join("last");
    let mut spec = sh(
        dir.path(),
        &format!(
            "setsid sh -c 'echo \"{{ \\\"child-pid\\\": $$ }}\" > {word}.new; mv {word}.new {word}; \
             sleep 1; echo done > {last}' >/dev/null 2>&1 </dev/null & \
             while ! test -e {word}; do sleep 0.01; done; exit 3",
            word = word.display(),
            last = last.display(),
        ),
    );
    spec.confinement = Some(word.clone());
    let outcome = run(&spec, &Cancel::new()).unwrap();
    assert_eq!(outcome.end, End::Exited { code: 3 });
    assert_eq!(text(&last), "done\n");
    assert!(!word.exists());

    // Where nothing was said there is nothing to wait for, and what an
    // earlier run said does not count.
    fs::write(
        &word,
        format!("{{ \"child-pid\": {} }}", std::process::id()),
    )
    .unwrap();
    let mut spec = sh(dir.path(), "exit 0");
    spec.confinement = Some(word);
    assert!(run(&spec, &Cancel::new()).unwrap().end.success());
}
