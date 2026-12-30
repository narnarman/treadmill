//! Child process supervision for the Treadmill engine.
//!
//! The engine runs things it does not trust to stop: coding agents, test
//! suites, experiment scripts. This crate turns "run this command" into an
//! operation that always ends and always says how it ended.
//!
//! * A wall-clock limit ends a child that runs too long.
//! * An idle limit ends a child that has gone quiet.
//! * An output limit ends a child that will not stop talking, and capture
//!   files stay bounded even below that limit.
//! * A [`Cancel`] flag ends it on request.
//! * Ending means the whole process group: `SIGTERM`, then `SIGKILL`. When
//!   [`run`] returns, nothing the child started in its group is still
//!   running.
//!
//! The API is synchronous on purpose. A supervisor needs one precise order of
//! system calls (notice the exit, signal the group, only then collect the
//! child), and plain threads make that order easy to see and to test. Call
//! [`run`] from a thread per child to supervise several at once.
//!
//! # Example
//!
//! ```
//! use std::time::Duration;
//! use treadmill_proc::{Cancel, Capture, End, Env, Limits, Spec, Stdin, run};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let dir = tempfile::tempdir()?;
//! let spec = Spec {
//!     program: "/bin/sh".into(),
//!     args: vec!["-c".into(), "echo hello; sleep 600".into()],
//!     cwd: None,
//!     stdin: Stdin::Empty,
//!     env: Env::default(),
//!     limits: Limits {
//!         timeout: Duration::from_millis(300),
//!         idle_timeout: None,
//!         max_output_bytes: None,
//!         term_grace: Duration::from_secs(2),
//!         drain_timeout: Duration::from_secs(2),
//!     },
//!     capture: Capture {
//!         stdout: dir.path().join("stdout"),
//!         stderr: dir.path().join("stderr"),
//!         max_bytes: 64 * 1024,
//!     },
//!     confinement: None,
//! };
//!
//! let outcome = run(&spec, &Cancel::new())?;
//! assert_eq!(outcome.end, End::TimedOut);
//! assert_eq!(std::fs::read_to_string(&outcome.stdout.path)?, "hello\n");
//! # Ok(())
//! # }
//! ```

#[cfg(not(unix))]
compile_error!("treadmill-proc supervises Unix process groups and supports Unix only");

mod capture;
mod group;
pub mod net;
pub mod sandbox;
mod supervise;

pub use capture::StreamReport;
pub use sandbox::{
    Allow, Bounds, Bwrap, HELPER_INSIDE, HELPER_OUTSIDE, KEPT_FILES, Network, Sandbox,
    places_of_others,
};
pub use supervise::{
    BASE_ENVIRONMENT, Cancel, Capture, End, Env, Error, Input, Limits, MAX_INPUT_BYTES, Outcome,
    Spec, Stdin, run,
};
