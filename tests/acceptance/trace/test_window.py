"""Criterion 7: the zoom levels lose nothing. Everything is compared with `states`, which test_analysis.py proves."""
import random

import pytest

from conftest import DATA
from story import Story, inversion
from viewer import check_items, check_merged_threads, merged, overlap

CAPTURE = [DATA / "metadata-v4.5.0", DATA / "pipeline-v4.5.0.ctf", ""]


def busy():
    """10,000 switches, most of them short, with spans, marks, interrupts and a 1 us run in a long idle time."""
    rng, s, now = random.Random(7), Story(), 0
    s.event(0, "thread_priority_set", thread_id=s.ids.setdefault("work", 0x1000), name="work", prio=5)
    s.event(0, "thread_priority_set", thread_id=s.ids.setdefault("net", 0x1010), name="net", prio=-2)
    s.on(0, "idle")
    for n in range(5000):
        thread = rng.choice(["work", "net", "extra"])
        now += rng.choice([1, 2, 5, 40, 900])
        s.ready(now, thread)
        s.off(now, "idle")
        s.on(now, thread)
        if n % 3 == 0:
            s.mark(now, f"B:{thread}")
        if n % 5 == 0:
            s.mark(now, "V:level", rng.randrange(-100, 100))
            s.mark(now, "I:tick", n)
        now += rng.choice([1, 1, 3, 30, 400])
        if n % 7 == 0:
            s.event(now, "isr_enter")
            now += 1
            s.event(now, "isr_exit")
        if n % 3 == 0:
            s.mark(now, f"E:{thread}")
        if n % 11 == 0:
            s.pend(now, thread, "mutex", 0xB0)
        else:
            s.sleep(now, thread)
        s.on(now, "idle")
        if n in (1000, 3000, 3001):
            s.gap(n % 7)
    now += 500_000
    s.off(now, "idle")
    s.on(now, "work")
    s.sleep(now + 1, "work")
    s.on(now + 1, "idle")
    s.off(now + 500_000, "idle")
    s.lonely = now * 1000
    return s


def unfinished():
    """A main loop whose own span never ends, with many finished ones inside. It stops while `main` runs, about to wait for a mutex."""
    s = Story()
    s.on(0, "main")
    s.mark(0, "B:loop")
    for n in range(400):
        at = 10 + 100 * n
        s.mark(at, "B:step")
        s.mark(at + 5, "B:inner")
        s.event(at + 6, "isr_enter")
        s.event(at + 8, "isr_exit")
        s.mark(at + 10 + n % 7, "E:inner")
        s.mark(at + 30 + n % 11, "E:step")
        s.mark(at + 50, "V:fill", n)
        if n % 50 == 0:
            s.sleep(at + 60, "main")
            s.on(at + 60, "idle")
            s.off(at + 90, "idle")
            s.on(at + 90, "main")
    s.event(50_000, "mutex_lock_blocking", id=0xC0, timeout=0xFFFFFFFF)
    s.mark(50_010, "I:last")
    return s


STORIES = {"inversion": inversion, "busy": busy, "unfinished": unfinished}


@pytest.fixture(scope="module", params=["capture", *STORIES])
def trace(request, probe, viewer, tmp_path_factory):
    if request.param == "capture":
        files, story = CAPTURE, None
    else:
        story = STORIES[request.param]()
        files = story.save(tmp_path_factory.mktemp("t") / "t.ctf")
    states, summary, spans, _ = probe("analyse", *files, "idle")
    ask = viewer(files)
    ask.states, ask.summary, ask.spans, ask.files, ask.story = states, summary, spans, files, story
    ask.lanes = ask("lanes")
    return ask


def intervals(states, thread):
    return [(i["start"], i["end"], i["state"], i["reason"], i["object"], i["event"], None) for i in states["threads"][thread]]


def ranges(trace, count=25):
    start, end = trace.lanes["start"], trace.lanes["end"]
    rng = random.Random(3)
    out = [(start, end + 1, 1600), (start, end + 1, 16), (start, end + 1, 4096)]
    for _ in range(count):
        width = max(2, int((end - start) * 10 ** rng.uniform(-5, 0)))
        a = rng.randrange(start, max(start + 1, end - width + 1))
        out.append((a, a + width, rng.choice([16, 100, 800, 1600, 4096])))
    return out


def test_lanes(trace):
    lanes = trace.lanes
    assert {t["name"] for t in lanes["threads"]} == set(trace.states["threads"])
    assert (lanes["events"], lanes["gaps"]) == (trace.summary["events"], trace.summary["gaps"])
    assert lanes["end"] - lanes["start"] == trace.summary["duration_ns"]
    assert lanes["ticks_per_sec"] is None
    assert lanes["contexts"] == sorted({s["context"] or "?" for s in trace.states["spans"]})
    assert lanes["values"] == sorted({v["label"] for v in trace.states["values"] if v["kind"] == "value"})


