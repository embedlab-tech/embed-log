"""Writes small traces by hand, so that every expected number can be checked on paper. Times in microseconds."""
import struct

from conftest import DATA
from ctf import Ctf

CTF = Ctf((DATA / "metadata-v4.5.0").read_text())
NUMBER = {name: n for n, (name, _, _) in CTF.events.items()}
FOREVER = 0xFFFFFFFF


class Story:
    def __init__(self):
        self.data, self.count, self.gaps, self.ids = bytearray(), 0, [], {}

    def event(self, us, kind, /, **fields):
        _, fmt, names = CTF.events[NUMBER[kind]]
        values = [fields.get(f, 0) for f in names]
        values = [v.encode() if isinstance(v, str) else v for v in values]
        values = [b"" if v == 0 and c.endswith("s") else v for v, c in zip(values, self._codes(fmt))]
        self.data += struct.pack("<QH", int(us * 1000), NUMBER[kind]) + fmt.pack(*values)
        self.count += 1
        return self.count - 1

    @staticmethod
    def _codes(fmt):
        import re
        return re.findall(r"\d+s|[A-Za-z]", fmt.format.lstrip("<"))

    def thread(self, us, name, thread):
        return self.event(us, name, thread_id=self.ids.setdefault(thread, 0x1000 + 16 * len(self.ids)), name=thread)

    def on(self, us, thread):
        return self.thread(us, "thread_switched_in", thread)

    def off(self, us, thread):
        return self.thread(us, "thread_switched_out", thread)

    def ready(self, us, thread):
        return self.thread(us, "thread_sched_ready", thread)

    def pend(self, us, thread, what=None, obj=0):
        """`thread`, which runs, blocks on `what` and leaves the CPU. Returns the event that ends its running."""
        if what == "condvar":
            self.event(us, "condvar_wait_enter", id=obj, timeout=FOREVER)
        elif what:
            self.event(us, {"mutex": "mutex_lock", "semaphore": "semaphore_take", "msgq": "msgq_get"}[what] + "_blocking",
                       id=obj, timeout=FOREVER)
        self.thread(us, "thread_sched_pend", thread)
        return self.off(us, thread)

    def sleep(self, us, thread):
        self.event(us, "thread_sleep_ticks_enter", timeout=1000)
        return self.off(us, thread)

    def lock(self, us, obj):
        self.event(us, "mutex_lock_enter", id=obj, timeout=FOREVER)
        self.event(us, "mutex_lock_exit", id=obj, timeout=FOREVER, ret=0)

    def unlock(self, us, obj):
        self.event(us, "mutex_unlock_enter", id=obj)
        self.event(us, "mutex_unlock_exit", id=obj, ret=0)

    def mark(self, us, name, value=0):
        return self.event(us, "named_event", name=name, arg0=value & 0xFFFFFFFF)

    def gap(self, dropped=0):
        self.gaps.append((len(self.data), dropped))

    def save(self, path):
        path.write_bytes(self.data)
        return [DATA / "metadata-v4.5.0", path, ",".join(f"{o}:{n}" for o, n in self.gaps)]


def inversion():
    """`high` waits 60 us for a mutex that `low` holds, because `mid` keeps `low` off the CPU for 40 us."""
    s = Story()
    s.on(0, "low")
    s.lock(0, 0xA0)
    s.ready(10, "high")
    s.off(10, "low")
    s.on(10, "high")
    s.mark(10, "B:frame")
    s.blocked_at = s.pend(20, "high", "mutex", 0xA0)
    s.on(20, "low")
    s.ready(30, "mid")
    s.off(30, "low")
    s.on(30, "mid")
    s.sleep(70, "mid")
    s.on(70, "low")
    s.unlock(80, 0xA0)
    s.ready(80, "high")
    s.off(80, "low")
    s.on(80, "high")
    s.mark(90, "E:frame")
    s.sleep(100, "high")
    s.on(100, "idle")
    return s
