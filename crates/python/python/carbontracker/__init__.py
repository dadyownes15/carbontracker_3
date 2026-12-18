"""carbontracker: track and predict the energy use and carbon footprint of
training deep learning models.

    from carbontracker.tracker import CarbonTracker

The ``carbontracker`` command tracks a whole command from outside;
``report(*paths)`` reads the runs recorded back.
"""

from . import parser
from .report import Domain, Fidelity, Report, report
from .types import ExternalUsage, Prediction, ProfilerSpanReport, Session, Source, Usage
from .spans import RunningSpan, Span
from .tracker import CarbonTracker, TrackingError, track

__all__ = [
    "CarbonTracker", "Domain", "ExternalUsage", "Fidelity", "Prediction", "ProfilerSpanReport", "Report", "RunningSpan", "Session", "Source", "Span", "TrackingError", "Usage",
    "report", "track",
]
