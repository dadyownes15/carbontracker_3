//! The span tree: who is open, who runs on which source, and when each span
//! is final. Every count that decides settling is kept here and changed only
//! by these methods.

use std::collections::{HashMap, HashSet};

use crate::domain::timeline::SegmentId;
use crate::domain::{SourceId, SourceSelection, SpanId, Timestamp, TrackerError};

/// What a weighing span keeps between its cuts (AC/PROF-56, AC/PROF-57).
///
/// Its work is a rate over its own stretches: the work passed at a cut
/// covers the time since its previous cut, so it is spread over the segments
/// cut in that time by length. Only segments shared by work need it, so only
/// those are indexed here: a mark finds its segments without a search, and
/// the index holds no more than the segments waiting for this span.
#[derive(Debug, Clone)]
pub(crate) struct Weighing {
    pub kind: String,
    /// The span's latest cut: its start, or its latest mark.
    pub last_cut: Timestamp,
    /// The weighed segments it claims, cut since `last_cut`.
    pub stretch: Vec<SegmentId>,
    /// The stretch ending at `last_cut`, from where it began. Work at that
    /// same instant adds to it. `None` before the first mark.
    pub previous: Option<(Timestamp, Vec<SegmentId>)>,
}

/// One span, open or closed and not yet forgotten.
#[derive(Debug, Clone)]
pub(crate) struct Span {
    pub id: SpanId,
    pub name: String,
    /// `None` only for the root.
    pub parent: Option<SpanId>,
    pub selection: SourceSelection,
    /// The power sources it is billed against, resolved when it started, sorted.
    pub sources: Vec<SourceId>,
    pub opened_at: Timestamp,
    /// `None` while open.
    pub closed_at: Option<Timestamp>,
    /// Segments it was active in that are not accounted yet.
    unaccounted: usize,
    /// Children not settled yet.
    unsettled_children: usize,
    /// `Some` if it is weighed by a work kind.
    pub weighing: Option<Weighing>,
    /// Work of its kind was reported at its start instant and ignored
    /// (AC/PROF-60).
    pub work_at_start: bool,
    /// It claimed a segment with spans weighing another kind, which was
    /// shared evenly (AC/PROF-58).
    pub mixed_work: bool,
}

impl Span {
    /// Time from opening to closing, or to `until` while still open.
    pub(crate) fn open_for(&self, until: Timestamp) -> std::time::Duration {
        let end = self.closed_at.unwrap_or(until);
        (end - self.opened_at).to_std().unwrap_or_default()
    }

    fn is_final(&self) -> bool {
        self.closed_at.is_some() && self.unaccounted == 0 && self.unsettled_children == 0
    }
}

/// Every span not yet forgotten, the root always among them.
pub(crate) struct Spans {
    spans: HashMap<SpanId, Span>,
    /// Open right now, in opening order: the root first.
    open: Vec<SpanId>,
    /// The highest id any start carried, accepted or refused. The handle
    /// hands ids out, so any id at or below it that is not held has closed.
    newest: SpanId,
}

impl Spans {
    /// Just the root, open at `opened_at` on every power source.
    pub(crate) fn new(opened_at: Timestamp, mut power_sources: Vec<SourceId>) -> Self {
        power_sources.sort();
        let root = Span {
            id: SpanId::ROOT,
            name: "session".to_owned(),
            parent: None,
            selection: SourceSelection::All,
            sources: power_sources,
            opened_at,
            closed_at: None,
            unaccounted: 0,
            unsettled_children: 0,
            weighing: None,
            work_at_start: false,
            mixed_work: false,
        };
        Self { spans: HashMap::from([(SpanId::ROOT, root)]), open: vec![SpanId::ROOT], newest: SpanId::ROOT }
    }

    /// Record that `id` was handed out, whether or not its span opens.
    pub(crate) fn note_handed_out(&mut self, id: SpanId) {
        self.newest = self.newest.max(id);
    }

