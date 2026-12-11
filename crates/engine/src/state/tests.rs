//! The core driven one input at a time, with time as input: no threads, no
//! sleeps, no clock (AC/TST-39).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::*;
use crate::domain::{
    Cooldown, Failure, Fidelity, GridLocation, IntensityUnit, Observation, PowerDomain, PowerScope,
    PowerUsageEffectiveness, ProviderError, ProviderId, Sample, SampleKind, SourceCatalog, SourceDescription,
    SourceId, SourceSelection, SpanId, Timestamp, TrackerCommand, TrackerError, Work,
};
use crate::ports::outbound::ProviderResponse;

const GPU: ProviderId = ProviderId(1);
const GRID: ProviderId = ProviderId(2);

fn gpu() -> SourceId {
    SourceId::new(GPU, 0)
}

fn grid() -> SourceId {
    SourceId::new(GRID, 0)
}

/// `ms` milliseconds after the epoch, on the cuts' clock.
fn at(ms: i64) -> Timestamp {
    chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::milliseconds(ms)
}

/// A GPU read every second, and optionally a grid intensity with a
/// one-minute cooldown, paired with it.
struct Host {
    with_grid: bool,
    gpu_cooldown: Cooldown,
    timeout: Duration,
}

impl Default for Host {
    fn default() -> Self {
        Self { with_grid: false, gpu_cooldown: Cooldown::After(Duration::from_secs(1)), timeout: Duration::from_secs(2) }
    }
}

/// The tracker state, with the instant the session opened at and every
/// effect it has produced.
struct Driven {
    state: TrackerState,
    base: Instant,
    effects: Vec<TrackerEffect>,
}

impl Driven {
    fn open(host: Host) -> Self {
        let mut descriptions = HashMap::from([(
            gpu(),
            SourceDescription::Power {
                device_name: "GPU".to_owned(),
                domain: PowerDomain::Gpu,
                scope: PowerScope::DeviceTotal,
                sample_kind: SampleKind::Instant,
                fidelity: Fidelity::Measured,
            },
        )]);
        let mut pairs = HashMap::new();
        let watchdog = Duration::from_secs(10);
        let mut samplers = HashMap::from([(
            GPU,
            SamplerConfig {
                role: Role::Power,
                cooldown: host.gpu_cooldown,
                timeout: host.timeout,
                watchdog,
                serves: vec![gpu()],
            },
        )]);
        if host.with_grid {
            descriptions.insert(
                grid(),
                SourceDescription::Intensity {
                    location: Some(GridLocation::Global),
                    fidelity: Fidelity::Measured,
                    unit: IntensityUnit::GramsCo2eq,
                },
            );
            pairs.insert(gpu(), grid());
            samplers.insert(
                GRID,
                SamplerConfig {
                    role: Role::Intensity,
                    cooldown: Cooldown::After(Duration::from_secs(60)),
                    timeout: host.timeout,
                    watchdog: Duration::from_secs(60),
                    serves: vec![grid()],
                },
            );
        }
        let catalog = SourceCatalog { descriptions, pairs };
        let base = Instant::now();
        let state = TrackerState::open(catalog, samplers, PowerUsageEffectiveness::default(), at(0), base);
        let mut driven = Self { state, base, effects: Vec::new() };
        driven.drain();
        driven
    }

    /// `ms` milliseconds after the session opened, on the reads' clock.
    fn now(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }

    fn drain(&mut self) -> Vec<&TrackerEffect> {
        let from = self.effects.len();
        while let Some(effect) = self.state.poll_effect() {
            self.effects.push(effect);
        }
        self.effects[from..].iter().collect()
    }

    fn command(&mut self, command: TrackerCommand, now_ms: u64) {
        self.state.handle_command(command, self.now(now_ms));
        self.drain();
    }

    /// Start span `id` at `ms` on both clocks.
    fn start(&mut self, id: usize, parent: Option<usize>, ms: i64) {
        let command = TrackerCommand::Start {
            id: SpanId::new(id),
            name: format!("span {id}"),
            parent: parent.map(SpanId::new),
            sources: SourceSelection::All,
            at: at(ms),
        };
        self.command(command, ms as u64);
    }

    fn stop(&mut self, id: usize, ms: i64) {
        self.command(TrackerCommand::Stop { id: SpanId::new(id), work: Work::default(), at: at(ms) }, ms as u64);
    }

