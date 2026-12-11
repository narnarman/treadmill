//! The acting half of the Treadmill engine.
//!
//! `treadmill-core` decides and never acts; this crate acts on what was
//! decided. It starts with the one action everything else is judged by:
//! running the gates ([`gates`]). The phase runner and the tick that drive a
//! whole iteration build on it.

pub mod gates;
