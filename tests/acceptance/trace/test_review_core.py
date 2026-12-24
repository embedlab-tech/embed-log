"""Defects found by reviewing the finished viewer (task R1)."""
import pytest

from story import Story
from test_window import HOST


def nested(inner):
    """One long span in `main` that begins first and ends last, with short ones inside."""
    s = Story()
    s.on(0, "main")
    s.mark(0, "B:outer")
    for n in range(inner):
        s.mark(10 + 10 * n, f"B:inner{n}")
        s.mark(12 + 10 * n, f"E:inner{n}")
    s.mark(100, "E:outer")
    s.mark(1_000_000, "I:end")
    return s


@pytest.mark.parametrize("inner", [1, 2, 7])
def test_a_merged_span_reaches_to_the_latest_end(viewer, tmp_path, inner):
    items = viewer(nested(inner).save(tmp_path / "a.ctf"))("window", **{"from": 0, "to": 1_000_000_000, "px": 100})["spans"]["main"]
    assert sum(i["count"] for i in items) == inner + 1
    assert min(i["start"] for i in items) == 0 and max(i["end"] for i in items) == 100_000, items


@pytest.mark.parametrize("late", [[0, 500], [500, 0], [0, 300, 500], [400, 0, 500], [0, 0, 500]])
def test_few_pairs_and_most_of_them_late(viewer, tmp_path, late):
    """A frame is never early, so the best pair says how much the others were late (200 ppm of 2 s is 0.4 ms)."""
    s = Story()
    s.on(0, "main")
    s.mark(3_000_000, "I:end")
    pairs = [(n * 1_000_000_000, HOST + n * 1000 + ms) for n, ms in enumerate(late)]
    answer = viewer(s.save(tmp_path / "a.ctf"), clocks=pairs)("link", time=1_000_000_000)
    assert abs(answer["host_ms"] - (HOST + 1000)) < 2, answer