    fn mark(&mut self, id: usize, ms: i64) {
        self.command(TrackerCommand::Mark { id: SpanId::new(id), work: Work::default(), at: at(ms) }, ms as u64);
    }

    /// A read of `provider` returned at `returned_ms` with `outcome`, and was
    /// handled at `handled_ms`.
    fn returned(&mut self, provider: ProviderId, outcome: ReadOutcome, returned_ms: u64, handled_ms: u64) {
        let result = ReadResult { provider, returned_at: self.now(returned_ms), outcome };
        self.state.handle_read(result, self.now(handled_ms));
        self.drain();
    }

    /// The GPU read returned at `ms`, drawing `watts` at `sample_ms`.
    fn gpu_read(&mut self, sample_ms: i64, watts: f64, ms: u64) {
        let mut response = ProviderResponse::new();
        response.samples(gpu(), vec![Sample::new(at(sample_ms), watts)]);
        self.returned(GPU, ReadOutcome::Read(Ok(response)), ms, ms);
    }

    /// The grid read returned at `ms`, at `intensity` since `sample_ms`.
    fn grid_read(&mut self, sample_ms: i64, intensity: f64, ms: u64) {
        let mut response = ProviderResponse::new();
        response.samples(grid(), vec![Sample::new(at(sample_ms), intensity)]);
        self.returned(GRID, ReadOutcome::Read(Ok(response)), ms, ms);
    }

    fn timeout(&mut self, ms: u64) {
        self.state.handle_timeout(self.now(ms));
        self.drain();
    }

    fn finish(&mut self, ms: i64) {
        self.state.handle_finish(at(ms), self.now(ms as u64));
        self.drain();
    }

    fn query(&mut self, id: u64, query: Query) {
        self.state.handle_query(QueryId(id), query);
        self.drain();
    }

    fn reads_started(&self, provider: ProviderId) -> usize {
        self.effects.iter().filter(|e| matches!(e, TrackerEffect::StartRead(p) if *p == provider)).count()
    }

    fn settled(&self) -> Vec<(SpanId, f64)> {
        self.effects
            .iter()
            .filter_map(|e| match e {
                TrackerEffect::SpanSettled(report) => Some((report.span_id, report.total.energy.get())),
                _ => None,
            })
            .collect()
    }

    fn landed(&self, provider: ProviderId) -> Vec<&HashMap<SourceId, Observation>> {
        self.effects
            .iter()
            .filter_map(|e| match e {
                TrackerEffect::ReadLanded { outcomes } if outcomes.keys().all(|s| s.provider() == provider) => Some(outcomes),
                _ => None,
            })
            .collect()
    }

    fn session_ended(&self) -> Option<&crate::domain::SessionReport> {
        self.effects.iter().find_map(|e| match e {
            TrackerEffect::SessionEnded(report) => Some(report),
            _ => None,
        })
    }

    fn answer(&self, id: u64) -> Option<&Result<QueryAnswer, TrackerError>> {
        self.effects.iter().find_map(|e| match e {
            TrackerEffect::QueryAnswered { query, answer } if *query == QueryId(id) => Some(answer),
            _ => None,
        })
    }
}

/// AC/MEAS-4, AC/MEAS-37: every provider is read once the session opens.
#[test]
fn every_provider_is_read_at_once_when_the_session_opens() {
    let driven = Driven::open(Host { with_grid: true, ..Host::default() });
    assert_eq!(driven.reads_started(GPU), 1);
    assert_eq!(driven.reads_started(GRID), 1);
}

/// AC/MEAS-81, AC/MEAS-100, AC/PROF-32
#[test]
fn ten_watts_for_ten_seconds_is_billed_once_a_read_after_the_stop_lands() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 5);
    driven.start(1, None, 1_000);
    driven.gpu_read(1_000, 10.0, 1_010);
    driven.stop(1, 11_000);
    assert!(driven.settled().is_empty(), "no read after the stop has landed");
    assert_eq!(driven.reads_started(GPU), 3, "the start and the stop each asked for one");

    driven.gpu_read(11_000, 10.0, 11_010);
    assert_eq!(driven.settled(), vec![(SpanId::new(1), 100.0)]);
}

