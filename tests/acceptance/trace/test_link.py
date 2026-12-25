"""Criterion 9: from a log line to the moment in the trace and back (docs/trace-viewer.md, section Log lines and trace time)."""
import datetime
import json
import time

import pytest

from conftest import DATA
from live import Device, EmbedLog, paced, wait
from story import Story
from test_live import EVENTS, Terminal
from web import Socket, get, trace_path

HOST = 1_766_400_000_000.0


@pytest.fixture
def terminal():
    t = Terminal()
    yield t
    t.close()


def records(session):
    return [json.loads(line) for line in (session.folder / "combined.jsonl").read_text().splitlines()]


def marks(session):
    """{message: its `trace` or None}"""
    return {r["message"]: r.get("trace") for r in records(session)}


# --- what the capture records

def test_lines_carry_the_time_of_the_last_event(cli, tmp_path, terminal):
    device, frames, expected = Device(), [], {}
    frames += [device.start(), device.text(b"before any event\n")]
    expected["before any event"] = None
    for n in range(20):
        frames += device.trace(EVENTS[n * 100:n * 100 + 100])
        frames.append(device.text(f"line {n}\nsplit ".encode()))
        expected[f"line {n}"] = {"source": "dut", "time_ns": device.ns}
        frames.append(device.text(f"end {n}\n".encode()))
        expected[f"split end {n}"] = {"source": "dut", "time_ns": device.ns}
    frames += [*device.trace(EVENTS[2000:2008]), device.text(b"begun "), *device.trace(EVENTS[2008:2016]), device.text(b"later\n")]
    expected["begun later"] = {"source": "dut", "time_ns": device.ns}
    with EmbedLog(cli, tmp_path, terminal.source) as log, Socket(log.port) as browser:
        paced(terminal.write, frames)
        wait(lambda: "begun later" in marks(log.sessions[0]), 5, "the last line")
        assert {k: v for k, v in marks(log.sessions[0]).items() if k in expected} == expected
        seen = lambda: {m.get("message", m.get("data")): m.get("trace") for _, m in browser.messages}  # noqa: E731
        wait(lambda: "begun later" in seen(), 5, "the last line in the browser")
        assert {k: v for k, v in seen().items() if k in expected} == expected


def test_nothing_is_carried_over_a_loss_a_restart_or_a_new_session(cli, tmp_path, terminal):
    a, b = Device(boot=1), Device(boot=2)
    frames = [a.start(), *a.trace(EVENTS[:80])]
    a.trace(EVENTS[80:88])  # made, never sent
    frames += [a.text(b"after a loss\n"), *a.trace(EVENTS[88:96]), a.text(b"well again\n")]
    at = a.ns
    frames += [b.start(), b.text(b"booted\n"), *b.trace(EVENTS[:40]), b.text(b"second boot\n")]
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames)
        wait(lambda: "second boot" in marks(log.sessions[0]), 5, "the last line")
        found = marks(log.sessions[0])
        assert found["after a loss"] is None and found["booted"] is None
        assert found["well again"] == {"source": "dut", "time_ns": at}
        assert found["second boot"] == {"source": "dut@2", "time_ns": b.ns}
        log.new_session("next")
        paced(terminal.write, [b.text(b"new session\n"), *b.trace(EVENTS[40:48]), b.text(b"its first event\n")])
        wait(lambda: "its first event" in marks(log.sessions[-1]), 5, "the last line")
        found = marks(log.sessions[-1])
        assert found["new session"] is None and found["its first event"]["time_ns"] == b.ns


def test_every_info_gives_a_host_time(cli, tmp_path, terminal):
    device, sent = Device(), []
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        for n in range(6):
            data = b"".join(([device.start()] if n == 0 else [device.info()]))
            sent.append((device.ns, time.time() * 1000))
            terminal.write(data)
            paced(terminal.write, device.trace(EVENTS[n * 200:n * 200 + 200]))
            time.sleep(0.25)
        info = lambda: log.sessions[-1].traces["dut"].info  # noqa: E731
        wait(lambda: len(info().get("host", [])) == 6, 3, "six pairs")
        pairs = info()["host"]
        assert [set(p) for p in pairs] == [{"trace_ns", "host_ms"}] * 6
        for pair, (ns, ms) in zip(pairs, sent):
            assert pair["trace_ns"] == ns and ms - 2 <= pair["host_ms"] <= ms + 200
        assert any(p["host_ms"] % 1 for p in pairs), "a fraction of a millisecond is needed"
        assert [c["trace_ns"] for c in info()["clocks"]] == [p["trace_ns"] for p in pairs] and "host_ms" not in info()["clocks"][0]
        status, answer = wait(lambda: get(log.port, trace_path("current", "dut", "link", time=pairs[2]["trace_ns"])), 3)
        assert status == 200 and abs(answer["host_ms"] - pairs[2]["host_ms"]) < 200
        log.new_session("next")
        paced(terminal.write, device.trace(EVENTS[1200:1208]))
        log.wait_for(1)
        wait(lambda: info().get("host") == pairs[-1:], 2, "the last pair of the old session in the new one")


