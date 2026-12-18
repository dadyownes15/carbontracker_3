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
const CPU: ProviderId = ProviderId(3);

fn gpu() -> SourceId {
    SourceId::new(GPU, 0)
}

fn grid() -> SourceId {
    SourceId::new(GRID, 0)
}

fn cpu() -> SourceId {
    SourceId::new(CPU, 0)
}

/// `ms` milliseconds after the epoch, on the cuts' clock.
fn at(ms: i64) -> Timestamp {
    chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::milliseconds(ms)
}

/// A GPU read every second; optionally a grid intensity with a one-minute
/// cooldown, paired with it, and a CPU on a provider of its own, read every
/// second.
struct Host {
    with_grid: bool,
    with_cpu: bool,
    gpu_cooldown: Cooldown,
    timeout: Duration,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            with_grid: false,
            with_cpu: false,
            gpu_cooldown: Cooldown::After(Duration::from_secs(1)),
            timeout: Duration::from_secs(2),
        }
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
        if host.with_cpu {
            descriptions.insert(
                cpu(),
                SourceDescription::Power {
                    device_name: "CPU".to_owned(),
                    domain: PowerDomain::Cpu,
                    scope: PowerScope::DeviceTotal,
                    sample_kind: SampleKind::Instant,
                    fidelity: Fidelity::Measured,
                },
            );
            if host.with_grid {
                pairs.insert(cpu(), grid());
            }
            samplers.insert(
                CPU,
                SamplerConfig {
                    role: Role::Power,
                    cooldown: Cooldown::After(Duration::from_secs(1)),
                    timeout: host.timeout,
                    watchdog,
                    serves: vec![cpu()],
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
            weigh: None,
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

    /// The CPU read returned at `ms`, drawing `watts` at `sample_ms`.
    fn cpu_read(&mut self, sample_ms: i64, watts: f64, ms: u64) {
        let mut response = ProviderResponse::new();
        response.samples(cpu(), vec![Sample::new(at(sample_ms), watts)]);
        self.returned(CPU, ReadOutcome::Read(Ok(response)), ms, ms);
    }

    /// Start span `id` selecting `sources`, at `ms` on both clocks.
    fn start_on(&mut self, id: usize, parent: Option<usize>, sources: SourceSelection, ms: i64) {
        let command = TrackerCommand::Start {
            id: SpanId::new(id),
            name: format!("span {id}"),
            parent: parent.map(SpanId::new),
            sources,
            weigh: None,
            at: at(ms),
        };
        self.command(command, ms as u64);
    }

    /// The reports of the spans settled so far, in order.
    fn reports(&self) -> Vec<&crate::domain::SpanReport> {
        self.effects
            .iter()
            .filter_map(|e| match e {
                TrackerEffect::SpanSettled(report) => Some(report),
                _ => None,
            })
            .collect()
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

/// AC/MEAS-4, AC/MEAS-37, AC/MEAS-3: every provider is read once the
/// session opens, none waiting for another.
#[test]
fn every_provider_is_read_at_once_when_the_session_opens() {
    let driven = Driven::open(Host { with_grid: true, ..Host::default() });
    assert_eq!(driven.reads_started(GPU), 1);
    assert_eq!(driven.reads_started(GRID), 1);
}

/// AC/MEAS-81, AC/MEAS-100, AC/PROF-32, AC/PROF-7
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

/// AC/MEAS-14, AC/MEAS-50, AC/MEAS-55, AC/PROF-1, AC/TST-18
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

/// AC/MEAS-100, AC/MEAS-99: a read whose samples reach past later cuts
/// covers them too.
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
        weigh: None,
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

/// AC/PROF-33, AC/ENG-8: stopping the parent stops its child, which
/// settles first.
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

/// AC/ENG-29, AC/ENG-34, AC/MEAS-88: a long run holds only the root and recent samples.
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

/// AC/MEAS-61, AC/MEAS-64
#[test]
fn the_watchdog_reads_a_provider_nothing_else_has() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    assert_eq!(driven.state.poll_timeout(), Some(driven.now(10_000)));
    driven.timeout(10_000);
    assert_eq!(driven.reads_started(GPU), 2);
}

/// AC/PROF-11, AC/PROF-12, AC/PROF-13, AC/PROF-14, AC/PROF-15, AC/PROF-16,
/// AC/PROF-17, AC/PROF-18, AC/ENG-5, AC/ENG-6, AC/MEAS-2: each refusal in the table, and none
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
        weigh: None,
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
    spans.add(p, "P".into(), None, SourceSelection::All, vec![cpu, gpu], None, at(0)).unwrap();
    spans.add(a, "A".into(), Some(p), SourceSelection::All, vec![cpu], None, at(0)).unwrap();
    spans.add(b, "B".into(), Some(p), SourceSelection::All, vec![cpu, gpu], None, at(0)).unwrap();

    assert_eq!(spans.claimants(&spans.running_on(cpu)), vec![a, b]);
    assert_eq!(spans.claimants(&spans.running_on(gpu)), vec![b]);
    assert!(!spans.running_on(gpu).contains(&a), "A has no part in the GPU");
    assert_eq!(spans.sources_of(&[a]), vec![cpu], "A's cuts split only the CPU");
    // With no span running on a source, the root claims it.
    let mut alone = spans::Spans::new(at(0), vec![cpu]);
    assert_eq!(alone.claimants(&alone.running_on(cpu)), vec![SpanId::ROOT]);
    alone.add(p, "P".into(), None, SourceSelection::All, vec![gpu], None, at(0)).unwrap();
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

/// AC/MEAS-70, AC/ENG-10, AC/ENG-49, AC/MEAS-17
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

/// AC/MEAS-66: a watchdog read ends no segment; it adds samples inside one,
/// so the segment is integrated over the curve, not between its ends.
#[test]
fn a_watchdog_read_ends_no_segment_and_shapes_the_curve() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 0);
    driven.timeout(10_000);
    driven.gpu_read(10_000, 20.0, 10_010);
    assert!(driven.settled().is_empty(), "no segment ended at the watchdog read");
    driven.stop(1, 20_000);
    driven.gpu_read(20_000, 20.0, 20_010);
    // 0–10 s from 10 W to 20 W, then 20 W: 150 J + 200 J.
    assert_eq!(driven.settled(), vec![(SpanId::new(1), 350.0)]);
}

/// AC/MEAS-84, AC/MEAS-65: with no span, the watchdog still reads, the store
/// holds every sample since the last cut, and the finish accounts them.
#[test]
fn a_source_no_span_cuts_is_accounted_at_the_finish() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.timeout(10_000);
    driven.gpu_read(10_000, 10.0, 10_010);
    driven.timeout(20_000);
    driven.gpu_read(20_000, 10.0, 20_010);
    assert!(driven.state.held().1 >= 3, "every sample since the opening cut is held");
    driven.finish(25_000);
    driven.gpu_read(25_000, 10.0, 25_010);
    let report = driven.session_ended().expect("ended");
    assert_eq!(report.total.energy.get(), 250.0);
    assert_eq!(report.unclaimed.energy.get(), 250.0);
}

