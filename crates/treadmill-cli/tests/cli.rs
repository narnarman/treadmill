//! End-to-end tests: the real binary, real files, real exit codes.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use treadmill_core::{Event, FailureKind, IterationOutcome, Phase, PhaseOutcome};
use treadmill_ledger::{Durability, Journal, Options, RunLock};

const OK: i32 = 0;
const USAGE: i32 = 2;
const LEDGER: i32 = 3;
const BUSY: i32 = 5;
const NOT_ALLOWED: i32 = 6;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// A campaign directory in a temporary place, and the binary pointed at it.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn ledger(&self) -> PathBuf {
        self.state().join("ledger")
    }

    fn snapshot(&self) -> PathBuf {
        self.ledger().join("state.json")
    }

    fn journal(&self) -> PathBuf {
        self.ledger().join("journal-00000000000000000001.jsonl")
    }

    /// Runs the binary with a clean environment and this state directory.
    fn run(&self, args: &[&str]) -> Run {
        let state = self.state();
        self.run_with(&[("TREADMILL_STATE_DIR", state.to_str().unwrap())], args)
    }

    fn run_with(&self, env: &[(&str, &str)], args: &[&str]) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_treadmill"))
            .env_clear()
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap();
        Run {
            code: output
                .status
                .code()
                .expect("the binary is not killed by a signal"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(run.code, OK, "{args:?} failed: {}", run.stderr);
        run
    }

    fn init(&self) {
        self.ok(&["init", "--campaign", "demo", "--mission", "build a thing"]);
    }

    fn status_json(&self) -> Value {
        serde_json::from_str(&self.ok(&["status", "--json"]).stdout).unwrap()
    }

    /// Every file under the state directory, with its content.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else {
                    found.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(&self.state(), &mut found);
        found
    }

    /// Appends events straight to the journal, as an engine would.
    fn append(&self, events: &[Event]) {
        let options = Options {
            durability: Durability::NoSync,
            ..Options::default()
        };
        let (mut journal, _) = Journal::open(&self.ledger(), options, |_| Ok(())).unwrap();
        for event in events {
            let (kind, data) = event.to_parts().unwrap();
            journal
                .append("2026-12-11T00:00:00.000000Z", kind, &data)
                .unwrap();
        }
    }
}

/// Byte offsets just after each line of `bytes`.
fn line_ends(bytes: &[u8]) -> Vec<usize> {
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .map(|(index, _)| index + 1)
        .collect()
}

#[test]
fn a_campaign_is_created_paused_resumed_and_verified() {
    let sandbox = Sandbox::new();
    let run = sandbox.ok(&[
        "init",
        "--campaign",
        "demo",
        "--mission",
        "  build a thing  ",
    ]);
    assert!(
        run.stdout.starts_with("created campaign demo in "),
        "{}",
        run.stdout
    );

    let status = sandbox.ok(&["status"]).stdout;
    for expected in [
        "campaign    demo\n",
        "mission     build a thing\n",
        "status      active\n",
        "engine      not running\n",
        "ledger      1 record in 1 segment, head 1:",
        "iteration   none open; the next is 1\n",
        "next        start iteration 1\n",
    ] {
        assert!(
            status.contains(expected),
            "missing {expected:?} in:\n{status}"
        );
    }

    assert_eq!(
        sandbox.ok(&["pause", "--reason", "maintenance"]).stdout,
        "paused: maintenance\n"
    );
    let status = sandbox.status_json();
    assert_eq!(status["state"]["status"]["state"], "paused");
    assert_eq!(status["state"]["status"]["reason"], "maintenance");
    assert_eq!(
        status["next"],
        json!({"action": "idle", "reason": "paused"})
    );
    assert_eq!(status["ledger"]["records"], 2);
    assert_eq!(status["engine"], "not_running");
    assert_eq!(status["warnings"], json!([]));

    // Asking twice is not an error and records nothing.
    assert!(
        sandbox
            .ok(&["pause"])
            .stdout
            .starts_with("already paused since ")
    );
    assert_eq!(
        sandbox.ok(&["resume"]).stdout,
        "resumed (was paused: maintenance)\n"
    );
    assert_eq!(sandbox.ok(&["resume"]).stdout, "already active\n");

    let verify = sandbox.ok(&["ledger", "verify"]);
    assert!(
        verify
            .stdout
            .starts_with("ok: 3 records in 1 segment, head 3:"),
        "{}",
        verify.stdout
    );
    assert_eq!(verify.stderr, "");
    let verify: Value =
        serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["records"], 3);
    assert_eq!(verify["anchored"], true);

    // The snapshot names the journal head.
    let snapshot: Value = serde_json::from_slice(&fs::read(sandbox.snapshot()).unwrap()).unwrap();
    assert_eq!(snapshot["ledger"], verify["head"]);
    assert_eq!(snapshot["state"]["status"]["state"], "active");
}

