"""``report(*paths)``: the runs recorded in ``.ct`` files, read back.

    from carbontracker import report, Domain

    found = report("logs/")
    print(found.citation())

    run = found.latest()
    run.usage.energy(Domain.GPU)        # kWh, all GPUs
    run.epoch_durations()               # s, one per epoch
    run.epoch_power(Domain.GPU)         # mean W per epoch
    run.samples(Domain.GPU)             # every raw reading

A report holds runs, a run holds spans, and each has a ``Usage``: its
totals and their breakdown per device, as the record stores them. Where a
helper takes a ``part``, ``None`` means everything and a ``Domain`` sums its
devices. Units are in the names; times are UTC.

The read-back ``Usage`` and ``Span`` live in this module, apart from the
tracker's ``carbontracker.Usage`` and ``carbontracker.Span``.
"""

from __future__ import annotations

import os
from dataclasses import dataclass, field
from datetime import datetime, timezone
from enum import Enum
from typing import Dict, Iterator, List, NamedTuple, Optional, Union

from . import _native

__all__ = [
    "Device", "DeviceUsage", "Domain", "EmissionsUnit", "Failure", "Fidelity", "Intensity", "ReadFailure",
    "Report", "Run", "Sample", "Span", "Unreadable", "Usage", "report",
]

EPOCH = "epoch"
"""The name ``epoch_start()`` gives an epoch's span."""


# ── Enums ────────────────────────────────────────────────────────────

class Domain(str, Enum):
    """What a power source measures."""

    CPU = "cpu"
    GPU = "gpu"
    RAM = "ram"
    ANE = "ane"
    """Apple Neural Engine."""
    SYSTEM = "system"
    """The whole machine, e.g. a wall meter."""


class Fidelity(str, Enum):
    """How close a number is to the thing it describes. Ordered best first."""

    MEASURED = "measured"
    """A counter on this device, or live data for this grid."""
    STATED = "stated"
    """A figure the caller supplied."""
    MODELLED = "modelled"
    """A nameplate figure or table lookup for this class of device or place."""
    ASSUMED = "assumed"
    """A fixed fallback, e.g. the world-average grid."""


class EmissionsUnit(str, Enum):
    """What ``emissions_g`` counts. Grams of different units are never added."""

    CO2 = "gCO2"
    CO2EQ = "gCO2eq"


class Failure(str, Enum):
    """Why a read failed."""

    UNAVAILABLE = "unavailable"
    DENIED = "denied"
    RATE_LIMITED = "rate_limited"
    INVALID = "invalid"
    TIMED_OUT = "timed_out"
    STALLED = "stalled"
    UNANSWERED = "unanswered"
    CRASHED = "crashed"
    """The provider panicked."""
    RETIRED = "retired"
    """Never read again."""


# ── Sources ──────────────────────────────────────────────────────────

class Intensity(NamedTuple):
    """An intensity source. Hashable: a dict key."""

    id: str
    """The record's source id, e.g. ``"7.0"``."""
    name: str
    """E.g. ``"grid DK-DK2"``."""
    fidelity: Fidelity


class Device(NamedTuple):
    """A power source. Hashable: a dict key."""

    id: str
    """The record's source id, e.g. ``"3.0"``."""
    name: str
    """E.g. ``"NVIDIA A100"``. Two domains of one chip share it."""
    domain: Domain
    fidelity: Fidelity
    intensity: Optional[Intensity]
    """What its emissions were billed against."""


Part = Union[Domain, Device, None]


# ── Readings ─────────────────────────────────────────────────────────

class Sample(NamedTuple):
    at: datetime
    source: Union[Device, Intensity]
    value: float
    unit: str
    """``"W"``, ``"J"`` (a running total), ``"gCO2/kWh"`` or ``"gCO2eq/kWh"``."""


class ReadFailure(NamedTuple):
    at: datetime
    """When the readout that failed was written."""
    source: Union[Device, Intensity]
    failure: Failure
    detail: Optional[str]
    """The provider's message."""


# ── Usage ────────────────────────────────────────────────────────────

