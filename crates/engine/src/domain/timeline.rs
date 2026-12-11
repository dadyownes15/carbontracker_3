//! A span's identity, and the segments cuts split each power source into.

use super::source::SourceId;
use super::Timestamp;

/// A span's unique identity within a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct SpanId(usize);

impl SpanId {
    /// The root span: opens with the session, never closes, and holds the
    /// measured usage no other span claims. Callers never see it as a span.
    pub(crate) const ROOT: SpanId = SpanId(0);

    pub fn new(n: usize) -> Self {
        Self(n)
    }

    /// The raw counter, e.g. for FFI or logging.
    pub fn get(&self) -> usize {
        self.0
    }
}

impl From<usize> for SpanId {
    fn from(n: usize) -> Self {
        Self(n)
    }
}

/// The stretch of one power source between two adjacent cuts on it.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub source: SourceId,
    pub from: Timestamp,
    pub to: Timestamp,
    /// The spans running throughout that selected the source, the root first.
    pub active: Vec<SpanId>,
    /// The innermost running spans that selected the source, else the root.
    pub claimants: Vec<SpanId>,
}

