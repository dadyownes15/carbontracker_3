//! Runs read back from their records: what each measured, summed across
//! runs, and their settled spans grouped by path. Emissions in different
//! units are never added: they are summed per [IntensityUnit].

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};

use super::record::{self, IntensityUnit, Line, Outcome, Session};

/// The runs read so far, and the files that could not be read.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// In the order they started.
    pub runs: Vec<Run>,
    pub unreadable: Vec<Unreadable>,
    spans: Vec<SpanGroup>,
    /// Where each of `spans` was first seen: the start of the earliest run
    /// that settled it, and its place in that run. Keeps the groups in the
    /// order the runs started, whatever order their files are read in.
    first: Vec<(DateTime<Utc>, usize)>,
    index: HashMap<(String, Option<IntensityUnit>), usize>,
    /// Keeps only this project's runs, and those of the projects below it.
    project: Option<String>,
}

/// One run's record.
#[derive(Debug, Clone)]
pub struct Run {
    /// Where the record was read from.
    pub file: String,
    pub started: DateTime<Utc>,
    pub frontend: record::Frontend,
    pub command: Vec<String>,
    /// The project the run belongs to.
    pub project: Option<String>,
    /// The run's name, for people.
    pub name: Option<String>,
    /// The name of the first span opened with no parent: for the CLI, the
    /// command it tracked.
    pub first_root_span: Option<String>,
    pub outcome: Option<Outcome>,
    /// `None` if the run never ended normally.
    pub session: Option<Session>,
    /// What its emissions count: its intensity's unit. `None` without an
    /// intensity, and so without emissions.
    pub unit: Option<IntensityUnit>,
    /// The epochs it was told to expect; `None` without epochs.
    pub epochs: Option<record::Epochs>,
    /// The sources it measured: its `catalog` line, if it wrote one.
    pub catalog: Option<record::Catalog>,
    /// Its settled spans, in the order they started.
    pub spans: Vec<SettledSpan>,
    /// When its last line was written.
    pub last: DateTime<Utc>,
}

/// One settled span of a run, with the times its lines were written.
#[derive(Debug, Clone, PartialEq)]
pub struct SettledSpan {
    pub id: u64,
    pub parent: Option<u64>,
    pub started: DateTime<Utc>,
    /// When it stopped; `None` if its `span_stopped` line is missing.
    pub stopped: Option<DateTime<Utc>>,
    pub settled: record::SpanSettled,
}

impl Run {
    /// How the run ended, e.g. `completed`; `None` if that was not recorded.
    pub fn ended(&self) -> Option<String> {
        self.outcome.as_ref().map(|outcome| outcome.ended.name().to_owned())
    }

    /// Whether the run wrote its `session` line.
    pub fn is_complete(&self) -> bool {
        self.session.is_some()
    }
}

/// Whether a run of project `run` belongs to `project` or to a project below it.
fn belongs(run: Option<&str>, project: &str) -> bool {
    run.is_some_and(|run| run == project || run.strip_prefix(project).is_some_and(|rest| rest.starts_with('/')))
}

/// A file that could not be read, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Unreadable {
    pub file: String,
    pub reason: String,
}

/// The complete runs, summed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Total {
    pub runs: usize,
    pub duration_s: f64,
    /// Over every run: energy is one quantity whatever the intensity.
    pub energy_kwh: f64,
    /// Over the runs with emissions, one sum per unit; empty if none had any.
    pub emissions_g: BTreeMap<IntensityUnit, f64>,
    /// Runs whose energy had no intensity to bill it against.
    pub without_emissions: usize,
}

/// The settled spans at one path, across runs.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanGroup {
    /// The names from the root down, e.g. `epoch/eval`.
    pub path: String,
    /// What its emissions count; `None` for the spans of runs without an
    /// intensity. The same path in two units is two groups.
    pub unit: Option<IntensityUnit>,
    pub count: u64,
    pub energy_kwh: f64,
    pub min_kwh: f64,
    pub max_kwh: f64,
    /// Over the spans with emissions; `None` if none had any.
    pub emissions_g: Option<f64>,
    /// Spans whose energy had no intensity to bill it against.
    pub without_emissions: u64,
}

impl SpanGroup {
    pub fn mean_kwh(&self) -> f64 {
        self.energy_kwh / self.count as f64
    }
}

