//! `report(paths)`: the runs recorded under `paths`, as plain dicts, with
//! their tables, CSV and citation already written.

use std::path::PathBuf;

use carbontracker_run::presentation::{self, report as text};
use carbontracker_run::{Run, SettledSpan, SpanGroup, Total, check_project, project_folder, read_readings, read_report, record};
use pyo3::exceptions::{PyFileNotFoundError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

/// The report as a dict: `runs`, `spans`, `total`, `unreadable` and `text`.
/// With `project`, only its runs; with no paths, those linked from its
/// folder. A bad project name is a `ValueError`; a project with no folder, a
/// `FileNotFoundError`.
#[pyfunction]
#[pyo3(signature = (paths, project=None))]
pub fn report(py: Python<'_>, mut paths: Vec<PathBuf>, project: Option<String>) -> PyResult<Bound<'_, PyDict>> {
    if let Some(project) = &project {
        check_project(project).map_err(PyValueError::new_err)?;
        if paths.is_empty() {
            let folder = project_folder(project)
                .ok_or_else(|| PyFileNotFoundError::new_err("no home directory to find projects in"))?;
            if !folder.is_dir() {
                return Err(PyFileNotFoundError::new_err(format!(
                    "no runs of project {project} on this machine: {} is not there",
                    folder.display()
                )));
            }
            paths.push(folder);
        }
    }
    let read = py.detach(|| read_report(&paths, project.as_deref()))?;
    let dict = PyDict::new(py);

    let runs = PyList::empty(py);
    for run in &read.runs {
        let item = PyDict::new(py);
        item.set_item("file", &run.file)?;
        item.set_item("started", crate::convert::seconds(&run.started))?;
        item.set_item("frontend", run.frontend.name())?;
        item.set_item("project", &run.project)?;
        item.set_item("name", &run.name)?;
        item.set_item("command", &run.command)?;
        item.set_item("ended", run.ended())?;
        item.set_item("code", run.outcome.as_ref().and_then(|outcome| outcome.code))?;
        item.set_item("signal", run.outcome.as_ref().and_then(|outcome| outcome.signal))?;
        item.set_item("duration_s", run.session.as_ref().map(|session| session.duration_s))?;
        item.set_item("energy_kwh", run.session.as_ref().map(|session| session.energy_kwh))?;
        let grams = run.session.as_ref().and_then(|session| session.emissions_g);
        item.set_item("emissions_g", grams)?;
        item.set_item("emissions_unit", unit(grams, run.unit))?;
        item.set_item("complete", run.is_complete())?;
        detail(py, &item, run)?;
        runs.append(item)?;
    }
    dict.set_item("runs", runs)?;

    let spans = PyList::empty(py);
    for group in read.spans() {
        spans.append(span_group(py, group)?)?;
    }
    dict.set_item("spans", spans)?;
    dict.set_item("total", total(py, &read.total())?)?;

    let unreadable = PyList::empty(py);
    for file in &read.unreadable {
        let item = PyDict::new(py);
        item.set_item("file", &file.file)?;
        item.set_item("reason", &file.reason)?;
        unreadable.append(item)?;
    }
    dict.set_item("unreadable", unreadable)?;

    let words = PyDict::new(py);
    words.set_item("runs", text::runs(&read))?;
    words.set_item("spans", text::spans(&read))?;
    words.set_item("runs_csv", text::runs_csv(&read))?;
    words.set_item("spans_csv", text::spans_csv(&read))?;
    words.set_item("citation", text::citation(&read.total()))?;
    words.set_item("notes", text::notes(&read).iter().map(|note| presentation::note(note)).collect::<Vec<_>>())?;
    dict.set_item("text", words)?;
    Ok(dict)
}

/// Every source's raw readings in the record at `file`, by source id: its
/// `samples` as `(seconds, value)` and its `failures` as
/// `(seconds, failure, detail)`.
#[pyfunction]
pub fn readings(py: Python<'_>, file: PathBuf) -> PyResult<Bound<'_, PyDict>> {
    let found = py.detach(|| read_readings(&file))?;
    let dict = PyDict::new(py);
    for (source, readings) in found {
        let item = PyDict::new(py);
        let samples: Vec<(f64, f64)> =
            readings.samples.iter().map(|(at, value)| (crate::convert::seconds(at), *value)).collect();
        item.set_item("samples", samples)?;
        let failures: Vec<(f64, String, Option<String>)> = readings
            .failures
            .iter()
            .map(|(at, failed)| (crate::convert::seconds(at), failure(failed), failed.detail.clone()))
            .collect();
        item.set_item("failures", failures)?;
        dict.set_item(source, item)?;
    }
    Ok(dict)
}

/// A failed read's kind, from the record's vocabulary: a provider's error
/// by its own kind, a panic as `crashed`.
fn failure(failed: &record::Failed) -> String {
    use record::{Failure, ProviderError};
    let name = match (failed.failure, failed.error) {
        (Failure::Provider, Some(ProviderError::Denied)) => "denied",
        (Failure::Provider, Some(ProviderError::RateLimited)) => "rate_limited",
        (Failure::Provider, Some(ProviderError::Invalid)) => "invalid",
        (Failure::Provider, Some(ProviderError::Unavailable) | None) => "unavailable",
        (Failure::Unanswered, _) => "unanswered",
        (Failure::TimedOut, _) => "timed_out",
        (Failure::Stalled, _) => "stalled",
        (Failure::Panicked, _) => "crashed",
        (Failure::Retired, _) => "retired",
    };
    name.to_owned()
}

/// What a run's record says beyond its summary row: its epochs, sources,
/// spans and per-source usage, for `carbontracker.report`'s `Usage`.
fn detail<'py>(py: Python<'py>, item: &Bound<'py, PyDict>, run: &Run) -> PyResult<()> {
    item.set_item("epochs_planned", run.epochs.as_ref().map(|epochs| epochs.planned))?;
    item.set_item(
        "interrupted",
        run.outcome.as_ref().is_some_and(|outcome| outcome.ended == record::Ended::Interrupted),
    )?;
    item.set_item("last", crate::convert::seconds(&run.last))?;
    let sources = PyList::empty(py);
    let mut pairs = std::collections::BTreeMap::new();
    if let Some(catalog) = &run.catalog {
        for source in &catalog.sources {
            sources.append(catalog_source(py, source)?)?;
        }
        pairs.clone_from(&catalog.pairs);
    }
    item.set_item("sources", sources)?;
    item.set_item("pairs", pairs)?;
    let spans = PyList::empty(py);
    for span in &run.spans {
        spans.append(settled_span(py, span)?)?;
    }
    item.set_item("spans", spans)?;
    match &run.session {
        Some(session) => {
            item.set_item("per_source", per_source(py, &session.per_source)?)?;
            let means = PyDict::new(py);
            for intensity in &session.intensities {
                means.set_item(&intensity.source, intensity.mean_g_per_kwh)?;
            }
            item.set_item("intensity_means", means)?;
        }
        None => {
            item.set_item("per_source", py.None())?;
            item.set_item("intensity_means", PyDict::new(py))?;
        }
    }
    Ok(())
}

fn catalog_source<'py>(py: Python<'py>, source: &record::Source) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("id", source.id())?;
    dict.set_item("provider", source.provider())?;
    dict.set_item("fidelity", fidelity(source.fidelity()))?;
    match source {
        record::Source::Power { device, domain, unit, .. } => {
            dict.set_item("role", "power")?;
            dict.set_item("name", device)?;
            dict.set_item("domain", domain_name(*domain))?;
            let unit = match unit {
                record::PowerUnit::Watts => "W",
                record::PowerUnit::Joules => "J",
            };
            dict.set_item("unit", unit)?;
        }
        record::Source::Intensity { location, unit, provider, .. } => {
            dict.set_item("role", "intensity")?;
            let place = location.as_ref().map_or_else(|| provider.clone(), grid);
            dict.set_item("name", format!("grid {place}"))?;
            dict.set_item("domain", py.None())?;
            dict.set_item("unit", emissions_unit(*unit))?;
        }
    }
    Ok(dict)
}

