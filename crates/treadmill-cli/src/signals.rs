//! Turning termination signals into a request to stop.

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use treadmill_proc::Cancel;

use crate::error::CliError;

/// Makes `SIGINT`, `SIGTERM` and `SIGHUP` set a cancel flag instead of
/// killing this process.
///
/// A command that supervises child processes must not simply die when it is
/// interrupted: its children run in process groups of their own, so the
/// terminal's Ctrl-C does not reach them, and they would keep running with
/// nobody watching. With the flag, the supervisor ends them first (`SIGTERM`,
/// then `SIGKILL` after the grace period) and the command exits afterwards.
///
/// Only commands that run children call this. Every other command keeps the
/// default behaviour, where an interrupt ends it at once.
pub(crate) fn cancel_on_termination() -> Result<Cancel, CliError> {
    let cancel = Cancel::new();
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, cancel.flag())
            .map_err(CliError::io("cannot install a signal handler"))?;
    }
    Ok(cancel)
}
