//! One timeline per power source, and the one clock every cut is placed on.

use std::collections::{BTreeMap, HashMap};

use crate::domain::timeline::{Segment, SegmentId};
use crate::domain::{SourceId, SpanId, Timestamp};

/// A start stamped less than this after the latest cut is placed at it
/// (AC/PROF-53).
pub(crate) const JOIN_WITHIN: chrono::TimeDelta = chrono::TimeDelta::milliseconds(1);

/// Where each power source's segment in progress starts, and the latest cut.
pub(crate) struct Timelines {
    since: HashMap<SourceId, Timestamp>,
    latest_cut: Timestamp,
    /// The next segment's id: ids rise in the order segments are cut.
    next_segment: u64,
}

impl Timelines {
    /// Every power source in `powers` cut at `opened_at`.
    pub(crate) fn new(opened_at: Timestamp, powers: impl IntoIterator<Item = SourceId>) -> Self {
        Self { since: powers.into_iter().map(|source| (source, opened_at)).collect(), latest_cut: opened_at, next_segment: 0 }
    }

    /// Where a stop, mark or finish stamped `at` is placed: at the latest
    /// cut if it is earlier (AC/PROF-6), else where stamped. Never joined, so
    /// nothing that ran is cut short. It becomes the latest cut.
    pub(crate) fn place(&mut self, at: Timestamp) -> Timestamp {
        self.latest_cut = self.latest_cut.max(at);
        self.latest_cut
    }

    /// Where a start stamped `at` is placed: at the latest cut if it is
    /// earlier (AC/PROF-6) or less than [JOIN_WITHIN] after it (AC/PROF-53),
    /// else where stamped. Joining a start to the stop before it leaves no
    /// sliver between them, and asks for no read of its own.
    pub(crate) fn place_start(&mut self, at: Timestamp) -> Timestamp {
        if at >= self.latest_cut + JOIN_WITHIN {
            self.latest_cut = at;
        }
        self.latest_cut
    }

    /// Cut `source` at `at`, which [Timelines::place] or
    /// [Timelines::place_start] placed: the stretch
    /// since its last cut, with who ran on it, or `None` if its last cut was
    /// here already.
    pub(crate) fn eject(&mut self, source: SourceId, at: Timestamp, active: Vec<SpanId>, claimants: Vec<SpanId>) -> Option<Segment> {
        let from = self.since.insert(source, at).expect("every power source has a timeline");
        (from < at).then(|| {
            let id = SegmentId(self.next_segment);
            self.next_segment += 1;
            Segment { id, source, from, to: at, active, claimants, work: BTreeMap::new() }
        })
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
