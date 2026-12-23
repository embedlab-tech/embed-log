"""Zephyr v4.5.0 CTF, read with the metadata of the build. Written only for the tests."""
import re
import struct

TYPES = {"uint8_t": "B", "int8_t": "b", "uint16_t": "H", "uint32_t": "I", "int32_t": "i", "uint64_t": "Q"}


class Bad(Exception):
    pass


class Ctf:
    def __init__(self, metadata):
        self.events = {}
        for body in re.findall(r"^event \{(.*?)^\};", metadata, re.S | re.M):
            name = re.search(r'name = +"?([\w. ]+)', body)[1].strip()
            number = int(re.search(r"id = (\w+)", body)[1], 0)
            fmt, fields = "<", []
            for ctype, field, length in re.findall(r"^\t\t(\w+) (\w+)(?:\[(\d+)\])?;", body, re.M):
                fmt += f"{length}s" if length else TYPES[ctype]
                fields.append(field)
            self.events[number] = (name, struct.Struct(fmt), fields)

    def split(self, data):
        """Whole events as bytes; Bad if anything is unknown or cut off."""
        out, pos = [], 0
        while pos < len(data):
            if pos + 10 > len(data):
                raise Bad(f"event cut off at byte {pos}")
            number = struct.unpack_from("<H", data, pos + 8)[0]
            if number not in self.events:
                raise Bad(f"unknown event {number:#x} at byte {pos}")
            end = pos + 10 + self.events[number][1].size
            if end > len(data):
                raise Bad(f"event cut off at byte {pos}")
            out.append(data[pos:end])
            pos = end
        return out

    def split_ram(self, data):
        """Events at the start of a zero-filled buffer."""
        pos = 0
        while pos + 10 <= len(data) and data[pos:pos + 10] != bytes(10):
            number = struct.unpack_from("<H", data, pos + 8)[0]
            if number not in self.events:
                raise Bad(f"unknown event {number:#x} at byte {pos}")
            pos += 10 + self.events[number][1].size
        return self.split(data[:pos])

    def parse(self, event):
        ts, number = struct.unpack_from("<QH", event)
        name, fmt, fields = self.events[number]
        values = [v.split(b"\0")[0].decode() if isinstance(v, bytes) else v for v in fmt.unpack_from(event, 10)]
        return ts, name, dict(zip(fields, values))
