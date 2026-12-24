"""I7. The driver against a fake device with the real protocol."""
import sys

import pytest
from conftest import near, wait
from ppk2 import Ppk2, amps


# macOS refuses to treat a pseudo terminal as a serial port.
if sys.platform == "darwin":
    pytest.skip("needs a pseudo terminal that works as a serial port", allow_module_level=True)


@pytest.fixture
def device(bench):
    d = Ppk2()
    bench.power |= {"driver": "ppk2", "path": d.path}
    yield d
    d.close()


def test_five_volts(bench, device):
    with bench:
        state = bench.on("5V")
        near(state["current"], amps(Ppk2.ON, Ppk2.RANGE, 5.0), 0.001)
        assert device.mv == 5000 and device.output
        commands = device.received
        assert commands.index(b"\x0c\x00") < commands.index(b"\x0d\x13\x88") < commands.index(b"\x0c\x01")
        assert b"\x11\x02" in commands, "source mode"
        near(bench.on("3V")["current"], amps(Ppk2.ON, Ppk2.RANGE, 3.0), 0.001)
        assert b"\x06" not in commands[commands.index(b"\x0c\x01"):], "a new voltage does not restart the measurement"
    assert device.output is False


def test_the_voltage_is_confirmed_although_the_device_answers_late(bench, device):
    with bench:
        assert bench("set", "power", "voltage", "3.3V")["applied"] == "confirmed"
        assert bench("set", "power", "output", "on")["applied"] == "sent"


def test_lost_samples_are_reported(bench, device):
    with bench:
        bench.on("5V")
        device.lose = 10
        wait(lambda: any("samples lost" in r["message"] for r in bench.lines()), 5, "message about lost samples")


def test_no_device(bench):
    bench.power |= {"driver": "ppk2", "path": "/dev/does-not-exist"}
    with bench:
        assert bench.state["connected"] is False
        assert bench.refused("set", "power", "output", "on")["code"] == "NOT_CONNECTED"
