"""W9. `ui.timelines` for traces: what is refused, with its place. docs/timeline-ui-spec.md, Configuration."""
import pathlib

import pytest

METADATA = pathlib.Path(__file__).parents[1] / "trace/data/metadata-v4.5.0"
LINE = {"id": "threads", "tracks": [{"source": "dut"}]}


@pytest.fixture
def config(bench):
    from conftest import port

    def set_ui(timelines, *views):
        bench.power = {"type": "udp", "port": port()}
        bench.others = {"dut": {"type": "tcp", "host": "127.0.0.1", "port": port(), "parser": {"type": "zephyr-trace", "metadata": str(METADATA)}},
                        "text": {"type": "udp", "port": port()}}
        bench.ui = {"timelines": timelines, "tabs": [{"title": "T", "rows": [{"views": list(views or ["dut"])}]}]}
        return bench
    return set_ui


def test_accepted(config):
    assert not config([LINE | {"title": "Threads", "span": "30s"}], "dut", "threads").config_error()


@pytest.mark.parametrize("timelines, views, words", [
    ([LINE | {"id": "dut"}], [], ["ui.timelines[0].id", "dut"]),
    ([LINE | {"tracks": []}], [], ["ui.timelines[0].tracks"]),
    ([LINE | {"tracks": [{"source": "nope"}]}], [], ["ui.timelines[0].tracks[0].source", "nope"]),
    ([LINE | {"tracks": [{"source": "text"}]}], [], ["ui.timelines[0].tracks[0].source", "text"]),
    ([LINE | {"tracks": [{"source": "dut", "lanes": ["threads", "cpu"]}]}], [], ["ui.timelines[0].tracks[0].lanes", "cpu"]),
    ([LINE, LINE | {"id": "more"}], [], ["ui.timelines[1]"]),
    ([LINE], ["dut", "thread"], ["ui.tabs[0]", "thread"]),
])
def test_a_mistake_names_its_place(config, timelines, views, words):
    error = config(timelines, *views).config_error()
    assert error and all(w in error for w in words), error


@pytest.mark.parametrize("track, words", [
    ({}, None),
    ({"channels": ["current"], "scale": "log"}, None),
    ({"channels": ["voltage"]}, ["tracks[0].channels", "voltage"]),
    ({"scale": "cubic"}, ["tracks[0].scale", "cubic"]),
    ({"lanes": ["threads"]}, ["tracks[0].lanes", "instrument"]),
])
def test_an_instrument_timeline(bench, track, words):
    bench.ui = {"timelines": [{"id": "graph", "tracks": [{"source": "power", **track}]}], "tabs": [{"title": "T", "rows": [{"views": ["graph"]}]}]}
    error = bench.config_error()
    assert all(w in error for w in words) if words else not error, error


def test_a_trace_and_an_instrument_need_their_own_timelines(config, bench):
    power = bench.power
    config([{"id": "both", "tracks": [{"source": "dut"}, {"source": "meter"}]}])
    bench.others["meter"] = power
    error = bench.config_error()
    assert error and "ui.timelines[0].tracks" in error and "one timeline for each" in error, error
