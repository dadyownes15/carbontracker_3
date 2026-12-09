"""Reading runs back: ``report()``'s runs, spans, usage and readings."""

import dataclasses
import json
import pickle
import shutil
from datetime import datetime, timezone
from pathlib import Path

import pytest
from conftest import PINNED

from carbontracker import CarbonTracker, Domain, Fidelity, parser, report
from carbontracker.report import (
    Device, DeviceUsage, EmissionsUnit, Failure, Intensity, ReadFailure, Sample, Usage,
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
    epochs = run.epochs()
    assert len(epochs) == 3 and run.epochs_planned == 3 and not run.interrupted
    assert len({epoch.id for epoch in epochs}) == 3
    assert [epoch.started for epoch in epochs] == sorted(epoch.started for epoch in epochs)
    assert sorted(span.name for span in run.spans) == ["epoch"] * 3 + ["eval"] * 3
    for epoch in epochs:
        [child] = epoch.children
        assert child.name == "eval" and child.parent is epoch
        assert epoch.find("eval") == [child] and epoch.parent is None
    assert run.roots() == epochs
    assert run.find("eval") == [epoch.children[0] for epoch in epochs]
    assert run.epoch_durations() == [epoch.usage.duration_s for epoch in epochs]


# AC/PY-62
def test_a_run_stopped_early_says_so(tmp_path):
    tracker = CarbonTracker(epochs=3, verbose=0, log_dir=tmp_path, **PINNED)
    tracker.epoch_start()
    tracker.epoch_end()
    tracker.stop()
    run = report(tmp_path).latest()
    assert run.interrupted and run.epochs_planned == 3 and len(run.epochs()) == 1


# AC/PY-63
def test_usage_is_its_totals_and_each_devices_part(golden):
    usage = golden.usage
    cpu, gpu, ram = golden.devices()
    assert [(d.name, d.domain, d.fidelity) for d in golden.devices()] == [
        ("Apple M2 Pro", Domain.CPU, Fidelity.MEASURED),
        ("NVIDIA A100", Domain.GPU, Fidelity.MEASURED),
        ("Apple M2 Pro", Domain.RAM, Fidelity.MEASURED),
    ]
    assert usage.per_device[gpu] == DeviceUsage(0.004, 0.16, 123.0)
    assert usage.per_device[ram].emissions_g is None
    dk, se = usage.intensities
    assert (dk.name, cpu.intensity, gpu.intensity, ram.intensity) == ("grid DK-DK2", dk, se, None)
    assert usage.intensities[dk] == pytest.approx(149.01960784313724)
    assert usage.mean_power_w == pytest.approx(0.0249 * 3.6e6 / 123.0)


# AC/PY-63
def test_helpers_take_a_domain_or_a_device(golden):
    usage = golden.usage
    cpu, gpu, ram = golden.devices()
    assert golden.devices(Domain.GPU) == [gpu] and golden.device(Domain.GPU) is gpu
    assert golden.devices(Domain.ANE) == []
    with pytest.raises(ValueError, match="devices"):
        golden.device(Domain.ANE)
    assert usage.energy() == usage.energy_kwh
    assert usage.energy(Domain.GPU) == usage.energy(gpu) == pytest.approx(0.004)
    assert usage.emissions(Domain.RAM) is None and usage.emissions(gpu) == pytest.approx(0.16)
    assert usage.power(gpu) == usage.per_device[gpu].mean_power_w == pytest.approx(0.004 * 3.6e6 / 123.0)
    assert usage.of(Domain.ANE).energy_kwh == 0 and usage.of(Domain.ANE).per_device == {}
    assert list(usage.of(Domain.CPU).per_device) == [cpu]
    assert golden.epoch_energy(gpu) == [0.0, 0.0]  # not measured in either epoch
    assert golden.epoch_energy(Domain.CPU) == pytest.approx([0.0101, 0.0103])
    assert golden.epoch_power(cpu) == pytest.approx([0.0101 * 3.6e6 / 60.0, 0.0103 * 3.6e6 / 60.0])
    first = golden.epochs()[0].usage
    [only] = first.intensities
    assert first.intensities[only] == pytest.approx(1.52 / 0.0101)
    with pytest.raises(TypeError):
        usage.of("gpu")


# AC/PY-63
def test_a_report_sums_its_runs_usage_per_device(tmp_path):
    shutil.copy(GOLDEN, tmp_path / "a.ct")
    shutil.copy(GOLDEN, tmp_path / "b.ct")
    found = report(tmp_path)
    assert len(found) == 2 and list(found) == found.runs
    gpu = found.runs[0].device(Domain.GPU)
    assert found.usage.energy(gpu) == pytest.approx(0.008)
    assert found.energy() == pytest.approx(2 * 0.0249) and found.energy(Domain.GPU) == pytest.approx(0.008)
    assert found.emissions() == pytest.approx(6.4)
    assert "km travelled by car" in found.usage.equivalents()


# AC/PY-64
def test_a_run_gives_every_reading_and_failed_read(golden):
    cpu, gpu, _ = golden.devices()
    dk, se = golden.usage.intensities
    assert golden.samples() == [Sample(datetime(2025, 10, 25, 8, 12, 5, tzinfo=timezone.utc), cpu, 3.21, "W")]
    assert golden.samples(Domain.CPU) == golden.samples(cpu) == golden.samples()
    assert golden.samples(gpu) == [] and golden.samples(dk) == []
    assert [(f.source, f.failure, f.detail) for f in golden.failures(cpu)] == [
        (cpu, Failure.CRASHED, "the driver exploded")]
    assert [f.failure for f in golden.failures(dk)] == [Failure.UNAVAILABLE, Failure.TIMED_OUT]
    assert [f.at for f in golden.failures()] == sorted(f.at for f in golden.failures())


# AC/PY-64
def test_a_tracked_run_reads_its_own_samples_back(tmp_path):
    run = tracked(tmp_path)
    [device] = run.devices()
    assert device.fidelity is Fidelity.STATED
    power = run.samples(device)
    assert power and all(s.unit in ("W", "J") for s in power)
    grid = run.samples(device.intensity)
    assert grid and all(s.unit == "gCO2eq/kWh" for s in grid)
    assert len(run.samples()) == len(power) + len(grid)


# AC/PY-66
def test_an_incomplete_run_sums_its_finished_top_level_spans(tmp_path):
    shutil.copy(GOLDEN, tmp_path / "golden.ct")
    rewrite(tmp_path / "golden.ct", lambda line: None if line["kind"] == "session" else line)
    found = report(tmp_path)
    run = found.latest()
    assert not run.complete
    assert run.usage.energy() == pytest.approx(0.0101 + 0.0103)
    assert run.usage.emissions() == pytest.approx(1.52 + 1.55)
    assert run.usage.energy(Domain.CPU) == pytest.approx(0.0204)
    assert len(run.samples()) == 1
    assert found.energy() == 0 and found.usage.per_device == {}


# AC/PY-67
def test_select_reads_the_matching_runs_again(tmp_path):
    for project in ("codeq", "codeq/ablation", "paper"):
        CarbonTracker(log_dir=tmp_path, project=project, verbose=0, **PINNED).stop()
    found = report(tmp_path)
    codeq = found.select(project="codeq")
    assert sorted(run.project for run in codeq) == ["codeq", "codeq/ablation"]
    assert codeq.energy() == pytest.approx(sum(run.usage.energy() for run in codeq))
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
    ("get_avg_power_usages", "run.epoch_power(device)"),
    ("get_epoch_durations", "run.epoch_durations()"),
    ("get_early_stop", "run.interrupted"),
])
def test_the_2_4_7_log_readers_name_what_replaces_them(name, replacement):
    with pytest.raises(AttributeError) as raised:
        getattr(parser, name)
    assert replacement in str(raised.value)
    with pytest.raises(AttributeError):
        parser.no_such_thing


