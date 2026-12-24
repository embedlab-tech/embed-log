"""W11. A timeline has one place, also with the short form `sources`. docs/window-space-spec.md, Configuration."""
from test_timeline_config import LINE, config  # noqa: F401


def test_twice_in_sources_is_refused(config):  # noqa: F811
    bench = config([LINE])
    bench.ui["tabs"] = [{"title": "A", "sources": ["dut", "threads"]}, {"title": "B", "sources": ["threads"]}]
    error = bench.config_error()
    assert error and "ui.tabs[1].sources[0]" in error and "threads" in error, error
    bench.ui["tabs"] = [{"title": "A", "sources": ["dut", "threads"]}, {"title": "B", "sources": ["dut"]}]
    assert not bench.config_error(), "logs may still be listed twice"