/// AC/MEAS-14, AC/MEAS-50, AC/TST-18
#[test]
fn a_burst_of_cuts_inside_one_cooldown_costs_one_read() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 200.0, 10);
    for n in 0..10 {
        driven.start(n + 1, None, 100 + 5 * n as i64);
        driven.stop(n + 1, 102 + 5 * n as i64);
    }
    assert_eq!(driven.reads_started(GPU), 1, "still inside the opening read's cooldown");
    assert_eq!(driven.state.poll_timeout(), Some(driven.now(1_000)), "wakes when the cooldown ends");

    driven.timeout(1_000);
    assert_eq!(driven.reads_started(GPU), 2, "ten spans, one more read");

    driven.gpu_read(1_000, 200.0, 1_010);
    assert_eq!(driven.settled().len(), 10);
}

/// AC/MEAS-100: a read whose samples reach past later cuts covers them too.
#[test]
fn a_slow_read_whose_samples_reach_past_later_cuts_costs_no_extra_read() {
    let mut driven = Driven::open(Host::default());
    driven.start(1, None, 100);
    driven.stop(1, 200);
    // The opening read is still out; it returns at 1.5 s with a sample at 1.4 s.
    driven.timeout(1_000);
    driven.gpu_read(1_400, 50.0, 1_500);
    assert_eq!(driven.settled().len(), 1);
    driven.timeout(1_600);
    assert_eq!(driven.reads_started(GPU), 1, "nothing left to want");
}

/// AC/MEAS-98, AC/TST-36
#[test]
fn a_read_that_returned_in_time_is_kept_however_late_it_is_handled() {
    let mut driven = Driven::open(Host::default());
    let mut response = ProviderResponse::new();
    response.samples(gpu(), vec![Sample::new(at(0), 10.0)]);
    // Timeout 2 s: returned at 1.9 s, handled at 2.5 s.
    driven.returned(GPU, ReadOutcome::Read(Ok(response)), 1_900, 2_500);
    assert!(matches!(driven.landed(GPU)[0][&gpu()], Observation::Samples(_)));
}

/// AC/MEAS-98, AC/MEAS-24
#[test]
fn a_read_that_returned_past_its_deadline_lands_timed_out() {
    let mut driven = Driven::open(Host::default());
    let mut response = ProviderResponse::new();
    response.samples(gpu(), vec![Sample::new(at(0), 10.0)]);
    driven.returned(GPU, ReadOutcome::Read(Ok(response)), 2_100, 2_100);
    assert_eq!(driven.landed(GPU)[0][&gpu()], Observation::Failed(Failure::TimedOut));
}

/// AC/MEAS-56, AC/MEAS-96: a hung read lands timed out at its deadline and
/// covers its cuts; while it hangs, later cuts are covered at once.
#[test]
fn a_hung_read_times_out_and_holds_nothing() {
    let mut driven = Driven::open(Host::default());
    driven.start(1, None, 100);
    driven.stop(1, 200);
    assert_eq!(driven.state.poll_timeout(), Some(driven.now(2_000)));

    driven.timeout(2_000);
    assert_eq!(driven.landed(GPU)[0][&gpu()], Observation::Failed(Failure::TimedOut));
    assert_eq!(driven.settled().len(), 1, "covered as failed, billed on held values");

    driven.start(2, None, 3_000);
    driven.stop(2, 3_100);
    assert_eq!(driven.settled().len(), 2, "covered at once while the read hangs");
    assert_eq!(driven.reads_started(GPU), 1, "no read starts while one is out");

    // The hung read returns: dropped, and reading resumes.
    driven.gpu_read(0, 10.0, 5_000);
    assert_eq!(driven.landed(GPU).len(), 1, "its result is dropped");
    driven.start(3, None, 6_000);
    assert_eq!(driven.reads_started(GPU), 2);
}

/// AC/MEAS-57
#[test]
fn a_panicking_provider_is_never_read_again_and_covers_every_later_cut() {
    let mut driven = Driven::open(Host::default());
    driven.returned(GPU, ReadOutcome::Panicked("boom".to_owned()), 10, 10);
    assert_eq!(driven.landed(GPU)[0][&gpu()], Observation::Failed(Failure::Panicked("boom".to_owned())));

    driven.start(1, None, 2_000);
    driven.stop(1, 3_000);
    driven.timeout(60_000);
    assert_eq!(driven.settled().len(), 1);
    assert_eq!(driven.reads_started(GPU), 1);
}

