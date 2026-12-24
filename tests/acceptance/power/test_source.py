"""I5. Nothing can be switched on yet: the CLI comes with I6."""
import signal

import pytest
from conftest import wait


def test_starts_safe_and_reports_every_second(bench):
    with bench:
        assert bench.run("status", "--instance", "t")["backend"]["sources"]["power"]["type"] == "instrument"
        wait(lambda: len([r for r in bench.lines() if "avg=" in r["message"]]) >= 3, 6, "three summary lines")
        assert bench.sent[0] == ("output", False), "output off comes before everything else"
        assert ("output", True) not in bench.sent
        assert len(bench.lines()) < 12, "samples are not log lines"


@pytest.mark.parametrize("on_exit, off", [("off", True), ("keep", False)])
def test_exit(bench, on_exit, off):
    bench.power["on_exit"] = on_exit
    with bench:
        wait(lambda: bench.sent)
        before = len(bench.sent)
        bench.signal(signal.SIGTERM)
    assert (("output", False) in bench.sent[before:]) is off
    assert "panicked" not in (bench.folder / "rt" / "t.log").read_text(), "the program ends by itself, not by a crash"
    if off:
        assert "output=off" in bench.lines()[-1]["message"], "the last line says that the output is off"


def test_comes_back_after_a_disconnect(bench):
    bench.scenario["faults"] = [{"at_ms": 500, "disconnect_ms": 700}]
    with bench:
        wait(lambda: any("disconnected" in r["message"] for r in bench.lines()), 5, "message about the disconnect")
        wait(lambda: bench.sent.count(("output", False)) >= 2, 5, "output off after the reconnect")
        wait(lambda: "avg=" in bench.lines()[-1]["message"], 5, "new measurements")


def test_cost_of_the_full_rate(bench):
    with bench:
        wait(lambda: bench.lines())
        start = bench.cpu()
        wait(lambda: len(bench.lines()) >= 6, 9)
        used = (bench.cpu() - start) / 5
    assert used < 0.25, f"{used:.0%} of a core for 100,000 samples/s, simulation included"
