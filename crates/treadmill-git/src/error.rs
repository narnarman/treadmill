//! What can go wrong with a git operation.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::name::Oid;
use crate::run::Version;

/// A git operation did not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The git program could not be run at all.
    #[error("cannot run `{command}`: {source}")]
    Run {
        /// The command line.
        command: String,
        /// Why.
        #[source]
        source: treadmill_proc::Error,
    },
    /// The directory for output files could not be created.
    #[error("cannot create the scratch directory {}: {source}", path.display())]
    Scratch {
        /// The directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// A file that an operation needs could not be written, read or removed.
    #[error("{what} {}: {source}", path.display())]
    Io {
        /// What was being done, such as `cannot write the commit message to`.
        what: &'static str,
        /// The file or directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// Git ran and reported failure.
    #[error("`{command}` failed with exit code {code}{}", detail(stderr))]
    Failed {
        /// The command line.
        command: String,
        /// The exit code.
        code: i32,
        /// The end of what git wrote to standard error.
        stderr: String,
    },
    /// Git ran longer than allowed and was stopped.
    #[error("`{command}` did not finish within {after:?} and was stopped")]
    TimedOut {
        /// The command line.
        command: String,
        /// The time limit.
        after: Duration,
    },
    /// The engine is shutting down; the command was stopped.
    #[error("`{command}` was cancelled")]
    Cancelled {
        /// The command line.
        command: String,
    },
    /// Git ended in a way that is neither success nor an ordinary failure,
    /// for instance by a signal.
    #[error("`{command}` ended abnormally ({end}){}", detail(stderr))]
    Abnormal {
        /// The command line.
        command: String,
        /// How it ended, as named by the supervisor.
        end: &'static str,
        /// The end of what git wrote to standard error.
        stderr: String,
    },
    /// Git answered with something this crate cannot read.
    #[error("`{command}` gave an answer that was not understood: {what}")]
    Unexpected {
        /// The command line.
        command: String,
        /// What was wrong with the answer.
        what: String,
    },
    /// A branch name that cannot be used safely.
    #[error("{0:?} is not a usable branch name")]
    InvalidBranch(String),
    /// A remote name that cannot be used safely.
    #[error("{0:?} is not a usable name for a remote")]
    InvalidRemote(String),
    /// The directory holds something other than a repository of its own.
    #[error("{} is not a repository of its own; it is not empty and git does not see a bare repository there", path.display())]
    NotARepository {
        /// The directory.
        path: PathBuf,
    },
    /// The local branch does not exist.
    #[error("there is no local branch {branch:?}")]
    NoSuchBranch {
        /// The branch.
        branch: String,
    },
    /// The working tree has changes that are not committed.
    #[error("{} has uncommitted changes", path.display())]
    DirtyWorktree {
        /// The working tree.
        path: PathBuf,
    },
    /// A squash was asked for a head that does not contain its base.
    #[error(
        "the commit {head} does not contain {base}; bring the branch up to date with its base first"
    )]
    NotDescendant {
        /// The base commit.
        base: Oid,
        /// The head commit.
        head: Oid,
    },
    /// A branch outside the engine's own prefix was to be created or
    /// deleted.
    #[error(
        "the branch {branch:?} is not under {prefix:?}; the engine creates and deletes only its own branches"
    )]
    NotOwned {
        /// The branch.
        branch: String,
        /// The prefix of the branches the engine owns.
        prefix: String,
    },
    /// The directory is in use by something that is not the expected working
    /// tree.
    #[error("{} is {found}, not a working tree of the branch {branch:?}", path.display())]
    WorktreeMismatch {
        /// The directory.
        path: PathBuf,
        /// The branch that was expected there.
        branch: String,
        /// What is there instead.
        found: String,
    },
    /// A directory that was to be removed as a working tree holds files and
    /// has nothing to do with the repository. It is left alone.
    #[error("{} holds files and is not a working tree of this repository; it was left alone", path.display())]
    NotAWorktree {
        /// The directory.
        path: PathBuf,
    },
    /// A push was refused because the remote branch has commits that the
    /// local one does not have.
    #[error("the remote branch {branch:?} has moved; pushing would discard its commits")]
    NonFastForward {
        /// The branch.
        branch: String,
    },
    /// The installed git is older than this crate supports.
    #[error("git {found} is too old; version {needed} or newer is needed")]
    TooOld {
        /// The installed release.
        found: Version,
        /// The oldest supported release.
        needed: Version,
    },
}

fn detail(stderr: &str) -> String {
    if stderr.trim().is_empty() {
        String::new()
    } else {
        format!(":\n{}", stderr.trim_end())
    }
}

impl Error {
    /// True when trying again later may work without anything being
    /// changed: the command was cut short by a time limit or a shutdown.
    #[must_use]
    pub const fn is_interruption(&self) -> bool {
        matches!(self, Self::TimedOut { .. } | Self::Cancelled { .. })
    }
}