/// AC/MEAS-57, AC/MEAS-56: a hung read that panics after its timeout
/// still exhausts its provider, which went with the panic: later cuts are
/// covered at once, and nothing reads it again.
#[test]
fn a_read_that_panics_after_its_timeout_exhausts_its_provider() {
    let mut driven = Driven::open(Host::default());
    driven.timeout(2_000);
    assert_eq!(driven.landed(GPU)[0][&gpu()], Observation::Failed(Failure::TimedOut));

    driven.returned(GPU, ReadOutcome::Panicked("boom".to_owned()), 5_000, 5_000);
    assert_eq!(driven.landed(GPU).len(), 1, "it already landed timed out: nothing more is announced");
    driven.start(1, None, 6_000);
    driven.stop(1, 7_000);
    assert_eq!(driven.settled().len(), 1, "covered at once");
    driven.timeout(60_000);
    assert_eq!(driven.reads_started(GPU), 1, "never read again, not even by the watchdog");
}

/// AC/MEAS-57, AC/MEAS-14, AC/TST-37: kept from the QuickCheck suite's
/// counterexample `retired-provider-cuts`. A provider panics mid-session;
/// two cuts at one instant after it start no read of it.
#[test]
fn cuts_after_a_mid_session_panic_start_no_read() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.gpu_read(1_000, 10.0, 1_010);
    driven.stop(1, 2_000);
    driven.returned(GPU, ReadOutcome::Panicked("boom".to_owned()), 2_010, 2_010);
    let reads = driven.reads_started(GPU);
    driven.start(2, None, 4_340);
    driven.stop(2, 4_340);
    driven.finish(4_340);
    assert_eq!(driven.reads_started(GPU), reads, "no read of the dead provider");
    assert_eq!(driven.settled().len(), 2);
    assert!(driven.session_ended().is_some(), "every cut covered at once");
}

/// AC/MEAS-15, AC/MEAS-58
#[test]
fn a_never_provider_is_read_until_it_answers_then_covers_everything() {
    let mut driven = Driven::open(Host { gpu_cooldown: Cooldown::Never, ..Host::default() });
    driven.gpu_read(0, 30.0, 10);
    driven.start(1, None, 1_000);
    driven.stop(1, 2_000);
    assert_eq!(driven.settled(), vec![(SpanId::new(1), 30.0)]);
    driven.timeout(100_000);
    assert_eq!(driven.reads_started(GPU), 1);
}

/// AC/MEAS-101: an intensity read covers cuts for one cooldown.
#[test]
fn an_intensity_cut_inside_its_cooldown_waits_for_nothing() {
    let mut driven = Driven::open(Host { with_grid: true, ..Host::default() });
    driven.grid_read(0, 100.0, 10);
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 30_000);
    driven.gpu_read(30_000, 10.0, 30_010);
    driven.stop(1, 40_000);
    driven.gpu_read(40_000, 10.0, 40_010);
    assert_eq!(driven.settled(), vec![(SpanId::new(1), 100.0)]);
    assert_eq!(driven.reads_started(GRID), 1);
}

/// AC/MEAS-101: past its cooldown, an intensity cut waits for its next read.
#[test]
fn an_intensity_cut_past_its_cooldown_waits_for_the_next_read() {
    let mut driven = Driven::open(Host { with_grid: true, ..Host::default() });
    driven.grid_read(0, 100.0, 10);
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 61_000);
    driven.stop(1, 62_000);
    driven.gpu_read(62_000, 10.0, 62_010);
    assert!(driven.settled().is_empty());
    driven.grid_read(61_500, 100.0, 62_100);
    assert_eq!(driven.settled().len(), 1);
}

/// AC/PROF-53
#[test]
fn a_start_within_a_millisecond_of_a_stop_joins_it() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.stop(1, 2_000);
    // 0.5 ms after the stop, stamped on the reads' clock at once.
    let command = TrackerCommand::Start {
        id: SpanId::new(2),
        name: "next".to_owned(),
        parent: None,
        sources: SourceSelection::All,
        at: at(2_000) + chrono::TimeDelta::microseconds(500),
    };
    driven.command(command, 2_000);
    let started = driven.effects.iter().find_map(|e| match e {
        TrackerEffect::SpanStarted { span, at, .. } if *span == SpanId::new(2) => Some(*at),
        _ => None,
    });
    assert_eq!(started, Some(at(2_000)));
}

