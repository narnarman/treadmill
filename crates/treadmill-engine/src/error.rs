//! Why a tick could not go on.

use treadmill_forge::ForgeError;

use crate::ports::{PortError, RecordError};

/// A tick ended without being able to say where the campaign stands.
///
/// Things that go wrong while a phase runs are not errors of this kind: the
/// engine writes them down, lets go of the phase and takes it up again
/// later. What is left for this type is what happens outside a phase, where
/// there is nothing to let go of, and a ledger that cannot be written, after
/// which the engine must not do anything at all.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The campaign has not been told which repository it works on.
    #[error(
        "the campaign is not attached to a repository; run `treadmill attach --repo <URL> \
         --base <BRANCH>`"
    )]
    NotAttached,
    /// The configuration in the repository cannot be used.
    #[error("the configuration cannot be used: {0}")]
    Config(String),
    /// An event could not be recorded.
    #[error(transparent)]
    Ledger(#[from] RecordError),
    /// The repository or the state directory failed between two phases.
    #[error("{0}")]
    Port(#[from] PortError),
    /// The forge failed between two phases.
    #[error(transparent)]
    Forge(#[from] ForgeError),
}
