//! The run lock and the processes its holder starts.
//!
//! The engine holds the run lock while it starts gates and agents. None of
//! them may end up holding it: a command that outlives the engine, for
//! instance one that moved to a session of its own, would keep every later
//! engine out of the campaign.
//!
//! An advisory lock belongs to the open file, and a child process gets a
//! copy of every open file of its parent. What keeps the lock out of the
//! child's hands is that the lock file is opened close-on-exec: the copy is
//! gone when the child starts its program. This test pins that down.
//!
//! It is alone in this file on purpose. Between fork and exec a child does
//! hold the copy, so in a test binary where several threads start processes,
//! a lock that one thread has just dropped can stay held for an instant
//! longer. Here nothing else forks.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::process::{Command, Stdio};

use treadmill_ledger::RunLock;

#[test]
fn a_child_started_under_the_lock_does_not_keep_it() {
    let state = tempfile::tempdir().unwrap();
    let lock = RunLock::try_acquire(state.path()).unwrap().expect("free");

    // `spawn` returns once the child has started its program.
    let mut child = Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    drop(lock);

    let free = RunLock::try_acquire(state.path()).unwrap().is_some();
    let still_running = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(still_running, "the child ended before the lock was probed");
    assert!(free, "the child kept the run lock of its parent");
}