# --- the commands, on a session written by hand

class Written:
    """1 ms between events, from 5 ms on. The device runs 150 ppm fast; frame n arrives late by n % 7 ms."""

    def __init__(self, cli, folder, pairs=True, count=3000):
        story = Story()
        for n in range(count):
            story.mark(5000 + 1000 * n, f"I:{n}")
        metadata, path, _ = story.save(folder / "dut.ctf")
        self.cli, self.logs = cli, folder / "logs"
        self.id = json.loads(cli("import", path, "--metadata", metadata, "--dir", self.logs, "--json"))["session_id"]
        self.folder = self.logs / self.id
        self.lines = []
        info = json.loads((self.folder / "dut.trace.json").read_text())
        if pairs:
            info["host"] = [{"trace_ns": n * 100_000_000, "host_ms": self.host(n * 1e8) + n % 7} for n in range(30)]
        (self.folder / "dut.trace.json").write_text(json.dumps(info))

    @staticmethod
    def host(ns):
        return HOST + ns / 1e6 / 1.00015

    def line(self, message, host_ms, trace=None, source="dut"):
        """Returns the sequence. The receive time is written as the capture does it."""
        when = datetime.datetime.fromtimestamp(host_ms / 1000, datetime.timezone(datetime.timedelta(hours=1)))
        record = {"sequence": len(self.lines) + 1, "session_id": self.id, "source_id": source, "message": message, "data": message,
                  "timestamp_iso": when.isoformat(timespec="microseconds"), "timestamp_num": float(int(host_ms)), "type": "rx", "origin": "SERIAL"}
        if trace:
            record["trace"] = trace
        self.lines.append(record)
        (self.folder / "combined.jsonl").write_text("".join(json.dumps(r) + "\n" for r in self.lines))
        return len(self.lines)

    def __call__(self, command, *args, code=0):
        out = self.cli(command, self.id, *args, "--dir", self.logs, "--json", code=code)
        return json.loads(out)


@pytest.fixture
def written(cli, tmp_path):
    return Written(cli, tmp_path)


def test_from_a_line_to_the_trace(written):
    written.line("elsewhere", written.host(1e8), source="host")
    exact = written.line("from a TEXT frame", written.host(9e8) + 40, {"source": "dut", "time_ns": 900_400_000})
    out = written("link", "--log-seq", exact)
    assert out["time_ns"] == 900_400_000 and out["event"] == 895 and out["exact"] is True and out["uncertainty_ns"] == 0
    assert out["log"] == {"sequence": exact, "source_id": "dut", "message": "from a TEXT frame"}
    assert abs(out["host_ms"] - written.host(900_400_000)) < 8 and "outside" not in out

    other = written.line("from another device", written.host(2_000_300_000), source="host")
    out = written("link", "--log-seq", other)
    assert out["exact"] is False and 0 < out["uncertainty_ns"] < 20_000_000
    assert abs(out["time_ns"] - 2_000_300_000) <= out["uncertainty_ns"] + 1000
    assert out["event"] == (out["time_ns"] - 5_000_000) // 1_000_000 and out["log"]["sequence"] == other


def clocks(written, pairs):
    path = written.folder / "dut.trace.json"
    info = json.loads(path.read_text())
    info["clocks"] = [{"offset": 0, "boot_id": boot, "trace_ns": ns, "uptime_ticks": ticks, "ticks_per_sec": 10_000} for ns, ticks, boot in pairs]
    path.write_text(json.dumps(info))


# The trace began 100 ms after the uptime.
RUNNING = [(0, 1000, 7), (1_000_000_000, 11_000, 7), (2_000_000_000, 21_000, 7)]


@pytest.mark.parametrize("stamp, at, unsure", [("[0000001300]", 1_200_000_000, 1_100_000), ("[00:00:01.300,000]", 1_200_000_000, 1_100_000),
                                               ("[00:00:01.300,250]", 1_200_250_000, 131_000)])
def test_a_late_line_belongs_where_it_was_written(written, stamp, at, unsure):
    """Deferred logging sends a line when the CPU is free: written at 1.2 s, it arrived at 2.4 s."""
    clocks(written, RUNNING)
    n = written.line(f"{stamp} <inf> app: late", written.host(2.4e9), {"source": "dut", "time_ns": 2_400_000_000})
    out = written("link", "--log-seq", n)
    assert (out["time_ns"], out["arrived_ns"], out["exact"], out["uncertainty_ns"]) == (at, 2_400_000_000, False, unsure)
    around = written("around", "--log-seq", n, "--before", 0, "--after", 0)
    assert (around["events"][0]["event"], around["arrived_ns"], around["uncertainty_ns"]) == (1195, 2_400_000_000, unsure)
    assert "(arrived +2.395" in written.cli("around", written.id, "--log-seq", n, "--dir", written.logs)
    punctual = written.line("[0000002480] <inf> app: punctual", written.host(2.4e9), {"source": "dut", "time_ns": 2_380_000_000})
    assert written("link", "--event", 1195)["log"]["sequence"] == n and written("link", "--event", 2375)["log"]["sequence"] == punctual


