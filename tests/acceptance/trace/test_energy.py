"""`trace energy`: charge and energy of spans, from a current recorded beside the trace (docs/trace-cli.md)."""
import json
import struct

import pytest

from story import Story

HOST = 1_766_400_000_000    # host time of trace time 0, ms
LEAD = 500_000_000          # the current was recorded from half a second before that, ns


@pytest.fixture
def session(cli, tmp_path):
    """work: 200 ms at 10 mA and 100 ms at 20 mA, all at 3 V. late: after the end of the recording."""
    story = Story()
    story.on(0, "main")
    for at, mark in [(1_000_000, "B:work"), (1_200_000, "E:work"), (2_000_000, "B:work"), (2_100_000, "E:work"),
                     (4_000_000, "B:late"), (4_100_000, "E:late")]:
        story.mark(at, mark)
    metadata, path, _ = story.save(tmp_path / "dut.ctf")
    out = json.loads(cli("import", path, "--metadata", metadata, "--dir", tmp_path / "logs", "--json"))
    folder = tmp_path / "logs" / out["session_id"]
    manifest = json.loads((folder / "manifest.json").read_text())
    info = folder / manifest["traces"][0]["info"]
    pairs = [{"trace_ns": n * 500_000_000, "host_ms": HOST + n * 500} for n in range(9)]
    info.write_text(json.dumps({**json.loads(info.read_text()), "host": pairs}))
    # 3 s in steps of 1 ms: average, minimum and maximum.
    amps = [0.02 if ms >= 2000 else 0.01 for ms in range(3000)]
    (folder / "power.samples").write_bytes(b"".join(struct.pack("<3f", a, a, a) for a in amps))
    (folder / "power.levels").write_bytes(b"")
    (folder / "power.samples.json").write_text(json.dumps({
        "version": 1, "source": "power", "interval_ns": 1_000_000, "intervals": 3000,
        "channels": [{"id": "current", "kind": "analog", "rate": 1000, "unit": "A"}],
        "clock": [[t * 1_000_000_000, HOST - LEAD / 1e6 + t * 1000] for t in range(4)], "gaps": [], "settling": [],
        "settings": [{"at": 0, "voltage_mv": 3000, "output": True, "confirmed": True, "requested_by": "config"}]}))
    manifest["recordings"] = [{"source": "power", "files": ["power.samples", "power.levels", "power.samples.json"], "captures": []}]
    (folder / "manifest.json").write_text(json.dumps(manifest))
    return out["session_id"], "--dir", tmp_path / "logs"


def test_energy_of_each_span(cli, session):
    out = json.loads(cli("energy", *session, "--json"))
    work, late = out["spans"]["work"], out["spans"]["late"]
    assert (out["trace"], out["power"], work["count"], work["duration_ns"]) == ("dut", "power", 2, 300_000_000)
    assert work["energy_j"] == pytest.approx(3 * (0.2 * 0.01 + 0.1 * 0.02), rel=0.02)
    assert work["avg"] == pytest.approx(0.004 / 0.3, rel=0.02) and not work["partial"]
    assert late["energy_j"] is None and late["partial"], "nothing was recorded then, which is not 0 J"
    text = cli("energy", *session)
    assert "work: count=2" in text and "mJ" in text and "unavailable" in text


def test_every_run_of_one_span_and_a_range(cli, session):
    runs = json.loads(cli("energy", *session, "--name", "work", "--json"))["runs"]
    assert [run["energy_j"] for run in runs] == pytest.approx([0.006, 0.006], rel=0.03)
    out = json.loads(cli("energy", *session, "--from", "1s", "--to", "1.2s", "--json"))["range"]
    assert out["energy_j"] == pytest.approx(0.006, rel=0.03) and out["duration_ns"] == 200_000_000
    failure = json.loads(cli("energy", *session, "--name", "wrok", "--json", code=1))
    assert "work" in failure["error"]["message"], "names the spans there are"


def test_a_session_without_a_current_says_so(cli, session, tmp_path):
    manifest = tmp_path / "logs" / session[0] / "manifest.json"
    content = json.loads(manifest.read_text())
    del content["recordings"]
    manifest.write_text(json.dumps(content))
    assert "no recorded current" in json.loads(cli("energy", *session, "--json", code=1))["error"]["message"]


def test_stats_without_a_range_cover_the_recording(cli, session):
    out = json.loads(cli.any("instrument", "stats", *session, "--json"))
    assert (out["source"], out["from"], out["to"]) == ("power", 0, 3_000_000_000)
    assert out["energy_j"] == pytest.approx(3 * (2 * 0.01 + 1 * 0.02), rel=0.001)