def test_lanes_are_sorted_by_priority(viewer, tmp_path):
    lanes = viewer(busy().save(tmp_path / "t.ctf"), ticks=10_000)("lanes")
    assert [(t["name"], t["priority"]) for t in lanes["threads"]] == [("net", -2), ("work", 5), ("extra", None), ("idle", None)]
    assert lanes["ticks_per_sec"] == 10_000


def test_every_interval_is_in_every_window(trace):
    wanted = ranges(trace)
    for (lo, hi, px), w in zip(wanted, trace.ask([{"get": "window", "from": a, "to": b, "px": p} for a, b, p in wanted])):
        assert (w["from"], w["to"], w["px"]) == (lo, hi, px)
        assert set(w["threads"]) == set(trace.states["threads"])
        for thread, items in w["threads"].items():
            lane = intervals(trace.states, thread)
            check_items(items, lane, (lo, hi), px, thread)
            check_merged_threads(items, lane, (lo, hi), thread)
        check_items(w["isr"], [(a, b, None, None, None, None, None) for a, b in trace.states["isr"]], (lo, hi), px, "isr")
        contexts = {}
        for s in trace.states["spans"]:
            contexts.setdefault(s["context"] or "?", []).append((s["start"], s["end"], None, None, None, s["event"], s["label"]))
        for context, lane in contexts.items():
            check_items(w["spans"].get(context, []), lane, (lo, hi), px, f"spans of {context}")
        for label in trace.lanes["values"]:
            check_marks(w["values"].get(label, []), [v for v in trace.states["values"] if (v["kind"], v["label"]) == ("value", label)],
                        (lo, hi), px)
        check_marks(w["events"], [v for v in trace.states["values"] if v["kind"] == "event"], (lo, hi), px)


def check_marks(marks, all_marks, w, px):
    inside = [m for m in all_marks if w[0] <= m["start"] < w[1]]
    assert len(marks) <= px and sum(m["count"] for m in marks) == len(inside)
    pos = 0
    for m in marks:
        part = inside[pos:pos + m["count"]]
        pos += m["count"]
        first = part[0]
        assert (m["at"], m["label"], m["value"], m["event"], m["context"]) == \
            (first["start"], first["label"], first["value"], first["event"], first["context"])
        assert (m["min"], m["max"]) == (min(p["value"] for p in part), max(p["value"] for p in part))


def test_a_microsecond_is_visible_at_every_zoom(viewer, tmp_path):
    story = busy()
    ask = viewer(story.save(tmp_path / "t.ctf"))
    end = ask("lanes")["end"]
    for zoom in range(14):
        half = max(2000, end >> zoom)
        lo, hi = max(0, story.lonely - half), min(end + 1, story.lonely + half)
        for px in (16, 1600):
            items = ask("window", **{"from": lo, "to": hi, "px": px})["threads"]["work"]
            assert any("running" in i["states"] and i["start"] <= story.lonely < i["end"] for i in items), (zoom, px)


def test_gaps(viewer, tmp_path):
    story = inversion()
    story.gap(3)
    story.mark(200, "I:a")
    story.gap()
    story.gap(4)
    story.mark(300, "I:b")
    ask = viewer(story.save(tmp_path / "t.ctf"))
    assert ask("lanes")["gaps"] == 3
    gaps = ask("window", **{"from": 0, "to": 300_001, "px": 1000})["gaps"]
    assert sum(g["count"] for g in gaps) == 3 and {g["at"] for g in gaps} == {100_000, 200_000}
    assert sum(g["events"] or 0 for g in gaps) == 7
    assert ask("window", **{"from": 0, "to": 100_000, "px": 1000})["gaps"] == []
    assert not ask("stats", **{"from": 0, "to": 300_000})["complete"]
    assert ask("stats", **{"from": 0, "to": 100_000})["complete"]


def test_growing_gives_the_same_answers(trace, viewer):
    questions = [{"get": "lanes"}] + [{"get": "window", "from": a, "to": b, "px": p} for a, b, p in ranges(trace, 8)]
    questions += [{"get": "stats", "from": a, "to": b} for a, b, _ in ranges(trace, 4)]
    whole = trace.ask(questions)
    for pushes in ([1], [7, 1, 300], [4096]):
        assert viewer(trace.files, pushes=pushes).ask(questions) == whole, f"pushes of {pushes} events"