def test_a_line_from_before_the_trace(written):
    clocks(written, RUNNING)
    n = written.line("[0000000003] <inf> app: boot", written.host(5e8), {"source": "dut", "time_ns": 500_000_000})
    out = written("link", "--log-seq", n)
    assert out["outside"] is True and (out["event"], out["arrived_ns"]) == (0, 500_000_000)


@pytest.mark.parametrize("message, pairs", [
    ("[0000042598] <inf> app: counts 32768 a second", RUNNING),       # read as milliseconds it would come from the future
    ("[0000001300] <inf> app: two boots", [*RUNNING, (2_500_000_000, 100, 8)]),
    ("[0000001300] <inf> app: no clock", []),
    ("[12] no time", RUNNING), ("[00:01.300,000] no time", RUNNING), ("[99999999999999999999] no time", RUNNING),
    ("[99999999999999999:00:01.300,000] no time", RUNNING)])
def test_a_time_that_cannot_be_right_is_not_used(written, message, pairs):
    clocks(written, pairs)
    n = written.line(message, written.host(2.4e9), {"source": "dut", "time_ns": 2_400_000_000})
    out = written("link", "--log-seq", n)
    assert out["time_ns"] == 2_400_000_000 and "arrived_ns" not in out


def test_from_the_trace_to_a_line(written):
    a = written.line("exact", written.host(1.0e9) + 90, {"source": "dut", "time_ns": 1_000_000_000})
    b = written.line("by time", written.host(1.5e9), source="host")
    c = written.line("other boot", written.host(1.2e9), {"source": "dut@2", "time_ns": 1_200_000_000})
    out = written("link", "--event", 1095)
    assert out["time_ns"] == 1_100_000_000 and out["event"] == 1095 and out["log"]["sequence"] == a and out["exact"] is True
    assert abs(out["host_ms"] - written.host(1.1e9)) < 8
    out = written("link", "--time", "1200500us")  # after the first event, which is at 5 ms
    assert out["time_ns"] == 1_205_500_000 and out["event"] == 1200 and out["log"]["sequence"] == a, "not the line of the other boot"
    out = written("link", "--time", "1400ms")
    assert out["log"]["sequence"] == b and out["exact"] is False and out["uncertainty_ns"] > 0
    failure = written("link", "--log-seq", c, code=1)
    assert "dut@2" in failure["error"]["message"]


def test_around_a_line(written):
    n = written.line("panic", written.host(9e8), {"source": "dut", "time_ns": 900_400_000})
    out = written("around", "--log-seq", n, "--before", 2, "--after", 1)
    assert [e["event"] for e in out["events"]] == [893, 894, 895, 896] and out["total"] == 3000
    assert out["log"]["message"] == "panic" and out["uncertainty_ns"] == 0
    assert out["events"] == written("around", "--event", 895, "--before", 2, "--after", 1)["events"]
    text = written.cli("around", written.id, "--log-seq", n, "--dir", written.logs)
    assert "panic" in text and len(text.splitlines()) <= 100


def test_lines_outside_the_trace(written):
    before, after = written.line("early", HOST - 60_000), written.line("late", HOST + 600_000)
    out = written("link", "--log-seq", before)
    assert out["outside"] is True and out["time_ns"] == 5_000_000 and out["event"] == 0
    out = written("link", "--log-seq", after)
    assert out["outside"] is True and out["time_ns"] == 3_004_000_000 and out["event"] == 2999
    out = written("around", "--log-seq", after, "--before", 1, "--after", 5)
    assert [e["event"] for e in out["events"]] == [2998, 2999]


def test_without_a_clock(cli, tmp_path):
    written = Written(cli, tmp_path, pairs=False)
    assert written("link", "--event", 5)["log"] is None and written("link", "--event", 5)["host_ms"] is None
    plain = written.line("plain", HOST + 50)
    exact = written.line("exact", HOST + 50, {"source": "dut", "time_ns": 50_000_000})
    assert "clock" in written("link", "--log-seq", plain, code=1)["error"]["message"]
    out = written("link", "--log-seq", exact)
    assert (out["time_ns"], out["event"], out["host_ms"], out["exact"]) == (50_000_000, 45, None, True)
    assert written("link", "--event", 900)["log"]["sequence"] == exact


@pytest.mark.parametrize("command", ["link", "around"])
def test_wrong_questions(written, command):
    written.line("one", HOST)
    assert written(command, "--log-seq", 77, code=1)["error"]["message"]
    written.cli(command, written.id, "--dir", written.logs, "--json", code=2)
    written.cli(command, written.id, "--log-seq", 1, "--event", 1, "--dir", written.logs, "--json", code=2)
