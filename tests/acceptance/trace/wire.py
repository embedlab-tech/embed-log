"""Contract section 2 in Python: frames and the SWO wrapping. Written only for the tests."""
import binascii
import dataclasses
import struct

from cobs import cobs

TRACE, TEXT, INFO = 1, 2, 3


@dataclasses.dataclass
class Frame:
    type: int
    seq: int
    dropped: int
    payload: bytes


def encode(frame):
    raw = struct.pack("<BHI", frame.type, frame.seq, frame.dropped) + frame.payload
    return cobs.encode(raw + struct.pack("<H", binascii.crc_hqx(raw, 0xFFFF))) + b"\0"


def decode(stream):
    """(frames, number of damaged chunks). Bytes after the last zero are an unfinished frame."""
    frames, bad = [], 0
    for chunk in filter(None, stream.split(b"\0")[:-1]):
        try:
            raw = cobs.decode(chunk)
        except cobs.DecodeError:
            bad += 1
            continue
        if not 9 <= len(raw) <= 1024 or binascii.crc_hqx(raw[:-2], 0xFFFF) != int.from_bytes(raw[-2:], "little"):
            bad += 1
            continue
        frames.append(Frame(*struct.unpack_from("<BHI", raw), raw[7:-2]))
    return frames, bad


def info(frame):
    keys = "version flags boot_id trace_ns uptime_ticks ticks_per_sec metadata".split()
    return dict(zip(keys, struct.unpack("<BBIQQI8s", frame.payload)))


def unwrap_swo(data, port=1):
    """Payload of the ITM software packets of one port, and the number of overflow packets."""
    out, overflow, i = bytearray(), 0, 0
    while i < len(data):
        head, size = data[i], (0, 1, 2, 4)[data[i] & 3]
        i += 1
        if size:
            if not head & 4 and head >> 3 == port and i + size <= len(data):
                out += data[i:i + size]
            i += size
        elif head == 0x70:
            overflow += 1
        elif head == 0x80 and data[max(0, i - 6):i - 1] == bytes(5):
            pass  # end of a synchronisation packet: at least 47 zero bits and a one
        elif head & 0x80:  # timestamp or extension with continuation bytes
            while i < len(data) and data[i] & 0x80:
                i += 1
            i += 1
    return bytes(out), overflow