@dataclass(frozen=True)
class DeviceUsage:
    """One device's part of a usage, as the record stores it."""

    energy_kwh: float
    emissions_g: Optional[float]
    """``None`` where it had no intensity."""
    duration_s: float
    """The window's: the span's, the run's or the report's."""

    @property
    def mean_power_w(self) -> float:
        """Energy over the window, in W; 0.0 over no time."""
        return _watts(self.energy_kwh, self.duration_s)


@dataclass(frozen=True)
class Usage:
    """What was used over a window: a span, a run, or several runs summed."""

    duration_s: float
    energy_kwh: float
    emissions_g: Optional[float]
    """``None`` if no intensity was known, or the grams count different things."""
    emissions_unit: Optional[EmissionsUnit]
    """What ``emissions_g`` counts; ``None`` without it."""
    per_device: Dict[Device, DeviceUsage]
    """Each device measured in the window."""
    intensities: Dict[Intensity, Optional[float]]
    """Each intensity billed against, with its mean g/kWh over its devices."""

    @property
    def mean_power_w(self) -> float:
        """Energy over duration, in W; 0.0 over no time."""
        return _watts(self.energy_kwh, self.duration_s)

    def of(self, part: Part) -> Usage:
        """Only that domain's devices, or only that device; zero when it
        drew nothing here. ``None`` is the whole usage."""
        if part is None:
            return self
        if isinstance(part, Domain):
            chosen = {d: u for d, u in self.per_device.items() if d.domain is part}
        elif isinstance(part, Device):
            chosen = {d: u for d, u in self.per_device.items() if d == part}
        else:
            raise TypeError(f"a Domain, a Device or None, not {part!r}")
        return _usage(self.duration_s, sum(u.energy_kwh for u in chosen.values()),
                      _grams(u.emissions_g for u in chosen.values()), self.emissions_unit, chosen)

    def energy(self, part: Part = None) -> float:
        """kWh, of everything or of one domain or device."""
        return self.of(part).energy_kwh

    def emissions(self, part: Part = None) -> Optional[float]:
        """Grams, of everything or of one domain or device."""
        return self.of(part).emissions_g

    def power(self, part: Part = None) -> float:
        """Mean W over the window, of everything or of one domain or device."""
        return self.of(part).mean_power_w

    def equivalents(self) -> Dict[str, float]:
        """``{"km travelled by car": 12.3, ...}``; empty without CO2eq."""
        if self.emissions_g is None or self.emissions_unit is not EmissionsUnit.CO2EQ:
            return {}
        return dict(_native.equivalents(self.emissions_g))


# ── Span, Run, Report ────────────────────────────────────────────────

@dataclass(frozen=True)
class Span:
    """One finished span of a run. An epoch is a span named ``"epoch"``."""

    id: int
    """Unique within the run; repeats share a name."""
    name: str
    children: List[Span]
    """By start."""
    started: datetime
    usage: Usage

    @property
    def parent(self) -> Optional[Span]:
        return self._parent

    def find(self, name: str) -> List[Span]:
        """The descendants with that name, by start."""
        found = []
        for child in self.children:
            if child.name == name:
                found.append(child)
            found.extend(child.find(name))
        return sorted(found, key=lambda span: (span.started, span.id))


