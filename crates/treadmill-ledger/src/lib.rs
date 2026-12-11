//! The ledger of the Treadmill engine: a durable, tamper-evident, append-only
//! journal, plus the two file system primitives the engine builds on.
//!
//! The engine keeps no state of its own. Everything it knows is a fold over
//! the journal, so a process that dies at any point can be replaced by a new
//! one that reads the journal and carries on. That only works if the journal
//! keeps three promises, and this crate exists to keep them:
//!
//! * **Acknowledged means durable.** When [`Journal::append`] returns, the
//!   record survives a crash or power loss.
//! * **Damage is never silent.** Records form a SHA-256 hash chain. Any
//!   change to an acknowledged record, down to a single byte, is reported as
//!   [`Error::Corrupt`] with the file and offset. Nothing is repaired by
//!   guessing.
//! * **An interrupted append is not damage.** The one record whose append was
//!   cut short can leave a torn tail. It is recognized precisely, cut off on
//!   the next open, kept in a backup file, and reported.
//!
//! One kind of loss cannot be seen from the journal alone: a journal whose
//! end is simply gone is a valid, shorter journal. A caller that remembers
//! the last [`Head`] it saw and opens with [`Journal::open_anchored`] is told
//! about that too.
//!
//! The journal stores opaque `(kind, data)` pairs. What they mean is the
//! business of the caller; this crate depends on nothing engine-specific.
//!
//! # Example
//!
//! ```
//! use serde_json::json;
//! use treadmill_ledger::{Journal, Options, RunLock};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let state = tempfile::tempdir()?;
//! let _lock = RunLock::try_acquire(state.path())?.expect("nobody else is running");
//!
//! let dir = state.path().join("ledger");
//! let (mut journal, report) = Journal::open(&dir, Options::default(), |_| Ok(()))?;
//! assert_eq!(report.records, 0);
//!
//! journal.append("2026-12-10T16:04:35.000000Z", "example.started", &json!({"n": 1}))?;
//! journal.append("2026-12-10T16:04:36.000000Z", "example.finished", &json!({"n": 1}))?;
//! drop(journal);
//!
//! // A later process replays the same records in the same order.
//! let mut kinds = Vec::new();
//! let report = treadmill_ledger::scan(&dir, |record| {
//!     kinds.push(record.kind.clone());
//!     Ok(())
//! })?;
//! assert_eq!(kinds, ["example.started", "example.finished"]);
//! assert_eq!(report.head.map(|head| head.seq), Some(2));
//! # Ok(())
//! # }
//! ```

mod atomic;
mod error;
mod hash;
mod journal;
mod lock;
mod record;

pub use atomic::write_atomic;
pub use error::{BoxError, Error};
pub use hash::ChainHash;
pub use journal::{
    DEFAULT_SEGMENT_MAX_BYTES, Durability, Found, Head, Journal, OpenReport, Options, Repair,
    ScanReport, SegmentFile, TornTail, find_record, last_record_in, scan, scan_anchored,
    segment_file_name, segment_files, segment_first_seq, verify,
};
pub use lock::RunLock;
pub use record::{FORMAT_VERSION, MAX_KIND_BYTES, MAX_LINE_BYTES, Record};