/// AC/MEAS-89, AC/MEAS-21, AC/MEAS-28: a stop's read that brings no sample
/// (nothing new, a failure, a source left out) is accounted alike: the last
/// value is held past it, and a later sample never revisits the segment.
#[test]
fn every_read_without_samples_is_accounted_on_the_held_value() {
    type Outcome = fn() -> ReadOutcome;
    let outcomes: [(&str, Outcome); 3] = [
        ("unchanged", || {
            let mut response = ProviderResponse::new();
            response.insert(gpu(), crate::ports::outbound::Reading::Unchanged);
            ReadOutcome::Read(Ok(response))
        }),
        ("failed", || ReadOutcome::Read(Err(ProviderError::Unavailable("gone".to_owned())))),
        ("left out", || ReadOutcome::Read(Ok(ProviderResponse::new()))),
    ];
    for (name, outcome) in outcomes {
        let mut driven = Driven::open(Host::default());
        driven.gpu_read(0, 10.0, 10);
        driven.start(1, None, 1_000);
        driven.gpu_read(1_000, 10.0, 1_010);
        driven.stop(1, 11_000);
        driven.returned(GPU, outcome(), 11_010, 11_010);
        assert_eq!(driven.settled(), vec![(SpanId::new(1), 100.0)], "{name}");
        driven.start(2, None, 12_000);
        driven.gpu_read(12_000, 30.0, 12_010);
        assert_eq!(driven.settled().len(), 1, "{name}: span 1 is never revisited");
    }
}

/// AC/ENG-27, AC/MEAS-54: a finish while the read ahead of it hangs ends at
/// that read's timeout; one that waits on a cooldown ends within
/// `max(cooldown, timeout) + timeout`.
#[test]
fn a_finish_waits_no_longer_than_its_reads_can_take() {
    let mut hung = Driven::open(Host::default());
    hung.start(1, None, 100);
    hung.finish(500);
    assert_eq!(hung.state.poll_timeout(), Some(hung.now(2_000)));
    hung.timeout(2_000);
    assert!(hung.session_ended().is_some(), "ended at the hung read's timeout");

    let mut cooling = Driven::open(Host::default());
    cooling.gpu_read(0, 10.0, 10);
    cooling.start(1, None, 100);
    cooling.finish(500);
    let next = cooling.state.poll_timeout().expect("a read is due");
    assert_eq!(next, cooling.now(1_000), "the cooldown counts from the opening read's start");
    cooling.timeout(1_000);
    cooling.gpu_read(1_000, 10.0, 1_010);
    assert!(cooling.session_ended().is_some());
    assert!(next <= cooling.now(500 + 2_000 + 2_000));
}

/// AC/ENG-26: a second finish while finishing changes nothing; the session
/// ends once.
#[test]
fn a_second_finish_while_finishing_changes_nothing() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.finish(2_000);
    let effects = driven.effects.len();
    driven.finish(2_500);
    assert_eq!(driven.effects.len(), effects, "nothing new");
    driven.gpu_read(2_000, 10.0, 2_010);
    let ended = driven.effects.iter().filter(|e| matches!(e, TrackerEffect::SessionEnded(_))).count();
    assert_eq!(ended, 1);
    assert_eq!(driven.session_ended().unwrap().duration, Duration::from_secs(2));
}

