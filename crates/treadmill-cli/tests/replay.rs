//! How long a long campaign's journal takes to open.
//!
//! The measurement is not run with the other tests: it writes a journal of
//! two hundred thousand records, which is what a thousand iterations leave
//! behind, and it measures time, which an unoptimised build on a busy
//! machine says little about. Run it by hand, optimised:
//!
//! ```text
//! cargo test --release -p treadmill-cli --test replay -- --ignored --nocapture
//! ```
//!
//! The small test beside it runs always, and keeps the journal the
//! measurement writes one the commands accept.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use treadmill_core::{Disposition, Event, IterationOutcome, Phase, PhaseOutcome, Timestamp, Usage};
use treadmill_ledger::{Durability, Journal, Options};

/// Steps of each phase.
const STEPS_PER_PHASE: u64 = 16;

/// Records one iteration leaves behind in [`write_campaign`]: its start;
/// for each of the four phases a start, three records for each step and a
/// finish; the change and the finish.
const RECORDS_PER_ITERATION: u64 = 1 + 4 * (1 + 3 * STEPS_PER_PHASE + 1) + 2;

const PHASES: [Phase; 4] = [
    Phase::Plan,
    Phase::Build,
    Phase::Experiment,
    Phase::Feedback,
];

/// Writes the journal of a campaign that merged `iterations` iterations,
/// without syncing: the records are what matter here, not their safety.
fn write_campaign(state: &Path, iterations: u64) -> u64 {
    let ledger = state.join("ledger");
    std::fs::create_dir_all(&ledger).unwrap();
    let options = Options {
        durability: Durability::NoSync,
        ..Options::default()
    };
    let (mut journal, _) = Journal::open(&ledger, options, |_| Ok(())).unwrap();
    let mut written = 0;
    let mut micros = 1_700_000_000_000_000_i64;
    let mut put = |event: Event| {
        micros += 250_000;
        let at = Timestamp::from_micros(micros).unwrap();
        let (kind, data) = event.to_parts().unwrap();
        journal.append(&at.to_rfc3339(), kind, &data).unwrap();
        written += 1;
    };
    // About what a step's result is in a real journal: a few names, a
    // commit, a sentence.
    let result = |iter: u64, step: u64| -> Value {
        json!({
            "commit": format!("{:040x}", iter * 1_000 + step),
            "branch": format!("treadmill/i{iter:06}"),
            "summary": "The gates passed and the working tree is clean; nothing was left over.",
            "files": ["src/lib.rs", "src/parser.rs", "tests/parser.rs"],
        })
    };

    put(Event::CampaignCreated {
        name: "demo".into(),
        mission: "Keep adding small pieces of work.".into(),
    });
    for iter in 1..=iterations {
        put(Event::IterationStarted { iter });
        for phase in PHASES {
            put(Event::PhaseStarted {
                iter,
                phase,
                attempt: 1,
            });
            for step in 0..STEPS_PER_PHASE {
                let key = format!("{phase}.step{step}");
                put(Event::StepIntent {
                    iter,
                    key: key.clone(),
                    detail: json!({"head": format!("treadmill/i{iter:06}")}),
                });
                put(Event::StepDone {
                    iter,
                    key: key.clone(),
                    result: result(iter, step),
                });
                put(Event::BudgetCharged {
                    iter: Some(iter),
                    phase: Some(phase),
                    usage: Usage {
                        wall_clock_ms: 1_500,
                        tokens_in: 900,
                        tokens_out: 120,
                        cost_micros: 4_000,
                        agent_runs: 1,
                        ..Usage::ZERO
                    },
                    estimated: false,
                    source: key,
                });
            }
            if phase == Phase::Feedback {
                // The change is disposed of while its phase still runs.
                put(Event::ChangeDisposed {
                    iter,
                    disposition: Disposition::Merged,
                });
            }
            put(Event::PhaseFinished {
                iter,
                phase,
                outcome: PhaseOutcome::Passed,
            });
        }
        put(Event::IterationFinished {
            iter,
            outcome: IterationOutcome::Merged,
        });
    }
    written
}

fn treadmill(state: &Path, args: &[&str]) -> (Duration, String) {
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_treadmill"))
        .args(args)
        .arg("--state-dir")
        .arg(state)
        .env_remove("TREADMILL_WEBHOOK_URL")
        .output()
        .unwrap();
    let took = started.elapsed();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (took, String::from_utf8(output.stdout).unwrap())
}

fn merged(state: &Path) -> u64 {
    let (_, status) = treadmill(state, &["status", "--json"]);
    let status: Value = serde_json::from_str(&status).unwrap();
    status["state"]["totals"]["merged"].as_u64().unwrap()
}

#[test]
fn the_journal_the_measurement_writes_is_one_the_commands_accept() {
    let dir = tempfile::tempdir().unwrap();
    let written = write_campaign(dir.path(), 3);
    assert_eq!(written, 1 + 3 * RECORDS_PER_ITERATION);
    assert_eq!(merged(dir.path()), 3);
    treadmill(dir.path(), &["ledger", "verify"]);
    // Opened for writing as well: the lock, the replay, a record, the
    // snapshot.
    treadmill(dir.path(), &["pause"]);
    treadmill(dir.path(), &["resume"]);
    let (_, report) = treadmill(dir.path(), &["report", "--json"]);
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["finished"], 3);
    assert_eq!(report["spent"]["agent_runs"], 3 * 4 * STEPS_PER_PHASE);
}

#[test]
#[ignore = "a measurement: run it by hand, optimised (see the top of this file)"]
fn a_journal_of_two_hundred_thousand_records_opens_within_a_second() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let written = write_campaign(dir.path(), 1_000);
    let bytes: u64 = std::fs::read_dir(dir.path().join("ledger"))
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    println!(
        "wrote {written} records, {} MiB, in {:.1?}",
        bytes / (1024 * 1024),
        started.elapsed()
    );
    assert!(written >= 200_000);

    // Opening for writing is what every tick does first: the lock, the
    // journal, and here one record and its snapshot. The first opening
    // finds no snapshot and replays every record. Those after it go on
    // from the state the snapshot keeps.
    let (whole, _) = treadmill(dir.path(), &["pause"]);
    println!("the first opening, which replays everything: {whole:.0?}");
    let mut slowest_open = Duration::ZERO;
    for round in 1..=3 {
        let (resume, _) = treadmill(dir.path(), &["resume"]);
        let (pause, _) = treadmill(dir.path(), &["pause"]);
        let (status, _) = treadmill(dir.path(), &["status"]);
        let (history, _) = treadmill(dir.path(), &["history"]);
        let (report, _) = treadmill(dir.path(), &["report"]);
        let (verify, _) = treadmill(dir.path(), &["ledger", "verify"]);
        println!(
            "round {round}: resume {resume:.0?}, pause {pause:.0?}; reading everything: status \
             {status:.0?}, history {history:.0?}, report {report:.0?}, ledger verify {verify:.0?}"
        );
        slowest_open = slowest_open.max(pause).max(resume);
    }
    assert_eq!(merged(dir.path()), 1_000);
    assert!(
        slowest_open < Duration::from_secs(1),
        "opening took {slowest_open:.0?}"
    );
}
