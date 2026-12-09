# Generating reports

Every tracked run writes a record to the log folder (`./logs` by default).
Both the CLI and the Python API can sum these records into one report.

=== "Command line"

    ```sh title="Command line"
    carbontracker report
    ```

    ```text title="Output"
    Started (UTC)     Run                 Duration         Energy      CO2eq  Ended
    2026-12-09 10:27  python train.py      0:00:04  0.0000542 kWh  0.00650 g  exited 0
    2026-12-09 10:27  python evaluate.py   0:00:02  0.0000278 kWh  0.00334 g  exited 0

    Total (2 runs)                         0:00:06  0.0000820 kWh  0.00984 g

    The training of models in this work is estimated to use 0.0000820 kWh of electricity contributing to 0.00000984 kg of CO2eq. This is equivalent to 0.0000921 km travelled by car. Measured by carbontracker (https://github.com/saintslab/carbontracker).
    ```

=== "Python"

    ```python title="analysis.py"
    from carbontracker import report

    r = report("logs")
    print(r)                     # the same table as the command line
    print(r.total.emissions_g)   # grams of CO2eq over all runs
    csv_text = r.csv()           # one row per run, as CSV
    ```

    ```text title="Output"
    Started (UTC)     Run                 Duration         Energy      CO2eq  Ended
    2026-12-09 10:27  python train.py      0:00:04  0.0000542 kWh  0.00650 g  exited 0
    2026-12-09 10:27  python evaluate.py   0:00:02  0.0000278 kWh  0.00334 g  exited 0

    Total (2 runs)                         0:00:06  0.0000820 kWh  0.00984 g
    0.009836890400000001
    ```

For more details, such as grouping by span, filtering by project and saving
CSV files, see [`carbontracker report`](../api_documentation/cli.md#report) in the CLI reference.
