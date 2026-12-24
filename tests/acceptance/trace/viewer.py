"""Slow and simple answers to the viewer's questions, computed from `states`, to compare the fast ones with."""
import json
import subprocess


def overlap(a, b, c, d):
    return max(0, min(b, d) - max(a, c))


def merged(intervals):
    out = []
    for a, b in sorted(intervals):
        if out and a <= out[-1][1]:
            out[-1][1] = max(b, out[-1][1])
        else:
            out.append([a, b])
    return out


def check_items(items, intervals, w, px, name=""):
    """`items` stand for exactly these (start, end, state, reason, object, event, label), as docs/trace-viewer.md says."""
    lo, hi = w
    inside = [i for i in intervals if i[1] > lo and i[0] < hi]
    assert len(items) <= px, f"{name}: {len(items)} items on {px} pixels"
    assert items == sorted(items, key=lambda i: i["start"]), f"{name}: not in order"
    assert sum(i["count"] for i in items) == len(inside), f"{name}: intervals missing or doubled"
    wide = 3 * (hi - lo) / px
    exact = {(i["start"], i["end"], i["state"], i["reason"], i["object"], i["event"], i["label"]) for i in items if i["count"] == 1}
    for i in inside:
        if i[1] - i[0] >= wide:
            assert i in exact, f"{name}: {i} is at least 3 pixels wide and must stand alone"
    pos, inside = 0, sorted(inside, key=lambda i: i[0])
    for i in items:
        part = inside[pos:pos + i["count"]]
        pos += i["count"]
        if "busy_ns" in i:
            assert i["busy_ns"] == sum(p[1] - p[0] for p in part), f"{name}: {i}"
        reached = part[0][1]
        for p in part[1:]:
            assert p[0] - reached < wide, f"{name}: {i} hides a gap of at least 3 pixels before {p}"
            reached = max(reached, p[1])
        if i["count"] == 1:
            one = (i["start"], i["end"], i["state"], i["reason"], i["object"], i["event"], i["label"])
            assert one in inside, f"{name}: {one} does not exist"
            assert i["states"] == ([i["state"]] if i["state"] else []), i


def check_merged_threads(items, intervals, w, name=""):
    """For lanes without overlap: what each merged item says about its intervals."""
    inside = [i for i in intervals if i[1] > w[0] and i[0] < w[1]]
    pos = 0
    for item in items:
        part = inside[pos:pos + item["count"]]
        pos += item["count"]
        assert (item["start"], item["end"]) == (part[0][0], part[-1][1]), f"{name}: {item}"
        assert item["states"] == sorted({p[2] for p in part}), f"{name}: {item} for {part[:5]}"
        time = {s: sum(p[1] - p[0] for p in part if p[2] == s) for s in item["states"]}
        assert time[item["state"]] == max(time.values()), f"{name}: {item} has {time}"
        longest = max(p[1] - p[0] for p in part if p[2] == item["state"])
        assert (item["reason"], item["object"], item["event"]) in \
            {p[3:6] for p in part if p[2] == item["state"] and p[1] - p[0] == longest}, f"{name}: {item}"


class Library:
    """Asks the native library through examples/viewer.rs."""

    def __init__(self, binary, files, ticks=0, pushes=(), clocks=()):
        self.clocks = "".join(f"clock {t} {h!r}\n" for t, h in clocks)
        self.command = [str(a) for a in (binary, *files, ticks, *pushes)]

    def ask(self, questions):
        text = "".join((q if isinstance(q, str) else json.dumps(q)) + "\n" for q in questions)
        done = subprocess.run(self.command, input=self.clocks + text, capture_output=True, text=True, timeout=120)
        assert done.returncode == 0, f"viewer crashed: {done.stderr[-800:]}"
        answers = [json.loads(line) for line in done.stdout.splitlines()]
        assert len(answers) == len(questions)
        return answers

    def __call__(self, get, **fields):
        return self.ask([{"get": get, **fields}])[0]