@dataclass(frozen=True)
class Run:
    """One run's record."""

    file: str
    name: Optional[str]
    project: Optional[str]
    """E.g. ``"saintslab/codeq"``."""
    started: datetime
    complete: bool
    """``False``: it never finished, and is left out of ``Report.usage``."""
    interrupted: bool
    """``stop()`` was called before all planned epochs ran."""
    epochs_planned: Optional[int]
    """``CarbonTracker(epochs=N)``; ``None`` without epochs."""
    usage: Usage
    """For an incomplete run, summed from its finished top-level spans."""
    spans: List[Span]
    """Every finished span, epochs included, by start."""

    # spans and epochs

    def epochs(self) -> List[Span]:
        """The spans named ``"epoch"``, by start: ``epochs()[0]`` is the first."""
        return [span for span in self.spans if span.name == EPOCH]

    def roots(self) -> List[Span]:
        """The spans with no parent."""
        return [span for span in self.spans if span.parent is None]

    def find(self, name: str) -> List[Span]:
        """Every span with that name, at any depth, by start."""
        return [span for span in self.spans if span.name == name]

    def epoch_durations(self) -> List[float]:
        """Seconds, one per epoch."""
        return [epoch.usage.duration_s for epoch in self.epochs()]

    def epoch_energy(self, part: Part = None) -> List[float]:
        """kWh per epoch, of everything or of one domain or device."""
        return [epoch.usage.energy(part) for epoch in self.epochs()]

    def epoch_power(self, part: Part = None) -> List[float]:
        """Mean W per epoch, of everything or of one domain or device."""
        return [epoch.usage.power(part) for epoch in self.epochs()]

    # devices

    def devices(self, domain: Optional[Domain] = None) -> List[Device]:
        """The devices the run measured, or one domain's."""
        return [d for d in self._devices if domain is None or d.domain is domain]

    def device(self, domain: Domain) -> Device:
        """The run's only device of that domain.

        Raises:
            ValueError: when it has none, or more than one.
        """
        found = self.devices(domain)
        if len(found) != 1:
            names = ", ".join(d.name for d in found) or "none"
            raise ValueError(f"{len(found)} {domain.value} devices ({names}): pick one from devices({domain})")
        return found[0]

    # readings

    def samples(self, part: Union[Domain, Device, Intensity, None] = None) -> List[Sample]:
        """Every raw reading in the run, by time, of everything or of one
        domain, device or intensity. Read from the file on first call."""
        return [s for s in self._readings()[0] if _matches(s.source, part)]

    def failures(self, part: Union[Domain, Device, Intensity, None] = None) -> List[ReadFailure]:
        """Every failed read in the run, by time, of everything or of one
        domain, device or intensity."""
        return [f for f in self._readings()[1] if _matches(f.source, part)]

    def to_pandas(self):
        """One row per span: ``id``, ``parent_id``, ``name``, ``started``,
        ``duration_s``, ``energy_kwh``, ``emissions_g``, and each device's
        energy as ``"<device> (<domain>) energy_kwh"``. Needs pandas."""
        rows = []
        for span in self.spans:
            row = {
                "id": span.id,
                "parent_id": span.parent.id if span.parent else None,
                "name": span.name,
                "started": span.started,
                "duration_s": span.usage.duration_s,
                "energy_kwh": span.usage.energy_kwh,
                "emissions_g": span.usage.emissions_g,
            }
            for device in self._devices:
                row[f"{device.name} ({device.domain.value}) energy_kwh"] = span.usage.energy(device)
            rows.append(row)
        return _pandas().DataFrame(rows)

    def _readings(self):
        cached = self.__dict__.get("_cache")
        if cached is None:
            sources = {**{i.id: i for i in self._intensities}, **{d.id: d for d in self._devices}}
            samples, failures = [], []
            for source_id, found in _native.readings(self.file).items():
                source = sources.get(source_id)
                if source is None:
                    continue
                unit = self._units[source_id]
                samples += [Sample(_time(at), source, value, unit) for at, value in found["samples"]]
                failures += [ReadFailure(_time(at), source, Failure(failure), detail)
                             for at, failure, detail in found["failures"]]
            cached = (sorted(samples, key=lambda s: s.at), sorted(failures, key=lambda f: f.at))
            object.__setattr__(self, "_cache", cached)
        return cached


@dataclass(frozen=True)
class Unreadable:
    file: str
    reason: str


