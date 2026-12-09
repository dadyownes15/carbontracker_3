"""Round trips: drive a real run into one end state, read it back with
``report()``, and check it against what the run itself said.

The ground truth never comes from the reader under test: it is the
``Session`` that ``stop()`` returned, the figures the run printed, the exit
code, and what the test itself did (epochs run, spans opened, where it
stopped or was killed).
"""

import re
import signal
import subprocess
import sys
import textwrap

import pytest
from conftest import PINNED

from carbontracker import CarbonTracker, report

unix_only = pytest.mark.skipif(sys.platform == "win32", reason="signals")
CLI_PINNED = ["--global", "--power", "10", "--intensity", "100", "--interval", "0.05"]


def printed(text, label, unit):
    """The last figure printed as ``<label>: <figure> <unit>``."""
    found = re.findall(rf"{label}:\s+([0-9.]+) {unit}", text)
    assert found, f"no {label} in:\n{text}"
    return float(found[-1])


def output_log(log_dir):
    [log] = log_dir.glob("*/output.log")
    return log.read_text()


def only_run(log_dir):
    found = report(log_dir)
    assert found.unreadable == [] and len(found) == 1
    return found.latest()


def assert_matches_session(run, session):
    """Everything the session reported, read back the same."""
    usage = run.usage
    assert usage.duration_s == pytest.approx(session.duration_s)
    assert usage.energy_kwh == pytest.approx(session.total.energy_kwh)
    assert usage.emissions_g == pytest.approx(session.total.emissions_g)
    assert {d.id for d in usage.per_device} == set(session.per_source)
    for device, used in usage.per_device.items():
        expected = session.per_source[device.id]
        assert used.energy_kwh == pytest.approx(expected.energy_kwh)
        assert used.emissions_g == pytest.approx(expected.emissions_g)
    powered = {id for id, source in session.sources.items() if source.kind == "power"}
    assert {d.id for d in run.devices()} == powered
    assert {d.domain.value for d in run.devices()} == {session.sources[id].domain for id in powered}
    assert {i.id for i in usage.intensities} == set(session.intensities)


def assert_matches_printed(run, log):
    """The run's figures as its output.log printed them, to 12 decimals."""
    assert run.usage.energy_kwh == pytest.approx(printed(log, "Energy", "kWh"), rel=1e-3, abs=1e-12)
    assert run.usage.emissions_g == pytest.approx(printed(log, "CO2eq", "g"), rel=1e-3, abs=1e-12)


def untracked_epochs(tracker, count):
    """Epochs after tracking stopped: no span can open."""
    for _ in range(count):
        tracker.epoch_start()
        tracker.epoch_end()


def epochs_with_eval(tracker, count):
    for _ in range(count):
        tracker.epoch_start()
        with tracker.span("eval"):
            pass
        tracker.epoch_end()


def assert_epochs_with_eval(run, count):
    epochs = run.epochs()
    assert len(epochs) == count
    for epoch in epochs:
        assert [child.name for child in epoch.children] == ["eval"]
        assert epoch.children[0].parent is epoch
    assert run.epoch_energy() == pytest.approx([e.usage.energy_kwh for e in epochs])
    assert sum(run.epoch_energy()) <= run.usage.energy_kwh * (1 + 1e-9)


# AC/PY-38
# AC/PY-62
# AC/PY-63
def test_a_completed_run(tmp_path):
    tracker = CarbonTracker(epochs=3, verbose=0, log_dir=tmp_path, **PINNED)
    epochs_with_eval(tracker, 3)
    session = tracker.stop()
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted, run.epochs_planned) == (True, False, 3)
    assert_matches_session(run, session)
    assert_matches_printed(run, output_log(tmp_path))
    assert_epochs_with_eval(run, 3)


# AC/PY-62
def test_an_interrupted_run(tmp_path):
    tracker = CarbonTracker(epochs=4, verbose=0, log_dir=tmp_path, **PINNED)
    epochs_with_eval(tracker, 2)
    session = tracker.stop()
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted, run.epochs_planned) == (True, True, 4)
    assert_matches_session(run, session)
    assert_matches_printed(run, output_log(tmp_path))
    assert_epochs_with_eval(run, 2)


# AC/PY-62
def test_a_run_that_stopped_after_its_monitored_epochs(tmp_path):
    tracker = CarbonTracker(epochs=5, monitor_epochs=2, verbose=0, log_dir=tmp_path, **PINNED)
    epochs_with_eval(tracker, 2)
    untracked_epochs(tracker, 2)  # after tracking stopped by itself
    session = tracker.stop()
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted, run.epochs_planned) == (True, False, 5)
    assert_matches_session(run, session)
    assert_matches_printed(run, output_log(tmp_path))
    assert_epochs_with_eval(run, 2)


