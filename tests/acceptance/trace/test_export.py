"""Criterion 17, the file: what a report holds of a trace (docs/trace-viewer.md, section Trace in the exported report)."""
import base64
import html
import http.client
import json
import os
import re
import struct
import subprocess
import sys
import zlib

import pytest

from conftest import DATA, ROOT
from ctf import Ctf
from live import Device, EmbedLog, paced, wait
from story import NUMBER, inversion
from test_live import EVENTS, Terminal
from test_window import busy

METADATA = DATA / "metadata-v4.5.0"
WASM = ROOT / "crates/embed-log-trace-wasm/dist/trace.wasm"


@pytest.fixture
def terminal():
    t = Terminal()
    yield t
    t.close()


class Report:
    """Reads the tags back, as a browser would."""

    def __init__(self, path):
        self.text = path.read_text()
        self.tags = [({k: html.unescape(v) for k, v in re.findall(r'([\w-]+)="([^"]*)"', head)}, body, at.start())
                     for at in re.finditer(r"<script\b([^>]*)>(.*?)</script>", self.text, re.S | re.I) for head, body in [at.groups()]]
        self.wasm = [body for a, body, _ in self.tags if a.get("id") == "trace-wasm"]
        self.traces = {a["data-trace"]: json.loads(body) for a, body, _ in self.tags if "data-trace" in a}

    def parts(self, source):
        return [body for a, body, _ in self.tags if a.get("data-trace-part") == source]

    def events(self, source):
        parts = self.parts(source)
        assert parts and all(0 < len(p) <= 4_000_000 for p in parts)
        unzip = zlib.decompressobj(31)
        data = unzip.decompress(b"".join(base64.b64decode(p, validate=True) for p in parts)) + unzip.flush()
        assert unzip.eof and not unzip.unused_data, "one gzip stream, complete"
        return data

    def lines(self, pane):
        body, = [body for a, body, _ in self.tags if a.get("data-pane") == pane]
        return {text: meta or {} for _, text, _, meta in json.loads(body)}


def make_session(cli, tmp_path, story, source="dut"):
    metadata, path, _ = story.save(tmp_path / f"{source}.ctf")
    out = json.loads(cli("import", path, "--metadata", metadata, "--dir", tmp_path / "logs", "--json"))
    folder = tmp_path / "logs" / out["session_id"]
    gaps = [{"offset": o, "reason": "device" if n else "link", "events": n or None} for o, n in story.gaps]
    info = {"version": 1, "gaps": gaps, "clocks": [{"offset": 0, "boot_id": 1, "trace_ns": 0, "uptime_ticks": 0, "ticks_per_sec": 10_000}],
            "host": [{"trace_ns": 0, "host_ms": 1766400000000.25}, {"trace_ns": 50_000, "host_ms": 1766400000000.5}]}
    (folder / f"{source}.trace.json").write_text(json.dumps(info))
    (folder / "combined.jsonl").write_text(json.dumps({
        "sequence": 1, "source_id": source, "message": "hello </script> report", "timestamp": "10:00:00", "type": "rx",
        "trace": {"source": source, "time_ns": 42_000}}) + "\n")
    manifest = json.loads((folder / "manifest.json").read_text())
    manifest["tabs"] = [{"label": "Device", "panes": [source]}]
    (folder / "manifest.json").write_text(json.dumps(manifest))
    return folder, info


def add_trace(folder, story, source):
    """A second trace in the same session."""
    (folder / f"{source}.ctf").write_bytes(story.data)
    (folder / f"{source}.metadata").write_bytes(METADATA.read_bytes())
    (folder / f"{source}.trace.json").write_text('{"version": 1, "gaps": [], "clocks": []}')
    manifest = json.loads((folder / "manifest.json").read_text())
    manifest["traces"].append({"source": source, "ctf": f"{source}.ctf", "metadata": f"{source}.metadata", "info": f"{source}.trace.json"})
    (folder / "manifest.json").write_text(json.dumps(manifest))


def export(cli, folder, *args):
    out = folder.parent.parent / "report.html"
    cli.any("sessions", "export", folder.name, "--dir", folder.parent, "--output", out, *args)
    return Report(out)