/// AC/ENG-23, AC/PROF-10, AC/ENG-6, AC/PROF-13: an id never handed out is
/// answered `UnknownSpan` at once, the root among them; a span closed and
/// forgotten is still known to have closed.
#[test]
fn a_forgotten_span_is_still_known_to_have_closed() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.query(1, Query::SpanReport { span: SpanId::new(99), at: at(0) });
    assert!(matches!(driven.answer(1), Some(Err(TrackerError::UnknownSpan(_)))), "answered at once");
    driven.stop(0, 100);
    assert!(matches!(
        driven.effects.last(),
        Some(TrackerEffect::CommandRefused { error: TrackerError::UnknownSpan(_), .. })
    ), "AC/PROF-10: the root cannot be named");

    driven.start(1, None, 1_000);
    driven.stop(1, 2_000);
    driven.gpu_read(2_000, 10.0, 2_010);
    assert_eq!(driven.settled().len(), 1, "settled and forgotten");
    driven.query(2, Query::SpanReport { span: SpanId::new(1), at: at(3_000) });
    assert!(matches!(driven.answer(2), Some(Err(TrackerError::AlreadyClosed(_)))));
    driven.mark(1, 3_000);
    driven.start(2, Some(1), 3_000);
    let refusals: Vec<&TrackerError> = driven
        .effects
        .iter()
        .filter_map(|e| match e {
            TrackerEffect::CommandRefused { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    assert!(matches!(
        refusals[..],
        [TrackerError::UnknownSpan(_), TrackerError::AlreadyClosed(_), TrackerError::ParentClosed(_)]
    ), "{refusals:?}");
}

/// AC/PROF-5: a span that selects nothing here cuts nothing and asks no
/// provider; it settles at zero, warning `NoSelectedSources`.
#[test]
fn a_span_that_selects_nothing_here_asks_no_provider() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    let reads = driven.reads_started(GPU);
    driven.start_on(1, None, SourceSelection::Domains(vec![PowerDomain::Ane]), 1_000);
    driven.stop(1, 2_000);
    assert_eq!(driven.reads_started(GPU), reads);
    let [report] = driven.reports()[..] else { panic!("settled at once") };
    assert_eq!(report.total.energy.get(), 0.0);
    assert!(report.warnings.contains(&crate::domain::ReportWarning::NoSelectedSources));
}

/// AC/PROF-35: `SessionStats` waits for the segments that ended by its time.
#[test]
fn session_stats_wait_for_what_ended_by_their_time() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.gpu_read(1_000, 10.0, 1_010);
    driven.stop(1, 11_000);
    driven.query(7, Query::SessionStats { at: at(11_000) });
    assert!(driven.answer(7).is_none(), "the stop's segment is not accounted yet");
    driven.gpu_read(11_000, 10.0, 11_010);
    let Some(Ok(QueryAnswer::Session(report))) = driven.answer(7) else { panic!("answered") };
    assert_eq!(report.claimed.energy.get(), 100.0);
    assert_eq!(report.total.energy.get(), 110.0);
}

/// AC/PROF-40, AC/ENG-19: an open span's duration runs to the query's
/// time; a query far ahead answers with what is accounted now.
#[test]
fn an_open_span_s_report_runs_to_the_query_s_time() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.query(1, Query::SpanReport { span: SpanId::new(1), at: at(30_000) });
    driven.query(2, Query::SpanReport { span: SpanId::new(1), at: at(3_600_000) });
    let Some(Ok(QueryAnswer::Span(soon))) = driven.answer(1) else { panic!("answered at once") };
    let Some(Ok(QueryAnswer::Span(later))) = driven.answer(2) else { panic!("answered at once") };
    assert_eq!(soon.duration, Duration::from_secs(29));
    assert_eq!(later.total.energy.get(), soon.total.energy.get(), "nothing more is accounted");
}

/// AC/ENG-31, AC/PROF-41, AC/PROF-43: sample counts are recorded as each
/// segment is accounted, so they survive the samples being dropped.
#[test]
fn a_span_counts_its_samples_after_they_are_dropped() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 0);
    for k in 1..=9 {
        driven.mark(1, k * 1_000);
        driven.gpu_read(k * 1_000, 10.0, k as u64 * 1_000 + 10);
    }
    assert!(driven.state.held().1 <= 4, "older samples dropped");
    driven.query(1, Query::SpanReport { span: SpanId::new(1), at: at(9_000) });
    let Some(Ok(QueryAnswer::Span(report))) = driven.answer(1) else { panic!("answered") };
    assert!(report.samples[&gpu()] >= 9, "{:?}", report.samples);
    assert!(!report.warnings.iter().any(|w| matches!(w, crate::domain::ReportWarning::ThinCoverage { .. })));
}

/// AC/PROF-49: an intensity read that lands current covers the spans after
/// it for its cooldown; a failed one counts for nothing, so the span warns
/// `HeldIntensity`.
#[test]
fn a_failed_intensity_read_leaves_the_intensity_held() {
    for (failed, held) in [(false, false), (true, true)] {
        let mut driven = Driven::open(Host { with_grid: true, ..Host::default() });
        driven.gpu_read(0, 10.0, 10);
        if failed {
            driven.returned(GRID, ReadOutcome::Read(Err(ProviderError::Unavailable("down".to_owned()))), 20, 20);
        } else {
            driven.grid_read(0, 100.0, 20);
        }
        driven.start(1, None, 30_000);
        driven.stop(1, 40_000);
        driven.timeout(40_000);
        driven.gpu_read(40_000, 10.0, 40_010);
        let [report] = driven.reports()[..] else { panic!("settled") };
        let warned = report.warnings.iter().any(|w| matches!(w, crate::domain::ReportWarning::HeldIntensity { .. }));
        assert_eq!(warned, held, "failed: {failed}: {:?}", report.warnings);
    }
}

/// AC/ENG-4: starts may arrive out of id order; both open and settle.
#[test]
fn starts_arriving_out_of_order_both_open_and_settle() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(6, None, 1_000);
    driven.start(5, None, 1_000);
    driven.stop(5, 2_000);
    driven.stop(6, 2_000);
    driven.gpu_read(2_000, 10.0, 2_010);
    let mut settled: Vec<SpanId> = driven.settled().into_iter().map(|(id, _)| id).collect();
    settled.sort();
    assert_eq!(settled, vec![SpanId::new(5), SpanId::new(6)]);
}

