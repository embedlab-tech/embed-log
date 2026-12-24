import json
import os
import pathlib
import subprocess
import sys

import pytest

HERE = pathlib.Path(__file__).parent
ROOT = HERE.parent.parent.parent
DATA = HERE / "data"
sys.path.insert(0, str(HERE))


@pytest.fixture(scope="session")
def probe():
    """Run the library through examples/probe.rs: a list of JSON values."""
    subprocess.run(["cargo", "build", "--locked", "-q", "--release", "-p", "embed-log-trace", "--example", "probe"],
                   cwd=ROOT, check=True)

    def run(*args):
        done = subprocess.run([ROOT / "target/release/examples/probe", *map(str, args)], capture_output=True, text=True,
                              timeout=60)
        assert done.returncode == 0, f"probe crashed: {done.stderr[-800:]}"
        return [json.loads(line) for line in done.stdout.splitlines()]
    return run


class Cli:
    """cli("summary", ...) runs `embed-log trace summary ...`; cli.any(...) runs any command. Returns stdout."""

    def __init__(self, command, home):
        self.command, self.home = command, home

    def __call__(self, *args, code=0):
        return self.any("trace", *args, code=code)

    def any(self, *args, code=0):
        env = {k: v for k, v in os.environ.items() if not k.startswith("EMBED_LOG_")}
        done = subprocess.run([*self.command, *map(str, args)], capture_output=True, text=True, timeout=60, cwd=self.home,
                              env=env | {"EMBED_LOG_RUNTIME_DIR": str(self.home)})
        assert done.returncode == code, f"exit {done.returncode}: {done.stdout[-600:]}\n{done.stderr[-600:]}"
        return done.stdout


@pytest.fixture(scope="session")
def embed_log():
    """The command that starts the built program."""
    subprocess.run(["cargo", "build", "--locked", "-q", "-p", "embed-log-cli", "--bin", "embed-log"], cwd=ROOT, check=True)
    return [ROOT / "target/debug/embed-log"]


@pytest.fixture
def cli(embed_log, tmp_path):
    home = tmp_path / "home"
    home.mkdir()
    return Cli(embed_log, home)


@pytest.fixture(scope="session")
def viewer():
    """viewer(files, ticks=0, pushes=()) opens a trace in the native library; files as story.save returns them."""
    from viewer import Library
    subprocess.run(["cargo", "build", "--locked", "-q", "--release", "-p", "embed-log-trace", "--example", "viewer"],
                   cwd=ROOT, check=True)
    return lambda *a, **k: Library(ROOT / "target/release/examples/viewer", *a, **k)
