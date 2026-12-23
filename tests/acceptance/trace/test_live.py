"""Live capture (docs/trace-live.md), with a fake device on a pseudo terminal and in a file."""
import json
import os
import shutil
import sys
import time
import tty

import pytest

import live
from live import Device, EmbedLog, paced, wait

EVENTS = live.capture_events()
PARSER = {"type": "zephyr-trace", "metadata": str(live.METADATA)}


class Terminal:
    def __init__(self):
        self.master, self.slave = os.openpty()
        tty.setraw(self.master)
        tty.setraw(self.slave)
        baud = 3_000_000 if sys.platform == "linux" else 115_200
        self.source = {"type": "uart", "path": os.ttyname(self.slave), "baud": baud, "parser": PARSER}

    def write(self, data):
        while data:
            data = data[os.write(self.master, data):]

    def close(self):
        os.close(self.master)
        os.close(self.slave)


@pytest.fixture
def terminal():
    t = Terminal()
    yield t
    t.close()


@pytest.mark.parametrize("change, word", [
    ({"parser": {"type": "zephyr-trace"}}, "metadata"),
    ({"parser": {"type": "zephyr-trace", "metadata": "missing"}}, "metadata"),
    ({"parser": {"type": "zephyr-trace", "metadata": "embed-log.yml"}}, "metadata"),
    ({"parser": {"type": "text", "metadata": str(live.METADATA)}}, "metadata"),
    ({"parser": {**PARSER, "link": "jtag"}}, "link"),
    ({"parser": {"type": "text", "link": "swo"}}, "link"),
    ({"type": "udp", "port": 5000, "path": None, "parser": PARSER}, "zephyr-trace"),
])
def test_a_bad_config_is_refused(cli, tmp_path, change, word):
    source = {k: v for k, v in ({"type": "file", "path": str(tmp_path / "in"), "parser": PARSER} | change).items() if v}
    message = json.dumps(EmbedLog(cli, tmp_path, source).start(code=1)["error"])
    assert "dut" in message and word in message


def test_a_whole_capture_over_uart_is_exact(cli, tmp_path, terminal):
    """3 Mbaud, with console text and an INFO every so often. No event may pass through the log."""
    device, frames = Device(), []
    frames.append(device.start())
    for p in range(0, len(EVENTS), 2000):
        frames += device.trace(EVENTS[p:p + 2000])
        frames += [device.text(b"part one, "), device.text(f"part two {p}\nnext".encode()), device.text(b" line\n"), device.info()]
    whole = b"".join(EVENTS)
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames)
        log.wait_for(len(whole))
    session, = log.sessions
    trace = session.traces["dut"]
    assert trace.events == whole and trace.gaps == [] and trace.metadata == live.METADATA.read_bytes()
    clocks = trace.info["clocks"]
    assert len(clocks) == 1 + len(range(0, len(EVENTS), 2000))
    assert clocks[0] == {"offset": 0, "boot_id": 1, "trace_ns": 0, "uptime_ticks": 0, "ticks_per_sec": 10_000}
    assert clocks[-1]["offset"] == len(whole) and clocks[-1]["trace_ns"] == device.ns
    text = [m for p in range(0, len(EVENTS), 2000) for m in (f"part one, part two {p}", "next line")]
    assert [m for m in session.lines if m in set(text)] == text
    assert len(session.lines) <= len(text) + 5, "something else of the trace reached the log"


def test_the_cli_works_while_it_captures(cli, tmp_path, terminal):
    device = Device()
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        first = b"".join(EVENTS[:4000])
        paced(terminal.write, [device.start(), *device.trace(EVENTS[:4000])])
        log.wait_for(len(first), seconds=3)
        summary = json.loads(cli("summary", log.sessions[0].id, "--dir", log.logs, "--json"))
        assert summary["events"] == 4000 and summary["gaps"] == 0


def test_every_loss_is_reported(cli, tmp_path, terminal):
    device = Device()
    frames = [device.start(), *device.trace(EVENTS[:80])]
    device.trace(EVENTS[80:88])  # made, never sent
    frames += device.trace(EVENTS[88:160])
    device.dropped = 7
    frames += device.trace(EVENTS[160:240])
    first, second = len(b"".join(EVENTS[:80])), len(b"".join(EVENTS[:80] + EVENTS[88:160]))
    kept = b"".join(EVENTS[:80] + EVENTS[88:240])
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames)
        log.wait_for(len(kept))
    session, = log.sessions
    trace = session.traces["dut"]
    assert trace.events == kept
    assert trace.gaps == [(first, "link", None), (second, "device", 7)]
    assert len([m for m in session.lines if "trace gap" in m]) == 2


def test_a_new_session_loses_no_event(cli, tmp_path, terminal):
    device = Device()
    frames = [device.start(), *device.trace(EVENTS[:12000])]
    whole = b"".join(EVENTS[:12000])
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames[:500])
        log.new_session("second")
        paced(terminal.write, frames[500:1000])
        log.new_session("third")
        paced(terminal.write, frames[1000:])
        wait(lambda: sum(len(s.traces["dut"].events) for s in log.sessions if s.traces) >= len(whole), 10, "all events")
    parts = [s.traces["dut"] for s in log.sessions]
    assert len(parts) == 3 and b"".join(p.events for p in parts) == whole
    for session, part in zip(log.sessions, parts):
        assert part.events and part.gaps == [] and part.metadata == live.METADATA.read_bytes()
        assert part.info["clocks"][0]["offset"] == 0 and part.info["clocks"][0]["ticks_per_sec"] == 10_000
        assert json.loads(cli("summary", session.id, "--dir", log.logs, "--json"))["events"] > 0