/// AC/PROF-53: only a start is joined. A stop, mark or finish just after
/// the latest cut is placed where it was stamped, so nothing is cut short.
#[test]
fn a_stop_mark_or_finish_just_after_a_cut_is_never_joined() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    let half_ms = |ms: i64| at(ms) + chrono::TimeDelta::microseconds(500);
    driven.command(TrackerCommand::Mark { id: SpanId::new(1), work: Work::default(), at: half_ms(1_000) }, 1_000);
    driven.command(TrackerCommand::Stop { id: SpanId::new(1), work: Work::default(), at: half_ms(1_001) }, 1_001);
    let placed: Vec<Timestamp> = driven
        .effects
        .iter()
        .filter_map(|e| match e {
            TrackerEffect::Marked { at, .. } | TrackerEffect::SpanStopped { at, .. } => Some(*at),
            _ => None,
        })
        .collect();
    assert_eq!(placed, vec![half_ms(1_000), half_ms(1_001)]);

    driven.state.handle_finish(half_ms(1_002), driven.now(1_002));
    driven.drain();
    driven.timeout(2_001);
    driven.gpu_read(1_003, 10.0, 2_001);
    let report = driven.session_ended().expect("ended");
    assert_eq!(report.duration, Duration::from_micros(1_002_500), "the finish was not joined");
}

/// AC/PROF-6
#[test]
fn a_cut_stamped_before_the_latest_is_moved_up_to_it() {
    let mut driven = Driven::open(Host::default());
    driven.start(1, None, 1_000);
    driven.mark(1, 500);
    let marked = driven.effects.iter().find_map(|e| match e {
        TrackerEffect::Marked { at, .. } => Some(*at),
        _ => None,
    });
    assert_eq!(marked, Some(at(1_000)));
}

/// AC/PROF-33
#[test]
fn a_child_settles_before_its_parent() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.start(2, Some(1), 2_000);
    driven.stop(1, 3_000);
    driven.timeout(3_000);
    driven.gpu_read(3_000, 10.0, 3_010);
    let settled: Vec<SpanId> = driven.settled().into_iter().map(|(id, _)| id).collect();
    assert_eq!(settled, vec![SpanId::new(2), SpanId::new(1)]);
    assert_eq!(driven.settled()[1].1, 20.0, "the parent's report includes its child");
}

/// AC/PROF-21, AC/PROF-36, AC/PROF-37, AC/PROF-40: a parent's report
/// includes its child; its exclusive figure does not.
#[test]
fn a_parent_is_billed_its_child_in_its_total_but_not_in_its_exclusive_figure() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 0);
    driven.start(2, Some(1), 5_000);
    driven.stop(2, 15_000);
    driven.timeout(15_000);
    driven.gpu_read(15_000, 10.0, 15_010);
    driven.stop(1, 20_000);
    driven.timeout(20_000);
    driven.gpu_read(20_000, 10.0, 20_010);
    let reports: Vec<&crate::domain::SpanReport> = driven
        .effects
        .iter()
        .filter_map(|e| match e {
            TrackerEffect::SpanSettled(report) => Some(report),
            _ => None,
        })
        .collect();
    let [child, parent] = reports[..] else { panic!("two spans settled") };
    assert_eq!(child.total.energy.get(), 100.0);
    assert_eq!(parent.total.energy.get(), 200.0);
    assert_eq!(parent.exclusive.energy.get(), 100.0);
    assert_eq!(parent.duration, Duration::from_secs(20));
}

/// AC/PROF-34: a query covers what ended before it, and later marks do not
/// hold it up.
#[test]
fn a_span_query_is_not_held_up_by_marks_after_it() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.gpu_read(1_000, 10.0, 1_010);
    driven.mark(1, 2_000);
    driven.query(7, Query::SpanReport { span: SpanId::new(1), at: at(2_500) });
    assert!(driven.answer(7).is_none(), "the mark's segment is not accounted yet");
    driven.mark(1, 3_000);
    // The mark's read lands; the read the later mark wants has not started.
    driven.gpu_read(2_000, 10.0, 2_600);
    let Some(Ok(QueryAnswer::Span(report))) = driven.answer(7) else { panic!("answered") };
    assert_eq!(report.total.energy.get(), 10.0, "up to the mark at 2 s");
}

