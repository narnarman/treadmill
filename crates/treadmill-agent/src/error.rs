//! What can keep a call from being made.

use std::io;
use std::path::PathBuf;

/// A call could not be made.
///
/// This is about the engine's side of a call: the request, the files, the
/// start of the program. A program that started and then did badly is not
/// an error but an [`AgentOutcome`](crate::AgentOutcome).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AgentError {
    /// The request cannot be carried out as given.
    #[error("{0}")]
    InvalidRequest(String),
    /// The prompt is too long to be passed as an argument. The operating
    /// system limits the length of one argument; a prompt of any length can
    /// be passed on standard input or in a file.
    #[error(
        "the prompt is {len} bytes long, and at most {max} bytes fit in one argument; \
         use prompt_via = \"stdin\" or \"file\""
    )]
    PromptTooLong {
        /// Length of the prompt, in bytes.
        len: usize,
        /// The longest prompt that can be an argument.
        max: usize,
    },
    /// A file of the call could not be read or written.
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
    /// The program could not be started or supervised.
    #[error(transparent)]
    Supervise(#[from] treadmill_proc::Error),
}