def test_read_back_types_pickle_and_convert(golden):
    golden.samples()  # cached readings pickle too
    clone = pickle.loads(pickle.dumps(golden))
    assert clone.usage.energy() == golden.usage.energy()
    assert len(clone.samples()) == 1 and clone.device(Domain.GPU) == golden.device(Domain.GPU)
    as_dict = dataclasses.asdict(golden)
    assert as_dict["usage"]["energy_kwh"] == golden.usage.energy_kwh
    assert "_cache" not in as_dict
    assert isinstance(golden.usage, Usage) and isinstance(golden.devices()[0], Device)
    assert isinstance(next(iter(golden.usage.intensities)), Intensity)
    assert golden.usage.emissions_unit is EmissionsUnit.CO2EQ
    assert isinstance(golden.failures()[0], ReadFailure)
    assert Domain.GPU == "gpu" and Fidelity.ASSUMED == "assumed"


def test_tables_of_rows_need_pandas(golden, tmp_path):
    pytest.importorskip("pandas")
    spans = golden.to_pandas()
    assert list(spans["name"]) == ["epoch", "epoch"]
    assert list(spans["NVIDIA A100 (gpu) energy_kwh"]) == [0.0, 0.0]
    shutil.copy(GOLDEN, tmp_path / "golden.ct")
    assert list(report(tmp_path).to_pandas()["energy_kwh"]) == [pytest.approx(0.0249)]
