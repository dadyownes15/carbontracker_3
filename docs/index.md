# About

**carbontracker** records the energy use and carbon footprint of training deep learning models, as described in [Anthony et al. (2020)](https://arxiv.org/abs/2007.03051), and of any other program you run.
It is available both as a CLI and as a Python module for easy implementation into existing code.

See [Getting started](getting-started.md) for how to get started.

See [CLI](documentation/CLI.md) for CLI options.

## Compatible components
**carbontracker** supports the following components:

- Intel CPUs that support [Intel RAPL](http://web.eece.maine.edu/~vweaver/projects/rapl/rapl_support.html) on Linux. [Note on how to enable permissions](#permissions)
- NVIDIA GPUs that support the [NVIDIA Management Library (NVML)](https://developer.nvidia.com/nvidia-management-library-nvml) on Linux
- Apple Silicon on macOS

`carbontracker check` shows which of them it finds on this machine, and how each value is obtained.

## Permissions
To be able to read the power consumption from Intel CPUs, **carbontracker** needs read access to the `energy_uj` files under `/sys/class/powercap/`. On most systems they are readable by root only. This can be done like so using `chmod`:
~~~bash
sudo chmod o+r /sys/class/powercap/intel-rapl:*/energy_uj
~~~
Note that these changes are not persistent. To make persistent changes, one can add a `udev` rule like so:
~~~bash
# /etc/udev/rules.d/powercap.rules
ACTION=="add|change", SUBSYSTEM=="powercap", KERNEL=="intel-rapl:*", RUN+="/bin/chmod og+r %S%p/energy_uj"
~~~
Then one can immediately apply the permission changes:
~~~bash
sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=powercap
~~~
### Disabling CPU monitoring
If you do not have such access and only wish to monitor GPU power consumption, one can disable CPU access using the `components` parameter:
~~~python
tracker = CarbonTracker(
        epochs=args.num_epochs,
        components="gpu", # Exclude CPU from components to monitor
        log_dir='carbontracker/',
        monitor_epochs=-1
    )
~~~
From the command line: `carbontracker --components gpu python train.py`.

## Running **carbontracker** on HPC clusters and in containers

- By default every GPU NVML finds is measured. With `devices_by_pid=True`, only the GPUs that this process and its children run on are measured.

- NVML cannot find processes for containers spawned without `--pid=host`. This affects the `devices_by_pid` parameter and means that it will never find any active processes for GPUs in affected containers.

## Running **carbontracker** on Apple Silicon

- **carbontracker** is compatible with Apple Silicon on macOS. It reads the chip's power counters directly, so it needs no root access.
- `powermetrics` is used only when the counters cannot be read, and only if `sudo` already has a cached credential; carbontracker never asks for a password.

## Running **carbontracker** in Virtual Machines

In virtual machines or containerized environments where direct power measurements are unavailable, **carbontracker** estimates power consumption using [CPU TDP values](https://github.com/mlco2/codecarbon/blob/master/codecarbon/data/hardware/cpu_power.csv):

- Identifies the CPU model when possible
- Uses 50% of the CPU's TDP value to estimate power consumption at 50% utilization
- Falls back to 50% of average TDP across known CPUs if the specific model isn't found

While less precise than direct measurements, this provides reasonable power consumption estimates in virtualized environments. Such a total is marked as an estimate in the output. If you know the machine's draw, state it instead with `power=`, `cpu_power=` or `gpu_power=` (`--power`, `--cpu-power`, `--gpu-power` on the command line).
