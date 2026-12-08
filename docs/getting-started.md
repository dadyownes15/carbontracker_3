# Getting started
## Installation
**carbontracker** 3 is installed with pip from its release on GitHub:
~~~bash
pip install --no-index --find-links https://github.com/dadyownes15/carbontracker_3/releases/expanded_assets/v3.0.0.dev2 carbontracker
~~~

It requires Python 3.9 or later. To get accurate measurements for applications using GPUs, please make sure [NVML](https://developer.nvidia.com/nvidia-management-library-nvml) is installed.

## Example usage (CLI)
[See documentation for list of CLI options](documentation/CLI.md).

~~~bash
$ carbontracker python script.py
~~~

Example output:
```
CarbonTracker: gathering sources…
CarbonTracker: power      Apple M2 Pro (system, cpu, gpu, ane, ram)  measured
CarbonTracker: intensity  DK                                         modelled by country-average
CarbonTracker: forecast   DK, next 24 h                              modelled by projection
CarbonTracker: ready. Starting python script.py
...
CarbonTracker: python script.py summary:
	Time:       0:00:03
	Energy:     0.0000240 kWh
	Intensity:  143 gCO2eq/kWh (average)
	CO2eq:      0.00345 g
	This is equivalent to:
	0.0000323 km travelled by car
	Logs:       ./logs/run-20261104_020815-ymdwd6xg
CarbonTracker: WARNING - part of this total is an estimate, not measured on this machine: modelled grid DK
```

## Example usage (Python)
[See documentation for CarbonTracker class](documentation/CarbonTracker.md).

~~~python
from carbontracker.tracker import CarbonTracker

tracker = CarbonTracker(epochs=max_epochs)
# Training loop.
for epoch in range(max_epochs):
    tracker.epoch_start()
    # Your model training.
    tracker.epoch_end()

# Optional: Add a stop in case of early termination before all monitor_epochs has
# been monitored to ensure that actual consumption is reported.
tracker.stop()
~~~

Example output:
~~~
CarbonTracker: 
Predicted consumption for 10 epoch(s):
	Time:	0:00:30
	Energy:	0.000208511156 kWh
	CO2eq:	0.029879736158 g
	This is equivalent to:
	0.000279772810 km travelled by car
CarbonTracker: 
Actual consumption:
	Time:	0:00:30
	Energy:	0.000276530224 kWh
	CO2eq:	0.039626897207 g
	This is equivalent to:
	0.000371038363 km travelled by car
CarbonTracker: grid DK, 143 gCO2eq/kWh avg (modelled)
CarbonTracker: Finished monitoring.
~~~

`stop()` returns the same numbers, as a `Session`: `tracker.stop().total` is `Usage(energy_kwh=..., emissions_g=...)`.
