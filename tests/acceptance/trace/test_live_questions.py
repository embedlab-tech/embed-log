"""Findings of the review: questions while the capture runs must not hold it up, lose events, or revive a finished trace."""
import os
import sys
import threading
import time

import pytest

from live import Device, EmbedLog, wait
from test_live import EVENTS, Terminal
from web import Socket, get, trace_path


def test_opening_a_trace_while_it_records_misses_nothing(cli, tmp_path):
    terminal = Terminal()
    try:
        for attempt in range(4):
            folder = tmp_path / str(attempt)
            folder.mkdir()
            with EmbedLog(cli, folder, terminal.source) as log:
                device = Device()
                frames = [device.start()] + device.trace(EVENTS)
                time.sleep(0.3)
                writer = threading.Thread(target=lambda: [(terminal.write(f), time.sleep(0.0005)) for f in frames])
                writer.start()
                wait(lambda: get(log.port, trace_path("current"))[1]["traces"][0]["events"] > 0, 10, "a first event")
                askers = [threading.Thread(target=lambda q=q: get(log.port, trace_path("current", "dut", *q[:1], **q[1])))
                          for q in [("lanes", {}), ("stats", {"from": 0, "to": 10**12}), ("window", {"from": 0, "to": 10**12, "px": 800})] * 3]
                [a.start() for a in askers]
                [a.join() for a in askers]
                writer.join()
                log.wait_for(sum(map(len, EVENTS)))
                lanes = wait(lambda: (a := get(log.port, trace_path("current", "dut", "lanes"))[1])["events"] == len(EVENTS) and a, 5,
                             f"{len(EVENTS)} events in the open trace")
                assert lanes["ticks_per_sec"] == 10_000
    finally:
        terminal.close()


def test_a_finished_trace_does_not_come_back_to_life(cli, tmp_path):
    terminal = Terminal()
    try:
        with EmbedLog(cli, tmp_path, terminal.source) as log:
            time.sleep(0.3)
            for boot in (1, 2):
                device = Device(boot=boot)
                terminal.write(device.start() + b"".join(device.trace(EVENTS[:400])))
                wait(lambda: len(log.sessions[-1].traces) == boot, 5, f"trace {boot}")
                time.sleep(0.5)
            with Socket(log.port) as browser:
                status, lanes = get(log.port, trace_path("current", "dut", "lanes"))
                assert status == 200 and lanes["events"] == 400
                time.sleep(0.5)
                assert [m for _, m in browser.of("trace") if m["source"] == "dut"] == []
            live = {t["source"]: t["live"] for t in get(log.port, trace_path("current"))[1]["traces"]}
            assert live == {"dut": False, "dut@2": True}
    finally:
        terminal.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc")
def test_files_of_finished_traces_are_closed(cli, tmp_path):
    """Otherwise a deleted spool keeps its disk space until the program ends, and a device that restarts often uses up all handles."""
    terminal = Terminal()
    try:
        with EmbedLog(cli, tmp_path, terminal.source) as log:
            time.sleep(0.3)
            for boot in range(1, 7):
                device = Device(boot=boot)
                terminal.write(device.start() + b"".join(device.trace(EVENTS[:400])))
                wait(lambda: len(log.sessions[-1].traces) == boot, 5, f"trace {boot}")
            log.new_session("next")
            terminal.write(b"".join(device.trace(EVENTS[400:800])))
            log.wait_for(sum(map(len, EVENTS[400:800])))

            def open_files():
                found = []
                for handle in os.scandir(f"/proc/{log.pid}/fd"):
                    try:
                        found.append(os.readlink(handle.path))
                    except OSError:
                        pass
                return found
            first = f"{log.sessions[0].folder}/"  # without the slash it also fits a "..._next" folder of the same second
            wait(lambda: [f for f in open_files() if f.startswith(first) and (".ctf" in f or "spool" in f)] == [], 3, "closed files")
    finally:
        terminal.close()