def test_everything_the_viewer_needs(cli, tmp_path):
    story = busy()
    folder, info = make_session(cli, tmp_path, story)
    text = METADATA.read_text() + "\n/* </script><!-- \u0142 & -->*/\n"
    (folder / "dut.metadata").write_text(text)
    report = export(cli, folder)
    assert [base64.b64decode(w, validate=True) for w in report.wasm] == [WASM.read_bytes()]
    assert report.traces == {"dut": {"source": "dut", "metadata": text, "ticks_per_sec": 10_000, "gaps": info["gaps"], "host": info["host"],
                                     "events": story.count, "total_events": story.count, "complete": True}}
    assert report.events("dut") == bytes(story.data)


def test_the_tags_come_before_the_program(cli, tmp_path):
    report = export(cli, make_session(cli, tmp_path, inversion())[0])
    last = max(at for a, _, at in report.tags if a.get("id") == "trace-wasm" or "data-trace" in a or "data-trace-part" in a)
    first_code = min(at for a, body, at in report.tags if "function" in body and not a)
    assert last < first_code


def test_a_line_knows_its_moment(cli, tmp_path):
    report = export(cli, make_session(cli, tmp_path, inversion())[0])
    meta = report.lines("dut")["hello </script> report"]
    assert (meta["traceSource"], meta["traceNs"]) == ("dut", 42_000)


def test_the_report_answers_like_the_library(cli, tmp_path, viewer):
    """The embedded program with the embedded data, in Node."""
    story = busy()
    report = export(cli, make_session(cli, tmp_path, story)[0])
    wasm = tmp_path / "out.wasm"
    wasm.write_bytes(base64.b64decode(report.wasm[0]))
    trace = report.traces["dut"]
    end = max(int.from_bytes(e[:8], "little") for e in Ctf(trace["metadata"]).split(bytes(story.data))) + 1
    questions = [{"get": "lanes"}, {"get": "window", "from": 0, "to": end, "px": 800}, {"get": "link", "time": 1000}]
    job = {"metadata": trace["metadata"], "ticks": trace["ticks_per_sec"], "clocks": [[p["trace_ns"], p["host_ms"]] for p in trace["host"]],
           "pushes": [{"bytes": base64.b64encode(report.events("dut")).decode(), "gaps": trace["gaps"]}],
           "questions": [json.dumps(q) for q in questions]}
    done = subprocess.run(["node", ROOT / "tests/acceptance/trace/wasm.mjs", wasm], input=json.dumps(job), capture_output=True, text=True,
                          timeout=60, check=True)
    native = viewer(story.save(tmp_path / "n.ctf"), ticks=10_000, clocks=[(p["trace_ns"], p["host_ms"]) for p in trace["host"]])
    assert [json.loads(a) for a in json.loads(done.stdout)["answers"]] == native.ask(questions)


def test_a_session_without_a_trace_has_nothing_of_it(cli, tmp_path):
    folder, _ = make_session(cli, tmp_path, inversion())
    manifest = json.loads((folder / "manifest.json").read_text())
    del manifest["traces"]
    (folder / "manifest.json").write_text(json.dumps(manifest))
    report = export(cli, folder)
    assert not report.wasm and not report.traces and "hello" in "".join(report.lines("dut"))
    assert not [a for a, _, _ in report.tags if "data-trace-part" in a]


@pytest.mark.parametrize("limit", [0.02, 0.06])
def test_the_limit_keeps_the_newest_events(cli, tmp_path, limit):
    story = busy()
    folder, info = make_session(cli, tmp_path, story)
    report = export(cli, folder, "--max-trace-mb", limit)
    trace, kept, whole = report.traces["dut"], report.events("dut"), bytes(story.data)
    size = sum(map(len, report.parts("dut")))
    assert limit * 500_000 <= size <= limit * 1_000_000
    assert trace["complete"] is False and whole.endswith(kept) and 0 < len(kept) < len(whole)
    events = Ctf(METADATA.read_text()).split(whole)
    assert trace["total_events"] == len(events)
    assert kept == b"".join(events[-trace["events"]:]), "cut between two events"
    cut = len(whole) - len(kept)
    assert trace["gaps"] == [{**g, "offset": g["offset"] - cut} for g in info["gaps"] if g["offset"] >= cut]
    assert trace["host"] == info["host"] and trace["ticks_per_sec"] == 10_000


def test_several_traces_share_the_limit(cli, tmp_path):
    story, small = busy(), inversion()
    folder, _ = make_session(cli, tmp_path, story)
    add_trace(folder, busy(), "dut@2")
    add_trace(folder, small, "other")
    whole = export(cli, folder)
    assert set(whole.traces) == {"dut", "dut@2", "other"} and all(t["complete"] for t in whole.traces.values()) and len(whole.wasm) == 1
    assert whole.events("other") == bytes(small.data)
    cut = export(cli, folder, "--max-trace-mb", "0.08")
    assert sum(len(p) for s in cut.traces for p in cut.parts(s)) <= 80_000
    assert all(t["events"] > 0 for t in cut.traces.values()) and not cut.traces["dut"]["complete"]


