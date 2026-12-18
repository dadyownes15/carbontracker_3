"""Spans: measure the energy and emissions of any part of your code.

A span is a named stretch of your program, such as ``"eval"`` or
``"data-loading"``. The report shows each span's energy and emissions
separately, so you can see which part of a run costs what.

**Use ``with`` where you can.** The block shows where the span begins and
ends, the span always ends, even on an error, and spans opened inside it
nest under it, following your code's own structure:

    with tracker.span("eval") as span:      # recommended
        evaluate()
        span.mark("samples", 64)

To measure every call of a function, decorate it; that is a ``with`` around
each call:

    @tracker.span("step")
    def step(batch):
        ...

Open and close a span by hand only when a ``with`` cannot reach, such as a
training framework's separate start and end callbacks. It measures the same
way, but you must make sure ``stop()`` is called, and which spans nest under
it depends on the order your code runs in, not on how it reads:

    span = tracker.span("batch").start()   # only when `with` cannot be used
    ...
    span.stop()

**Nesting.** A span opened while another is open becomes its child, and
the report lists it under its parent (``epoch/train``). Spans opened
outside any other span go under the current epoch, if one is open.

**Marking work.** Tell a span how much work it did, say how many samples it
processed: ``span.mark("samples", 64)``. The work is saved with the span in
the run's log, beside its energy, so you can relate the two. Prefer marking
the span you opened, ``with ... as span``, so it is plain which span gets
the work. Where code cannot get at its span, such as a decorated function or
a helper deep inside a block, ``tracker.mark("samples", 64)`` marks the span
currently open around it instead.

"Open around it" means in the same thread or asyncio task: a span opened in
one thread is not seen from a new thread. An asyncio task does see the spans
open where it was created.
"""

from __future__ import annotations

import functools
import inspect
from contextlib import nullcontext
from contextvars import ContextVar
from typing import Dict, List, Mapping, Optional, Tuple, Union

_running: ContextVar[Optional[RunningSpan]] = ContextVar("carbontracker_span", default=None)
"""The span started last in this thread or task, by any tracker. It and the
spans that ran before it (``_previous``) are what runs here, less those that
have stopped."""

_entered: ContextVar[Tuple[RunningSpan, ...]] = ContextVar("carbontracker_entered", default=())
"""The spans this thread's or task's open ``with`` blocks started, innermost
last, so each ``with`` stops its own span."""

Work = Union[str, Mapping[str, float]]
"""What a mark reports: one kind of work, or a dict of kinds and amounts."""


