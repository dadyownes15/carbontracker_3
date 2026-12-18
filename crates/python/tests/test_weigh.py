"""Spans that share a device by the work they mark, always pinned (see conftest).

The shares themselves are checked in the engine, driven one input at a time
(`crates/engine/src/state/tests.rs`). Here only what the Python side decides
is checked, from the run's record, so nothing depends on timing: which kind
reaches the engine for each way a span opens, and what `weigh` accepts.
"""

import json

import pytest
from conftest import PINNED

from carbontracker import CarbonTracker


def settled(log_dir):
    """Each settled span in the record, in settling order, as (name, warning kinds)."""
    [path] = log_dir.glob("*/*.ct")
    lines = [json.loads(line) for line in path.read_text().splitlines()]
    return [
        (line["name"], [warning["kind"] for warning in line["warnings"]])
        for line in lines
        if line["kind"] == "span_settled"
    ]


# AC/PY-88
# AC/PROF-58
def test_siblings_weighing_different_kinds_share_evenly_and_warn(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("outer") as outer:
            requests = tracker.span("requests", outer, weigh="tokens").start()
            batches = tracker.span("batches", outer, weigh="batches").start()
            requests.mark("tokens", 300)
            batches.mark("batches", 2)
            requests.stop()
            batches.stop()

    warned = dict(settled(tmp_path))
    assert "mixed_work" in warned["requests"]
    assert "mixed_work" in warned["batches"]
    assert "mixed_work" not in warned["outer"]


# AC/PY-88
# AC/PROF-58
def test_siblings_weighing_one_kind_raise_no_warning(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("outer") as outer:
            first = tracker.span("first", outer, weigh="tokens").start()
            second = tracker.span("second", outer, weigh="tokens").start()
            first.mark("tokens", 300)
            second.mark("tokens", 100)
            first.stop()
            second.stop()

    for name, warnings in settled(tmp_path):
        assert "mixed_work" not in warnings and "work_at_start" not in warnings, name


# AC/PY-88
def test_a_spans_kind_holds_for_each_with_call_and_start(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("outer") as outer:
            other = tracker.span("other", outer, weigh="batches").start()
            weighed = tracker.span("weighed", outer, weigh="tokens")

            with weighed as running:
                running.mark("tokens", 1)

            @weighed
            def step():
                tracker.mark("tokens", 1)

            step()
            weighed.start().stop({"tokens": 1})
            other.stop()

    runs = [warnings for name, warnings in settled(tmp_path) if name == "weighed"]
    assert len(runs) == 3
    assert all("mixed_work" in warnings for warnings in runs), runs


# AC/PY-89
def test_weigh_names_a_kind_of_work(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with pytest.raises(TypeError, match="weigh names a kind of work"):
            tracker.span("bad", weigh=5)
        with pytest.raises(ValueError, match="cannot be empty"):
            tracker.span("bad", weigh="")
        assert tracker.span("good", weigh="tokens").weigh == "tokens"
        assert tracker.span("plain").weigh is None
