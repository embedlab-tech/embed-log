"""embed-log with a real board that runs tests/hardware/playground.

Set EMBED_LOG_U585_HARDWARE=1 and EMBED_LOG_U585_PORT to run them; the board must be flashed already.
EMBED_LOG_BINARY is the program to test. With EMBED_LOG_U585_TRACE (HOST:PORT of the SWO data) and
EMBED_LOG_U585_METADATA (Zephyr's CTF metadata) the trace is checked too.
"""
import json
import os
import pathlib
import re
import socket
import subprocess
import time
import urllib.request

import pytest

ROOT = pathlib.Path(__file__).resolve().parents[2]
BINARY = os.environ.get("EMBED_LOG_BINARY", str(ROOT / "target/release/embed-log"))
TRACE = os.environ.get("EMBED_LOG_U585_TRACE")

pytestmark = pytest.mark.skipif(os.environ.get("EMBED_LOG_U585_HARDWARE") != "1", reason="needs the board")
needs_trace = pytest.mark.skipif(not TRACE, reason="needs the trace over SWO")


class Board:
    def __init__(self, folder):
        port = os.environ.get("EMBED_LOG_U585_PORT", "")
        assert os.path.exists(port), f"EMBED_LOG_U585_PORT: no serial port {port!r}"
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            http = s.getsockname()[1]
        self.url, self.folder = f"http://127.0.0.1:{http}", folder
        sources = {"board": {"type": "uart", "path": port, "baud": 115200}}
        if TRACE:
            host, tcp = TRACE.rsplit(":", 1)
            sources["trace"] = {"type": "tcp", "host": host, "port": int(tcp), "parser": {
                "type": "zephyr-trace", "link": "swo", "metadata": os.environ["EMBED_LOG_U585_METADATA"]}}
        config = folder / "embed-log.yml"  # JSON is YAML
        config.write_text(json.dumps({"version": 2, "server": {"listen": f"127.0.0.1:{http}"},
                                      "logs": {"dir": str(folder / "logs")}, "sources": sources}))
        self.output = open(folder / "server.log", "w")
        self.process = subprocess.Popen([BINARY, "run", "--config", config, "--frontend-dir", ROOT / "frontend",
                                         "--no-open-browser"], stdout=self.output, stderr=subprocess.STDOUT)
        end = time.monotonic() + 15
        while True:
            try:
                urllib.request.urlopen(self.url, timeout=1).close()
                break
            except OSError:
                assert self.process.poll() is None and time.monotonic() < end, (folder / "server.log").read_text()[-2000:]
                time.sleep(0.1)

    def close(self):
        self.process.terminate()
        self.process.wait(30)
        self.output.close()

    def send(self, line, expect, timeout=8):
        """Send a command and wait for a line that contains `expect`."""
        done = subprocess.run([BINARY, "tx", "--url", self.url, "--source", "board", "--line", line, "--expect", expect,
                               "--timeout", f"{timeout}s"], capture_output=True, text=True)
        assert done.returncode == 0, f"{line!r}: no {expect!r}\n{(done.stdout + done.stderr)[-1500:]}"

    def lines(self):
        """What the board sent, in every session so far."""
        files = sorted(self.folder.glob("logs/*/*__board__*.log"), key=os.path.getmtime)
        return [line.split("] ", 1)[-1] for f in files for line in f.read_text(errors="replace").splitlines()]

    def since(self, start, pattern):
        return [m for line in self.lines()[start:] if (m := re.fullmatch(pattern, line.strip()))]

    def traces(self):
        with urllib.request.urlopen(self.url + "/api/v1/trace/current", timeout=5) as answer:
            return json.load(answer)["traces"]


@pytest.fixture(scope="module")
def board(tmp_path_factory):
    board = Board(tmp_path_factory.mktemp("playground"))
    try:
        time.sleep(1)
        yield board
    finally:
        board.close()


@pytest.fixture(autouse=True)
def calm(board):
    board.send("mode calm", "ok: mode calm")


def test_commands_are_answered(board):
    board.send("help", "ok: burst")
    board.send("status", "ok: status led=500 log=1000")
    board.send("led 250", "ok: led 250 led=250")
    for wrong in ("nonsense", "led 5", "burst 0"):
        board.send(wrong, f"error: unknown command '{wrong}'")


def test_burst_arrives_whole_and_in_order(board):
    start = len(board.lines())
    board.send("burst 1000", "ok: burst 1000", timeout=20)
    time.sleep(0.5)
    assert [int(m[1]) for m in board.since(start, r"burst: (\d+)/1000")] == list(range(1, 1001))


def test_no_sample_is_lost_while_busy(board):
    start = len(board.lines())
    board.send("mode busy", "ok: mode busy")
    time.sleep(3)
    board.send("mode calm", "ok: mode calm")
    numbers = [int(m[1]) for m in board.since(start, r"data: n=(\d+) .*")]
    assert len(numbers) >= 28
    assert numbers == list(range(numbers[0], numbers[0] + len(numbers)))


def test_quiet_is_quiet(board):
    board.send("mode quiet", "ok: mode quiet")
    time.sleep(1)
    start = len(board.lines())
    time.sleep(3)
    assert board.since(start, r"(led|data|storage):.*") == []


def test_capture_goes_on_after_a_reset(board):
    before = board.lines()
    board.send("reset", "boot: playground")
    time.sleep(2.5)
    after = board.lines()
    assert after[:len(before)] == before
    rest = "\n".join(after[len(before):])
    assert re.search(r"ok: reset\n(.*\n)*.*boot: playground.*\n(.*\n)*data: n=1 ", rest), rest


@needs_trace
def test_trace_is_complete_while_busy(board):
    time.sleep(2)
    before = board.traces()[-1]
    board.send("mode busy", "ok: mode busy")
    time.sleep(3)
    board.send("mode calm", "ok: mode calm")
    time.sleep(1)
    after = board.traces()[-1]
    assert after["source"] == before["source"] and after["gaps"] == before["gaps"]
    assert after["events"] > before["events"] + 1000


@needs_trace
def test_lost_events_are_reported(board):
    before = board.traces()[-1]["gaps"]
    board.send("flood 100", "ok: flood 100")
    time.sleep(2)
    assert board.traces()[-1]["gaps"] > before


@needs_trace
def test_a_reset_starts_a_new_trace(board):
    before = board.traces()
    board.send("reset", "boot: playground")
    time.sleep(4)
    after = board.traces()
    assert len(after) > len(before) and after[-1]["live"] and not after[-2]["live"]
    assert after[-1]["events"] > 100