class Span:
    """A span ready to be opened, as returned by ``tracker.span(name)``.

    It measures nothing yet. Each ``with`` block, each call of a decorated
    function and each ``start()`` opens a new, separate measurement, so one
    ``Span`` can be reused as often as you like. The report groups the
    measurements by name: a span used in a loop shows its count, total,
    mean, minimum and maximum."""

    def __init__(self, tracker, name: str, parent: Optional[RunningSpan], selection: Dict[str, List[str]]):
        self._tracker = tracker
        self.name = name
        self._parent = parent
        self._selection = selection

    def start(self) -> RunningSpan:
        """Open the span now and return it; call ``stop()`` on it when the
        work is done.

        Not the recommended way: use ``with tracker.span(...)`` where you
        can, which always ends the span and nests by your code's structure.
        Use ``start()`` only when the start and the end are in different
        places, such as a training framework's ``on_batch_start`` and
        ``on_batch_end`` callbacks, where a ``with`` block cannot reach.

        Until you stop it, the span behaves as if you were inside a ``with``
        block: spans opened meanwhile nest under it and ``tracker.mark``
        marks it. If ``stop()`` is never called, the span stays open until
        a span it sits inside ends, or tracking stops.

        Example:
            def on_batch_start(self):
                self.span = tracker.span("batch").start()

            def on_batch_end(self):
                self.span.stop()

        Raises:
            RuntimeError: tracking has already stopped.
        """
        running = self._tracker._start_span(self.name, self._parent, self._selection)
        running._previous = _open(_running.get())
        _running.set(running)
        return running

    def __enter__(self) -> RunningSpan:
        running = self.start()
        _entered.set(_entered.get() + (running,))
        return running

    def __exit__(self, *_exception) -> None:
        # Stopped even on an exception, which is not swallowed. The span this
        # `with` started, whatever was started inside it.
        *outer, running = _entered.get()
        _entered.set(tuple(outer))
        running.stop()

    def _each_call(self):
        """A ``with`` for one call: none once tracking has stopped."""
        return self if self._tracker._tracking else nullcontext()

    def __call__(self, function):
        """Use as a decorator: every call of the function is measured as
        a span of its own. Works on ordinary and ``async`` functions.

        On a generator (a function that ``yield``s), only the time spent
        inside the generator counts: each step, from asking for the next
        item to receiving it, is a span of its own. The time your loop
        spends on each item in between is not charged to the generator.

        Once tracking has stopped, the function still runs, unmeasured."""
        if inspect.isasyncgenfunction(function):

            @functools.wraps(function)
            async def spanned(*args, **kwargs):
                agen = function(*args, **kwargs)
                value, error = None, None
                while True:
                    with self._each_call():
                        try:
                            yielded = await (agen.athrow(error) if error is not None else agen.asend(value))
                        except StopAsyncIteration:
                            return
                    value, error = None, None
                    try:
                        value = yield yielded
                    except GeneratorExit:
                        with self._each_call():
                            await agen.aclose()
                        raise
                    except BaseException as thrown:
                        error = thrown

        elif inspect.isgeneratorfunction(function):

            @functools.wraps(function)
            def spanned(*args, **kwargs):
                gen = function(*args, **kwargs)
                value, error = None, None
                while True:
                    with self._each_call():
                        try:
                            yielded = gen.throw(error) if error is not None else gen.send(value)
                        except StopIteration as stop:
                            return stop.value
                    value, error = None, None
                    try:
                        value = yield yielded
                    except GeneratorExit:
                        with self._each_call():
                            gen.close()
                        raise
                    except BaseException as thrown:
                        error = thrown

        elif inspect.iscoroutinefunction(function):

            @functools.wraps(function)
            async def spanned(*args, **kwargs):
                with self._each_call():
                    return await function(*args, **kwargs)

        else:

            @functools.wraps(function)
            def spanned(*args, **kwargs):
                with self._each_call():
                    return function(*args, **kwargs)

        return spanned

    def __repr__(self) -> str:
        return f"Span(name={self.name!r})"


