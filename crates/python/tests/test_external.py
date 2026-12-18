"""External usage: sources declared once, measurements on spans, kept apart
from what was measured here (#43)."""

import json

import pytest
from conftest import PINNED

from carbontracker import CarbonTracker
from carbontracker.external import ExternalSource, Metered, Pinned, Stated, Zone


def record(log_dir):
    """The run's record, line by line."""
    [path] = log_dir.glob("*/*.ct")
    return [json.loads(line) for line in path.read_text().splitlines()]


def kinds(lines):
    return [line["kind"] for line in lines]


# AC/EXT-1, AC/EXT-36, AC/EXT-37, AC/EXT-39
def test_a_measurement_is_recorded_apart_and_summed_on_the_session_line(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        cluster = tracker.external_source("hendrix", intensity=Pinned(200.0), estimator=Metered(pue=1.5))
        with tracker.span("train") as span:
            span.external(cluster, energy_kwh=2.0, work={"gpu_hours": 4.0})
    lines = record(tmp_path)
    [source] = [line for line in lines if line["kind"] == "external_source"]
    assert source == {
        "at": source["at"],
        "kind": "external_source",
        "id": cluster.id,
        "label": "hendrix",
        "intensity": {"kind": "pinned", "g_per_kwh": 200.0},
        "estimator": {"kind": "metered", "pue": 1.5},
    }
    [entry] = [line for line in lines if line["kind"] == "external"]
    train = next(line["span"] for line in lines if line["kind"] == "span_started" and line["name"] == "train")
    assert entry["source"] == cluster.id and entry["span"] == train
    assert entry["energy_kwh"] == 3.0 and entry["emissions_g"] == 600.0
    assert (entry["energy_fidelity"], entry["intensity_fidelity"]) == ("measured", "stated")
    assert entry["work"] == [{"kind": "gpu_hours", "amount": 4.0}]
    session = lines[-1]
    assert session["kind"] == "session"
    assert session["external"]["energy_kwh"] == 3.0
    assert session["external"]["by_fidelity"] == {"measured": {"energy_kwh": 3.0, "emissions_g": 600.0}}
    # Local usage keeps its name and meaning.
    assert session["energy_kwh"] < 3.0
    order = kinds(lines)
    assert order.index("external_source") < order.index("external") < order.index("session")


# AC/EXT-42
def test_the_session_total_is_local_plus_external(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("call") as span:
            span.external("api", energy_kwh=1.0, intensity=Pinned(100.0))
    session = tracker.session
    assert session.external.energy_kwh == 1.0
    assert session.external.emissions_g == 100.0
    assert session.total.energy_kwh == pytest.approx(session.local.energy_kwh + 1.0)
    assert session.total.emissions_g == pytest.approx(session.local.emissions_g + 100.0)


# AC/EXT-42
def test_without_external_usage_the_total_is_the_local_usage(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("work"):
            pass
    session = tracker.session
    assert session.total == session.local
    assert session.external.measurements == 0
    assert "external" not in record(tmp_path)[-1]


# AC/EXT-25, AC/EXT-26
def test_a_label_declares_its_source_on_the_spot_as_stated(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("ocr") as span:
            span.external("ocr.example.com", energy_kwh=0.02)
            span.external("ocr.example.com", energy_kwh=0.03)
    lines = record(tmp_path)
    [source] = [line for line in lines if line["kind"] == "external_source"]
    assert source["estimator"] == {"kind": "stated"}
    assert "intensity" not in source
    entries = [line for line in lines if line["kind"] == "external"]
    assert [entry["source"] for entry in entries] == [source["id"]] * 2


# AC/EXT-16
def test_a_label_names_one_source():
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        first = tracker.external_source("dc", intensity=Zone("DE"))
        again = tracker.external_source("dc", intensity=Zone("DE"))
        assert first.id == again.id
        with pytest.raises(ValueError, match="already an external source"):
            tracker.external_source("dc", intensity=Zone("FR"))
        with pytest.raises(ValueError, match="already an external source"):
            tracker.external("dc", energy_kwh=1.0, intensity=Pinned(5.0))


# AC/EXT-28
def test_a_stopped_span_still_takes_usage_until_tracking_stops(tmp_path):
    tracker = CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED)
    with tracker.span("call") as span:
        pass
    span.external("api", energy_kwh=0.5)
    tracker.stop()
    with pytest.raises(RuntimeError, match="stopped"):
        span.external("api", energy_kwh=0.5)
    with pytest.raises(RuntimeError, match="stopped"):
        tracker.external_source("api")
    assert tracker.session.external.measurements == 1


# AC/EXT-18
def test_usage_recorded_on_the_session_has_no_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.external("remote", emissions_g=12.0, estimator=Stated())
    [entry] = [line for line in record(tmp_path) if line["kind"] == "external"]
    assert "span" not in entry
    assert entry["emissions_g"] == 12.0 and entry["energy_kwh"] is None
    assert entry["gaps"] == ["emissions_without_energy"]


# AC/EXT-3, AC/EXT-24
def test_a_zone_is_priced_at_its_countrys_average_as_modelled(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.external("dc", energy_kwh=1.0, intensity=Zone("DK-DK2"))
    lines = record(tmp_path)
    [source] = [line for line in lines if line["kind"] == "external_source"]
    [entry] = [line for line in lines if line["kind"] == "external"]
    assert source["intensity"]["zone"] == "DK-DK2"
    assert entry["intensity_g_per_kwh"] == source["intensity"]["g_per_kwh"] > 0
    assert (entry["energy_fidelity"], entry["intensity_fidelity"]) == ("stated", "modelled")


# AC/EXT-31, AC/EXT-32, AC/EXT-33, AC/EXT-41
def test_each_gap_is_recorded_counted_and_warned_once_per_source(tmp_path, capsys):
    with CarbonTracker(verbose=1, log_dir=tmp_path, **PINNED) as tracker:
        for _ in range(3):
            tracker.external("hendrix", energy_kwh=1.0)
        tracker.external("anthropic/claude", work={"output_tokens": 420})
    out = capsys.readouterr().out
    assert out.count("hendrix: energy without intensity, emissions not counted") == 1
    assert out.count("anthropic/claude: work without an estimator, not priced") == 1
    assert "Not included above: 3.00 kWh external (stated)" in out
    assert "external: 3 without intensity, 1 unpriced" in out
    session = tracker.session
    assert session.external.gaps == {"energy_without_intensity": 3, "work_unpriced": 1}
    assert session.external.emissions_g == 0.0
    [unpriced] = [line for line in record(tmp_path) if line["kind"] == "external" and line.get("work")]
    assert unpriced["energy_kwh"] is None
    assert unpriced["work"] == [{"kind": "output_tokens", "amount": 420.0}]


# AC/EXT-34
def test_an_estimator_with_no_intensity_is_warned_when_declared(capsys):
    with CarbonTracker(verbose=1, **PINNED) as tracker:
        tracker.external_source("hendrix", estimator=Metered(pue=1.1))
    assert "hendrix: no intensity, so its emissions will not be counted" in capsys.readouterr().out


# AC/EXT-4, AC/EXT-20, AC/EXT-21
@pytest.mark.parametrize(
    "call, message",
    [
        (lambda t: t.external_source(""), "needs a label"),
        (lambda t: t.external_source("dc", intensity=Zone("XX")), "no grid intensity is known for zone XX"),
        (lambda t: t.external_source("dc", intensity=Pinned(-1.0)), "at least zero"),
        (lambda t: t.external_source("dc", estimator=Metered(pue=0.9)), "PUE is at least 1"),
        (lambda t: t.external("dc"), "needs work, energy or emissions"),
        (lambda t: t.external("dc", energy_kwh=float("nan")), "at least zero"),
        (lambda t: t.external("dc", energy_kwh=1.0, emissions_g=1.0), "not both"),
        (lambda t: t.external("dc", emissions_g=1.0, estimator=Metered()), "takes no emissions"),
        (lambda t: t.external(t.external_source("bare"), energy_kwh=1.0), "takes no energy"),
    ],
)
def test_a_contradiction_is_refused_and_nothing_is_recorded(tmp_path, call, message):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with pytest.raises(ValueError, match=message):
            call(tracker)
    assert tracker.session.external.measurements == 0
    assert not [line for line in record(tmp_path) if line["kind"] == "external"]


def test_a_source_carries_its_intensity_and_estimator_not_the_measurement():
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        source = tracker.external_source(" dc ", intensity=Pinned(10.0), estimator=Stated())
        assert source == ExternalSource(source.id, "dc", Pinned(10.0), Stated())
        with pytest.raises(TypeError, match="belong to the source"):
            tracker.external(source, energy_kwh=1.0, intensity=Pinned(20.0))
        with pytest.raises(TypeError, match="ExternalSource or a label"):
            tracker.external(3, energy_kwh=1.0)
