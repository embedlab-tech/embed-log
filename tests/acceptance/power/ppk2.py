"""A PPK2 on a pseudo terminal: real metadata, real wire format, 100,000 samples per second."""
import os
import pty
import re
import select
import struct
import threading
import time
import tty

from conftest import ROOT

METADATA = (ROOT / "crates/embed-log-instrument/tests/data/metadata.txt").read_text()
LENGTH = {0x0C: 2, 0x0D: 3, 0x11: 2}


def value(name, r):
    return float(re.search(rf"^{name}{r}: (\S+)", METADATA, re.M)[1])


def amps(adc, r, volts):
    x = (adc * 4 - value("O", r)) * (1.8 / 163840 / value("R", r))
    return value("UG", r) * (x * (value("GS", r) * x + value("GI", r)) + value("S", r) * volts + value("I", r))


class Ppk2:
    """`received` holds every command as bytes. The voltage in the metadata follows 0.3 s late, as on the real device."""
    ON, RANGE, LEVELS = 3000, 3, 0b1

    def __init__(self):
        self.master, slave = pty.openpty()
        tty.setraw(self.master), tty.setraw(slave)
        self.slave, self.path = slave, os.ttyname(slave)
        self.received, self.output, self.mv, self.shown, self.running, self.stop = [], False, 5000, [(0, 5000)], False, False
        self.lose, self.pending = 0, b""
        os.set_blocking(self.master, False)
        self.blocks = {on: [self.block(on, start) for start in range(64)] for on in (False, True)}
        self.thread = threading.Thread(target=self.work, daemon=True)
        self.thread.start()

    def block(self, on, start):
        word = (self.ON | self.RANGE << 14 | self.LEVELS << 24) if on else round(value("O", 0) / 4)
        return b"".join(struct.pack("<I", word | ((start + n) & 63) << 18) for n in range(640))

    def send(self, data):
        """Like USB: what the computer does not read in time waits a little, then is lost."""
        self.pending += data
        try:
            self.pending = self.pending[os.write(self.master, self.pending):]
        except BlockingIOError:
            pass

    def work(self):
        data, counter, sent, start = b"", 0, 0, 0.0
        while not self.stop:
            if select.select([self.master], [], [], 0.002)[0]:
                try:
                    data += os.read(self.master, 4096)
                except BlockingIOError:
                    continue
                except OSError:
                    return
            while data and len(data) >= LENGTH.get(data[0], 1):
                n = LENGTH.get(data[0], 1)
                command, data = data[:n], data[n:]
                self.received.append(command)
                if command == b"\x19":
                    mv = [v for t, v in self.shown if t + 0.3 <= time.monotonic() or not t][-1]
                    self.send(re.sub(r"VDD: \d+", f"VDD: {mv}", METADATA).encode())
                elif command == b"\x06":
                    self.running, sent, start = True, 0, time.monotonic()
                elif command == b"\x07":
                    self.running = False
                elif command[0] == 0x0C:
                    self.output = command[1] == 1
                elif command[0] == 0x0D:
                    self.mv = (command[1] - 3) * 256 + command[2] + 768
                    self.shown.append((time.monotonic(), self.mv))
            if self.running and sent < (time.monotonic() - start) * 100_000:
                if self.lose:
                    counter, self.lose = (counter + self.lose) & 63, 0
                self.send(self.blocks[self.output][counter] if len(self.pending) < 200_000 else b"")
                sent += 640

    def close(self):
        self.stop = True
        self.thread.join(1)
        os.close(self.slave)
        os.close(self.master)
