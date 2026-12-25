//! The run lock: one engine process per state directory.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::atomic::create_private_dir;

const LOCK_FILE: &str = "lock";

/// An exclusive advisory lock on a state directory.
///
/// The lock is an operating system file lock (`flock` on Linux) on
/// `<state>/lock`. It is released when the value is dropped and also when the
/// process dies, however it dies, so a crashed engine never leaves a stale
/// lock behind and nobody has to judge whether a lock is "old enough" to
/// steal.
///
/// The file's content (the holder's process id) is only a hint for humans.
/// The file is never deleted: removing it while another process waits on it
/// would let two processes lock two different files of the same name.
#[derive(Debug)]
pub struct RunLock {
    // Held for its lock; dropped to release.
    _file: File,
    path: PathBuf,
}

impl RunLock {
    /// Tries to take the lock for `state_dir`, creating the directory if
    /// needed.
    ///
    /// Returns `Ok(None)` when another process holds it.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory or the lock file cannot be created
    /// or locking fails for a reason other than contention.
    pub fn try_acquire(state_dir: &Path) -> io::Result<Option<Self>> {
        create_private_dir(state_dir)?;
        let path = state_dir.join(LOCK_FILE);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        // Best effort: the lock is what matters, the note is for humans.
        let _ = file
            .set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| writeln!(file, "{}", std::process::id()));
        Ok(Some(Self { _file: file, path }))
    }

    /// Whether somebody holds the lock of `state_dir`. Creates and writes
    /// nothing; where there is no lock file, nobody holds it.
    ///
    /// The question takes a shared lock for an instant. Two that ask at
    /// the same time do not see each other, but an engine that starts in
    /// that instant finds the lock busy.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock file cannot be opened for reading or
    /// locking fails for a reason other than contention.
    pub fn is_held(state_dir: &Path) -> io::Result<bool> {
        let file = match File::open(state_dir.join(LOCK_FILE)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// The lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the process id noted in the lock file of `state_dir`, if any.
    ///
    /// Only a hint for messages such as "held by process 1234". The note can
    /// be stale; whether the lock is held is decided by
    /// [`try_acquire`](Self::try_acquire) alone.
    #[must_use]
    pub fn holder_hint(state_dir: &Path) -> Option<u32> {
        fs::read_to_string(state_dir.join(LOCK_FILE))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_until_the_first_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("campaign");

        let first = RunLock::try_acquire(&state).unwrap().expect("free lock");
        assert_eq!(first.path(), state.join("lock"));
        assert_eq!(RunLock::holder_hint(&state), Some(std::process::id()));

        // Locks belong to the open file, so a second open in the same process
        // contends just like another process would.
        assert!(RunLock::try_acquire(&state).unwrap().is_none());

        drop(first);
        let again = RunLock::try_acquire(&state).unwrap();
        assert!(again.is_some());
    }

    #[test]
    fn asking_whether_the_lock_is_held_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lock");
        assert!(!RunLock::is_held(dir.path()).unwrap());
        assert!(!file.exists());

        let held = RunLock::try_acquire(dir.path()).unwrap().expect("free");
        assert!(RunLock::is_held(dir.path()).unwrap());
        drop(held);
        fs::write(&file, "7\n").unwrap();
        assert!(!RunLock::is_held(dir.path()).unwrap());
        assert_eq!(RunLock::holder_hint(dir.path()), Some(7));
        // And the question does not keep it.
        assert!(RunLock::try_acquire(dir.path()).unwrap().is_some());
    }

    #[test]
    fn the_lock_file_survives_release() {
        let dir = tempfile::tempdir().unwrap();
        drop(RunLock::try_acquire(dir.path()).unwrap());
        assert!(dir.path().join("lock").exists());
    }

    #[test]
    fn no_hint_without_a_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(RunLock::holder_hint(dir.path()), None);
    }
}