#[test]
fn a_campaign_is_created_only_once() {
    let sandbox = Sandbox::new();
    sandbox.init();
    let before = sandbox.files();
    let run = sandbox.run(&["init", "--campaign", "demo", "--mission", "something else"]);
    assert_eq!(run.code, NOT_ALLOWED);
    assert!(
        run.stderr.contains("already holds campaign \"demo\""),
        "{}",
        run.stderr
    );
    // Only the lock file's note may differ.
    let mut after = sandbox.files();
    after.remove(&sandbox.state().join("lock"));
    let mut before = before;
    before.remove(&sandbox.state().join("lock"));
    assert_eq!(after, before);
}

#[test]
fn commands_on_a_missing_campaign_create_nothing() {
    let sandbox = Sandbox::new();
    for args in [
        &["status"][..],
        &["pause"],
        &["resume"],
        &["ledger", "verify"],
        &["ledger", "accept-loss", "--confirm"],
    ] {
        let run = sandbox.run(args);
        assert_eq!(run.code, NOT_ALLOWED, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains("treadmill init"), "{}", run.stderr);
        assert!(
            !sandbox.state().exists(),
            "{args:?} created the state directory"
        );
    }
}

#[test]
fn wrong_usage_is_told_apart_from_failure() {
    let sandbox = Sandbox::new();
    // Neither a directory nor a name.
    assert_eq!(sandbox.run_with(&[], &["status"]).code, USAGE);
    // A name, but nowhere to derive a directory from.
    assert_eq!(
        sandbox
            .run_with(&[], &["--campaign", "demo", "status"])
            .code,
        USAGE
    );
    // A directory, but a new campaign needs a name.
    let run = sandbox.run(&["init", "--mission", "x"]);
    assert_eq!(run.code, USAGE);
    assert!(run.stderr.contains("--campaign"), "{}", run.stderr);

    for name in ["Demo", "-x", "a_b", "a/b"] {
        let run = sandbox.run(&["init", "--campaign", name, "--mission", "x"]);
        assert_eq!(run.code, USAGE, "{name}");
    }
    assert_eq!(
        sandbox
            .run(&["init", "--campaign", "demo", "--mission", "   "])
            .code,
        USAGE
    );
    assert_eq!(sandbox.run(&["no-such-command"]).code, USAGE);
    assert!(!sandbox.state().exists());

    sandbox.init();
    let run = sandbox.run(&["status", "--campaign", "other"]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr.contains("belongs to campaign \"demo\""),
        "{}",
        run.stderr
    );
    assert_eq!(sandbox.run(&["pause", "--reason", " "]).code, USAGE);
}

