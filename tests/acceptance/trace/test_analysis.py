"""Criterion 3: states, spans and statistics equal traces worked out by hand."""
import pytest

from story import Story, inversion


@pytest.fixture
def analyse(probe, tmp_path):
    def run(story, thread="none"):
        states, summary, spans, blocked = probe("analyse", *story.save(tmp_path / "s.ctf"), thread)
        return states, summary, spans, blocked
    return run


def times(states, thread):
    """[(start us, end us, state)]"""
    return [(i["start"] / 1000, i["end"] / 1000, i["state"]) for i in states["threads"][thread]]


# ---------------------------------------------------------------- states (task C3)

def test_states_of_an_inversion(analyse):
    story = inversion()
    states = analyse(story)[0]
    assert times(states, "low") == [(0, 10, "running"), (10, 20, "ready"), (20, 30, "running"), (30, 70, "ready"),
                                    (70, 80, "running"), (80, 100, "ready")]
    assert times(states, "high") == [(0, 10, "unknown"), (10, 20, "running"), (20, 80, "blocked"), (80, 100, "running")]
    assert times(states, "mid") == [(0, 30, "unknown"), (30, 70, "running"), (70, 100, "sleeping")]
    blocked = states["threads"]["high"][2]
    assert (blocked["reason"], blocked["object"], blocked["event"]) == ("mutex", 0xA0, story.blocked_at)


@pytest.mark.parametrize("what", ["semaphore", "msgq", "condvar"])
def test_states_name_the_reason(analyse, what):
    s = Story()
    s.on(0, "a")
    s.pend(5, "a", what, 0xB0)
    s.on(5, "idle")
    s.ready(9, "a")
    s.off(9, "idle")
    s.on(9, "a")
    states = analyse(s)[0]
    assert [(i["state"], i["reason"], i["object"]) for i in states["threads"]["a"]][1] == ("blocked", what, 0xB0)


def test_states_unknown_reason_is_not_guessed(analyse):
    """The work queue blocks without a *_blocking event. An older reason must not stick to it."""
    s = Story()
    s.on(0, "wq")
    s.pend(1, "wq", "semaphore", 0xB0)
    s.on(1, "idle")
    s.ready(2, "wq")
    s.off(2, "idle")
    s.on(2, "wq")
    s.pend(3, "wq")
    s.on(3, "idle")
    s.mark(9, "I:end")
    last = analyse(s)[0]["threads"]["wq"][-1]
    assert (last["state"], last["reason"], last["object"]) == ("blocked", None, None)


def test_states_waiting_that_did_not_block(analyse):
    """The lock was free after all: being preempted later is `ready`, not `blocked`."""
    s = Story()
    s.on(0, "a")
    s.event(1, "mutex_lock_enter", id=1)
    s.event(1, "mutex_lock_exit", id=1)
    s.ready(4, "b")
    s.off(4, "a")
    s.on(4, "b")
    s.mark(6, "I:end")
    assert times(analyse(s)[0], "a") == [(0, 4, "running"), (4, 6, "ready")]


def test_states_idle_is_never_ready(analyse):
    s = Story()
    s.on(0, "idle")
    s.ready(3, "a")
    s.off(3, "idle")
    s.on(3, "a")
    s.sleep(5, "a")
    s.on(5, "idle")
    s.mark(9, "I:end")
    assert times(analyse(s)[0], "idle") == [(0, 3, "running"), (3, 5, "idle"), (5, 9, "running")]


def test_states_a_thread_is_its_id(analyse):
    s = Story()
    s.on(0, "worker_thread")
    s.event(1, "thread_name_set", thread_id=s.ids["worker_thread"], name="worker")
    s.ids["worker"] = s.ids["worker_thread"]
    s.sleep(3, "worker")
    s.on(3, "idle")
    s.mark(5, "I:end")
    states = analyse(s)[0]
    assert set(states["threads"]) == {"worker", "idle"}
    assert times(states, "worker") == [(0, 3, "running"), (3, 5, "sleeping")]


def test_states_same_name_twice(analyse):
    s = Story()
    for us, number in ((0, 0x2000), (2, 0x3000)):
        s.event(us, "thread_switched_in", thread_id=number, name="pool")
        s.event(us + 2, "thread_switched_out", thread_id=number, name="pool")
    assert set(analyse(s)[0]["threads"]) == {"pool@0x2000", "pool@0x3000"}


def test_states_an_ended_thread_is_not_ready(analyse):
    s = Story()
    s.on(0, "main")
    s.thread(2, "thread_sched_abort", "main")
    s.off(2, "main")
    s.on(2, "idle")
    s.mark(9, "I:end")
    states, summary, _, _ = analyse(s)
    assert times(states, "main") == [(0, 2, "running"), (2, 9, "ended")]
    assert summary["threads"]["main"]["ready_ns"] == 0


def test_states_interrupts_nest(analyse):
    s = Story()
    s.on(0, "a")
    s.event(2, "isr_enter")
    s.event(3, "isr_enter")
    s.event(4, "isr_exit")
    s.event(6, "isr_exit")
    s.mark(10, "I:end")
    states, summary, _, _ = analyse(s)
    assert states["isr"] == [[2000, 6000]]
    assert times(states, "a") == [(0, 10, "running")]
    assert summary["isr_ns"] == 4000 and summary["threads"]["a"]["running_ns"] == 6000