/// AC/ENG-11, AC/ENG-12, AC/ENG-13: each cut is announced with what it
/// carries: the name, parent, selection and time; the work reported.
#[test]
fn each_cut_is_announced_with_what_it_carries() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    let gpu_only = SourceSelection::Domains(vec![PowerDomain::Gpu]);
    driven.start_on(2, Some(1), gpu_only.clone(), 2_000);
    let steps = Work::of("steps", 3.0);
    driven.command(TrackerCommand::Mark { id: SpanId::new(2), work: steps.clone(), at: at(3_000) }, 3_000);
    driven.command(TrackerCommand::Stop { id: SpanId::new(2), work: steps.clone(), at: at(4_000) }, 4_000);
    let announced: Vec<&TrackerEffect> = driven
        .effects
        .iter()
        .filter(|e| matches!(e, TrackerEffect::SpanStarted { .. } | TrackerEffect::Marked { .. } | TrackerEffect::SpanStopped { .. }))
        .collect();
    assert!(matches!(
        announced[1],
        TrackerEffect::SpanStarted { span, name, parent: Some(parent), selection, at: when }
            if *span == SpanId::new(2) && name == "span 2" && *parent == SpanId::new(1) && *selection == gpu_only && *when == at(2_000)
    ), "{:?}", announced[1]);
    assert!(matches!(announced[2], TrackerEffect::Marked { work, at: when, .. } if *work == steps && *when == at(3_000)));
    assert!(matches!(announced[3], TrackerEffect::SpanStopped { work, at: when, .. } if *work == steps && *when == at(4_000)));
}

/// AC/PROF-32, AC/TST-17: a CPU-only span never waits on a GPU read; a span
/// over both waits for both.
#[test]
fn a_span_waits_only_for_the_providers_of_the_sources_it_selected() {
    let mut driven = Driven::open(Host { with_cpu: true, ..Host::default() });
    driven.gpu_read(0, 10.0, 10);
    driven.cpu_read(0, 5.0, 10);
    driven.start(1, None, 1_000);
    driven.start_on(2, Some(1), SourceSelection::Domains(vec![PowerDomain::Cpu]), 1_000);
    driven.gpu_read(1_000, 10.0, 1_010);
    driven.cpu_read(1_000, 5.0, 1_010);
    driven.stop(2, 11_000);
    driven.cpu_read(11_000, 5.0, 11_010);
    assert_eq!(driven.settled(), vec![(SpanId::new(2), 50.0)], "no GPU read landed");
    driven.stop(1, 12_000);
    driven.cpu_read(12_000, 5.0, 12_010);
    assert_eq!(driven.settled().len(), 1, "the parent waits for the GPU");
    driven.gpu_read(12_000, 10.0, 12_010);
    // The parent: 5 J of CPU after its child, and 110 J of GPU; with the
    // child, 165 J.
    assert_eq!(driven.settled()[1], (SpanId::new(1), 165.0));
}

/// AC/MEAS-90, AC/TST-24: a held value is not revisited, so the ledgers do
/// not sum to what a later sample shows was drawn. The accepted trade-off,
/// kept as a test that fails.
#[test]
#[ignore = "known: a segment accounted on a held value is never revisited (AC/MEAS-90)"]
fn ledgers_sum_to_what_the_samples_later_imply() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 0);
    driven.stop(1, 10_000);
    let mut unchanged = ProviderResponse::new();
    unchanged.insert(gpu(), crate::ports::outbound::Reading::Unchanged);
    driven.returned(GPU, ReadOutcome::Read(Ok(unchanged)), 10_010, 10_010);
    driven.timeout(20_000);
    driven.gpu_read(20_000, 30.0, 20_010);
    // The draw rose linearly from 10 W to 30 W over 0–20 s: 150 J by 10 s.
    assert_eq!(driven.settled(), vec![(SpanId::new(1), 150.0)]);
}

/// AC/TST-23: a test kept failing on purpose says why on its attribute.
#[test]
fn every_ignored_test_says_why() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/");
    let mut bare = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(root).join("src"), std::path::PathBuf::from(root).join("tests")];
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            for (line, content) in text.lines().enumerate() {
                if content.trim() == concat!("#[", "ignore]") {
                    bare.push(format!("{}:{}", path.display(), line + 1));
                }
            }
        }
    }
    assert!(bare.is_empty(), "#[ignore] without a reason: {bare:?}");
}

/// AC/MEAS-98, AC/MEAS-56, AC/MEAS-57: a read back past its deadline is
/// timed out the same whether the deadline or the read is handled first:
/// the cuts waiting on it are covered too, and a panic drops its provider.
#[test]
fn a_late_read_is_timed_out_the_same_in_either_order() {
    for panicked in [false, true] {
        let run = |deadline_first: bool| {
            let mut driven = Driven::open(Host::default());
            driven.gpu_read(0, 10.0, 10);
            driven.start(1, None, 1_000);   // a read starts at 1 s, deadline 3 s
            driven.stop(1, 2_000);          // waits for a read after 2 s
            let outcome = if panicked {
                ReadOutcome::Panicked("boom".to_owned())
            } else {
                let mut response = ProviderResponse::new();
                response.samples(gpu(), vec![Sample::new(at(1_000), 10.0)]);
                ReadOutcome::Read(Ok(response))
            };
            if deadline_first {
                driven.timeout(3_000);
            }
            driven.returned(GPU, outcome, 3_500, 3_600);
            driven.timeout(3_600);
            let settled = driven.settled();
            driven.start(2, None, 4_000);
            driven.timeout(10_000);
            (settled, driven.landed(GPU).len(), driven.reads_started(GPU))
        };
        assert_eq!(run(false), run(true), "panicked: {panicked}");
        assert_eq!(run(false).0.len(), 1, "the stop is covered by the time out");
    }
}