#[test]
fn the_state_directory_is_derived_from_the_campaign_name() {
    let sandbox = Sandbox::new();
    let base = sandbox.dir.path();
    let (xdg, home, systemd) = (base.join("xdg"), base.join("home"), base.join("lib"));
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    let init = ["init", "--campaign", "demo", "--mission", "x"];

    let run = sandbox.run_with(&[("HOME", &text(&home))], &init);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(
        home.join(".local/state/treadmill/demo/ledger/state.json")
            .is_file()
    );

    let env = [("HOME", text(&home)), ("XDG_STATE_HOME", text(&xdg))];
    let env: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    assert_eq!(sandbox.run_with(&env, &init).code, OK);
    assert!(xdg.join("treadmill/demo/ledger/state.json").is_file());

    let listed = format!("{}:{}", text(&systemd), text(&base.join("second")));
    let env = [
        ("HOME", text(&home)),
        ("XDG_STATE_HOME", text(&xdg)),
        ("STATE_DIRECTORY", listed),
    ];
    let env: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    assert_eq!(sandbox.run_with(&env, &init).code, OK);
    assert!(systemd.join("demo/ledger/state.json").is_file());

    // The name can come from the environment as well.
    let env = [
        ("HOME", text(&home)),
        ("TREADMILL_CAMPAIGN", "demo".to_owned()),
    ];
    let env: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let run = sandbox.run_with(&env, &["status"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(run.stdout.contains("campaign    demo\n"));
}

/// The milestone's promise: a crash at any byte of an append leaves a
/// campaign that still answers `status` and carries on with the next write.
#[test]
fn a_crash_at_any_byte_of_an_append_is_survived() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause"]);
    // What the disk looks like when the next append has not finished: the
    // snapshot still names record 2.
    let snapshot_at_2 = fs::read(sandbox.snapshot()).unwrap();
    sandbox.ok(&["resume"]);
    let full = fs::read(sandbox.journal()).unwrap();
    let ends = line_ends(&full);
    assert_eq!(ends.len(), 3);

    for cut in ends[1]..full.len() {
        fs::write(sandbox.journal(), &full[..cut]).unwrap();
        fs::write(sandbox.snapshot(), &snapshot_at_2).unwrap();
        for path in fs::read_dir(sandbox.ledger())
            .unwrap()
            .map(|entry| entry.unwrap().path())
        {
            if path.extension().is_some_and(|extension| extension == "bin") {
                fs::remove_file(path).unwrap();
            }
        }

        let before = sandbox.files();
        let status = sandbox.status_json();
        assert_eq!(status["state"]["status"]["state"], "paused", "cut at {cut}");
        assert_eq!(status["ledger"]["records"], 2, "cut at {cut}");
        assert_eq!(
            status["ledger"]["torn_tail_bytes"],
            cut - ends[1],
            "cut at {cut}"
        );
        assert_eq!(
            status["warnings"].as_array().unwrap().len(),
            usize::from(cut > ends[1])
        );
        let mut after = sandbox.files();
        after.remove(&sandbox.state().join("lock"));
        let mut before = before;
        before.remove(&sandbox.state().join("lock"));
        assert_eq!(after, before, "status changed a file (cut at {cut})");

        // Check the full write path at a sample of positions; every position
        // goes through the same code, covered byte by byte in the ledger's
        // own tests.
        if cut == ends[1] || cut == ends[1] + 1 || cut + 1 == full.len() || cut % 23 == 0 {
            let run = sandbox.ok(&["resume"]);
            assert_eq!(run.stdout, "resumed (was paused: operator request)\n");
            let torn = cut > ends[1];
            assert_eq!(
                run.stderr.contains("unfinished record"),
                torn,
                "{}",
                run.stderr
            );
            let verify: Value =
                serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
            assert_eq!(verify["records"], if torn { 4 } else { 3 }, "cut at {cut}");
            assert_eq!(verify["torn_tail_bytes"], 0);
            if torn {
                let backup = sandbox.ledger().join("torn-00000000000000000003.bin");
                assert_eq!(
                    fs::read(backup).unwrap(),
                    &full[ends[1]..cut],
                    "cut at {cut}"
                );
            }
        }
    }
}

/// Losing acknowledged records is a different thing: no crash does that.
/// Reading still works, writing refuses, and the way out is explicit.
#[test]
fn lost_records_are_reported_refused_and_can_be_accepted() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause"]);
    sandbox.ok(&["resume"]);
    let full = fs::read(sandbox.journal()).unwrap();
    let ends = line_ends(&full);

    // Lose the last record, cleanly or with debris, or only its newline.
    for cut in [ends[1], ends[1] + 40, full.len() - 1] {
        fs::write(sandbox.journal(), &full[..cut]).unwrap();
        let before = sandbox.files();

        let status = sandbox.ok(&["status"]);
        assert!(
            status.stdout.contains("status      paused"),
            "{}",
            status.stdout
        );
        assert!(
            status.stderr.contains("records were lost"),
            "{}",
            status.stderr
        );

        for args in [&["pause"][..], &["resume"], &["ledger", "verify"]] {
            let run = sandbox.run(args);
            assert_eq!(run.code, LEDGER, "{args:?} at cut {cut}: {}", run.stderr);
            assert!(
                run.stderr.contains("was acknowledged earlier"),
                "{}",
                run.stderr
            );
        }
        let run = sandbox.run(&["ledger", "accept-loss"]);
        assert_eq!(run.code, USAGE);
        assert!(run.stderr.contains("--confirm"), "{}", run.stderr);

        let mut after = sandbox.files();
        after.remove(&sandbox.state().join("lock"));
        let mut before = before;
        before.remove(&sandbox.state().join("lock"));
        assert_eq!(
            after, before,
            "a refused command changed a file (cut at {cut})"
        );
    }

    let run = sandbox.ok(&["ledger", "accept-loss", "--confirm"]);
    assert!(
        run.stdout.starts_with("accepted: record 3 is given up"),
        "{}",
        run.stdout
    );
    // The loss is on record, and everything works again.
    let journal = fs::read_to_string(sandbox.journal()).unwrap();
    assert!(journal.contains("\"kind\":\"ledger.rewound\""), "{journal}");
    assert_eq!(
        sandbox.ok(&["resume"]).stdout,
        "resumed (was paused: operator request)\n"
    );
    sandbox.ok(&["ledger", "verify"]);
    let run = sandbox.ok(&["ledger", "accept-loss", "--confirm"]);
    assert!(
        run.stdout.starts_with("nothing to accept"),
        "{}",
        run.stdout
    );

    // Even the whole journal can go missing without status claiming that
    // there never was a campaign.
    fs::write(sandbox.journal(), b"").unwrap();
    let run = sandbox.run(&["status"]);
    assert_eq!(run.code, LEDGER, "{}", run.stderr);
}