fn settled_span<'py>(py: Python<'py>, span: &SettledSpan) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("id", span.id)?;
    dict.set_item("name", &span.settled.name)?;
    dict.set_item("parent", span.parent)?;
    dict.set_item("started", crate::convert::seconds(&span.started))?;
    dict.set_item("stopped", span.stopped.as_ref().map(crate::convert::seconds))?;
    dict.set_item("duration_s", span.settled.duration_s)?;
    dict.set_item("energy_kwh", span.settled.energy_kwh)?;
    dict.set_item("emissions_g", span.settled.emissions_g)?;
    dict.set_item("per_source", per_source(py, &span.settled.per_source)?)?;
    Ok(dict)
}

fn per_source<'py>(
    py: Python<'py>,
    usages: &std::collections::BTreeMap<String, record::Usage>,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (id, usage) in usages {
        let item = PyDict::new(py);
        item.set_item("energy_kwh", usage.energy_kwh)?;
        item.set_item("emissions_g", usage.emissions_g)?;
        dict.set_item(id, item)?;
    }
    Ok(dict)
}

fn fidelity(fidelity: record::Fidelity) -> &'static str {
    match fidelity {
        record::Fidelity::Measured => "measured",
        record::Fidelity::Stated => "stated",
        record::Fidelity::Modelled => "modelled",
        record::Fidelity::Assumed => "assumed",
    }
}

