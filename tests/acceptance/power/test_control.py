"""I6. What a person or an agent types, and what really reaches the device."""
import statistics
import time

import pytest
from conftest import OHM, near, wait


def test_five_volts(bench):
    with bench:
        state = bench.on("5V")
        near(state["current"], 5 / OHM)
        assert (state["voltage_mv"], state["output"], state["connected"]) == (5000, True, True)
        assert bench.sent == [("output", False), ("voltage", 5000), ("output", True)]
        assert any("voltage=5000mV" in r["message"] and "requested_by=cli" in r["message"] for r in bench.lines())
        bench("set", "power", "output", "off")
        assert bench.state["output"] is False


def test_the_configured_voltage_is_set_before_the_first_on(bench):
    with bench:
        bench.on()
        assert bench.sent[-2:] == [("voltage", 3000), ("output", True)]


@pytest.mark.parametrize("text, mv", [("3300mV", 3300), ("3.3V", 3300), ("3.3", 3300), ("5v", 5000), ("1800", 1800)])
def test_a_voltage_can_be_typed_naturally(bench, text, mv):
    """Without a unit: up to 5 are volts, 800 and more millivolts."""
    with bench:
        answer = bench("set", "power", "voltage", text)
        assert (answer["value"], answer["applied"]) == (mv, "sent")


def test_a_refusal_sends_nothing_and_helps(bench):
    bench.power["policy"] = {"output": "allow", "voltage_mv": {"min": 1800, "max": 3300}}
    with bench:
        before = bench.sent
        error = bench.refused("set", "power", "voltage", "5V")
        assert error["code"] == "POLICY_DENIED"
        assert (error["details"]["value"], error["details"]["min"], error["details"]["max"]) == (5000, 1800, 3300)
        assert all(w in error["message"] for w in ("5000", "1800", "3300", "power"))
        for text in ("33V", "fast", "-1", "12", ""):
            assert bench.refused("set", "power", "voltage", text)["code"] in ("INVALID_VALUE", "POLICY_DENIED"), text
        unknown = bench.refused("set", "pwoer", "output", "on")
        assert unknown["code"] == "UNKNOWN_INSTRUMENT" and "power" in unknown["message"], "names what exists"
        assert bench.sent == before


def test_without_a_policy_it_only_measures(bench):
    del bench.power["policy"]
    with bench:
        for command in (("voltage", "3V"), ("output", "on"), ("output", "off")):
            assert bench.refused("set", "power", *command)["code"] == "POLICY_DENIED"
        assert bench.sent == [("output", False)]
        assert all(c["allowed"] is None for c in bench("describe", "power")["controls"])


def test_the_same_value_again(bench):
    with bench:
        bench.on("5V")
        before = bench.sent
        assert bench("set", "power", "voltage", "5000mV")["ok"] and bench("set", "power", "output", "on")["ok"]
        assert bench.sent == before


def test_describe_and_list_are_enough_to_start(bench):
    with bench:
        assert [i["source"] for i in bench("list")["instruments"]] == ["power"]
        d = bench("describe", "power")
        voltage = next(c for c in d["controls"] if c["id"] == "voltage")
        assert (voltage["min"], voltage["max"], voltage["allowed"]) == (800, 5000, {"min": 1800, "max": 5000})
        assert [(c["id"], c.get("unit")) for c in d["channels"]][0] == ("current", "A")


def test_disconnected(bench):
    bench.scenario["faults"] = [{"at_ms": 1500, "disconnect_ms": 1500}]
    with bench:
        bench.on("5V")
        wait(lambda: not bench.state["connected"], 5, "disconnect")
        assert bench.refused("set", "power", "voltage", "3V")["code"] == "NOT_CONNECTED"
        state = wait(lambda: (s := bench.state)["connected"] and s, 5, "reconnect")
        assert state["output"] is False, "it stays off until someone switches it on"
        assert ("voltage", 3000) not in bench.sent, "a failed command is never sent later"


def test_commands_answer_quickly(bench):
    with bench:
        bench.on()
        times = []
        for n in range(20):
            start = time.monotonic()
            bench("set", "power", "voltage", f"{3000 + n}mV")
            times.append(time.monotonic() - start)
        assert statistics.median(times) < 0.1, f"{statistics.median(times) * 1000:.0f} ms with the start of the CLI"


def test_the_current_is_never_a_mix_with_settling(bench):
    bench.scenario["settle_ms"] = 400
    with bench:
        bench("set", "power", "output", "on")
        seen = []
        wait(lambda: (seen.append(bench.state), seen[-1]["current"])[1], 5, "a current")
        assert seen[0]["settling"] and seen[0]["current"] is None, seen[0]
        near(seen[-1]["current"], 3.0 / OHM, 0.02)