def test_statistics_of_the_whole_trace_equal_the_summary(trace):
    s = trace("stats", **{"from": trace.lanes["start"], "to": trace.lanes["end"]})
    assert s["isr_ns"] == trace.summary["isr_ns"]
    for name, t in trace.summary["threads"].items():
        assert s["threads"][name]["running_ns"] == t["running_ns"], name
        assert s["threads"][name]["cpu_percent"] == pytest.approx(t["cpu_percent"]), name
    assert {k: {f: v[f] for f in v if f != "worst_at"} for k, v in s["spans"].items()} == \
        {k: v for k, v in trace.spans.items() if v["count"]}


def test_a_finished_span_shows_while_the_one_around_it_is_open(viewer, tmp_path):
    ask = viewer(unfinished().save(tmp_path / "t.ctf"))
    assert ask("lanes")["contexts"] == ["main"]
    w = ask("window", **{"from": 0, "to": 50_010_001, "px": 1600})
    assert sum(i["count"] for i in w["spans"]["main"]) == 800
    assert ask("search", text="inner")["total"] == 400
    assert [s["label"] for s in ask("details", thread="main", at=217_000)["spans"]] == ["step", "inner"]
    last = w["threads"]["main"][-1]
    assert (last["state"], last["reason"], last["object"]) == ("running", None, None), "it does not wait yet"


def test_statistics_of_a_part(trace):
    for lo, hi, _ in ranges(trace, 12):
        s = trace("stats", **{"from": lo, "to": hi})
        isr = merged(trace.states["isr"])
        assert s["isr_ns"] == sum(overlap(a, b, lo, hi) for a, b in isr)
        for name, lane in trace.states["threads"].items():
            runs = [(max(i["start"], lo), min(i["end"], hi)) for i in lane if i["state"] == "running" and i["end"] > lo and i["start"] < hi]
            ran = sum(b - a for a, b in runs)
            if isr and runs:
                ran -= sum(overlap(a, b, c, d) for c, d in isr if d > lo and c < hi for a, b in runs)
            assert s["threads"][name]["running_ns"] == ran, (name, lo, hi)
            assert s["threads"][name]["cpu_percent"] == pytest.approx(100 * ran / (hi - lo)), name
        inside = {}
        for span in trace.states["spans"]:
            if lo <= span["start"] and span["end"] <= hi:
                inside.setdefault(span["label"], []).append(span)
        assert set(s["spans"]) == set(inside)
        for label, spans in inside.items():
            longest = max(x["end"] - x["start"] for x in spans)
            assert (s["spans"][label]["count"], s["spans"][label]["max_ns"]) == (len(spans), longest)
            at = s["spans"][label]["worst_at"]
            assert at in [{k: x[k] for k in ("start", "end", "context")} for x in spans if x["end"] - x["start"] == longest]
        waits = [{"thread": n, **{k: i[k] for k in ("start", "end", "object", "event")}} for n, lane in trace.states["threads"].items()
                 for i in lane if i["state"] == "blocked" and i["reason"] == "mutex" and lo <= i["start"] < hi]
        waits.sort(key=lambda x: (x["start"] - x["end"], x["start"]))
        assert [(x["end"] - x["start"], x["start"]) for x in s["waits"]] == [(x["end"] - x["start"], x["start"]) for x in waits[:5]]
        assert all(x in waits for x in s["waits"])


def test_details(viewer, tmp_path):
    ask = viewer(inversion().save(tmp_path / "t.ctf"))
    d = ask("details", thread="high", at=50_000)
    assert (d["start"], d["end"], d["state"], d["reason"], d["object"]) == (20_000, 80_000, "blocked", "mutex", 0xA0)
    assert d["ran"] == [["mid", 40_000], ["low", 20_000]] and d["holder"] == "low"
    assert [s["label"] for s in d["spans"]] == ["frame"]
    d = ask("details", thread="mid", at=30_000)
    assert (d["state"], d["ran"], d["holder"], d["spans"]) == ("running", [], None, [])
    assert "error" in ask("details", thread="nobody", at=0)
    assert "error" in ask("details", thread="mid", at=10**12)


def test_search(viewer, tmp_path):
    s = Story()
    s.on(0, "sensor")
    for at in (10, 30, 50):
        s.mark(at, "B:Read")
        s.mark(at + 5, "I:ready", at)
        s.mark(at + 10, "E:Read")
    s.mark(70, "V:spread", 3)
    ask = viewer(s.save(tmp_path / "t.ctf"))
    found = ask("search", text="read")
    assert found["threads"] == [] and found["total"] == 7
    assert [(h["kind"], h["label"], h["start"]) for h in found["hits"][:2]] == [("span", "Read", 10_000), ("event", "ready", 15_000)]
    assert (found["hits"][0]["end"], found["hits"][0]["context"]) == (20_000, "sensor")
    assert found["hits"][-1]["kind"] == "value" and found["hits"][-1]["end"] == 70_000
    after = ask("search", text="read", after=30_000, limit=1)
    assert (after["total"], [h["start"] for h in after["hits"]]) == (4, [35_000])
    assert ask("search", text="SENS")["threads"] == ["sensor"]
    assert ask("search", text="") == {"threads": [], "total": 0, "hits": []}


