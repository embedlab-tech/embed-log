"""The trace over HTTP and its live progress (docs/trace-viewer.md, section HTTP). The native library gives the expected answers."""
import json
import shutil
import threading
import time

import pytest


from conftest import DATA
from live import Device, EmbedLog, paced, wait
from story import inversion
from test_live import EVENTS, PARSER, Terminal
from test_window import busy
from web import Socket, get, trace_path

METADATA = DATA / "metadata-v4.5.0"
WHOLE = b"".join(EVENTS)


@pytest.fixture
def terminal():
    t = Terminal()
    yield t
    t.close()


@pytest.fixture
def server(cli, tmp_path):
    """A running program without any trace of its own."""
    (tmp_path / "in").touch()
    with EmbedLog(cli, tmp_path, {"type": "file", "path": str(tmp_path / "in")}) as log:
        yield log


def add_session(cli, log, story):
    """Import a story as an old session beside the running one. Returns its id and the files for the native library."""
    files = story.save(log.folder / "dut.ctf")
    out = json.loads(cli("import", files[1], "--metadata", METADATA, "--dir", log.logs, "--json"))
    if story.gaps:
        gaps = [{"offset": o, "reason": "device" if n else "link", "events": n or None} for o, n in story.gaps]
        (log.logs / out["session_id"] / "dut.trace.json").write_text(json.dumps({"version": 1, "gaps": gaps, "clocks": []}))
    return out["session_id"], files


def ask(log, session, source, question):
    """The same question as JSON, sent as a URL."""
    fields = dict(question)
    return get(log.port, trace_path(session, source, fields.pop("get"), **fields))