fn domain_name(domain: record::Domain) -> &'static str {
    match domain {
        record::Domain::Cpu => "cpu",
        record::Domain::Gpu => "gpu",
        record::Domain::Ram => "ram",
        record::Domain::Ane => "ane",
        record::Domain::System => "system",
    }
}

/// What grams billed at an intensity in `unit` count, e.g. `gCO2eq`.
fn emissions_unit(unit: record::IntensityUnit) -> String {
    presentation::unit::grams(text::unit(unit)).to_owned()
}

/// A grid location for people, e.g. `DK-DK2` or `world average`.
fn grid(location: &record::Grid) -> String {
    match location {
        record::Grid::Zone(zone) => zone.clone(),
        record::Grid::Country(country) => country.clone(),
        record::Grid::Coordinates([latitude, longitude]) => format!("{latitude:.2}, {longitude:.2}"),
        record::Grid::DataCenter { provider, region } => format!("{provider} {region}"),
        record::Grid::Global => "world average".to_owned(),
    }
}

/// What `grams` of CO2eq is equivalent to, as `{unit: amount}`.
#[pyfunction]
pub fn equivalents(py: Python<'_>, grams: f64) -> PyResult<Bound<'_, PyDict>> {
    let dict = PyDict::new(py);
    for (amount, unit) in presentation::equivalents(grams) {
        dict.set_item(unit, amount)?;
    }
    Ok(dict)
}

/// What `grams` counts, e.g. `gCO2eq`; `None` without them.
fn unit(grams: Option<f64>, counts: Option<record::IntensityUnit>) -> Option<String> {
    let unit = text::emissions_unit(grams, counts);
    (!unit.is_empty()).then_some(unit)
}

fn span_group<'py>(py: Python<'py>, group: &SpanGroup) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("path", &group.path)?;
    dict.set_item("count", group.count)?;
    dict.set_item("energy_kwh", group.energy_kwh)?;
    dict.set_item("mean_kwh", group.mean_kwh())?;
    dict.set_item("min_kwh", group.min_kwh)?;
    dict.set_item("max_kwh", group.max_kwh)?;
    dict.set_item("emissions_g", group.emissions_g)?;
    dict.set_item("emissions_unit", unit(group.emissions_g, group.unit))?;
    dict.set_item("without_emissions", group.without_emissions)?;
    Ok(dict)
}

fn total<'py>(py: Python<'py>, total: &Total) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("runs", total.runs)?;
    dict.set_item("duration_s", total.duration_s)?;
    dict.set_item("energy_kwh", total.energy_kwh)?;
    let emissions = PyDict::new(py);
    for (&counts, grams) in &total.emissions_g {
        emissions.set_item(presentation::unit::grams(text::unit(counts)), grams)?;
    }
    dict.set_item("emissions_g", emissions)?;
    dict.set_item("without_emissions", total.without_emissions)?;
    Ok(dict)
}
