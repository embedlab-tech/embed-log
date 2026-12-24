"""I10. The CLI, HTTP and the live updates."""
import json
import math
import struct
import time

from conftest import OHM, near, wait
from web import Socket

S = 1_000_000_000


def window(bench, session="current", **fields):
    status, body = bench.get("window", session, channel="current", **fields)
    assert status == 200, body
    size = struct.unpack_from("<I", body)[0]
    assert (4 + size) % 4 == 0
    return json.loads(body[4:4 + size]), list(struct.iter_unpack("<3f", body[4 + size:]))


def test_the_same_numbers_everywhere(bench):
    with bench:
        bench.on("5V")
        time.sleep(1.5)
        end = json.loads(bench.get("info")[1])["end"]
        a, b = (end - S) // 1_000_000 * 1_000_000, end // 1_000_000 * 1_000_000
        http = json.loads(bench.get("stats", channel="current", **{"from": a, "to": b})[1])
        session = bench.session.name
    cli = bench.run("instrument", "stats", session, "--source", "power", "--from", a, "--to", b, "--dir", bench.logs)
    assert {k: cli[k] for k in http} == http
    near(http["avg"], 5 / OHM)
    near(http["charge_c"], 5 / OHM * (b - a) / S)
    near(http["energy_j"], 25 / OHM * (b - a) / S)
    assert http["complete"] is True


def test_statistics_between_two_log_lines(bench):
    """The question an agent asks: what did this part cost?"""
    with bench:
        first = bench.lines() and bench.lines()[0] or wait(lambda: bench.lines())[0]
        bench.on("5V")
        time.sleep(2.2)
        last, session = bench.lines()[-1], bench.session.name
    s = bench.run("instrument", "stats", session, "--source", "power", "--from-seq", first["sequence"], "--to-seq", last["sequence"], "--dir", bench.logs)
    assert s["max"] and s["charge_c"] > 0 and s["settling_ns"] > 0


def test_windows(bench):
    bench.scenario["pulses"] = {"every_ms": 700, "length_ms": 1, "amps": 0.05, "input": 0}
    with bench:
        bench.on("5V")
        time.sleep(1.5)
        end = json.loads(bench.get("info")[1])["end"]
        head, columns = window(bench, **{"from": end - S, "to": end, "px": 101})
        assert head["columns"] == len(columns) <= 101 and head["column_ns"] == 10_000_000 and head["from"] % 10_000_000 == 0
        near(max(c[2] for c in columns if not math.isnan(c[2])), 0.05)
        for bad in ({"px": 15}, {"px": "x"}, {"to": 0}, {"channel": "volume"}):
            status, body = bench.get("window", **({"channel": "current", "from": 0, "to": S, "px": 100} | bad))
            assert status == 400 and json.loads(body)["error"], bad
        assert bench.get("info", session="nothing")[0] == 404
        session = bench.session.name
        times = []
        for n in range(50):
            start = time.monotonic()
            window(bench, session, **{"from": 0, "to": end, "px": 1500})
            times.append(time.monotonic() - start)
        assert sorted(times)[47] < 0.05, f"{sorted(times)[47] * 1000:.0f} ms"


def test_live_updates_and_a_browser_that_hangs(bench):
    with bench, Socket(bench.port) as calm, Socket(bench.port) as fast, Socket(bench.port, reads=False):
        fast.socket.sendall(frame({"type": "instrument.rate", "per_second": 30}))
        time.sleep(0.5)
        before = len(calm.of("instrument")), len(fast.of("instrument"))
        start = time.monotonic()
        bench("set", "power", "output", "on")
        seen = wait(lambda: next((t for t, m in fast.of("instrument") if m["state"]["output"]), None), 2, "the change in the browser")
        assert seen - start < 0.3
        time.sleep(max(0, start + 2 - time.monotonic()))
        a, b = len(calm.of("instrument")) - before[0], len(fast.of("instrument")) - before[1]
        assert 14 <= a <= 22 and 45 <= b <= 62, (a, b)
        assert not bench.info()["gaps"]


def frame(message):
    data = json.dumps(message).encode()
    assert len(data) < 126
    return bytes([0x81, 0x80 | len(data), 0, 0, 0, 0]) + data
