"""External usage: energy and emissions caused on hardware this tracker does
not measure, such as a model behind an API, a remote service, or a job a
meter elsewhere read.

Declare where the work ran once, with the intensity of its grid and how its
energy is known, then record what each span used there::

    from carbontracker.external import Tokens, Zone

    cluster = tracker.external_source("hendrix", intensity=Zone("DK"), measured=True)
    model = tracker.external_source("anthropic/claude-sonnet-4-5", intensity=Zone("US"), estimator=MyEstimator())

    with tracker.span("train") as span:
        ...
        span.external(cluster, energy_kwh=0.4)
        span.external(model, inputs=Tokens(input=3100, output=420))

A source with no estimator takes energy or emissions as given. A source with
an estimator takes inputs, such as ``Tokens``, and the estimator turns them
into energy; the source's intensity turns that into emissions.

A label in place of a source declares it on the spot::

    span.external("ocr.example.com", energy_kwh=0.02)

External energy is taken as reported, with the overheads of where it ran:
no PUE is applied to it, this tracker's or another.

External usage is kept apart from what this tracker measured:
``Session.local`` and ``Session.external`` are the two parts, and
``Session.total`` adds them. What is missing from a measurement, such as
energy at a source with no intensity, is recorded with that part absent and
warned once.

No estimator ships yet: ``list_estimators()`` is empty, and an estimator is
one you pass as an object.
"""

from __future__ import annotations

import fnmatch
from dataclasses import dataclass, fields
from typing import ClassVar, Dict, List, Optional, Protocol, Tuple, Type, Union

from . import _native


@dataclass(frozen=True)
class Pinned:
    """A grid intensity you give, in g/kWh. Its fidelity is ``stated``."""

    g_per_kwh: float


@dataclass(frozen=True)
class Zone:
    """A zone such as ``"US"`` or ``"DK-DK2"``, priced at its country's
    average from the table carbontracker ships. Its fidelity is
    ``modelled``. Nothing is fetched."""

    zone: str


Intensity = Union[Pinned, Zone]


class Inputs:
    """What an estimator takes. Each input type, such as ``Tokens``, derives
    from it; the tracker records its type and fields and hands it to the
    estimator, and never reads it."""

    input_type: ClassVar[str]

    def _fields(self) -> Dict[str, float]:
        return {
            field.name: float(getattr(self, field.name))
            for field in fields(self)  # type: ignore[arg-type]
            if getattr(self, field.name) is not None
        }


@dataclass(frozen=True)
class Tokens(Inputs):
    """One model call: tokens by kind, and its latency when known."""

    input_type: ClassVar[str] = "tokens"

    input: int = 0
    output: int = 0
    cache_write: int = 0
    cache_read: int = 0
    latency_s: Optional[float] = None


_INPUT_TYPES: Dict[str, Type[Inputs]] = {Tokens.input_type: Tokens}


@dataclass(frozen=True)
class Estimate:
    """What an estimator makes of one call: the energy it used, with a low
    and high bound when the estimator has them; ``energy_kwh`` is ``None``
    when the estimator does not cover the label."""

    energy_kwh: Optional[float]
    low_kwh: Optional[float] = None
    high_kwh: Optional[float] = None


class Estimator(Protocol):
    """Turns inputs of one type into energy. Pass one as ``estimator=`` to
    ``external_source``; it is used for that tracker's run only.

    ``estimate`` must be pure: the same label, inputs and version give the
    same ``Estimate``, so a record can be estimated again later."""

    name: str
    version: str
    input_type: Type[Inputs]

    def estimate(self, label: str, inputs: Inputs) -> Estimate: ...


@dataclass(frozen=True)
class EstimatorInfo:
    """A shipped estimator, as ``list_estimators`` and ``estimator`` give it.
    Pass it as ``estimator=`` to pin its version."""

    name: str
    version: str
    input_type: Type[Inputs]


def list_estimators(pattern: Optional[str] = None) -> List[EstimatorInfo]:
    """The estimators carbontracker ships, each version, filtered by a name
    pattern such as ``"llm-*"``. None ship yet."""
    return [
        EstimatorInfo(name, version, _INPUT_TYPES[input_type])
        for name, version, input_type in _native.estimators()
        if pattern is None or fnmatch.fnmatchcase(name, pattern)
    ]


