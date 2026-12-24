"""Runs embed-log as a daemon around a fake device."""
import hashlib
import json
import os
import signal
import socket
import struct
import time

import wire
from conftest import DATA
from ctf import Ctf

METADATA = DATA / "metadata-v4.5.0"
HASH = hashlib.sha256(METADATA.read_bytes()).digest()[:8]


def capture_events():
    return Ctf(METADATA.read_text()).split((DATA / "pipeline-v4.5.0.ctf").read_bytes())


class Device:
    """Makes the frames a device sends."""

    def __init__(self, boot=1, metadata=HASH):
        self.boot, self.metadata, self.seq, self.dropped, self.ns = boot, metadata, 0, 0, 0

    def frame(self, kind, payload):
        out = wire.encode(wire.Frame(kind, self.seq, self.dropped, payload))
        self.seq = (self.seq + 1) & 0xFFFF
        return out

    def start(self):
        return b"\0" + self.info()

    def info(self):
        return self.frame(wire.INFO, struct.pack("<BBIQQI8s", 1, 0, self.boot, self.ns, self.ns // 100_000, 10_000, self.metadata))

    def text(self, data):
        return self.frame(wire.TEXT, data)

    def trace(self, events, per_frame=8):
        """A list of frames."""
        out = []
        for p in range(0, len(events), per_frame):
            out.append(self.frame(wire.TRACE, b"".join(events[p:p + per_frame])))
            self.ns = int.from_bytes(events[min(p + per_frame, len(events)) - 1][:8], "little")
        return out


def paced(write, frames, bytes_per_second=300_000):
    """Send like a 3 Mbaud UART."""
    start, sent, block = time.monotonic(), 0, bytearray()
    for n, frame in enumerate(frames):
        block += frame
        if len(block) >= 4096 or n == len(frames) - 1:
            write(bytes(block))
            sent += len(block)
            block.clear()
            time.sleep(max(0, start + sent / bytes_per_second - time.monotonic()))


def wait(check, seconds=10, what="the expected state"):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = check()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(f"no {what} within {seconds} s")


class Trace:
    def __init__(self, folder, entry):
        self.source = entry["source"]
        self.path = folder / entry["ctf"]
        self.events = self.path.read_bytes()
        self.metadata = (folder / entry["metadata"]).read_bytes()
        self.info = json.loads((folder / entry["info"]).read_text())
        self.gaps = [(g["offset"], g["reason"], g["events"]) for g in self.info["gaps"]]


class Session:
    def __init__(self, folder):
        self.folder = folder
        self.id = folder.name

    @property
    def traces(self):
        manifest = json.loads((self.folder / "manifest.json").read_text())
        return {t["source"]: Trace(self.folder, t) for t in manifest.get("traces", [])}

    @property
    def lines(self):
        return [json.loads(line)["message"] for line in (self.folder / "combined.jsonl").read_text().splitlines()]


class EmbedLog:
    def __init__(self, cli, folder, source, name="dut", **others):
        self.cli, self.folder, self.logs = cli, folder, folder / "logs"
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = self.port = s.getsockname()[1]
        config = {"version": 2, "server": {"listen": f"127.0.0.1:{port}"}, "logs": {"dir": str(self.logs)},
                  "sources": {name: source, **others}, "ui": {"tabs": [{"title": "Device", "sources": [name, *others]}]}}
        self.config = folder / "embed-log.yml"
        self.config.write_text(json.dumps(config))  # JSON is YAML
        self.pid = None

    def start(self, code=0):
        out = json.loads(self.cli.any("run", "--daemon", "--instance", "t", "--config", self.config, "--json", code=code))
        if code == 0:
            self.pid = out["instance"]["pid"]
        return out

    def __enter__(self):
        self.start()
        return self

    def __exit__(self, *_):
        self.stop()

    def stop(self):
        if self.pid:
            self.pid = None
            self.cli.any("stop", "--instance", "t", "--json")

    def kill(self):
        os.kill(self.pid, signal.SIGKILL)
        self.pid = None

    def new_session(self, title):
        self.cli.any("sessions", "new", "--title", title, "--instance", "t", "--json")

    @property
    def sessions(self):
        """Oldest first."""
        found = self.logs.glob("*/manifest.json")
        return [Session(p.parent) for p in sorted(found, key=lambda p: json.loads(p.read_text())["started_at"])]

    def wait_for(self, size, source="dut", seconds=10):
        """Until this many event bytes are on disk."""
        def enough():
            trace = self.sessions[-1].traces.get(source)
            return trace and len(trace.events) >= size
        wait(enough, seconds, f"{size} event bytes of {source}")
