"""Criterion 5: every command works on a session and on a file, is bounded, and has valid --json (docs/trace-cli.md)."""
import json
import shutil

import pytest

from conftest import DATA
from story import Story, inversion

CAPTURE, METADATA = DATA / "pipeline-v4.5.0.ctf", DATA / "metadata-v4.5.0"


@pytest.fixture
def imported(cli, tmp_path):
    """A function: story -> the arguments that open it as a session."""
    def run(story, source="dut"):
        metadata, path, _ = story.save(tmp_path / f"{source}.ctf")
        out = json.loads(cli("import", path, "--metadata", metadata, "--dir", tmp_path / "logs", "--json"))
        return out["session_id"], "--dir", tmp_path / "logs"
    return run


def with_gap():
    story = inversion()
    story.gap(3)
    story.mark(200, "I:end")
    return story


def write_gaps(story, path):
    gaps = [{"offset": o, "reason": "device" if n else "link", "events": n or None} for o, n in story.gaps]
    path.write_text(json.dumps({"version": 1, "gaps": gaps, "clocks": []}))


def test_import_makes_a_session(cli, tmp_path):
    out = json.loads(cli("import", CAPTURE, "--metadata", METADATA, "--source", "dut", "--dir", tmp_path, "--json"))
    folder = tmp_path / out["session_id"]
    assert out["source"] == "dut" and folder.samefile(out["session_dir"])
    trace, = json.loads((folder / "manifest.json").read_text())["traces"]
    assert trace["source"] == "dut"
    assert (folder / trace["ctf"]).read_bytes() == CAPTURE.read_bytes()
    assert (folder / trace["metadata"]).read_bytes() == METADATA.read_bytes()
    assert json.loads((folder / trace["info"]).read_text()) == {"version": 1, "gaps": [], "clocks": []}
    listed = json.loads(cli.any("sessions", "info", out["session_id"], "--dir", tmp_path, "--json"))
    assert out["session_id"] in json.dumps(listed)


def test_import_takes_the_source_from_the_file_name(cli, tmp_path):
    out = json.loads(cli("import", CAPTURE, "--metadata", METADATA, "--dir", tmp_path, "--json"))
    assert out["source"] == "pipeline-v4.5.0"


def test_import_refuses_a_file_that_is_no_trace(cli, tmp_path):
    bad = tmp_path / "bad.ctf"
    bad.write_bytes(b"\xff" * 100)
    failure = json.loads(cli("import", bad, "--metadata", METADATA, "--dir", tmp_path / "logs", "--json", code=1))
    assert failure["ok"] is False and failure["error"]["message"]
    assert not list((tmp_path / "logs").glob("*/manifest.json")), "a failed import left a session"


def test_summary_is_the_same_for_a_session_a_folder_and_a_file(cli, imported, tmp_path):
    session = imported(inversion())
    by_id = json.loads(cli("summary", *session, "--json"))
    by_folder = json.loads(cli("summary", tmp_path / "logs" / session[0], "--json"))
    by_file = json.loads(cli("summary", tmp_path / "dut.ctf", "--metadata", METADATA, "--json"))
    assert by_id == by_folder == by_file
    assert by_id["duration_ns"] == 100_000 and by_id["threads"]["high"]["blocked_ns"] == 60_000


def test_summary_finds_the_files_beside_a_trace(cli, tmp_path):
    story = with_gap()
    story.save(tmp_path / "dut.ctf")
    shutil.copy(METADATA, tmp_path / "dut.metadata")
    write_gaps(story, tmp_path / "dut.trace.json")
    out = json.loads(cli("summary", tmp_path / "dut.ctf", "--json"))
    assert (out["gaps"], out["drops"]) == (1, 3)
    assert "gap" in cli("summary", tmp_path / "dut.ctf").lower()


def test_summary_without_metadata_says_what_is_missing(cli, tmp_path):
    inversion().save(tmp_path / "dut.ctf")
    failure = json.loads(cli("summary", tmp_path / "dut.ctf", "--json", code=1))
    assert "metadata" in failure["error"]["message"]


def test_summary_as_text(cli):
    text = cli("summary", CAPTURE, "--metadata", METADATA)
    assert "aggregator" in text and "28635" in text.replace(",", "").replace("_", "")
    assert len(text.splitlines()) <= 100


def test_every_text_output_is_bounded(cli, tmp_path):
    story, now = Story(), 0
    for n in range(300):
        story.on(now, f"t{n}")
        story.mark(now + 1, f"B:s{n}")
        story.mark(now + 2, f"E:s{n}")
        story.pend(now + 3, f"t{n}", "semaphore", n)
        now += 4
    metadata, path, _ = story.save(tmp_path / "many.ctf")
    empty = Story()
    empty.on(0, "idle")
    empty.save(tmp_path / "empty.ctf")
    use = ("--metadata", metadata)
    for args in (["summary", path], ["spans", path], ["events", path, "--limit", 5000], ["blocked", path, "--thread", "t0"],
                 ["around", path, "--event", 500, "--before", 400, "--after", 400], ["diff", tmp_path / "empty.ctf", path]):
        lines = cli(*args, *use).splitlines()
        assert 1 <= len(lines) <= 100, args[0]