// ── work shares (#72) ────────────────────────────────────────────────────

use crate::domain::ReportWarning;

impl Driven {
    /// Start span `id` weighed by `kind`, at `ms` on both clocks.
    fn start_weighing(&mut self, id: usize, parent: Option<usize>, kind: &str, ms: i64) {
        let command = TrackerCommand::Start {
            id: SpanId::new(id),
            name: format!("span {id}"),
            parent: parent.map(SpanId::new),
            sources: SourceSelection::All,
            weigh: Some(kind.to_owned()),
            at: at(ms),
        };
        self.command(command, ms as u64);
    }

    /// Mark `id` with `work`, stamped `stamp` and handled at `handled_ms`. A
    /// stamp before the latest cut is how another thread's mark looks.
    fn mark_work(&mut self, id: usize, work: Work, stamp: Timestamp, handled_ms: u64) {
        self.command(TrackerCommand::Mark { id: SpanId::new(id), work, at: stamp }, handled_ms);
    }

    fn stop_work(&mut self, id: usize, work: Work, stamp: Timestamp, handled_ms: u64) {
        self.command(TrackerCommand::Stop { id: SpanId::new(id), work, at: stamp }, handled_ms);
    }

    /// Let every read out time out at `ms`, then land a 10 W GPU read
    /// reaching past every cut so far.
    fn read_through(&mut self, ms: u64) {
        self.timeout(ms);
        self.gpu_read(ms as i64, 10.0, ms + 10);
    }

    /// The total energy, in joules, on `id`'s settled report.
    fn billed(&self, id: usize) -> f64 {
        self.settled().into_iter().find(|(span, _)| *span == SpanId::new(id)).expect("settled").1
    }

    /// The warnings on `id`'s settled report.
    fn warnings(&self, id: usize) -> Vec<ReportWarning> {
        let report = self.reports().into_iter().find(|r| r.span_id == SpanId::new(id)).expect("settled");
        report.warnings.clone()
    }

    /// The warnings about work on `id`'s settled report.
    fn work_warnings(&self, id: usize) -> Vec<ReportWarning> {
        let work = |w: &ReportWarning| matches!(w, ReportWarning::MixedWork | ReportWarning::WorkAtStart);
        self.warnings(id).into_iter().filter(work).collect()
    }
}

fn tokens(amount: f64) -> Work {
    Work::of("tokens", amount)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn us_after(ms: i64, us: i64) -> Timestamp {
    at(ms) + chrono::TimeDelta::microseconds(us)
}

/// AC/PROF-56, AC/PROF-58, AC/PROF-22: two spans weighing tokens over one
/// segment, reporting 300 and 100, are billed 3:1.
#[test]
fn two_spans_weighing_one_kind_are_billed_by_their_work() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.stop_work(1, tokens(300.0), at(2_000), 2_000);
    driven.stop_work(2, tokens(100.0), at(2_000), 2_000);
    driven.read_through(2_500);
    assert!(close(driven.billed(1), 7.5), "{}", driven.billed(1));
    assert!(close(driven.billed(2), 2.5), "{}", driven.billed(2));
    assert!(driven.work_warnings(1).is_empty() && driven.work_warnings(2).is_empty());
}

/// AC/PROF-58: a claimant that weighs nothing keeps 1/n whatever the
/// weighing one reports.
#[test]
fn a_span_weighing_nothing_keeps_its_even_part() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start(2, None, 1_000);
    driven.stop_work(1, tokens(300.0), at(2_000), 2_000);
    driven.stop(2, 2_000);
    driven.read_through(2_500);
    assert!(close(driven.billed(1), 5.0) && close(driven.billed(2), 5.0));
}

/// AC/PROF-58, AC/PROF-63: weighing claimants of different kinds share evenly, and each
/// of them warns `MixedWork`; one weighing nothing does not.
#[test]
fn mixed_kinds_are_shared_evenly_and_warn_on_each_weighing_claimant() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.start_weighing(3, None, "batches", 1_000);
    driven.start(4, None, 1_000);
    driven.stop_work(1, tokens(300.0), at(2_000), 2_000);
    driven.stop_work(2, tokens(100.0), at(2_000), 2_000);
    driven.stop_work(3, Work::of("batches", 7.0), at(2_000), 2_000);
    driven.stop(4, 2_000);
    driven.read_through(2_500);
    for id in 1..=4 {
        assert!(close(driven.billed(id), 2.5), "span {id}: {}", driven.billed(id));
    }
    for id in 1..=3 {
        assert_eq!(driven.work_warnings(id), vec![ReportWarning::MixedWork], "span {id}");
    }
    assert!(driven.work_warnings(4).is_empty());
}

/// AC/PROF-58: with no work reported by any weighing claimant, the segment
/// is shared evenly.
#[test]
fn a_weighed_segment_with_no_work_is_shared_evenly() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.stop_work(1, tokens(0.0), at(2_000), 2_000);
    driven.stop_work(2, Work::default(), at(2_000), 2_000);
    driven.read_through(2_500);
    assert!(close(driven.billed(1), 5.0) && close(driven.billed(2), 5.0));
}