/// AC/ENG-26, AC/PROF-35
#[test]
fn the_session_ends_once_everything_the_finish_cut_is_accounted() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.finish(5_000);
    assert!(driven.session_ended().is_none());
    driven.start(2, None, 5_500);
    assert!(driven.effects.iter().any(|e| matches!(
        e,
        TrackerEffect::CommandRefused { span, error: TrackerError::Closed } if *span == SpanId::new(2)
    )));
    driven.timeout(5_000);
    driven.gpu_read(5_000, 10.0, 5_010);
    let report = driven.session_ended().expect("ended");
    assert_eq!(report.total.energy.get(), 50.0);
    assert_eq!(report.claimed.energy.get(), 40.0);
    assert!(driven.state.is_done());
    assert_eq!(driven.settled().len(), 1, "the root is not announced as a span");
}

/// AC/MEAS-4: a session finished as it opens still ends only once every
/// provider's opening read has landed.
#[test]
fn a_session_finished_at_once_waits_for_the_opening_reads() {
    let mut driven = Driven::open(Host { with_grid: true, ..Host::default() });
    driven.finish(0);
    assert!(driven.session_ended().is_none(), "nothing has been read yet");
    driven.gpu_read(0, 10.0, 10);
    assert!(driven.session_ended().is_none(), "the grid's opening read is out");
    driven.grid_read(0, 100.0, 20);
    assert!(driven.session_ended().is_some());
    assert_eq!(driven.landed(GPU).len(), 1);
    assert_eq!(driven.landed(GRID).len(), 1);
}

/// AC/PROF-21: a session with no segment at all still names every source,
/// at zero.
#[test]
fn a_session_too_short_to_cut_names_its_sources_at_zero() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 0);
    driven.stop(1, 0);
    driven.finish(0);
    let report = driven.session_ended().expect("ended");
    assert_eq!(report.per_source.keys().copied().collect::<Vec<_>>(), vec![gpu()]);
    assert_eq!(report.total.energy.get(), 0.0);
    assert_eq!(driven.settled(), vec![(SpanId::new(1), 0.0)]);
}

/// AC/ENG-29, AC/MEAS-88: a long run holds only the root and recent samples.
#[test]
fn settled_spans_and_samples_no_segment_needs_are_forgotten() {
    let mut driven = Driven::open(Host::default());
    for n in 0..100 {
        let ms = 2_000 * n as i64;
        driven.start(n + 1, None, ms + 100);
        driven.stop(n + 1, ms + 200);
        driven.timeout(ms as u64 + 1_000);
        driven.gpu_read(ms + 1_000, 10.0, ms as u64 + 1_000);
    }
    let (spans, samples, ledger_entries) = driven.state.held();
    assert_eq!(spans, 1, "only the root");
    assert!(samples <= 4, "{samples} samples held");
    assert!(ledger_entries <= 3, "only the root's ledger: {ledger_entries} entries");
}

/// AC/MEAS-61
#[test]
fn the_watchdog_reads_a_provider_nothing_else_has() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    assert_eq!(driven.state.poll_timeout(), Some(driven.now(10_000)));
    driven.timeout(10_000);
    assert_eq!(driven.reads_started(GPU), 2);
}

/// AC/PROF-11..AC/PROF-18, AC/MEAS-2: each refusal in the table, and none
/// places a cut or starts a read.
#[test]
fn every_refused_command_places_no_cut_and_starts_no_read() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.gpu_read(1_000, 10.0, 1_010);
    driven.stop(1, 2_000);
    driven.gpu_read(2_000, 10.0, 2_010);
    let (reads, effects) = (driven.reads_started(GPU), driven.effects.len());

    let refused = |driven: &mut Driven, command: TrackerCommand| {
        let before = driven.effects.len();
        driven.command(command, 5_000);
        let new = &driven.effects[before..];
        assert_eq!(new.len(), 1, "only the refusal: {new:?}");
        match &new[0] {
            TrackerEffect::CommandRefused { error, .. } => error.clone(),
            other => panic!("not refused: {other:?}"),
        }
    };
    let start = |id: usize, parent: Option<usize>, sources: SourceSelection| TrackerCommand::Start {
        id: SpanId::new(id),
        name: "s".to_owned(),
        parent: parent.map(SpanId::new),
        sources,
        at: at(3_000),
    };
    let stop = |id: usize| TrackerCommand::Stop { id: SpanId::new(id), work: Work::default(), at: at(3_000) };
    let mark = |id: usize| TrackerCommand::Mark { id: SpanId::new(id), work: Work::default(), at: at(3_000) };

    assert!(matches!(refused(&mut driven, start(2, Some(50), SourceSelection::All)), TrackerError::UnknownSpan(_)), "AC/PROF-12");
    assert!(matches!(refused(&mut driven, start(3, Some(1), SourceSelection::All)), TrackerError::ParentClosed(_)), "AC/PROF-13");
    let unknown = SourceSelection::Sources(vec![SourceId::new(ProviderId(9), 0)]);
    assert!(matches!(refused(&mut driven, start(4, None, unknown)), TrackerError::UnknownSource(_)), "AC/PROF-14");
    assert!(matches!(refused(&mut driven, stop(1)), TrackerError::AlreadyClosed(_)), "AC/PROF-15");
    assert!(matches!(refused(&mut driven, mark(1)), TrackerError::AlreadyClosed(_)), "AC/PROF-15");
    assert!(matches!(refused(&mut driven, stop(40)), TrackerError::UnknownSpan(_)), "AC/PROF-16");
    assert!(matches!(refused(&mut driven, mark(4)), TrackerError::AlreadyClosed(_)), "AC/PROF-18: a refused start's id was handed out");
    assert_eq!(driven.reads_started(GPU), reads, "AC/MEAS-2: no refusal started a read");
    assert_eq!(driven.state.timelines_latest_cut(), at(2_000), "AC/PROF-11: no refusal placed a cut");

    driven.finish(6_000);
    assert!(matches!(refused(&mut driven, start(5, None, SourceSelection::All)), TrackerError::Closed), "AC/PROF-17");
    assert!(driven.effects.len() > effects);
}

