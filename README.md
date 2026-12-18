# carbontracker

Carbontracker records the energy use and carbon emissions of machine learning,
and of any other program you run. The goal is to make it easy for researchers
to know what their experiments cost, without the tracking costing the
experiment anything.

## Installation

```sh
pip install --no-index --find-links https://github.com/dadyownes15/carbontracker_3/releases/expanded_assets/v3.0.0.dev4 carbontracker
```

This gives you two interfaces: a Python API and a command-line interface
(CLI). See [Compatibility](#compatibility) for supported platforms.

## Tracking your first script

The quickest way to start is the CLI. Put `carbontracker` in front of the
command you normally run:

```sh
carbontracker python train.py
```

Your command runs as usual while Carbontracker measures power use and
carbon intensity alongside it. When the command finishes, it prints a short
summary:

```text
CarbonTracker: gathering sources…
CarbonTracker: power      live       system (macmon)
CarbonTracker:            live       cpu, gpu, ane, ram (ioreport)
CarbonTracker: intensity  live       DK-DK2 (energinet)
CarbonTracker: ready. Starting python train.py

CarbonTracker: python train.py summary:
	Time:       0:00:46
	Energy:     0.000194 kWh
	Intensity:  101 gCO2/kWh (average)
	CO2:        0.0196 g
	Logs:       ./logs/run-20261209_101729-rtxygwfg
```

> [!NOTE]
> **Linux: measuring the CPU needs root access.** On Linux, Carbontracker
> reads the CPU's energy counters (Intel RAPL), which most systems let only
> root read. Without access, it falls back to a generic estimate based on the
> CPU's rated power (TDP), which is far less accurate. To let a normal user
> read the counters, run this once after each boot:
>
> ```sh
> sudo chmod o+r /sys/class/powercap/intel-rapl:*/energy_uj
> ```
>
> Run `carbontracker check` to see which source it uses.

## Tracking using the Python API

For some use cases, the Python API is a better fit. Among other things, it
allows tracking at a finer granularity (with spans) and enables carbon-aware
programs that adjust their execution to real-time emissions.

### Training loop

Mark each epoch. After the first one, Carbontracker predicts the whole run.

```python
from carbontracker import CarbonTracker

tracker = CarbonTracker(epochs=max_epochs, log_dir="logs")

for epoch in range(max_epochs):
    tracker.epoch_start()
    train_one_epoch()
    tracker.epoch_end()

# Optional. Stops early if training ends before max_epochs, so the report
# covers what actually ran.
session = tracker.stop()
print(session.total)
```

```text
Usage(energy_kwh=0.00027653022375851463, emissions_g=0.03962689720728912)
```

### Spans

Wrap any part of your code in a span to see which part costs what.

```python
from carbontracker import CarbonTracker, report

with CarbonTracker(epochs=3, log_dir="logs") as tracker:
    for epoch in range(3):
        tracker.epoch_start()
        with tracker.span("train") as span:
            train_one_epoch()
            # Records the work done in the span, so the cost can be read per sample.
            span.mark("samples", 512)
        with tracker.span("eval"):
            evaluate()
        tracker.epoch_end()

print(report("logs").table(spans=True))
```

```text
Span         Count   Total    Mean     Min     Max       CO2eq
epoch/train      3  60.8 J  20.3 J  12.5 J  25.6 J   0.00242 g
epoch/eval       3  21.5 J  7.16 J  6.19 J  7.96 J  0.000855 g
epoch            3  82.3 J  27.4 J  18.7 J  33.5 J   0.00328 g
```

Code with no handle to its span, such as a decorated function, marks the
span running here with `tracker.mark`, else the open epoch. A dict reports
several kinds of work in one mark.

Prefer `with`: it always ends the span and nests spans by your code's
structure. Where a `with` cannot reach, such as separate start and end
callbacks, `span = tracker.span("batch").start()` and `span.stop()` measure
the same way, and the span counts as open around the code in between.

```python
@tracker.span("step")
def step(batch):
    loss = model(batch)
    tracker.mark({"samples": len(batch), "tokens": count_tokens(batch)})
```

### Carbon budget

Predict the whole run's emissions as you go, and stop training before it
goes over a budget.

```python
from carbontracker import CarbonTracker

budget_g = 50.0  # grams of CO2eq for the whole run

tracker = CarbonTracker(epochs=max_epochs, log_dir="logs")

for epoch in range(max_epochs):
    tracker.epoch_start()
    train_one_epoch()
    tracker.epoch_end()

    # The expected cost of all max_epochs, from the epochs measured so far.
    # Where the grid publishes a forecast, the remaining time is billed at the
    # forecast intensity, not just today's.
    prediction = tracker.predict()
    # Waits for three epochs, so one unusual epoch can't stop the run.
    if prediction is None or prediction.measured < 3:
        continue
    predicted_g = prediction.total.emissions_g
    if predicted_g is not None and predicted_g > budget_g:
        print(f"Stopping after {epoch + 1} epochs: the full run would emit "
              f"{predicted_g:.1f} g, over the {budget_g:.0f} g budget")
        break

session = tracker.stop()
print(session.total)
```

```text
Stopping after 7 epochs: the full run would emit 61.3 g, over the 50 g budget
Usage(energy_kwh=0.1404, emissions_g=19.66)
```

### Decorator

Decorate a function to track every call to it.

```python
from carbontracker import track

@track
def fine_tune():
    ...

fine_tune()
```

## Checking available data providers

Tracking emissions takes two kinds of measurement: how much power your
machine draws, and how much carbon the electricity it uses emits (the grid's
carbon intensity). Carbontracker gets each from a data provider, and picks
the best one it can reach for your machine and location.

To see what it measures on your machine, and how, run:

```sh
carbontracker check
```

```text
Emitting 0.5 gCO2/h right now (PUE 1.58)

power     3.7 W                live      system 3.3 W (macmon)
                                         cpu 0.2 W, gpu 0.1 W, ane 0.0 W, ram 0.1 W (ioreport)
location  DK-DK2               live      (ip-geolocation)
intensity 87 gCO2/kWh          live      DK-DK2 (energinet)
forecast  13.3 h ahead         live      DK-DK2 (energinet-forecast)

check -v lists every candidate and why it was or wasn't chosen
```

Add `-v` to list every candidate provider and why it was or wasn't chosen.

### Power

Carbontracker measures each device with the most accurate source it can
reach, and falls back to an estimate where it can't measure.

| Hardware | Source | Notes |
|---|---|---|
| Intel CPUs and memory (Linux) | RAPL energy counters | Readable by root only on most systems; see the note above |
| NVIDIA GPUs | NVML | Volta and newer are read by their energy counter; older GPUs by their power reading |
| Apple silicon (CPU, GPU, Neural Engine, memory) | IOReport | No sudo needed |
| Apple silicon (whole machine) | macmon | No sudo needed |
| Apple silicon | powermetrics | Used only if sudo is already cached |
| Any CPU | Generic estimate | The CPU's rated power (TDP) at an assumed load. Used when nothing can be measured; far less accurate |

You can also state power yourself with `--power`, `--cpu-power` or
`--gpu-power` on the command line, or the same keywords in Python.

### Carbon intensity

Carbontracker finds your location from your IP address, or from `--zone`,
`--country` or `--coordinates`, and picks the best source for that grid.

| Source | Covers | Live | Forecast | API key |
|---|---|---|---|---|
| Energinet | Denmark (DK1, DK2) | Yes | Yes | No |
| NESO Carbon Intensity | Great Britain, nationally or by region | Yes | Yes | No |
| Energy-Charts (Fraunhofer ISE) | 37 countries, listed below | Yes | Yes | No |
| Electricity Maps | Worldwide, depending on your plan | Yes | Yes | Yes |
| Country average | Every country, from a built-in table | No | No | No |
| World average | Anywhere | No | No | No |

> [!NOTE]
> Energy-Charts covers Austria, Belgium, Bosnia and Herzegovina, Bulgaria,
> Croatia, Cyprus, Czechia, Denmark, Estonia, Finland, France, Georgia,
> Germany, Greece, Hungary, Ireland, Italy, Kosovo, Latvia, Lithuania,
> Luxembourg, Moldova, Montenegro, the Netherlands, North Macedonia, Norway,
> Poland, Portugal, Romania, Serbia, Slovakia, Slovenia, Spain, Sweden,
> Switzerland, Ukraine and the United Kingdom.

You can also state an intensity with `--intensity`, or use the world average
with `--global`, which contacts no one.

## Generating reports

Every tracked run writes a record to the log folder (`./logs` by default).
Both the CLI and the Python API can sum these records into one report.

From the command line:

```sh
carbontracker report
```

```text
Started (UTC)     Run                 Duration         Energy      CO2eq  Ended
2026-12-09 10:27  python train.py      0:00:04  0.0000542 kWh  0.00650 g  exited 0
2026-12-09 10:27  python evaluate.py   0:00:02  0.0000278 kWh  0.00334 g  exited 0

Total (2 runs)                         0:00:06  0.0000820 kWh  0.00984 g

The training of models in this work is estimated to use 0.0000820 kWh of electricity contributing to 0.00000984 kg of CO2eq. This is equivalent to 0.0000921 km travelled by car. Measured by carbontracker (https://github.com/saintslab/carbontracker).
```

From Python:

```python
from carbontracker import report

r = report("logs")
print(r)                     # the same table as the command line
print(r.usage.emissions_g)   # grams of CO2eq over all runs
csv_text = r.csv()           # one row per run, as CSV
```

`carbontracker report --help` lists the rest, such as grouping by span,
filtering by project and saving CSV files.

## Compatibility

| | Supported |
|---|---|
| Python | 3.9 or later |
| Linux | x86-64 and ARM64 (manylinux wheels) |
| macOS (Apple silicon) | Supported |
| macOS (Intel, x86-64) | Not supported |
| Windows | Not supported |

## License

MIT. See [LICENSE](LICENSE).
