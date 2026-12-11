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

mod backoff;
mod budget;
mod config;
mod decide;
mod event;
mod fingerprint;
mod normalize;
mod phase;
mod progress;
mod state;
mod time;
mod verdict;

pub use backoff::Backoff;
pub use budget::{
    BudgetPolicy, BudgetState, DAILY_WINDOW, Dimension, Exhausted, Limits, Scope, Usage,
    WindowEntry,
};
pub use config::{
    AGENT_PHASES, CONFIG_VERSION, CampaignConfig, Config, ConfigError, ExecutorConfig, GateConfig,
    LAST_MESSAGE_FILE_PLACEHOLDER, MAX_GATE_RETRIES, MAX_LIMIT_PATTERN_LEN, MAX_LIMIT_PATTERNS,
    MAX_NAME_LEN, PROMPT_FILE_PLACEHOLDER, PhaseExecutors, Problem, PromptVia, SandboxConfig,
    SandboxKind, Stage, UsageParser, is_valid_campaign_name, is_valid_gate_name, parse_duration,
    parse_size, preset_names, preset_text,
};
pub use decide::{Action, IdleReason, Policy, decide};
pub use event::{
    Disposition, Event, EventCodecError, FailureKind, HaltReason, IterationOutcome, PhaseOutcome,
    WAIT_BACKOFF, WAIT_DAILY_BUDGET,
};
pub use fingerprint::{Fingerprint, ParseFingerprintError};
pub use normalize::{normalize_output, strip_control_sequences};
pub use phase::Phase;
pub use progress::{
    Attempt, FailedGate, NoProgressPolicy, Stall, Tracker, detect_stall, failure_fingerprint,
};
pub use state::{
    Breaker, CampaignInfo, CampaignState, CampaignStatus, IterationState, MAX_STEP_KEY_LEN,
    PhaseState, StepState, Totals, TransitionError, Wait,
};
pub use time::{ParseTimestampError, Timestamp, TimestampRangeError};
pub use verdict::{GateOutcome, GateStatus, Verdict, gate_verdict};
