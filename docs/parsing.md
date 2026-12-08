# Aggregating log files
**carbontracker** supports aggregating all log files in a specified directory to a single estimate of the carbon footprint. Only measured runs are summed, never predictions.


#### Example usage
```python
from carbontracker import parser

parser.print_aggregate(log_dir="./my_log_directory/")
```
From the command line: `carbontracker report ./my_log_directory/`.
#### Example output
```
The training of models in this work is estimated to use 0.0000240 kWh of electricity contributing to 0.00000345 kg of CO2eq. This is equivalent to 0.0000323 km travelled by car. Measured by carbontracker (https://github.com/saintslab/carbontracker).
```

### Read the runs as objects
`report()` reads the runs recorded under a directory into a `Report`: each run, the total, and the spans grouped by path.
#### Example usage
```python
from carbontracker import report

found = report("./logs/")
first_run = found.runs[0]

print(f"Record file: {first_run.file}")
print(f"Ended: {first_run.ended}")
print(f"Measured energy: {first_run.energy_kwh} kWh")
print(f"Measured CO2eq: {first_run.emissions_g} g")
print(f"Total: {found.total.energy_kwh} kWh over {found.total.runs} run(s)")
print(found.table(spans=True))
```

`found.csv()` gives one CSV row per run, and `found.csv(spans=True)` one per span group. On the command line, `carbontracker report --csv ./logs/` saves them to `runs.csv`, or to `spans.csv` with `--spans`.
