"""Two zephyr-trace devices, `dut` and `dut2`, and two quiet text sources, `x` and `y`.

Prints {"port"} when ready, then answers every JSON command on stdin with one JSON line.
The first argument is the `ui` part of the configuration as JSON, the second one adds a simulated instrument.
"""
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


class Source:
    def __init__(self, sock, label):
        self.sock, self.label, self.boot, self.n = sock, label, 0, 0
        self.restart()

    def restart(self):
        self.boot += 1
        self.device = Device(boot=self.boot)
        self.zero, self.steps = time.monotonic_ns() - 10_000_000, 0
        self.sock.sendall(self.device.start())

    def now(self):
        return time.monotonic_ns() - self.zero

    def tick(self):
        ns = self.now()
        events = [switch(ns - 6_000_000, "in", "work"), switch(ns - 1_000_000, "out", "work"),
                  switch(ns - 1_000_000, "in", "idle"), switch(ns, "out", "idle")]
        self.sock.sendall(b"".join(self.device.trace(events)))
        self.steps += 1
        if self.steps % 5 == 0:
            self.n += 1
            self.sock.sendall(self.device.text(f"{self.label} line {self.n}\n".encode()))
            return (f"{self.label} line {self.n}", self.device.ns)
        return None


def main():
    with tempfile.TemporaryDirectory() as folder, socket.create_server(("127.0.0.1", 0)) as a, socket.create_server(("127.0.0.1", 0)) as b:
        folder = pathlib.Path(folder)
        (folder / "home").mkdir()
        cli = Cli([ROOT / "target/debug/embed-log"], folder / "home")
        trace = lambda s: {"type": "tcp", "host": "127.0.0.1", "port": s.getsockname()[1],  # noqa: E731
                           "parser": {"type": "zephyr-trace", "metadata": str(METADATA)}}
        quiet = {}
        for name in ("x", "y"):
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
                s.bind(("127.0.0.1", 0))
                quiet[name] = {"type": "udp", "port": s.getsockname()[1]}
        log = EmbedLog(cli, folder, trace(a), dut2=trace(b), **quiet)
        if len(sys.argv) > 1:
            config = json.loads(log.config.read_text()) | {"ui": json.loads(sys.argv[1])}
            if len(sys.argv) > 2:   # a simulated instrument named `power`; the argument describes it, as in docs/instruments.md
                (folder / "sim.json").write_text(sys.argv[2])
                config["sources"]["power"] = {"type": "instrument", "driver": "sim", "path": str(folder / "sim.json"), "mode": "ampere",
                                              "voltage_mv": 3300, "policy": {"output": "allow"}}
            log.config.write_text(json.dumps(config))
        with log:
            a.settimeout(10)
            b.settimeout(10)
            print(json.dumps({"port": log.port}), flush=True)
            sources = None
            for text in sys.stdin:
                command, lines, more = json.loads(text), {}, {}
                if sources is None:
                    sources = [Source(a.accept()[0], "dut"), Source(b.accept()[0], "dut2")]
                if "run" in command:
                    end = time.monotonic() + command["run"]
                    while time.monotonic() < end:
                        for source in sources:
                            item = source.tick()
                            if item:
                                lines[item[0]] = item[1]
                        time.sleep(0.02)
                elif "session" in command:
                    log.new_session(command["session"])
                elif "boot" in command:
                    for source in sources:
                        source.restart()
                elif "export" in command:
                    more = {"file": str(folder / "report.html")}
                    cli.any("sessions", "export", log.sessions[-1].id, "--dir", log.logs, "--output", more["file"])
                if lines:
                    for line in lines:
                        wait(lambda name=line: name in log.sessions[-1].lines, 5, line)
                print(json.dumps({"sources": {s.label: s.device.ns for s in sources}, "lines": lines,
                                  "session": log.sessions[-1].id, **more}), flush=True)


main()
