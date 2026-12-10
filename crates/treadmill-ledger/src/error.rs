//! Errors of the ledger.

use std::io;
use std::path::PathBuf;

/// An error from a replay visitor.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Anything that can go wrong while reading or writing the journal.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A file system operation failed.
    #[error("{context}: {source}")]
    Io {
        /// What the ledger was doing.
        context: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The journal holds bytes that are neither valid records nor a torn tail.
    ///
    /// Nothing is repaired automatically. A human has to decide whether to
    /// restore the journal from a mirror or to give up everything after the
    /// damaged position.
    #[error("the journal is corrupt at {}:{offset}: {reason}", path.display())]
    Corrupt {
        /// The damaged segment.
        path: PathBuf,
        /// Byte offset of the first problem.
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// A record is intact but written in a format this build does not know.
    #[error(
        "the record at {}:{offset} uses format version {version}, which this build cannot read",
        path.display()
    )]
    UnsupportedVersion {
        /// The segment holding the record.
        path: PathBuf,
        /// Byte offset of the record.
        offset: u64,
        /// The version found.
        version: u32,
    },
    /// The journal is intact but ends before a record that is known to have
    /// been acknowledged. Records were lost after they were made durable:
    /// the file was truncated, or an older copy was restored.
    #[error("the journal ends at record {found}, but record {known} was acknowledged earlier")]
    Regressed {
        /// Sequence number of the known record.
        known: u64,
        /// Sequence number the journal ends at; 0 for an empty journal.
        found: u64,
    },
    /// The journal is intact but holds a different record at the position of
    /// a record that is known to have been acknowledged. This is another
    /// history, not a continuation of the known one.
    #[error("record {seq} is not the record that was acknowledged earlier")]
    Diverged {
        /// Sequence number of the known record.
        seq: u64,
    },
    /// The visitor rejected a record during replay.
    #[error("replay stopped at record {seq}: {source}")]
    Replay {
        /// Sequence number of the rejected record.
        seq: u64,
        /// The visitor's error.
        #[source]
        source: BoxError,
    },
    /// The kind is empty, too long, or has characters outside `[a-z0-9.-]`.
    #[error("invalid record kind {kind:?}")]
    InvalidKind {
        /// The offending kind.
        kind: String,
    },
    /// The data is not a JSON object.
    #[error("record data must be a JSON object")]
    InvalidData,
    /// The timestamp is empty or contains control characters.
    #[error("invalid record timestamp {ts:?}")]
    InvalidTimestamp {
        /// The offending timestamp.
        ts: String,
    },
    /// The encoded record exceeds the line limit.
    #[error("a record of {bytes} bytes exceeds the limit of {limit} bytes")]
    RecordTooLarge {
        /// Size of the encoded line.
        bytes: usize,
        /// The limit.
        limit: usize,
    },
    /// An earlier append failed part-way. The journal must be reopened so the
    /// tail can be checked and repaired.
    #[error("an earlier append failed; reopen the journal before writing again")]
    Poisoned,
    /// The record could not be serialized.
    #[error("cannot encode the record: {0}")]
    Encode(#[source] serde_json::Error),
}

impl Error {
    pub(crate) fn io(context: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let context = context.into();
        move |source| Self::Io { context, source }
    }
}