#[test]
fn a_damaged_journal_stops_every_command_and_is_left_alone() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause"]);
    let mut bytes = fs::read(sandbox.journal()).unwrap();
    bytes[120] ^= 0x01;
    fs::write(sandbox.journal(), &bytes).unwrap();
    let before = sandbox.files();

    for args in [
        &["status"][..],
        &["pause"],
        &["resume"],
        &["ledger", "verify"],
        &["ledger", "accept-loss"],
        &["ledger", "accept-loss", "--confirm"],
        &["init", "--campaign", "demo", "--mission", "x"],
    ] {
        let run = sandbox.run(args);
        assert_eq!(run.code, LEDGER, "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.contains("the journal is corrupt at"),
            "{}",
            run.stderr
        );
        assert!(
            run.stderr.contains("journal-00000000000000000001.jsonl:0"),
            "{}",
            run.stderr
        );
    }
    let mut after = sandbox.files();
    after.remove(&sandbox.state().join("lock"));
    let mut before = before;
    before.remove(&sandbox.state().join("lock"));
    assert_eq!(after, before);
}

#[test]
fn a_running_engine_blocks_writers_but_not_status() {
    let sandbox = Sandbox::new();
    sandbox.init();
    let lock = RunLock::try_acquire(&sandbox.state())
        .unwrap()
        .expect("free");

    for args in [
        &["pause"][..],
        &["resume"],
        &["ledger", "accept-loss", "--confirm"],
    ] {
        let run = sandbox.run(args);
        assert_eq!(run.code, BUSY, "{args:?}: {}", run.stderr);
        assert!(
            run.stderr
                .contains(&format!("(process {})", std::process::id())),
            "{}",
            run.stderr
        );
    }
    let status = sandbox.ok(&["status"]).stdout;
    assert!(
        status.contains(&format!(
            "engine      running (process {})\n",
            std::process::id()
        )),
        "{status}"
    );
    sandbox.ok(&["ledger", "verify"]);

    drop(lock);
    sandbox.ok(&["pause"]);
}

