//! What can go wrong at a forge.

use std::io;
use std::path::PathBuf;

use crate::ChangeId;

/// A forge operation did not do what was asked.
///
/// A merge that the forge declines for a reason the engine can act on (the
/// head moved, the base moved) is not an error: see
/// [`MergeResult`](crate::MergeResult).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ForgeError {
    /// A git command that the forge needs did not work.
    #[error(transparent)]
    Git(#[from] treadmill_git::Error),
    /// A file of the forge could not be read or written.
    #[error("{what} {}: {source}", path.display())]
    Io {
        /// What was being done, such as `cannot write`.
        what: &'static str,
        /// The file or directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// A record of the forge is there and cannot be understood. Nothing is
    /// guessed from it: a damaged record is not the same as no record.
    #[error("the record {} cannot be used: {reason}", path.display())]
    Corrupt {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
    /// A branch name or a comment marker cannot be used.
    #[error("{0:?} is not a usable name here")]
    InvalidName(String),
    /// A request that no forge could carry out.
    #[error("{0}")]
    InvalidRequest(String),
    /// The forge knows no such change.
    #[error("there is no change {0}")]
    NoSuchChange(ChangeId),
    /// The operation needs an open change, and this one is not.
    #[error("the change {id} is {state}, not open")]
    NotOpen {
        /// The change.
        id: ChangeId,
        /// `merged` or `closed`.
        state: &'static str,
    },
    /// The remote has no such branch.
    #[error("the remote has no branch {branch}")]
    NoSuchBranch {
        /// The branch.
        branch: String,
    },
    /// The head branch has no commit that the base lacks, so there is
    /// nothing to propose.
    #[error("the branch {head} has nothing that {base} lacks")]
    NothingToMerge {
        /// The head branch.
        head: String,
        /// The base branch.
        base: String,
    },
}

impl ForgeError {
    /// True when the operation was cut short because the engine is shutting
    /// down. Such an error says nothing about the forge; the operation is
    /// simply run again later.
    #[must_use]
    pub const fn is_interruption(&self) -> bool {
        match self {
            Self::Git(error) => error.is_interruption(),
            _ => false,
        }
    }
}