def test_a_restarted_device_gets_a_new_trace(cli, tmp_path, terminal):
    a, b = Device(boot=1), Device(boot=2)
    first, second = b"".join(EVENTS[:800]), b"".join(EVENTS[:400])
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, [a.start(), *a.trace(EVENTS[:800]), a.trace(EVENTS[800:808])[0][:-20], b.start(), *b.trace(EVENTS[:400])])
        log.wait_for(len(second), "dut@2")
    session, = log.sessions
    assert list(session.traces) == ["dut", "dut@2"]
    assert session.traces["dut"].events == first and session.traces["dut@2"].events == second
    assert session.traces["dut@2"].gaps == [] and session.traces["dut@2"].path.name == "dut@2.ctf"
    assert json.loads(cli("summary", session.id, "--source", "dut@2", "--dir", log.logs, "--json"))["events"] == 400
    failure = cli("summary", session.id, "--dir", log.logs, "--json", code=1)
    assert "dut@2" in failure


def test_old_bytes_before_the_first_info_are_dropped(cli, tmp_path, terminal):
    """What the ST-LINK still held from the boot before: the middle of a stream, cut off inside a frame."""
    old, new = Device(boot=1), Device(boot=2)
    old.seq = 1539
    left = b"".join(old.trace(EVENTS[2000:2040]))[7:-9]
    # they arrive when the port opens, long before the reset
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, [left])
        time.sleep(3)
        paced(terminal.write, [new.start(), *new.trace(EVENTS[:800])])
        log.wait_for(len(b"".join(EVENTS[:800])))
    session, = log.sessions
    trace = session.traces["dut"]
    assert list(session.traces) == ["dut"] and trace.events == b"".join(EVENTS[:800]) and trace.gaps == []
    assert not [m for m in session.lines if "trace gap" in m]


def test_joining_a_running_device_keeps_the_events_before_the_first_info(cli, tmp_path, terminal):
    device = Device()
    device.seq = 700
    frames = [*device.trace(EVENTS[:400]), device.info(), *device.trace(EVENTS[400:800])]
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames)
        log.wait_for(len(b"".join(EVENTS[:800])))
    trace = log.sessions[0].traces["dut"]
    assert trace.events == b"".join(EVENTS[:800]) and trace.gaps == []


def test_a_device_without_info_is_decoded_after_a_while(cli, tmp_path, terminal):
    device = Device()
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, [b"\0", *device.trace(EVENTS[:12000])])  # more than 2 s of the device's time
        log.wait_for(len(b"".join(EVENTS[:12000])))
    session, = log.sessions
    assert session.traces["dut"].events == b"".join(EVENTS[:12000]) and session.traces["dut"].info["clocks"] == []
    assert len([m for m in session.lines if "metadata" in m]) == 1


def test_a_short_capture_without_info_is_kept_at_the_end(cli, tmp_path, terminal):
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, [b"\0", *Device().trace(EVENTS[:400])])
        time.sleep(1)
    assert log.sessions[0].traces["dut"].events == b"".join(EVENTS[:400])


def test_a_killed_program_loses_at_most_a_second(cli, tmp_path, terminal):
    device = Device()
    log = EmbedLog(cli, tmp_path, terminal.source)
    log.start()
    paced(terminal.write, [device.start(), *device.trace(EVENTS[:2000])])
    time.sleep(1.5)
    log.kill()
    session, = log.sessions
    assert session.traces["dut"].events == b"".join(EVENTS[:2000])
    assert json.loads(cli("summary", session.folder, "--json"))["events"] == 2000


def test_wrong_metadata_decodes_nothing_and_keeps_the_bytes(cli, tmp_path, terminal):
    device = Device(metadata=b"\x01" * 8)
    frames = [device.start(), *device.trace(EVENTS[:800])]
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames)
        raw = lambda: log.sessions[0].folder / "dut.raw"  # noqa: E731
        wait(lambda: raw().exists() and raw().stat().st_size >= len(b"".join(frames)), 10, "raw bytes")
    session, = log.sessions
    assert raw().read_bytes() == b"".join(frames)
    assert session.traces["dut"].events == b""
    assert len([m for m in session.lines if "metadata" in m]) == 1


def test_a_file_source_and_a_changed_metadata_file(cli, tmp_path):
    metadata, path, device = tmp_path / "metadata", tmp_path / "in.bin", Device()
    shutil.copy(live.METADATA, metadata)
    path.touch()
    source = {"type": "file", "path": str(path), "parser": {"type": "zephyr-trace", "metadata": "metadata"}}
    with EmbedLog(cli, tmp_path, source) as log:
        metadata.write_text("rebuilt")
        time.sleep(0.5)
        with path.open("ab") as f:
            paced(lambda data: (f.write(data), f.flush()), [device.start(), *device.trace(EVENTS[:800])])
        log.wait_for(len(b"".join(EVENTS[:800])))
    trace = log.sessions[0].traces["dut"]
    assert trace.events == b"".join(EVENTS[:800]) and trace.metadata == live.METADATA.read_bytes()
