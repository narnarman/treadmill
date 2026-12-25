//! The acting half of the Treadmill engine.
//!
//! `treadmill-core` decides and never acts; this crate acts on what was
//! decided.
//!
//! * [`tick()`] is one waking of the engine: it asks the core what comes
//!   next, does it, records it, and asks again until the campaign has to
//!   rest.
//! * The four phase runners behind it take an iteration from a plan to a
//!   merged change, one recorded step at a time, so that an engine that is
//!   killed anywhere is picked up by the next one without doing anything
//!   twice ([`run`](crate::STEP_EFFECT_FAILPOINT) explains how).
//! * [`gates`] runs the commands that decide pass or fail.
//! * [`ports`] are the interfaces through which all of this touches the
//!   world, and [`world`] is the real world behind them: git, the system
//!   clock, child processes.

pub mod control;
mod error;
pub mod experiments;
mod floor;
pub mod gates;
pub mod mirror;
pub mod names;
mod outgoing;
mod phases;
pub mod ports;
pub mod prompts;
mod report;
mod run;
pub mod sandbox;
mod steering;
mod tick;
pub mod wire;
pub mod world;

pub use error::EngineError;
pub use phases::{MAX_MERGE_ROUNDS, holds_the_line};
pub use run::{
    DEFAULT_FORGE_LIMIT_WAIT, DEFAULT_RATE_LIMIT_WAIT, MAX_RATE_LIMIT_WAIT, MAX_STEP_FAILURES,
    STEP_EFFECT_FAILPOINT, UNAVAILABLE_WAIT,
};
pub use tick::{
    MAX_MISSION_BYTES, TickEnd, TickOptions, TickReport, World, read_configuration, tick,
};
