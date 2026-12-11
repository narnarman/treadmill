//! Pure domain model of the Treadmill engine.
//!
//! This crate has no I/O. It defines what can be recorded ([`Event`]), what
//! the record means ([`CampaignState`]), and what should happen next
//! ([`decide()`]). Time is always passed in, never read, so every decision can
//! be replayed and simulated.
//!
//! The loop the engine runs on top of this crate is:
//!
//! ```
//! use treadmill_core::{decide, Action, CampaignState, Event, Policy, Timestamp};
//!
//! let mut state = CampaignState::new();
//! let now = Timestamp::UNIX_EPOCH;
//! state.apply(now, &Event::CampaignCreated {
//!     name: "demo".into(),
//!     mission: "build a thing".into(),
//! })?;
//!
//! // Ask what to do, record it, do it, ask again.
//! let action = decide(&state, now, &Policy::default());
//! assert_eq!(action, Action::StartIteration { iter: 1 });
//! if let Some(event) = action.event() {
//!     state.apply(now, &event)?;
//! }
//! assert!(matches!(
//!     decide(&state, now, &Policy::default()),
//!     Action::StartPhase { iter: 1, .. }
//! ));
//! # Ok::<(), treadmill_core::TransitionError>(())
//! ```

mod decide;
mod event;
mod phase;
mod state;
mod time;

pub use decide::{Action, IdleReason, Policy, decide};
pub use event::{
    Disposition, Event, EventCodecError, FailureKind, HaltReason, IterationOutcome, PhaseOutcome,
};
pub use phase::Phase;
pub use state::{
    Breaker, CampaignInfo, CampaignState, CampaignStatus, IterationState, MAX_STEP_KEY_LEN,
    PhaseState, StepState, Totals, TransitionError, Wait,
};
pub use time::{ParseTimestampError, Timestamp, TimestampRangeError};