def test_an_empty_trace(viewer, tmp_path):
    ask = viewer(Story().save(tmp_path / "t.ctf"))
    lanes = ask("lanes")
    assert (lanes["start"], lanes["end"], lanes["events"], lanes["threads"]) == (0, 0, 0, [])
    assert ask("window", **{"from": 0, "to": 100, "px": 100})["threads"] == {}


@pytest.mark.parametrize("question", [
    "", "{", "[]", "{}", '{"get": "nothing"}', '{"get": "window"}', '{"get": "window", "from": 5, "to": 5, "px": 100}',
    '{"get": "window", "from": -1, "to": 5, "px": 100}', '{"get": "window", "from": 0, "to": 5, "px": 15}',
    '{"get": "window", "from": 0, "to": 5, "px": 4097}', '{"get": "window", "from": 0, "to": "x", "px": 100}',
    '{"get": "stats", "from": 9, "to": 5}', '{"get": "details", "at": 5}', '{"get": "search"}'])
def test_bad_questions_get_a_reason(viewer, tmp_path, question):
    ask = viewer(inversion().save(tmp_path / "t.ctf"))
    bad, good = ask.ask([question, {"get": "lanes"}])
    assert isinstance(bad.get("error"), str) and bad["error"] and "error" not in good
    assert "not implemented" not in bad["error"]


def test_the_largest_times_are_no_problem(viewer, tmp_path):
    top = 2**64 - 1
    w = viewer(inversion().save(tmp_path / "t.ctf"))("window", **{"from": 0, "to": top, "px": 4096})
    assert sum(i["count"] for i in w["threads"]["high"]) >= 3


HOST = 1_766_400_000_000.0


def clocks(ppm, delays, every=1_000_000_000):
    """INFO pairs once a second: the device runs `ppm` fast, frame n arrives delays[n] ms late."""
    return [(n * every, HOST + n * every / 1e6 / (1 + ppm / 1e6) + d) for n, d in enumerate(delays)]


@pytest.fixture
def minute(tmp_path):
    s = Story()
    for second in range(61):
        s.mark(second * 1_000_000, "I:second", second)
    return s.save(tmp_path / "t.ctf")


@pytest.mark.parametrize("ppm", [-150, 0, 80])
def test_log_time_to_trace_time_and_back(viewer, minute, ppm):
    rng = random.Random(ppm)
    late = [rng.choice([0.1, 0.2, 0.3, 0.4, 15, 60]) if n % 4 else 0.1 for n in range(61)]
    ask = viewer(minute, clocks=clocks(ppm, late))
    for second in (0.5, 7.5, 31.2, 59):
        host = HOST + second * 1000 / (1 + ppm / 1e6)
        there = ask("link", time=int(second * 1e9))
        assert abs(there["host_ms"] - host) < 1, (second, there)
        back = ask("link", host_ms=host)
        assert abs(back["time"] - second * 1e9) < 1e6, (second, back)
        assert abs(back["time"] - second * 1e9) <= back["uncertainty_ns"] + 500_000 and back["uncertainty_ns"] < 5_000_000
        assert "outside" not in back


def test_one_clock_pair_is_enough_and_far_away_is_less_certain(viewer, minute):
    ask = viewer(minute, clocks=[(1_000_000_000, HOST)])
    near, far = ask("link", host_ms=HOST + 1000), ask("link", host_ms=HOST + 50_000)
    assert abs(near["time"] - 2e9) < 1e5 and abs(far["time"] - 51e9) < 1e5
    assert far["uncertainty_ns"] >= 50e9 * 200e-6 > near["uncertainty_ns"]


def test_a_log_line_outside_the_trace(viewer, minute):
    ask = viewer(minute, clocks=clocks(0, [0] * 61))
    before, after = ask("link", host_ms=HOST - 60_000), ask("link", host_ms=HOST + 600_000)
    assert (before["time"], before["outside"], after["time"], after["outside"]) == (0, True, 60_000_000_000, True)


def test_without_a_clock_nothing_is_invented(viewer, minute):
    assert "clock" in viewer(minute)("link", time=5)["error"]
