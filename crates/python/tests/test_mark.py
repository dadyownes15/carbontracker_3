"""Marking the span running here from anywhere, one kind or several (#73)."""

import asyncio
import json
import os
import signal
import threading
import time
import tracemalloc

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
# AC/PY-85
# AC/PY-86
def test_current_span_falls_back_to_the_epoch():
    with CarbonTracker(epochs=1, verbose=0, **PINNED) as tracker:
        assert tracker.current_span() is None
        tracker.epoch_start()
        epoch = tracker.current_span()
        assert epoch is not None and epoch.name == "epoch"
        with tracker.span("x") as span:
            assert tracker.current_span() is span
            by_hand = tracker.span("by-hand").start()
            assert tracker.current_span() is by_hand
            by_hand.stop()
            assert tracker.current_span() is span
        assert tracker.current_span() is epoch
        tracker.epoch_end()
        assert tracker.current_span() is None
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


def stopped(lines):
    """The ids of the spans stopped by a stop of their own, in order."""
    return [line["span"] for line in lines if line["kind"] == "span_stopped"]


def parents(lines):
    """Each started span's parent id by name."""
    return {line["name"]: line["parent"] for line in lines if line["kind"] == "span_started"}


def started(lines, name):
    """The ids of the spans started with ``name``, in order."""
    return [line["span"] for line in lines if line["kind"] == "span_started" and line["name"] == name]


