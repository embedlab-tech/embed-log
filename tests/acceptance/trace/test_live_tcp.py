"""The tcp source (docs/trace-live.md), with a fake OpenOCD."""
import json
import random
import socket

import pytest

import live
from live import Device, EmbedLog, paced, wait
from test_live import EVENTS, PARSER
from test_swo import wrap


@pytest.fixture
def server():
    with socket.create_server(("127.0.0.1", 0)) as s:
        s.settimeout(10)
        yield s


def source(server, **parser):
    return {"type": "tcp", "host": "127.0.0.1", "port": server.getsockname()[1], "parser": PARSER | parser}


@pytest.mark.parametrize("missing", ["host", "port"])
def test_a_bad_config_is_refused(cli, tmp_path, server, missing):
    bad = source(server)
    del bad[missing]
    message = json.dumps(EmbedLog(cli, tmp_path, bad).start(code=1)["error"])
    assert "dut" in message and missing in message


@pytest.mark.parametrize("link", ["stream", "swo"])
def test_a_capture_is_exact(cli, tmp_path, server, link):
    device, whole = Device(), b"".join(EVENTS)
    frames = [device.start(), *device.trace(EVENTS)]
    if link == "swo":
        rng = random.Random(4)
        frames = [wrap(f, rng) for f in frames]
    with EmbedLog(cli, tmp_path, source(server, link=link)) as log:
        connection, _ = server.accept()
        with connection:
            paced(connection.sendall, frames, 1_000_000)
            log.wait_for(len(whole))
    trace = log.sessions[0].traces["dut"]
    assert trace.events == whole and trace.gaps == []


def test_it_connects_again(cli, tmp_path, server):
    """The connection breaks inside a frame: that frame is lost, reported once, and the rest is there."""
    device = Device()
    start, a, broken, b = device.start(), device.trace(EVENTS[:800]), device.trace(EVENTS[800:808])[0], device.trace(EVENTS[808:1600])
    kept = b"".join(EVENTS[:800] + EVENTS[808:1600])
    with EmbedLog(cli, tmp_path, source(server)) as log:
        connection, _ = server.accept()
        with connection:
            paced(connection.sendall, [start, *a, broken[:-9]])
            log.wait_for(len(b"".join(EVENTS[:800])))
        connection, _ = server.accept()
        with connection:
            paced(connection.sendall, b)
            log.wait_for(len(kept))
    session = log.sessions[0]
    trace = session.traces["dut"]
    assert trace.events == kept
    assert trace.gaps == [(len(b"".join(EVENTS[:800])), "link", None)]
    assert any("disconnected" in m for m in session.lines)


def test_it_waits_for_a_server_that_starts_later(cli, tmp_path):
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    text = {"type": "tcp", "host": "127.0.0.1", "port": port}
    with EmbedLog(cli, tmp_path, text) as log:
        with socket.create_server(("127.0.0.1", port)) as server:
            server.settimeout(10)
            connection, _ = server.accept()
            with connection:
                connection.sendall(b"hello from openocd\n")
                wait(lambda: "hello from openocd" in log.sessions[0].lines, 10, "log line")
        assert len(log.sessions[0].lines) < 10, "every attempt makes a line"
