"""External usage: sources declared once, measurements on spans, kept apart
from what was measured here (#43)."""

import json

import pytest
from conftest import PINNED

from carbontracker import CarbonTracker
from carbontracker.external import (
    Estimate,
    ExternalSource,
    Pinned,
    Tokens,
    Zone,
    estimator,
    list_estimators,
)


def record(log_dir):
    """The run's record, line by line."""
    [path] = log_dir.glob("*/*.ct")
    return [json.loads(line) for line in path.read_text().splitlines()]


def kinds(lines):
    return [line["kind"] for line in lines]


class PerOutputToken:
    """1 Wh per thousand output tokens for the labels it covers, ±50%."""

    name, version, input_type = "per-output-token", "1", Tokens

    def __init__(self, covers=("llm",)):
        self.covers = covers
        self.calls = []

    def estimate(self, label, inputs):
        self.calls.append((label, inputs))
        if label not in self.covers:
            return Estimate(energy_kwh=None)
        kwh = inputs.output / 1_000_000
        return Estimate(energy_kwh=kwh, low_kwh=kwh * 0.5, high_kwh=kwh * 1.5)


# AC/EXT-1, AC/EXT-8, AC/EXT-36, AC/EXT-37, AC/EXT-39
def test_a_measurement_is_recorded_apart_and_summed_on_the_session_line(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        cluster = tracker.external_source("hendrix", intensity=Pinned(200.0), measured=True)
        with tracker.span("train") as span:
            span.external(cluster, energy_kwh=2.0)
    lines = record(tmp_path)
    [source] = [line for line in lines if line["kind"] == "external_source"]
    assert source == {
        "at": source["at"],
        "kind": "external_source",
        "id": cluster.id,
        "label": "hendrix",
        "intensity": {"kind": "pinned", "g_per_kwh": 200.0},
        "energy": {"kind": "given", "measured": True},
    }
    [entry] = [line for line in lines if line["kind"] == "external"]
    train = next(line["span"] for line in lines if line["kind"] == "span_started" and line["name"] == "train")
    assert entry["source"] == cluster.id and entry["span"] == train
    assert entry["energy_kwh"] == 2.0 and entry["emissions_g"] == 400.0
    assert (entry["energy_fidelity"], entry["intensity_fidelity"]) == ("measured", "stated")
    session = lines[-1]
    assert session["kind"] == "session"
    assert session["external"]["energy_kwh"] == 2.0
    assert session["external"]["by_fidelity"] == {"measured": {"energy_kwh": 2.0, "emissions_g": 400.0}}
    # Local usage keeps its name and meaning, and the tracker's PUE is not
    # applied to external energy.
    assert session["energy_kwh"] < 2.0
    order = kinds(lines)
    assert order.index("external_source") < order.index("external") < order.index("session")


# AC/EXT-7, AC/EXT-10, AC/EXT-24
def test_an_estimator_turns_inputs_into_modelled_energy_with_its_range(tmp_path):
    per_token = PerOutputToken()
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        model = tracker.external_source("llm", intensity=Pinned(400.0), estimator=per_token)
        with tracker.span("call") as span:
            span.external(model, inputs=Tokens(input=3100, output=500, latency_s=2.5))
    assert per_token.calls == [("llm", Tokens(input=3100, output=500, latency_s=2.5))]
    lines = record(tmp_path)
    [source] = [line for line in lines if line["kind"] == "external_source"]
    assert source["energy"] == {"kind": "estimated", "name": "per-output-token", "version": "1"}
    [entry] = [line for line in lines if line["kind"] == "external"]
    assert entry["inputs"] == {
        "type": "tokens", "input": 3100.0, "output": 500.0, "cache_write": 0.0, "cache_read": 0.0, "latency_s": 2.5
    }
    assert entry["energy_kwh"] == pytest.approx(0.0005)
    assert (entry["energy_low_kwh"], entry["energy_high_kwh"]) == pytest.approx((0.00025, 0.00075))
    assert entry["emissions_g"] == pytest.approx(0.2)
    assert entry["energy_fidelity"] == "modelled"
    assert tracker.session.external.by_fidelity["modelled"].energy_kwh == pytest.approx(0.0005)


# AC/EXT-13, AC/EXT-32
def test_a_label_the_estimator_does_not_cover_is_kept_unestimated(tmp_path, capsys):
    with CarbonTracker(verbose=1, log_dir=tmp_path, **PINNED) as tracker:
        model = tracker.external_source("other", intensity=Pinned(1.0), estimator=PerOutputToken())
        tracker.external(model, inputs=Tokens(output=10))
    assert "other: inputs not estimated, energy not counted" in capsys.readouterr().out
    assert tracker.session.external.gaps == {"unestimated": 1}


# AC/EXT-10
def test_one_estimator_object_serves_many_sources_and_another_with_its_id_is_refused():
    per_token = PerOutputToken()
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        tracker.external_source("a", estimator=per_token)
        tracker.external_source("b", estimator=per_token)
        with pytest.raises(ValueError, match="already in use"):
            tracker.external_source("c", estimator=PerOutputToken())


# AC/EXT-10
def test_no_estimator_ships_yet():
    assert list_estimators() == []
    with pytest.raises(ValueError, match="no estimator llm-tokens"):
        estimator("llm-tokens")
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        with pytest.raises(ValueError, match="no estimator llm-tokens"):
            tracker.external_source("anthropic/claude", estimator="llm-tokens")


# AC/EXT-10
def test_an_estimators_exception_reaches_the_caller():
    class Broken(PerOutputToken):
        def estimate(self, label, inputs):
            raise ZeroDivisionError("no")

    with CarbonTracker(verbose=0, **PINNED) as tracker:
        model = tracker.external_source("llm", estimator=Broken())
        with pytest.raises(ZeroDivisionError):
            tracker.external(model, inputs=Tokens(output=1))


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
def test_a_label_declares_its_source_on_the_spot_as_given_and_stated(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("ocr") as span:
            span.external("ocr.example.com", energy_kwh=0.02)
            span.external("ocr.example.com", energy_kwh=0.03)
    lines = record(tmp_path)
    [source] = [line for line in lines if line["kind"] == "external_source"]
    assert source["energy"] == {"kind": "given", "measured": False}
    assert "intensity" not in source
    entries = [line for line in lines if line["kind"] == "external"]
    assert [entry["source"] for entry in entries] == [source["id"]] * 2
    assert {entry["energy_fidelity"] for entry in entries} == {"stated"}


# AC/EXT-16
def test_a_label_names_one_source():
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        first = tracker.external_source("dc", intensity=Zone("DE"))
        again = tracker.external_source("dc", intensity=Zone("DE"))
        assert first.id == again.id
        with pytest.raises(ValueError, match="already an external source"):
            tracker.external_source("dc", intensity=Zone("FR"))
        with pytest.raises(ValueError, match="already an external source"):
            tracker.external_source("dc", intensity=Zone("DE"), measured=True)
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
        tracker.external("remote", emissions_g=12.0)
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
        tracker.external("anthropic/claude", inputs=Tokens(output=420))
    out = capsys.readouterr().out
    assert out.count("hendrix: energy without intensity, emissions not counted") == 1
    assert out.count("anthropic/claude: inputs not estimated, energy not counted") == 1
    assert "Not included above: 3.00 kWh external (stated)" in out
    assert "external: 3 without intensity, 1 unestimated" in out
    session = tracker.session
    assert session.external.gaps == {"energy_without_intensity": 3, "unestimated": 1}
    assert session.external.emissions_g == 0.0
    [unestimated] = [line for line in record(tmp_path) if line["kind"] == "external" and "inputs" in line]
    assert unestimated["energy_kwh"] is None
    assert unestimated["inputs"]["output"] == 420.0


# AC/EXT-34
def test_a_declared_source_with_no_intensity_is_warned_when_declared(capsys):
    with CarbonTracker(verbose=1, **PINNED) as tracker:
        tracker.external_source("hendrix", measured=True)
    assert "hendrix: no intensity, so its emissions will not be counted" in capsys.readouterr().out


# AC/EXT-4, AC/EXT-20, AC/EXT-21
@pytest.mark.parametrize(
    "call, message",
    [
        (lambda t: t.external_source(""), "needs a label"),
        (lambda t: t.external_source("dc", intensity=Zone("XX")), "no grid intensity is known for zone XX"),
        (lambda t: t.external_source("dc", intensity=Pinned(-1.0)), "at least zero"),
        (lambda t: t.external("dc"), "needs inputs, energy or emissions"),
        (lambda t: t.external("dc", energy_kwh=float("nan")), "at least zero"),
        (lambda t: t.external("dc", energy_kwh=1.0, emissions_g=1.0), "not both"),
        (lambda t: t.external("dc", inputs=Tokens(output=-1)), "at least zero"),
        (lambda t: t.external("llm", energy_kwh=1.0, estimator=PerOutputToken()), "takes no energy"),
        (lambda t: t.external("llm", emissions_g=1.0, estimator=PerOutputToken()), "takes no emissions"),
    ],
)
def test_a_contradiction_is_refused_and_nothing_is_recorded(tmp_path, call, message):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with pytest.raises(ValueError, match=message):
            call(tracker)
    assert tracker.session.external.measurements == 0
    assert not [line for line in record(tmp_path) if line["kind"] == "external"]


def test_a_source_carries_its_intensity_and_energy_not_the_measurement():
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        source = tracker.external_source(" dc ", intensity=Pinned(10.0), measured=True)
        assert source == ExternalSource(source.id, "dc", Pinned(10.0), None, True)
        with pytest.raises(TypeError, match="belong to the source"):
            tracker.external(source, energy_kwh=1.0, intensity=Pinned(20.0))
        with pytest.raises(TypeError, match="belong to the source"):
            tracker.external(source, energy_kwh=1.0, measured=True)
        with pytest.raises(TypeError, match="ExternalSource or a label"):
            tracker.external(3, energy_kwh=1.0)
        with pytest.raises(TypeError, match="input type such as Tokens"):
            tracker.external(source, inputs={"output": 1})
        with pytest.raises(TypeError, match="lacks name"):
            tracker.external_source("x", estimator=object())