impl Report {
    /// An empty report that keeps only the runs of `project` and the
    /// projects below it, or every run.
    pub fn only(project: Option<&str>) -> Report {
        Report { project: project.map(str::to_owned), ..Report::default() }
    }

    /// Adds the record read from `file`, or names it as unreadable.
    pub fn add(&mut self, file: &str, text: &str) {
        let records = match record::read(text) {
            Ok(records) => records,
            Err(reason) => {
                self.unreadable.push(Unreadable { file: file.to_owned(), reason });
                return;
            }
        };
        let unit = match unit(&records) {
            Ok(unit) => unit,
            Err(reason) => {
                self.unreadable.push(Unreadable { file: file.to_owned(), reason });
                return;
            }
        };
        let mut lines = records.into_iter();
        let Some(record::Record { at: started, line: Line::Run(header) }) = lines.next() else {
            unreachable!("read checks for the header");
        };
        if let Some(project) = &self.project
            && !belongs(header.project.as_deref(), project)
        {
            return;
        }
        let mut run = Run {
            file: file.to_owned(),
            started,
            frontend: header.frontend,
            command: header.command,
            project: header.project,
            name: header.name,
            first_root_span: None,
            outcome: None,
            session: None,
            unit,
            epochs: header.epochs,
            catalog: None,
            spans: Vec::new(),
            last: started,
        };
        let mut started_spans: HashMap<u64, (String, Option<u64>)> = HashMap::new();
        let mut opened: HashMap<u64, DateTime<Utc>> = HashMap::new();
        let mut stopped: HashMap<u64, DateTime<Utc>> = HashMap::new();
        let mut settled = 0;
        for record in lines {
            run.last = run.last.max(record.at);
            match record.line {
                Line::Catalog(catalog) => run.catalog = Some(catalog),
                Line::SpanStarted(span) => {
                    if span.parent.is_none() && run.first_root_span.is_none() {
                        run.first_root_span = Some(span.name.clone());
                    }
                    opened.insert(span.span, record.at);
                    started_spans.insert(span.span, (span.name, span.parent));
                }
                Line::SpanStopped(span) => {
                    stopped.insert(span.span, record.at);
                }
                Line::SpanSettled(span) => {
                    let path = path(&started_spans, span.span, &span.name);
                    self.settle(path, unit, (started, settled), span.energy_kwh, span.emissions_g);
                    settled += 1;
                    run.spans.push(SettledSpan {
                        id: span.span,
                        parent: started_spans.get(&span.span).and_then(|(_, parent)| *parent),
                        started: opened.get(&span.span).copied().unwrap_or(record.at),
                        stopped: stopped.get(&span.span).copied(),
                        settled: span,
                    });
                }
                Line::Outcome(outcome) => run.outcome = Some(outcome),
                Line::Session(session) => run.session = Some(session),
                _ => {}
            }
        }
        run.spans.sort_by_key(|span| (span.started, span.id));
        let at = self.runs.partition_point(|other| other.started <= run.started);
        self.runs.insert(at, run);
        self.order_spans();
    }

    /// The runs without a `session` line, left out of [Report::total].
    pub fn incomplete(&self) -> impl Iterator<Item = &Run> {
        self.runs.iter().filter(|run| !run.is_complete())
    }

    /// The complete runs' `session` lines, summed.
    pub fn total(&self) -> Total {
        let mut total = Total::default();
        for (run, session) in self.runs.iter().filter_map(|run| Some((run, run.session.as_ref()?))) {
            total.runs += 1;
            total.duration_s += session.duration_s;
            total.energy_kwh += session.energy_kwh;
            match (session.emissions_g, run.unit) {
                (Some(grams), Some(unit)) => *total.emissions_g.entry(unit).or_insert(0.0) += grams,
                // `unit` refuses emissions without an intensity.
                (Some(_), None) | (None, _) => total.without_emissions += 1,
            }
        }
        total
    }

    /// The span groups, in the order their paths were first seen, going
    /// through the runs in the order they started.
    pub fn spans(&self) -> &[SpanGroup] {
        &self.spans
    }

