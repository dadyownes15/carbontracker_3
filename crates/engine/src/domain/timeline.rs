//! A span's identity, and the segments cuts split each power source into.

use std::collections::BTreeMap;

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

/// A segment's identity, handed out in the order segments are cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SegmentId(pub(crate) u64);

/// The stretch of one power source between two adjacent cuts on it.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub id: SegmentId,
    pub source: SourceId,
    pub from: Timestamp,
    pub to: Timestamp,
    /// The spans running throughout that selected the source, the root first.
    pub active: Vec<SpanId>,
    /// The innermost running spans that selected the source, else the root.
    pub claimants: Vec<SpanId>,
    /// Empty unless the segment is shared by work: two or more claimants
    /// weigh one kind and none weighs another (AC/PROF-58). Then each
    /// weighing claimant's work here, from zero, which its marks and stop
    /// add to (AC/PROF-57).
    pub work: BTreeMap<SpanId, f64>,
}

impl Segment {
    /// Whether the segment is shared by the work its claimants report.
    pub fn is_weighed(&self) -> bool {
        !self.work.is_empty()
    }
}

