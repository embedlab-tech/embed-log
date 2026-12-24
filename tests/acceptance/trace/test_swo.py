"""Frames inside an SWO stream (contract section 2, Links)."""
import random

import pytest

from test_frames import decode, events, join, session  # noqa: F401


def wrap(data, rng, noise=True):
    """ITM port 1 packets as the firmware writes them, with everything else an ITM may send in between."""
    out, i = bytearray(), 0
    others = [b"\x03abcd", b"\x01\x0b", b"\x02\x0b\x0b", b"\x05\x01", b"\x0f\x0b\x0b\x0b\x0b", b"\x70",
              b"\xc0\x8b\x0b", b"\x20", b"\x08", b"\x00" * 5 + b"\x80", b"\x94\x80\x80\x80\x00"]
    while i < len(data):
        n = 4 if len(data) - i >= 4 else 1
        if n == 1 and len(data) - i >= 2 and rng.random() < 0.5:
            n = 2
        out += bytes([1 << 3 | {1: 1, 2: 2, 4: 3}[n]]) + data[i:i + n]
        i += n
        if noise and rng.random() < 0.2:
            out += rng.choice(others)
    return bytes(out)


@pytest.mark.parametrize("chunk", [1, 5, 4096])
def test_only_port_1_is_kept(decode, events, chunk):  # noqa: F811
    got = decode(wrap(join(session(events[:800])), random.Random(1)), chunk, "swo")
    assert got["events"] == b"".join(events[:800]) and got["gap"] == []


def test_lost_bytes_are_reported_and_it_recovers(decode, events):  # noqa: F811
    rng, whole = random.Random(2), b"".join(events[:2400])
    for _ in range(20):
        stream = bytearray(wrap(join(session(events[:2400])), rng, noise=False))
        at = rng.randrange(len(stream) // 4, len(stream) // 2)
        del stream[at:at + rng.randrange(1, 9)]
        got = decode(bytes(stream), 4096, "swo")
        assert got["gap"] and all(g["reason"] == "link" for g in got["gap"])
        start = got["gap"][0]["offset"]
        assert got["events"][:start] == whole[:start]
        assert len(got["events"]) > len(whole) * 0.9, "it did not find its way back"
        assert whole.endswith(got["events"][-len(whole) // 3:])
