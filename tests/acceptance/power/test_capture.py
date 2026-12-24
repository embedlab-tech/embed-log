"""I9."""
import math
import struct
import time

from conftest import OHM, near, wait


def samples(bench, answer):
    data = (bench.session / answer["file"]).read_bytes()
    assert len(data) == 5 * answer["samples"]
    return list(struct.iter_unpack("<fB", data))


def test_save_what_already_happened(bench):
    bench.scenario["pulses"] = {"every_ms": 500, "length_ms": 2, "amps": 0.05, "input": 0}
    with bench:
        bench.on("5V")
        time.sleep(1.2)
        answer = bench("save", "power", "--last", "1s")
        assert 99_000 <= answer["samples"] <= 101_000 and answer["lost"] == 0
        got = samples(bench, answer)
        high = [v for v, levels in got if levels & 1]
        assert 380 <= len(high) <= 420, "two pulses of 2 ms, every sample"
        near(max(high), 0.05)
        near(sorted(v for v, _ in got)[len(got) // 2], 5 / OHM)
        assert bench.info()["captures"][0]["file"] == answer["file"]


def test_capture_from_now_with_a_loss(bench):
    bench.scenario["faults"] = [{"at_ms": 2000, "lose_samples": 500}]
    with bench:
        start = time.monotonic()
        answer = bench("capture", "power", "2.5s")
        assert 2.4 < time.monotonic() - start < 4
        got = samples(bench, answer)
        assert 249_000 <= len(got) <= 251_000 and answer["lost"] == 500 == sum(math.isnan(v) for v, _ in got)


def test_limits(bench):
    bench.power["record"] = {"recent": "2s"}
    with bench:
        assert bench.refused("capture", "power", "11s")["code"] == "POLICY_DENIED"
        error = bench.refused("save", "power", "--last", "5s")
        assert error["code"] == "NOT_AVAILABLE" and "2" in error["message"], "says how much there is"


def test_memory_has_a_limit(bench):
    bench.power["record"] = {"recent": "2s"}  # 1 MB
    with bench:
        wait(lambda: len(bench.lines()) >= 4, 8)
        before = bench.memory_mb()
        wait(lambda: len(bench.lines()) >= 10, 9)
        assert bench.memory_mb() - before < 5
