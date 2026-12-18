//! What each held span has been billed so far: the sum of its accounted
//! segments. Written only by accounting.

use std::collections::HashMap;

use crate::domain::{SourceId, SpanId, Usage};

/// One span's bill so far.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ledger {
    /// Billed to the span itself, per source.
    pub own: HashMap<SourceId, Usage>,
    /// Billed to its descendants, per source, forgotten ones included.
    pub descendants: HashMap<SourceId, Usage>,
    /// Per source, the samples in the segments it was active in.
    pub samples: HashMap<SourceId, usize>,
}

impl Ledger {
    /// What the span and its descendants were billed, per source.
    pub(crate) fn subtree(&self) -> HashMap<SourceId, Usage> {
        let mut total = self.own.clone();
        for (&source, &usage) in &self.descendants {
            *total.entry(source).or_default() += usage;
        }
        total
    }
}

/// One ledger per held span.
#[derive(Default)]
pub(crate) struct Ledgers {
    ledgers: HashMap<SpanId, Ledger>,
}

impl Ledgers {
    /// An empty ledger for a span that just opened.
    pub(crate) fn open_ledger(&mut self, span: SpanId) {
        self.ledgers.insert(span, Ledger::default());
    }

    /// Add one accounted segment on `source`: each claimant's bill to its
    /// own, and to the descendants of each of its `ancestors`; `counts` to
    /// every span in `active`.
    pub(crate) fn credit(
        &mut self,
        source: SourceId,
        bill: &[(SpanId, Usage)],
        counts: &HashMap<SourceId, usize>,
        active: &[SpanId],
        ancestors: impl Fn(SpanId) -> Vec<SpanId>,
    ) {
        for &(claimant, usage) in bill {
            *self.ledger_mut(claimant).own.entry(source).or_default() += usage;
            for ancestor in ancestors(claimant) {
                *self.ledger_mut(ancestor).descendants.entry(source).or_default() += usage;
            }
        }
        for &span in active {
            let samples = &mut self.ledger_mut(span).samples;
            for (&counted, &count) in counts {
                *samples.entry(counted).or_default() += count;
            }
        }
    }

    /// Add a segment shared by work before its shares are known (AC/PROF-61):
    /// its `whole` usage to the descendants of each span in `common`, the
    /// span all its claimants nest in and that span's ancestors, and
    /// `counts` to those of them in `active`. What `common` gets does not
    /// depend on the shares.
    pub(crate) fn credit_common(
        &mut self,
        source: SourceId,
        whole: Option<Usage>,
        counts: &HashMap<SourceId, usize>,
        common: &[SpanId],
        active: &[SpanId],
    ) {
        for &span in common {
            if let Some(whole) = whole {
                *self.ledger_mut(span).descendants.entry(source).or_default() += whole;
            }
            if active.contains(&span) {
                let samples = &mut self.ledger_mut(span).samples;
                for (&counted, &count) in counts {
                    *samples.entry(counted).or_default() += count;
                }
            }
        }
    }

    /// Drop a forgotten span's ledger: its bill is already in its ancestors'.
    pub(crate) fn discard(&mut self, span: SpanId) {
        self.ledgers.remove(&span);
    }

    /// `span`'s ledger; empty if it has none.
    pub(crate) fn ledger(&self, span: SpanId) -> Ledger {
        self.ledgers.get(&span).cloned().unwrap_or_default()
    }

    /// How many per-source entries the ledgers hold.
    #[cfg(test)]
    pub(crate) fn entries(&self) -> usize {
        self.ledgers.values().map(|l| l.own.len() + l.descendants.len() + l.samples.len()).sum()
    }

    fn ledger_mut(&mut self, span: SpanId) -> &mut Ledger {
        self.ledgers.entry(span).or_default()
    }
}
