"""Marking the span running here from anywhere, one kind or several (#73)."""

import asyncio
import json
import os
import signal
import threading
import time

import pytest
from conftest import PINNED

import carbontracker.tracker
from carbontracker import CarbonTracker


def record(log_dir):
    """The run's record, line by line."""
    [path] = log_dir.glob("*/*.ct")
    return [json.loads(line) for line in path.read_text().splitlines()]


def span_ids(lines):
    """Each started span's id by name; names are unique in these tests."""
    return {line["name"]: line["span"] for line in lines if line["kind"] == "span_started"}


def marks(lines):
    """Each mark as (span id, [(kind, amount), ...])."""
    return [
        (line["span"], [(entry["kind"], entry["amount"]) for entry in line["work"]])
        for line in lines
        if line["kind"] == "marked"
    ]


# AC/PY-76
def test_a_decorated_function_marks_its_own_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("step")
        def step(batch):
            tracker.mark("samples", len(batch))
            tracker.mark("steps")

        with tracker.span("outer"):
            step([1, 2, 3])

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert marks(lines) == [(ids["step"], [("samples", 3.0)]), (ids["step"], [("steps", 1.0)])]


# AC/PY-76
def test_a_nested_helper_marks_the_innermost_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        def helper():
            tracker.mark("tokens", 7)

        with tracker.span("parent"):
            helper()
            with tracker.span("child"):
                helper()
            helper()

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert [span for span, _ in marks(lines)] == [ids["parent"], ids["child"], ids["parent"]]


# AC/PY-76
def test_with_no_span_running_the_open_epoch_is_marked(tmp_path):
    with CarbonTracker(epochs=1, verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.epoch_start()
        tracker.mark("samples", 64)
        tracker.epoch_end()

    lines = record(tmp_path)
    assert marks(lines) == [(span_ids(lines)["epoch"], [("samples", 64.0)])]


# AC/PY-76
# AC/PY-77
def test_threads_each_mark_their_own_innermost_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        both_open = threading.Barrier(2)
        seen = {}

        def work(name):
            with tracker.span(name) as span:
                both_open.wait(timeout=10)  # both spans run at once
                seen[name] = tracker.current_span() is span
                tracker.mark(name)

        threads = [threading.Thread(target=work, args=(name,)) for name in ("t0", "t1")]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()

    assert seen == {"t0": True, "t1": True}
    lines = record(tmp_path)
    ids = span_ids(lines)
    assert sorted(marks(lines)) == sorted([(ids["t0"], [("t0", 1.0)]), (ids["t1"], [("t1", 1.0)])])


# AC/PY-76
# AC/PY-77
def test_tasks_each_mark_their_own_innermost_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        seen = {}

        async def work(name, both_open):
            with tracker.span(name) as span:
                # a0 waits inside its span until a1 is inside its own.
                if name == "a1":
                    both_open.set()
                else:
                    await both_open.wait()
                await asyncio.sleep(0)
                seen[name] = tracker.current_span() is span
                tracker.mark(name)

        async def main():
            both_open = asyncio.Event()
            await asyncio.gather(work("a0", both_open), work("a1", both_open))

        asyncio.run(main())

    assert seen == {"a0": True, "a1": True}
    lines = record(tmp_path)
    ids = span_ids(lines)
    assert sorted(marks(lines)) == sorted([(ids["a0"], [("a0", 1.0)]), (ids["a1"], [("a1", 1.0)])])


# AC/PY-17
# AC/PY-78
def test_a_dict_mark_is_one_cut_with_every_kind(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("by-handle") as span:
            span.mark({"samples": 64, "tokens": 900})

        @tracker.span("decorated")
        def decorated():
            tracker.mark({"batches": 1, "samples": 32})

        decorated()

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert marks(lines) == [
        (ids["by-handle"], [("samples", 64.0), ("tokens", 900.0)]),
        (ids["decorated"], [("batches", 1.0), ("samples", 32.0)]),
    ]


# AC/PY-17
def test_a_mark_is_a_kind_or_a_dict():
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        with tracker.span("x") as span:
            for mark in (span.mark, tracker.mark):
                with pytest.raises(TypeError, match="dict of kinds"):
                    mark(["samples"])
        with pytest.raises(TypeError, match="dict of kinds"):
            tracker.mark(3)  # refused even with nothing to mark


# AC/PY-77
def test_current_span_is_none_with_no_span_running():
    with CarbonTracker(epochs=1, verbose=0, **PINNED) as tracker:
        assert tracker.current_span() is None
        tracker.epoch_start()
        assert tracker.current_span() is None  # the epoch is no RunningSpan
        with tracker.span("x") as span:
            assert tracker.current_span() is span
            by_hand = tracker.span("by-hand").start()  # started, not entered: not running here
            assert tracker.current_span() is span
            by_hand.stop()
        assert tracker.current_span() is None
        tracker.epoch_end()
    assert tracker.current_span() is None


# AC/PY-76
# AC/PY-79
def test_mark_with_nothing_running_or_after_the_stop_does_nothing(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.mark("samples", 64)
        tracker.mark({"samples": 1, "tokens": 2})
    tracker.mark("samples", 64)

    assert marks(record(tmp_path)) == []


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
@pytest.mark.filterwarnings("ignore:This process .* is multi-threaded:DeprecationWarning")
# AC/PY-79
def test_mark_in_a_forked_child_does_nothing(tmp_path):
    with CarbonTracker(epochs=1, verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.epoch_start()  # open in the child too, which has the tracker's state
        pid = os.fork()
        if pid == 0:  # the child: no tracker threads here
            try:
                tracker.mark("steps")
                with tracker.span("in-child"):
                    tracker.mark({"steps": 1, "samples": 2})
                ok = tracker.current_span() is None
                carbontracker.tracker._stop_all()  # what exit would run
            except BaseException:
                ok = False
            os._exit(0 if ok else 1)
        deadline = time.monotonic() + 20.0
        while True:
            done, status = os.waitpid(pid, os.WNOHANG)
            if done:
                break
            if time.monotonic() > deadline:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                pytest.fail("the forked child did not exit within 20 s")
            time.sleep(0.05)
        assert os.waitstatus_to_exitcode(status) == 0
        tracker.epoch_end()

    assert marks(record(tmp_path)) == []
