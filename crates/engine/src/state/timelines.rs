//! One timeline per power source, and the one clock every cut is placed on.

use std::collections::HashMap;

use crate::domain::timeline::Segment;
use crate::domain::{SourceId, SpanId, Timestamp};

/// A cut stamped less than this after the latest cut is placed at it
/// (AC/PROF-53). Zero, so no cut is joined, until joining is settled: at
/// 1 ms a run shorter than that was joined to the opening cut whole.
pub(crate) const JOIN_WITHIN: chrono::TimeDelta = chrono::TimeDelta::zero();

/// Where each power source's segment in progress starts, and the latest cut.
pub(crate) struct Timelines {
    since: HashMap<SourceId, Timestamp>,
    latest_cut: Timestamp,
}

impl Timelines {
    /// Every power source in `powers` cut at `opened_at`.
    pub(crate) fn new(opened_at: Timestamp, powers: impl IntoIterator<Item = SourceId>) -> Self {
        Self { since: powers.into_iter().map(|source| (source, opened_at)).collect(), latest_cut: opened_at }
    }

    /// Where a cut stamped `at` is placed: at the latest cut if it is
    /// earlier than it (AC/PROF-6) or less than [JOIN_WITHIN] after it
    /// (AC/PROF-53), else where stamped. It becomes the latest cut.
    pub(crate) fn place(&mut self, at: Timestamp) -> Timestamp {
        if at >= self.latest_cut + JOIN_WITHIN {
            self.latest_cut = at;
        }
        self.latest_cut
    }

    /// Cut `source` at `at`, which [Timelines::place] placed: the stretch
    /// since its last cut, with who ran on it, or `None` if its last cut was
    /// here already.
    pub(crate) fn eject(&mut self, source: SourceId, at: Timestamp, active: Vec<SpanId>, claimants: Vec<SpanId>) -> Option<Segment> {
        let from = self.since.insert(source, at).expect("every power source has a timeline");
        (from < at).then_some(Segment { source, from, to: at, active, claimants })
    }

    /// Where `source`'s segment in progress starts.
    pub(crate) fn since(&self, source: SourceId) -> Option<Timestamp> {
        self.since.get(&source).copied()
    }

    /// The latest cut on any source.
    pub(crate) fn latest_cut(&self) -> Timestamp {
        self.latest_cut
    }
}