/// AC/PROF-57: one mark's work is spread over the segments of its stretch by
/// length, whoever cut them.
#[test]
fn a_marks_work_is_spread_over_its_stretch_by_length() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.mark_work(2, tokens(100.0), at(2_000), 2_000); // cuts span 1's stretch at 2 s
    driven.stop_work(1, tokens(300.0), at(4_000), 4_000); // 100 over [1, 2], 200 over [2, 4]
    driven.stop_work(2, tokens(100.0), at(4_000), 4_000);
    driven.read_through(4_500);
    // [1, 2]: 100 : 100 of 10 J. [2, 4]: 200 : 100 of 20 J.
    assert!(close(driven.billed(1), 5.0 + 40.0 / 3.0), "{}", driven.billed(1));
    assert!(close(driven.billed(2), 5.0 + 20.0 / 3.0), "{}", driven.billed(2));
}

/// AC/PROF-57: two marks at one instant add their work to the stretch
/// ending there, as one mark of their sum would.
#[test]
fn work_at_the_instant_of_the_latest_mark_adds_to_the_stretch_ending_there() {
    let run = |split: bool| {
        let mut driven = Driven::open(Host::default());
        driven.gpu_read(0, 10.0, 10);
        driven.start_weighing(1, None, "tokens", 1_000);
        driven.start_weighing(2, None, "tokens", 1_000);
        driven.mark_work(2, tokens(50.0), at(1_500), 1_500);
        if split {
            driven.mark_work(1, tokens(300.0), at(2_000), 2_000);
            driven.mark_work(1, tokens(100.0), at(2_000), 2_000);
        } else {
            driven.mark_work(1, tokens(400.0), at(2_000), 2_000);
        }
        driven.stop_work(2, tokens(50.0), at(2_000), 2_000);
        driven.stop_work(1, tokens(0.0), at(3_000), 3_000);
        driven.read_through(3_500);
        assert!(driven.work_warnings(1).is_empty(), "not work at the start");
        (driven.billed(1), driven.billed(2))
    };
    let (one, two) = (run(false), run(true));
    assert!(close(one.0, two.0) && close(one.1, two.1), "{one:?} vs {two:?}");
    // [1, 1.5]: 200 : 50 of 5 J. [1.5, 2]: 200 : 50 of 5 J. [2, 3]: span 1 alone.
    assert!(close(two.0, 8.0 + 10.0) && close(two.1, 2.0), "{two:?}");
}

/// AC/PROF-59: a weighed segment waits until each weighing claimant has cut
/// after the end of the stretch holding it, so a claimant settles only then.
#[test]
fn a_weighed_segment_waits_for_each_claimants_work() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.stop_work(1, tokens(300.0), at(2_000), 2_000);
    driven.read_through(2_500);
    assert!(driven.settled().is_empty(), "span 2 has reported nothing");

    driven.mark_work(2, tokens(100.0), at(3_000), 3_000); // 50 of it over [1, 2]
    driven.read_through(3_500);
    assert!(driven.settled().is_empty(), "span 2's stretch ending at 3 s can still grow");

    driven.mark_work(2, tokens(0.0), at(5_000), 5_000);
    driven.read_through(5_500);
    assert!(close(driven.billed(1), 10.0 * 300.0 / 350.0), "{}", driven.billed(1));
}

/// AC/PROF-61, AC/PROF-62, AC/PROF-35: a query never waits for work. A
/// claimant's usage so far leaves the waiting segment out and warns; the span
/// both claimants nest in, and the session, count it whole at once.
#[test]
fn a_query_never_waits_for_work() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(3, None, 1_000);
    driven.start_weighing(1, Some(3), "tokens", 1_000);
    driven.start_weighing(2, Some(3), "tokens", 1_000);
    driven.mark_work(1, tokens(300.0), at(2_000), 2_000);
    driven.mark_work(2, tokens(100.0), at(2_000), 2_000);
    driven.read_through(2_500);
    driven.query(1, Query::SpanReport { span: SpanId::new(1), at: at(2_000) });
    driven.query(2, Query::SpanReport { span: SpanId::new(3), at: at(2_000) });
    driven.query(3, Query::SessionStats { at: at(2_000) });

    let Some(Ok(QueryAnswer::Span(claimant))) = driven.answer(1) else { panic!("answered without waiting for work") };
    assert_eq!(claimant.total.energy.get(), 0.0, "[1, 2] is left out of span 1's usage so far");
    let pending: Vec<_> = claimant.warnings.iter().filter(|w| matches!(w, ReportWarning::WorkPending { .. })).collect();
    assert!(matches!(pending.as_slice(), [ReportWarning::WorkPending { sources }] if sources.len() == 1), "{pending:?}");

    let Some(Ok(QueryAnswer::Span(parent))) = driven.answer(2) else { panic!("answered") };
    assert!(close(parent.total.energy.get(), 10.0), "the parent gets [1, 2] whole: {}", parent.total.energy.get());
    assert!(!parent.warnings.iter().any(|w| matches!(w, ReportWarning::WorkPending { .. })));

    let Some(Ok(QueryAnswer::Session(session))) = driven.answer(3) else { panic!("answered") };
    assert!(close(session.total.energy.get(), 20.0), "{}", session.total.energy.get());
    assert!(close(session.claimed.energy.get(), 10.0), "[1, 2] is claimed in full: {}", session.claimed.energy.get());

    // Once both have cut again the shares are known, and span 1 counts it.
    driven.mark_work(1, tokens(0.0), at(3_000), 3_000);
    driven.mark_work(2, tokens(0.0), at(3_000), 3_000);
    driven.read_through(3_500);
    driven.query(4, Query::SpanReport { span: SpanId::new(1), at: at(2_000) });
    let Some(Ok(QueryAnswer::Span(shared))) = driven.answer(4) else { panic!("answered") };
    assert!(close(shared.total.energy.get(), 7.5), "3:1 of 10 J: {}", shared.total.energy.get());
    // [2, 3] now waits in turn: its stretches can still grow at 3 s.
    assert!(shared.warnings.iter().any(|w| matches!(w, ReportWarning::WorkPending { .. })));
}