class RunningSpan:
    """A span being measured right now: what ``with tracker.span(...) as
    span``, ``start()`` and ``tracker.current_span()`` give you.

    Use it to report work with ``mark`` and, if you opened it with
    ``start()``, to end it with ``stop()``. ``name`` is the name you gave."""

    def __init__(self, native, tracker, id: Optional[int], name: str, parent: Optional[RunningSpan] = None):
        self._native = native
        self._tracker = tracker
        self.id = id
        self.name = name
        self._parent = parent
        """The span this one nests under; ``None`` under the session."""
        self._previous: Optional[RunningSpan] = None
        """What ran here when this span started."""
        self._stopped = native is None

    @property
    def _closed(self) -> bool:
        """Stopped, itself or through a span it nests under."""
        span = self
        while span is not None:
            if span._stopped:
                return True
            span = span._parent
        return False

    def mark(self, kind: Work, amount: float = 1.0) -> None:
        """Record work this span has done, such as samples or tokens
        processed. It is saved with the span in the run's log, beside the
        span's energy.

        Name the kind of work and how much: ``mark("samples", 64)``. Leave
        out the amount to count one: ``mark("steps")``. Report several kinds
        at once with a dict: ``mark({"samples": 64, "tokens": 900})``. Kinds
        are free-form names of your choosing.

        Marking is cheap and never waits. Each mark also brings the span's
        measurement up to date at that moment, so marking often gives a
        finer picture of where the energy went.

        Once the span has stopped, or a span it sits inside has stopped,
        a mark does nothing.

        Raises:
            TypeError: ``kind`` is neither a name nor a dict.
        """
        pairs = work_pairs(kind, amount)
        if not self._closed:
            self._native.mark(self.id, pairs)

    def external(
        self,
        source,
        *,
        inputs=None,
        energy_kwh: Optional[float] = None,
        emissions_g: Optional[float] = None,
        intensity=None,
        estimator=None,
        measured: bool = False,
    ) -> None:
        """New in 3.0.0. Record usage this span caused on hardware the
        tracker does not measure, such as a model behind an API or a job
        another meter read. It is kept apart from what was measured here:
        ``Session.external`` sums it, and ``Session.total`` adds it to
        ``Session.local``.

        ``source`` is what ``tracker.external_source`` returned, or a label,
        which declares its source on the spot with the ``intensity``,
        ``estimator`` and ``measured`` given beside it (see
        ``carbontracker.external``)::

            span.external(cluster, energy_kwh=0.4)
            span.external(model, inputs=Tokens(input=3100, output=420))
            span.external("ocr.example.com", energy_kwh=0.02, intensity=Zone("DE"))

        A source with an estimator takes ``inputs``; one without takes
        ``energy_kwh`` or ``emissions_g``, and keeps inputs given alone
        unestimated. Whatever is missing, such as energy at a source with no
        intensity, is recorded absent and warned once per source.

        The span may have stopped: usage is often known only after the work
        ends. Recording never waits.

        Raises:
            ValueError: nothing given; a value below zero or not finite;
                energy and emissions both given; energy or emissions at a
                source with an estimator; inputs of another type than its
                estimator takes; or a label already declared with other
                settings.
            TypeError: inputs that are not an input type such as ``Tokens``.
            RuntimeError: tracking has stopped.
        """
        from . import external as _external

        if self.id is None:
            return
        _external._record(
            self._tracker, self._native, source, self.id, inputs, energy_kwh, emissions_g, intensity, estimator, measured
        )

    def stop(self, work: Optional[Dict[str, float]] = None) -> None:
        """End the span. A ``with`` block or decorated function does this
        for you; call it yourself only for a span you ``start()``ed.

        ``work`` optionally reports work as ``mark`` does, as a dict:
        ``stop({"samples": 64})``. Stopping a span also ends any spans still
        open inside it. Stopping again, or after a span it sits inside has
        stopped, does nothing.
        """
        if self._closed:
            return
        self._stopped = True
        self._tracker._stop_span(self.id, work_pairs(work or {}))

    def __repr__(self) -> str:
        return f"RunningSpan(id={self.id}, name={self.name!r})"


class EpochSpan(RunningSpan):
    """The current epoch, as ``tracker.current_span()`` returns it outside
    any other span. Mark it like any span; end it with
    ``tracker.epoch_end()``, not ``stop()``."""

    def stop(self, work: Optional[Dict[str, float]] = None) -> None:
        """Raises ``RuntimeError``: end an epoch with ``tracker.epoch_end()``,
        which also counts it towards ``epochs`` and the prediction."""
        raise RuntimeError("an epoch ends with tracker.epoch_end(), not stop()")

    def _end(self) -> None:
        self._stopped = True


def untracked(tracker, name: str) -> RunningSpan:
    """A span that measures nothing: for a forked child, which has the
    tracker but not its threads."""
    return RunningSpan(None, tracker, None, name)


def _open(span: Optional[RunningSpan]) -> Optional[RunningSpan]:
    """The first open span from ``span`` back through what ran before it.
    Each open span on the way is relinked past the stopped ones, so the
    chain holds no more than the spans still open."""
    while span is not None and span._closed:
        span = span._previous
    first = span
    while span is not None:
        after = span._previous
        while after is not None and after._closed:
            after = after._previous
        span._previous = after
        span = after
    return first


def innermost(tracker) -> Optional[RunningSpan]:
    """The innermost span ``tracker`` is running here, if any: spans of other
    trackers are passed over."""
    span = _running.get()
    while span is not None and (span._tracker is not tracker or span._closed):
        span = span._previous
    return span


def work_pairs(kind: Work, amount: float = 1.0) -> List[Tuple[str, float]]:
    """A mark's or stop's work as the native span's ``(kind, amount)`` pairs:
    ``kind`` with ``amount``, or each kind of a dict with its own amount."""
    if isinstance(kind, str):
        return [(kind, float(amount))]
    if isinstance(kind, Mapping):
        return [(name, float(value)) for name, value in kind.items()]
    raise TypeError(f"work is a kind such as 'samples' or a dict of kinds and amounts, got {kind!r}")
