# Tracking your first script

The quickest way to start is the CLI. Put `carbontracker` in front of the
command you normally run:

```sh title="Command line"
carbontracker python train.py
```

Your command runs as usual while Carbontracker measures power use and
carbon intensity alongside it. When the command finishes, it prints a short
summary:

```text title="Output"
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

!!! note "Linux: measuring the CPU needs root access"
    On Linux, Carbontracker reads the CPU's energy counters (Intel RAPL),
    which most systems let only root read. Without access, it falls back to
    a generic estimate based on the CPU's rated power (TDP), which is far
    less accurate. To let a normal user read the counters, run this once
    after each boot:

    ```sh title="Command line"
    sudo chmod o+r /sys/class/powercap/intel-rapl:*/energy_uj
    ```

    Run `carbontracker check` to see which source it uses.

## Tracking using the Python API

For some use cases, the Python API is a better fit. Among other things, it
allows tracking at a finer granularity (with `spans`) and enables
carbon-aware programs that adjust their execution to real-time emissions.

=== "Training loop"

    Mark each epoch. After the first one, Carbontracker predicts the whole run.

    ```python title="train.py"
    from carbontracker import CarbonTracker

    tracker = CarbonTracker(epochs=max_epochs, log_dir="logs")

    for epoch in range(max_epochs):
        tracker.epoch_start()
        train_one_epoch()
        tracker.epoch_end()

    session = tracker.stop()  # (1)!
    print(session.total)
    ```

    1. Optional. Stops early if training ends before `max_epochs`, so the
       report covers what actually ran.

    ```text title="Output"
    Usage(energy_kwh=0.00027653022375851463, emissions_g=0.03962689720728912)
    ```

=== "Spans"

    Wrap any part of your code in a span to see which part costs what.

    ```python title="train.py"
    from carbontracker import CarbonTracker, report

    with CarbonTracker(epochs=3, log_dir="logs") as tracker:
        for epoch in range(3):
            tracker.epoch_start()
            with tracker.span("train") as span:
                train_one_epoch()
                span.mark("samples", 512)  # (1)!
            with tracker.span("eval"):
                evaluate()
            tracker.epoch_end()

    print(report("logs").table(spans=True))
    ```

    1. Records the work done in the span, so the cost can be read per sample.

    ```text title="Output"
    Span         Count   Total    Mean     Min     Max       CO2eq
    epoch/train      3  60.8 J  20.3 J  12.5 J  25.6 J   0.00242 g
    epoch/eval       3  21.5 J  7.16 J  6.19 J  7.96 J  0.000855 g
    epoch            3  82.3 J  27.4 J  18.7 J  33.5 J   0.00328 g
    ```

=== "Carbon budget"

    Predict the whole run's emissions as you go, and stop training before it
    goes over a budget.

    ```python title="train.py"
    from carbontracker import CarbonTracker

    budget_g = 50.0  # grams of CO2eq for the whole run

    tracker = CarbonTracker(epochs=max_epochs, log_dir="logs")

    for epoch in range(max_epochs):
        tracker.epoch_start()
        train_one_epoch()
        tracker.epoch_end()

        prediction = tracker.predict()  # (1)!
        if prediction is None or prediction.measured < 3:  # (2)!
            continue
        predicted_g = prediction.total.emissions_g
        if predicted_g is not None and predicted_g > budget_g:
            print(f"Stopping after {epoch + 1} epochs: the full run would emit "
                  f"{predicted_g:.1f} g, over the {budget_g:.0f} g budget")
            break

    session = tracker.stop()
    print(session.total)
    ```

    1. The expected cost of all `max_epochs`, from the epochs measured so far.
       Where the grid publishes a forecast, the remaining time is billed at
       the forecast intensity, not just today's.
    2. Waits for three epochs, so one unusual epoch can't stop the run.

    ```text title="Output"
    Stopping after 7 epochs: the full run would emit 61.3 g, over the 50 g budget
    Usage(energy_kwh=0.1404, emissions_g=19.66)
    ```

=== "Decorator"

    Decorate a function to track every call to it.

    ```python title="finetune.py"
    from carbontracker import track

    @track
    def fine_tune():
        ...

    fine_tune()
    ```

For the full API, see the [Python API reference](../api_documentation/python_api.md). For
more advanced examples that illustrate the expressiveness of Carbontracker, see [Advanced Examples](../examples/index.md).