@dataclass(frozen=True)
class Report:
    runs: List[Run]
    """In the order they started."""
    usage: Usage
    """The complete runs, summed. Grams that count different things are
    never added: with both, ``emissions_g`` is ``None``, and
    ``select(emissions_unit=...)`` sums each."""
    unreadable: List[Unreadable]
    _text: Dict[str, object] = field(repr=False, compare=False)

    def latest(self) -> Run:
        """The run that started last.

        Raises:
            LookupError: when there are no runs.
        """
        if not self.runs:
            raise LookupError("no runs")
        return max(self.runs, key=lambda run: run.started)

    def energy(self, part: Optional[Domain] = None) -> float:
        """kWh over the complete runs, of everything or of one domain."""
        return self.usage.energy(part)

    def emissions(self, part: Optional[Domain] = None) -> Optional[float]:
        """Grams over the complete runs, of everything or of one domain."""
        return self.usage.emissions(part)

    def select(self, *, project: Optional[str] = None, name: Optional[str] = None,
               complete: Optional[bool] = None, emissions_unit: Optional[EmissionsUnit] = None) -> Report:
        """The runs that match, read again, so usage, tables and citation
        are over them alone. ``project`` takes the projects below it too."""
        def keep(run: Run) -> bool:
            return (
                (project is None or run.project is not None
                 and (run.project == project or run.project.startswith(project + "/")))
                and (name is None or run.name == name)
                and (complete is None or run.complete == complete)
                and (emissions_unit is None or run.usage.emissions_unit == EmissionsUnit(emissions_unit))
            )
        return _report(_native.report([run.file for run in self.runs if keep(run)], None))

    def citation(self) -> str:
        """2.4.7's ``print_aggregate`` sentence, over ``usage``."""
        return self._text["citation"]

    def table(self, spans: bool = False) -> str:
        """What ``carbontracker report`` prints: the runs table, or the spans table."""
        return self._text["spans" if spans else "runs"]

    def csv(self, spans: bool = False) -> str:
        """One row per run, or per span path, at full precision."""
        return self._text["spans_csv" if spans else "runs_csv"]

    def to_pandas(self):
        """One row per run. Needs pandas."""
        return _pandas().DataFrame([
            {
                "file": run.file,
                "name": run.name,
                "project": run.project,
                "started": run.started,
                "complete": run.complete,
                "interrupted": run.interrupted,
                "duration_s": run.usage.duration_s,
                "energy_kwh": run.usage.energy_kwh,
                "emissions_g": run.usage.emissions_g,
                "emissions_unit": run.usage.emissions_unit.value if run.usage.emissions_unit else None,
            }
            for run in self.runs
        ])

    def __iter__(self) -> Iterator[Run]:
        return iter(self.runs)

    def __len__(self) -> int:
        return len(self.runs)

    def __str__(self) -> str:
        return self.table()


def report(*paths: Union[str, os.PathLike], project: Optional[str] = None) -> Report:
    """The runs recorded in ``.ct`` files under ``paths``, folders searched
    recursively. With ``project``, only the runs of that project and the
    projects below it; with no paths, those linked from the project's folder
    on this machine.

    Raises:
        FileNotFoundError: for a path that is not there, or a project with
            no folder on this machine.
        ValueError: for a project name that cannot be one.
    """
    return _report(_native.report([os.fspath(path) for path in paths], project))


# ── Building from the native dicts ───────────────────────────────────

def _report(raw: dict) -> Report:
    runs = [_run(item) for item in raw["runs"]]
    complete = [run.usage for run in runs if run.complete]
    units = {usage.emissions_unit for usage in complete if usage.emissions_g is not None}
    duration = sum(usage.duration_s for usage in complete)
    summed: Dict[Device, list] = {}
    for usage in complete:
        for device, used in usage.per_device.items():
            kwh, grams = summed.get(device, (0.0, None))
            summed[device] = (kwh + used.energy_kwh, _grams([grams, used.emissions_g]))
    mixed = len(units) > 1
    per_device = {d: DeviceUsage(kwh, None if mixed else grams, duration) for d, (kwh, grams) in summed.items()}
    total = _usage(
        duration,
        sum(usage.energy_kwh for usage in complete),
        None if mixed else _grams(usage.emissions_g for usage in complete),
        next(iter(units)) if len(units) == 1 else None,
        per_device,
    )
    return Report(runs, total, [Unreadable(**file) for file in raw["unreadable"]], raw["text"])


