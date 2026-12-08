# CLI

### Usage

To start tracking, simply run the following command:

```bash
carbontracker --log-dir <log_directory> --api-keys <api_keys> <script_or_command> <arg1> <arg2>
```
For example:
```bash
carbontracker --log-dir ./logs --api-keys '{"electricity_maps": "YOUR_KEY_HERE"}' python train_resnet.py --epochs 100 --step_size 1
```
carbontracker's own options go before the command. Carbontracker writes to stderr, so the command's own output and exit code pass through untouched.

### Arguments

- `--log-dir`: Specifies the directory where CarbonTracker will save the logs (default `./logs`). Each run gets a folder in it. `--no-log` writes no files.
- `--api-keys`: API key(s) for external services used by CarbonTracker to retrieve real-time carbon intensity data, as JSON. Currently, [Electricity Maps](https://www.electricitymaps.com/) is supported. `carbontracker init` saves a key instead, so it need not be given each time; `CARBONTRACKER_EM_KEY` works too.
- `--zone`, `--country`, `--coordinates`, `--global`: where the grid is (at most one); by default it is estimated from this IP.
- `--power`, `--cpu-power`, `--gpu-power`, `--intensity`: fixed values instead of measuring or fetching them.
- `--components`: `all`, `cpu`, `gpu` or `cpu,gpu`.

`carbontracker --help` lists every option.

### Additional Options
Log Parsing: If you've previously run CarbonTracker and saved the logs, you can parse and aggregate the data for analysis. Use the following command to aggregate logs from a specific directory:
```bash
carbontracker report <log_directory>
```
For example:

```bash
carbontracker report ./logs
```

`--spans` groups the runs by span, and `--csv` saves a spreadsheet.
`carbontracker check` shows the sources available on this machine, without starting a run.