/// AC/PROF-19, AC/PROF-20: the spec's example. P (all) runs A (CPU only)
/// and B (all): the CPU is claimed by A and B, the GPU by B alone, P by
/// neither; A's cuts never split the GPU.
#[test]
fn each_source_is_claimed_by_the_innermost_running_spans_that_selected_it() {
    let cpu = SourceId::new(ProviderId(1), 0);
    let gpu = SourceId::new(ProviderId(1), 1);
    let mut spans = spans::Spans::new(at(0), vec![cpu, gpu]);
    let [p, a, b] = [1, 2, 3].map(SpanId::new);
    spans.add(p, "P".into(), None, SourceSelection::All, vec![cpu, gpu], at(0)).unwrap();
    spans.add(a, "A".into(), Some(p), SourceSelection::All, vec![cpu], at(0)).unwrap();
    spans.add(b, "B".into(), Some(p), SourceSelection::All, vec![cpu, gpu], at(0)).unwrap();

    assert_eq!(spans.claimants(&spans.running_on(cpu)), vec![a, b]);
    assert_eq!(spans.claimants(&spans.running_on(gpu)), vec![b]);
    assert!(!spans.running_on(gpu).contains(&a), "A has no part in the GPU");
    assert_eq!(spans.sources_of(&[a]), vec![cpu], "A's cuts split only the CPU");
    // With no span running on a source, the root claims it.
    let mut alone = spans::Spans::new(at(0), vec![cpu]);
    assert_eq!(alone.claimants(&alone.running_on(cpu)), vec![SpanId::ROOT]);
    alone.add(p, "P".into(), None, SourceSelection::All, vec![gpu], at(0)).unwrap();
    assert_eq!(alone.claimants(&alone.running_on(cpu)), vec![SpanId::ROOT]);
}

/// AC/ENG-17
#[test]
fn a_command_on_an_unknown_or_closed_span_is_refused() {
    let mut driven = Driven::open(Host::default());
    driven.stop(9, 100);
    driven.start(1, None, 200);
    driven.stop(1, 300);
    driven.mark(1, 400);
    let refusals: Vec<&TrackerError> = driven
        .effects
        .iter()
        .filter_map(|e| match e {
            TrackerEffect::CommandRefused { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    assert!(matches!(refusals[..], [TrackerError::UnknownSpan(_), TrackerError::AlreadyClosed(_)]));
}

/// AC/MEAS-70
#[test]
fn a_sample_that_breaks_its_kind_fails_its_source() {
    let mut driven = Driven::open(Host::default());
    let mut response = ProviderResponse::new();
    response.samples(gpu(), vec![Sample::new(at(0), -5.0)]);
    driven.returned(GPU, ReadOutcome::Read(Ok(response)), 10, 10);
    assert!(matches!(
        driven.landed(GPU)[0][&gpu()],
        Observation::Failed(Failure::Provider(ProviderError::Invalid(_)))
    ));
}