def test_the_rest_of_an_unfinished_event_is_left_out(cli, tmp_path):
    story = inversion()
    folder, _ = make_session(cli, tmp_path, story)
    with (folder / "dut.ctf").open("ab") as f:
        f.write(bytes(story.data[:17]))
    report = export(cli, folder)
    assert report.events("dut") == bytes(story.data)
    assert (report.traces["dut"]["complete"], report.traces["dut"]["events"], report.traces["dut"]["total_events"]) == (True, story.count, story.count)


@pytest.mark.parametrize("damage", ["ctf missing", "metadata broken", "info broken"])
def test_an_unreadable_trace_does_not_cost_the_logs(cli, tmp_path, damage):
    folder, _ = make_session(cli, tmp_path, inversion())
    add_trace(folder, inversion(), "good")
    if damage == "ctf missing":
        (folder / "dut.ctf").unlink()
    else:
        (folder / ("dut.metadata" if "metadata" in damage else "dut.trace.json")).write_text("{ nonsense")
    report = export(cli, folder)
    assert set(report.traces["dut"]) == {"source", "error"} and report.traces["dut"]["error"] and not report.parts("dut")
    assert report.events("good") == bytes(inversion().data)
    assert "hello </script> report" in report.lines("dut")


def test_an_empty_trace(cli, tmp_path):
    folder, _ = make_session(cli, tmp_path, inversion())
    (folder / "dut.ctf").write_bytes(b"")
    (folder / "dut.trace.json").write_text('{"version": 1, "gaps": [], "clocks": []}')
    trace = export(cli, folder).traces["dut"]
    assert (trace["events"], trace["complete"], trace["ticks_per_sec"], trace["host"]) == (0, True, None, [])


def test_the_daemon_writes_the_same_report(cli, tmp_path, terminal):
    device = Device()
    with EmbedLog(cli, tmp_path, terminal.source) as log:
        paced(terminal.write, [device.start(), *device.trace(EVENTS[:800]), device.text(b"from the device\n"), device.info()])
        size = len(b"".join(EVENTS[:800]))
        log.wait_for(size)
        wait(lambda: "from the device" in log.sessions[0].lines, 5, "the line")
        wait(lambda: len(log.sessions[0].traces["dut"].info["clocks"]) == 2, 3, "both INFO frames on disk")
        connection = http.client.HTTPConnection("127.0.0.1", log.port, timeout=30)
        connection.request("POST", "/api/session/export", body="{}", headers={"Content-Type": "application/json"})
        answer = connection.getresponse()
        assert answer.status == 200, answer.read()
        answer.read()
        report = Report(log.sessions[0].folder / "session.html")
        assert report.events("dut") == b"".join(EVENTS[:800])
        assert report.traces["dut"]["ticks_per_sec"] == 10_000 and report.traces["dut"]["host"]
        assert report.lines("dut")["from the device"]["traceNs"] == device.ns


def test_a_large_trace_is_not_held_in_memory(cli, tmp_path):
    """160 MB of events that shrink well: the export needs a fraction of that."""
    folder, _ = make_session(cli, tmp_path, inversion())
    count, tail = 4_000_000, struct.pack("<H20sII", NUMBER["named_event"], b"I:same", 0, 0)
    with (folder / "dut.ctf").open("wb") as f:
        for start in range(0, count, 100_000):
            f.write(b"".join(n.to_bytes(8, "little") + tail for n in range(start * 1000, (start + 100_000) * 1000, 1000)))
    out = tmp_path / "report.html"
    child = subprocess.Popen([*cli.command, "sessions", "export", folder.name, "--dir", folder.parent, "--output", out],
                             stdout=subprocess.DEVNULL, cwd=cli.home)
    _, status, usage = os.wait4(child.pid, 0)
    child.returncode = os.waitstatus_to_exitcode(status)
    assert child.returncode == 0
    report = Report(out)
    assert report.traces["dut"]["complete"] and report.traces["dut"]["events"] == count
    embedded = sum(map(len, report.parts("dut"))) / 1e6
    peak = usage.ru_maxrss / (1e6 if sys.platform == "darwin" else 1e3)
    assert peak < 60 + 2.5 * embedded, f"{peak:.0f} MB for {embedded:.0f} MB in the report"
