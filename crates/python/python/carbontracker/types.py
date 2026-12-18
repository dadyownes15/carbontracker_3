"""What ``CarbonTracker.stop()`` gives back: plain, frozen dataclasses.

Just the data: no methods beyond what ``dataclass`` gives, and no handle to
the tracker, so ``dataclasses.asdict``, ``pickle`` and
``json.dumps(asdict(session), default=str)`` all work, and a ``Session``
outlives the tracker that made it.

Units are in the field names: energy in kWh, emissions in grams, durations
in seconds. What the grams count is the intensity source's ``unit``. Times are timezone-aware ``datetime``s in UTC.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Dict, List, Optional


@dataclass(frozen=True)
class Usage:
    energy_kwh: float
    emissions_g: Optional[float]
    """`None` where energy was drawn with no grid intensity to bill it against."""


@dataclass(frozen=True)
class ExternalUsage:
    """Usage recorded at external sources: hardware this tracker does not
    measure. Kept apart from what was measured here."""

    energy_kwh: float
    emissions_g: float
    """The emissions known: a measurement without them adds none."""
    measurements: int
    by_fidelity: Dict[str, Usage]
    """Energy and emissions by how the energy is known: ``"measured"``,
    ``"stated"``."""
    gaps: Dict[str, int]
    """How many measurements lacked something: ``"energy_without_intensity"``,
    ``"work_unpriced"``, ``"emissions_without_energy"``."""


@dataclass(frozen=True)
class Source:
    """One measured series: a device's power, or the grid's intensity."""

    id: str
    """The engine's source id, e.g. ``"7.0"``."""
    kind: str
    """``"power"`` or ``"intensity"``."""
    label: str
    """For people: ``"Apple M2 (gpu)"``, ``"grid DK-DK2"``."""
    fidelity: str
    """``"measured"``, ``"stated"``, ``"modelled"`` or ``"assumed"``."""
    unit: str
    """What its samples are in: ``"W"`` or ``"J"`` for power; for intensity,
    what its grams count: ``"gCO2/kWh"`` or ``"gCO2eq/kWh"``
    for a stated figure that didn't say."""
    domain: Optional[str]
    """A power source's domain: ``"cpu"``, ``"gpu"``, ``"ram"``, ``"ane"`` or
    ``"system"``; ``None`` for an intensity source."""


@dataclass(frozen=True)
class Prediction:
    """What the whole run is expected to cost. Not a measurement."""

    total: Usage
    """The whole run, measured part included."""
    duration_s: float
    remaining_s: float
    intensity_g_per_kwh: float
    """Mean over the remaining time."""
    measured: int
    """Spans averaged over."""
    of_total: float
    """The multiplier, e.g. the number of epochs."""
    warnings: List[str]


@dataclass(frozen=True)
class ProfilerSpanReport:
    """Profiler mode: every call of one span name, summed. Energy in joules,
    power in watts, over the work time ``duration_s``."""

    name: str
    calls: int
    duration_s: float
    """Work time: the span's window less the waits inside it."""
    waited_s: float
    """Waits for reads inside the span, its own and its descendants'."""
    dynamic_energy_j: float
    """Measured energy less the baseline over the window. May be slightly
    negative for a span that drew nothing above idle."""
    gross_energy_j: float
    """Dynamic energy plus the baseline over the work time."""
    dynamic_power_w: float
    gross_power_w: float
    samples: int
    """The fewest samples any waited-for source had in one call."""
    warnings: List[str]


@dataclass(frozen=True)
class Session:
    """What a tracker measured, from start to ``stop()``: the engine's own
    totals. Each span's detail is in the log files."""

    started_at: datetime
    duration_s: float
    total: Usage
    """``local`` and ``external`` added. Its emissions sum what is known."""
    local: Usage
    """What this tracker measured."""
    external: ExternalUsage
    """What spans recorded at external sources."""
    claimed: Usage
    """The part billed to spans."""
    unclaimed: Usage
    """The part no span claimed: time with no span running."""
    per_source: Dict[str, Usage]
    sources: Dict[str, Source]
    intensities: Dict[str, Source]
    """The intensity sources the power sources were billed against, by id;
    empty when only power is tracked."""
    location: Optional[str]
    """What probing knew about where the host is."""
    warnings: List[str]
    prediction: Optional[Prediction]
    """The prediction printed after ``epochs_before_pred`` epochs, if any."""
    spans: Dict[str, ProfilerSpanReport] = field(default_factory=dict)
    """Profiler mode: each span name's report; empty in tracker mode."""
    baseline_w: Optional[float] = None
    """Profiler mode: the idle draw subtracted; ``None`` when none is."""


def _time(seconds: Optional[float]) -> Optional[datetime]:
    return None if seconds is None else datetime.fromtimestamp(seconds, tz=timezone.utc)


def _usages(raw: Dict[str, dict]) -> Dict[str, Usage]:
    return {id: Usage(**usage) for id, usage in raw.items()}


def _prediction(raw: dict) -> Prediction:
    return Prediction(**{**raw, "total": Usage(**raw["total"])})


def _external(raw: dict) -> ExternalUsage:
    return ExternalUsage(**{**raw, "by_fidelity": _usages(raw["by_fidelity"])})


def _total(local: Usage, external: ExternalUsage) -> Usage:
    if external.measurements == 0:
        return local
    return Usage(
        energy_kwh=local.energy_kwh + external.energy_kwh,
        emissions_g=(local.emissions_g or 0.0) + external.emissions_g,
    )


def _session(raw: dict) -> Session:
    local = Usage(**raw["total"])
    external = _external(raw["external"])
    return Session(
        started_at=_time(raw["started_at"]),
        duration_s=raw["duration_s"],
        total=_total(local, external),
        local=local,
        external=external,
        claimed=Usage(**raw["claimed"]),
        unclaimed=Usage(**raw["unclaimed"]),
        per_source=_usages(raw["per_source"]),
        sources={id: Source(**source) for id, source in raw["sources"].items()},
        intensities={id: Source(**source) for id, source in raw["intensities"].items()},
        location=raw["location"],
        warnings=raw["warnings"],
        prediction=_prediction(raw["prediction"]) if raw["prediction"] is not None else None,
    )
