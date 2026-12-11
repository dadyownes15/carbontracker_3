//! The tracker's core: sans-IO. Commands, queries, reads and time go in
//! through `handle_*`; what to do comes out of [TrackerState::poll_effect],
//! and when to wake it out of [TrackerState::poll_timeout]. It never waits,
//! never reads a clock and holds no channel.

mod ledgers;
mod samplers;
mod spans;
mod timelines;
mod tracker_state;

#[cfg(test)]
mod model;
#[cfg(test)]
mod tests;

pub(crate) use samplers::{ReadOutcome, ReadResult, Role, SamplerConfig};
pub(crate) use tracker_state::{Query, QueryAnswer, QueryId, TrackerEffect, TrackerState};
