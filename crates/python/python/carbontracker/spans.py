"""Spans: measure any part of your code, as ``with``, a decorator, or by hand.

    with tracker.span("eval") as span:
        span.mark("samples", 64)

    @tracker.span("step")
    def step(batch):
        tracker.mark({"samples": len(batch), "tokens": count(batch)})

A span nests under the innermost span running in this thread or task, else
under the open epoch. ``tracker.mark`` marks that same span, so code with no
handle to its span, such as a decorated function, can report its work.
"""

from __future__ import annotations

import functools
import inspect
from contextvars import ContextVar, Token
from typing import Dict, List, Mapping, Optional, Tuple, Union

_running: ContextVar[Optional[RunningSpan]] = ContextVar("carbontracker_span", default=None)
"""The innermost span running in this thread or task."""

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
        """Start a span now; stop it yourself."""
        return self._tracker._start_span(self.name, self._parent, self._selection)

    def __enter__(self) -> RunningSpan:
        running = self.start()
        running._token = _running.set(running)
        return running

    def __exit__(self, *_exception) -> None:
        # Stopped even on an exception, which is not swallowed.
        running = _running.get()
        _running.reset(running._token)
        running.stop()

    def __call__(self, function):
        """Use as a decorator: each call is a span of its own. Once tracking
        has stopped, the function runs untracked."""
        if inspect.iscoroutinefunction(function):

            @functools.wraps(function)
            async def spanned(*args, **kwargs):
                if not self._tracker._tracking:
                    return await function(*args, **kwargs)
                with self:
                    return await function(*args, **kwargs)

        else:

            @functools.wraps(function)
            def spanned(*args, **kwargs):
                if not self._tracker._tracking:
                    return function(*args, **kwargs)
                with self:
                    return function(*args, **kwargs)

        return spanned

    def __repr__(self) -> str:
        return f"Span(name={self.name!r})"


class RunningSpan:
    """An open span. Stop it, or let its ``with`` stop it."""

    def __init__(self, native, tracker, id: Optional[int], name: str):
        self._native = native
        self._tracker = tracker
        self.id = id
        self.name = name
        self._stopped = native is None
        self._token: Optional[Token] = None

    def mark(self, kind: Work, amount: float = 1.0) -> None:
        """Report work done in this span: ``mark("samples", 64)``, or several
        kinds at once, ``mark({"samples": 64, "tokens": 900})``. One mark is
        one cut, however many kinds it reports. Never waits; after the span
        stops, does nothing."""
        if not self._stopped:
            self._native.mark(self.id, work_pairs(kind, amount))

    def stop(self, work: Optional[Dict[str, float]] = None) -> None:
        """Stop the span, with the work it did. Stopping twice does nothing."""
        if self._stopped:
            return
        self._stopped = True
        self._tracker._stop_span(self.id, work_pairs(work or {}))

    def __repr__(self) -> str:
        return f"RunningSpan(id={self.id}, name={self.name!r})"


def untracked(tracker, name: str) -> RunningSpan:
    """A span that measures nothing: for a forked child, which has the
    tracker but not its threads."""
    return RunningSpan(None, tracker, None, name)


def innermost(tracker) -> Optional[RunningSpan]:
    """The innermost span ``tracker`` is running here, if any."""
    running = _running.get()
    return running if running is not None and running._tracker is tracker and not running._stopped else None


def work_pairs(kind: Work, amount: float = 1.0) -> List[Tuple[str, float]]:
    """A mark's or stop's work as the native span's ``(kind, amount)`` pairs:
    ``kind`` with ``amount``, or each kind of a dict with its own amount."""
    if isinstance(kind, str):
        return [(kind, float(amount))]
    if isinstance(kind, Mapping):
        return [(name, float(value)) for name, value in kind.items()]
    raise TypeError(f"work is a kind such as 'samples' or a dict of kinds and amounts, got {kind!r}")
