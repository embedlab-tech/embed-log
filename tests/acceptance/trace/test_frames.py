"""Criterion 2: damage is reported where it is, once, and never turns into events."""
import random
import struct

import pytest

import wire
from conftest import DATA
from ctf import Ctf

META = b"METAHASH"


@pytest.fixture(scope="module")
def events():
    ctf = Ctf((DATA / "metadata-v4.5.0").read_text())
    return ctf.split((DATA / "pipeline-v4.5.0.ctf").read_bytes())[:4000]


def info(seq, dropped=0, boot=1, ns=0):
    return wire.Frame(wire.INFO, seq, dropped, struct.pack("<BBIQQI8s", 1, 0, boot, ns, ns // 100_000, 10_000, META))


def session(events, first_seq=0, boot=1, per_frame=8):
    frames = [info(first_seq, boot=boot)]
    for p in range(0, len(events), per_frame):
        frames.append(wire.Frame(wire.TRACE, (first_seq + len(frames)) & 0xFFFF, 0, b"".join(events[p:p + per_frame])))
    return frames


def join(frames):
    return b"\0" + b"".join(map(wire.encode, frames))


@pytest.fixture
def decode(probe, tmp_path):
    def run(stream, chunk=4096, *swo):
        (tmp_path / "stream").write_bytes(stream)
        items = probe("frames", tmp_path / "stream", chunk, *swo)
        got = {k: [i[k] for i in items if k in i] for k in ("events", "text", "info", "gap")}
        got["events"] = b"".join(map(bytes, got["events"]))
        got["boot"] = [(i["boot"], i["offset"]) for i in items if "boot" in i]
        return got
    return run


@pytest.mark.parametrize("chunk", [1, 7, 4096, 10**9])
def test_clean_stream(decode, events, chunk):
    frames = session(events[:800])
    frames.insert(5, wire.Frame(wire.TEXT, 0, 0, b"hello \xc5\x82"))
    frames = [wire.Frame(f.type, i, f.dropped, f.payload) for i, f in enumerate(frames)]
    got = decode(join(frames), chunk)
    assert got["events"] == b"".join(events[:800])
    assert bytes(got["text"][0]) == b"hello \xc5\x82"
    assert got["gap"] == [] and got["boot"] == [(1, 0)]
    assert got["info"][0] == {"version": 1, "flags": 0, "boot_id": 1, "trace_ns": 0, "uptime_ticks": 0,
                              "ticks_per_sec": 10_000, "metadata": list(META)}


def test_sequence_number_wraps(decode, events):
    got = decode(join(session(events[:400], first_seq=0xFFF0)))
    assert got["gap"] == [] and got["events"] == b"".join(events[:400])


def test_joining_in_the_middle_is_not_a_gap(decode, events):
    stream = join(session(events[:400]))
    got = decode(stream[len(stream) // 3:])
    assert got["gap"] == []
    assert got["events"] and b"".join(events[:400]).endswith(got["events"])


@pytest.mark.parametrize("damage", ["flip", "cut", "insert", "lose frame", "lose three"])
def test_one_damage_is_one_gap(decode, events, damage):
    rng = random.Random(damage)
    frames = session(events[:800])
    for _ in range(12):
        k = rng.randrange(3, len(frames) - 4)
        parts = [bytearray(wire.encode(f)) for f in frames]
        at, lost = rng.randrange(1, len(parts[k]) - 2), 1
        if damage == "flip":
            parts[k][at] ^= rng.choice([b for b in (1, 2, 4, 8, 16) if parts[k][at] ^ b])
        elif damage == "cut":
            del parts[k][at:at + 3 if at + 3 < len(parts[k]) - 1 else at + 1]
        elif damage == "insert":
            parts[k][at:at] = b"\x55\xaa"
        else:
            lost = 1 if damage == "lose frame" else 3
            del parts[k:k + lost]
        got = decode(b"\0" + b"".join(parts))
        before = b"".join(f.payload for f in frames[1:k])
        after = b"".join(f.payload for f in frames[k + lost:])
        assert got["events"] == before + after
        assert got["gap"] == [{"offset": len(before), "reason": "link", "events": None}]


def test_drops_on_the_device(decode, events):
    frames = session(events[:160])
    for f, dropped in zip(frames[6:], [5] * 5 + [12] * 99):
        f.dropped = dropped
    got = decode(join(frames))
    size = [len(f.payload) for f in frames]
    assert got["events"] == b"".join(events[:160])
    assert got["gap"] == [{"offset": sum(size[1:6]), "reason": "device", "events": 5},
                          {"offset": sum(size[1:11]), "reason": "device", "events": 7}]


def test_restart_starts_a_segment(decode, events):
    a, b = session(events[:80], boot=1), session(events[80:160], boot=2)
    for f in a[4:]:
        f.dropped = 9
    cut = join(a)[:-20]
    got = decode(cut + join(b))
    kept = b"".join(events[:72])
    assert got["events"] == kept + b"".join(events[80:160])
    assert got["boot"] == [(1, 0), (2, len(kept))]
    assert [g for g in got["gap"] if g["reason"] == "device"] == [{"offset": len(b"".join(events[:24])), "reason": "device", "events": 9}]


def test_noise_makes_no_events(decode):
    rng = random.Random(3)
    got = decode(bytes(rng.randrange(256) for _ in range(200_000)))
    assert got["events"] == b"" and got["info"] == [] and got["text"] == []


def test_a_frame_without_end_uses_bounded_memory(decode, events):
    stream = b"\0" + b"\x01" * 5_000_000 + join(session(events[:80]))
    assert decode(stream)["events"] == b"".join(events[:80])
