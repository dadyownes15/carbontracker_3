# Checking available data providers

Tracking emissions takes two kinds of measurement: power use and the carbon
intensity of the electricity. Carbontracker picks the best providers for each
based on your setup, such as your hardware, your location and how finely you
profile.

To see what it measures on your machine, and how, run:

```sh title="Command line"
carbontracker check
```

```text title="Output"
Emitting 0.5 gCO2/h right now (PUE 1.58)

power     3.7 W                live      system 3.3 W (macmon)
                                         cpu 0.2 W, gpu 0.1 W, ane 0.0 W, ram 0.1 W (ioreport)
location  DK-DK2               live      (ip-geolocation)
intensity 87 gCO2/kWh          live      DK-DK2 (energinet)
forecast  13.3 h ahead         live      DK-DK2 (energinet-forecast)

check -v lists every candidate and why it was or wasn't chosen
```

To see every candidate provider and why it was or wasn't chosen, run
`carbontracker check -v`. For more details, see
[Data providers](#power).

Tracking emissions takes two kinds of measurement: how much power your
machine draws, and how much carbon the electricity it uses emits (the grid's
carbon intensity). Carbontracker gets each from a data provider, and picks
the best one it can reach for your machine and location.

To see which providers it uses on your machine, run:

```sh title="Command line"
carbontracker check
```

Add `-v` to list every candidate and why it was or wasn't chosen.

## Power

Carbontracker measures each device with the most accurate source it can
reach, and falls back to an estimate where it can't measure.
Run `carbontracker check` to see which sources it uses on your machine.

| Hardware | Source | Notes |
|---|---|---|
| Intel CPUs and memory (Linux) | RAPL energy counters | Readable by root only on most systems; see below |
| NVIDIA GPUs | NVML | Volta and newer are read by their energy counter; older GPUs by their power reading |
| Apple silicon (CPU, GPU, Neural Engine, memory) | IOReport | No sudo needed |
| Apple silicon (whole machine) | macmon | No sudo needed |
| Apple silicon | powermetrics | Used only if sudo is already cached |
| Any CPU | Generic estimate | The CPU's rated power (TDP) at an assumed load. Used when nothing can be measured; far less accurate |

You can also state power yourself with `--power`, `--cpu-power` or
`--gpu-power` on the command line, or the same keywords in Python.

!!! note "Linux: reading the CPU's counters"
    Most systems let only root read the RAPL counters. To let a normal user
    read them, run this once after each boot:

    ```sh title="Command line"
    sudo chmod o+r /sys/class/powercap/intel-rapl:*/energy_uj
    ```

## Carbon intensity

Carbontracker finds your location from your IP address, or from
`--zone`, `--country` or `--coordinates`, and picks the best source for
that grid.

| Source | Covers | Live | Forecast | API key |
|---|---|---|---|---|
| Energinet | Denmark (DK1, DK2) | Yes | Yes | No |
| NESO Carbon Intensity | Great Britain, nationally or by region | Yes | Yes | No |
| Energy-Charts (Fraunhofer ISE) | 37 countries | Yes | Yes | No |
| Electricity Maps | Worldwide, depending on your plan | Yes | Yes | Yes |
| Country average | Every country, from a built-in table | No | No | No |
| World average | Anywhere | No | No | No |

You can also state an intensity with `--intensity`, or use the world average
with `--global`, which contacts no one.