def test_states_spans_belong_to_their_context(analyse):
    s = Story()
    s.on(0, "a")
    outer = s.mark(1, "B:x")
    inner = s.mark(2, "B:x")
    s.event(3, "isr_enter")
    in_isr = s.mark(3, "B:x")
    s.mark(4, "E:x")
    s.event(4, "isr_exit")
    s.ready(5, "b")
    s.off(5, "a")
    s.on(5, "b")
    in_b = s.mark(6, "B:x")
    s.mark(8, "E:x")
    s.sleep(8, "b")
    s.on(8, "a")
    s.mark(9, "E:x")
    s.mark(12, "E:x")
    got = sorted((x["event"], x["context"], x["start"] // 1000, x["end"] // 1000) for x in analyse(s)[0]["spans"])
    assert got == [(outer, "a", 1, 12), (inner, "a", 2, 9), (in_isr, "ISR", 3, 4), (in_b, "b", 6, 8)]


def test_states_nothing_continues_across_a_gap(analyse):
    s = Story()
    s.on(0, "a")
    s.mark(1, "B:x")
    s.event(2, "isr_enter")
    s.gap()
    s.mark(10, "E:x")
    s.on(12, "b")
    s.sleep(15, "b")
    s.on(15, "a")
    s.mark(20, "I:end")
    states, summary, spans, _ = analyse(s)
    assert times(states, "a") == [(0, 2, "running"), (2, 15, "unknown"), (15, 20, "running")]
    assert times(states, "b") == [(0, 12, "unknown"), (12, 15, "running"), (15, 20, "sleeping")]
    assert states["spans"] == [] and spans["x"]["count"] == 0 and spans["x"]["incomplete"] == 2
    assert states["isr"] == [] or states["isr"] == [[2000, 2000]]
    assert summary["gaps"] == 1 and summary["drops"] == 0


def test_states_cover_the_whole_trace_without_holes(analyse):
    from conftest import DATA
    story = Story()
    story.data = bytearray((DATA / "pipeline-v4.5.0.ctf").read_bytes())
    states, summary, _, _ = analyse(story)
    assert summary["events"] == 28635 and len(states["threads"]) >= 9
    for name, intervals in states["threads"].items():
        assert intervals[0]["start"] == min(i[0]["start"] for i in states["threads"].values())
        assert sum(i["end"] - i["start"] for i in intervals) == summary["duration_ns"], name
        for a, b in zip(intervals, intervals[1:]):
            assert a["start"] < a["end"] == b["start"], f"{name}: {a} {b}"
    running = sorted((i["start"], i["end"]) for v in states["threads"].values() for i in v if i["state"] == "running")
    assert all(a[1] <= b[0] for a, b in zip(running, running[1:])), "two threads run at once on one core"


# ---------------------------------------------------------------- statistics (task C4)

def test_summary(analyse):
    summary = analyse(inversion())[1]
    assert summary["duration_ns"] == 100_000 and summary["gaps"] == 0
    low = summary["threads"]["low"]
    assert (low["running_ns"], low["ready_ns"], low["blocked_ns"]) == (30_000, 70_000, 0)
    assert summary["threads"]["mid"]["cpu_percent"] == pytest.approx(40)
    assert summary["threads"]["high"]["blocked_ns"] == 60_000


def test_drops_are_summed(analyse):
    s = Story()
    s.on(0, "a")
    s.gap(5)
    s.mark(1, "I:x")
    s.gap(7)
    s.gap()
    s.mark(2, "I:x")
    summary = analyse(s)[1]
    assert (summary["gaps"], summary["drops"]) == (3, 12)


def test_span_statistics_use_nearest_rank(analyse):
    s, starts, now = Story(), {}, 0
    s.on(0, "a")
    for length in [*range(1, 100), 500]:
        starts[length] = s.mark(now, "B:job")
        s.mark(now + length, "E:job")
        now += length + 1
    s.mark(now, "B:job")
    job = analyse(s)[2]["job"]
    assert (job["count"], job["incomplete"]) == (100, 1)
    assert [job[k] for k in ("min_ns", "p50_ns", "p99_ns", "max_ns")] == [1000, 50_000, 99_000, 500_000]
    assert job["worst"] == [starts[n] for n in (500, 99, 98, 97, 96)]


def test_blocked_says_who_ran_and_who_held_it(analyse):
    story = inversion()
    blocked = analyse(story, "high")[3]
    assert blocked["thread"] == "high" and len(blocked["reasons"]) == 1
    why = blocked["reasons"][0]
    assert (why["reason"], why["object"], why["count"], why["total_ns"], why["max_ns"]) == ("mutex", 0xA0, 1, 60_000, 60_000)
    assert why["ran"] == [["mid", 40_000], ["low", 20_000]]
    assert why["holder"] == "low" and why["max_event"] == story.blocked_at


def test_a_semaphore_has_no_holder(analyse):
    s = Story()
    s.on(0, "a")
    s.pend(5, "a", "semaphore", 0xB0)
    s.on(5, "b")
    s.ready(9, "a")
    s.off(9, "b")
    s.on(9, "a")
    why = analyse(s, "a")[3]["reasons"][0]
    assert why["holder"] is None and why["ran"] == [["b", 4000]]


def test_blocked_of_an_unknown_thread(analyse):
    assert analyse(inversion(), "nobody")[3] is None


def test_diff(probe, tmp_path):
    def one(name, length):
        s = Story()
        s.on(0, "a")
        s.mark(10, "B:job")
        s.mark(10 + length, "E:job")
        s.mark(100, "I:end")
        return s.save(tmp_path / name)
    (metadata, before, _), (_, after, _) = one("a.ctf", 20), one("b.ctf", 30)
    changes = {c["name"]: (c["before"], c["after"]) for c in probe("diff", metadata, before, after)[0]}
    assert changes == {f"span.job.{k}": (20_000, 30_000) for k in ("min", "p50", "p99", "max")}
    assert probe("diff", metadata, before, before)[0] == []
