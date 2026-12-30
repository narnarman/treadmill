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

mod backlog;
mod backoff;
mod budget;
mod config;
mod decide;
mod event;
mod files;
mod fingerprint;
mod headway;
mod lessons;
mod merge;
mod metrics;
mod normalize;
mod phase;
mod plan;
mod progress;
mod secrets;
mod select;
mod state;
mod substance;
mod surface;
mod time;
mod verdict;

pub use backlog::{
    BacklogError, BacklogItem, DEFAULT_PRIORITY, FENCE, ItemSource, ItemStatus, MAX_ITEM_BYTES,
    is_item_file, set_source, set_status,
};
pub use backoff::Backoff;
pub use budget::{
    BudgetPolicy, BudgetState, DAILY_WINDOW, Dimension, Exhausted, Limits, Scope, Usage,
    WindowEntry,
};
pub use config::{
    AGENT_PHASES, ApiConfig, CONFIG_VERSION, CampaignConfig, Config, ConfigError,
    DEFAULT_AGENT_ATTEMPTS, DEFAULT_API_IDLE_TIMEOUT, DEFAULT_API_MAX_TOKENS,
    DEFAULT_API_MAX_TURNS, DEFAULT_API_RUN_TIMEOUT, DEFAULT_FORGE_TOKEN_ENV,
    DEFAULT_GITHUB_API_URL, DEFAULT_MIRROR_BRANCH, ENGINE_BRANCH_PREFIX, ExecutorConfig,
    ExecutorSandbox, ForgeConfig, ForgeKind, GateConfig, GithubConfig, Instructions,
    LAST_MESSAGE_FILE_PLACEHOLDER, LedgerConfig, MAX_GATE_RETRIES, MAX_LIMIT_PATTERN_LEN,
    MAX_LIMIT_PATTERNS, MAX_NAME_LEN, MAX_PROTECTED_PATTERNS, MAX_RUN_ALLOW, Measurements,
    PROMPT_FILE_PLACEHOLDER, PhaseExecutors, Problem, PromptVia, SandboxConfig, SandboxKind,
    SandboxNetwork, Stage, UsageParser, is_loopback_http, is_valid_campaign_name,
    is_valid_gate_name, is_valid_mirror_branch, parse_duration, parse_size, preset_names,
    preset_text,
};
pub use decide::{Action, IdleReason, Policy, decide, decide_all, decide_each, rest};
pub use event::{
    Disposition, Event, EventCodecError, FailureKind, HaltReason, IterationOutcome, PhaseOutcome,
    WAIT_BACKOFF, WAIT_CHECKS, WAIT_DAILY_BUDGET, WAIT_ERROR, WAIT_RATE_LIMIT, WAIT_REVERT,
    WAIT_REVIEW, WAIT_STOP, waits_for_a_person,
};
pub use files::{
    EXECUTABLE_RULE, FileSeen, LARGE_BINARY_RULE, SYMLINK_RULE, TOO_LARGE_RULE, is_binary,
    is_executable, leaves_the_repository, refused_file,
};
pub use fingerprint::{Fingerprint, ParseFingerprintError};
pub use headway::{DEFAULT_STALL_AFTER, Headway, Mark, STANDING_FIELD, Standing};
pub use lessons::{DEFAULT_LEARNINGS_MAX_BYTES, Lessons, MAX_LEARNINGS_MAX_BYTES};
pub use merge::{
    ChangedPath, Concern, DEFAULT_DEPENDENCY_PATHS, DEFAULT_MAX_BINARY_BYTES,
    DEFAULT_PROTECTED_PATHS, DependencyPolicy, MAX_LISTED_PATHS, MAX_PATTERN_LEN, MergeConfig,
    MergeDecision, MergeInput, MergeMode, PathChange, ProtectedHit, evaluate, looks_like_test,
    pattern_matches, pattern_problem,
};
pub use metrics::{
    Aggregate, Direction, ExperimentConfig, MAX_EXPERIMENTS, MAX_METRIC_KEY_LEN, MAX_METRICS,
    MAX_METRICS_FILE_BYTES, MAX_METRICS_FILE_ENTRIES, MAX_TRIALS, Measured, MetricConfig,
    MetricProblem, RESERVED_EXPERIMENT_NAMES, Trials, is_valid_metric_key, judge_metric,
    measurement_fingerprint, parse_metrics_file, show as show_number, summarize,
};
pub use normalize::{normalize_output, strip_control_sequences};
pub use phase::Phase;
pub use plan::{
    Check, Criterion, MAX_CRITERIA, MAX_CRITERION_BYTES, MAX_ITEM_ID_LEN, MAX_PLAN_BYTES,
    MAX_RATIONALE_BYTES, MAX_SCOPE_PATHS, MAX_TITLE_CHARS, Plan, Risk, WorkKind, is_valid_item_id,
    relative_path_problem,
};
pub use progress::{
    Attempt, FailedGate, NoProgressPolicy, Stall, Tracker, detect_stall, failure_fingerprint,
};
pub use secrets::{
    KNOWN_SECRET_RULE, MASKED_LINE, MASKED_REST, MAX_FINDINGS, MIN_KNOWN_SECRET_LEN,
    REMOVED_SECRET, SecretFinding, address_holds_credential, mask_secrets, new_secrets,
    scan_secrets, scrub_secrets,
};
pub use select::{
    Candidates, DEFAULT_ITEM_MAX_ATTEMPTS, DEFAULT_KIND_MAX_STREAK, DEFAULT_STREAK_KINDS,
    SelectionPolicy, SetAside, Taken,
};
pub use state::{
    Breaker, CLOSE_STEP, CampaignInfo, CampaignState, CampaignStatus, IterationState, KindStreak,
    MAX_FAILED_ITEMS, MAX_STEP_KEY_LEN, MERGE_STEP_PREFIX, PLAN_ACCEPT_STEP, PhaseState,
    STATE_VERSION, Source, StepState, Totals, TransitionError, Wait, WorkHistory,
};
pub use substance::{Hollow, refuse_duplicate, same_but_for_blanks, same_title};
pub use surface::{
    Capability, Cell, Coverage, MAX_SCENARIOS, SURFACE, SURFACE_FILE, SURFACE_PASSING, Surface,
};
pub use time::{ParseTimestampError, Timestamp, TimestampRangeError};
pub use verdict::{GateOutcome, GateStatus, Verdict, gate_verdict};