def _run(item: dict) -> Run:
    started, last = _time(item["started"]), _time(item["last"])
    intensities, devices, units = {}, {}, {}
    for source in item["sources"]:
        if source["role"] == "intensity":
            intensities[source["id"]] = Intensity(source["id"], source["name"], Fidelity(source["fidelity"]))
            units[source["id"]] = source["unit"] + "/kWh"
    for source in item["sources"]:
        if source["role"] == "power":
            devices[source["id"]] = Device(
                source["id"], source["name"], Domain(source["domain"]), Fidelity(source["fidelity"]),
                intensities.get(item["pairs"].get(source["id"])))
            units[source["id"]] = source["unit"]
    unit = next((EmissionsUnit(units[i].removesuffix("/kWh")) for i in intensities), None)

    def per_device(per_source: dict, duration: float) -> Dict[Device, DeviceUsage]:
        return {
            devices[id]: DeviceUsage(used["energy_kwh"], used["emissions_g"], duration)
            for id, used in per_source.items()
            if id in devices
        }

    spans: Dict[int, Span] = {}
    for raw in item["spans"]:
        usage = _usage(raw["duration_s"], raw["energy_kwh"], raw["emissions_g"], unit,
                       per_device(raw["per_source"], raw["duration_s"]))
        spans[raw["id"]] = Span(raw["id"], raw["name"], [], _time(raw["started"]), usage)
    for raw in item["spans"]:
        span = spans[raw["id"]]
        parent = spans.get(raw["parent"]) if raw["parent"] is not None else None
        object.__setattr__(span, "_parent", parent)
        if parent is not None:
            parent.children.append(span)
    ordered = sorted(spans.values(), key=lambda span: (span.started, span.id))

    if item["complete"]:
        means = {intensities[id]: mean for id, mean in item["intensity_means"].items() if id in intensities}
        usage = _usage(item["duration_s"], item["energy_kwh"], item["emissions_g"], unit,
                       per_device(item["per_source"], item["duration_s"]), means)
    else:
        duration = (last - started).total_seconds()
        roots = [span for span in ordered if span.parent is None]
        summed: Dict[Device, list] = {}
        for span in roots:
            for device, used in span.usage.per_device.items():
                kwh, grams = summed.get(device, (0.0, None))
                summed[device] = (kwh + used.energy_kwh, _grams([grams, used.emissions_g]))
        usage = _usage(duration, sum(s.usage.energy_kwh for s in roots), _grams(s.usage.emissions_g for s in roots),
                       unit, {d: DeviceUsage(kwh, grams, duration) for d, (kwh, grams) in summed.items()})

    run = Run(
        file=item["file"],
        name=item["name"],
        project=item["project"],
        started=started,
        complete=item["complete"],
        interrupted=item["interrupted"],
        epochs_planned=item["epochs_planned"],
        usage=usage,
        spans=ordered,
    )
    object.__setattr__(run, "_devices", list(devices.values()))
    object.__setattr__(run, "_intensities", list(intensities.values()))
    object.__setattr__(run, "_units", units)
    return run


def _usage(duration_s, energy_kwh, emissions_g, unit, per_device, means=None) -> Usage:
    """A usage; without ``means``, each intensity's mean worked out from its devices."""
    if means is None:
        means = {}
        for device, used in per_device.items():
            if device.intensity is not None:
                kwh, grams = means.get(device.intensity, (0.0, None))
                means[device.intensity] = (kwh + used.energy_kwh, _grams([grams, used.emissions_g]))
        means = {i: (grams / kwh if grams is not None and kwh > 0 else None) for i, (kwh, grams) in means.items()}
    return Usage(duration_s, energy_kwh, emissions_g, unit if emissions_g is not None else None, per_device, means)


def _matches(source, part) -> bool:
    if part is None:
        return True
    if isinstance(part, Domain):
        return isinstance(source, Device) and source.domain is part
    return source == part


def _watts(kwh: float, seconds: float) -> float:
    return kwh * 3.6e6 / seconds if seconds > 0 else 0.0


def _time(seconds: float) -> datetime:
    return datetime.fromtimestamp(seconds, tz=timezone.utc)


def _grams(values) -> Optional[float]:
    """The sum of the grams known; ``None`` if none are."""
    known = [value for value in values if value is not None]
    return sum(known) if known else None


def _pandas():
    try:
        import pandas
    except ImportError as error:
        raise ImportError("to_pandas() needs pandas: pip install pandas") from error
    return pandas