    /// Open `id` under `parent` (the root if `None`) on `sources`, at `at`.
    ///
    /// # Errors
    ///
    /// [TrackerError::ParentClosed] or [TrackerError::UnknownSpan] if the
    /// parent cannot take a child. `id` still counts as handed out.
    #[allow(clippy::too_many_arguments)] // one per field of a `Start`
    pub(crate) fn add(
        &mut self,
        id: SpanId,
        name: String,
        parent: Option<SpanId>,
        selection: SourceSelection,
        sources: Vec<SourceId>,
        weigh: Option<String>,
        at: Timestamp,
    ) -> Result<(), TrackerError> {
        debug_assert!(id != SpanId::ROOT && !self.spans.contains_key(&id), "span {id:?} started twice");
        self.note_handed_out(id);
        let parent = parent.unwrap_or(SpanId::ROOT);
        self.check_parent(parent)?;
        self.spans.get_mut(&parent).expect("checked").unsettled_children += 1;
        let span = Span {
            id,
            name,
            parent: Some(parent),
            selection,
            sources,
            opened_at: at,
            closed_at: None,
            unaccounted: 0,
            unsettled_children: 0,
            weighing: weigh.map(|kind| Weighing { kind, last_cut: at, stretch: Vec::new(), previous: None }),
            work_at_start: false,
            mixed_work: false,
        };
        self.spans.insert(id, span);
        self.open.push(id);
        Ok(())
    }

    /// Whether `parent` can take a child: it is the root or an open span.
    ///
    /// # Errors
    ///
    /// [TrackerError::ParentClosed] or [TrackerError::UnknownSpan].
    pub(crate) fn check_parent(&self, parent: SpanId) -> Result<(), TrackerError> {
        if parent == SpanId::ROOT {
            return Ok(());
        }
        match self.check_open(parent) {
            Err(TrackerError::AlreadyClosed(_)) => Err(TrackerError::ParentClosed(parent)),
            other => other,
        }
    }

    /// Close `id` and its open descendants at `at`; return them, `id` first,
    /// the rest in opening order.
    ///
    /// # Errors
    ///
    /// [TrackerError::UnknownSpan] or [TrackerError::AlreadyClosed]; then
    /// nothing changes.
    pub(crate) fn close(&mut self, id: SpanId, at: Timestamp) -> Result<Vec<SpanId>, TrackerError> {
        self.check_open(id)?;
        let closing = self.closing(id);
        self.mark_closed(&closing, at);
        Ok(closing)
    }

    /// What stopping `id` closes: `id`, then its open descendants in opening
    /// order.
    pub(crate) fn closing(&self, id: SpanId) -> Vec<SpanId> {
        let descendants: HashSet<SpanId> = self.open_descendants_of(id).into_iter().collect();
        std::iter::once(id).chain(self.open.iter().copied().filter(|open| descendants.contains(open))).collect()
    }

    /// Close every open span, the root last: the finish.
    pub(crate) fn close_all(&mut self, at: Timestamp) -> Vec<SpanId> {
        let mut closing: Vec<SpanId> = self.open.iter().copied().filter(|&id| id != SpanId::ROOT).collect();
        closing.push(SpanId::ROOT);
        self.mark_closed(&closing, at);
        closing
    }

    fn mark_closed(&mut self, closing: &[SpanId], at: Timestamp) {
        for id in closing {
            self.spans.get_mut(id).expect("open spans are held").closed_at = Some(at);
        }
        self.open.retain(|id| !closing.contains(id));
    }

    /// Each of `spans` was active in one more segment not accounted yet.
    pub(crate) fn add_unaccounted(&mut self, spans: &[SpanId]) {
        for id in spans {
            self.spans.get_mut(id).expect("active spans are held").unaccounted += 1;
        }
    }

    /// Each of `spans` has one segment fewer to wait for. Returns those now
    /// final: closed, with nothing left to account and every child settled.
    pub(crate) fn remove_unaccounted(&mut self, spans: &[SpanId]) -> Vec<SpanId> {
        let mut ready = Vec::new();
        for id in spans {
            let span = self.spans.get_mut(id).expect("active spans are held");
            span.unaccounted -= 1;
            if span.is_final() {
                ready.push(*id);
            }
        }
        ready
    }

    /// Remove a final span. Its parent has one child fewer to wait for;
    /// returns the parent if that made it final.
    pub(crate) fn forget(&mut self, id: SpanId) -> Option<SpanId> {
        let span = self.spans.remove(&id)?;
        debug_assert!(span.is_final(), "forgot {id:?} before it was final");
        let parent = self.spans.get_mut(&span.parent?).expect("a parent outlives its children");
        parent.unsettled_children -= 1;
        parent.is_final().then_some(parent.id)
    }

    /// The members of `closed` that are final already.
    pub(crate) fn ready_among(&self, closed: &[SpanId]) -> Vec<SpanId> {
        closed.iter().copied().filter(|id| self.spans.get(id).is_some_and(Span::is_final)).collect()
    }