# AC/PY-80
# AC/PY-81
def test_a_span_started_by_hand_runs_here_as_in_a_with(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        span = tracker.span("by-hand").start()
        tracker.mark("samples", 8)
        with tracker.span("child"):
            pass
        span.stop()
        tracker.mark("after")

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert marks(lines) == [(ids["by-hand"], [("samples", 8.0)])]
    assert parents(lines)["child"] == ids["by-hand"]


# AC/PY-80
# AC/PY-81
def test_a_span_started_in_callbacks_is_marked_from_between_them(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        class Hook:
            def on_batch_start(self):
                self.span = tracker.span("batch").start()

            def on_batch_end(self):
                self.span.stop()

        def augment(batch):
            tracker.mark("samples", len(batch))

        hook = Hook()
        for batch in ([1, 2], [3]):
            hook.on_batch_start()
            augment(batch)
            hook.on_batch_end()

    lines = record(tmp_path)
    batches = started(lines, "batch")
    assert marks(lines) == [(batches[0], [("samples", 2.0)]), (batches[1], [("samples", 1.0)])]


# AC/PY-80
def test_a_with_stops_the_span_it_started_whatever_started_inside_it(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        other = tracker.span("other").start()
        with tracker.span("eval"):
            inside = tracker.span("inside", parent=other).start()
        tracker.mark("m")  # inside is still running here
        inside.stop()
        other.stop()

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert stopped(lines) == [ids["eval"], ids["inside"], ids["other"]]
    assert marks(lines) == [(ids["inside"], [("m", 1.0)])]


# AC/PY-81
def test_a_new_thread_starts_with_nothing_running(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        seen = []
        with tracker.span("load"):

            def work():
                seen.append(tracker.current_span())
                tracker.mark("files")

            thread = threading.Thread(target=work)
            thread.start()
            thread.join()

    assert seen == [None]
    assert marks(record(tmp_path)) == []


# AC/PY-81
def test_a_task_created_in_a_span_runs_in_it(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        async def main():
            span = tracker.span("load").start()

            async def work():
                tracker.mark("files")

            await asyncio.create_task(work())
            span.stop()

        asyncio.run(main())

    lines = record(tmp_path)
    assert marks(lines) == [(span_ids(lines)["load"], [("files", 1.0)])]


# AC/PY-82
# AC/PY-83
def test_a_stop_out_of_order_runs_what_ran_before(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        before = tracker.span("before").start()
        a = tracker.span("a").start()
        b = tracker.span("b").start()  # nests under a
        a.stop()  # closes b with it
        assert tracker.current_span() is before
        tracker.mark("m")
        b.mark("lost")
        b.stop()
        before.stop()
        assert tracker.current_span() is None

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert parents(lines)["b"] == ids["a"]
    assert marks(lines) == [(ids["before"], [("m", 1.0)])]
    assert stopped(lines) == [ids["a"], ids["before"]]


# AC/PY-82
def test_a_stop_in_another_thread_leaves_it_running_nowhere(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        span = tracker.span("load").start()
        thread = threading.Thread(target=span.stop)
        thread.start()
        thread.join()
        assert tracker.current_span() is None
        tracker.mark("m")

    assert marks(record(tmp_path)) == []


# AC/PY-83
def test_a_span_the_epoch_closed_is_stopped(tmp_path, capsys):
    with CarbonTracker(epochs=2, verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.epoch_start()
        with tracker.span("eval") as span:
            tracker.epoch_end()
            span.mark("lost")
            tracker.mark("lost")
            assert tracker.current_span() is None
        tracker.epoch_start()
        tracker.mark("next")
        tracker.epoch_end()

    lines = record(tmp_path)
    assert marks(lines) == [(started(lines, "epoch")[1], [("next", 1.0)])]
    assert "refused" not in capsys.readouterr().out


# AC/PY-84
def test_a_tracker_sees_only_its_own_spans(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path / "a", **PINNED) as a:
        with CarbonTracker(verbose=0, log_dir=tmp_path / "b", **PINNED) as b:
            with a.span("x") as x:
                with b.span("y") as y:
                    assert a.current_span() is x and b.current_span() is y
                    a.mark("for-x")
                    with a.span("x-child"):
                        pass

    a_lines = record(tmp_path / "a")
    ids = span_ids(a_lines)
    assert marks(a_lines) == [(ids["x"], [("for-x", 1.0)])]
    assert parents(a_lines)["x-child"] == ids["x"]
    assert marks(record(tmp_path / "b")) == []


# AC/PY-85
def test_an_epoch_opened_inside_a_span_comes_after_it(tmp_path):
    with CarbonTracker(epochs=1, verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        with tracker.span("setup") as setup:
            tracker.epoch_start()
            assert tracker.current_span() is setup
            tracker.mark("x")
        tracker.mark("y")
        tracker.epoch_end()

    lines = record(tmp_path)
    ids = span_ids(lines)
    assert parents(lines)["epoch"] is None
    assert marks(lines) == [(ids["setup"], [("x", 1.0)]), (ids["epoch"], [("y", 1.0)])]


# AC/PY-86
def test_the_epoch_span_marks_the_epoch_and_refuses_a_stop(tmp_path):
    with CarbonTracker(epochs=1, verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        tracker.epoch_start()
        epoch = tracker.current_span()
        epoch.mark("samples", 4)
        with pytest.raises(RuntimeError, match="epoch_end"):
            epoch.stop()
        assert tracker.current_span() is epoch
        tracker.epoch_end()
        assert tracker.epoch_counter == 1

    lines = record(tmp_path)
    assert marks(lines) == [(span_ids(lines)["epoch"], [("samples", 4.0)])]


# AC/PY-21
# AC/PY-87
def test_a_decorated_generator_is_a_span_per_run_of_its_body(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("read")
        def batches(n):
            """Yields n batches."""
            for i in range(n):
                tracker.mark("samples", i)
                got = yield i
                assert got == i * 10
            return "done"

        assert batches.__name__ == "batches" and batches.__doc__ == "Yields n batches."
        with tracker.span("outer") as outer:
            gen = batches(2)
            assert next(gen) == 0
            assert tracker.current_span() is outer  # between yields: the caller's
            assert gen.send(0) == 1
            with pytest.raises(StopIteration) as stop:
                gen.send(10)
            assert stop.value.value == "done"

    lines = record(tmp_path)
    reads = started(lines, "read")
    assert len(reads) == 3  # two yields and the return
    assert marks(lines) == [(reads[0], [("samples", 0.0)]), (reads[1], [("samples", 1.0)])]
    outer_id = span_ids(lines)["outer"]
    assert all(line["parent"] == outer_id for line in lines if line["kind"] == "span_started" and line["name"] == "read")


# AC/PY-87
def test_a_closed_generator_runs_its_cleanup_in_a_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("read")
        def batches():
            try:
                yield 1
                yield 2
            finally:
                tracker.mark("closed")

        gen = batches()
        next(gen)
        gen.close()

    lines = record(tmp_path)
    reads = started(lines, "read")
    assert len(reads) == 2
    assert marks(lines) == [(reads[1], [("closed", 1.0)])]


# AC/PY-21
# AC/PY-87
def test_a_decorated_async_generator_is_a_span_per_run_of_its_body(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("read")
        async def batches(n):
            for i in range(n):
                tracker.mark("samples", i)
                yield i

        async def main():
            return [i async for i in batches(2)]

        assert asyncio.run(main()) == [0, 1]

    lines = record(tmp_path)
    reads = started(lines, "read")
    assert len(reads) == 3
    assert marks(lines) == [(reads[0], [("samples", 0.0)]), (reads[1], [("samples", 1.0)])]


# AC/PY-87
def test_an_exception_thrown_into_a_generator_is_handled_in_a_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("read")
        def batches():
            try:
                yield 1
            except ValueError:
                tracker.mark("recovered")
                yield 2

        gen = batches()
        assert next(gen) == 1
        assert gen.throw(ValueError("skip")) == 2

    lines = record(tmp_path)
    reads = started(lines, "read")
    assert len(reads) == 2
    assert marks(lines) == [(reads[1], [("recovered", 1.0)])]


# AC/PY-20
# AC/PY-87
def test_a_generator_raising_ends_its_span_and_the_error_reaches_the_caller(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("read")
        def batches():
            yield 1
            raise KeyError("broken")

        gen = batches()
        next(gen)
        with pytest.raises(KeyError):
            next(gen)
        assert tracker.current_span() is None

    lines = record(tmp_path)
    assert stopped(lines) == started(lines, "read")


# AC/PY-87
def test_a_closed_async_generator_runs_its_cleanup_in_a_span(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:

        @tracker.span("read")
        async def batches():
            try:
                yield 1
                yield 2
            finally:
                tracker.mark("closed")

        async def main():
            gen = batches()
            assert await gen.__anext__() == 1
            await gen.aclose()

        asyncio.run(main())

    lines = record(tmp_path)
    reads = started(lines, "read")
    assert len(reads) == 2
    assert marks(lines) == [(reads[1], [("closed", 1.0)])]


# AC/PY-23
# AC/PY-87
def test_a_generator_resumed_after_tracking_stopped_runs_untracked(tmp_path):
    tracker = CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED)

    @tracker.span("read")
    def batches():
        yield 1
        yield 2

    gen = batches()
    next(gen)
    tracker.stop()
    assert next(gen) == 2

    assert len(started(record(tmp_path), "read")) == 1


# AC/PY-17
# AC/PY-18
# AC/PY-83
def test_a_span_closed_by_its_parent_reaches_the_engine_no_more(tmp_path, capsys):
    with CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED) as tracker:
        outer = tracker.span("outer").start()
        inner = tracker.span("inner").start()
        outer.stop()
        inner.mark("lost")
        inner.stop({"samples": 1})
        inner.stop()

    lines = record(tmp_path)
    assert marks(lines) == []
    assert stopped(lines) == [span_ids(lines)["outer"]]
    assert "refused" not in capsys.readouterr().out


# AC/PY-24
# AC/PY-82
def test_many_spans_started_by_hand_hold_no_memory():
    with CarbonTracker(verbose=0, **PINNED) as tracker:
        span = tracker.span("step")

        def overlap(n):
            # Each span starts before the last one stops, out of order.
            previous = span.start()
            for _ in range(n):
                current = span.start()
                previous.stop()
                previous = current
            previous.stop()

        overlap(500)
        tracemalloc.start()
        before, _ = tracemalloc.get_traced_memory()
        overlap(5_000)
        after, _ = tracemalloc.get_traced_memory()
        tracemalloc.stop()

    assert after - before < 100_000, f"grew by {after - before} bytes"


# AC/PY-84
def test_a_span_of_another_tracker_hides_nothing_once_stopped(tmp_path):
    with CarbonTracker(verbose=0, log_dir=tmp_path / "a", **PINNED) as a:
        with CarbonTracker(verbose=0, log_dir=tmp_path / "b", **PINNED) as b:
            x = a.span("x").start()
            y = b.span("y").start()
            x.stop()
            assert a.current_span() is None and b.current_span() is y
            y.stop()
            assert b.current_span() is None
