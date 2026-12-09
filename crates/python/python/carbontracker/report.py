"""``report(*paths)``: the runs recorded in ``.ct`` files, read back.

    from carbontracker import report, Domain

    found = report("logs/")
    found = report(project="saintslab/codeq")   # every run of it on this machine
    found.usage.energy_kwh                      # the complete runs, summed
    print(found)                                # the runs table
    print(found.citation())                     # the sentence for a paper

    run = found.latest()
    run.usage.of(Domain.GPU).energy_kwh
    [epoch.usage.duration_s for epoch in run.epochs]
    run.usage.series(run.usage.devices[0]).power()   # raw readings, in W

A report holds runs, a run holds spans, and each of them has a ``Usage``:
the one place numbers and readings live. ``Device`` and ``Intensity`` say
which source; a ``Usage`` says how much it used and what it read over its
window. Units are in the field names; times are UTC.

The read-back ``Usage`` and ``Span`` live in this module, apart from the
tracker's ``carbontracker.Usage`` and ``carbontracker.Span``:

    from carbontracker.report import Usage, Span
"""

from __future__ import annotations

import os
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from enum import Enum
from typing import Dict, Iterator, List, NamedTuple, Optional, Tuple, Union

from . import _native

__all__ = [
    "Device", "Domain", "EmissionsUnit", "Failure", "Fidelity", "Intensity", "ReadFailure", "Report", "Run",
    "Sample", "Series", "Span", "Unit", "Unreadable", "Usage", "report",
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


class Unit(str, Enum):
    """The unit of a source's raw readings."""

    WATTS = "W"
    """Power at one moment."""
    JOULES = "J"
    """A running total of energy."""
    GCO2_PER_KWH = "gCO2/kWh"
    GCO2EQ_PER_KWH = "gCO2eq/kWh"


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

@dataclass(frozen=True)
class Intensity:
    """Which intensity source, not how much. Hashable: a dict key."""

    id: str
    """The record's source id, e.g. ``"7.0"``."""
    name: str
    """For people, e.g. ``"grid DK-DK2"``."""
    fidelity: Fidelity
    unit: Unit


@dataclass(frozen=True)
class Device:
    """Which power source, not how much. Hashable: a dict key."""

    id: str
    """The record's source id, e.g. ``"3.0"``."""
    name: str
    """The device, e.g. ``"NVIDIA A100 #0"``. Two domains of one chip share it."""
    domain: Domain
    fidelity: Fidelity
    unit: Unit
    """Of its raw readings: ``Unit.WATTS`` or ``Unit.JOULES``."""
    intensity: Optional[Intensity]
    """What its emissions were billed against."""


Source = Union[Device, Intensity]


# ── Readings ─────────────────────────────────────────────────────────

class Sample(NamedTuple):
    at: datetime
    """UTC."""
    value: float
    """In the series' unit."""


@dataclass(frozen=True)
class Series:
    """A source's raw readings, as read."""

    unit: Unit
    samples: List[Sample]
    """By time."""

    def power(self) -> Series:
        """In W: unchanged for W; for J, the slope between consecutive
        totals, stamped at the midpoint.

        Raises:
            ValueError: for an intensity's readings.
        """
        if self.unit is Unit.WATTS:
            return self
        if self.unit is not Unit.JOULES:
            raise ValueError(f"readings in {self.unit.value} are not power")
        slopes = []
        for (t0, j0), (t1, j1) in zip(self.samples, self.samples[1:]):
            seconds = (t1 - t0).total_seconds()
            if seconds > 0:
                slopes.append(Sample(t0 + (t1 - t0) / 2, (j1 - j0) / seconds))
        return Series(Unit.WATTS, slopes)

    def between(self, start: datetime, end: datetime) -> Series:
        """The samples from ``start`` to ``end``, both included."""
        return Series(self.unit, [sample for sample in self.samples if start <= sample.at <= end])

    def to_pandas(self):
        """Columns ``at`` and ``value``. Needs pandas."""
        return _pandas().DataFrame(self.samples, columns=["at", "value"])

    def __iter__(self) -> Iterator[Sample]:
        return iter(self.samples)

    def __len__(self) -> int:
        return len(self.samples)


@dataclass(frozen=True)
class ReadFailure:
    at: datetime
    """When the readout that failed was written. UTC."""
    failure: Failure
    detail: Optional[str]
    """The provider's message."""


class _Readings:
    """One run's raw readings, read from its file the first time any are
    asked for, then kept."""

    def __init__(self, file: str):
        self.file = file
        self._found: Optional[Dict[str, dict]] = None

    def of(self, source_id: str) -> dict:
        if self._found is None:
            self._found = dict(_native.readings(self.file))
        return self._found.get(source_id, {"samples": [], "failures": []})


class _Window(NamedTuple):
    """Where a usage's readings come from: one run's file, over a time span."""

    readings: _Readings
    start: datetime
    end: datetime
    sources: frozenset


# ── Usage ────────────────────────────────────────────────────────────

@dataclass(frozen=True)
class Usage:
    """What was used over a window: a span, a run, or several runs summed."""

    duration_s: float
    energy_kwh: float
    emissions_g: Optional[float]
    """``None`` if no intensity was known, or the grams count different things."""
    emissions_unit: Optional[EmissionsUnit]
    """What ``emissions_g`` counts; ``None`` without it."""
    devices: List[Device]
    """The power sources measured in this window."""
    intensities: List[Intensity]
    """What their emissions were billed against."""

    @property
    def mean_power_w(self) -> float:
        """``energy_kwh`` over ``duration_s``, in W; 0.0 over no time."""
        return self.energy_kwh * 3.6e6 / self.duration_s if self.duration_s > 0 else 0.0

    @property
    def intensity_g_per_kwh(self) -> Optional[float]:
        """``emissions_g`` over ``energy_kwh``; ``None`` without either."""
        if self.emissions_g is None or self.energy_kwh <= 0:
            return None
        return self.emissions_g / self.energy_kwh

    def of(self, part: Union[Domain, Device, Intensity, str]) -> Usage:
        """Only that domain's devices, that device, or the devices billed
        against that intensity. A string names a device or an intensity.

        Raises:
            KeyError: for a device or intensity not measured here.
            ValueError: for a name that more than one device has.
        """
        if isinstance(part, Domain):
            chosen = [device for device in self.devices if device.domain is part]
        elif isinstance(part, Intensity):
            if part not in self.intensities:
                raise KeyError(part)
            chosen = [device for device in self.devices if device.intensity == part]
        else:
            source = self._source(part)
            if isinstance(source, Intensity):
                return self.of(source)
            chosen = [source]
        return self._only(chosen)

    def by_device(self) -> Dict[Device, Usage]:
        return {device: self._only([device]) for device in self.devices}

    def by_domain(self) -> Dict[Domain, Usage]:
        domains = dict.fromkeys(device.domain for device in self.devices)
        return {domain: self.of(domain) for domain in domains}

    def series(self, source: Union[Device, Intensity, str]) -> Series:
        """That source's raw readings in this window: W or J for a device,
        g/kWh for an intensity. Read from the file(s) on first call, then
        kept. Across several runs, each run's readings in time order."""
        source = self._source(source)
        samples = []
        for window in self._windows:
            if source in window.sources:
                for at, value in window.readings.of(source.id)["samples"]:
                    at = _time(at)
                    if window.start <= at <= window.end:
                        samples.append(Sample(at, value))
        samples.sort(key=lambda sample: sample.at)
        return Series(source.unit, samples)

    def failures(self, source: Union[Device, Intensity, str]) -> List[ReadFailure]:
        """That source's failed reads in this window."""
        source = self._source(source)
        found = []
        for window in self._windows:
            if source in window.sources:
                for at, failure, detail in window.readings.of(source.id)["failures"]:
                    at = _time(at)
                    if window.start <= at <= window.end:
                        found.append(ReadFailure(at, Failure(failure), detail))
        found.sort(key=lambda failed: failed.at)
        return found

    def equivalents(self) -> Dict[str, float]:
        """``{"km travelled by car": 12.3, ...}``; empty without CO2eq."""
        if self.emissions_g is None or self.emissions_unit is not EmissionsUnit.CO2EQ:
            return {}
        return dict(_native.equivalents(self.emissions_g))

    # ── private ──

    @classmethod
    def _make(cls, duration_s, energy_kwh, emissions_g, emissions_unit, per_device, windows) -> Usage:
        """A usage of ``per_device`` ({Device: (kWh, grams)}), read from ``windows``."""
        devices = list(per_device)
        intensities = list(dict.fromkeys(d.intensity for d in devices if d.intensity is not None))
        usage = cls(duration_s, energy_kwh, emissions_g, emissions_unit if emissions_g is not None else None,
                    devices, intensities)
        object.__setattr__(usage, "_per_device", per_device)
        object.__setattr__(usage, "_windows", windows)
        return usage

    def _only(self, devices: List[Device]) -> Usage:
        per_device = {device: self._per_device[device] for device in devices}
        energy = sum(kwh for kwh, _ in per_device.values())
        return Usage._make(self.duration_s, energy, _grams(g for _, g in per_device.values()),
                           self.emissions_unit, per_device, self._windows)

    def _source(self, source: Union[Device, Intensity, str]) -> Source:
        if isinstance(source, (Device, Intensity)):
            if source not in self.devices and source not in self.intensities:
                raise KeyError(source)
            return source
        named = [s for s in [*self.devices, *self.intensities] if s.name == source]
        if not named:
            raise KeyError(source)
        if len(named) > 1:
            domains = ", ".join(s.domain.value for s in named if isinstance(s, Device))
            raise ValueError(f"{source!r} names more than one device ({domains}): pass the Device")
        return named[0]


# ── Report, Run, Span ────────────────────────────────────────────────

@dataclass(frozen=True)
class Span:
    """One finished span of a run. An epoch is a span named ``"epoch"``."""

    id: int
    """Unique within the run."""
    name: str
    """``"epoch"``, ``"eval"``, …; repeats share it."""
    children: List[Span]
    """By start."""
    started: datetime
    """UTC."""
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
    """For people."""
    project: Optional[str]
    """E.g. ``"saintslab/codeq"``."""
    started: datetime
    """UTC."""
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

    @property
    def epochs(self) -> List[Span]:
        """The spans named ``"epoch"``, by start: ``epochs[0]`` is the first."""
        return [span for span in self.spans if span.name == EPOCH]

    @property
    def roots(self) -> List[Span]:
        """The spans with no parent."""
        return [span for span in self.spans if span.parent is None]

    def find(self, name: str) -> List[Span]:
        """Every span with that name, at any depth, by start."""
        return [span for span in self.spans if span.name == name]

    def to_pandas(self):
        """One row per span: ``id``, ``parent_id``, ``name``, ``started``,
        ``duration_s``, ``energy_kwh``, ``emissions_g``, and the energy of
        each device as ``"<device> (<domain>) energy_kwh"``. Needs pandas."""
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
            for device in self.usage.devices:
                used = span.usage._per_device.get(device)
                row[f"{device.name} ({device.domain.value}) energy_kwh"] = used[0] if used else 0.0
            rows.append(row)
        return _pandas().DataFrame(rows)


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

    def select(self, *, project: Optional[str] = None, name: Optional[str] = None,
               complete: Optional[bool] = None, emissions_unit: Optional[EmissionsUnit] = None) -> Report:
        """The runs that match, with ``usage``, tables and citation over them.
        ``project`` takes the projects below it too."""
        def keep(run: Run) -> bool:
            return (
                (project is None or run.project is not None
                 and (run.project == project or run.project.startswith(project + "/")))
                and (name is None or run.name == name)
                and (complete is None or run.complete == complete)
                and (emissions_unit is None or run.usage.emissions_unit == EmissionsUnit(emissions_unit))
            )
        files = [run.file for run in self.runs if keep(run)]
        return _report(_native.report(files, None))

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
    per_device: Dict[Device, Tuple[float, Optional[float]]] = {}
    for usage in complete:
        for device, (kwh, grams) in usage._per_device.items():
            known_kwh, known_grams = per_device.get(device, (0.0, None))
            per_device[device] = (known_kwh + kwh, _grams([known_grams, grams]) if len(units) <= 1 else None)
    total = Usage._make(
        sum(usage.duration_s for usage in complete),
        sum(usage.energy_kwh for usage in complete),
        _grams(usage.emissions_g for usage in complete) if len(units) <= 1 else None,
        next(iter(units)) if len(units) == 1 else None,
        per_device,
        [window for usage in complete for window in usage._windows],
    )
    return Report(
        runs=runs,
        usage=total,
        unreadable=[Unreadable(**file) for file in raw["unreadable"]],
        _text=raw["text"],
    )


def _run(item: dict) -> Run:
    readings = _Readings(item["file"])
    started, last = _time(item["started"]), _time(item["last"])
    intensities, devices = {}, {}
    for source in item["sources"]:
        if source["role"] == "intensity":
            intensities[source["id"]] = Intensity(
                source["id"], source["name"], Fidelity(source["fidelity"]), Unit(source["unit"] + "/kWh"))
    for source in item["sources"]:
        if source["role"] == "power":
            devices[source["id"]] = Device(
                source["id"], source["name"], Domain(source["domain"]), Fidelity(source["fidelity"]),
                Unit(source["unit"]), intensities.get(item["pairs"].get(source["id"])))
    unit = next(
        (EmissionsUnit(i.unit.value.removesuffix("/kWh")) for i in intensities.values()), None)

    def per_device(per_source: dict) -> Dict[Device, Tuple[float, Optional[float]]]:
        return {
            devices[id]: (used["energy_kwh"], used["emissions_g"])
            for id, used in per_source.items()
            if id in devices
        }

    def window(start: datetime, end: datetime, used: dict) -> _Window:
        sources = frozenset([*used, *(d.intensity for d in used if d.intensity is not None)])
        return _Window(readings, start, end, sources)

    spans: Dict[int, Span] = {}
    for raw in item["spans"]:
        start = _time(raw["started"])
        end = _time(raw["stopped"]) if raw["stopped"] is not None else start + timedelta(seconds=raw["duration_s"])
        used = per_device(raw["per_source"])
        usage = Usage._make(raw["duration_s"], raw["energy_kwh"], raw["emissions_g"], unit, used,
                            [window(start, end, used)])
        spans[raw["id"]] = Span(raw["id"], raw["name"], [], start, usage)
    for raw in item["spans"]:
        span = spans[raw["id"]]
        parent = spans.get(raw["parent"]) if raw["parent"] is not None else None
        object.__setattr__(span, "_parent", parent)
        if parent is not None:
            parent.children.append(span)
    ordered = sorted(spans.values(), key=lambda span: (span.started, span.id))

    if item["complete"]:
        used = per_device(item["per_source"])
        usage = Usage._make(item["duration_s"], item["energy_kwh"], item["emissions_g"], unit, used,
                            [window(*_WHOLE, used)])
    else:
        roots = [span for span in ordered if span.parent is None]
        used: Dict[Device, Tuple[float, Optional[float]]] = {}
        for span in roots:
            for device, (kwh, grams) in span.usage._per_device.items():
                known_kwh, known_grams = used.get(device, (0.0, None))
                used[device] = (known_kwh + kwh, _grams([known_grams, grams]))
        usage = Usage._make((last - started).total_seconds(), sum(s.usage.energy_kwh for s in roots),
                            _grams(s.usage.emissions_g for s in roots), unit, used,
                            [window(*_WHOLE, used)])

    return Run(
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


_WHOLE = (datetime.min.replace(tzinfo=timezone.utc), datetime.max.replace(tzinfo=timezone.utc))
"""A run's window: every reading in its file, whenever it was taken."""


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