def test_spans(cli, imported):
    session = imported(inversion())
    spans = json.loads(cli("spans", *session, "--json"))
    assert list(spans) == ["frame"] and spans["frame"]["max_ns"] == 80_000 and spans["frame"]["count"] == 1
    assert json.loads(cli("spans", *session, "--name", "frame", "--json")) == spans
    assert "frame" in cli("spans", *session)


def test_blocked(cli, imported):
    session = imported(inversion())
    out = json.loads(cli("blocked", *session, "--thread", "high", "--json"))
    assert out["reasons"][0]["holder"] == "low" and out["reasons"][0]["ran"][0] == ["mid", 40_000]
    text = cli("blocked", *session, "--thread", "high")
    assert all(word in text for word in ("mutex", "mid", "low"))
    failure = json.loads(cli("blocked", *session, "--thread", "hihg", "--json", code=1))
    assert "high" in failure["error"]["message"] + json.dumps(failure["error"]["details"])


def test_events(cli, imported):
    story = inversion()
    session = imported(story)
    out = json.loads(cli("events", *session, "--json", "--limit", 5))
    assert out["total"] == story.count and [e["event"] for e in out["events"]] == [0, 1, 2, 3, 4]
    assert out["events"][0] == {"event": 0, "time_ns": 0, "name": "thread_switched_in",
                                "fields": {"thread_id": 0x1000, "name": "low"}}
    pend = json.loads(cli("events", *session, "--json", "--name", "thread_sched_pend"))
    assert pend["total"] == 1 and pend["events"][0]["fields"]["name"] == "high"
    assert json.loads(cli("events", *session, "--json", "--from", 3, "--limit", 1))["events"][0]["event"] == 3


def test_around(cli, imported):
    story = inversion()
    session = imported(story)
    at = story.blocked_at
    out = json.loads(cli("around", *session, "--event", at, "--before", 2, "--after", 1, "--json"))
    assert [e["event"] for e in out["events"]] == [at - 2, at - 1, at, at + 1]
    by_time = json.loads(cli("around", *session, "--time", "75us", "--before", 0, "--after", 0, "--json"))["events"]
    assert len(by_time) == 1 and by_time[0]["time_ns"] == 70_000 and by_time[0]["fields"]["name"] == "low"


def test_diff(cli, imported):
    slow = inversion()
    slow.mark(200, "I:end")
    a, b = imported(inversion(), "a"), imported(slow, "b")
    changes = {c["name"]: (c["before"], c["after"]) for c in json.loads(cli("diff", a[0], b[0], *a[1:], "--json"))}
    assert changes["thread.mid.cpu"] == (pytest.approx(40), pytest.approx(20))
    assert "span.frame.max" not in changes
    assert "thread.mid.cpu" in cli("diff", a[0], b[0], *a[1:])


@pytest.mark.parametrize("rules, verdict, code", [
    (["span.frame.max < 1ms"], "pass", 0),
    (["span.frame.max < 1ms", "span.frame.max < 1us"], "fail", 1),
    (["span.frame.max < 1ms", "span.nothing.max < 1us"], "undecided", 2),
    (["span.nothing.max < 1us", "span.frame.max < 1us"], "fail", 1),
])
def test_check(cli, imported, rules, verdict, code):
    args = [x for rule in rules for x in ("--rule", rule)]
    session = imported(inversion())
    out = json.loads(cli("check", *session, *args, "--json", code=code))
    assert out["verdict"] == verdict and [r["rule"] for r in out["rules"]] == rules
    cli("check", *session, *args, code=code)


def test_check_with_a_gap_never_passes(cli, tmp_path):
    story = with_gap()
    story.save(tmp_path / "dut.ctf")
    shutil.copy(METADATA, tmp_path / "dut.metadata")
    write_gaps(story, tmp_path / "dut.trace.json")
    cli("check", tmp_path / "dut.ctf", "--rule", "span.frame.max < 1s", code=2)
    cli("check", tmp_path / "dut.ctf", "--rule", "gaps == 0", code=1)


def test_check_that_cannot_run_is_not_a_failed_rule(cli, imported):
    cli("check", *imported(inversion()), "--rule", "span.frame.max < 5", "--json", code=3)
    cli("check", "no-such-session", "--rule", "gaps == 0", "--json", code=3)


def test_export_for_perfetto(cli, imported, tmp_path):
    cli("export", *imported(inversion()), "--perfetto", tmp_path / "out.json", "--json")
    events = json.loads((tmp_path / "out.json").read_text())["traceEvents"]
    names = {e["args"]["name"] for e in events if e["ph"] == "M" and e["name"] == "thread_name"}
    assert {"low", "mid", "high"} <= names
    assert any(e["ph"] == "X" and e["ts"] == 30 and e["dur"] == 40 for e in events), "mid ran from 30 to 70 us"
    assert any(e["ph"] == "X" and "frame" in e["name"] and (e["ts"], e["dur"]) == (10, 80) for e in events)



def test_schema_and_skill_know_the_commands(cli):
    commands = json.loads(cli.any("schema", "--json"))["commands"]
    assert all(f"trace.{name}" in commands for name in ("import", "summary", "spans", "blocked", "events", "around", "diff",
                                                        "check", "export"))
    assert "trace summary" in cli.any("skill")
