"""W1. Rows in the configuration; what the browser receives."""
import pytest
from conftest import wait
from web import Socket

UDP = {n: {"type": "udp", "port": p} for n, p in (("a", 6101), ("b", 6102), ("c", 6103), ("d", 6104))}


@pytest.fixture
def layout(bench):
    from conftest import port

    def set_tabs(*tabs):
        bench.power = {"type": "udp", "port": port()}  # this task does not need an instrument
        bench.others = {n: {"type": "udp", "port": port()} for n in UDP}
        bench.ui = {"tabs": list(tabs)}
        return bench
    return set_tabs


def received(bench):
    with bench, Socket(bench.port) as s:
        return wait(lambda: s.of("config"), 5, "config message")[0][1]["tabs"]


def test_rows_and_short_form(layout):
    tabs = received(layout(
        {"title": "One", "rows": [{"views": ["power"], "height": 40}, {"views": ["a", "b"], "widths": [2, 1]}, {"views": ["c"]}]},
        {"title": "Two", "sources": ["d"]}))
    one, two = tabs
    assert one["panes"] == ["power", "a", "b", "c"] and two["panes"] == ["d"]
    assert [r["views"] for r in one["rows"]] == [["power"], ["a", "b"], ["c"]]
    assert [round(r["height"]) for r in one["rows"]] == [40, 30, 30]
    assert [round(w) for w in one["rows"][1]["widths"]] == [67, 33]
    assert two["rows"] == [{"views": ["d"], "height": 100, "widths": [100]}]


@pytest.mark.parametrize("tab, words", [
    ({"sources": ["a"], "rows": [{"views": ["b"]}]}, ["rows", "sources"]),
    ({"rows": []}, ["rows"]),
    ({"rows": [{"views": ["a"]}, {"views": ["b", "nope"]}]}, ["rows[1]", "nope"]),
    ({"rows": [{"views": ["a", "b"], "widths": [1]}]}, ["rows[0].widths"]),
    ({"rows": [{"views": ["a"], "height": 95}]}, ["rows[0].height"]),
    ({"rows": [{"views": ["a"], "height": 60}, {"views": ["b"], "height": 35}, {"views": ["c"]}]}, ["height"]),
    ({"rows": [{"views": ["a"]}, {"views": ["a"]}]}, ["rows[1]", "a"]),
    ({"rows": [{"views": ["a", "b", "c", "d"]}]}, ["rows[0].views"]),
])
def test_a_mistake_names_its_place(layout, tab, words):
    error = layout({"title": "T"} | tab).config_error()
    assert error and all(w in error for w in ["ui.tabs[0]", *words]), error
