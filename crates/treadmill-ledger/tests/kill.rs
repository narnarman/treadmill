//! Crash test with a real process and a real `SIGKILL`.
//!
//! The test starts a copy of itself that appends to a journal as fast as it
//! can and reports every acknowledged append on its standard output. The
//! parent kills the child without warning, reopens the journal and checks
//! the durability contract: every record the child reported is there, at
//! most one unreported record follows, and the journal is usable again.
//! This is repeated many times on the same journal.
//!
//! What this does not prove: a killed process keeps its page cache, so the
//! test cannot tell whether `fdatasync` was called. It proves that a process
//! death at an arbitrary instant leaves a journal that reopens, and that the
//! run lock dies with its holder. Power loss needs a fault-injecting file
//! system and is planned as a separate test stage.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::json;
use treadmill_ledger::{Durability, Journal, Options, RunLock, verify};

const DIR_VARIABLE: &str = "TREADMILL_KILL_TEST_DIR";
const ROUNDS: usize = 16;

fn options() -> Options {
    Options {
        // Small segments so that kills also land around rotations.
        segment_max_bytes: 256 * 1024,
        durability: Durability::Sync,
    }
}

/// The child. Does nothing unless the parent test started it.
#[test]
#[ignore = "helper process of killed_writers_never_lose_acknowledged_records"]
fn child_appender() {
    let Some(state) = std::env::var_os(DIR_VARIABLE) else {
        return;
    };
    let state = Path::new(&state);
    let _lock = RunLock::try_acquire(state)
        .unwrap()
        .expect("the parent waits for the previous child before starting the next");
    let (mut journal, _) = Journal::open(&state.join("ledger"), options(), |_| Ok(())).unwrap();

    let mut stdout = std::io::stdout();
    loop {
        let next = journal.head().map_or(1, |head| head.seq + 1);
        // Records of very different sizes: large ones take several pages, so
        // a kill can land in the middle of a write.
        let padding = "x".repeat(((next * 7919) % 300_000) as usize);
        let record = journal
            .append(
                "2026-12-10T16:04:35.000000Z",
                "kill.test",
                &json!({ "n": next, "padding": padding }),
            )
            .unwrap();
        writeln!(stdout, "ack {}", record.seq).unwrap();
        stdout.flush().unwrap();
    }
}

#[test]
fn killed_writers_never_lose_acknowledged_records() {
    let state = tempfile::tempdir().unwrap();
    let ledger = state.path().join("ledger");
    let mut head_seq = 0_u64;
    let mut repairs = 0_u32;

    for round in 0..ROUNDS {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["child_appender", "--exact", "--ignored", "--nocapture"])
            .env(DIR_VARIABLE, state.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

        // Let the child get a different distance each round, then kill it
        // shortly after an acknowledgement arrives: it is then somewhere in
        // the next append. The delay varies so that kills are spread over
        // encoding, writing and syncing.
        let wanted = 1 + (round * 5) % 7;
        let delay = Duration::from_micros((round as u64 * 389) % 1500);
        let mut acked = Vec::new();
        let mut killed = false;
        let mut lock_was_held = false;
        for line in lines.by_ref() {
            let line = line.unwrap();
            let Some(seq) = line.strip_prefix("ack ") else {
                continue;
            };
            acked.push(seq.parse::<u64>().unwrap());
            if !killed && acked.len() >= wanted {
                // While the child lives, nobody else gets the lock.
                lock_was_held = RunLock::try_acquire(state.path()).unwrap().is_none();
                std::thread::sleep(delay);
                child.kill().unwrap();
                killed = true;
            }
        }
        let status = child.wait().unwrap();
        assert!(
            killed,
            "round {round}: the child stopped on its own: {status}"
        );
        assert!(
            lock_was_held,
            "round {round}: the lock was free while the child ran"
        );

        // The acknowledgements continue exactly where the journal stood.
        let expected: Vec<u64> = (head_seq + 1..=head_seq + acked.len() as u64).collect();
        assert_eq!(acked, expected, "round {round}");
        let last_ack = *acked.last().unwrap();

        // A dead process holds no lock.
        let lock = RunLock::try_acquire(state.path())
            .unwrap()
            .unwrap_or_else(|| panic!("round {round}: the dead child still holds the lock"));

        let mut replayed = 0_u64;
        let (mut journal, report) = Journal::open(&ledger, options(), |record| {
            replayed += 1;
            assert_eq!(record.data["n"], record.seq);
            Ok(())
        })
        .unwrap_or_else(|error| panic!("round {round}: the journal did not reopen: {error}"));
        let reopened = report.head.map_or(0, |head| head.seq);
        assert_eq!(replayed, reopened);
        assert!(
            reopened == last_ack || reopened == last_ack + 1,
            "round {round}: {last_ack} records were acknowledged, {reopened} survived"
        );
        repairs += u32::from(report.repaired.is_some());

        // The parent can write too; the next child continues after this.
        let own = journal
            .append(
                "2026-12-10T16:04:35.000000Z",
                "kill.test",
                &json!({ "n": reopened + 1 }),
            )
            .unwrap();
        head_seq = own.seq;
        drop(journal);
        drop(lock);
    }

    let report = verify(&ledger).unwrap();
    assert_eq!(report.head.map(|head| head.seq), Some(head_seq));
    assert!(report.torn_tail.is_none());
    assert!(
        report.segments > 1,
        "the test should cross segment boundaries"
    );
    // Not asserted, because it depends on timing; shown with --nocapture.
    println!("{ROUNDS} kills, {repairs} torn tails repaired, {head_seq} records");
}
