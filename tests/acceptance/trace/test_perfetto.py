"""The Perfetto export loses nothing (task A8)."""
import json

import pytest

from story import Story, inversion


@pytest.fixture
def imported(cli, tmp_path):
    """A function: story -> the arguments that open it as a session."""
    def run(story, source="dut"):
        metadata, path, _ = story.save(tmp_path / f"{source}.ctf")
        out = json.loads(cli("import", path, "--metadata", metadata, "--dir", tmp_path / "logs", "--json"))
        return out["session_id"], "--dir", tmp_path / "logs"
    return run


def test_export_for_perfetto_keeps_every_slice(cli, imported, tmp_path):
    """Slices of one track must nest: Perfetto drops one that only partly overlaps another."""
    story = Story()
    story.mark(1, "B:early")  # before the first switch nobody knows which thread runs
    story.mark(5, "E:early")
    for n, s in enumerate((inversion(), story)):
        if s is story:
            s.event(6, "isr_enter")
            s.event(8, "isr_exit")
            s.on(10, "low")
            s.off(20, "low")
            s.on(20, "idle")
        cli("export", *imported(s, f"dut{n}"), "--perfetto", tmp_path / "out.json", "--json")
        events = json.loads((tmp_path / "out.json").read_text())["traceEvents"]
        slices = [e for e in events if e["ph"] == "X"]
        for a in slices:
            for b in slices:
                if (a["pid"], a["tid"]) == (b["pid"], b["tid"]):
                    assert not a["ts"] < b["ts"] < a["ts"] + a["dur"] < b["ts"] + b["dur"], f"{a} and {b} partly overlap"
    early = next(e for e in slices if "early" in e["name"])
    isr = next(e for e in slices if (e["ts"], e["dur"]) == (6, 2))
    assert early["tid"] != isr["tid"], "a span of an unknown thread is shown as an interrupt"
