"""Reading runs back: ``report()``'s runs, spans, usage and readings."""

import dataclasses
import json
import pickle
import shutil
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pytest
from conftest import PINNED

from carbontracker import CarbonTracker, Domain, Fidelity, parser, report
from carbontracker.report import (
    Device, EmissionsUnit, Failure, Intensity, ReadFailure, Sample, Series, Unit, Usage,
)

GOLDEN = Path(__file__).resolve().parents[2] / "run" / "tests" / "fixtures" / "records" / "v1" / "golden.jsonl"


@pytest.fixture
def golden(tmp_path):
    """The format-1 fixture's run: an Apple M2 Pro's cpu and ram, an A100, two grids."""
    shutil.copy(GOLDEN, tmp_path / "golden.ct")
    return report(tmp_path).latest()


def rewrite(path, change):
    lines = [change(json.loads(line)) for line in path.read_text().splitlines()]
    path.write_text("".join(json.dumps(line) + "\n" for line in lines if line is not None))


def tracked(log_dir, epochs=2):
    """A pinned run of ``epochs`` epochs, each with an ``eval`` span inside."""
    tracker = CarbonTracker(epochs=epochs, verbose=0, log_dir=log_dir, **PINNED)
    for _ in range(epochs):
        tracker.epoch_start()
        with tracker.span("eval"):
            pass
        tracker.epoch_end()
    tracker.stop()
    return report(log_dir).latest()


# AC/PY-62
def test_epochs_are_the_spans_named_epoch_each_its_own(tmp_path):
    run = tracked(tmp_path, epochs=3)
    assert len(run.epochs) == 3 and run.epochs_planned == 3 and not run.interrupted
    assert len({epoch.id for epoch in run.epochs}) == 3
    assert [epoch.started for epoch in run.epochs] == sorted(epoch.started for epoch in run.epochs)
    assert sorted(span.name for span in run.spans) == ["epoch"] * 3 + ["eval"] * 3
    for epoch in run.epochs:
        [child] = epoch.children
        assert child.name == "eval" and child.parent is epoch
        assert epoch.find("eval") == [child] and epoch.parent is None
    assert run.roots == run.epochs
    assert run.find("eval") == [epoch.children[0] for epoch in run.epochs]


# AC/PY-62
def test_a_run_stopped_early_says_so(tmp_path):
    tracker = CarbonTracker(epochs=3, verbose=0, log_dir=tmp_path, **PINNED)
    tracker.epoch_start()
    tracker.epoch_end()
    tracker.stop()
    run = report(tmp_path).latest()
    assert run.interrupted and run.epochs_planned == 3 and len(run.epochs) == 1


# AC/PY-63
def test_usage_slices_by_domain_device_and_intensity(golden):
    usage = golden.usage
    cpu, gpu, ram = usage.devices
    assert [(d.name, d.domain, d.fidelity, d.unit) for d in usage.devices] == [
        ("Apple M2 Pro", Domain.CPU, Fidelity.MEASURED, Unit.WATTS),
        ("NVIDIA A100", Domain.GPU, Fidelity.MEASURED, Unit.WATTS),
        ("Apple M2 Pro", Domain.RAM, Fidelity.MEASURED, Unit.WATTS),
    ]
    dk, se = usage.intensities
    assert (dk.name, gpu.intensity, ram.intensity) == ("grid DK-DK2", se, None)
    assert usage.of(Domain.GPU).energy_kwh == pytest.approx(0.004)
    assert usage.of(gpu).devices == [gpu] and usage.of("NVIDIA A100").energy_kwh == pytest.approx(0.004)
    assert usage.of(Domain.ANE).energy_kwh == 0 and usage.of(Domain.ANE).devices == []
    assert usage.of(dk).devices == [cpu]
    assert usage.of(dk).intensity_g_per_kwh == pytest.approx(149.01960784313724)
    assert usage.of(ram).emissions_g is None
    assert {d: u.energy_kwh for d, u in usage.by_device().items()} == pytest.approx({cpu: 0.0204, gpu: 0.004, ram: 0.0005})
    assert list(usage.by_domain()) == [Domain.CPU, Domain.GPU, Domain.RAM]
    assert usage.mean_power_w == pytest.approx(0.0249 * 3.6e6 / 123.0)
    with pytest.raises(ValueError, match="cpu, ram"):
        usage.of("Apple M2 Pro")
    with pytest.raises(KeyError):
        golden.epochs[0].usage.of(gpu)  # not measured in that epoch
    assert golden.epochs[0].usage.of(cpu).mean_power_w == pytest.approx(0.0101 * 3.6e6 / 60.0)


