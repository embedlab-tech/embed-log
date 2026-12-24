"""The real program with a device whose clock runs in real time, for the live tests.

Prints {"port"} when ready, then answers every JSON command on stdin with one JSON line:
  {"run": seconds}      the device works: switches, "line N" with a trace time, and "host N" on another source without one
  {"session": title}    a new session          {"boot": true}  the device restarts
  {"host": text}        only a line on the other source, nothing from the device
  {"wait": true}        until everything sent is recorded
  {"export": true}      write the report of the running session; the answer has "file"
The first argument, if any, is the `ui` part of the configuration as JSON, or as YAML that starts with "ui:".
The answer: {"ns": device time now, "lines": {text: trace time in ns}} with the lines sent since the last answer. Ends with stdin."""
import json
import pathlib
import socket
import struct
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(ROOT / "tests/acceptance/trace"))
from conftest import Cli  # noqa: E402
from live import METADATA, Device, EmbedLog, wait  # noqa: E402
from story import NUMBER  # noqa: E402


def switch(ns, kind, thread):
    return struct.pack("<QHI20s", ns, NUMBER[f"thread_switched_{kind}"], 0x1000 + 16 * ["work", "idle"].index(thread), thread.encode())


class Board:
    def __init__(self, dut, host):
        self.dut, self.host, self.boot, self.n = dut, host, 0, 0
        self.restart()

    def restart(self):
        self.boot += 1
        self.device, self.zero, self.steps = Device(boot=self.boot), time.monotonic_ns() - 10_000_000, 0
        self.dut.sendall(self.device.start())

    def now(self):
        return time.monotonic_ns() - self.zero

    def run(self, seconds):
        lines, end = {}, time.monotonic() + seconds
        while time.monotonic() < end:
            ns = self.now()
            events = [switch(ns - 6_000_000, "in", "work"), switch(ns - 1_000_000, "out", "work"), switch(ns - 1_000_000, "in", "idle"), switch(ns, "out", "idle")]
            self.dut.sendall(b"".join(self.device.trace(events)))
            self.steps += 1
            if self.steps % 5 == 0:
                self.n += 1
                self.dut.sendall(self.device.text(f"line {self.n}\n".encode()))
                lines[f"line {self.n}"] = self.device.ns
            if self.steps % 5 == 3:
                lines[f"host {self.n}"] = self.now()
                self.host.sendall(f"host {self.n}\n".encode())
            if self.steps % 10 == 0:
                self.device.ns = self.now()
                self.dut.sendall(self.device.info())
            time.sleep(0.02)
        return lines


def main():
    with tempfile.TemporaryDirectory() as folder, socket.create_server(("127.0.0.1", 0)) as a, socket.create_server(("127.0.0.1", 0)) as b:
        folder = pathlib.Path(folder)
        (folder / "home").mkdir()
        cli = Cli([ROOT / "target/debug/embed-log"], folder / "home")
        tcp = lambda s, parser: {"type": "tcp", "host": "127.0.0.1", "port": s.getsockname()[1], "parser": parser}  # noqa: E731
        log = EmbedLog(cli, folder, tcp(a, {"type": "zephyr-trace", "metadata": str(METADATA)}), host=tcp(b, {"type": "text"}))
        if len(sys.argv) > 1 and sys.argv[1].startswith("ui:"):
            rest = {k: v for k, v in json.loads(log.config.read_text()).items() if k != "ui"}
            log.config.write_text("".join(f"{k}: {json.dumps(v)}\n" for k, v in rest.items()) + sys.argv[1] + "\n")
        elif len(sys.argv) > 1:
            log.config.write_text(json.dumps(json.loads(log.config.read_text()) | {"ui": json.loads(sys.argv[1])}))
        with log:
            a.settimeout(10)
            b.settimeout(10)
            print(json.dumps({"port": log.port}), flush=True)
            board = None
            for text in sys.stdin:
                command, lines, more = json.loads(text), {}, {}
                if board is None:
                    board = Board(a.accept()[0], b.accept()[0])
                if "run" in command:
                    lines = board.run(command["run"])
                elif "host" in command:
                    board.host.sendall((command["host"] + "\n").encode())
                    wait(lambda: command["host"] in log.sessions[-1].lines, 5, command["host"])
                elif "session" in command:
                    log.new_session(command["session"])
                elif "boot" in command:
                    board.restart()
                elif "export" in command:
                    more = {"file": str(folder / "report.html")}
                    cli.any("sessions", "export", log.sessions[-1].id, "--dir", log.logs, "--output", more["file"])
                if lines:
                    last = list(lines)[-1]
                    wait(lambda: last in log.sessions[-1].lines, 5, last)
                print(json.dumps({"ns": board.device.ns, "lines": lines, "session": log.sessions[-1].id, **more}), flush=True)


main()