/// `status` answers the question the whole design turns on: after whatever
/// happened, what does the engine do next?
#[test]
fn status_names_the_next_step_of_an_interrupted_iteration() {
    let sandbox = Sandbox::new();
    sandbox.init();
    let plan = Phase::Plan;
    let build = Phase::Build;
    sandbox.append(&[
        Event::IterationStarted { iter: 1 },
        Event::PhaseStarted {
            iter: 1,
            phase: plan,
            attempt: 1,
        },
        Event::StepIntent {
            iter: 1,
            key: "plan.write".into(),
            detail: json!({}),
        },
        Event::StepDone {
            iter: 1,
            key: "plan.write".into(),
            result: json!({"commit": "abc"}),
        },
        Event::PhaseFinished {
            iter: 1,
            phase: plan,
            outcome: PhaseOutcome::Passed,
        },
        Event::PhaseStarted {
            iter: 1,
            phase: build,
            attempt: 1,
        },
        Event::StepIntent {
            iter: 1,
            key: "build.push".into(),
            detail: json!({}),
        },
        // The engine dies here: a start without an end.
    ]);

    let status = sandbox.ok(&["status"]).stdout;
    for expected in [
        "iteration   1, started 2026-12-11T00:00:00.000000Z\n",
        "  plan      passed after 1 attempt\n",
        "  build     running, attempt 1, since 2026-12-11T00:00:00.000000Z\n",
        "  experiment pending\n",
        "  feedback  pending\n",
        "  steps     1 done, 1 unconfirmed, 0 failed\n",
        "next        take over build of iteration 1 (attempt 2)\n",
    ] {
        assert!(
            status.contains(expected),
            "missing {expected:?} in:\n{status}"
        );
    }

    // Two more deaths in the same phase: the third attempt is the last.
    sandbox.append(&[
        Event::PhaseResumed {
            iter: 1,
            phase: build,
            attempt: 2,
            cause: "crash".into(),
        },
        Event::PhaseResumed {
            iter: 1,
            phase: build,
            attempt: 3,
            cause: "crash".into(),
        },
    ]);
    let status = sandbox.status_json();
    assert_eq!(
        status["next"],
        json!({"action": "fail_phase", "iter": 1, "phase": "build", "reason": "resume_limit"})
    );

    // Close the iteration as the engine would, three times over, and the
    // circuit breaker asks for a halt.
    let failed = PhaseOutcome::Failed {
        reason: FailureKind::ResumeLimit,
        detail: String::new(),
    };
    sandbox.append(&[
        Event::PhaseFinished {
            iter: 1,
            phase: build,
            outcome: failed,
        },
        Event::PhaseSkipped {
            iter: 1,
            phase: Phase::Experiment,
            reason: "build failed".into(),
        },
        Event::PhaseStarted {
            iter: 1,
            phase: Phase::Feedback,
            attempt: 1,
        },
        Event::PhaseFinished {
            iter: 1,
            phase: Phase::Feedback,
            outcome: PhaseOutcome::Passed,
        },
        Event::IterationFinished {
            iter: 1,
            outcome: IterationOutcome::Abandoned,
        },
    ]);
    for iter in 2..=3 {
        sandbox.append(&[
            Event::IterationStarted { iter },
            Event::PhaseStarted {
                iter,
                phase: plan,
                attempt: 1,
            },
            Event::PhaseFinished {
                iter,
                phase: plan,
                outcome: PhaseOutcome::Failed {
                    reason: FailureKind::GateFailed,
                    detail: "lint".into(),
                },
            },
            Event::PhaseSkipped {
                iter,
                phase: build,
                reason: "plan failed".into(),
            },
            Event::PhaseSkipped {
                iter,
                phase: Phase::Experiment,
                reason: "plan failed".into(),
            },
            Event::PhaseStarted {
                iter,
                phase: Phase::Feedback,
                attempt: 1,
            },
            Event::PhaseFinished {
                iter,
                phase: Phase::Feedback,
                outcome: PhaseOutcome::Passed,
            },
            Event::IterationFinished {
                iter,
                outcome: IterationOutcome::Abandoned,
            },
        ]);
    }
    let status = sandbox.ok(&["status"]).stdout;
    assert!(
        status
            .contains("finished    3 iterations: 0 merged, 0 rejected, 3 abandoned, 0 escalated\n"),
        "{status}"
    );
    assert!(
        status.contains("breaker     3 failed iterations in a row\n"),
        "{status}"
    );
    assert!(
        status.contains("next        halt (circuit breaker, after 3 failed iterations in a row)\n"),
        "{status}"
    );

    // Halted campaigns cannot be paused, only resumed, and come back on
    // probation.
    sandbox.append(&[Event::CampaignHalted {
        reason: treadmill_core::HaltReason::Breaker {
            consecutive_failures: 3,
        },
    }]);
    let run = sandbox.run(&["pause"]);
    assert_eq!(run.code, NOT_ALLOWED);
    assert!(
        run.stderr.contains("the campaign is halted"),
        "{}",
        run.stderr
    );
    let run = sandbox.ok(&["resume"]);
    assert!(
        run.stdout.contains("was halted: circuit breaker"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("on probation"), "{}", run.stdout);
    let status = sandbox.status_json();
    assert_eq!(
        status["state"]["breaker"],
        json!({"consecutive_failures": 0, "probation": true, "backoff_due": false})
    );
    assert_eq!(
        status["next"],
        json!({"action": "start_iteration", "iter": 4})
    );
}

#[test]
fn the_version_is_printed() {
    let sandbox = Sandbox::new();
    let run = sandbox.run_with(&[], &["--version"]);
    assert_eq!(run.code, OK);
    assert_eq!(
        run.stdout,
        format!("treadmill {}\n", env!("CARGO_PKG_VERSION"))
    );
}
