"""Spans: measure any part of your code, as ``with``, a decorator, or by hand.

    with tracker.span("eval") as span:
        span.mark("samples", 64)

    @tracker.span("step")
    def step(batch):
        tracker.mark({"samples": len(batch), "tokens": count(batch)})

    span = tracker.span("batch").start()   # in one callback
    span.stop()                             # in another

All three open the same span: from its start until it stops it runs here, in
the thread or task that started it. A span nests under the innermost span
running here, else under the open epoch. ``tracker.mark`` marks that same
span, so code with no handle to its span, such as a decorated function, can
report its work.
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
    """A span not started yet. Each ``with``, decorated call or ``start()``
    starts a new one, so the same ``Span`` can be used again and again."""

    def __init__(self, tracker, name: str, parent: Optional[RunningSpan], selection: Dict[str, List[str]]):
        self._tracker = tracker
        self.name = name
        self._parent = parent
        self._selection = selection

    def start(self) -> RunningSpan:
        """Start a span now; stop it yourself. It runs here until it stops, as
        in a ``with``."""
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
        """Use as a decorator: each call is a span of its own, or for a
        generator each run of its body. Once tracking has stopped, the
        function runs untracked."""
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
    """An open span. Stop it, or let its ``with`` stop it."""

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
        """Report work done in this span: ``mark("samples", 64)``, or several
        kinds at once, ``mark({"samples": 64, "tokens": 900})``. One mark is
        one cut, however many kinds it reports. Never waits; once the span
        or one it nests under has stopped, does nothing."""
        pairs = work_pairs(kind, amount)
        if not self._closed:
            self._native.mark(self.id, pairs)

    def stop(self, work: Optional[Dict[str, float]] = None) -> None:
        """Stop the span, with the work it did. Once it or a span it nests
        under has stopped, does nothing."""
        if self._closed:
            return
        self._stopped = True
        self._tracker._stop_span(self.id, work_pairs(work or {}))

    def __repr__(self) -> str:
        return f"RunningSpan(id={self.id}, name={self.name!r})"


class EpochSpan(RunningSpan):
    """The open epoch. Mark it as any span; end it with ``epoch_end()``."""

    def stop(self, work: Optional[Dict[str, float]] = None) -> None:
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
