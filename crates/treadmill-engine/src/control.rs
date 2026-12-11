//! Requests to an engine that is busy.
//!
//! `treadmill pause` and `treadmill stop` change the campaign by writing to
//! its ledger, and only one process may do that at a time. When a tick is
//! running, they cannot. They leave a request in the state directory
//! instead, a small file that the running engine looks for before every
//! step:
//!
//! ```text
//! <state>/control/request.json   {"action": "stop", "reason": "...", "at": "..."}
//! ```
//!
//! The engine that finds it records the pause in the ledger and removes the
//! file. A request nobody was there to read is found by the next tick,
//! before it does anything else.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use treadmill_core::Timestamp;
use treadmill_ledger::write_atomic;

use crate::ports::{StopAction, StopRequest};

/// Where the request is, below the state directory.
pub const REQUEST_FILE: &str = "control/request.json";

/// Largest request file that is read, in bytes.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
struct RequestFile {
    action: String,
    reason: String,
    at: Timestamp,
}

/// The path of the request file of a campaign.
#[must_use]
pub fn request_path(state_dir: &Path) -> PathBuf {
    state_dir.join("control").join("request.json")
}

/// Leaves a request for the engine that holds the campaign. A request that
/// is already there is replaced.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
pub fn write_request(state_dir: &Path, request: &StopRequest, at: Timestamp) -> io::Result<()> {
    let path = request_path(state_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = RequestFile {
        action: match request.action {
            StopAction::Pause => "pause",
            StopAction::Stop => "stop",
        }
        .to_owned(),
        reason: request.reason.clone(),
        at,
    };
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write_atomic(&path, &bytes)
}

/// The request that waits for the engine, if any.
///
/// A file that is there and cannot be understood counts as a request to
/// pause: somebody wanted the engine to hold, and holding is the mistake
/// that costs least.
#[must_use]
pub fn read_request(state_dir: &Path) -> Option<StopRequest> {
    let path = request_path(state_dir);
    let unreadable = || StopRequest {
        action: StopAction::Pause,
        reason: format!("a request in {} that cannot be read", path.display()),
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(unreadable()),
    };
    if !meta.is_file() || meta.len() > MAX_REQUEST_BYTES {
        return Some(unreadable());
    }
    let Ok(bytes) = fs::read(&path) else {
        return Some(unreadable());
    };
    let Ok(file) = serde_json::from_slice::<RequestFile>(&bytes) else {
        return Some(unreadable());
    };
    let action = match file.action.as_str() {
        "stop" => StopAction::Stop,
        "pause" => StopAction::Pause,
        _ => return Some(unreadable()),
    };
    Some(StopRequest {
        action,
        reason: file.reason,
    })
}

/// Removes the request. Not an error when there is none.
///
/// # Errors
///
/// Returns an error when the file is there and cannot be removed.
pub fn clear_request(state_dir: &Path) -> io::Result<()> {
    match fs::remove_file(request_path(state_dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_read_back_as_written_and_gone_when_cleared() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_request(dir.path()), None);
        clear_request(dir.path()).unwrap();

        let request = StopRequest {
            action: StopAction::Stop,
            reason: "maintenance window".to_owned(),
        };
        write_request(dir.path(), &request, Timestamp::UNIX_EPOCH).unwrap();
        assert_eq!(read_request(dir.path()), Some(request));

        // The later request wins.
        let pause = StopRequest {
            action: StopAction::Pause,
            reason: "look at this first".to_owned(),
        };
        write_request(dir.path(), &pause, Timestamp::UNIX_EPOCH).unwrap();
        assert_eq!(read_request(dir.path()), Some(pause));

        clear_request(dir.path()).unwrap();
        assert_eq!(read_request(dir.path()), None);
    }

    #[test]
    fn a_request_that_cannot_be_understood_is_a_request_to_pause() {
        let dir = tempfile::tempdir().unwrap();
        let path = request_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for garbage in [
            &b"not json"[..],
            br#"{"action": "explode", "reason": "x", "at": "1970-01-01T00:00:00Z"}"#,
            b"",
        ] {
            fs::write(&path, garbage).unwrap();
            let request = read_request(dir.path()).unwrap();
            assert_eq!(request.action, StopAction::Pause);
            assert!(
                request.reason.contains("cannot be read"),
                "{}",
                request.reason
            );
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(
            read_request(dir.path()).map(|request| request.action),
            Some(StopAction::Pause)
        );
    }
}
