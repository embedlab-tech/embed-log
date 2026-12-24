"""Writes data/*.json: the traces of the browser tests, made from the stories of tests/acceptance/trace. Run it after changing them."""
import base64
import gzip
import json
import pathlib
import sys

HERE = pathlib.Path(__file__).parent
sys.path.insert(0, str(HERE.parent.parent / "tests/acceptance/trace"))
from conftest import DATA  # noqa: E402
from story import Story, inversion  # noqa: E402
from test_window import busy, unfinished  # noqa: E402


def colours():
    """Every state for 1 ms on its own, wide enough to look at. `x` is watched; `idle` or `other` runs meanwhile."""
    s, now = Story(), 0
    s.event(0, "thread_priority_set", thread_id=s.ids.setdefault("x", 0x1000), name="x", prio=3)
    s.event(0, "thread_priority_set", thread_id=s.ids.setdefault("other", 0x1010), name="other", prio=7)
    s.on(0, "x")
    for n, what in enumerate(["mutex", "semaphore", "msgq", "condvar", None, "sleep"]):
        now = 1000 + n * 3000
        s.sleep(now, "x") if what == "sleep" else s.pend(now, "x", what, 0xD0 + n)
        s.on(now, "other")
        s.ready(now + 1000, "x")
        s.off(now + 2000, "other")
        s.on(now + 2000, "x")
    s.mark(18_500, "B:work")
    s.mark(18_600, "V:level", 7)
    s.mark(18_700, "I:beep")
    s.mark(19_000, "E:work")
    s.sleep(19_500, "x")
    s.on(19_500, "idle")
    s.mark(20_000, "I:end")
    return s


def holed():
    s = inversion()
    s.gap(3)
    s.mark(150, "I:after")
    s.on(200, "low")
    s.sleep(260, "low")
    s.on(260, "idle")
    s.mark(300, "I:end")
    return s


def leftover():
    """`x` ends early; a span is open inside an interrupt; `main` works on. Times are far from 0 and from the end."""
    s = Story()
    s.event(0, "thread_priority_set", thread_id=s.ids.setdefault("main", 0x1000), name="main", prio=1)
    s.event(0, "thread_priority_set", thread_id=s.ids.setdefault("x", 0x1010), name="x", prio=5)
    s.on(0, "x")
    s.thread(2000, "thread_abort", "x")
    s.off(2000, "x")
    s.on(2000, "main")
    s.event(4000, "isr_enter")
    s.mark(4100, "B:irq")
    s.mark(5900, "E:irq")
    s.event(6000, "isr_exit")
    s.mark(10_000, "I:end")
    return s


for name, story in {"inversion": inversion(), "busy": busy(), "unfinished": unfinished(), "colours": colours(), "holed": holed(), "leftover": leftover()}.items():
    gaps = [{"offset": o, "reason": "device" if n else "link", "events": n or None} for o, n in story.gaps]
    data = base64.b64encode(gzip.compress(bytes(story.data), 9, mtime=0)).decode()
    (HERE / f"data/{name}.json").write_text(json.dumps({"events": story.count, "gaps": gaps, "data": data}) + "\n")
capture = (DATA / "pipeline-v4.5.0.ctf").read_bytes()
from ctf import Ctf  # noqa: E402
count = len(Ctf((DATA / "metadata-v4.5.0").read_text()).split(capture))
(HERE / "data/capture.json").write_text(json.dumps(
    {"events": count, "gaps": [], "data": base64.b64encode(gzip.compress(capture, 9, mtime=0)).decode()}) + "\n")