/// AC/PROF-61: a span's usage so far only grows while a segment waits for
/// work, and its final report never warns `WorkPending` (AC/PROF-62).
#[test]
fn work_pending_never_reaches_a_final_report() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.mark_work(1, tokens(300.0), at(2_000), 2_000);
    driven.read_through(2_500);
    driven.stop_work(1, tokens(0.0), at(3_000), 3_000);
    driven.stop_work(2, tokens(100.0), at(3_000), 3_000);
    driven.read_through(3_500);
    for id in [1, 2] {
        assert!(!driven.warnings(id).iter().any(|w| matches!(w, ReportWarning::WorkPending { .. })), "{id}");
    }
    // [1, 2]: 300 against 50; [2, 3]: none against 50.
    assert!(close(driven.billed(1), 10.0 * 300.0 / 350.0), "{}", driven.billed(1));
    assert!(close(driven.billed(2), 10.0 * 50.0 / 350.0 + 10.0), "{}", driven.billed(2));
}

/// AC/PROF-59, AC/PROF-8: a weighing claimant that never marks holds the
/// segment until the finish, and counts as reporting none.
#[test]
fn a_claimant_that_never_marks_counts_as_none_at_the_finish() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.stop_work(1, tokens(300.0), at(2_000), 2_000);
    driven.read_through(2_500);
    assert!(driven.settled().is_empty(), "the segment waits for span 2");
    driven.finish(3_000);
    driven.read_through(3_500);
    assert!(close(driven.billed(1), 10.0), "{}", driven.billed(1));
    assert!(close(driven.billed(2), 10.0), "[2, 3] is span 2's alone: {}", driven.billed(2));
}

/// AC/PROF-57, AC/PROF-21: work spreads over the whole stretch since the
/// last mark, also where a running child leaves the span claiming nothing;
/// that part of it counts for nothing.
#[test]
fn work_over_a_childs_run_lands_where_the_span_claims_nothing() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.start(3, Some(1), 2_000);
    driven.stop(3, 3_000);
    driven.stop_work(1, tokens(300.0), at(4_000), 4_000); // 100 per second
    driven.stop_work(2, tokens(100.0), at(4_000), 4_000);
    driven.read_through(4_500);
    // [1, 2] and [3, 4]: 100 : 33⅓ of 10 J each. [2, 3]: the child and span
    // 2, the only one weighing there, half each.
    assert!(close(driven.billed(3), 5.0));
    assert!(close(driven.billed(1), 7.5 + 7.5 + 5.0), "its total includes its child: {}", driven.billed(1));
    assert!(close(driven.billed(2), 2.5 + 5.0 + 2.5), "{}", driven.billed(2));
}

/// AC/PROF-60, AC/PROF-64, AC/PROF-6: another thread's mark, stamped before the span
/// started, is moved up to the start. Its work is ignored and the report
/// warns; the next mark spreads only its own work over the first stretch.
#[test]
fn a_mark_moved_up_to_its_spans_start_is_ignored_and_warned() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.mark_work(1, tokens(500.0), at(500), 1_000); // placed at 1 s
    driven.mark_work(1, tokens(100.0), at(2_000), 2_000);
    driven.mark_work(2, tokens(100.0), at(2_000), 2_000);
    driven.stop(1, 3_000);
    driven.stop(2, 3_000);
    driven.read_through(3_500);
    // [1, 2]: 100 : 100, not 600 : 100.
    assert!(close(driven.billed(1), driven.billed(2)), "{} vs {}", driven.billed(1), driven.billed(2));
    assert_eq!(driven.work_warnings(1), vec![ReportWarning::WorkAtStart]);
    assert!(driven.work_warnings(2).is_empty());
}

/// AC/PROF-60
#[test]
fn a_mark_stamped_at_the_start_instant_is_ignored_and_warned() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.mark_work(1, tokens(5.0), at(1_000), 1_000);
    driven.stop(1, 2_000);
    driven.read_through(2_500);
    assert_eq!(driven.work_warnings(1), vec![ReportWarning::WorkAtStart]);
    assert!(close(driven.billed(1), 10.0), "the warning changes no bill");
}

/// AC/PROF-60, AC/PROF-53: a joined start is placed back at the cut before
/// it; a mark stamped after that point is a stretch of its own, not work at
/// the start.
#[test]
fn a_mark_inside_a_joined_starts_gap_is_weighed() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(9, None, 500);
    driven.stop(9, 1_000);
    let start = TrackerCommand::Start {
        id: SpanId::new(1),
        name: "joined".to_owned(),
        parent: None,
        sources: SourceSelection::All,
        weigh: Some("tokens".to_owned()),
        at: us_after(1_000, 800),
    };
    driven.command(start, 1_000); // joined: placed at 1 s
    driven.mark_work(1, tokens(50.0), us_after(1_000, 300), 1_000); // placed where stamped
    driven.stop(1, 2_000);
    driven.read_through(2_500);
    assert!(driven.work_warnings(1).is_empty());
}