# AC/PY-63
def test_a_report_sums_its_runs_usage_per_device(tmp_path):
    shutil.copy(GOLDEN, tmp_path / "a.ct")
    rewrite_at = tmp_path / "b.ct"
    shutil.copy(GOLDEN, rewrite_at)
    found = report(tmp_path)
    assert len(found) == 2 and [run for run in found] == found.runs
    gpu = found.runs[0].usage.devices[1]
    assert found.usage.of(gpu).energy_kwh == pytest.approx(0.008)
    assert found.usage.energy_kwh == pytest.approx(2 * 0.0249)
    assert found.usage.emissions_g == pytest.approx(6.4)
    assert "km travelled by car" in found.usage.equivalents()


# AC/PY-64
def test_readings_come_from_the_usage_over_its_window(golden):
    cpu, gpu, _ = golden.usage.devices
    dk, se = golden.usage.intensities
    first, second = golden.epochs
    assert list(golden.usage.series(cpu)) == [Sample(datetime(2025, 10, 25, 8, 12, 5, tzinfo=timezone.utc), 3.21)]
    assert golden.usage.series(cpu).unit is Unit.WATTS
    assert len(first.usage.series(cpu)) == 1 and len(second.usage.series(cpu)) == 0
    assert [(f.failure, f.detail) for f in golden.usage.failures(cpu)] == [(Failure.CRASHED, "the driver exploded")]
    assert [f.failure for f in golden.usage.failures(dk)] == [Failure.UNAVAILABLE, Failure.TIMED_OUT]
    assert [f.failure for f in first.usage.failures("grid DK-DK2")] == [Failure.UNAVAILABLE, Failure.TIMED_OUT]
    assert golden.usage.series(dk).unit is Unit.GCO2EQ_PER_KWH and len(golden.usage.series(dk)) == 0
    assert len(golden.usage.series(gpu)) == 0
    with pytest.raises(KeyError):
        first.usage.series(gpu)


# AC/PY-64
def test_a_tracked_run_reads_its_own_samples_back(tmp_path):
    run = tracked(tmp_path)
    [device] = run.usage.devices
    assert device.fidelity is Fidelity.STATED and device.domain in Domain
    series = run.usage.series(device)
    assert len(series) > 0 and all(isinstance(sample.at, datetime) for sample in series)
    assert len(run.usage.series(device.intensity)) > 0


# AC/PY-65
def test_power_turns_energy_totals_into_watts():
    t0 = datetime(2026, 1, 1, tzinfo=timezone.utc)
    totals = Series(Unit.JOULES, [Sample(t0, 0.0), Sample(t0 + timedelta(seconds=2), 100.0),
                                  Sample(t0 + timedelta(seconds=4), 140.0)])
    assert list(totals.power()) == [Sample(t0 + timedelta(seconds=1), 50.0), Sample(t0 + timedelta(seconds=3), 20.0)]
    watts = Series(Unit.WATTS, [Sample(t0, 5.0)])
    assert watts.power() is watts
    assert len(totals.between(t0, t0 + timedelta(seconds=2))) == 2
    with pytest.raises(ValueError):
        Series(Unit.GCO2EQ_PER_KWH, []).power()


