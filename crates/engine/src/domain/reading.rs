//! What the engine says became of a request to read a provider, and what a
//! provider and its policy say about when it may be read.

use std::time::Duration;

use crate::domain::ProviderError;

/// How long a provider's reading stays current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cooldown {
    /// Read again once this long has passed since the last read began.
    After(Duration),
    /// Read once: no later read can say anything new.
    Never,
}

/// Why a source was not read, while all is well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum Skip {
    /// Inside the provider's cooldown.
    Cooldown,
    /// A read is still running, inside the timeout.
    Busy,
}

/// Why a source was not read, or not readable, when something is wrong.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum Failure {
    /// The provider failed this source, or the whole read.
    #[error(transparent)]
    Provider(ProviderError),
    /// The provider's response left this source out.
    #[error("the provider's response left this source out")]
    Unanswered,
    /// The read answering this request outlived the timeout.
    #[error("the read timed out")]
    TimedOut,
    /// Not read: an earlier read is still running past the timeout.
    #[error("an earlier read is still running past the timeout")]
    Stalled,
    /// The read answering this request panicked; the provider is retired.
    #[error("the read panicked: {0}")]
    Panicked(String),
    /// Not read: the provider panicked in an earlier read.
    #[error("the provider was retired after it panicked")]
    Retired,
}
