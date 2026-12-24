"""I4."""
import pytest


def test_minimal_and_full_configuration(bench):
    assert bench.config_error() is None
    bench.power = {"type": "instrument", "driver": "ppk2", "voltage_mv": 5000}  # everything else has a default
    assert bench.config_error() is None
    bench.power |= {"path": "auto", "mode": "ampere", "on_exit": "keep", "label": "Board", "policy": {"output": "allow"},
                    "record": {"interval": "10ms", "recent": "0s", "max_session_size": "1GB"}}
    assert bench.config_error() is None


@pytest.mark.parametrize("change, words", [
    ({"voltage_mv": 5001}, ["voltage_mv", "5000"]),
    ({"voltage_mv": 799}, ["voltage_mv", "800"]),
    ({"voltage_mv": 1500}, ["voltage_mv", "1800"]),  # inside the device's range, outside the policy
    ({"policy": {"voltage_mv": {"max": 5000}}}, ["policy", "min"]),
    ({"policy": {"output": "allow", "fan": "allow"}}, ["fan"]),
    ({"policy": {"capture": {"max_duration": "301s"}}}, ["max_duration", "300"]),
    ({"record": {"interval": "0ms"}}, ["interval"]),
    ({"record": {"interval": "10"}}, ["interval", "10"]),
    ({"driver": "scope"}, ["scope", "ppk2"]),
    ({"volts": 3}, ["volts"]),
])
def test_a_mistake_names_its_place(bench, change, words):
    bench.power |= change
    error = bench.config_error()
    assert error and all(w in error for w in ["power", *words]), error


def test_other_sources_do_not_take_instrument_fields(bench):
    bench.others = {"dut": {"type": "udp", "port": 6000, "voltage_mv": 3000}}
    assert "voltage_mv" in bench.config_error()
