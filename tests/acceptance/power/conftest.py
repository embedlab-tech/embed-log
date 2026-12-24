"""Runs the real program with a simulated instrument. Contract: docs/instrument-contract.md, section 7."""
import http.client
import json
import os
import pathlib
import signal
import socket
import struct
import subprocess
import sys
import time

import pytest

HERE = pathlib.Path(__file__).parent
ROOT = HERE.parent.parent.parent
sys.path[:0] = [str(HERE), str(ROOT / "tests/acceptance/trace")]  # web.py of the trace tests: get(), Socket
OHM = 1000
POLICY = {"output": "allow", "voltage_mv": {"min": 1800, "max": 5000}, "capture": {"max_duration": "10s"}}


@pytest.fixture(scope="session")
def program():
    """Release build: these tests judge speed."""
    subprocess.run(["cargo", "build", "--locked", "-q", "--release", "-p", "embed-log-cli", "--bin", "embed-log"], cwd=ROOT, check=True)
    return ROOT / "target/release/embed-log"


def wait(check, seconds=5, what="the expected state"):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if value := check():
            return value
        time.sleep(0.02)
    raise AssertionError(f"no {what} within {seconds} s")


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Bench:
    """One configuration in its own folder. `with bench: ...` starts and stops the program."""

    def __init__(self, program, folder):
        self.program, self.folder, self.pid = program, folder, None
        self.port, self.logs, self.file = port(), folder / "logs", folder / "embed-log.yml"
        self.scenario = {"rate": 100_000, "load_ohm": OHM, "settle_ms": 50, "confirms": False, "sent": str(folder / "sent.jsonl")}
        self.power = {"type": "instrument", "driver": "sim", "path": str(folder / "sim.json"), "voltage_mv": 3000, "policy": POLICY}
        self.others, self.ui = {}, None

    def write(self):
        (self.folder / "sim.json").write_text(json.dumps(self.scenario))
        config = {"version": 2, "server": {"listen": f"127.0.0.1:{self.port}"}, "logs": {"dir": str(self.logs)}, "sources": {"power": self.power, **self.others}}
        self.file.write_text(json.dumps(config | ({"ui": self.ui} if self.ui else {})))  # JSON is YAML

    def run(self, *args, code=0):
        """An embed-log command with --json; its answer."""
        env = {k: v for k, v in os.environ.items() if not k.startswith("EMBED_LOG_")} | {"EMBED_LOG_RUNTIME_DIR": str(self.folder / "rt")}
        done = subprocess.run([self.program, *map(str, args), "--json"], capture_output=True, text=True, timeout=60, cwd=self.folder, env=env)
        assert done.returncode == code or code is None, f"{args}: exit {done.returncode}\n{done.stdout[-800:]}\n{done.stderr[-800:]}"
        return json.loads(done.stdout)

    def __call__(self, *args, code=0):
        """instrument commands: bench("set", "power", "output", "on")."""
        return self.run("instrument", *args, "--instance", "t", code=code)

    def refused(self, *args):
        answer = self(*args, code=None)
        assert answer["ok"] is False, answer
        return answer["error"]

    def config_error(self):
        self.write()
        return self.run("doctor", "--config", self.file, code=None).get("config_error")

    def __enter__(self):
        self.write()
        self.pid = self.run("run", "--daemon", "--instance", "t", "--config", self.file)["instance"]["pid"]
        return self

    def __exit__(self, *_):
        if self.pid:
            self.pid = None
            self.run("stop", "--instance", "t")

    def signal(self, number):
        pid, self.pid = self.pid, None
        os.kill(pid, number)

        def gone():
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
        wait(gone, 5, "end of the program")

    def kill(self):
        self.signal(signal.SIGKILL)

    @property
    def state(self):
        return self("describe", "power")["state"]

    def on(self, voltage=None):
        if voltage:
            self("set", "power", "voltage", voltage)
        self("set", "power", "output", "on")
        return wait(lambda: (s := self.state)["output"] and not s["settling"] and s["current"] and s, 5, "steady current")

    @property
    def sent(self):
        """What reached the device: [(control, value)]."""
        file = self.folder / "sent.jsonl"
        return [(d["control"], d["value"]) for d in map(json.loads, file.read_text().splitlines())] if file.exists() else []

    @property
    def session(self):
        return max(self.logs.glob("*/manifest.json"), key=lambda p: json.loads(p.read_text())["started_at"]).parent

    def lines(self, source="power"):
        file = self.session / "combined.jsonl"
        records = [json.loads(x) for x in file.read_text().splitlines() if x.endswith("}")]
        return [r for r in records if r["source_id"] == source]

    def info(self):
        return json.loads((self.session / "power.samples.json").read_text())

    def intervals(self):
        data = (self.session / "power.samples").read_bytes()
        return list(struct.iter_unpack("<3f", data[:len(data) // 12 * 12]))

    def get(self, question, session="current", **fields):
        """(status, body) of the HTTP interface."""
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        c.request("GET", f"/api/v1/instrument/{session}/power/{question}?" + "&".join(f"{k}={v}" for k, v in fields.items()))
        r = c.getresponse()
        return r.status, r.read()

    def cpu(self):
        """Seconds of processor time used so far."""
        out = subprocess.run(["ps", "-o", "time=", "-p", str(self.pid)], capture_output=True, text=True).stdout.strip()
        if pathlib.Path(f"/proc/{self.pid}/stat").exists():
            f = pathlib.Path(f"/proc/{self.pid}/stat").read_text().rpartition(")")[2].split()
            return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")
        return sum(float(x) * 60 ** n for n, x in enumerate(reversed(out.replace("-", ":").split(":"))))

    def memory_mb(self):
        return int(subprocess.run(["ps", "-o", "rss=", "-p", str(self.pid)], capture_output=True, text=True).stdout) / 1024


@pytest.fixture
def bench(program, tmp_path):
    b = Bench(program, tmp_path)
    yield b
    if b.pid:
        b.kill()


def near(a, b, part=0.01):
    assert a is not None and abs(a - b) <= abs(b) * part, f"{a} is not {b} (within {part:.1%})"
