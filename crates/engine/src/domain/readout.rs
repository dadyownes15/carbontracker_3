//! One readout: one read of one provider, and what became of each source it
//! serves.

use super::reading::{Failure, Skip};
use super::sample_store::Sample;

/// Numbers the readouts the tracker announces, in the order they landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ReadoutId(pub usize);

impl From<usize> for ReadoutId {
    fn from(n: usize) -> Self {
        Self(n)
    }
}

/// What became of one source in one readout. A provider says what it read;
/// the engine says what became of each source.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum Observation {
    /// The provider's fresh samples. Never empty.
    Samples(Vec<Sample>),
    /// The provider had nothing new.
    Unchanged,
    /// Not read, while all is well.
    Skipped(Skip),
    /// Not read, or not readable, and something is wrong.
    Failed(Failure),
}

/// Why a provider could not read a source. The variant says what a user
/// would have to do about it; the detail is for people.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum ProviderError {
    /// The device, file or service could not be reached.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// Reached, and access was refused.
    #[error("access denied: {0}")]
    Denied(String),
    /// The service refused because it was asked too often.
    #[error("rate limited: {0}")]
    RateLimited(String),
    /// It answered, with something that cannot be used.
    #[error("invalid answer: {0}")]
    Invalid(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC/ENG-63
    #[test]
    fn every_provider_error_carries_its_detail_for_people() {
        let detail = "the counter file is gone";
        for error in [
            ProviderError::Unavailable(detail.to_owned()),
            ProviderError::Denied(detail.to_owned()),
            ProviderError::RateLimited(detail.to_owned()),
            ProviderError::Invalid(detail.to_owned()),
        ] {
            assert!(error.to_string().contains(detail), "{error}");
        }
    }
}