    /// The kind `id` is weighed by, if any.
    pub(crate) fn weighs(&self, id: SpanId) -> Option<&str> {
        self.spans.get(&id)?.weighing.as_ref().map(|weighing| weighing.kind.as_str())
    }

    /// A held span, for changing what it keeps about its work.
    pub(crate) fn span_mut(&mut self, id: SpanId) -> Option<&mut Span> {
        self.spans.get_mut(&id)
    }

    /// Whether `id`'s work up to `t` is final (AC/PROF-59): it has closed,
    /// or `t` ends no later than its stretch before the latest. Work at the
    /// instant of its latest cut still adds to the whole stretch ending
    /// there, so that stretch is final only once the span cuts again.
    pub(crate) fn reported_past(&self, id: SpanId, t: Timestamp) -> bool {
        let span = &self.spans[&id];
        span.closed_at.is_some()
            || span.weighing.as_ref().is_none_or(|w| w.previous.as_ref().is_some_and(|(from, _)| t <= *from))
    }

    /// The span all of `claimants` nest in, and its ancestors, nearest first:
    /// what a segment they share is credited to before its shares are known
    /// (AC/PROF-61). Two or more claimants never nest in one another.
    pub(crate) fn common(&self, claimants: &[SpanId]) -> Vec<SpanId> {
        let mut chain: Vec<SpanId> = self.ancestors(claimants[0]).collect();
        for &other in &claimants[1..] {
            let theirs: Vec<SpanId> = self.ancestors(other).collect();
            chain.retain(|span| theirs.contains(span));
        }
        chain
    }

    /// A held span, the root included.
    pub(crate) fn span(&self, id: SpanId) -> Option<&Span> {
        self.spans.get(&id)
    }

    /// Whether `id` names an open span a caller started.
    ///
    /// # Errors
    ///
    /// [TrackerError::AlreadyClosed] if it was handed out and has closed
    /// (forgotten, or its start refused), else [TrackerError::UnknownSpan].
    pub(crate) fn check_open(&self, id: SpanId) -> Result<(), TrackerError> {
        match self.spans.get(&id) {
            Some(span) if id != SpanId::ROOT && span.closed_at.is_none() => Ok(()),
            Some(_) if id != SpanId::ROOT => Err(TrackerError::AlreadyClosed(id)),
            None if id != SpanId::ROOT && id <= self.newest => Err(TrackerError::AlreadyClosed(id)),
            _ => Err(TrackerError::UnknownSpan(id)),
        }
    }

    /// The open spans billed against `source`, the root first: who runs on it.
    pub(crate) fn running_on(&self, source: SourceId) -> Vec<SpanId> {
        self.open.iter().copied().filter(|id| self.spans[id].sources.binary_search(&source).is_ok()).collect()
    }

    /// The members of `active` with no active descendant; the root only when
    /// no other span is active.
    pub(crate) fn claimants(&self, active: &[SpanId]) -> Vec<SpanId> {
        let mut ancestors = HashSet::new();
        for &span in active {
            for ancestor in self.ancestors(span) {
                if !ancestors.insert(ancestor) {
                    break;
                }
            }
        }
        let innermost: Vec<SpanId> =
            active.iter().copied().filter(|&id| id != SpanId::ROOT && !ancestors.contains(&id)).collect();
        if innermost.is_empty() { vec![SpanId::ROOT] } else { innermost }
    }

    /// Every power source any of `spans` is billed against, sorted.
    pub(crate) fn sources_of(&self, spans: &[SpanId]) -> Vec<SourceId> {
        let mut sources: Vec<SourceId> =
            spans.iter().filter_map(|id| self.spans.get(id)).flat_map(|span| span.sources.iter().copied()).collect();
        sources.sort();
        sources.dedup();
        sources
    }

    /// `id`'s ancestors, its parent first, the root last.
    pub(crate) fn ancestors(&self, id: SpanId) -> impl Iterator<Item = SpanId> + '_ {
        std::iter::successors(self.spans.get(&id).and_then(|span| span.parent), |id| {
            self.spans.get(id).and_then(|span| span.parent)
        })
    }

    /// How many spans are held, the root included.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.spans.len()
    }

    /// The open descendants of `id`, at any depth.
    fn open_descendants_of(&self, id: SpanId) -> Vec<SpanId> {
        self.open.iter().copied().filter(|&open| self.ancestors(open).any(|ancestor| ancestor == id)).collect()
    }
}
