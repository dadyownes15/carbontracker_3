"""carbontracker 2.4.7's ``parser``, over the runs' records: the total and
its sentence for a paper. See ``carbontracker.report`` for the rest."""

from __future__ import annotations

import math
from typing import Dict, Tuple

from . import _native
from .report import report


def aggregate_consumption(log_dir) -> Tuple[float, float, Dict[str, float]]:
    """The complete runs under ``log_dir``: (kWh, grams, {unit: amount}).
    The grams are NaN when no run had a grid intensity. What equivalents
    there are need CO2eq.

    Raises:
        ValueError: when the runs' grams count different things, such as
            gCO2 and gCO2eq, which can't be added into one figure.
    """
    total = report(log_dir).total
    if not total.emissions_g:
        return total.energy_kwh, math.nan, {}
    if len(total.emissions_g) > 1:
        units = ", ".join(sorted(total.emissions_g))
        raise ValueError(f"the runs under {log_dir} count different things ({units}), which can't be added")
    ((unit, grams),) = total.emissions_g.items()
    equivalents = dict(_native.equivalents(grams)) if unit == "gCO2eq" else {}
    return total.energy_kwh, grams, equivalents


def print_aggregate(log_dir) -> None:
    """Prints the sentence for a paper, then what the total leaves out."""
    found = report(log_dir)
    print(found._text["citation"])
    for note in found._text["notes"]:
        print(note)