/// AC/PROF-60: a stop at the start instant with work is ignored and warned;
/// the span has no segment and settles at zero.
#[test]
fn a_stop_at_the_start_with_work_warns_and_settles_at_zero() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.stop_work(1, tokens(5.0), at(1_000), 1_000);
    assert_eq!(driven.work_warnings(1), vec![ReportWarning::WorkAtStart]);
    assert_eq!(driven.billed(1), 0.0);
}

/// AC/PROF-60: nothing of the span's kind means nothing ignored.
#[test]
fn zero_work_or_other_kinds_at_the_start_raise_nothing() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.mark_work(1, tokens(0.0), at(1_000), 1_000);
    driven.mark_work(1, Work::of("batches", 9.0), at(1_000), 1_000);
    driven.stop(1, 2_000);
    driven.read_through(2_500);
    assert!(driven.work_warnings(1).is_empty());
}

/// AC/PROF-60, AC/PROF-9: a span that weighs nothing announces its work and
/// never warns about it.
#[test]
fn a_span_weighing_nothing_never_warns_work_at_start() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start(1, None, 1_000);
    driven.mark_work(1, tokens(5.0), at(1_000), 1_000);
    driven.stop(1, 2_000);
    driven.read_through(2_500);
    assert!(driven.work_warnings(1).is_empty());
}

/// AC/PROF-60, AC/PROF-64: the warning is said once, however much work was ignored.
#[test]
fn two_marks_at_the_start_warn_once() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.mark_work(1, tokens(5.0), at(1_000), 1_000);
    driven.mark_work(1, tokens(6.0), at(900), 1_000);
    driven.stop(1, 2_000);
    driven.read_through(2_500);
    assert_eq!(driven.work_warnings(1), vec![ReportWarning::WorkAtStart]);
}

/// AC/PROF-60: a span started at the session's opening instant has no time
/// before it either.
#[test]
fn work_at_the_session_opening_instant_is_work_at_start() {
    let mut driven = Driven::open(Host::default());
    driven.start_weighing(1, None, "tokens", 0);
    driven.mark_work(1, tokens(5.0), at(0), 0);
    driven.gpu_read(0, 10.0, 10);
    driven.stop(1, 1_000);
    driven.read_through(1_500);
    assert_eq!(driven.work_warnings(1), vec![ReportWarning::WorkAtStart]);
}

/// AC/PROF-60, AC/PROF-34: the warning is in a report asked for while the
/// span is still open.
#[test]
fn the_warning_shows_in_a_query_answered_while_open() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.mark_work(1, tokens(5.0), at(500), 1_000);
    driven.query(1, Query::SpanReport { span: SpanId::new(1), at: at(1_000) });
    let Some(Ok(QueryAnswer::Span(report))) = driven.answer(1) else { panic!("answered at once") };
    assert!(report.warnings.contains(&ReportWarning::WorkAtStart));
}

/// AC/PROF-60, AC/PROF-58: ignored work never reaches a share. With it the
/// only work reported, the segment falls back to even.
#[test]
fn ignored_work_never_reaches_a_share() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start_weighing(2, None, "tokens", 1_000);
    driven.mark_work(1, tokens(500.0), at(1_000), 1_000);
    driven.stop_work(1, tokens(0.0), at(2_000), 2_000);
    driven.stop_work(2, tokens(0.0), at(2_000), 2_000);
    driven.read_through(2_500);
    assert!(close(driven.billed(1), 5.0) && close(driven.billed(2), 5.0));
}

/// AC/PROF-60, AC/PROF-8: the finish carries no work, so a finish at a
/// span's start raises nothing.
#[test]
fn a_finish_at_a_spans_start_raises_nothing() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.finish(1_000);
    driven.read_through(1_500);
    assert!(driven.work_warnings(1).is_empty());
}

/// AC/ENG-29, AC/PROF-59: the work index holds only weighed segments still
/// waiting. A weighing span with no weighing sibling indexes nothing, and
/// two marking in step hold one stretch each.
#[test]
fn the_work_index_holds_only_waiting_weighed_segments() {
    let mut driven = Driven::open(Host::default());
    driven.gpu_read(0, 10.0, 10);
    driven.start_weighing(1, None, "tokens", 1_000);
    driven.start(2, None, 1_000);
    for n in 1..=200 {
        driven.mark_work(1, tokens(1.0), at(1_000 + 10 * n), (1_000 + 10 * n) as u64);
    }
    assert_eq!(driven.state.work_index(SpanId::new(1)), 0);

    driven.start_weighing(3, None, "tokens", 4_000);
    for n in 1..=200 {
        let ms = 4_000 + 10 * n;
        driven.mark_work(1, tokens(1.0), at(ms), ms as u64);
        driven.mark_work(3, tokens(1.0), at(ms), ms as u64);
        if n % 50 == 0 {
            driven.read_through(ms as u64 + 5);
        }
    }
    assert!(driven.state.work_index(SpanId::new(1)) <= 2, "{}", driven.state.work_index(SpanId::new(1)));
    assert!(driven.state.work_index(SpanId::new(3)) <= 2, "{}", driven.state.work_index(SpanId::new(3)));
    assert!(driven.state.waiting_for_work() <= 4, "measured segments waiting: {}", driven.state.waiting_for_work());
}
