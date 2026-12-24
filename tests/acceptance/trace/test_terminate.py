"""`kill` (SIGTERM, also what systemd and containers send) ends a capture as cleanly as Ctrl-C."""
import os
import signal
import time

import pytest

import live
from live import Device, EmbedLog, wait
from test_live import PARSER

EVENTS = live.capture_events()[:40]


def gone(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


@pytest.mark.parametrize("number", [signal.SIGTERM, signal.SIGINT])
def test_events_that_wait_for_the_first_info_are_kept(cli, tmp_path, number):
    path = tmp_path / "in"
    path.touch()
    with EmbedLog(cli, tmp_path, {"type": "file", "path": str(path), "parser": PARSER}) as log:
        time.sleep(0.5)
        with path.open("ab", buffering=0) as f:
            f.write(b"\0" + b"".join(Device().trace(EVENTS)))
        time.sleep(1)
        assert log.sessions[0].traces["dut"].events == b"", "they should still wait for an INFO frame"
        pid, log.pid = log.pid, None
        os.kill(pid, number)
        wait(lambda: gone(pid), 10, "end of the process")
    session, = log.sessions
    assert session.traces["dut"].events == b"".join(EVENTS)
    assert any("metadata" in m for m in session.lines), "a warning says that the metadata was not checked"
