"""I8."""
import json
import math
import socket
import time

from conftest import OHM, near, port, wait


def test_the_files_of_a_session(bench):
    bench.scenario["faults"] = [{"at_ms": 1000, "lose_samples": 20_000}]
    with bench:
        bench.on("5V")
        wait(lambda: len(bench.intervals()) > 2500, 8, "2.5 s of recording")
    info, rows = bench.info(), bench.intervals()
    assert info["intervals"] == len(rows) and info["interval_ns"] == 1_000_000
    near(rows[-300][0], 5 / OHM, 0.001)
    gap = info["gaps"][0]
    assert gap["lost"] == 20_000 and gap["reason"] == "samples" and abs(gap["to"] - gap["from"] - 200_000_000) <= 1_000_000
    middle = (gap["from"] + gap["to"]) // 2_000_000
    assert all(math.isnan(v) for v in rows[middle])
    assert [s["voltage_mv"] for s in info["settings"] if s["output"]][-1] == 5000 and info["settling"]
    (t0, h0), (t1, h1) = info["clock"][0], info["clock"][-1]
    assert abs((t1 - t0) / 1e6 - (h1 - h0)) < 30, "sample time and host time agree"
    assert "power.samples" in (bench.session / "manifest.json").read_text()


def test_after_a_crash(bench):
    with bench:
        wait(lambda: len(bench.lines()) >= 4, 8)
        rows = len(bench.intervals())
        bench.kill()
    assert len(bench.intervals()) >= rows > 1500
    assert json.loads((bench.session / "power.samples.json").read_text())["intervals"] >= 1500


def test_the_size_limit_stops_only_the_samples(bench):
    bench.power["record"] = {"max_session_size": "0.02MB"}  # 1.7 s
    with bench:
        wait(lambda: bench.info()["full"], 6, "full recording")
        size, lines = (bench.session / "power.samples").stat().st_size, len(bench.lines())
        assert size <= 20_000
        wait(lambda: len(bench.lines()) >= lines + 2, 4, "log lines after that")
        assert bench("set", "power", "output", "on")["ok"]
        assert (bench.session / "power.samples").stat().st_size == size


def test_logs_do_not_suffer(bench):
    """3 s of 1000 lines/s next to the full sample rate."""
    udp = port()
    bench.others = {"dut": {"type": "udp", "port": udp}}
    with bench, socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        bench.on("5V")
        start = time.monotonic()
        for n in range(3000):
            s.sendto(f"line {n}\n".encode(), ("127.0.0.1", udp))
            time.sleep(max(0, start + n / 1000 - time.monotonic()))
        wait(lambda: len(bench.lines("dut")) >= 3000, 5, "3000 lines")
        assert [r["message"] for r in bench.lines("dut")] == [f"line {n}" for n in range(3000)]
        assert not bench.info()["gaps"]