def same(a, b):
    """Equal, but for the last digits of a fraction."""
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(same(a[k], b[k]) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(map(same, a, b))
    return a == pytest.approx(b, rel=1e-12) if isinstance(a, float) and isinstance(b, float) else a == b


def questions(lanes):
    a, b = lanes["start"], lanes["end"] + 1
    mid = (a + b) // 2
    return [{"get": "lanes"}, {"get": "window", "from": a, "to": b, "px": 1600}, {"get": "window", "from": mid, "to": mid + (b - a) // 50 + 1, "px": 300},
            {"get": "stats", "from": a, "to": b - 1}, {"get": "stats", "from": a, "to": mid + 1},
            {"get": "search", "text": "e"}, {"get": "search", "text": "e", "after": mid, "limit": 3}, {"get": "search", "text": "no such & text=1"},
            *({"get": "details", "thread": t["name"], "at": mid} for t in lanes["threads"])]


@pytest.mark.parametrize("make", [inversion, busy])
def test_an_old_session_answers_like_the_library(cli, server, viewer, make):
    session, files = add_session(cli, server, make())
    native = viewer(files)
    wanted = questions(native("lanes"))
    for question, expected in zip(wanted, native.ask(wanted)):
        status, answer = ask(server, session, "dut", question)
        assert same(answer, expected), question
        assert status == (400 if "error" in expected else 200), question


@pytest.mark.parametrize("question, word", [
    ({"get": "window", "from": 5, "to": 5, "px": 100}, ""),
    ({"get": "window", "from": 0, "to": 100, "px": 15}, ""),
    ({"get": "window", "from": 0, "to": 100, "px": 1_000_000_000}, ""),
    ({"get": "window", "from": 0, "to": 100}, ""),
    ({"get": "window", "from": -1, "to": 100, "px": 100}, ""),
    ({"get": "window", "from": "x", "to": 100, "px": 100}, ""),
    ({"get": "window", "from": 0, "to": 10**30, "px": 100}, ""),
    ({"get": "details", "thread": "nobody", "at": 0}, ""),
    ({"get": "nonsense"}, ""),
    ({"get": "link", "time": 5}, "clock"),
])
def test_a_question_without_an_answer(cli, server, question, word):
    session, _ = add_session(cli, server, inversion())
    status, answer = ask(server, session, "dut", question)
    assert status == 400 and word in answer["error"]
    assert ask(server, session, "dut", {"get": "lanes"})[0] == 200, "the next question still works"


def test_unknown_names(cli, server, tmp_path):
    session, _ = add_session(cli, server, inversion())
    shutil.copytree(server.logs / session, tmp_path / "secret")  # a real session, but not below the logs folder
    for path in (trace_path("no-such-session"), trace_path("no-such-session", "dut", "lanes"), trace_path(session, "other", "lanes"),
                 trace_path("current", "dut", "lanes"), trace_path("../secret"), trace_path("../secret", "dut", "lanes"),
                 trace_path(session, "../dut", "lanes")):
        status, answer = get(server.port, path)
        assert status == 404 and answer["error"], path


def test_the_list_of_traces(cli, server):
    running, = server.sessions
    session, _ = add_session(cli, server, busy())
    assert get(server.port, trace_path("current")) == (200, {"session": running.id, "traces": []})
    status, answer = get(server.port, trace_path(session))
    assert status == 200 and answer["session"] == session
    trace, = answer["traces"]
    assert trace == {"source": "dut", "live": False, "events": ask(server, session, "dut", {"get": "lanes"})[1]["events"], "gaps": 3}


def test_a_live_trace_grows_and_equals_the_library(cli, tmp_path, terminal, viewer):
    device = Device()
    parts = [device.start(), *device.trace(EVENTS[:4000])], [device.info(), *device.trace(EVENTS[4000:9000])]
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        for part, count in zip(parts, (4000, 9000)):
            paced(terminal.write, part)
            session = log.sessions[-1]
            path = tmp_path / f"{count}.ctf"
            path.write_bytes(b"".join(EVENTS[:count]))
            native = viewer([METADATA, path, ""], ticks=10_000)
            lanes = native("lanes")
            wait(lambda: ask(log, "current", "dut", {"get": "lanes"})[1] == lanes, 2.5, f"{count} events over HTTP")
            wanted = questions(lanes)
            for question, expected in zip(wanted, native.ask(wanted)):
                assert same(ask(log, "current", "dut", question)[1], expected), question
                assert same(ask(log, session.id, "dut", question)[1], expected), question
        trace, = get(log.port, trace_path("current"))[1]["traces"]
        assert trace == {"source": "dut", "live": True, "events": 9000, "gaps": 0}


def test_gaps_restarts_and_new_sessions(cli, tmp_path, terminal):
    a, b = Device(boot=1), Device(boot=2)
    frames = [a.start(), *a.trace(EVENTS[:80])]
    a.trace(EVENTS[80:88])  # made, never sent
    frames += [*a.trace(EVENTS[88:160]), b.start(), *b.trace(EVENTS[:400])]
    events = lambda source, session="current": ask(log, session, source, {"get": "lanes"})[1].get("events")  # noqa: E731
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, frames)
        wait(lambda: events("dut@2") == 400, 5, "the second boot")
        first = log.sessions[0].id
        assert events("dut") == 152
        assert [(t["source"], t["events"], t["gaps"]) for t in get(log.port, trace_path("current"))[1]["traces"]] == \
            [("dut", 152, 1), ("dut@2", 400, 0)]
        window = ask(log, "current", "dut", {"get": "window", "from": 0, "to": 10**12, "px": 100})[1]
        assert [(g["count"], g["reason"]) for g in window["gaps"]] == [(1, "link")]
        log.new_session("second")
        paced(terminal.write, [b.info(), *b.trace(EVENTS[400:480])])
        name = lambda: [t["source"] for t in get(log.port, trace_path("current"))[1]["traces"]]  # noqa: E731
        wait(lambda: name() and events(name()[-1]) == 80, 5, "the new session")
        assert get(log.port, trace_path("current"))[1]["session"] == log.sessions[-1].id != first
        assert events("dut", first) == 152 and events("dut@2", first) == 400
        assert not any(t["live"] for t in get(log.port, trace_path(first))[1]["traces"])


def test_progress_on_the_websocket(cli, tmp_path, terminal):
    device = Device()
    with EmbedLog(cli, tmp_path, terminal.source) as log, Socket(log.port) as browser:
        paced(terminal.write, [device.start(), *device.trace(EVENTS)])
        wait(lambda: any(m["events"] == len(EVENTS) for _, m in browser.of("trace")), 5, "the last progress message")
        time.sleep(1)
        found = browser.of("trace")
        times, messages = [t for t, _ in found], [m for _, m in found]
        assert all(set(m) == {"type", "session", "source", "end", "events", "gaps"} for m in messages)
        assert {(m["session"], m["source"]) for m in messages} == {(log.sessions[-1].id, "dut")}
        assert all(a["events"] <= b["events"] and a["end"] <= b["end"] for a, b in zip(messages, messages[1:]))
        assert all(a != b for a, b in zip(messages, messages[1:])), "sent although nothing changed"
        assert messages[-1]["end"] == device.ns and messages[-1]["gaps"] == 0
        assert len(messages) >= 5, "progress must arrive during the capture, not only at the end"
        for start in times:
            assert sum(start <= t < start + 1 for t in times) <= 12, "more than about 10 messages in a second"
        paced(terminal.write, [device.info()])
        time.sleep(1)
        assert len(browser.of("trace")) == len(found), "an INFO frame alone is no progress"


def test_slow_browsers_and_many_questions_do_not_disturb_the_capture(cli, tmp_path, terminal):
    """Three clients never read, two ask for windows all the time, and the capture at full speed is still exact."""
    device, stop, slowest = Device(), threading.Event(), [0.0]
    frames = [device.start()]
    for p in range(0, len(EVENTS), 400):
        frames += [*device.trace(EVENTS[p:p + 400]), device.text(b"x" * 300 + b"\n"), device.info()]

    def hammer():
        while not stop.is_set():
            begin = time.monotonic()
            status, _ = ask(log, "current", "dut", {"get": "window", "from": 0, "to": 10**12, "px": 1600})
            slowest[0] = max(slowest[0], time.monotonic() - begin)
            failed.append(status) if status != 200 else None

    failed = []
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        slow = [Socket(log.port, reads=False) for _ in range(3)]
        paced(terminal.write, frames[:200])
        log.wait_for(1)
        time.sleep(1)
        threads = [threading.Thread(target=hammer) for _ in range(2)]
        for t in threads:
            t.start()
        try:
            paced(terminal.write, frames[200:])
            log.wait_for(len(WHOLE), seconds=5)
        finally:
            stop.set()
            for t in threads:
                t.join()
        assert not failed and slowest[0] < 2, (failed[:3], slowest)
        for s in slow:
            s.close()
    trace = log.sessions[0].traces["dut"]
    assert trace.events == WHOLE and trace.gaps == []