# AC/PY-62
def test_a_run_whose_tracking_failed_and_was_ignored(tmp_path, capsys):
    tracker = CarbonTracker(epochs=3, ignore_errors=True, log_dir=tmp_path, **PINNED)
    epochs_with_eval(tracker, 1)
    tracker.epoch_end()  # no epoch open: a tracking failure, ignored
    untracked_epochs(tracker, 2)
    session = tracker.stop()
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted) == (True, False)
    assert_matches_session(run, session)
    assert_epochs_with_eval(run, 1)


# AC/PY-62
def test_a_run_of_nested_spans_without_epochs(tmp_path):
    tracker = CarbonTracker(verbose=0, log_dir=tmp_path, **PINNED)
    with tracker.span("load"):
        pass
    with tracker.span("train"):
        for _ in range(3):
            with tracker.span("step"):
                pass
    session = tracker.stop()
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted, run.epochs_planned, run.epochs()) == (True, False, None, [])
    assert_matches_session(run, session)
    assert [span.name for span in run.roots()] == ["load", "train"]
    [train] = run.find("train")
    assert [span.parent for span in run.find("step")] == [train] * 3
    assert train.find("step") == run.find("step")
    assert run.epoch_durations() == []


# AC/PY-64
# AC/PY-66
@unix_only
def test_a_run_killed_mid_training(tmp_path):
    script = textwrap.dedent(f"""
        import os, pathlib, signal, time
        from carbontracker import CarbonTracker
        tracker = CarbonTracker(epochs=5, verbose=0, log_dir={str(tmp_path)!r}, **{PINNED!r})
        for _ in range(2):
            tracker.epoch_start()
            with tracker.span("eval"):
                pass
            tracker.epoch_end()
        tracker.epoch_start()  # never ends
        # Spans settle once their readouts are in: wait for the four, then die.
        for _ in range(200):
            settled = sum(path.read_text().count('"span_settled"')
                          for path in pathlib.Path({str(tmp_path)!r}).glob("*/*.ct"))
            if settled >= 4:
                break
            time.sleep(0.05)
        os.kill(os.getpid(), signal.SIGKILL)
    """)
    result = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, check=False)
    assert result.returncode == -signal.SIGKILL, result.stderr
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted, run.epochs_planned) == (False, False, 5)
    assert_epochs_with_eval(run, 2)
    roots = run.roots()
    assert run.usage.energy_kwh == pytest.approx(sum(span.usage.energy_kwh for span in roots))
    assert run.usage.energy_kwh > 0 and run.samples()
    assert "Actual consumption" not in output_log(tmp_path)
    assert report(tmp_path).energy() == 0  # left out of the total


def cli(log_dir, *command):
    return subprocess.run(
        [sys.executable, "-m", "carbontracker.cli", *CLI_PINNED, "--log-dir", str(log_dir), "--", *command],
        capture_output=True, text=True, check=False,
    )


def assert_matches_summary(run, printout):
    """The CLI's summary, to its three significant figures."""
    assert run.usage.energy_kwh == pytest.approx(printed(printout, "Energy", "kWh"), rel=1e-2)
    assert run.usage.emissions_g == pytest.approx(printed(printout, "CO2eq", "g"), rel=1e-2)


# AC/PY-38
def test_a_cli_run_that_exited(tmp_path):
    result = cli(tmp_path, sys.executable, "-c", "import sys, time; time.sleep(0.2); sys.exit(3)")
    assert result.returncode == 3, result.stderr
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted, run.epochs_planned) == (True, False, None)
    assert_matches_summary(run, result.stdout + result.stderr)
    [root] = run.roots()
    assert root.usage.duration_s <= run.usage.duration_s
    assert run.samples() and run.usage.duration_s >= 0.2


# AC/PY-38
@unix_only
def test_a_cli_run_that_was_signalled(tmp_path):
    result = cli(tmp_path, sys.executable, "-c",
                 "import os, signal, time; time.sleep(0.2); os.kill(os.getpid(), signal.SIGTERM)")
    assert result.returncode == 128 + signal.SIGTERM, result.stderr
    run = only_run(tmp_path)
    assert (run.complete, run.interrupted) == (True, False)
    assert_matches_summary(run, result.stdout + result.stderr)
    assert run.samples()
