"""Criterion 1: the same events as Zephyr's own trace_viewer.py, for v4.5.0 and for the newer layout."""
import random
import struct

import zephyr_main_trace_viewer as zephyr_main  # both files are copied from Zephyr, unchanged
import zephyr_trace_viewer as zephyr
from conftest import DATA

CTF = DATA / "pipeline-v4.5.0.ctf"
OLD, NEW = DATA / "metadata-v4.5.0", DATA / "metadata-main"


def ours(probe, metadata, path):
    lines = probe("decode", metadata, path)
    assert not lines or "metadata_error" not in lines[0], lines[0]
    return lines


def test_real_capture_equals_zephyrs_decoder(probe):
    reference = zephyr.parse_trace(str(CTF), zephyr.build_event_defs(str(OLD))[0]).events
    got = ours(probe, OLD, CTF)
    assert len(got) == len(reference) == 28635
    start = got[0][1]
    for ours_, theirs in zip(got, reference):
        assert (ours_[1] - start, ours_[3]) == (theirs.ts - reference[0].ts, theirs.name)
        assert ours_[4] == theirs.fields, f"at byte {ours_[0]}"


def test_offsets_are_the_byte_positions(probe):
    data = CTF.read_bytes()
    for offset, ts, number, _, _ in ours(probe, OLD, CTF)[::500]:
        assert struct.unpack_from("<QH", data, offset) == (ts, number)


def test_newer_layout(probe, tmp_path):
    """Zephyr's main branch puts stream_id and packet_size (in bits) before each event."""
    data, events = CTF.read_bytes(), ours(probe, OLD, CTF)[:3001]
    old, new = zephyr.build_event_defs(str(OLD))[0], zephyr_main.build_event_defs(str(NEW))[0]
    stream, count = bytearray(), 0
    for event, following in zip(events, events[1:]):
        layout = new.get((0, event[2]))
        if layout and (layout.name, layout.fields) == (old[event[2]].name, old[event[2]].fields):
            body = data[event[0]:following[0]]
            stream += struct.pack("<HH", 0, (len(body) + 4) * 8) + body
            count += 1
    assert count > 1000, "the two metadata files have too little in common"
    path = tmp_path / "new.ctf"
    path.write_bytes(stream)
    reference = zephyr_main.parse_trace(str(path), new).events
    got = ours(probe, NEW, path)
    assert len(got) == len(reference) == count
    for a, b in zip(got, reference):
        assert (a[1] - got[0][1], a[3], a[4]) == (b.ts - reference[0].ts, b.name, b.fields)


def test_truncated_event_is_an_error_not_an_event(probe, tmp_path):
    data = CTF.read_bytes()
    events = ours(probe, OLD, CTF)
    path = tmp_path / "cut.ctf"
    for cut in (events[100][0] + 1, events[100][0] + 9, events[101][0] - 1):
        path.write_bytes(data[:cut])
        got = ours(probe, OLD, path)
        assert got[:-1] == events[:100] and got[-1]["offset"] == events[100][0] and got[-1]["error"]


def test_unknown_event_number(probe, tmp_path):
    data = bytearray(CTF.read_bytes()[:20000])
    third = ours(probe, OLD, CTF)[3][0]
    data[third + 8:third + 10] = b"\xff\xff"
    path = tmp_path / "unknown.ctf"
    path.write_bytes(data)
    got = ours(probe, OLD, path)
    assert len(got) == 4 and got[3]["offset"] == third


def test_garbage_never_crashes(probe, tmp_path):
    rng = random.Random(7)
    data, text = CTF.read_bytes()[:30000], OLD.read_text()
    for n in range(40):
        damaged = bytearray(data)
        for _ in range(20):
            damaged[rng.randrange(len(damaged))] = rng.randrange(256)
        (tmp_path / "x.ctf").write_bytes(damaged)
        probe("decode", OLD, tmp_path / "x.ctf")
        at = rng.randrange(len(text))
        (tmp_path / "x.meta").write_text(text[:at] + rng.choice(["", "{", "};", "[99999999999]", "\0", "}"]) + text[at + rng.randrange(40):])
        probe("decode", tmp_path / "x.meta", tmp_path / "x.ctf")
