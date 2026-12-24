"""Criterion 4: a rule passes, fails or cannot be decided, and a gap never gives a pass."""
import pytest

from story import Story, inversion


@pytest.fixture
def check(probe, tmp_path):
    def run(story, *rules):
        return probe("check", *story.save(tmp_path / "s.ctf"), *rules)
    return run


@pytest.mark.parametrize("rule, verdict, value", [
    ("span.frame.max < 81us", "pass", 80_000),
    ("span.frame.max < 80us", "fail", 80_000),
    ("span.frame.max <= 80us", "pass", 80_000),
    ("span.frame.max <= 0.08ms", "pass", 80_000),
    ("span.frame.p99 > 0.00008s", "fail", 80_000),
    ("span.frame.min>=80000ns", "pass", 80_000),
    ("span.frame.count == 1", "pass", 1),
    ("thread.mid.cpu < 50%", "pass", 40),
    ("thread.mid.cpu < 40%", "fail", 40),
    ("thread.high.blocked.max < 50us", "fail", 60_000),
    ("gaps == 0", "pass", 0),
    ("drops == 0", "pass", 0),
])
def test_rules(check, rule, verdict, value):
    got = check(inversion(), rule)[0]
    assert (got["verdict"], got["rule"]) == (verdict, rule) and got["value"] == pytest.approx(value)


def test_a_result_points_at_its_evidence(check):
    story = inversion()
    assert check(story, "thread.high.blocked.max < 1us")[0]["event"] == story.blocked_at


@pytest.mark.parametrize("dropped", [0, 3])
def test_a_gap_makes_it_undecided(check, dropped):
    story = inversion()
    story.gap(dropped)
    story.mark(200, "I:end")
    rules = ["span.frame.max < 1s", "span.frame.count == 1", "thread.mid.cpu < 99%", "thread.high.blocked.max < 1s"]
    for got in check(story, *rules):
        assert got["verdict"] == "undecided" and "gap" in got["reason"]
    gaps, drops = check(story, "gaps == 0", "drops == 0")
    assert gaps["verdict"] == "fail" and drops["verdict"] == ("fail" if dropped else "pass")


@pytest.mark.parametrize("rule", ["span.nothing.max < 1ms", "thread.nobody.cpu < 5%", "thread.nobody.blocked.max < 1s"])
def test_unknown_names_are_undecided(check, rule):
    got = check(inversion(), rule)[0]
    assert got["verdict"] == "undecided" and got["value"] is None and got["reason"]


def test_a_thread_that_never_blocked(check):
    assert check(inversion(), "thread.low.blocked.max < 1ns")[0]["verdict"] == "pass"


@pytest.mark.parametrize("rule", ["", "span.frame.max", "span.frame.max < ", "span.frame.max < 5", "span.frame.p42 < 5us",
                                  "span.frame.max < 5%", "gaps == 0us", "thread.mid.cpu < 5ms", "span.frame.max ~ 5us",
                                  "span.frame.max < 5us extra", "cpu < 5%", "span.frame.max < -5us", "span.frame.max < nanus"])
def test_bad_rules_are_errors_not_verdicts(check, rule):
    assert "error" in check(inversion(), rule)[0]
