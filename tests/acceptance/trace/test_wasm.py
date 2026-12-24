"""The committed WebAssembly gives the answers of the native library (docs/trace-viewer.md)."""
import base64
import json
import subprocess

import pytest

from conftest import DATA, ROOT
from ctf import Ctf
from story import inversion
from test_window import busy, clocks

WASM = ROOT / "crates/embed-log-trace-wasm/dist/trace.wasm"
METADATA = (DATA / "metadata-v4.5.0").read_text()


def node(**job):
    assert WASM.exists(), "run scripts/trace/build-wasm.sh"
    done = subprocess.run(["node", ROOT / "tests/acceptance/trace/wasm.mjs", WASM], input=json.dumps({"metadata": METADATA, **job}),
                          capture_output=True, text=True, timeout=120)
    assert done.returncode == 0, done.stderr[-800:]
    return json.loads(done.stdout)


def pushes(data, gaps, size):
    """Whole events, `size` at a time, each gap with the bytes after it."""
    out, offset, left = [], 0, [{"offset": o, "reason": "device" if n else "link", "events": n or None} for o, n in gaps]
    events = Ctf(METADATA).split(data)
    for p in range(0, len(events), size):
        part = b"".join(events[p:p + size])
        offset += len(part)
        last = p + size >= len(events)
        now = [g for g in left if last or g["offset"] < offset]
        left = left[len(now):]
        out.append({"bytes": base64.b64encode(part).decode(), "gaps": now})
    return out


def questions(lanes):
    a, b = lanes["start"], lanes["end"] + 1
    mid = (a + b) // 2
    out = [{"get": "lanes"}, {"get": "window", "from": a, "to": b, "px": 1600}, {"get": "window", "from": mid, "to": mid + (b - a) // 50 + 1, "px": 700},
           {"get": "stats", "from": a, "to": b - 1}, {"get": "stats", "from": a, "to": mid + 1}, {"get": "search", "text": "e"},
           {"get": "link", "time": mid}, {"get": "window", "from": 5, "to": 5, "px": 100}, {"get": "details", "thread": "nobody", "at": 0}]
    return out + [{"get": "details", "thread": t["name"], "at": mid} for t in lanes["threads"]]


def test_the_file_is_built_from_these_sources():
    # Another compiler gives other bytes from the same sources, so only the one that made the file can judge it.
    said = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, check=True).stdout
    mine = " ".join(line.split(": ")[1] for key in ("release", "host") for line in said.splitlines() if line.startswith(key + ": "))
    made = (WASM.parent / "built-with").read_text().strip()
    if mine != made:
        pytest.skip(f"trace.wasm was built with {made}, this is {mine}")
    done = subprocess.run([ROOT / "scripts/trace/build-wasm.sh", "--check"], capture_output=True, text=True, cwd=ROOT)
    assert done.returncode == 0, done.stderr[-800:]


def test_it_is_small_and_needs_nothing_from_outside():
    assert WASM.stat().st_size <= 1_000_000
    out = node(questions=[])
    assert out["imports"] == 0
    assert {"memory", *(f"trace_{n}" for n in ("alloc", "free", "open", "push", "ticks_per_sec", "clock", "query", "close"))} <= set(out["exports"])


@pytest.mark.parametrize("name", ["capture", "inversion", "busy"])
def test_every_answer_equals_the_native_one(viewer, tmp_path, name):
    if name == "capture":
        data, gaps = (DATA / "pipeline-v4.5.0.ctf").read_bytes(), []
        files = [DATA / "metadata-v4.5.0", DATA / "pipeline-v4.5.0.ctf", ""]
    else:
        story = {"inversion": inversion, "busy": busy}[name]()
        data, gaps, files = bytes(story.data), story.gaps, story.save(tmp_path / "t.ctf")
    pairs = clocks(40, [0.1] * 5)
    native = viewer(files, ticks=10_000, clocks=pairs)
    wanted = questions(native("lanes"))
    expected = native.ask(wanted)
    assert "error" not in expected[0] and "error" not in expected[1]
    out = node(ticks=10_000, clocks=pairs, pushes=pushes(data, gaps, 777), questions=[json.dumps(q) for q in wanted])
    assert out["handle"] and set(out["pushed"]) == {0}
    for q, theirs, ours in zip(wanted, out["answers"], expected):
        assert json.loads(theirs) == ours, q
    assert json.loads(out["other"][0])["events"] == 0 and json.loads(out["other"][1]) == expected[0]


@pytest.mark.parametrize("size", [1, 37, 100_003])
def test_the_bytes_may_be_cut_anywhere(viewer, tmp_path, size):
    """As they come out of a decompressor. All gaps are known at the first push."""
    story = inversion() if size == 1 else busy()
    files, data = story.save(tmp_path / "t.ctf"), bytes(story.data)
    native = viewer(files, ticks=10_000)
    wanted = questions(native("lanes"))
    gaps = [{"offset": o, "reason": "device" if n else "link", "events": n or None} for o, n in story.gaps]
    parts = [{"bytes": base64.b64encode(data[p:p + size]).decode(), "gaps": [] if p else gaps} for p in range(0, len(data), size)]
    out = node(ticks=10_000, pushes=parts, questions=[json.dumps(q) for q in wanted])
    assert set(out["pushed"]) == {0}
    assert [json.loads(a) for a in out["answers"]] == native.ask(wanted)


def test_bad_input_never_traps():
    assert node(metadata="no metadata {", questions=['{"get": "lanes"}'])["handle"] == 0
    story = inversion()
    bad = base64.b64encode(b"\xff" * 40).decode()
    out = node(pushes=pushes(bytes(story.data), [], 1000) + [{"bytes": bad, "gaps": []}], questions=['{"get": "lanes"}', "{", ""])
    assert out["pushed"] == [0, 1]
    lanes, *errors = map(json.loads, out["answers"])
    assert lanes["events"] == story.count and all("error" in e for e in errors)
    assert "error" in json.loads(out["closed"][0]) and out["closed"][1] == 1 and "error" in json.loads(out["closed"][2])


def test_closing_gives_the_memory_back():
    data = (DATA / "pipeline-v4.5.0.ctf").read_bytes()
    memory = node(round=12, pushes=pushes(data, [], 5000), questions=['{"get": "lanes"}'])["memory"]
    assert memory[-1] <= memory[3], memory
