"""Defects found by reviewing the finished HTTP API (task R2)."""
import json

from story import inversion
from test_api import add_session, server  # noqa: F401
from web import get, trace_path


def test_a_capture_that_was_killed_in_the_middle_of_an_event(cli, server, viewer):  # noqa: F811
    session, files = add_session(cli, server, inversion())
    whole = viewer(files)("lanes")
    stored = next((server.logs / session).glob("*.ctf"))
    for extra in (b"\x01", stored.read_bytes()[:13]):
        cut, _ = add_session(cli, server, inversion())
        file = server.logs / cut / stored.name
        file.write_bytes(file.read_bytes() + extra)
        status, lanes = get(server.port, trace_path(cut, "dut", "lanes"))
        assert status == 200 and lanes["events"] == whole["events"] and lanes["end"] == whole["end"], lanes
        status, listed = get(server.port, trace_path(cut))
        assert status == 200 and [t["events"] for t in listed["traces"]] == [whole["events"]], listed


def test_a_broken_trace_does_not_hide_the_others(cli, server):  # noqa: F811
    session, _ = add_session(cli, server, inversion())
    folder = server.logs / session
    manifest = json.loads((folder / "manifest.json").read_text())
    [good] = manifest["traces"]
    bad = json.loads(json.dumps(good).replace('"dut', '"bad'))
    for name in {v for v in good.values() if isinstance(v, str) and (folder / v).is_file()}:
        (folder / name.replace("dut", "bad")).write_bytes((folder / name).read_bytes())
    for metadata in folder.glob("bad*metadata*"):
        metadata.write_text("not a description of events")
    manifest["traces"] = [bad, good]
    (folder / "manifest.json").write_text(json.dumps(manifest))
    status, listed = get(server.port, trace_path(session))
    assert status == 200, listed
    broken, healthy = listed["traces"]
    assert broken["source"] == "bad" and broken["error"] and broken["events"] == 0 and broken["live"] is False
    assert healthy["source"] == "dut" and healthy["events"] > 0 and "error" not in healthy
    status, answer = get(server.port, trace_path(session, "bad", "lanes"))
    assert status == 400 and answer["error"]
