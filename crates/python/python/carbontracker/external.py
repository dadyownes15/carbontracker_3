"""External usage: energy and emissions caused on hardware this tracker does
not measure, such as a model behind an API, a remote service, or a job a
meter elsewhere read.

Declare where the work ran once, with the intensity of its grid and how its
energy is known, then record what each span used there::

    from carbontracker.external import Metered, Pinned, Zone

    cluster = tracker.external_source("hendrix", intensity=Zone("DK"), estimator=Metered())

    with tracker.span("train") as span:
        ...
        span.external(cluster, energy_kwh=0.4)

A label in place of a source declares it on the spot::

    span.external("ocr.example.com", energy_kwh=0.02)

External energy is taken as reported, with the overheads of where it ran:
no PUE is applied to it, this tracker's or another.

External usage is kept apart from what this tracker measured:
``Session.local`` and ``Session.external`` are the two parts, and
``Session.total`` adds them. What is missing from a measurement, such as
energy at a source with no intensity, is recorded with that part absent and
warned once.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Dict, Optional, Tuple, Union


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


@dataclass(frozen=True)
class Metered:
    """Energy as a meter where the work ran read it, such as DCGM on a
    cluster node or a service that meters each call. Its fidelity is
    ``measured``. Takes ``energy_kwh``."""


@dataclass(frozen=True)
class Stated:
    """Energy or emissions given with no account of how. Its fidelity is
    ``stated``. Takes ``energy_kwh`` or ``emissions_g``."""


Intensity = Union[Pinned, Zone]
Estimator = Union[Metered, Stated]


@dataclass(frozen=True)
class ExternalSource:
    """A place work runs that this tracker does not measure, as
    ``CarbonTracker.external_source`` returns it."""

    id: int
    label: str
    intensity: Optional[Intensity]
    estimator: Optional[Estimator]


def _intensity(intensity: Optional[Intensity]) -> Optional[Tuple[str, object]]:
    if intensity is None:
        return None
    if isinstance(intensity, Pinned):
        return ("pinned", float(intensity.g_per_kwh))
    if isinstance(intensity, Zone):
        return ("zone", str(intensity.zone))
    raise TypeError(f"intensity is Pinned or Zone, not {type(intensity).__name__}")


def _estimator(estimator: Optional[Estimator]) -> Optional[str]:
    if estimator is None:
        return None
    if isinstance(estimator, Metered):
        return "metered"
    if isinstance(estimator, Stated):
        return "stated"
    raise TypeError(f"estimator is Metered or Stated, not {type(estimator).__name__}")


def _record(native, source, span: Optional[int], work, energy_kwh, emissions_g, intensity, estimator) -> None:
    """Records a measurement at `source`, an ``ExternalSource`` or a label."""
    pairs = [(kind, float(amount)) for kind, amount in (work or {}).items()]
    if isinstance(source, ExternalSource):
        if intensity is not None or estimator is not None:
            raise TypeError("intensity and estimator belong to the source; give them with a label")
        native.external(source.id, span, work=pairs, energy_kwh=energy_kwh, emissions_g=emissions_g)
    elif isinstance(source, str):
        native.external(
            None,
            span,
            label=source,
            intensity=_intensity(intensity),
            estimator=_estimator(estimator),
            work=pairs,
            energy_kwh=energy_kwh,
            emissions_g=emissions_g,
        )
    else:
        raise TypeError(f"an external measurement is at an ExternalSource or a label, not {type(source).__name__}")


Work = Optional[Dict[str, float]]
