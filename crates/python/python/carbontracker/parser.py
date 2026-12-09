"""carbontracker 2.4.7's ``parser``, over the runs' records: the total and
its sentence for a paper. See ``carbontracker.report`` for the rest.

2.4.7's other functions read its text logs, which carbontracker 3 no longer
writes; each now raises ``AttributeError`` naming what replaces it."""

from __future__ import annotations

import math
from typing import Dict, Tuple

from .report import report


def aggregate_consumption(log_dir) -> Tuple[float, float, Dict[str, float]]:
    """The complete runs under ``log_dir``: (kWh, grams, {unit: amount}).
    The grams are NaN when no run had a grid intensity. What equivalents
    there are need CO2eq.

    Raises:
        ValueError: when the runs' grams count different things, such as
            gCO2 and gCO2eq, which can't be added into one figure.
    """
    found = report(log_dir)
    units = sorted({
        run.usage.emissions_unit.value
        for run in found.runs
        if run.complete and run.usage.emissions_unit is not None
    })
    if len(units) > 1:
        raise ValueError(f"the runs under {log_dir} count different things ({', '.join(units)}), which can't be added")
    total = found.usage
    if total.emissions_g is None:
        return total.energy_kwh, math.nan, {}
    return total.energy_kwh, total.emissions_g, total.equivalents()


def print_aggregate(log_dir) -> None:
    """Prints the sentence for a paper, then what the total leaves out."""
    found = report(log_dir)
    print(found.citation())
    for note in found._text["notes"]:
        print(note)


_REPLACED = {
    "parse_all_logs": "carbontracker.report(log_dir).runs",
    "parse_logs": "carbontracker.report(log_dir).latest()",
    "get_most_recent_logs": "carbontracker.report(log_dir).latest()",
    "get_all_logs": "carbontracker.report(log_dir).runs and .unreadable",
    "get_consumption": "run.usage",
    "get_early_stop": "run.interrupted",
    "get_devices": "run.usage.devices",
    "get_epoch_durations": "[epoch.usage.duration_s for epoch in run.epochs]",
    "get_avg_power_usages": "[epoch.usage.of(device).mean_power_w for epoch in run.epochs]",
    "extract_measurements": "run.usage",
    "get_time": "run.usage.duration_s",
    "get_stats": "run.usage",
    "parse_equivalents": "run.usage.equivalents()",
}


def __getattr__(name: str):
    if name in _REPLACED:
        raise AttributeError(
            f"carbontracker.parser.{name} read carbontracker 2.4.7's text logs, which carbontracker 3 "
            f"no longer writes: use {_REPLACED[name]}"
        )
    raise AttributeError(f"module 'carbontracker.parser' has no attribute {name!r}")