# AC/PY-66
def test_an_incomplete_run_sums_its_finished_top_level_spans(tmp_path):
    shutil.copy(GOLDEN, tmp_path / "golden.ct")
    rewrite(tmp_path / "golden.ct", lambda line: None if line["kind"] == "session" else line)
    found = report(tmp_path)
    run = found.latest()
    assert not run.complete
    assert run.usage.energy_kwh == pytest.approx(0.0101 + 0.0103)
    assert run.usage.emissions_g == pytest.approx(1.52 + 1.55)
    assert run.usage.of(run.usage.devices[0]).energy_kwh == pytest.approx(0.0204)
    assert len(run.usage.series(run.usage.devices[0])) == 1
    assert found.usage.energy_kwh == 0 and found.usage.devices == []


# AC/PY-67
def test_select_reads_the_matching_runs_again(tmp_path):
    for project in ("codeq", "codeq/ablation", "paper"):
        CarbonTracker(log_dir=tmp_path, project=project, verbose=0, **PINNED).stop()
    found = report(tmp_path)
    codeq = found.select(project="codeq")
    assert sorted(run.project for run in codeq) == ["codeq", "codeq/ablation"]
    assert codeq.usage.energy_kwh == pytest.approx(sum(run.usage.energy_kwh for run in codeq))
    assert "Total (2 runs)" in str(codeq)
    assert len(found.select(complete=False)) == 0
    assert len(found.select(project="nothing")) == 0
    assert found.latest() is max(found.runs, key=lambda run: run.started)


def test_latest_of_no_runs_raises(tmp_path):
    with pytest.raises(LookupError):
        report(tmp_path).latest()


# AC/PY-68
@pytest.mark.parametrize("name, replacement", [
    ("parse_all_logs", "report(log_dir).runs"),
    ("parse_logs", "latest()"),
    ("get_avg_power_usages", "mean_power_w"),
    ("get_early_stop", "run.interrupted"),
])
def test_the_2_4_7_log_readers_name_what_replaces_them(name, replacement):
    with pytest.raises(AttributeError, match=replacement.replace("(", r"\(").replace(")", r"\)")):
        getattr(parser, name)
    with pytest.raises(AttributeError):
        parser.no_such_thing


def test_read_back_types_pickle_and_convert(golden):
    clone = pickle.loads(pickle.dumps(golden))
    assert clone.usage.energy_kwh == golden.usage.energy_kwh
    assert len(clone.usage.series(clone.usage.devices[0])) == 1
    as_dict = dataclasses.asdict(golden)
    assert as_dict["usage"]["energy_kwh"] == golden.usage.energy_kwh
    assert "_windows" not in as_dict["usage"]
    json.dumps(as_dict, default=str)
    assert isinstance(golden.usage, Usage) and isinstance(golden.usage.devices[0], Device)
    assert isinstance(golden.usage.intensities[0], Intensity)
    assert golden.usage.emissions_unit is EmissionsUnit.CO2EQ
    assert isinstance(golden.usage.failures(golden.usage.devices[0])[0], ReadFailure)
    assert Domain.GPU == "gpu" and Fidelity.ASSUMED == "assumed"


def test_tables_of_rows_need_pandas(golden, tmp_path):
    pandas = pytest.importorskip("pandas")
    spans = golden.to_pandas()
    assert list(spans["name"]) == ["epoch", "epoch"]
    assert "NVIDIA A100 (gpu) energy_kwh" in spans.columns
    assert len(report(GOLDEN.parent).to_pandas()) == 0  # .jsonl is not a run file
    shutil.copy(GOLDEN, tmp_path / "golden.ct")
    assert list(report(tmp_path).to_pandas()["energy_kwh"]) == [pytest.approx(0.0249)]
    series = golden.usage.series(golden.usage.devices[0]).to_pandas()
    assert list(series.columns) == ["at", "value"]
    assert isinstance(series, pandas.DataFrame)