    fn settle(&mut self, path: String, unit: Option<IntensityUnit>, seen: (DateTime<Utc>, usize), kwh: f64, grams: Option<f64>) {
        let (spans, first) = (&mut self.spans, &mut self.first);
        let index = *self.index.entry((path.clone(), unit)).or_insert_with(|| {
            first.push(seen);
            spans.push(SpanGroup {
                path,
                unit,
                count: 0,
                energy_kwh: 0.0,
                min_kwh: f64::INFINITY,
                max_kwh: f64::NEG_INFINITY,
                emissions_g: None,
                without_emissions: 0,
            });
            spans.len() - 1
        });
        self.first[index] = self.first[index].min(seen);
        let group = &mut self.spans[index];
        group.count += 1;
        group.energy_kwh += kwh;
        group.min_kwh = group.min_kwh.min(kwh);
        group.max_kwh = group.max_kwh.max(kwh);
        match grams {
            Some(grams) => *group.emissions_g.get_or_insert(0.0) += grams,
            None => group.without_emissions += 1,
        }
    }

    /// Puts the groups in the order they were first seen.
    fn order_spans(&mut self) {
        let mut order: Vec<usize> = (0..self.spans.len()).collect();
        order.sort_by_key(|&index| self.first[index]);
        let mut spans: Vec<Option<SpanGroup>> = std::mem::take(&mut self.spans).into_iter().map(Some).collect();
        self.spans = order.iter().map(|&index| spans[index].take().expect("each group once")).collect();
        self.first = order.iter().map(|&index| self.first[index]).collect();
        for (at, group) in self.spans.iter().enumerate() {
            self.index.insert((group.path.clone(), group.unit), at);
        }
    }
}

/// What a record's emissions count: the unit of its catalog's intensities,
/// which must agree. `None` without an intensity, which a record with
/// emissions must have.
fn unit(records: &[record::Record]) -> Result<Option<IntensityUnit>, String> {
    let units: BTreeSet<IntensityUnit> = records
        .iter()
        .filter_map(|record| match &record.line {
            Line::Catalog(catalog) => Some(&catalog.sources),
            _ => None,
        })
        .flatten()
        .filter_map(|source| match source {
            record::Source::Intensity { unit, .. } => Some(*unit),
            record::Source::Power { .. } => None,
        })
        .collect();
    match units.len() {
        0 if has_emissions(records) => Err("it has emissions but no intensity to say what they count".to_owned()),
        0 => Ok(None),
        1 => Ok(units.into_iter().next()),
        _ => {
            let units: Vec<&str> = units.iter().map(|unit| unit.symbol()).collect();
            Err(format!("its intensities count different things ({}), which can't be added", units.join(", ")))
        }
    }
}

/// Whether any span or the session has emissions.
fn has_emissions(records: &[record::Record]) -> bool {
    records.iter().any(|record| match &record.line {
        Line::SpanSettled(span) => span.emissions_g.is_some(),
        Line::Session(session) => session.emissions_g.is_some(),
        _ => false,
    })
}

/// The names from the root down to `span`, joined by `/`.
fn path(started: &HashMap<u64, (String, Option<u64>)>, span: u64, name: &str) -> String {
    let mut names = vec![name];
    let mut parent = started.get(&span).and_then(|(_, parent)| *parent);
    while let Some(id) = parent
        && let Some((name, next)) = started.get(&id)
        && names.len() <= started.len()
    {
        names.push(name);
        parent = *next;
    }
    names.reverse();
    names.join("/")
}

/// One source's raw readings from a record: its samples, and the reads that
/// failed, each at the time its readout line was written.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Readings {
    pub samples: Vec<(DateTime<Utc>, f64)>,
    pub failures: Vec<(DateTime<Utc>, record::Failed)>,
}

/// Every source's [Readings] in the record `text`, by source id, samples in
/// time order. An error says why the record can't be read.
pub fn readings(text: &str) -> Result<BTreeMap<String, Readings>, String> {
    let mut found: BTreeMap<String, Readings> = BTreeMap::new();
    for record in record::read(text)? {
        let Line::Readout(readout) = record.line else { continue };
        for (source, samples) in readout.samples {
            found.entry(source).or_default().samples.extend(samples);
        }
        for (source, failed) in readout.failed {
            found.entry(source).or_default().failures.push((record.at, failed));
        }
    }
    for readings in found.values_mut() {
        readings.samples.sort_by_key(|(at, _)| *at);
    }
    Ok(found)
}