def estimator(name: str, version: Optional[str] = None) -> EstimatorInfo:
    """The shipped estimator ``name`` at ``version``, or its newest.

    Raises:
        ValueError: no such estimator.
    """
    found = [info for info in list_estimators() if info.name == name and version in (None, info.version)]
    if not found:
        raise ValueError(f"no estimator {name}" + (f"@{version}" if version else ""))
    return max(found, key=lambda info: info.version)


@dataclass(frozen=True)
class ExternalSource:
    """A place work runs that this tracker does not measure, as
    ``CarbonTracker.external_source`` returns it."""

    id: int
    label: str
    intensity: Optional[Intensity]
    estimator: Optional[object]
    measured: bool = False


def _intensity(intensity: Optional[Intensity]) -> Optional[Tuple[str, object]]:
    if intensity is None:
        return None
    if isinstance(intensity, Pinned):
        return ("pinned", float(intensity.g_per_kwh))
    if isinstance(intensity, Zone):
        return ("zone", str(intensity.zone))
    raise TypeError(f"intensity is Pinned or Zone, not {type(intensity).__name__}")


def _estimator(tracker, native, estimator) -> Optional[Tuple[str, Optional[str]]]:
    """The ``(name, version)`` the run names `estimator` by: a shipped name,
    an ``EstimatorInfo``, or an object, added to the run the first time."""
    if estimator is None:
        return None
    if isinstance(estimator, str):
        return (estimator, None)
    if isinstance(estimator, EstimatorInfo):
        return (estimator.name, estimator.version)
    for attribute in ("name", "version", "input_type", "estimate"):
        if not hasattr(estimator, attribute):
            raise TypeError(f"an estimator has name, version, input_type and estimate; it lacks {attribute}")
    input_type = estimator.input_type
    if not (isinstance(input_type, type) and issubclass(input_type, Inputs) and input_type.input_type in _INPUT_TYPES):
        raise TypeError(f"an estimator's input_type is an input type such as Tokens, not {input_type!r}")
    key = (str(estimator.name), str(estimator.version))
    added = tracker.__dict__.setdefault("_external_estimators", {})
    if key in added:
        if added[key] is not estimator:
            raise ValueError(f"another estimator {key[0]}@{key[1]} is already in use")
        return key
    native.add_estimator(estimator, key[0], key[1], input_type.input_type)
    added[key] = estimator
    return key


def _inputs(inputs: Optional[Inputs]) -> Optional[Tuple[str, Dict[str, float]]]:
    if inputs is None:
        return None
    if not isinstance(inputs, Inputs) or type(inputs).input_type not in _INPUT_TYPES:
        raise TypeError(f"inputs are an input type such as Tokens, not {type(inputs).__name__}")
    return (type(inputs).input_type, inputs._fields())


def _estimate(estimator, label: str, input_type: str, values: Dict[str, float]):
    """Calls a Python estimator for the run: its inputs back as their type,
    its ``Estimate`` out as ``(kwh, low, high)``, or ``None`` when it does
    not cover the label."""
    kind = _INPUT_TYPES[input_type]
    whole = {field.name for field in fields(kind) if field.type in ("int", int)}  # type: ignore[arg-type]
    inputs = kind(**{name: int(value) if name in whole else value for name, value in values.items()})
    estimate = estimator.estimate(label, inputs)
    if not isinstance(estimate, Estimate):
        raise TypeError(f"{estimator.name}.estimate returns an Estimate, not {type(estimate).__name__}")
    if estimate.energy_kwh is None:
        return None
    return (float(estimate.energy_kwh), estimate.low_kwh, estimate.high_kwh)


def _record(tracker, native, source, span: Optional[int], inputs, energy_kwh, emissions_g, intensity, estimator, measured) -> None:
    """Records a measurement at `source`, an ``ExternalSource`` or a label."""
    given = _inputs(inputs)
    if isinstance(source, ExternalSource):
        if intensity is not None or estimator is not None or measured:
            raise TypeError("intensity, estimator and measured belong to the source; give them with a label")
        native.external(source.id, span, inputs=given, energy_kwh=energy_kwh, emissions_g=emissions_g)
    elif isinstance(source, str):
        native.external(
            None,
            span,
            label=source,
            intensity=_intensity(intensity),
            estimator=_estimator(tracker, native, estimator),
            measured=measured,
            inputs=given,
            energy_kwh=energy_kwh,
            emissions_g=emissions_g,
        )
    else:
        raise TypeError(f"an external measurement is at an ExternalSource or a label, not {type(source).__name__}")
