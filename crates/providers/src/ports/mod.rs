//! The contract between the chains and the candidates: a probe yields an
//! [Outcome], sources and the engine's `Provider` service that reads them.

pub(crate) mod estimator;
mod outcome;

pub(crate) use outcome::{Outcome, Probed};
